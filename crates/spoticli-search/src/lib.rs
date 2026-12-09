use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use spoticli_core::{ErrorCode, Expr, OccurrenceRow, Result, SpotiError, parse_query};
use spoticli_store::Store;

const EMBED_DIM: usize = 256;
const RRF_K: f64 = 60.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    Lexical,
    Hybrid,
    Semantic,
}

impl SearchMode {
    pub fn parse_str(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "lexical" | "bm25" => Ok(Self::Lexical),
            "hybrid" | "rrf" => Ok(Self::Hybrid),
            "semantic" | "vector" => Ok(Self::Semantic),
            other => Err(SpotiError::new(
                ErrorCode::EBadArg,
                format!("unknown search mode `{other}` (expected lexical|hybrid|semantic)"),
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub r#ref: String,
    pub uri: String,
    pub artist: String,
    pub title: String,
    pub album: String,
    pub year: Option<i32>,
    pub tags: Vec<String>,
    pub score: f64,
    pub lexical_rank: Option<usize>,
    pub semantic_rank: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidencePack {
    pub query: String,
    pub mode: SearchMode,
    pub total_matches: usize,
    pub packed_hits: usize,
    pub approx_tokens: usize,
    pub max_tokens: usize,
    pub truncated: bool,
    pub hits: Vec<SearchHit>,
}

/// Deterministic 256-dim signed feature-hashing vector over character 3-grams, tokens, and tags.
fn embed_text(text: &str) -> [f32; EMBED_DIM] {
    let mut vec = [0.0_f32; EMBED_DIM];
    let normalized: String = text
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect();

    for token in normalized.split_whitespace() {
        accumulate_feature(&mut vec, token.as_bytes(), 2.0);
        let padded = format!("^{token}$");
        let bytes = padded.as_bytes();
        if bytes.len() >= 3 {
            for win in bytes.windows(3) {
                accumulate_feature(&mut vec, win, 1.0);
            }
        }
    }

    let norm = vec.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 1e-6 {
        for v in &mut vec {
            *v /= norm;
        }
    }
    vec
}

fn accumulate_feature(vec: &mut [f32; EMBED_DIM], bytes: &[u8], weight: f32) {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    let idx = (h as usize) & (EMBED_DIM - 1);
    let sign = if (h >> 32) & 1 == 0 { 1.0 } else { -1.0 };
    vec[idx] += sign * weight;
}

fn cosine(a: &[f32; EMBED_DIM], b: &[f32; EMBED_DIM]) -> f64 {
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    f64::from(dot)
}

pub fn hybrid_search(
    store: &Store,
    raw_query: &str,
    mode: SearchMode,
    limit: usize,
) -> Result<Vec<SearchHit>> {
    let expr = parse_query(raw_query)?;
    let free_terms = extract_free_terms(&expr);
    let structured_only = free_terms.is_empty();
    let free_text = free_terms.join(" ");

    let all_tracks = store.all_tracks_as_occurrences()?;
    let fts_limit = all_tracks.len().max(50);
    let candidates: Vec<OccurrenceRow> = all_tracks
        .into_iter()
        .filter(|row| {
            if structured_only {
                expr.evaluate(row, &|r, s| store.eval_membership(r, s))
                    .is_true()
            } else {
                eval_structured_only(&expr, row, store)
            }
        })
        .collect();

    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let mut lex_ranks: HashMap<String, usize> = HashMap::new();
    if !structured_only && mode != SearchMode::Semantic && !free_text.trim().is_empty() {
        let fts_hits = store.fts_search_tracks(&free_text, fts_limit)?;
        for (rank_zero, (tid, _score)) in fts_hits.into_iter().enumerate() {
            lex_ranks.insert(tid, rank_zero + 1);
        }
    }

    let mut sem_ranks: HashMap<String, usize> = HashMap::new();
    if !structured_only && mode != SearchMode::Lexical && !free_text.trim().is_empty() {
        let q_vec = embed_text(&free_text);
        let mut scored: Vec<(String, f64)> = candidates
            .iter()
            .filter_map(|row| {
                let tid = row.uri.as_deref()?.strip_prefix("spotify:track:")?;
                let doc = format!(
                    "{} {} {} {}",
                    row.title,
                    row.artist,
                    row.album,
                    row.tags.join(" ")
                );
                let sim = cosine(&q_vec, &embed_text(&doc));
                (sim > 0.05).then(|| (tid.to_owned(), sim))
            })
            .collect();
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        for (rank_zero, (tid, _)) in scored.into_iter().enumerate() {
            sem_ranks.insert(tid, rank_zero + 1);
        }
    }

    let mut hits: Vec<SearchHit> = candidates
        .into_iter()
        .filter_map(|row| {
            let uri = row.uri.clone()?;
            let tid = uri.strip_prefix("spotify:track:")?;
            let l_rank = lex_ranks.get(tid).copied();
            let s_rank = sem_ranks.get(tid).copied();

            let rrf_score = if structured_only {
                1.0
            } else {
                let l_part = l_rank.map_or(0.0, |r| 1.0 / (RRF_K + r as f64));
                let s_part = s_rank.map_or(0.0, |r| 1.0 / (RRF_K + r as f64));
                match mode {
                    SearchMode::Lexical => l_part,
                    SearchMode::Semantic => s_part,
                    SearchMode::Hybrid => l_part + s_part,
                }
            };

            if rrf_score <= 0.0 {
                return None;
            }
            Some(SearchHit {
                r#ref: row
                    .r#ref
                    .unwrap_or_else(|| format!("t:{}", &tid[..tid.len().min(5)])),
                uri,
                artist: row.artist,
                title: row.title,
                album: row.album,
                year: row.year,
                tags: row.tags,
                score: (rrf_score * 10_000.0).round() / 10_000.0,
                lexical_rank: l_rank,
                semantic_rank: s_rank,
            })
        })
        .collect();

    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.artist.cmp(&b.artist))
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.uri.cmp(&b.uri))
    });
    hits.truncate(limit);
    Ok(hits)
}

