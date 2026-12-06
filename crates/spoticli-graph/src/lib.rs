use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use spoticli_core::{Coverage, ItemKind, OccurrenceRow, PlaylistRecord, Result};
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
            if !occs.is_empty() && total_plays == 0 && flags.iter().any(|f| f == "stale") {
                flags.push("unplayed".to_owned());
            }

            unique_at_risk = occs
                .iter()
                .filter(|r| !r.liked && r.playlist_count <= 1 && r.kind == ItemKind::Track)
                .count();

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
        let cohesion =
            members.iter().map(|r| cent.similarity(r)).sum::<f64>() / members.len() as f64;
        let top_tags = top_counts(members.iter().flat_map(|r| r.tags.iter().cloned()), 3);
        let top_artists = top_counts(members.iter().map(|r| r.artist.clone()), 3);
        let mut bpms: Vec<f64> = members.iter().filter_map(|r| r.bpm).collect();
        bpms.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let median_bpm = (!bpms.is_empty()).then(|| bpms[bpms.len() / 2]);
        let label_hint = if !seed_playlists.is_empty() {
            seed_label.clone()
        } else if !top_tags.is_empty() {
            top_tags.join(" / ")
        } else {
            seed_label.clone()
        };
        let exemplars = members
            .iter()
            .take(3)
            .map(|r| format!("{} — {}", r.artist, r.title))
            .collect();

        cards.push(ClusterCard {
            group,
            handle: format!("c:{run_id}.{group}"),
            count: members.len(),
            cohesion: round3(cohesion),
            label_hint,
            top_tags,
            top_artists,
            median_bpm,
            exemplars,
        });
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

#[derive(Debug, Clone)]
struct Centroid {
    tags: HashSet<String>,
    bpm: Option<f64>,
    energy: Option<f64>,
    valence: Option<f64>,
}

impl Centroid {
    fn from_rows(rows: &[OccurrenceRow]) -> Self {
        let top = top_counts(rows.iter().flat_map(|r| r.tags.iter().cloned()), 5);
        let bpm = mean_opt(rows.iter().filter_map(|r| r.bpm));
        let energy = mean_opt(rows.iter().filter_map(|r| r.energy));
        let valence = mean_opt(rows.iter().filter_map(|r| r.valence));
        Self {
            tags: top.into_iter().collect(),
            bpm,
            energy,
            valence,
        }
    }

    fn similarity(&self, row: &OccurrenceRow) -> f64 {
        let mut weighted = 0.0;
        let mut total_w = 0.0;

        if !self.tags.is_empty() && !row.tags.is_empty() {
            let hits = row.tags.iter().filter(|t| self.tags.contains(*t)).count();
            let tag_sim = (hits as f64 / row.tags.len().max(1) as f64).clamp(0.0, 1.0);
            weighted += 0.55 * tag_sim;
            total_w += 0.55;
        }
        if let (Some(cb), Some(rb)) = (self.bpm, row.bpm) {
            let bpm_sim = (1.0 - (cb - rb).abs() / 60.0).clamp(0.0, 1.0);
            weighted += 0.20 * bpm_sim;
            total_w += 0.20;
        }
        if let (Some(ce), Some(re)) = (self.energy, row.energy) {
            let e_sim = (1.0 - (ce - re).abs()).clamp(0.0, 1.0);
            weighted += 0.15 * e_sim;
            total_w += 0.15;
        }
        if let (Some(cv), Some(rv)) = (self.valence, row.valence) {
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

fn build_tag_or_acoustic_prototypes(
    rows: &[OccurrenceRow],
    requested_k: Option<usize>,
) -> Vec<(String, Centroid)> {
    let k =
        requested_k.unwrap_or_else(|| ((rows.len() as f64).sqrt().round() as usize).clamp(2, 8));
    let dominant_tags = top_counts(rows.iter().flat_map(|r| r.tags.iter().cloned()), k * 2);
    let mut chosen: Vec<(String, Centroid)> = Vec::new();

    for tag in dominant_tags {
        if chosen.len() >= k {
            break;
        }
        let matching: Vec<OccurrenceRow> = rows
            .iter()
            .filter(|r| r.tags.contains(&tag))
            .cloned()
            .collect();
        if !matching.is_empty() {
            let cent = Centroid::from_rows(&matching);
            let redundant = chosen
                .iter()
                .any(|(_, existing)| existing.tags.intersection(&cent.tags).count() >= 2);
            if !redundant {
                chosen.push((tag, cent));
            }
        }
    }
    chosen
}

fn top_counts<I: Iterator<Item = String>>(iter: I, n: usize) -> Vec<String> {
    let mut map: HashMap<String, usize> = HashMap::new();
    for item in iter {
        if !item.is_empty() {
            *map.entry(item).or_insert(0) += 1;
        }
    }
    let mut pairs: Vec<_> = map.into_iter().collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    pairs.into_iter().take(n).map(|(k, _)| k).collect()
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
        return format!(
            "spoticli unfollow {} --salvage-orphans new:\"[Archive] Salvage\"",
            pl.short_ref
        );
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
