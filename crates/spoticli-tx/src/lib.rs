use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use spoticli_api::{LIBRARY_URIS_BATCH_LIMIT, PLAYLIST_ITEMS_WRITE_LIMIT};
use spoticli_core::{
    ErrorCode, ItemKind, OccurrenceRow, PlanDigest, PlaylistRecord, Result, SpotiError,
};
use spoticli_graph::{ClusterRun, RangeMove, compute_lis_range_moves};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrphanPolicy {
    Forbid,
    SalvageToLiked,
    Allow,
}

impl OrphanPolicy {
    pub fn parse_str(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "forbid" | "deny" => Ok(Self::Forbid),
            "liked" | "salvage" => Ok(Self::SalvageToLiked),
            "allow" => Ok(Self::Allow),
            other => Err(SpotiError::new(
                ErrorCode::EBadArg,
                format!("unknown orphan policy `{other}` (expected forbid|liked|allow)"),
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PlanStep {
    CreatePrivatePlaylist {
        temp_ref: String,
        name: String,
        idempotency_marker: String,
    },
    AddItemsAndVerify {
        target: String,
        uris: Vec<String>,
        api_batches: usize,
    },
    AppendItemsToPlaylist {
        playlist_id: String,
        expected_snapshot: Option<String>,
        base_len: usize,
        uris: Vec<String>,
        api_batches: usize,
    },
    UpdatePlaylistDetails {
        playlist_id: String,
        name: Option<String>,
        description: Option<String>,
        public: Option<bool>,
        prev_name: Option<String>,
        prev_description: Option<String>,
        prev_public: Option<bool>,
    },
    SaveToLiked {
        uris: Vec<String>,
        api_batches: usize,
    },
    UnlikeTracks {
        uris: Vec<String>,
        homes: Vec<String>,
        allow_unplayable: bool,
    },
    SaveAlbums {
        uris: Vec<String>,
    },
    UnsaveAlbums {
        uris: Vec<String>,
    },
    DeleteUriFromPlaylist {
        playlist_id: String,
        expected_snapshot: Option<String>,
        uris: Vec<String>,
    },
    ReinsertSurvivedDuplicates {
        playlist_id: String,
        items: Vec<(usize, String)>,
    },
    LisRangeReorder {
        playlist_id: String,
        expected_snapshot: Option<String>,
        moves: Vec<RangeMove>,
    },
    UnfollowPlaylist {
        playlist_id: String,
        uri: String,
    },
    FollowPlaylist {
        playlist_id: String,
        uri: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConservationAccounting {
    pub input_occurrences: usize,
    pub assigned_occurrences: usize,
    pub held_in_source: usize,
    pub source_removals: usize,
    pub orphaned_tracks: usize,
    pub local_preserved: usize,
    pub estimated_api_calls: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompiledPlan {
    pub plan_id: String,
    pub digest: String,
    pub risk: String,
    pub source: String,
    pub accounting: ConservationAccounting,
    pub steps: Vec<PlanStep>,
}

/// Compiles a two-phase Audition-Before-Retirement split plan:
/// creates private destination playlists, adds & verifies assigned items, holds ambiguous/local
/// items in the untouched source playlist (`source_removals = 0`, `orphaned_tracks = 0`).
pub fn compile_split_plan(
    plan_id: &str,
    run: &ClusterRun,
    rows: &[OccurrenceRow],
    name_prefix: &str,
) -> CompiledPlan {
    let mut steps = Vec::new();
    let mut estimated_calls = 0usize;
    let local_preserved = rows.iter().filter(|r| r.kind == ItemKind::Local).count();

    for card in &run.clusters {
        let temp_ref = format!("new:g{}", card.group);
        let name = format!("{name_prefix} {}", card.label_hint)
            .trim()
            .to_owned();
        let marker = format!("[spoticli-plan:{plan_id}-g{}]", card.group);
        steps.push(PlanStep::CreatePrivatePlaylist {
            temp_ref: temp_ref.clone(),
            name,
            idempotency_marker: marker,
        });
        estimated_calls += 1;

        let uris: Vec<String> = rows
            .iter()
            .filter(|r| run.assignments.get(&r.occ).copied() == Some(card.group))
            .filter_map(|r| r.uri.clone())
            .collect();
        let batches = uris.len().div_ceil(PLAYLIST_ITEMS_WRITE_LIMIT).max(1);
        // Each add batch is paired with a readback verification call.
        estimated_calls += batches * 2;
        steps.push(PlanStep::AddItemsAndVerify {
            target: temp_ref,
            uris,
            api_batches: batches,
        });
    }

    let accounting = ConservationAccounting {
        input_occurrences: run.input_occurrences,
        assigned_occurrences: run.assigned_occurrences,
        held_in_source: run.held_occurrences,
        source_removals: 0,
        orphaned_tracks: 0,
        local_preserved,
        estimated_api_calls: estimated_calls,
    };
    let digest = PlanDigest::compute(&(&steps, &accounting)).0;

    CompiledPlan {
        plan_id: plan_id.to_owned(),
        digest,
        risk: "additive_split".to_owned(),
        source: run.source.clone(),
        accounting,
        steps,
    }
}

fn collect_addable_uris(rows: &[OccurrenceRow]) -> Vec<String> {
    rows.iter()
        .filter(|r| matches!(r.kind, ItemKind::Track | ItemKind::Episode))
        .filter_map(|r| r.uri.as_deref())
        .filter(|u| !u.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Compiles a plan that creates a new playlist, optionally populates it with track/episode URIs,
/// and optionally updates its description and/or public visibility.
pub fn compile_create_playlist_plan(
    plan_id: &str,
    name: &str,
    description: Option<&str>,
    public: bool,
    source_label: &str,
    rows: &[OccurrenceRow],
) -> Result<CompiledPlan> {
    let trimmed_name = name.trim();
    if trimmed_name.is_empty() {
        return Err(SpotiError::new(
            ErrorCode::EBadArg,
            "playlist name must not be empty",
        ));
    }

    let mut steps = Vec::new();
    let mut estimated_calls = 0usize;
    let temp_ref = "new:c0".to_owned();
    let idempotency_marker = format!("[spoticli-plan:{plan_id}-c0]");
    steps.push(PlanStep::CreatePrivatePlaylist {
        temp_ref: temp_ref.clone(),
        name: trimmed_name.to_owned(),
        idempotency_marker,
    });
    estimated_calls += 1;

    let uris = collect_addable_uris(rows);
    let assigned_occurrences = uris.len();
    let local_preserved = rows.iter().filter(|r| r.kind == ItemKind::Local).count();
    if !uris.is_empty() {
        let api_batches = uris.len().div_ceil(PLAYLIST_ITEMS_WRITE_LIMIT);
        estimated_calls += api_batches * 2;
        steps.push(PlanStep::AddItemsAndVerify {
            target: temp_ref.clone(),
            uris,
            api_batches,
        });
    }

    if description.is_some_and(|d| !d.is_empty()) || public {
        estimated_calls += 1;
        steps.push(PlanStep::UpdatePlaylistDetails {
            playlist_id: temp_ref,
            name: None,
            description: description.map(str::to_owned),
            public: public.then_some(true),
            prev_name: None,
            prev_description: Some(String::new()),
            prev_public: Some(false),
        });
    }

    let accounting = ConservationAccounting {
        input_occurrences: rows.len(),
        assigned_occurrences,
        held_in_source: rows.len().saturating_sub(assigned_occurrences),
        source_removals: 0,
        orphaned_tracks: 0,
        local_preserved,
        estimated_api_calls: estimated_calls,
    };
    let digest = PlanDigest::compute(&(&steps, &accounting)).0;

    Ok(CompiledPlan {
        plan_id: plan_id.to_owned(),
        digest,
        risk: "create_playlist".to_owned(),
        source: source_label.to_owned(),
        accounting,
        steps,
    })
}

/// Compiles an additive plan that appends track/episode URIs to an existing playlist with
/// snapshot-guarded, crash-resumable readback verification.
pub fn compile_add_items_plan(
    plan_id: &str,
    target: &PlaylistRecord,
    target_current_len: usize,
    source_label: &str,
    rows: &[OccurrenceRow],
) -> Result<CompiledPlan> {
    let uris = collect_addable_uris(rows);
    if uris.is_empty() {
        return Err(SpotiError::new(
            ErrorCode::EBadArg,
            "no addable track or episode URIs in source",
        ));
    }

    let assigned_occurrences = uris.len();
    let local_preserved = rows.iter().filter(|r| r.kind == ItemKind::Local).count();
    let api_batches = uris.len().div_ceil(PLAYLIST_ITEMS_WRITE_LIMIT);
    let estimated_calls = api_batches * 2;
    let steps = vec![PlanStep::AppendItemsToPlaylist {
        playlist_id: target.id.clone(),
        expected_snapshot: target.snapshot_id.clone(),
        base_len: target_current_len,
        uris,
        api_batches,
    }];

    let accounting = ConservationAccounting {
        input_occurrences: rows.len(),
        assigned_occurrences,
        held_in_source: rows.len().saturating_sub(assigned_occurrences),
        source_removals: 0,
        orphaned_tracks: 0,
        local_preserved,
        estimated_api_calls: estimated_calls,
    };
    let digest = PlanDigest::compute(&(&steps, &accounting)).0;

    Ok(CompiledPlan {
        plan_id: plan_id.to_owned(),
        digest,
        risk: "additive_add".to_owned(),
        source: source_label.to_owned(),
        accounting,
        steps,
    })
}

/// Compiles a zero-orphan move plan from `source` to `target`:
/// copies & verifies items into `target` FIRST (`AppendItemsToPlaylist`), then removes the moved
/// URIs from `source` (`DeleteUriFromPlaylist`) and reinserts any surviving duplicate occurrences
/// at their exact post-removal indices (`ReinsertSurvivedDuplicates`).
pub fn compile_move_items_plan<S: std::hash::BuildHasher>(
    plan_id: &str,
    source: &PlaylistRecord,
    source_all_occs: &[OccurrenceRow],
    move_occ_ids: &HashSet<String, S>,
    target: &PlaylistRecord,
    target_current_len: usize,
) -> Result<CompiledPlan> {
    if source.id == target.id {
        return Err(SpotiError::new(
            ErrorCode::EBadArg,
            format!(
                "source and target playlist are identical (`{}`)",
                source.short_ref
            ),
        ));
    }
    if move_occ_ids.is_empty() {
        return Err(SpotiError::new(
            ErrorCode::EBadArg,
            "move requires at least one occurrence ID",
        ));
    }

    let known_occs: HashSet<&str> = source_all_occs.iter().map(|r| r.occ.as_str()).collect();
    if let Some(missing) = move_occ_ids
        .iter()
        .filter(|id| !known_occs.contains(id.as_str()))
        .min()
    {
        return Err(SpotiError::new(
            ErrorCode::ENotFound,
            format!(
                "occurrence `{missing}` not found in playlist `{}`",
                source.short_ref
            ),
        ));
    }

    let mut append_uris: Vec<String> = Vec::new();
    let mut to_delete_uris: HashSet<String> = HashSet::new();

    for row in source_all_occs {
        if !move_occ_ids.contains(&row.occ) {
            continue;
        }
        if row.kind == ItemKind::Local {
            return Err(SpotiError::new(
                ErrorCode::ELocalUnrepresentable,
                format!(
                    "occurrence `{}` is a `spotify:local:` item that the Web API cannot address or restore",
                    row.occ
                ),
            ));
        }
        if matches!(row.kind, ItemKind::Track | ItemKind::Episode)
            && let Some(uri) = row.uri.as_deref().filter(|u| !u.is_empty())
        {
            append_uris.push(uri.to_owned());
            to_delete_uris.insert(uri.to_owned());
        }
    }

    if append_uris.is_empty() {
        return Err(SpotiError::new(
            ErrorCode::EBadArg,
            "no movable track or episode URIs in selection",
        ));
    }

    let mut survived_dups: Vec<(usize, String)> = Vec::new();
    let mut final_index = 0usize;
    for row in source_all_occs {
        let is_moved_and_deleted = move_occ_ids.contains(&row.occ)
            && matches!(row.kind, ItemKind::Track | ItemKind::Episode)
            && row.uri.as_deref().is_some_and(|u| !u.is_empty());
        if is_moved_and_deleted {
            continue;
        }
        if let Some(uri) = row.uri.as_deref().filter(|u| !u.is_empty())
            && to_delete_uris.contains(uri)
        {
            survived_dups.push((final_index, uri.to_owned()));
        }
        final_index += 1;
    }

    let moved_count = append_uris.len();
    let mut steps = Vec::new();
    let mut calls = 0usize;

    let append_batches = append_uris.len().div_ceil(PLAYLIST_ITEMS_WRITE_LIMIT);
    calls += append_batches * 2;
    steps.push(PlanStep::AppendItemsToPlaylist {
        playlist_id: target.id.clone(),
        expected_snapshot: target.snapshot_id.clone(),
        base_len: target_current_len,
        uris: append_uris,
        api_batches: append_batches,
    });

    let mut sorted_delete_uris: Vec<String> = to_delete_uris.into_iter().collect();
    sorted_delete_uris.sort();
    calls += sorted_delete_uris
        .len()
        .div_ceil(PLAYLIST_ITEMS_WRITE_LIMIT);
    steps.push(PlanStep::DeleteUriFromPlaylist {
        playlist_id: source.id.clone(),
        expected_snapshot: source.snapshot_id.clone(),
        uris: sorted_delete_uris,
    });

    if !survived_dups.is_empty() {
        calls += survived_dups.len();
        steps.push(PlanStep::ReinsertSurvivedDuplicates {
            playlist_id: source.id.clone(),
            items: survived_dups,
        });
    }

    let accounting = ConservationAccounting {
        input_occurrences: source_all_occs.len(),
        assigned_occurrences: moved_count,
        held_in_source: source_all_occs.len().saturating_sub(moved_count),
        source_removals: moved_count,
        orphaned_tracks: 0,
        local_preserved: source_all_occs
            .iter()
            .filter(|r| r.kind == ItemKind::Local)
            .count(),
        estimated_api_calls: calls,
    };
    let digest = PlanDigest::compute(&(&steps, &accounting)).0;

    Ok(CompiledPlan {
        plan_id: plan_id.to_owned(),
        digest,
        risk: "move_items".to_owned(),
        source: source.short_ref.clone(),
        accounting,
        steps,
    })
}

/// Compiles a metadata-update plan for a playlist (name, description, and/or public visibility),
/// recording previous values so `compile_undo_plan` can restore them cleanly.
pub fn compile_rename_playlist_plan(
    plan_id: &str,
    playlist: &PlaylistRecord,
    new_name: Option<&str>,
    new_description: Option<&str>,
    new_public: Option<bool>,
) -> Result<CompiledPlan> {
    if new_name.is_none() && new_description.is_none() && new_public.is_none() {
        return Err(SpotiError::new(
            ErrorCode::EBadArg,
            "rename requires at least one of name, description, or public visibility",
        ));
    }
    let normalized_name = match new_name {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(SpotiError::new(
                    ErrorCode::EBadArg,
                    "playlist name must not be empty",
                ));
            }
            Some(trimmed.to_owned())
        }
        None => None,
    };

    let steps = vec![PlanStep::UpdatePlaylistDetails {
        playlist_id: playlist.id.clone(),
        name: normalized_name,
        description: new_description.map(str::to_owned),
        public: new_public,
        prev_name: Some(playlist.name.clone()),
        prev_description: Some(playlist.description.clone()),
        prev_public: playlist.public,
    }];
    let item_count = playlist.item_count.unwrap_or(0);
    let accounting = ConservationAccounting {
        input_occurrences: item_count,
        assigned_occurrences: 0,
        held_in_source: item_count,
        source_removals: 0,
        orphaned_tracks: 0,
        local_preserved: 0,
        estimated_api_calls: 1,
    };
    let digest = PlanDigest::compute(&(&steps, &accounting)).0;

    Ok(CompiledPlan {
        plan_id: plan_id.to_owned(),
        digest,
        risk: "rename".to_owned(),
        source: playlist.short_ref.clone(),
        accounting,
        steps,
    })
}

/// Compiles an occurrence-accurate removal plan on `[A, B, A]` playlists:
/// - Enforces Conservation of Music (`E_WOULD_ORPHAN`) when removing the last copy of a track.
/// - Because Spotify's `DELETE /playlists/{id}/items` deletes *all* occurrences of a URI,
///   removing only `v1/2` (`A`) while keeping `v1/0` (`A`) journals an explicit positional
///   re-insert for surviving occurrences of that URI.
pub fn compile_remove_occurrences_plan<S: std::hash::BuildHasher>(
    plan_id: &str,
    playlist: &PlaylistRecord,
    all_occurrences: &[OccurrenceRow],
    remove_occ_ids: &HashSet<String, S>,
    orphan_policy: OrphanPolicy,
) -> Result<CompiledPlan> {
    let known_occs: HashSet<&str> = all_occurrences.iter().map(|r| r.occ.as_str()).collect();
    if let Some(missing) = remove_occ_ids
        .iter()
        .filter(|id| !known_occs.contains(id.as_str()))
        .min()
    {
        return Err(SpotiError::new(
            ErrorCode::ENotFound,
            format!(
                "occurrence `{missing}` not found in playlist `{}`",
                playlist.short_ref
            ),
        ));
    }

    let mut to_remove_uris: HashSet<String> = HashSet::new();
    let mut orphan_uris: Vec<String> = Vec::new();
    let mut removed_count = 0usize;

    for row in all_occurrences {
        if !remove_occ_ids.contains(&row.occ) {
            continue;
        }
        if row.kind == ItemKind::Local {
            return Err(SpotiError::new(
                ErrorCode::ELocalUnrepresentable,
                format!(
                    "occurrence `{}` is a `spotify:local:` item that the Web API cannot address or restore",
                    row.occ
                ),
            ));
        }
        if let Some(uri) = row.uri.as_deref().filter(|u| !u.is_empty()) {
            removed_count += 1;
            to_remove_uris.insert(uri.to_owned());

            let remaining_same_pl = all_occurrences.iter().any(|other| {
                !remove_occ_ids.contains(&other.occ) && other.uri.as_deref() == Some(uri)
            });
            if !remaining_same_pl
                && !row.liked
                && row.playlist_count <= 1
                && !orphan_uris.iter().any(|u| u == uri)
            {
                orphan_uris.push(uri.to_owned());
            }
        }
    }

    if !orphan_uris.is_empty() && orphan_policy == OrphanPolicy::Forbid {
        return Err(SpotiError::new(
            ErrorCode::EWouldOrphan,
            format!(
                "plan would orphan {} unique track(s) present nowhere else in your playlists or Liked Songs",
                orphan_uris.len()
            ),
        )
        .with_fix("pass `--orphans liked` to salvage into Liked Songs first, or `--orphans allow`"));
    }

    let mut steps = Vec::new();
    let mut calls = 0usize;

    if !orphan_uris.is_empty() && orphan_policy == OrphanPolicy::SalvageToLiked {
        let batches = orphan_uris.len().div_ceil(LIBRARY_URIS_BATCH_LIMIT);
        calls += batches;
        steps.push(PlanStep::SaveToLiked {
            uris: orphan_uris.clone(),
            api_batches: batches,
        });
    }

    if !to_remove_uris.is_empty() {
        // Detect surviving duplicate occurrences whose URI is in `to_remove_uris`.
        let mut survived_dups: Vec<(usize, String)> = Vec::new();
        let mut final_index = 0usize;
        for row in all_occurrences {
            let is_removed = remove_occ_ids.contains(&row.occ)
                && row.uri.as_deref().is_some_and(|u| !u.is_empty());
            if is_removed {
                continue;
            }
            if let Some(uri) = row.uri.as_deref().filter(|u| !u.is_empty())
                && to_remove_uris.contains(uri)
            {
                survived_dups.push((final_index, uri.to_owned()));
            }
            final_index += 1;
        }

        let mut sorted_uris: Vec<String> = to_remove_uris.into_iter().collect();
        sorted_uris.sort();
        calls += sorted_uris.len().div_ceil(PLAYLIST_ITEMS_WRITE_LIMIT);
        steps.push(PlanStep::DeleteUriFromPlaylist {
            playlist_id: playlist.id.clone(),
            expected_snapshot: playlist.snapshot_id.clone(),
            uris: sorted_uris,
        });

        if !survived_dups.is_empty() {
            calls += survived_dups.len();
            steps.push(PlanStep::ReinsertSurvivedDuplicates {
                playlist_id: playlist.id.clone(),
                items: survived_dups,
            });
        }
    }

    let orphaned_tracks = if orphan_policy == OrphanPolicy::Allow {
        orphan_uris.len()
    } else {
        0
    };
    let accounting = ConservationAccounting {
        input_occurrences: all_occurrences.len(),
        assigned_occurrences: all_occurrences.len().saturating_sub(removed_count),
        held_in_source: all_occurrences.len().saturating_sub(removed_count),
        source_removals: removed_count,
        orphaned_tracks,
        local_preserved: all_occurrences
            .iter()
            .filter(|r| r.kind == ItemKind::Local)
            .count(),
        estimated_api_calls: calls,
    };
    let digest = PlanDigest::compute(&(&steps, &accounting)).0;

    Ok(CompiledPlan {
        plan_id: plan_id.to_owned(),
        digest,
        risk: "destructive".to_owned(),
        source: playlist.short_ref.clone(),
        accounting,
        steps,
    })
}

/// Compiles a plan that unfollows one or more playlists.
///
/// A track is orphaned when it is not in Liked Songs and every mirrored playlist holding it is
/// in the unfollow set, so the guard holds across the whole set, not per playlist. With
/// [`OrphanPolicy::SalvageToLiked`] orphans are saved to Liked Songs before any unfollow.
/// Unfollowed playlists keep their items on Spotify; `run undo` re-follows them.
pub fn compile_unfollow_plan(
    plan_id: &str,
    targets: &[(PlaylistRecord, Vec<OccurrenceRow>)],
    orphan_policy: OrphanPolicy,
) -> Result<CompiledPlan> {
    let mut seen_playlists: HashSet<&str> = HashSet::new();
    let unique_targets: Vec<&(PlaylistRecord, Vec<OccurrenceRow>)> = targets
        .iter()
        .filter(|(pl, _)| seen_playlists.insert(pl.id.as_str()))
        .collect();
    if unique_targets.is_empty() {
        return Err(SpotiError::new(
            ErrorCode::EBadArg,
            "unfollow needs at least one playlist",
        ));
    }

    // uri -> (target playlists holding it, mirrored playlists holding it, liked)
    let mut holders: BTreeMap<&str, (HashSet<&str>, usize, bool)> = BTreeMap::new();
    let mut input_occurrences = 0usize;
    let mut local_preserved = 0usize;
    for (pl, rows) in &unique_targets {
        input_occurrences += rows.len();
        for row in rows {
            if row.kind == ItemKind::Local {
                local_preserved += 1;
                continue;
            }
            if row.kind != ItemKind::Track {
                continue;
            }
            if let Some(uri) = row.uri.as_deref() {
                let entry = holders.entry(uri).or_insert((HashSet::new(), 0, false));
                entry.0.insert(pl.id.as_str());
                entry.1 = entry.1.max(row.playlist_count);
                entry.2 |= row.liked;
            }
        }
    }
    let orphan_uris: Vec<String> = holders
        .iter()
        .filter(|(_, (in_targets, mirrored, liked))| !*liked && *mirrored <= in_targets.len())
        .map(|(uri, _)| (*uri).to_owned())
        .collect();

    if !orphan_uris.is_empty() && orphan_policy == OrphanPolicy::Forbid {
        return Err(SpotiError::new(
            ErrorCode::EWouldOrphan,
            format!(
                "unfollowing would leave {} track(s) in none of your other playlists or Liked Songs",
                orphan_uris.len()
            ),
        )
        .with_fix("pass `--orphans liked` to save them to Liked Songs first, or `--orphans allow`"));
    }

    let mut steps = Vec::new();
    let mut calls = 0usize;
    if !orphan_uris.is_empty() && orphan_policy == OrphanPolicy::SalvageToLiked {
        let batches = orphan_uris.len().div_ceil(LIBRARY_URIS_BATCH_LIMIT);
        calls += batches;
        steps.push(PlanStep::SaveToLiked {
            uris: orphan_uris.clone(),
            api_batches: batches,
        });
    }
    calls += unique_targets.len().div_ceil(LIBRARY_URIS_BATCH_LIMIT);
    for (pl, _) in &unique_targets {
        steps.push(PlanStep::UnfollowPlaylist {
            playlist_id: pl.id.clone(),
            uri: format!("spotify:playlist:{}", pl.id),
        });
    }

    let accounting = ConservationAccounting {
        input_occurrences,
        assigned_occurrences: 0,
        held_in_source: input_occurrences,
        source_removals: 0,
        orphaned_tracks: if orphan_policy == OrphanPolicy::Allow {
            orphan_uris.len()
        } else {
            0
        },
        local_preserved,
        estimated_api_calls: calls,
    };
    let digest = PlanDigest::compute(&(&steps, &accounting)).0;
    Ok(CompiledPlan {
        plan_id: plan_id.to_owned(),
        digest,
        risk: "unfollow".to_owned(),
        source: unique_targets
            .iter()
            .map(|(pl, _)| pl.short_ref.as_str())
            .collect::<Vec<_>>()
            .join(","),
        accounting,
        steps,
    })
}

pub fn compile_lis_sort_plan(
    plan_id: &str,
    playlist: &PlaylistRecord,
    current: &[OccurrenceRow],
    desired_occ_order: &[String],
) -> Result<CompiledPlan> {
    let cur_ids: Vec<String> = current.iter().map(|r| r.occ.clone()).collect();
    let moves = compute_lis_range_moves(&cur_ids, desired_occ_order).ok_or_else(|| {
        SpotiError::new(
            ErrorCode::EBadArg,
            "desired sort order is not a permutation of the current playlist occurrences",
        )
    })?;

    let calls = moves.len();
    let steps = vec![PlanStep::LisRangeReorder {
        playlist_id: playlist.id.clone(),
        expected_snapshot: playlist.snapshot_id.clone(),
        moves,
    }];
    let accounting = ConservationAccounting {
        input_occurrences: current.len(),
        assigned_occurrences: current.len(),
        held_in_source: current.len(),
        source_removals: 0,
        orphaned_tracks: 0,
        local_preserved: current.iter().filter(|r| r.kind == ItemKind::Local).count(),
        estimated_api_calls: calls,
    };
    let digest = PlanDigest::compute(&(&steps, &accounting)).0;

    Ok(CompiledPlan {
        plan_id: plan_id.to_owned(),
        digest,
        risk: "reorder_lis".to_owned(),
        source: playlist.short_ref.clone(),
        accounting,
        steps,
    })
}

/// Each library batch is a separate checkpoint, including the last partial batch.
pub fn library_plan(
    plan_id: &str,
    source: &str,
    risk: &str,
    steps: Vec<PlanStep>,
    held: usize,
) -> Result<CompiledPlan> {
    let mut n = 0;
    for step in &steps {
        let uris = match step {
            PlanStep::UnlikeTracks { uris, homes, .. } if uris.len() == homes.len() => uris,
            PlanStep::SaveAlbums { uris }
            | PlanStep::UnsaveAlbums { uris }
            | PlanStep::SaveToLiked { uris, .. } => uris,
            _ => return Err(SpotiError::new(ErrorCode::EBadArg, "invalid library step")),
        };
        if uris.is_empty() || uris.len() > LIBRARY_URIS_BATCH_LIMIT {
            return Err(SpotiError::new(
                ErrorCode::EBadArg,
                "invalid library batch size",
            ));
        }
        n += uris.len();
    }
    if n == 0 {
        return Err(SpotiError::new(
            ErrorCode::EBadArg,
            "no eligible library changes",
        ));
    }
    let accounting = ConservationAccounting {
        input_occurrences: n + held,
        assigned_occurrences: n,
        held_in_source: held,
        source_removals: if risk == "unlike" { n } else { 0 },
        orphaned_tracks: 0,
        local_preserved: 0,
        estimated_api_calls: steps.len(),
    };
    Ok(CompiledPlan {
        plan_id: plan_id.to_owned(),
        digest: PlanDigest::compute(&(&steps, &accounting)).0,
        risk: risk.to_owned(),
        source: source.to_owned(),
        accounting,
        steps,
    })
}

pub fn verify_expected_digest(plan: &CompiledPlan, expected_digest: &str) -> Result<()> {
    if plan.digest == expected_digest
        && PlanDigest::compute(&(&plan.steps, &plan.accounting)).0 == expected_digest
    {
        Ok(())
    } else {
        Err(SpotiError::new(
            ErrorCode::EExpectMismatch,
            format!(
                "plan `{}` digest mismatch: expected `{}`, plan has `{}`",
                plan.plan_id, expected_digest, plan.digest
            ),
        )
        .with_fix(format!(
            "spoticli plan apply {} --expect {}",
            plan.plan_id, plan.digest
        )))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum StepState {
    Pending,
    InFlight,
    Confirmed { snapshot_id: Option<String> },
    Failed { code: ErrorCode, message: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    Partial,
    Completed,
    Undone,
}

impl RunStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Partial => "partial",
            Self::Completed => "completed",
            Self::Undone => "undone",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StepProgress {
    pub completed_units: usize,
    pub last_snapshot: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    pub run_id: String,
    pub plan_id: String,
    pub plan_digest: String,
    pub status: RunStatus,
    pub resolved_refs: BTreeMap<String, String>,
    pub step_states: Vec<StepState>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub step_progress: BTreeMap<usize, StepProgress>,
    /// Only URIs absent before this run may be removed by album undo.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub new_albums: BTreeMap<usize, Vec<String>>,
}

impl RunRecord {
    pub fn new(run_id: impl Into<String>, plan: &CompiledPlan) -> Self {
        Self {
            run_id: run_id.into(),
            plan_id: plan.plan_id.clone(),
            plan_digest: plan.digest.clone(),
            status: RunStatus::Running,
            resolved_refs: BTreeMap::new(),
            step_states: vec![StepState::Pending; plan.steps.len()],
            step_progress: BTreeMap::new(),
            new_albums: BTreeMap::new(),
        }
    }
}

/// Async transport boundary between the `spoticli-tx` execution engine and Spotify Web API
/// mutations so live clients and fault-injecting test doubles plug in cleanly.
pub trait RemotePort {
    /// Lists owned playlists as `(playlist_id, name, description)`.
    fn list_owned_playlists(
        &mut self,
    ) -> impl Future<Output = Result<Vec<(String, String, String)>>>;

    /// Creates a private playlist and returns its real `playlist_id`.
    fn create_private_playlist(
        &mut self,
        name: &str,
        description: &str,
    ) -> impl Future<Output = Result<String>>;

    /// Updates a playlist's description (used to clear temporary idempotency markers).
    fn update_playlist_description(
        &mut self,
        playlist_id: &str,
        description: &str,
    ) -> impl Future<Output = Result<()>>;

    /// Updates one or more playlist metadata fields (name, description, public visibility).
    fn update_playlist_details(
        &mut self,
        playlist_id: &str,
        name: Option<&str>,
        description: Option<&str>,
        public: Option<bool>,
    ) -> impl Future<Output = Result<()>>;

    /// Fetches a playlist's current `(snapshot_id, ordered_slots)`, where `None` preserves an
    /// `Unavailable` (`item: null`) slot so playlist indices never shift.
    fn fetch_playlist_state(
        &mut self,
        playlist_id: &str,
    ) -> impl Future<Output = Result<(Option<String>, Vec<Option<String>>)>>;

    /// Appends up to `PLAYLIST_ITEMS_WRITE_LIMIT` URIs to a playlist and returns the new snapshot.
    fn append_uris(
        &mut self,
        playlist_id: &str,
        uris: &[String],
    ) -> impl Future<Output = Result<Option<String>>>;

    /// Saves up to `LIBRARY_URIS_BATCH_LIMIT` URIs into Liked Songs / library.
    fn save_liked(&mut self, uris: &[String]) -> impl Future<Output = Result<()>>;

    fn library_contains(&mut self, uris: &[String]) -> impl Future<Output = Result<Vec<bool>>>;

    /// Deletes all occurrences of `uris` from a playlist, guarded by `expected_snapshot`.
    fn delete_uris(
        &mut self,
        playlist_id: &str,
        expected_snapshot: Option<&str>,
        uris: &[String],
    ) -> impl Future<Output = Result<Option<String>>>;

    /// Inserts a single URI at `pos` inside a playlist and returns the new snapshot.
    fn insert_uri_at(
        &mut self,
        playlist_id: &str,
        pos: usize,
        uri: &str,
    ) -> impl Future<Output = Result<Option<String>>>;

    /// Applies one `RangeMove` on a playlist, guarded by `expected_snapshot`.
    fn range_move(
        &mut self,
        playlist_id: &str,
        expected_snapshot: Option<&str>,
        mv: &RangeMove,
    ) -> impl Future<Output = Result<Option<String>>>;

    /// Unfollows a playlist/library URI via `DELETE /me/library`.
    fn unfollow_uri(&mut self, uri: &str) -> impl Future<Output = Result<()>>;

    /// Unfollows up to `LIBRARY_URIS_BATCH_LIMIT` playlist/library URIs in one batch.
    fn unfollow_uris(&mut self, uris: &[String]) -> impl Future<Output = Result<()>> {
        async move {
            for uri in uris {
                self.unfollow_uri(uri).await?;
            }
            Ok(())
        }
    }

    /// Follows a playlist/library URI via `PUT /me/library`.
    fn follow_uri(&mut self, uri: &str) -> impl Future<Output = Result<()>>;

    /// Follows up to `LIBRARY_URIS_BATCH_LIMIT` playlist/library URIs in one batch.
    fn follow_uris(&mut self, uris: &[String]) -> impl Future<Output = Result<()>> {
        async move {
            for uri in uris {
                self.follow_uri(uri).await?;
            }
            Ok(())
        }
    }
}

/// A plan cannot retire a required home or delete the exact track it relies on.
pub fn check_home_retirements(plan: &CompiledPlan) -> Result<()> {
    let mut retired = HashSet::new();
    let mut removed = HashSet::new();
    for step in &plan.steps {
        match step {
            PlanStep::UnfollowPlaylist { playlist_id, uri } => {
                retired.insert(format!("spotify:playlist:{playlist_id}"));
                retired.insert(uri.clone());
            }
            PlanStep::UnsaveAlbums { uris } => retired.extend(uris.iter().cloned()),
            PlanStep::DeleteUriFromPlaylist {
                playlist_id, uris, ..
            } => {
                removed.extend(uris.iter().map(|uri| (playlist_id.as_str(), uri)));
            }
            _ => {}
        }
    }
    for step in &plan.steps {
        if let PlanStep::UnlikeTracks { uris, homes, .. } = step
            && (uris.len() != homes.len()
                || uris.iter().zip(homes).any(|(track, home)| {
                    retired.contains(home)
                        || home
                            .strip_prefix("spotify:playlist:")
                            .is_some_and(|id| removed.contains(&(id, track)))
                }))
        {
            return Err(SpotiError::new(
                ErrorCode::EWouldOrphan,
                "plan removes or lacks a required home",
            ));
        }
    }
    Ok(())
}

/// Check every pending batch before the first deletion.
async fn verify_homes(
    plan: &CompiledPlan,
    run: &RunRecord,
    port: &mut impl RemotePort,
) -> Result<()> {
    let mut playlists = BTreeMap::<&str, Vec<&String>>::new();
    let mut albums = HashSet::new();
    check_home_retirements(plan)?;
    for (step, state) in plan.steps.iter().zip(&run.step_states) {
        match step {
            PlanStep::UnlikeTracks { uris, homes, .. }
                if !matches!(state, StepState::Confirmed { .. }) =>
            {
                for (track, home) in uris.iter().zip(homes) {
                    if let Some(id) = home.strip_prefix("spotify:playlist:") {
                        playlists.entry(id).or_default().push(track);
                    } else if home.starts_with("spotify:album:") {
                        albums.insert(home.clone());
                    } else {
                        return Err(SpotiError::new(ErrorCode::EWouldOrphan, "invalid home"));
                    }
                }
            }
            _ => {}
        }
    }
    if !albums.is_empty() {
        let uris: Vec<_> = albums.into_iter().collect();
        let flags = port.library_contains(&uris).await?;
        if flags.len() != uris.len() || flags.contains(&false) {
            return Err(SpotiError::new(
                ErrorCode::EWouldOrphan,
                "required album is no longer saved",
            ));
        }
    }
    if !playlists.is_empty() {
        let owned = port.list_owned_playlists().await?;
        for (id, required) in playlists {
            if !owned.iter().any(|(pid, _, _)| pid == id) {
                return Err(SpotiError::new(
                    ErrorCode::EWouldOrphan,
                    format!("playlist {id} is no longer owned"),
                ));
            }
            let (_, slots) = port.fetch_playlist_state(id).await?;
            let actual: HashSet<_> = slots.into_iter().flatten().collect();
            if required.iter().any(|uri| !actual.contains(*uri)) {
                return Err(SpotiError::new(
                    ErrorCode::EWouldOrphan,
                    format!("playlist {id} lost a required track"),
                ));
            }
        }
    }
    Ok(())
}

/// Executes or resumes a `CompiledPlan` against `port`, updating `run` in place so any network
/// drop, verification failure, or snapshot conflict leaves a durable `RunStatus::Partial` ledger
/// that can be safely resumed without creating duplicate playlists or duplicate tracks.
pub async fn execute_or_resume_plan(
    run: &mut RunRecord,
    plan: &CompiledPlan,
    port: &mut impl RemotePort,
) -> Result<()> {
    if run.plan_id != plan.plan_id || run.plan_digest != plan.digest {
        return Err(SpotiError::new(
            ErrorCode::EExpectMismatch,
            format!(
                "run `{}` targets plan `{}` (`{}`), not `{}` (`{}`)",
                run.run_id, run.plan_id, run.plan_digest, plan.plan_id, plan.digest
            ),
        ));
    }
    if run.step_states.len() != plan.steps.len() {
        return Err(SpotiError::new(
            ErrorCode::EExpectMismatch,
            format!(
                "run `{}` tracks {} step(s), but plan `{}` has {} step(s)",
                run.run_id,
                run.step_states.len(),
                plan.plan_id,
                plan.steps.len()
            ),
        ));
    }
    if run.status == RunStatus::Undone {
        return Err(SpotiError::new(
            ErrorCode::EBadArg,
            format!(
                "run `{}` was already undone and cannot be resumed",
                run.run_id
            ),
        ));
    }

    if let Err(err) = verify_homes(plan, run, port).await {
        run.status = RunStatus::Partial;
        return Err(err);
    }
    run.status = RunStatus::Running;

    let mut step_idx = 0usize;
    while step_idx < plan.steps.len() {
        if matches!(run.step_states[step_idx], StepState::Confirmed { .. }) {
            step_idx += 1;
            continue;
        }

        if matches!(
            plan.steps[step_idx],
            PlanStep::UnfollowPlaylist { .. } | PlanStep::FollowPlaylist { .. }
        ) {
            let is_unfollow = matches!(plan.steps[step_idx], PlanStep::UnfollowPlaylist { .. });
            let (batch_indices, batch_uris, next_idx) =
                match collect_playlist_uri_batch(plan, run, step_idx, is_unfollow) {
                    Ok(batch) => batch,
                    Err(err) => {
                        run.step_states[step_idx] = StepState::Failed {
                            code: err.code,
                            message: err.message.clone(),
                        };
                        run.status = RunStatus::Partial;
                        return Err(err);
                    }
                };

            for &idx in &batch_indices {
                run.step_states[idx] = StepState::InFlight;
            }
            let res = if is_unfollow {
                port.unfollow_uris(&batch_uris).await
            } else {
                port.follow_uris(&batch_uris).await
            };
            match res {
                Ok(()) => {
                    for &idx in &batch_indices {
                        run.step_states[idx] = StepState::Confirmed { snapshot_id: None };
                    }
                    step_idx = next_idx;
                    continue;
                }
                Err(err) => {
                    for &idx in &batch_indices {
                        run.step_states[idx] = StepState::Failed {
                            code: err.code,
                            message: err.message.clone(),
                        };
                    }
                    run.status = RunStatus::Partial;
                    return Err(err);
                }
            }
        }

        run.step_states[step_idx] = StepState::InFlight;

        match execute_step(
            step_idx,
            &plan.steps[step_idx],
            &mut run.resolved_refs,
            &mut run.step_progress,
            &mut run.new_albums,
            port,
        )
        .await
        {
            Ok(snapshot_id) => {
                run.step_states[step_idx] = StepState::Confirmed { snapshot_id };
                step_idx += 1;
            }
            Err(err) => {
                run.step_states[step_idx] = StepState::Failed {
                    code: err.code,
                    message: err.message.clone(),
                };
                run.status = RunStatus::Partial;
                return Err(err);
            }
        }
    }

    run.status = RunStatus::Completed;
    Ok(())
}

fn resolve_playlist_uri(
    playlist_id: &str,
    uri: &str,
    resolved_refs: &BTreeMap<String, String>,
) -> Result<String> {
    if uri.is_empty() || uri.starts_with("new:") {
        let resolved_id = resolve_ref(playlist_id, resolved_refs)?;
        Ok(format!("spotify:playlist:{resolved_id}"))
    } else {
        Ok(uri.to_owned())
    }
}

fn collect_playlist_uri_batch(
    plan: &CompiledPlan,
    run: &RunRecord,
    start_idx: usize,
    is_unfollow: bool,
) -> Result<(Vec<usize>, Vec<String>, usize)> {
    let mut batch_indices = Vec::new();
    let mut batch_uris = Vec::new();
    let mut j = start_idx;
    while j < plan.steps.len() && batch_indices.len() < LIBRARY_URIS_BATCH_LIMIT {
        if matches!(run.step_states[j], StepState::Confirmed { .. }) {
            break;
        }
        let ((PlanStep::UnfollowPlaylist { playlist_id, uri }, true)
        | (PlanStep::FollowPlaylist { playlist_id, uri }, false)) = (&plan.steps[j], is_unfollow)
        else {
            break;
        };
        match resolve_playlist_uri(playlist_id, uri, &run.resolved_refs) {
            Ok(target_uri) => {
                batch_indices.push(j);
                batch_uris.push(target_uri);
                j += 1;
            }
            Err(err) if batch_indices.is_empty() => return Err(err),
            Err(_) => break,
        }
    }
    Ok((batch_indices, batch_uris, j))
}

fn slots_match_uris(slots: &[Option<String>], uris: &[String]) -> bool {
    slots.len() == uris.len()
        && slots
            .iter()
            .zip(uris.iter())
            .all(|(slot, uri)| slot.as_deref() == Some(uri.as_str()))
}

async fn execute_step(
    step_idx: usize,
    step: &PlanStep,
    resolved_refs: &mut BTreeMap<String, String>,
    step_progress: &mut BTreeMap<usize, StepProgress>,
    new_albums: &mut BTreeMap<usize, Vec<String>>,
    port: &mut impl RemotePort,
) -> Result<Option<String>> {
    match step {
        PlanStep::CreatePrivatePlaylist {
            temp_ref,
            name,
            idempotency_marker,
        } => {
            let playlist_id = if let Some(existing_id) = resolved_refs.get(temp_ref).cloned() {
                existing_id
            } else {
                let owned = port.list_owned_playlists().await?;
                let existing = if idempotency_marker.is_empty() {
                    None
                } else {
                    owned
                        .into_iter()
                        .find(|(_, _, desc)| desc.contains(idempotency_marker.as_str()))
                        .map(|(id, _, _)| id)
                };
                let id = match existing {
                    Some(id) => id,
                    None => {
                        port.create_private_playlist(name, idempotency_marker)
                            .await?
                    }
                };
                resolved_refs.insert(temp_ref.clone(), id.clone());
                id
            };
            port.update_playlist_description(&playlist_id, "").await?;
            Ok(None)
        }
        PlanStep::AddItemsAndVerify { target, uris, .. } => {
            let playlist_id = resolve_ref(target, resolved_refs)?.to_owned();
            let (mut latest_snapshot, ordered_slots) =
                port.fetch_playlist_state(&playlist_id).await?;
            if ordered_slots.len() > uris.len()
                || !slots_match_uris(&ordered_slots, &uris[..ordered_slots.len()])
            {
                return Err(SpotiError::new(
                    ErrorCode::EVerifyFailed,
                    format!(
                        "playlist `{playlist_id}` has {} existing item(s) that do not form a prefix of the {} planned URI(s)",
                        ordered_slots.len(),
                        uris.len()
                    ),
                ));
            }

            let remaining = &uris[ordered_slots.len()..];
            if !remaining.is_empty() {
                for chunk in remaining.chunks(PLAYLIST_ITEMS_WRITE_LIMIT) {
                    let next_snap = port.append_uris(&playlist_id, chunk).await?;
                    if next_snap.is_some() {
                        latest_snapshot = next_snap;
                    }
                }
                let (final_snapshot, final_slots) = port.fetch_playlist_state(&playlist_id).await?;
                if !slots_match_uris(&final_slots, uris) {
                    return Err(SpotiError::new(
                        ErrorCode::EVerifyFailed,
                        format!(
                            "post-write readback mismatch on playlist `{playlist_id}`: expected {} URI(s), observed {}",
                            uris.len(),
                            final_slots.len()
                        ),
                    ));
                }
                if final_snapshot.is_some() {
                    latest_snapshot = final_snapshot;
                }
            }
            Ok(latest_snapshot)
        }
        PlanStep::AppendItemsToPlaylist {
            playlist_id,
            expected_snapshot,
            base_len,
            uris,
            ..
        } => {
            let resolved_pl = resolve_ref(playlist_id, resolved_refs)?.to_owned();
            let expected_final_len = base_len.checked_add(uris.len()).ok_or_else(|| {
                SpotiError::new(ErrorCode::EVerifyFailed, "append target length overflow")
            })?;
            let (mut latest_snapshot, ordered_slots) =
                port.fetch_playlist_state(&resolved_pl).await?;
            if ordered_slots.len() < *base_len || ordered_slots.len() > expected_final_len {
                return Err(SpotiError::new(
                    ErrorCode::EVerifyFailed,
                    format!(
                        "playlist `{resolved_pl}` has {} item(s), outside expected append range {}..={expected_final_len}",
                        ordered_slots.len(),
                        base_len
                    ),
                ));
            }
            let already_appended = ordered_slots.len() - *base_len;
            if already_appended == 0
                && let Some(expected) = expected_snapshot.as_deref()
                && latest_snapshot.as_deref() != Some(expected)
            {
                return Err(SpotiError::new(
                    ErrorCode::ESnapshotConflict,
                    format!(
                        "playlist `{resolved_pl}` snapshot conflict: expected `{expected}`, live is `{}`",
                        latest_snapshot.as_deref().unwrap_or("<none>")
                    ),
                )
                .with_fix("spoticli sync && recompile plan"));
            }
            if !slots_match_uris(&ordered_slots[*base_len..], &uris[..already_appended]) {
                return Err(SpotiError::new(
                    ErrorCode::EVerifyFailed,
                    format!(
                        "playlist `{resolved_pl}` tail ({already_appended} item(s) after base {base_len}) does not match planned append prefix"
                    ),
                ));
            }

            let remaining = &uris[already_appended..];
            if !remaining.is_empty() {
                for chunk in remaining.chunks(PLAYLIST_ITEMS_WRITE_LIMIT) {
                    let next_snap = port.append_uris(&resolved_pl, chunk).await?;
                    if next_snap.is_some() {
                        latest_snapshot = next_snap;
                    }
                }
                let (final_snapshot, final_slots) = port.fetch_playlist_state(&resolved_pl).await?;
                if final_slots.len() != expected_final_len
                    || !slots_match_uris(&final_slots[*base_len..], uris)
                {
                    return Err(SpotiError::new(
                        ErrorCode::EVerifyFailed,
                        format!(
                            "post-write readback mismatch on playlist `{resolved_pl}`: expected {expected_final_len} total item(s) ending with {} URI(s), observed {}",
                            uris.len(),
                            final_slots.len()
                        ),
                    ));
                }
                if final_snapshot.is_some() {
                    latest_snapshot = final_snapshot;
                }
            }
            Ok(latest_snapshot)
        }
        PlanStep::UpdatePlaylistDetails {
            playlist_id,
            name,
            description,
            public,
            ..
        } => {
            let resolved_pl = resolve_ref(playlist_id, resolved_refs)?.to_owned();
            port.update_playlist_details(
                &resolved_pl,
                name.as_deref(),
                description.as_deref(),
                *public,
            )
            .await?;
            Ok(None)
        }
        PlanStep::SaveAlbums { uris } => {
            let flags = port.library_contains(uris).await?;
            let missing: Vec<_> = uris
                .iter()
                .zip(flags)
                .filter(|(_, present)| !present)
                .map(|(uri, _)| uri.clone())
                .collect();
            new_albums
                .entry(step_idx)
                .or_insert_with(|| missing.clone());
            if !missing.is_empty() {
                port.follow_uris(&missing).await?;
                if port.library_contains(uris).await?.contains(&false) {
                    return Err(SpotiError::new(
                        ErrorCode::EVerifyFailed,
                        "album save not confirmed",
                    ));
                }
            }
            Ok(None)
        }
        PlanStep::UnlikeTracks { uris, .. } | PlanStep::UnsaveAlbums { uris } => {
            port.unfollow_uris(uris).await?;
            Ok(None)
        }
        PlanStep::SaveToLiked { uris, .. } => {
            for chunk in uris.chunks(LIBRARY_URIS_BATCH_LIMIT) {
                port.save_liked(chunk).await?;
            }
            Ok(None)
        }
        PlanStep::DeleteUriFromPlaylist {
            playlist_id,
            expected_snapshot,
            uris,
        } => {
            let resolved_pl = resolve_ref(playlist_id, resolved_refs)?.to_owned();
            let progress = step_progress.get(&step_idx).cloned().unwrap_or_default();
            let verify_snap = if progress.completed_units > 0 {
                progress.last_snapshot.as_deref()
            } else {
                expected_snapshot.as_deref()
            };
            let mut current_snapshot =
                verify_live_snapshot(&resolved_pl, verify_snap, port).await?;
            for (chunk_idx, chunk) in uris
                .chunks(PLAYLIST_ITEMS_WRITE_LIMIT)
                .enumerate()
                .skip(progress.completed_units)
            {
                let next_snap = port
                    .delete_uris(&resolved_pl, current_snapshot.as_deref(), chunk)
                    .await?;
                if next_snap.is_some() {
                    current_snapshot = next_snap;
                }
                step_progress.insert(
                    step_idx,
                    StepProgress {
                        completed_units: chunk_idx + 1,
                        last_snapshot: current_snapshot.clone(),
                    },
                );
            }
            Ok(current_snapshot)
        }
        PlanStep::ReinsertSurvivedDuplicates { playlist_id, items } => {
            let resolved_pl = resolve_ref(playlist_id, resolved_refs)?.to_owned();
            let (mut latest_snapshot, mut current_slots) =
                port.fetch_playlist_state(&resolved_pl).await?;
            for (pos, uri) in items {
                if current_slots.get(*pos).and_then(Option::as_deref) == Some(uri.as_str()) {
                    continue;
                }
                let next_snap = port.insert_uri_at(&resolved_pl, *pos, uri).await?;
                if next_snap.is_some() {
                    latest_snapshot = next_snap;
                }
                let insert_idx = (*pos).min(current_slots.len());
                current_slots.insert(insert_idx, Some(uri.clone()));
            }
            Ok(latest_snapshot)
        }
        PlanStep::LisRangeReorder {
            playlist_id,
            expected_snapshot,
            moves,
        } => {
            let resolved_pl = resolve_ref(playlist_id, resolved_refs)?.to_owned();
            let progress = step_progress.get(&step_idx).cloned().unwrap_or_default();
            let verify_snap = if progress.completed_units > 0 {
                progress.last_snapshot.as_deref()
            } else {
                expected_snapshot.as_deref()
            };
            let mut current_snapshot =
                verify_live_snapshot(&resolved_pl, verify_snap, port).await?;
            for (mv_idx, mv) in moves.iter().enumerate().skip(progress.completed_units) {
                let next_snap = port
                    .range_move(&resolved_pl, current_snapshot.as_deref(), mv)
                    .await?;
                if next_snap.is_some() {
                    current_snapshot = next_snap;
                }
                step_progress.insert(
                    step_idx,
                    StepProgress {
                        completed_units: mv_idx + 1,
                        last_snapshot: current_snapshot.clone(),
                    },
                );
            }
            Ok(current_snapshot)
        }
        PlanStep::UnfollowPlaylist { playlist_id, uri } => {
            let target_uri = resolve_playlist_uri(playlist_id, uri, resolved_refs)?;
            port.unfollow_uris(&[target_uri]).await?;
            Ok(None)
        }
        PlanStep::FollowPlaylist { playlist_id, uri } => {
            let target_uri = resolve_playlist_uri(playlist_id, uri, resolved_refs)?;
            port.follow_uris(&[target_uri]).await?;
            Ok(None)
        }
    }
}

fn resolve_ref<'a>(raw: &'a str, resolved_refs: &'a BTreeMap<String, String>) -> Result<&'a str> {
    if raw.starts_with("new:") {
        resolved_refs.get(raw).map(String::as_str).ok_or_else(|| {
            SpotiError::new(
                ErrorCode::ENotFound,
                format!("unresolved temporary playlist ref `{raw}`"),
            )
        })
    } else {
        Ok(raw)
    }
}

async fn verify_live_snapshot(
    playlist_id: &str,
    expected_snapshot: Option<&str>,
    port: &mut impl RemotePort,
) -> Result<Option<String>> {
    if let Some(expected) = expected_snapshot {
        let (live_snap, _) = port.fetch_playlist_state(playlist_id).await?;
        if live_snap.as_deref() != Some(expected) {
            return Err(SpotiError::new(
                ErrorCode::ESnapshotConflict,
                format!(
                    "playlist `{playlist_id}` snapshot conflict: expected `{expected}`, live is `{}`",
                    live_snap.as_deref().unwrap_or("<none>")
                ),
            )
            .with_fix("spoticli sync && recompile plan"));
        }
        Ok(live_snap)
    } else {
        Ok(None)
    }
}

/// Compiles a checked, BLAKE3-digested compensating undo `CompiledPlan` for a completed or
/// partially executed `RunRecord`.
///
/// - For `additive_split` runs, emits `PlanStep::UnfollowPlaylist` for every created target
///   playlist recorded in `run.resolved_refs` (in reverse order).
/// - For `reorder_lis` runs, reverses and algebraically inverts every confirmed `RangeMove`
///   sequence back to the original item order, guarded by the recorded post-reorder snapshot.
pub fn compile_undo_plan(
    undo_plan_id: &str,
    run: &RunRecord,
    original_plan: &CompiledPlan,
) -> Result<CompiledPlan> {
    if run.plan_id != original_plan.plan_id || run.plan_digest != original_plan.digest {
        return Err(SpotiError::new(
            ErrorCode::EExpectMismatch,
            format!(
                "run `{}` targets plan `{}` (`{}`), not `{}` (`{}`)",
                run.run_id,
                run.plan_id,
                run.plan_digest,
                original_plan.plan_id,
                original_plan.digest
            ),
        ));
    }

    match original_plan.risk.as_str() {
        "save_albums" | "unlike" => {
            let mut steps = Vec::new();
            for (idx, step) in original_plan.steps.iter().enumerate().rev() {
                if !matches!(run.step_states.get(idx), Some(StepState::Confirmed { .. })) {
                    continue;
                }
                match step {
                    PlanStep::UnlikeTracks { uris, .. } => steps.push(PlanStep::SaveToLiked {
                        uris: uris.clone(),
                        api_batches: 1,
                    }),
                    PlanStep::SaveAlbums { .. } => {
                        if let Some(uris) = run.new_albums.get(&idx).filter(|v| !v.is_empty()) {
                            steps.push(PlanStep::UnsaveAlbums { uris: uris.clone() });
                        }
                    }
                    _ => {}
                }
            }
            library_plan(
                undo_plan_id,
                &original_plan.source,
                "undo_library",
                steps,
                0,
            )
        }
        "additive_split" | "create_playlist" => Ok(compile_undo_additive_split(
            undo_plan_id,
            run,
            original_plan,
        )),
        "reorder_lis" | "undo_reorder_lis" => {
            compile_undo_reorder_lis(undo_plan_id, run, original_plan)
        }
        "unfollow" => Ok(compile_undo_unfollow(undo_plan_id, run, original_plan)),
        "rename" | "undo_rename" => Ok(compile_undo_rename(undo_plan_id, run, original_plan)),
        other => Err(SpotiError::new(
            ErrorCode::EBadArg,
            format!("automatic compensating undo is not supported for plan risk `{other}`"),
        )),
    }
}

fn compile_undo_additive_split(
    undo_plan_id: &str,
    run: &RunRecord,
    original_plan: &CompiledPlan,
) -> CompiledPlan {
    let mut steps = Vec::new();
    let mut emitted_refs: HashSet<&str> = HashSet::new();

    for step in original_plan.steps.iter().rev() {
        if let PlanStep::CreatePrivatePlaylist { temp_ref, .. } = step
            && let Some(playlist_id) = run.resolved_refs.get(temp_ref)
            && emitted_refs.insert(temp_ref.as_str())
        {
            steps.push(PlanStep::UnfollowPlaylist {
                playlist_id: playlist_id.clone(),
                uri: format!("spotify:playlist:{playlist_id}"),
            });
        }
    }

    for (temp_ref, playlist_id) in run.resolved_refs.iter().rev() {
        if emitted_refs.insert(temp_ref.as_str()) {
            steps.push(PlanStep::UnfollowPlaylist {
                playlist_id: playlist_id.clone(),
                uri: format!("spotify:playlist:{playlist_id}"),
            });
        }
    }

    let calls = steps.len().div_ceil(LIBRARY_URIS_BATCH_LIMIT);
    let accounting = ConservationAccounting {
        input_occurrences: original_plan.accounting.input_occurrences,
        assigned_occurrences: 0,
        held_in_source: original_plan.accounting.input_occurrences,
        source_removals: 0,
        orphaned_tracks: 0,
        local_preserved: original_plan.accounting.local_preserved,
        estimated_api_calls: calls,
    };
    let digest = PlanDigest::compute(&(&steps, &accounting)).0;

    CompiledPlan {
        plan_id: undo_plan_id.to_owned(),
        digest,
        risk: "undo_additive_split".to_owned(),
        source: original_plan.source.clone(),
        accounting,
        steps,
    }
}

/// Restores `prev_name`/`prev_description`/`prev_public` for every confirmed
/// `UpdatePlaylistDetails` step in reverse order.
fn compile_undo_rename(
    undo_plan_id: &str,
    run: &RunRecord,
    original_plan: &CompiledPlan,
) -> CompiledPlan {
    let mut steps = Vec::new();

    for (idx, step) in original_plan.steps.iter().enumerate().rev() {
        if let PlanStep::UpdatePlaylistDetails {
            playlist_id,
            name,
            description,
            public,
            prev_name,
            prev_description,
            prev_public,
        } = step
        {
            let confirmed = matches!(run.step_states.get(idx), Some(StepState::Confirmed { .. }))
                || run.status == RunStatus::Completed;
            if !confirmed {
                continue;
            }
            let restore_name = name.as_ref().and_then(|_| prev_name.clone());
            let restore_description = description.as_ref().and_then(|_| prev_description.clone());
            let restore_public = public.and_then(|_| *prev_public);
            if restore_name.is_none() && restore_description.is_none() && restore_public.is_none() {
                continue;
            }
            let resolved_playlist_id = resolve_ref(playlist_id, &run.resolved_refs)
                .unwrap_or(playlist_id.as_str())
                .to_owned();
            steps.push(PlanStep::UpdatePlaylistDetails {
                playlist_id: resolved_playlist_id,
                name: restore_name,
                description: restore_description,
                public: restore_public,
                prev_name: name.clone().or_else(|| prev_name.clone()),
                prev_description: description.clone().or_else(|| prev_description.clone()),
                prev_public: (*public).or(*prev_public),
            });
        }
    }

    let accounting = ConservationAccounting {
        input_occurrences: original_plan.accounting.input_occurrences,
        assigned_occurrences: 0,
        held_in_source: original_plan.accounting.input_occurrences,
        source_removals: 0,
        orphaned_tracks: 0,
        local_preserved: original_plan.accounting.local_preserved,
        estimated_api_calls: steps.len(),
    };
    let digest = PlanDigest::compute(&(&steps, &accounting)).0;
    CompiledPlan {
        plan_id: undo_plan_id.to_owned(),
        digest,
        risk: "undo_rename".to_owned(),
        source: original_plan.source.clone(),
        accounting,
        steps,
    }
}

/// Re-follows every playlist the run unfollowed (or may have unfollowed, when the outcome of an
/// in-flight step is unknown; following is idempotent). Tracks salvaged into Liked Songs stay.
fn compile_undo_unfollow(
    undo_plan_id: &str,
    run: &RunRecord,
    original_plan: &CompiledPlan,
) -> CompiledPlan {
    let steps: Vec<PlanStep> = original_plan
        .steps
        .iter()
        .enumerate()
        .filter_map(|(idx, step)| match step {
            PlanStep::UnfollowPlaylist { playlist_id, uri }
                if run.status == RunStatus::Completed
                    || matches!(
                        run.step_states.get(idx),
                        Some(StepState::Confirmed { .. } | StepState::InFlight)
                    ) =>
            {
                Some(PlanStep::FollowPlaylist {
                    playlist_id: playlist_id.clone(),
                    uri: uri.clone(),
                })
            }
            _ => None,
        })
        .collect();
    let accounting = ConservationAccounting {
        input_occurrences: original_plan.accounting.input_occurrences,
        assigned_occurrences: 0,
        held_in_source: original_plan.accounting.input_occurrences,
        source_removals: 0,
        orphaned_tracks: 0,
        local_preserved: original_plan.accounting.local_preserved,
        estimated_api_calls: steps.len().div_ceil(LIBRARY_URIS_BATCH_LIMIT),
    };
    let digest = PlanDigest::compute(&(&steps, &accounting)).0;
    CompiledPlan {
        plan_id: undo_plan_id.to_owned(),
        digest,
        risk: "undo_unfollow".to_owned(),
        source: original_plan.source.clone(),
        accounting,
        steps,
    }
}

fn compile_undo_reorder_lis(
    undo_plan_id: &str,
    run: &RunRecord,
    original_plan: &CompiledPlan,
) -> Result<CompiledPlan> {
    let mut steps = Vec::new();
    let mut calls = 0usize;

    for (idx, step) in original_plan.steps.iter().enumerate().rev() {
        if let PlanStep::LisRangeReorder {
            playlist_id, moves, ..
        } = step
        {
            let (moves_to_invert, expected_snapshot) = match run.step_states.get(idx) {
                Some(StepState::Confirmed { snapshot_id }) => {
                    (moves.as_slice(), snapshot_id.clone())
                }
                _ if run.status == RunStatus::Completed => (moves.as_slice(), None),
                _ => match run.step_progress.get(&idx) {
                    Some(progress) if progress.completed_units > 0 => {
                        let completed = progress.completed_units.min(moves.len());
                        (&moves[..completed], progress.last_snapshot.clone())
                    }
                    _ => continue,
                },
            };

            let resolved_playlist_id = resolve_ref(playlist_id, &run.resolved_refs)
                .unwrap_or(playlist_id.as_str())
                .to_owned();

            let mut inverted_moves = Vec::with_capacity(moves_to_invert.len());
            for mv in moves_to_invert.iter().rev() {
                inverted_moves.push(invert_range_move(mv)?);
            }
            calls += inverted_moves.len();
            steps.push(PlanStep::LisRangeReorder {
                playlist_id: resolved_playlist_id,
                expected_snapshot,
                moves: inverted_moves,
            });
        }
    }

    let accounting = ConservationAccounting {
        input_occurrences: original_plan.accounting.input_occurrences,
        assigned_occurrences: original_plan.accounting.input_occurrences,
        held_in_source: original_plan.accounting.input_occurrences,
        source_removals: 0,
        orphaned_tracks: 0,
        local_preserved: original_plan.accounting.local_preserved,
        estimated_api_calls: calls,
    };
    let digest = PlanDigest::compute(&(&steps, &accounting)).0;

    Ok(CompiledPlan {
        plan_id: undo_plan_id.to_owned(),
        digest,
        risk: "undo_reorder_lis".to_owned(),
        source: original_plan.source.clone(),
        accounting,
        steps,
    })
}

fn invert_range_move(mv: &RangeMove) -> Result<RangeMove> {
    if mv.range_length == 0 {
        return Ok(mv.clone());
    }
    if mv.insert_before <= mv.range_start {
        Ok(RangeMove {
            range_start: mv.insert_before,
            insert_before: mv.range_start + mv.range_length,
            range_length: mv.range_length,
        })
    } else if mv.insert_before >= mv.range_start + mv.range_length {
        Ok(RangeMove {
            range_start: mv.insert_before - mv.range_length,
            insert_before: mv.range_start,
            range_length: mv.range_length,
        })
    } else {
        Err(SpotiError::new(
            ErrorCode::EBadArg,
            format!(
                "cannot invert overlapping range move (range_start={}, insert_before={}, range_length={})",
                mv.range_start, mv.insert_before, mv.range_length
            ),
        ))
    }
}