pub fn build_pack(
    store: &Store,
    query: &str,
    mode: SearchMode,
    max_tokens: usize,
) -> Result<EvidencePack> {
    let all_hits = hybrid_search(store, query, mode, 500)?;
    let total_matches = all_hits.len();
    let mut used_tokens = 32usize;
    let mut packed = Vec::new();
    let mut truncated = false;

    for hit in all_hits {
        let est_row_tokens =
            (hit.artist.len() + hit.title.len() + hit.album.len() + hit.tags.join(",").len() + 24)
                / 4;
        if used_tokens + est_row_tokens > max_tokens && !packed.is_empty() {
            truncated = true;
            break;
        }
        used_tokens += est_row_tokens;
        packed.push(hit);
    }

    Ok(EvidencePack {
        query: query.to_owned(),
        mode,
        total_matches,
        packed_hits: packed.len(),
        approx_tokens: used_tokens,
        max_tokens,
        truncated,
        hits: packed,
    })
}

fn extract_free_terms(expr: &Expr) -> Vec<String> {
    let mut out = Vec::new();
    collect_free(expr, &mut out);
    out
}

fn collect_free(expr: &Expr, out: &mut Vec<String>) {
    match expr {
        Expr::Pred(spoticli_core::Predicate::FreeText(t)) => out.push(t.clone()),
        Expr::And(items) | Expr::Or(items) => {
            for item in items {
                collect_free(item, out);
            }
        }
        Expr::Not(_) | Expr::MatchAll | Expr::Pred(_) => {}
    }
}

fn eval_structured_only(expr: &Expr, row: &OccurrenceRow, store: &Store) -> bool {
    match expr {
        Expr::MatchAll | Expr::Pred(spoticli_core::Predicate::FreeText(_)) => true,
        Expr::Pred(_) | Expr::Not(_) => expr
            .evaluate(row, &|r, s| store.eval_membership(r, s))
            .is_true(),
        Expr::And(items) => items
            .iter()
            .all(|item| eval_structured_only(item, row, store)),
        Expr::Or(items) => items
            .iter()
            .any(|item| eval_structured_only(item, row, store)),
    }
}

