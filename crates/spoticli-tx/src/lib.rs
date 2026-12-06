use std::collections::HashSet;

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
    SaveToLiked {
        uris: Vec<String>,
        api_batches: usize,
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
        if let Some(uri) = &row.uri {
            removed_count += 1;
            to_remove_uris.insert(uri.clone());

            let remaining_same_pl = all_occurrences.iter().any(|other| {
                !remove_occ_ids.contains(&other.occ) && other.uri.as_ref() == Some(uri)
            });
            if !remaining_same_pl
                && !row.liked
                && row.playlist_count <= 1
                && !orphan_uris.contains(uri)
            {
                orphan_uris.push(uri.clone());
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

    // Detect surviving duplicate occurrences whose URI is in `to_remove_uris`.
    let mut survived_dups: Vec<(usize, String)> = Vec::new();
    let mut final_index = 0usize;
    for row in all_occurrences {
        if remove_occ_ids.contains(&row.occ) {
            continue;
        }
        if let Some(uri) = &row.uri
            && to_remove_uris.contains(uri)
        {
            survived_dups.push((final_index, uri.clone()));
        }
        final_index += 1;
    }

    let mut sorted_uris: Vec<String> = to_remove_uris.into_iter().collect();
    sorted_uris.sort();
    calls += sorted_uris
        .len()
        .div_ceil(PLAYLIST_ITEMS_WRITE_LIMIT)
        .max(1);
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

pub fn verify_expected_digest(plan: &CompiledPlan, expected_digest: &str) -> Result<()> {
    if plan.digest == expected_digest {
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
