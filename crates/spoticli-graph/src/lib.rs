#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use spoticli_core::{
    Coverage, ErrorCode, ItemKind, OccurrenceRow, PlaylistRecord, Result, SpotiError,
};
use spoticli_store::Store;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangeMove {
    pub range_start: usize,
    pub insert_before: usize,
    pub range_length: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeadAuditRow {
    pub r#ref: String,
    pub name: String,
    pub items: Option<usize>,
    pub unique_at_risk: usize,
    pub flags: Vec<String>,
    pub suggested_action: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PotpourriAuditRow {
    pub r#ref: String,
    pub name: String,
    pub items: usize,
    pub tag_entropy: f64,
    pub decade_entropy: f64,
    pub artist_entropy: f64,
    pub potpourri_score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterCard {
    pub group: usize,
    pub handle: String,
    pub count: usize,
    pub cohesion: f64,
    pub label_hint: String,
    pub top_tags: Vec<String>,
    pub top_artists: Vec<String>,
    pub median_bpm: Option<f64>,
    pub exemplars: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterRun {
    pub run_id: u64,
    pub source: String,
    pub input_occurrences: usize,
    pub assigned_occurrences: usize,
    pub held_occurrences: usize,
    pub boundary_occurrences: Vec<String>,
    pub clusters: Vec<ClusterCard>,
    pub assignments: HashMap<String, usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DedupeBy {
    Uri,
    Isrc,
    FuzzySignature,
}

impl DedupeBy {
    pub fn parse_str(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "uri" => Ok(Self::Uri),
            "isrc" => Ok(Self::Isrc),
            "fuzzy" | "fuzzy_signature" | "signature" => Ok(Self::FuzzySignature),
            other => Err(SpotiError::new(
                ErrorCode::EBadArg,
                format!("unknown dedupe key `{other}` (expected uri|isrc|fuzzy)"),
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeepOccurrence {
    First,
    Last,
    OldestAdded,
}

impl KeepOccurrence {
    pub fn parse_str(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "first" => Ok(Self::First),
            "last" => Ok(Self::Last),
            "oldest" | "oldest_added" => Ok(Self::OldestAdded),
            other => Err(SpotiError::new(
                ErrorCode::EBadArg,
                format!("unknown keep policy `{other}` (expected first|last|oldest)"),
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BoundaryCandidate {
    pub occ: String,
    pub artist: String,
    pub title: String,
    pub tags: Vec<String>,
    pub bpm: Option<f64>,
    pub assigned_group: usize,
    pub margin: f64,
}

/// Computes minimal single-item range moves via Longest Increasing Subsequence (LIS)
/// so `PUT /playlists/{id}/items` preserves `added_at` timestamps and untouched local items
/// instead of overwriting the entire playlist.
pub fn compute_lis_range_moves(current: &[String], desired: &[String]) -> Option<Vec<RangeMove>> {
    if current.len() != desired.len() {
        return None;
    }
    if current == desired {
        return Some(Vec::new());
    }

    // Map each occurrence in `desired` (handling duplicate keys in order) to target rank 0..N.
    let mut buckets: HashMap<&str, std::collections::VecDeque<usize>> = HashMap::new();
    for (target_idx, key) in desired.iter().enumerate() {
        buckets
            .entry(key.as_str())
            .or_default()
            .push_back(target_idx);
    }

    let mut perm = Vec::with_capacity(current.len());
    for key in current {
        let target_idx = buckets.get_mut(key.as_str())?.pop_front()?;
        perm.push(target_idx);
    }

    let keep_in_place = longest_increasing_subsequence_values(&perm);
    let mut working = perm;
    let mut moves = Vec::new();

    // Insert every non-LIS rank in ascending target order immediately before the smallest
    // already-settled rank greater than it (or at end).
    let mut to_move: Vec<usize> = (0..desired.len())
        .filter(|rank| !keep_in_place.contains(rank))
        .collect();
    to_move.sort_unstable();

    let mut settled = keep_in_place;
    for rank in to_move {
        let from_idx = working.iter().position(|&r| r == rank)?;
        let insert_before = working
            .iter()
            .position(|&r| settled.contains(&r) && r > rank)
            .unwrap_or(working.len());

        if from_idx != insert_before && from_idx + 1 != insert_before {
            moves.push(RangeMove {
                range_start: from_idx,
                insert_before,
                range_length: 1,
            });
            apply_range_move(&mut working, from_idx, insert_before, 1);
        }
        settled.insert(rank);
    }

    Some(moves)
}

pub fn apply_range_move<T>(
    slice: &mut Vec<T>,
    range_start: usize,
    insert_before: usize,
    range_length: usize,
) {
    let extracted: Vec<T> = slice
        .drain(range_start..range_start + range_length)
        .collect();
    let adjusted = if insert_before > range_start {
        insert_before - range_length
    } else {
        insert_before
    };
    for (offset, item) in extracted.into_iter().enumerate() {
        slice.insert(adjusted + offset, item);
    }
}

fn longest_increasing_subsequence_values(seq: &[usize]) -> HashSet<usize> {
    let n = seq.len();
    if n == 0 {
        return HashSet::new();
    }
    let mut tails: Vec<usize> = Vec::new();
    let mut prev = vec![usize::MAX; n];

    for i in 0..n {
        let pos = tails.partition_point(|&idx| seq[idx] < seq[i]);
        if pos > 0 {
            prev[i] = tails[pos - 1];
        }
        if pos == tails.len() {
            tails.push(i);
        } else {
            tails[pos] = i;
        }
    }

    let mut out = HashSet::with_capacity(tails.len());
    let mut cur = *tails.last().expect("non-empty seq");
    while cur != usize::MAX {
        out.insert(seq[cur]);
        cur = prev[cur];
    }
    out
}

pub fn audit_dead_playlists(store: &Store, stale_before_iso: &str) -> Result<Vec<DeadAuditRow>> {
    let has_history = store.has_history_imported()?;
    let playlists = store.list_playlists()?;
    let liked_uris: HashSet<String> = store
        .load_liked_occurrences()?
        .into_iter()
        .filter_map(|r| r.uri)
        .collect();

    let mut uri_sets: HashMap<String, HashSet<String>> = HashMap::new();
    let mut occ_cache: HashMap<String, Vec<OccurrenceRow>> = HashMap::new();

    for pl in &playlists {
        if pl.coverage == Coverage::Complete {
            let occs = store.load_playlist_occurrences(pl)?;
            let set: HashSet<String> = occs.iter().filter_map(|r| r.uri.clone()).collect();
            uri_sets.insert(pl.id.clone(), set);
            occ_cache.insert(pl.id.clone(), occs);
        }
    }

    let mut out = Vec::new();
    for pl in &playlists {
        let mut flags = Vec::new();
        if !pl.owned_by_me && !pl.collaborative {
            flags.push("foreign".to_owned());
        }
        if is_default_name(&pl.name) {
            flags.push("default-name".to_owned());
        }
        if let Some(last) = &pl.last_added_at
            && last.as_str() < stale_before_iso
        {
            flags.push("stale".to_owned());
        }

        let mut unique_at_risk = 0usize;
        if let Some(occs) = occ_cache.get(&pl.id) {
            if occs.is_empty() {
                flags.push("empty".to_owned());
            } else if occs.len() <= 5 {
                flags.push("tiny".to_owned());
            }

            let unavail = occs
                .iter()
                .filter(|r| r.kind == ItemKind::Unavailable)
                .count();
            if !occs.is_empty() && unavail * 4 >= occs.len() {
                flags.push("rot".to_owned());
            }

            let total_plays: u32 = occs.iter().map(|r| r.plays).sum();
            if has_history
                && !occs.is_empty()
                && total_plays == 0
                && flags.iter().any(|f| f == "stale")
            {
                flags.push("unplayed".to_owned());
            }

            unique_at_risk = occs
                .iter()
                .filter(|r| !r.liked && r.playlist_count <= 1 && r.kind == ItemKind::Track)
                .filter_map(|r| r.uri.as_deref())
                .collect::<HashSet<&str>>()
                .len();

            if let Some(my_set) = uri_sets.get(&pl.id)
                && !my_set.is_empty()
            {
                let in_liked = my_set.intersection(&liked_uris).count();
                if in_liked * 10 >= my_set.len() * 9 {
                    flags.push("subsumed:liked".to_owned());
                }
                for other in &playlists {
                    if other.id == pl.id {
                        continue;
                    }
                    if let Some(other_set) = uri_sets.get(&other.id)
                        && !other_set.is_empty()
                    {
                        let inter = my_set.intersection(other_set).count();
                        let union = my_set.union(other_set).count();
                        if union > 0 && inter * 10 >= union * 9 {
                            flags.push(format!("twin:{}", other.short_ref));
                        } else if inter * 10 >= my_set.len() * 9 && other_set.len() > my_set.len() {
                            flags.push(format!("subsumed:{}", other.short_ref));
                        }
                    }
                }
            }
        }

        if !flags.is_empty() {
            let suggested_action = suggest_cleanup_action(pl, &flags, unique_at_risk);
            out.push(DeadAuditRow {
                r#ref: pl.short_ref.clone(),
                name: pl.name.clone(),
                items: pl.item_count,
                unique_at_risk,
                flags,
                suggested_action,
            });
        }
    }

    out.sort_by(|a, b| {
        b.flags
            .len()
            .cmp(&a.flags.len())
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(out)
}

pub fn audit_potpourri_playlists(
    store: &Store,
    min_items: usize,
) -> Result<Vec<PotpourriAuditRow>> {
    let mut rows = Vec::new();
    for pl in store.list_playlists()? {
        if pl.coverage != Coverage::Complete {
            continue;
        }
        let occs = store.load_playlist_occurrences(&pl)?;
        if occs.len() < min_items {
            continue;
        }

        let mut tag_hist: HashMap<String, usize> = HashMap::new();
        let mut dec_hist: HashMap<i32, usize> = HashMap::new();
        let mut art_hist: HashMap<String, usize> = HashMap::new();

        for r in &occs {
            for t in &r.tags {
                *tag_hist.entry(t.clone()).or_insert(0) += 1;
            }
            if let Some(y) = r.year {
                *dec_hist.entry((y / 10) * 10).or_insert(0) += 1;
            }
            if !r.artist.is_empty() {
                *art_hist.entry(r.artist.clone()).or_insert(0) += 1;
            }
        }

        let tag_e = normalized_entropy(tag_hist.values().copied());
        let dec_e = normalized_entropy(dec_hist.values().copied());
        let art_e = normalized_entropy(art_hist.values().copied());
        let size_factor = ((occs.len() as f64).ln() / 8.5).clamp(0.0, 1.0);
        let raw_score =
            (0.40 * tag_e + 0.25 * dec_e + 0.15 * art_e + 0.20 * size_factor).clamp(0.0, 1.0);

        rows.push(PotpourriAuditRow {
            r#ref: pl.short_ref,
            name: pl.name,
            items: occs.len(),
            tag_entropy: round3(tag_e),
            decade_entropy: round3(dec_e),
            artist_entropy: round3(art_e),
            potpourri_score: round3(raw_score),
        });
    }

    rows.sort_by(|a, b| {
        b.potpourri_score
            .partial_cmp(&a.potpourri_score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(rows)
}

pub fn cluster_occurrences(
    run_id: u64,
    source_label: &str,
    rows: &[OccurrenceRow],
    requested_k: Option<usize>,
    seed_playlists: &[(String, Vec<OccurrenceRow>)],
) -> ClusterRun {
    let mut prototypes: Vec<(String, Centroid)> = if seed_playlists.is_empty() {
        build_tag_or_acoustic_prototypes(rows, requested_k)
    } else {
        seed_playlists
            .iter()
            .map(|(name, seed_rows)| (name.clone(), Centroid::from_rows(seed_rows)))
            .collect()
    };

    if prototypes.is_empty() {
        prototypes.push(("Cluster 1".to_owned(), Centroid::from_rows(rows)));
    }

    let mut assignments: HashMap<String, usize> = HashMap::new();
    let mut buckets: Vec<Vec<&OccurrenceRow>> = vec![Vec::new(); prototypes.len()];
    let mut boundary_occurrences = Vec::new();
    let mut held_occurrences = 0usize;

    for row in rows {
        if row.kind != ItemKind::Track {
            assignments.insert(row.occ.clone(), 0);
            held_occurrences += 1;
            continue;
        }
        let mut sims: Vec<(usize, f64)> = prototypes
            .iter()
            .enumerate()
            .map(|(idx, (_, cent))| (idx + 1, cent.similarity(row)))
            .collect();
        sims.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        let (best_group, best_sim) = sims[0];
        let runner_up = sims.get(1).map_or(0.0, |x| x.1);

        if best_sim < 0.18 {
            assignments.insert(row.occ.clone(), 0);
            held_occurrences += 1;
        } else {
            if best_sim - runner_up < 0.08 {
                boundary_occurrences.push(row.occ.clone());
            }
            assignments.insert(row.occ.clone(), best_group);
            buckets[best_group - 1].push(row);
        }
    }

    let mut cards = Vec::new();
    for (idx, (seed_label, cent)) in prototypes.iter().enumerate() {
        let group = idx + 1;
        let members = &buckets[idx];
        if members.is_empty() {
            continue;
        }
        let top_tags = top_counts_ref(
            members
                .iter()
                .flat_map(|r| r.tags.iter().map(String::as_str)),
            3,
        );
        let label_hint = if !seed_playlists.is_empty() {
            seed_label.clone()
        } else if !top_tags.is_empty() {
            top_tags.join(" / ")
        } else {
            seed_label.clone()
        };
        cards.push(build_cluster_card(run_id, group, members, cent, label_hint));
    }

    let assigned_occurrences = rows.len().saturating_sub(held_occurrences);
    ClusterRun {
        run_id,
        source: source_label.to_owned(),
        input_occurrences: rows.len(),
        assigned_occurrences,
        held_occurrences,
        boundary_occurrences,
        clusters: cards,
        assignments,
    }
}

/// Plans occurrence-safe playlist deduplication removals.
///
/// - Never marks `ItemKind::Local` or `ItemKind::Unavailable` occurrences for removal.
/// - Deterministically groups matching `Track`/`Episode` occurrences by `by`, keeps
///   exactly one survivor according to `keep`, and returns all redundant `occ` IDs
///   sorted in ascending position order.
pub fn plan_dedupe_removals(
    rows: &[OccurrenceRow],
    isrc_by_uri: &BTreeMap<String, String>,
    by: DedupeBy,
    keep: KeepOccurrence,
) -> Vec<String> {
    let mut groups: BTreeMap<String, Vec<(usize, &OccurrenceRow)>> = BTreeMap::new();

    for (slice_idx, row) in rows.iter().enumerate() {
        if !matches!(row.kind, ItemKind::Track | ItemKind::Episode) {
            continue;
        }
        let Some(key) = dedupe_key(row, isrc_by_uri, by) else {
            continue;
        };
        groups.entry(key).or_default().push((slice_idx, row));
    }

    let mut removals: Vec<(usize, usize, String)> = Vec::new();
    for members in groups.into_values() {
        if members.len() <= 1 {
            continue;
        }
        let survivor_pos = select_dedupe_survivor(&members, keep);
        for (idx, (slice_idx, row)) in members.into_iter().enumerate() {
            if idx != survivor_pos {
                removals.push((row.pos, slice_idx, row.occ.clone()));
            }
        }
    }

    removals.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    removals.into_iter().map(|(_, _, occ)| occ).collect()
}

/// Returns up to `limit` ambiguous boundary occurrences (plus `held` track occurrences
/// when fewer than `limit` boundary occurrences exist) ordered by lowest top-2 margin first.
pub fn boundary_candidates(
    run: &ClusterRun,
    rows: &[OccurrenceRow],
    limit: usize,
) -> Vec<BoundaryCandidate> {
    if limit == 0 {
        return Vec::new();
    }

    let row_by_occ: HashMap<&str, &OccurrenceRow> =
        rows.iter().map(|r| (r.occ.as_str(), r)).collect();

    let mut group_members: BTreeMap<usize, Vec<&OccurrenceRow>> = BTreeMap::new();
    for row in rows {
        let group = run.assignments.get(&row.occ).copied().unwrap_or(0);
        if group > 0 {
            group_members.entry(group).or_default().push(row);
        }
    }
    let centroids: Vec<(usize, Centroid)> = group_members
        .into_iter()
        .map(|(g, members)| (g, Centroid::from_row_refs(&members)))
        .collect();

    let mut seen: HashSet<&str> = HashSet::new();
    let mut primary: Vec<(usize, BoundaryCandidate)> = Vec::new();

    for occ in &run.boundary_occurrences {
        let Some(&row) = row_by_occ.get(occ.as_str()) else {
            continue;
        };
        if row.kind != ItemKind::Track || !seen.insert(row.occ.as_str()) {
            continue;
        }
        let assigned_group = run.assignments.get(&row.occ).copied().unwrap_or(0);
        let margin = compute_centroid_margin(&centroids, row);
        primary.push((
            row.pos,
            BoundaryCandidate {
                occ: row.occ.clone(),
                artist: row.artist.clone(),
                title: row.title.clone(),
                tags: row.tags.clone(),
                bpm: row.bpm,
                assigned_group,
                margin,
            },
        ));
    }

    primary.sort_by(|a, b| {
        a.1.margin
            .total_cmp(&b.1.margin)
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.occ.cmp(&b.1.occ))
    });

    let mut out: Vec<BoundaryCandidate> = primary
        .into_iter()
        .take(limit)
        .map(|(_, cand)| cand)
        .collect();

    if out.len() < limit {
        let remaining = limit - out.len();
        let mut held: Vec<(usize, BoundaryCandidate)> = Vec::new();
        for row in rows {
            if row.kind != ItemKind::Track || seen.contains(row.occ.as_str()) {
                continue;
            }
            let assigned_group = run.assignments.get(&row.occ).copied().unwrap_or(0);
            if assigned_group != 0 {
                continue;
            }
            seen.insert(row.occ.as_str());
            let margin = compute_centroid_margin(&centroids, row);
            held.push((
                row.pos,
                BoundaryCandidate {
                    occ: row.occ.clone(),
                    artist: row.artist.clone(),
                    title: row.title.clone(),
                    tags: row.tags.clone(),
                    bpm: row.bpm,
                    assigned_group: 0,
                    margin,
                },
            ));
        }

        held.sort_by(|a, b| {
            a.1.margin
                .total_cmp(&b.1.margin)
                .then_with(|| a.0.cmp(&b.0))
                .then_with(|| a.1.occ.cmp(&b.1.occ))
        });

        out.extend(held.into_iter().take(remaining).map(|(_, cand)| cand));
    }

    out
}

/// Applies manual or active-learning cluster assignment and label overrides to `run`.
///
/// Validates atomically before mutating: every overridden `occ` must exist in `rows`,
/// and `ItemKind::Local` / `ItemKind::Unavailable` items may never be assigned to a
/// non-zero group (they remain held in group `0`). Rebuilds `ClusterCard`s and maintains
/// `run.input_occurrences == run.assigned_occurrences + run.held_occurrences`.
pub fn apply_cluster_overrides(
    run: &mut ClusterRun,
    rows: &[OccurrenceRow],
    overrides: &[(String, usize)],
    label_overrides: &BTreeMap<usize, String>,
) -> Result<()> {
    let row_by_occ: HashMap<&str, &OccurrenceRow> =
        rows.iter().map(|r| (r.occ.as_str(), r)).collect();

    for (occ, target_group) in overrides {
        let Some(&row) = row_by_occ.get(occ.as_str()) else {
            return Err(SpotiError::new(
                ErrorCode::ENotFound,
                format!("occurrence `{occ}` not found in cluster source rows"),
            ));
        };
        if *target_group != 0 {
            match row.kind {
                ItemKind::Local => {
                    return Err(SpotiError::new(
                        ErrorCode::ELocalUnrepresentable,
                        format!(
                            "cannot assign local occurrence `{occ}` to non-zero group {target_group}; local items must remain held in group 0"
                        ),
                    ));
                }
                ItemKind::Unavailable => {
                    return Err(SpotiError::new(
                        ErrorCode::EBadArg,
                        format!(
                            "cannot assign unavailable occurrence `{occ}` to non-zero group {target_group}; unavailable items must remain held in group 0"
                        ),
                    ));
                }
                ItemKind::Track | ItemKind::Episode => {}
            }
        }
    }

    let mut preserved_labels: BTreeMap<usize, String> = run
        .clusters
        .iter()
        .map(|card| (card.group, card.label_hint.clone()))
        .collect();
    for (&group, label) in label_overrides {
        let trimmed = label.trim();
        if !trimmed.is_empty() {
            preserved_labels.insert(group, trimmed.to_owned());
        }
    }

    let mut overridden_occs: HashSet<&str> = HashSet::with_capacity(overrides.len());
    for (occ, target_group) in overrides {
        run.assignments.insert(occ.clone(), *target_group);
        overridden_occs.insert(occ.as_str());
    }

    let mut buckets: BTreeMap<usize, Vec<&OccurrenceRow>> = BTreeMap::new();
    let mut held_occurrences = 0usize;
    let mut assigned_occurrences = 0usize;
    let mut clean_assignments: HashMap<String, usize> = HashMap::with_capacity(rows.len());

    for row in rows {
        let group = if matches!(row.kind, ItemKind::Local | ItemKind::Unavailable) {
            0
        } else {
            run.assignments.get(&row.occ).copied().unwrap_or(0)
        };
        clean_assignments.insert(row.occ.clone(), group);
        if group == 0 {
            held_occurrences += 1;
        } else {
            assigned_occurrences += 1;
            buckets.entry(group).or_default().push(row);
        }
    }

    run.assignments = clean_assignments;
    run.boundary_occurrences.retain(|occ| {
        !overridden_occs.contains(occ.as_str())
            && run.assignments.get(occ).copied().unwrap_or(0) > 0
    });

    let mut cards = Vec::with_capacity(buckets.len());
    for (group, members) in buckets {
        let cent = Centroid::from_row_refs(&members);
        let top_tags = top_counts_ref(
            members
                .iter()
                .flat_map(|r| r.tags.iter().map(String::as_str)),
            3,
        );
        let label_hint = preserved_labels.get(&group).cloned().unwrap_or_else(|| {
            if top_tags.is_empty() {
                format!("Cluster {group}")
            } else {
                top_tags.join(" / ")
            }
        });
        cards.push(build_cluster_card(
            run.run_id, group, &members, &cent, label_hint,
        ));
    }

    run.input_occurrences = rows.len();
    run.assigned_occurrences = assigned_occurrences;
    run.held_occurrences = held_occurrences;
    run.clusters = cards;

    Ok(())
}

/// Sequences playlist occurrences into a DJ-style warmup -> peak -> cooldown energy arc.
///
/// - Warmup (~25%): ascending composite energy/BPM from lowest up toward median.
/// - Peak (~50%): high-energy upper half ordered to minimize adjacent BPM jumps.
/// - Cooldown (~25%): descending energy back down.
/// - `Local` and `Unavailable` items are kept stably in their original relative order at the tail.
/// - Always returns an exact permutation of `rows.iter().map(|r| r.occ.clone())`.
pub fn sequence_energy_arc(rows: &[OccurrenceRow]) -> Vec<String> {
    #[derive(Clone, Copy)]
    struct ScoredItem {
        orig_idx: usize,
        composite: f64,
        eff_bpm: f64,
    }

    let mut active: Vec<ScoredItem> = Vec::with_capacity(rows.len());
    let mut tail: Vec<usize> = Vec::new();

    for (orig_idx, row) in rows.iter().enumerate() {
        if matches!(row.kind, ItemKind::Local | ItemKind::Unavailable) {
            tail.push(orig_idx);
        } else {
            let composite = composite_energy_score(row);
            let eff_bpm = row
                .bpm
                .filter(|b| b.is_finite())
                .unwrap_or(60.0 + 120.0 * composite);
            active.push(ScoredItem {
                orig_idx,
                composite,
                eff_bpm,
            });
        }
    }

    active.sort_by(|a, b| {
        a.composite
            .total_cmp(&b.composite)
            .then_with(|| a.eff_bpm.total_cmp(&b.eff_bpm))
            .then_with(|| a.orig_idx.cmp(&b.orig_idx))
    });

    let mut ordered_indices: Vec<usize> = Vec::with_capacity(rows.len());

    if active.len() <= 2 {
        ordered_indices.extend(active.into_iter().map(|item| item.orig_idx));
    } else {
        let peak_count = (active.len() / 2).max(1);
        let low_count = active.len() - peak_count;
        let low = &active[..low_count];
        let mut peak: Vec<ScoredItem> = active[low_count..].to_vec();

        // Interleave the lower half so both warmup (~25%) and cooldown (~25%) span
        // the full low-to-median ramp symmetrically.
        let mut warmup: Vec<ScoredItem> = Vec::with_capacity(low_count.div_ceil(2));
        let mut cooldown: Vec<ScoredItem> = Vec::with_capacity(low_count / 2);
        for (idx, &item) in low.iter().enumerate() {
            if idx % 2 == 0 {
                warmup.push(item);
            } else {
                cooldown.push(item);
            }
        }
        cooldown.reverse();

        // Sort peak by BPM to minimize adjacent BPM jumps; match entry direction to
        // the end of warmup for a smooth warmup -> peak handoff.
        peak.sort_by(|a, b| {
            a.eff_bpm
                .total_cmp(&b.eff_bpm)
                .then_with(|| a.composite.total_cmp(&b.composite))
                .then_with(|| a.orig_idx.cmp(&b.orig_idx))
        });

        if let (Some(w_end), Some(p_first), Some(p_last)) =
            (warmup.last(), peak.first(), peak.last())
            && (w_end.eff_bpm - p_last.eff_bpm).abs() < (w_end.eff_bpm - p_first.eff_bpm).abs()
        {
            peak.reverse();
        }

        ordered_indices.extend(warmup.into_iter().map(|item| item.orig_idx));
        ordered_indices.extend(peak.into_iter().map(|item| item.orig_idx));
        ordered_indices.extend(cooldown.into_iter().map(|item| item.orig_idx));
    }

    ordered_indices.extend(tail);
    ordered_indices
        .into_iter()
        .map(|idx| rows[idx].occ.clone())
        .collect()
}

fn composite_energy_score(row: &OccurrenceRow) -> f64 {
    let mut weighted = 0.0;
    let mut total_w = 0.0;

    if let Some(energy) = row.energy.filter(|v| v.is_finite()) {
        weighted += 0.60 * energy.clamp(0.0, 1.0);
        total_w += 0.60;
    }
    if let Some(bpm) = row.bpm.filter(|v| v.is_finite()) {
        let norm_bpm = ((bpm - 60.0) / 120.0).clamp(0.0, 1.0);
        weighted += 0.30 * norm_bpm;
        total_w += 0.30;
    }
    if let Some(valence) = row.valence.filter(|v| v.is_finite()) {
        weighted += 0.10 * valence.clamp(0.0, 1.0);
        total_w += 0.10;
    }

    if total_w <= 0.0 {
        0.5
    } else {
        (weighted / total_w).clamp(0.0, 1.0)
    }
}

fn dedupe_key(
    row: &OccurrenceRow,
    isrc_by_uri: &BTreeMap<String, String>,
    by: DedupeBy,
) -> Option<String> {
    match by {
        DedupeBy::Uri => row
            .uri
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        DedupeBy::Isrc => {
            let uri = row.uri.as_deref()?.trim();
            let raw_isrc = isrc_by_uri.get(uri)?;
            let norm: String = raw_isrc
                .chars()
                .filter(char::is_ascii_alphanumeric)
                .map(|c| c.to_ascii_uppercase())
                .collect();
            (!norm.is_empty()).then_some(norm)
        }
        DedupeBy::FuzzySignature => fuzzy_signature(&row.artist, &row.title),
    }
}

fn select_dedupe_survivor(members: &[(usize, &OccurrenceRow)], keep: KeepOccurrence) -> usize {
    match keep {
        KeepOccurrence::First => members
            .iter()
            .enumerate()
            .min_by(|(_, (a_idx, a_row)), (_, (b_idx, b_row))| {
                a_row
                    .pos
                    .cmp(&b_row.pos)
                    .then_with(|| a_idx.cmp(b_idx))
                    .then_with(|| a_row.occ.cmp(&b_row.occ))
            })
            .map_or(0, |(idx, _)| idx),
        KeepOccurrence::Last => members
            .iter()
            .enumerate()
            .max_by(|(_, (a_idx, a_row)), (_, (b_idx, b_row))| {
                a_row
                    .pos
                    .cmp(&b_row.pos)
                    .then_with(|| a_idx.cmp(b_idx))
                    .then_with(|| a_row.occ.cmp(&b_row.occ))
            })
            .map_or(0, |(idx, _)| idx),
        KeepOccurrence::OldestAdded => members
            .iter()
            .enumerate()
            .min_by(|(_, (a_idx, a_row)), (_, (b_idx, b_row))| {
                let a_missing = a_row
                    .added_at
                    .as_deref()
                    .is_none_or(|s| s.trim().is_empty());
                let b_missing = b_row
                    .added_at
                    .as_deref()
                    .is_none_or(|s| s.trim().is_empty());
                a_missing
                    .cmp(&b_missing)
                    .then_with(|| {
                        a_row
                            .added_at
                            .as_deref()
                            .unwrap_or("")
                            .cmp(b_row.added_at.as_deref().unwrap_or(""))
                    })
                    .then_with(|| a_row.pos.cmp(&b_row.pos))
                    .then_with(|| a_idx.cmp(b_idx))
                    .then_with(|| a_row.occ.cmp(&b_row.occ))
            })
            .map_or(0, |(idx, _)| idx),
    }
}

fn fuzzy_signature(artist: &str, title: &str) -> Option<String> {
    let norm_title = normalize_fuzzy_title(title);
    if norm_title.is_empty() {
        return None;
    }
    let norm_artist = normalize_alnum_words(artist).join(" ");
    Some(format!("{norm_artist}\u{1f}{norm_title}"))
}

fn normalize_fuzzy_title(title: &str) -> String {
    let lowered: String = title
        .to_lowercase()
        .chars()
        .map(|ch| match ch {
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2212}' => '-',
            other => other,
        })
        .collect();

    // 1. Strip parenthetical or bracketed edition noise like `(2019 Remaster)` or `[Radio Edit]`.
    let without_brackets = strip_edition_brackets(&lowered);

    // 2. Strip dash-separated edition segments like `Song - 2019 Remaster` or `Song - Radio Edit`.
    let segments: Vec<&str> = without_brackets.split(" - ").collect();
    let mut kept_segments: Vec<&str> = Vec::with_capacity(segments.len());
    for (idx, seg) in segments.into_iter().enumerate() {
        if idx == 0 || !is_edition_noise(seg) {
            kept_segments.push(seg);
        }
    }
    let mut joined = kept_segments.join(" - ");

    // Also handle asymmetric dash spacing at the tail such as `Song- radio edit` or `Song -radio edit`.
    while let Some(dash_pos) = joined.rfind('-') {
        let prefix = joined[..dash_pos].trim_end();
        let suffix = joined[dash_pos + 1..].trim();
        if !prefix.is_empty() && is_edition_noise(suffix) {
            joined.truncate(prefix.len());
        } else {
            break;
        }
    }

    // 3. Tokenize and strip residual standalone edition markers (`remastered`, trailing `radio edit`).
    let raw_words = normalize_alnum_words(&joined);
    if raw_words.is_empty() {
        return String::new();
    }

    let mut words = strip_standalone_edition_words(&raw_words);
    if words.is_empty() {
        // Never wipe a track whose entire title was literally "Remastered".
        words = raw_words;
    }
    words.join(" ")
}

fn strip_edition_brackets(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut idx = 0usize;
    let bytes = input.as_bytes();

    while idx < bytes.len() {
        let b = bytes[idx];
        if b == b'(' || b == b'[' {
            let close = if b == b'(' { b')' } else { b']' };
            if let Some(rel_end) = bytes[idx + 1..].iter().position(|&c| c == close) {
                let inner = &input[idx + 1..idx + 1 + rel_end];
                if is_edition_noise(inner) {
                    out.push(' ');
                } else {
                    out.push_str(&input[idx..=idx + 1 + rel_end]);
                }
                idx += rel_end + 2;
                continue;
            }
        }
        if let Some(ch) = input[idx..].chars().next() {
            out.push(ch);
            idx += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn is_edition_noise(segment: &str) -> bool {
    let words = normalize_alnum_words(segment);
    if words.is_empty() {
        return false;
    }
    let has_remaster = words
        .iter()
        .any(|w| matches!(w.as_str(), "remaster" | "remastered" | "remastering"));
    let has_radio_edit = words
        .windows(2)
        .any(|pair| pair[0] == "radio" && pair[1] == "edit");
    has_remaster || has_radio_edit
}

fn strip_standalone_edition_words(words: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(words.len());
    let mut idx = 0usize;
    while idx < words.len() {
        let w = words[idx].as_str();
        if matches!(w, "remastered" | "remaster") {
            // If immediately preceded by a 4-digit remaster year and there is still title
            // content before that year (e.g. `song 2019 remastered`), drop the year too.
            if out.len() >= 2 && out.last().is_some_and(|prev| is_four_digit_year(prev)) {
                out.pop();
            }
            // If immediately followed by a 4-digit remaster year (e.g. `song remastered 2019`),
            // skip the trailing year as well.
            if words
                .get(idx + 1)
                .is_some_and(|next| is_four_digit_year(next))
            {
                idx += 2;
            } else {
                idx += 1;
            }
            continue;
        }
        out.push(words[idx].clone());
        idx += 1;
    }

    if out.len() >= 3 && out[out.len() - 2] == "radio" && out[out.len() - 1] == "edit" {
        out.truncate(out.len() - 2);
    }

    out
}

fn is_four_digit_year(word: &str) -> bool {
    word.len() == 4
        && word.bytes().all(|b| b.is_ascii_digit())
        && (1900..=2099).contains(&word.parse::<u16>().unwrap_or(0))
}

fn normalize_alnum_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    for ch in input.to_lowercase().chars() {
        if ch.is_alphanumeric() {
            current.push(ch);
        } else if ch == '\'' || ch == '\u{2019}' {
            // Drop apostrophes inside contractions (`don't` -> `dont`).
        } else if !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn compute_centroid_margin(centroids: &[(usize, Centroid)], row: &OccurrenceRow) -> f64 {
    if centroids.is_empty() {
        return 0.0;
    }
    let mut best = 0.0_f64;
    let mut second = 0.0_f64;
    for (_, cent) in centroids {
        let sim = cent.similarity(row);
        if sim > best {
            second = best;
            best = sim;
        } else if sim > second {
            second = sim;
        }
    }
    round3((best - second).max(0.0))
}

fn build_cluster_card(
    run_id: u64,
    group: usize,
    members: &[&OccurrenceRow],
    centroid: &Centroid,
    label_hint: String,
) -> ClusterCard {
    let cohesion = if members.is_empty() {
        0.0
    } else {
        members.iter().map(|r| centroid.similarity(r)).sum::<f64>() / members.len() as f64
    };
    let top_tags = top_counts_ref(
        members
            .iter()
            .flat_map(|r| r.tags.iter().map(String::as_str)),
        3,
    );
    let top_artists = top_counts_ref(members.iter().map(|r| r.artist.as_str()), 3);
    let mut bpms: Vec<f64> = members
        .iter()
        .filter_map(|r| r.bpm.filter(|b| b.is_finite()))
        .collect();
    bpms.sort_by(f64::total_cmp);
    let median_bpm = (!bpms.is_empty()).then(|| bpms[bpms.len() / 2]);
    let exemplars = members
        .iter()
        .take(3)
        .map(|r| format!("{} — {}", r.artist, r.title))
        .collect();

    ClusterCard {
        group,
        handle: format!("c:{run_id}.{group}"),
        count: members.len(),
        cohesion: round3(cohesion),
        label_hint,
        top_tags,
        top_artists,
        median_bpm,
        exemplars,
    }
}

#[derive(Debug, Clone)]
struct Centroid {
    tag_weights: HashMap<String, f64>,
    bpm: Option<f64>,
    energy: Option<f64>,
    valence: Option<f64>,
}

impl Centroid {
    fn from_rows(rows: &[OccurrenceRow]) -> Self {
        let refs: Vec<&OccurrenceRow> = rows.iter().collect();
        Self::from_row_refs(&refs)
    }

    fn from_row_refs(rows: &[&OccurrenceRow]) -> Self {
        let denom = rows.len().max(1) as f64;
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for row in rows {
            let mut row_seen: HashSet<&str> = HashSet::new();
            for tag in &row.tags {
                if !tag.is_empty() && row_seen.insert(tag.as_str()) {
                    *counts.entry(tag.as_str()).or_insert(0) += 1;
                }
            }
        }
        let mut pairs: Vec<(&str, usize)> = counts.into_iter().collect();
        pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        let tag_weights: HashMap<String, f64> = pairs
            .into_iter()
            .take(5)
            .map(|(tag, count)| (tag.to_owned(), (count as f64 / denom).clamp(0.0, 1.0)))
            .collect();

        let bpm = mean_opt(rows.iter().filter_map(|r| r.bpm.filter(|v| v.is_finite())));
        let energy = mean_opt(
            rows.iter()
                .filter_map(|r| r.energy.filter(|v| v.is_finite())),
        );
        let valence = mean_opt(
            rows.iter()
                .filter_map(|r| r.valence.filter(|v| v.is_finite())),
        );
        Self {
            tag_weights,
            bpm,
            energy,
            valence,
        }
    }

    fn similarity(&self, row: &OccurrenceRow) -> f64 {
        let mut weighted = 0.0;
        let mut total_w = 0.0;

        if !self.tag_weights.is_empty() && !row.tags.is_empty() {
            let hit_weight: f64 = row
                .tags
                .iter()
                .filter_map(|t| self.tag_weights.get(t).copied())
                .sum();
            let tag_sim = (hit_weight / row.tags.len().max(1) as f64).clamp(0.0, 1.0);
            weighted += 0.55 * tag_sim;
            total_w += 0.55;
        }
        if let (Some(cb), Some(rb)) = (self.bpm, row.bpm.filter(|v| v.is_finite())) {
            let bpm_sim = (1.0 - (cb - rb).abs() / 60.0).clamp(0.0, 1.0);
            weighted += 0.20 * bpm_sim;
            total_w += 0.20;
        }
        if let (Some(ce), Some(re)) = (self.energy, row.energy.filter(|v| v.is_finite())) {
            let e_sim = (1.0 - (ce - re).abs()).clamp(0.0, 1.0);
            weighted += 0.15 * e_sim;
            total_w += 0.15;
        }
        if let (Some(cv), Some(rv)) = (self.valence, row.valence.filter(|v| v.is_finite())) {
            let v_sim = (1.0 - (cv - rv).abs()).clamp(0.0, 1.0);
            weighted += 0.10 * v_sim;
            total_w += 0.10;
        }

        if total_w <= 0.0 {
            0.0
        } else {
            weighted / total_w
        }
    }
}

struct AcousticPoint<'a> {
    row: &'a OccurrenceRow,
    vec: [f64; 3],
}

fn build_tag_or_acoustic_prototypes(
    rows: &[OccurrenceRow],
    requested_k: Option<usize>,
) -> Vec<(String, Centroid)> {
    let k =
        requested_k.unwrap_or_else(|| ((rows.len() as f64).sqrt().round() as usize).clamp(2, 8));
    let dominant_tags = top_counts_ref(
        rows.iter().flat_map(|r| r.tags.iter().map(String::as_str)),
        k * 2,
    );
    let mut chosen: Vec<(String, Centroid, HashSet<usize>)> = Vec::new();

    for tag in dominant_tags {
        if chosen.len() >= k {
            break;
        }
        let mut matching: Vec<&OccurrenceRow> = Vec::new();
        let mut row_ids: HashSet<usize> = HashSet::new();
        for (idx, row) in rows.iter().enumerate() {
            if row.tags.iter().any(|t| t == &tag) {
                matching.push(row);
                row_ids.insert(idx);
            }
        }
        if !matching.is_empty() {
            let redundant = chosen.iter().any(|(_, _, existing_ids)| {
                let inter = existing_ids.intersection(&row_ids).count();
                let union = existing_ids.len() + row_ids.len() - inter;
                union > 0 && inter * 2 >= union
            });
            if !redundant {
                let cent = Centroid::from_row_refs(&matching);
                chosen.push((tag, cent, row_ids));
            }
        }
    }

    let covered_ids: HashSet<usize> = chosen
        .iter()
        .flat_map(|(_, _, ids)| ids.iter().copied())
        .collect();
    let mut prototypes: Vec<(String, Centroid)> = chosen
        .into_iter()
        .map(|(tag, cent, _)| (tag, cent))
        .collect();

    if prototypes.len() < k {
        let need = k - prototypes.len();
        let existing_labels: HashSet<String> =
            prototypes.iter().map(|(label, _)| label.clone()).collect();
        let candidates: Vec<&OccurrenceRow> = rows
            .iter()
            .enumerate()
            .filter(|(idx, row)| {
                row.kind == ItemKind::Track
                    && has_acoustic_feature(row)
                    && (covered_ids.is_empty() || !covered_ids.contains(idx))
            })
            .map(|(_, row)| row)
            .collect();

        let acoustic = build_acoustic_prototypes(&candidates, need, &existing_labels);
        prototypes.extend(acoustic);
    }

    prototypes
}

fn has_acoustic_feature(row: &OccurrenceRow) -> bool {
    row.bpm.is_some_and(f64::is_finite)
        || row.energy.is_some_and(f64::is_finite)
        || row.valence.is_some_and(f64::is_finite)
}

fn norm_bpm_opt(bpm: Option<f64>) -> Option<f64> {
    bpm.filter(|v| v.is_finite())
        .map(|b| ((b - 60.0) / 120.0).clamp(0.0, 1.0))
}

fn norm_unit_opt(val: Option<f64>) -> Option<f64> {
    val.filter(|v| v.is_finite()).map(|v| v.clamp(0.0, 1.0))
}

fn squared_dist_3d(a: [f64; 3], b: [f64; 3]) -> f64 {
    let d0 = a[0] - b[0];
    let d1 = a[1] - b[1];
    let d2 = a[2] - b[2];
    d0 * d0 + d1 * d1 + d2 * d2
}

fn build_acoustic_prototypes(
    candidates: &[&OccurrenceRow],
    need: usize,
    existing_labels: &HashSet<String>,
) -> Vec<(String, Centroid)> {
    if need == 0 || candidates.is_empty() {
        return Vec::new();
    }

    let mean_bpm = mean_opt(candidates.iter().filter_map(|r| norm_bpm_opt(r.bpm))).unwrap_or(0.5);
    let mean_energy =
        mean_opt(candidates.iter().filter_map(|r| norm_unit_opt(r.energy))).unwrap_or(0.5);
    let mean_valence =
        mean_opt(candidates.iter().filter_map(|r| norm_unit_opt(r.valence))).unwrap_or(0.5);
    let dataset_mean = [mean_bpm, mean_energy, mean_valence];

    let points: Vec<AcousticPoint<'_>> = candidates
        .iter()
        .map(|&row| {
            let v0 = norm_bpm_opt(row.bpm).unwrap_or(mean_bpm) + 0.0;
            let v1 = norm_unit_opt(row.energy).unwrap_or(mean_energy) + 0.0;
            let v2 = norm_unit_opt(row.valence).unwrap_or(mean_valence) + 0.0;
            AcousticPoint {
                row,
                vec: [v0, v1, v2],
            }
        })
        .collect();

    let distinct_points: HashSet<[u64; 3]> = points
        .iter()
        .map(|p| [p.vec[0].to_bits(), p.vec[1].to_bits(), p.vec[2].to_bits()])
        .collect();
    let target_k = need.min(distinct_points.len());
    if target_k == 0 {
        return Vec::new();
    }

    // Deterministic farthest-point seeding (no RNG).
    let Some((first_idx, _)) = points.iter().enumerate().min_by(|(a_idx, a), (b_idx, b)| {
        let da = squared_dist_3d(a.vec, dataset_mean);
        let db = squared_dist_3d(b.vec, dataset_mean);
        db.total_cmp(&da)
            .then_with(|| a.row.pos.cmp(&b.row.pos))
            .then_with(|| a.row.occ.cmp(&b.row.occ))
            .then_with(|| a_idx.cmp(b_idx))
    }) else {
        return Vec::new();
    };

    let mut centers: Vec<[f64; 3]> = Vec::with_capacity(target_k);
    centers.push(points[first_idx].vec);
    let mut min_dist_sq: Vec<f64> = points
        .iter()
        .map(|pt| squared_dist_3d(pt.vec, centers[0]))
        .collect();

    while centers.len() < target_k {
        let Some((best_idx, _)) = points.iter().enumerate().min_by(|(a_idx, a), (b_idx, b)| {
            min_dist_sq[*b_idx]
                .total_cmp(&min_dist_sq[*a_idx])
                .then_with(|| a.row.pos.cmp(&b.row.pos))
                .then_with(|| a.row.occ.cmp(&b.row.occ))
                .then_with(|| a_idx.cmp(b_idx))
        }) else {
            break;
        };
        if min_dist_sq[best_idx] <= 1e-6 {
            break;
        }
        let next_center = points[best_idx].vec;
        centers.push(next_center);
        for (idx, pt) in points.iter().enumerate() {
            let d = squared_dist_3d(pt.vec, next_center);
            if d < min_dist_sq[idx] {
                min_dist_sq[idx] = d;
            }
        }
    }

    // Deterministic Lloyd's k-means refinement (up to 10 iterations).
    let num_centers = centers.len();
    let mut assignments = vec![usize::MAX; points.len()];
    for _ in 0..10 {
        let mut changed = false;
        for (pt_idx, pt) in points.iter().enumerate() {
            let mut best_center = 0usize;
            let mut best_dist = squared_dist_3d(pt.vec, centers[0]);
            for (c_idx, &center) in centers.iter().enumerate().skip(1) {
                let d = squared_dist_3d(pt.vec, center);
                if d < best_dist {
                    best_dist = d;
                    best_center = c_idx;
                }
            }
            if assignments[pt_idx] != best_center {
                assignments[pt_idx] = best_center;
                changed = true;
            }
        }
        if !changed {
            break;
        }

        let mut sums = vec![[0.0_f64; 3]; num_centers];
        let mut counts = vec![0usize; num_centers];
        for (pt_idx, &c_idx) in assignments.iter().enumerate() {
            sums[c_idx][0] += points[pt_idx].vec[0];
            sums[c_idx][1] += points[pt_idx].vec[1];
            sums[c_idx][2] += points[pt_idx].vec[2];
            counts[c_idx] += 1;
        }
        for c_idx in 0..num_centers {
            if counts[c_idx] > 0 {
                let n = counts[c_idx] as f64;
                centers[c_idx] = [sums[c_idx][0] / n, sums[c_idx][1] / n, sums[c_idx][2] / n];
            }
        }
    }

    // Build centroids from final non-empty clusters.
    let mut grouped: Vec<Vec<&OccurrenceRow>> = vec![Vec::new(); num_centers];
    for (pt_idx, &c_idx) in assignments.iter().enumerate() {
        grouped[c_idx].push(points[pt_idx].row);
    }

    let mut acoustic_clusters: Vec<(Centroid, usize, &str)> = grouped
        .into_iter()
        .filter_map(|members| {
            let min_member = members
                .iter()
                .min_by(|a, b| a.pos.cmp(&b.pos).then_with(|| a.occ.cmp(&b.occ)))?;
            let cent = Centroid::from_row_refs(&members);
            Some((cent, min_member.pos, min_member.occ.as_str()))
        })
        .collect();

    // Sort deterministically by ascending energy, then BPM, then valence, then anchor position/occ.
    acoustic_clusters.sort_by(|a, b| {
        a.0.energy
            .unwrap_or(0.5)
            .total_cmp(&b.0.energy.unwrap_or(0.5))
            .then_with(|| {
                a.0.bpm
                    .unwrap_or(120.0)
                    .total_cmp(&b.0.bpm.unwrap_or(120.0))
            })
            .then_with(|| {
                a.0.valence
                    .unwrap_or(0.5)
                    .total_cmp(&b.0.valence.unwrap_or(0.5))
            })
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(b.2))
    });

    // Generate human-readable labels and deduplicate collisions deterministically.
    let base_labels: Vec<String> = acoustic_clusters
        .iter()
        .map(|(cent, _, _)| describe_acoustic_centroid(cent))
        .collect();

    let mut base_counts: HashMap<&str, usize> = HashMap::new();
    for label in &base_labels {
        *base_counts.entry(label.as_str()).or_insert(0) += 1;
    }

    let enriched_labels: Vec<String> = acoustic_clusters
        .iter()
        .zip(&base_labels)
        .map(|((cent, _, _), base)| {
            let collides = base_counts.get(base.as_str()).copied().unwrap_or(0) > 1
                || existing_labels.contains(base);
            if collides {
                disambiguate_acoustic_label(base, cent)
            } else {
                base.clone()
            }
        })
        .collect();

    let mut enriched_counts: HashMap<&str, usize> = HashMap::new();
    for label in &enriched_labels {
        *enriched_counts.entry(label.as_str()).or_insert(0) += 1;
    }

    let mut used_labels: HashSet<String> = existing_labels.clone();
    let mut seq_by_label: HashMap<&str, usize> = HashMap::new();
    let mut out = Vec::with_capacity(acoustic_clusters.len());
    for ((cent, _, _), label) in acoustic_clusters.into_iter().zip(&enriched_labels) {
        let needs_index = enriched_counts.get(label.as_str()).copied().unwrap_or(0) > 1
            || used_labels.contains(label.as_str());
        let final_label = if needs_index {
            let seq = seq_by_label.entry(label.as_str()).or_insert(0);
            loop {
                *seq += 1;
                let candidate = format!("{label} #{seq}");
                if used_labels.insert(candidate.clone()) {
                    break candidate;
                }
            }
        } else {
            used_labels.insert(label.clone());
            label.clone()
        };
        out.push((final_label, cent));
    }

    out
}

fn describe_acoustic_centroid(cent: &Centroid) -> String {
    let mood = match (cent.energy, cent.valence) {
        (Some(e), Some(v)) => Some(if e < 0.35 {
            if v >= 0.60 { "Gentle" } else { "Calm" }
        } else if e < 0.60 {
            if v < 0.35 { "Moody" } else { "Mellow" }
        } else if e < 0.80 {
            if v >= 0.50 { "Upbeat" } else { "Driving" }
        } else if v >= 0.60 {
            "Upbeat"
        } else {
            "Intense"
        }),
        (Some(e), None) => Some(if e < 0.35 {
            "Calm"
        } else if e < 0.60 {
            "Mellow"
        } else if e < 0.80 {
            "Upbeat"
        } else {
            "Intense"
        }),
        (None, Some(v)) => Some(if v < 0.35 {
            "Moody"
        } else if v < 0.65 {
            "Balanced"
        } else {
            "Bright"
        }),
        (None, None) => None,
    };

    match (mood, cent.bpm) {
        (Some(m), Some(bpm)) => format!("{m} / ~{} BPM", bpm.max(0.0).round() as u32),
        (None, Some(bpm)) => {
            let tempo_word = if bpm < 85.0 {
                "Slow"
            } else if bpm < 110.0 {
                "Midtempo"
            } else if bpm < 135.0 {
                "Upbeat"
            } else {
                "Fast"
            };
            format!("{tempo_word} / ~{} BPM", bpm.max(0.0).round() as u32)
        }
        (Some(m), None) => match (cent.energy, cent.valence) {
            (Some(e), _) => format!("{m} / energy {:.0}%", (e.clamp(0.0, 1.0) * 100.0).round()),
            (None, Some(v)) => {
                format!("{m} / valence {:.0}%", (v.clamp(0.0, 1.0) * 100.0).round())
            }
            (None, None) => m.to_owned(),
        },
        (None, None) => "Acoustic".to_owned(),
    }
}

fn disambiguate_acoustic_label(base: &str, cent: &Centroid) -> String {
    match (cent.energy, cent.valence, cent.bpm) {
        (Some(e), Some(v), _) => format!(
            "{base} (E {:.0}%, V {:.0}%)",
            (e.clamp(0.0, 1.0) * 100.0).round(),
            (v.clamp(0.0, 1.0) * 100.0).round()
        ),
        (Some(e), None, _) => format!("{base} (E {:.0}%)", (e.clamp(0.0, 1.0) * 100.0).round()),
        (None, Some(v), _) => format!("{base} (V {:.0}%)", (v.clamp(0.0, 1.0) * 100.0).round()),
        (None, None, Some(bpm)) => format!("{base} ({bpm:.1} BPM)"),
        (None, None, None) => base.to_owned(),
    }
}

fn top_counts_ref<'a, I: Iterator<Item = &'a str>>(iter: I, n: usize) -> Vec<String> {
    let mut map: HashMap<&'a str, usize> = HashMap::new();
    for item in iter {
        if !item.is_empty() {
            *map.entry(item).or_insert(0) += 1;
        }
    }
    let mut pairs: Vec<_> = map.into_iter().collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    pairs
        .into_iter()
        .take(n)
        .map(|(k, _)| k.to_owned())
        .collect()
}

fn mean_opt<I: Iterator<Item = f64>>(iter: I) -> Option<f64> {
    let vals: Vec<f64> = iter.collect();
    (!vals.is_empty()).then(|| vals.iter().sum::<f64>() / vals.len() as f64)
}

fn normalized_entropy<I: Iterator<Item = usize>>(counts: I) -> f64 {
    let vec: Vec<usize> = counts.filter(|&c| c > 0).collect();
    if vec.len() <= 1 {
        return 0.0;
    }
    let total: f64 = vec.iter().sum::<usize>() as f64;
    let h: f64 = vec
        .iter()
        .map(|&c| {
            let p = c as f64 / total;
            -p * p.ln()
        })
        .sum();
    (h / (vec.len() as f64).ln()).clamp(0.0, 1.0)
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn is_default_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower == "new playlist" || lower.starts_with("my playlist #") || lower == "untitled"
}

fn suggest_cleanup_action(pl: &PlaylistRecord, flags: &[String], unique_at_risk: usize) -> String {
    if !pl.owned_by_me && !pl.collaborative {
        return format!("spoticli unfollow {}", pl.short_ref);
    }
    if unique_at_risk > 0 {
        return format!("spoticli unfollow {} --orphans liked", pl.short_ref);
    }
    if flags
        .iter()
        .any(|f| f == "empty" || f.starts_with("subsumed:") || f.starts_with("twin:"))
    {
        return format!("spoticli unfollow {}", pl.short_ref);
    }
    format!("spoticli show {}", pl.short_ref)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lis_range_moves_reconstruct_target_order_including_duplicates() {
        let current = vec![
            "D".to_owned(),
            "A".to_owned(),
            "C".to_owned(),
            "A".to_owned(),
            "B".to_owned(),
        ];
        let desired = vec![
            "A".to_owned(),
            "B".to_owned(),
            "C".to_owned(),
            "D".to_owned(),
            "A".to_owned(),
        ];

        let moves = compute_lis_range_moves(&current, &desired).expect("same multiset");
        assert!(
            moves.len() <= 2,
            "expected minimal LIS moves, got {moves:?}"
        );

        let mut replay = current;
        for mv in moves {
            apply_range_move(
                &mut replay,
                mv.range_start,
                mv.insert_before,
                mv.range_length,
            );
        }
        assert_eq!(replay, desired);
    }
}
