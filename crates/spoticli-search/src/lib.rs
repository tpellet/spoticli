use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use spoticli_core::{ErrorCode, EvalTri, Expr, OccurrenceRow, Result, SpotiError, parse_query};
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
    let free_text = if free_terms.is_empty() {
        raw_query.to_owned()
    } else {
        free_terms.join(" ")
    };

    let candidates: Vec<OccurrenceRow> = store
        .all_tracks_as_occurrences()?
        .into_iter()
        .filter(|row| {
            if free_terms.is_empty() {
                expr.evaluate(row, &|_, _| EvalTri::False).is_true()
            } else {
                eval_structured_only(&expr, row)
            }
        })
        .collect();

    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let mut lex_ranks: HashMap<String, usize> = HashMap::new();
    if mode != SearchMode::Semantic && !free_text.trim().is_empty() {
        let fts_hits = store.fts_search_tracks(&free_text, candidates.len().max(50))?;
        for (rank_zero, (tid, _score)) in fts_hits.into_iter().enumerate() {
            lex_ranks.insert(tid, rank_zero + 1);
        }
    }

    let mut sem_ranks: HashMap<String, usize> = HashMap::new();
    if mode != SearchMode::Lexical && !free_text.trim().is_empty() {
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

            let rrf_score = if free_terms.is_empty() && mode == SearchMode::Lexical {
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

fn eval_structured_only(expr: &Expr, row: &OccurrenceRow) -> bool {
    match expr {
        Expr::MatchAll | Expr::Pred(spoticli_core::Predicate::FreeText(_)) => true,
        Expr::Pred(_) => expr.evaluate(row, &|_, _| EvalTri::False).is_true(),
        Expr::Not(inner) => match inner.as_ref() {
            Expr::Pred(spoticli_core::Predicate::FreeText(_)) => true,
            _ => expr.evaluate(row, &|_, _| EvalTri::False).is_true(),
        },
        Expr::And(items) => items.iter().all(|i| eval_structured_only(i, row)),
        Expr::Or(items) => items.iter().any(|i| eval_structured_only(i, row)),
    }
}
