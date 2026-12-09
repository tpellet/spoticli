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
    for (pl, _) in &unique_targets {
        calls += 1;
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    pub run_id: String,
    pub plan_id: String,
    pub plan_digest: String,
    pub status: RunStatus,
    pub resolved_refs: BTreeMap<String, String>,
    pub step_states: Vec<StepState>,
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

    /// Fetches a playlist's current `(snapshot_id, ordered_uris)`.
    fn fetch_playlist_state(
        &mut self,
        playlist_id: &str,
    ) -> impl Future<Output = Result<(Option<String>, Vec<String>)>>;

    /// Appends up to `PLAYLIST_ITEMS_WRITE_LIMIT` URIs to a playlist and returns the new snapshot.
    fn append_uris(
        &mut self,
        playlist_id: &str,
        uris: &[String],
    ) -> impl Future<Output = Result<Option<String>>>;

    /// Saves up to `LIBRARY_URIS_BATCH_LIMIT` URIs into Liked Songs / library.
    fn save_liked(&mut self, uris: &[String]) -> impl Future<Output = Result<()>>;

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

    /// Follows a playlist/library URI via `PUT /me/library`.
    fn follow_uri(&mut self, uri: &str) -> impl Future<Output = Result<()>>;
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

    run.status = RunStatus::Running;

    for (step, state) in plan.steps.iter().zip(&mut run.step_states) {
        if matches!(state, StepState::Confirmed { .. }) {
            continue;
        }
        *state = StepState::InFlight;

        match execute_step(step, &mut run.resolved_refs, port).await {
            Ok(snapshot_id) => {
                *state = StepState::Confirmed { snapshot_id };
            }
            Err(err) => {
                *state = StepState::Failed {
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

async fn execute_step(
    step: &PlanStep,
    resolved_refs: &mut BTreeMap<String, String>,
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
            let (mut latest_snapshot, ordered_uris) =
                port.fetch_playlist_state(&playlist_id).await?;
            if ordered_uris.len() > uris.len() || !uris.starts_with(&ordered_uris) {
                return Err(SpotiError::new(
                    ErrorCode::EVerifyFailed,
                    format!(
                        "playlist `{playlist_id}` has {} existing item(s) that do not form a prefix of the {} planned URI(s)",
                        ordered_uris.len(),
                        uris.len()
                    ),
                ));
            }

            let remaining = &uris[ordered_uris.len()..];
            if !remaining.is_empty() {
                for chunk in remaining.chunks(PLAYLIST_ITEMS_WRITE_LIMIT) {
                    let next_snap = port.append_uris(&playlist_id, chunk).await?;
                    if next_snap.is_some() {
                        latest_snapshot = next_snap;
                    }
                }
                let (final_snapshot, final_uris) = port.fetch_playlist_state(&playlist_id).await?;
                if final_uris != *uris {
                    return Err(SpotiError::new(
                        ErrorCode::EVerifyFailed,
                        format!(
                            "post-write readback mismatch on playlist `{playlist_id}`: expected {} URI(s), observed {}",
                            uris.len(),
                            final_uris.len()
                        ),
                    ));
                }
                if final_snapshot.is_some() {
                    latest_snapshot = final_snapshot;
                }
            }
            Ok(latest_snapshot)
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
            let mut current_snapshot =
                verify_live_snapshot(&resolved_pl, expected_snapshot.as_deref(), port).await?;
            for chunk in uris.chunks(PLAYLIST_ITEMS_WRITE_LIMIT) {
                let next_snap = port
                    .delete_uris(&resolved_pl, current_snapshot.as_deref(), chunk)
                    .await?;
                if next_snap.is_some() {
                    current_snapshot = next_snap;
                }
            }
            Ok(current_snapshot)
        }
        PlanStep::ReinsertSurvivedDuplicates { playlist_id, items } => {
            let resolved_pl = resolve_ref(playlist_id, resolved_refs)?.to_owned();
            let (mut latest_snapshot, mut current_uris) =
                port.fetch_playlist_state(&resolved_pl).await?;
            for (pos, uri) in items {
                if current_uris.get(*pos).map(String::as_str) == Some(uri.as_str()) {
                    continue;
                }
                let next_snap = port.insert_uri_at(&resolved_pl, *pos, uri).await?;
                if next_snap.is_some() {
                    latest_snapshot = next_snap;
                }
                let insert_idx = (*pos).min(current_uris.len());
                current_uris.insert(insert_idx, uri.clone());
            }
            Ok(latest_snapshot)
        }
        PlanStep::LisRangeReorder {
            playlist_id,
            expected_snapshot,
            moves,
        } => {
            let resolved_pl = resolve_ref(playlist_id, resolved_refs)?.to_owned();
            let mut current_snapshot =
                verify_live_snapshot(&resolved_pl, expected_snapshot.as_deref(), port).await?;
            for mv in moves {
                let next_snap = port
                    .range_move(&resolved_pl, current_snapshot.as_deref(), mv)
                    .await?;
                if next_snap.is_some() {
                    current_snapshot = next_snap;
                }
            }
            Ok(current_snapshot)
        }
        PlanStep::UnfollowPlaylist { playlist_id, uri } => {
            let target_uri = if uri.is_empty() || uri.starts_with("new:") {
                let resolved_id = resolve_ref(playlist_id, resolved_refs)?;
                format!("spotify:playlist:{resolved_id}")
            } else {
                uri.clone()
            };
            port.unfollow_uri(&target_uri).await?;
            Ok(None)
        }
        PlanStep::FollowPlaylist { uri, .. } => {
            port.follow_uri(uri).await?;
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
        "additive_split" => Ok(compile_undo_additive_split(
            undo_plan_id,
            run,
            original_plan,
        )),
        "reorder_lis" | "undo_reorder_lis" => {
            compile_undo_reorder_lis(undo_plan_id, run, original_plan)
        }
        "unfollow" => Ok(compile_undo_unfollow(undo_plan_id, run, original_plan)),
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

    let calls = steps.len();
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
        estimated_api_calls: steps.len(),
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
            let expected_snapshot = match run.step_states.get(idx) {
                Some(StepState::Confirmed { snapshot_id }) => snapshot_id.clone(),
                _ if run.status == RunStatus::Completed => None,
                _ => continue,
            };

            let resolved_playlist_id = resolve_ref(playlist_id, &run.resolved_refs)
                .unwrap_or(playlist_id.as_str())
                .to_owned();

            let mut inverted_moves = Vec::with_capacity(moves.len());
            for mv in moves.iter().rev() {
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