#[cfg(test)]
mod tests {
    use spoticli_core::{AudioFeatures, Coverage, ItemKind, PlaylistRecord};
    use spoticli_store::{IngestItem, Store};

    use super::{SearchMode, build_pack, hybrid_search};

    fn make_track(
        id: &str,
        artist: &str,
        title: &str,
        album: &str,
        year: Option<i32>,
        isrc: Option<&str>,
    ) -> IngestItem {
        IngestItem {
            kind: ItemKind::Track,
            track_id: Some(id.to_owned()),
            uri: Some(format!("spotify:track:{id}")),
            title: title.to_owned(),
            artist: artist.to_owned(),
            album: album.to_owned(),
            year,
            isrc: isrc.map(str::to_owned),
            added_at: Some("2024-01-01T00:00:00Z".to_owned()),
            playable: Some(true),
        }
    }

    fn make_playlist(id: &str, name: &str) -> PlaylistRecord {
        PlaylistRecord {
            id: id.to_owned(),
            short_ref: format!("p:{}", &id[..id.len().min(5)]),
            name: name.to_owned(),
            description: String::new(),
            owner_id: "me".to_owned(),
            owned_by_me: true,
            collaborative: false,
            public: Some(false),
            snapshot_id: Some(format!("snap-{id}")),
            coverage: Coverage::Complete,
            item_count: None,
            latest_view_id: None,
            last_added_at: None,
        }
    }

    fn set_bpm(store: &Store, track_id: &str, bpm: f64) {
        store
            .upsert_features(
                track_id,
                &AudioFeatures {
                    tempo: Some(bpm),
                    energy: Some(0.75),
                    valence: Some(0.55),
                    danceability: Some(0.7),
                    acousticness: Some(0.1),
                    instrumentalness: Some(0.2),
                },
            )
            .expect("upsert features");
    }

    fn seed_store() -> Store {
        let mut store = Store::open_in_memory().expect("open in-memory store");

        let pl_club = make_playlist("37i9dQZF1Club", "Club Night");
        let pl_chill = make_playlist("99x8aBCDeChill", "Late Chill");
        store.upsert_playlist_meta(&pl_club).expect("upsert club");
        store.upsert_playlist_meta(&pl_chill).expect("upsert chill");

        let t1 = make_track(
            "trk001house",
            "Daft Punk",
            "One More Time",
            "Discovery",
            Some(2001),
            Some("GBDUW0000059"),
        );
        let t2 = make_track(
            "trk002house",
            "Daft Punk",
            "Around the World",
            "Homework",
            Some(1997),
            Some("GBDUW9700001"),
        );
        let t3 = make_track(
            "trk003techno",
            "Jeff Mills",
            "The Bells",
            "Purpose Maker",
            Some(1996),
            Some("USPMK9600001"),
        );
        let t4 = make_track(
            "trk004trip",
            "Massive Attack",
            "Teardrop",
            "Mezzanine",
            Some(1998),
            Some("GBAAA9800001"),
        );
        let t5 = make_track(
            "trk005modern",
            "Bicep",
            "Glue",
            "Bicep",
            Some(2017),
            Some("GBNJA1700001"),
        );

        store
            .ingest_playlist_view(
                &pl_club.id,
                Some("snap-club-1"),
                Coverage::Complete,
                "2024-02-01T00:00:00Z",
                &[t1.clone(), t2.clone(), t3.clone()],
            )
            .expect("ingest club");
        store
            .ingest_playlist_view(
                &pl_chill.id,
                Some("snap-chill-1"),
                Coverage::Complete,
                "2024-02-02T00:00:00Z",
                &[t4.clone(), t5.clone()],
            )
            .expect("ingest chill");

        // Mark t1 and t4 as liked; t2, t3, t5 are not liked.
        store
            .upsert_liked(&t1, "2024-02-10T00:00:00Z")
            .expect("like t1");
        store
            .upsert_liked(&t4, "2024-02-11T00:00:00Z")
            .expect("like t4");

        set_bpm(&store, "trk001house", 123.0);
        set_bpm(&store, "trk002house", 121.0);
        set_bpm(&store, "trk003techno", 136.0);
        set_bpm(&store, "trk004trip", 77.0);
        set_bpm(&store, "trk005modern", 130.0);

        store
            .add_tags("trk001house", &["house", "french"])
            .expect("tags t1");
        store
            .add_tags("trk002house", &["house", "classic"])
            .expect("tags t2");
        store
            .add_tags("trk003techno", &["techno", "detroit"])
            .expect("tags t3");
        store
            .add_tags("trk004trip", &["trip-hop", "bristol"])
            .expect("tags t4");
        store
            .add_tags("trk005modern", &["breakbeat", "house"])
            .expect("tags t5");

        store
    }

    #[test]
    fn structured_only_queries_work_across_all_search_modes() {
        let store = seed_store();

        for mode in [
            SearchMode::Hybrid,
            SearchMode::Semantic,
            SearchMode::Lexical,
        ] {
            let bpm_hits =
                hybrid_search(&store, "bpm:120..132", mode, 50).expect("bpm query succeeds");
            let titles: Vec<(&str, &str)> = bpm_hits
                .iter()
                .map(|h| (h.artist.as_str(), h.title.as_str()))
                .collect();
            assert_eq!(
                titles,
                vec![
                    ("Bicep", "Glue"),
                    ("Daft Punk", "Around the World"),
                    ("Daft Punk", "One More Time"),
                ],
                "mode {mode:?} should return deterministic artist+title order for bpm:120..132"
            );
            for hit in &bpm_hits {
                assert!(
                    (hit.score - 1.0).abs() < 1e-9,
                    "structured-only hit in {mode:?} should score 1.0, got {}",
                    hit.score
                );
                assert!(hit.lexical_rank.is_none());
                assert!(hit.semantic_rank.is_none());
            }

            let year_hits =
                hybrid_search(&store, "year:1995..2002", mode, 50).expect("year query succeeds");
            let year_uris: Vec<&str> = year_hits.iter().map(|h| h.uri.as_str()).collect();
            assert_eq!(
                year_uris,
                vec![
                    "spotify:track:trk002house",
                    "spotify:track:trk001house",
                    "spotify:track:trk003techno",
                    "spotify:track:trk004trip",
                ],
                "mode {mode:?} should return all 1995..2002 tracks"
            );
        }
    }

    #[test]
    fn isrc_structured_query_is_hyphen_insensitive_in_hybrid_mode() {
        let store = seed_store();

        let exact = hybrid_search(&store, "isrc:GBAAA9800001", SearchMode::Hybrid, 10)
            .expect("exact isrc query");
        assert_eq!(exact.len(), 1);
        assert_eq!(exact[0].title, "Teardrop");
        assert!((exact[0].score - 1.0).abs() < 1e-9);

        let hyphenated = hybrid_search(&store, "isrc:gb-aaa-98-00001", SearchMode::Hybrid, 10)
            .expect("hyphenated isrc query");
        assert_eq!(hyphenated.len(), 1);
        assert_eq!(hyphenated[0].uri, "spotify:track:trk004trip");

        let miss = hybrid_search(&store, "isrc:ZZ-ZZZ-00-99999", SearchMode::Hybrid, 10)
            .expect("non-matching isrc query");
        assert!(miss.is_empty());
    }

    #[test]
    fn membership_predicates_filter_structured_and_hybrid_queries() {
        let store = seed_store();
        let club_uris = [
            "spotify:track:trk001house",
            "spotify:track:trk002house",
            "spotify:track:trk003techno",
        ];
        let chill_uris = ["spotify:track:trk004trip", "spotify:track:trk005modern"];

        let in_club = hybrid_search(&store, "in:p:37i9", SearchMode::Hybrid, 20)
            .expect("in:p:37i9 structured query");
        let in_club_uris: Vec<&str> = in_club.iter().map(|h| h.uri.as_str()).collect();
        assert_eq!(
            in_club_uris,
            vec![
                "spotify:track:trk002house",
                "spotify:track:trk001house",
                "spotify:track:trk003techno",
            ]
        );

        let not_liked = hybrid_search(&store, "-in:liked", SearchMode::Hybrid, 20)
            .expect("-in:liked structured query");
        let not_liked_uris: Vec<&str> = not_liked.iter().map(|h| h.uri.as_str()).collect();
        assert_eq!(
            not_liked_uris,
            vec![
                "spotify:track:trk005modern",
                "spotify:track:trk002house",
                "spotify:track:trk003techno",
            ]
        );

        let club_techno = hybrid_search(&store, "in:p:37i9 techno", SearchMode::Hybrid, 20)
            .expect("in:p:37i9 techno hybrid query");
        assert!(!club_techno.is_empty());
        assert_eq!(club_techno[0].uri, "spotify:track:trk003techno");
        assert_eq!(club_techno[0].lexical_rank, Some(1));
        assert!(
            club_techno
                .iter()
                .all(|h| club_uris.contains(&h.uri.as_str())),
            "in:p:37i9 must exclude tracks outside p:37i9"
        );

        let club_house = hybrid_search(&store, "in:p:37i9 house", SearchMode::Hybrid, 20)
            .expect("in:p:37i9 house hybrid query");
        let club_house_uris: Vec<&str> = club_house.iter().map(|h| h.uri.as_str()).collect();
        assert!(club_house_uris.contains(&"spotify:track:trk001house"));
        assert!(club_house_uris.contains(&"spotify:track:trk002house"));
        assert!(
            !club_house_uris.contains(&"spotify:track:trk005modern"),
            "chill house track must be excluded by in:p:37i9"
        );
        assert!(
            club_house
                .iter()
                .all(|h| club_uris.contains(&h.uri.as_str()))
        );

        let chill_house = hybrid_search(&store, "in:p:99x8 house", SearchMode::Hybrid, 20)
            .expect("in:p:99x8 house hybrid query");
        assert!(!chill_house.is_empty());
        assert_eq!(chill_house[0].uri, "spotify:track:trk005modern");
        assert!(
            chill_house
                .iter()
                .all(|h| chill_uris.contains(&h.uri.as_str())),
            "in:p:99x8 must exclude tracks outside p:99x8"
        );

        let chill_techno_lex = hybrid_search(&store, "in:p:99x8 techno", SearchMode::Lexical, 20)
            .expect("in:p:99x8 techno lexical query");
        assert!(
            chill_techno_lex.is_empty(),
            "techno track is not in p:99x8 chill playlist"
        );

        let unliked_house = hybrid_search(&store, "-in:liked house", SearchMode::Hybrid, 20)
            .expect("-in:liked house hybrid query");
        let unliked_house_uris: Vec<&str> = unliked_house.iter().map(|h| h.uri.as_str()).collect();
        assert!(
            !unliked_house_uris.contains(&"spotify:track:trk001house"),
            "liked house track must be excluded by -in:liked"
        );
        assert!(
            !unliked_house_uris.contains(&"spotify:track:trk004trip"),
            "liked trip-hop track must be excluded by -in:liked"
        );
        assert!(unliked_house_uris.contains(&"spotify:track:trk002house"));
        assert!(unliked_house_uris.contains(&"spotify:track:trk005modern"));

        let club_unliked_house =
            hybrid_search(&store, "in:p:37i9 -in:liked house", SearchMode::Hybrid, 20)
                .expect("in:p:37i9 -in:liked house hybrid query");
        let club_unliked_uris: Vec<&str> =
            club_unliked_house.iter().map(|h| h.uri.as_str()).collect();
        assert!(club_unliked_uris.contains(&"spotify:track:trk002house"));
        assert!(!club_unliked_uris.contains(&"spotify:track:trk001house"));
        assert!(!club_unliked_uris.contains(&"spotify:track:trk005modern"));

        let grouped_daft = hybrid_search(
            &store,
            "(tag:house | tag:techno) daft",
            SearchMode::Hybrid,
            20,
        )
        .expect("grouped or + free text query");
        let grouped_uris: Vec<&str> = grouped_daft.iter().map(|h| h.uri.as_str()).collect();
        assert!(grouped_uris.contains(&"spotify:track:trk001house"));
        assert!(grouped_uris.contains(&"spotify:track:trk002house"));
        assert!(!grouped_uris.contains(&"spotify:track:trk004trip"));

        // Verify saved set membership (in:s:<name>) works as well.
        let rows: Vec<_> = store
            .all_tracks_as_occurrences()
            .expect("all occurrences")
            .into_iter()
            .filter(|r| r.uri.as_deref() == Some("spotify:track:trk004trip"))
            .collect();
        store
            .save_set("late", "test", "2024-03-01T00:00:00Z", &rows)
            .expect("save set");
        let in_set = hybrid_search(&store, "in:s:late", SearchMode::Hybrid, 10)
            .expect("in:s:late structured query");
        assert_eq!(in_set.len(), 1);
        assert_eq!(in_set[0].uri, "spotify:track:trk004trip");
    }

    #[test]
    fn liked_only_tracks_are_indexed_for_lexical_and_hybrid_search() {
        let store = seed_store();
        let solo_liked = make_track(
            "trk999solo",
            "Boards of Canada",
            "Roygbiv",
            "Music Has the Right to Children",
            Some(1998),
            Some("GBWAR9800001"),
        );
        store
            .upsert_liked(&solo_liked, "2024-03-01T00:00:00Z")
            .expect("upsert liked-only track");

        for mode in [SearchMode::Lexical, SearchMode::Hybrid] {
            let hits =
                hybrid_search(&store, "Roygbiv", mode, 10).expect("liked-only free-text search");
            assert_eq!(
                hits.len(),
                1,
                "liked-only track should be found in {mode:?} mode"
            );
            assert_eq!(hits[0].uri, "spotify:track:trk999solo");
            assert!(
                hits[0].lexical_rank.is_some(),
                "liked-only track should appear in FTS5 index"
            );
        }

        let liked_filter = hybrid_search(&store, "in:liked Roygbiv", SearchMode::Hybrid, 10)
            .expect("in:liked + free-text search");
        assert_eq!(liked_filter.len(), 1);
        assert_eq!(liked_filter[0].uri, "spotify:track:trk999solo");
    }

    #[test]
    fn build_pack_respects_max_tokens_on_structured_and_hybrid_queries() {
        let store = seed_store();

        let structured_tight = build_pack(&store, "bpm:120..132", SearchMode::Hybrid, 60)
            .expect("structured pack with tight token budget");
        assert_eq!(structured_tight.total_matches, 3);
        assert!(structured_tight.truncated);
        assert!(structured_tight.packed_hits < structured_tight.total_matches);
        assert_eq!(structured_tight.packed_hits, structured_tight.hits.len());
        assert!(structured_tight.approx_tokens <= structured_tight.max_tokens);

        let structured_wide = build_pack(&store, "bpm:120..132", SearchMode::Hybrid, 1000)
            .expect("structured pack with wide token budget");
        assert_eq!(structured_wide.total_matches, 3);
        assert!(!structured_wide.truncated);
        assert_eq!(structured_wide.packed_hits, 3);

        let hybrid_tight = build_pack(&store, "bpm:120..132 house", SearchMode::Hybrid, 60)
            .expect("hybrid pack with tight token budget");
        assert_eq!(hybrid_tight.total_matches, 3);
        assert!(hybrid_tight.truncated);
        assert!(hybrid_tight.packed_hits < hybrid_tight.total_matches);
        assert_eq!(hybrid_tight.packed_hits, hybrid_tight.hits.len());
        assert!(hybrid_tight.approx_tokens <= hybrid_tight.max_tokens);

        let hybrid_wide = build_pack(&store, "bpm:120..132 house", SearchMode::Hybrid, 1000)
            .expect("hybrid pack with wide token budget");
        assert_eq!(hybrid_wide.total_matches, 3);
        assert!(!hybrid_wide.truncated);
        assert_eq!(hybrid_wide.packed_hits, 3);
    }
}
