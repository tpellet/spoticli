use std::io::IsTerminal;

use serde::Serialize;

use serde_json::{Map, Value};

use crate::error::{ErrorCode, Result, SpotiError};

const MAX_CELL_CHARS: usize = 40;
const INLINE_ARRAY_MAX_CHARS: usize = 80;
const PRIORITY_COLUMNS: &[&str] = &[
    "occ",
    "pos",
    "short_ref",
    "ref",
    "id",
    "name",
    "artist",
    "title",
    "album",
    "year",
    "kind",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Auto,
    Toon,
    Json,
    Jsonl,
    Compact,
    Human,
}

impl OutputFormat {
    pub fn parse_str(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "toon" => Ok(Self::Toon),
            "json" => Ok(Self::Json),
            "jsonl" | "ndjson" => Ok(Self::Jsonl),
            "compact" => Ok(Self::Compact),
            "human" | "table" | "tty" => Ok(Self::Human),
            other => Err(SpotiError::new(
                ErrorCode::EBadArg,
                format!("unknown output format `{other}` (expected toon|json|jsonl|compact|human)"),
            )),
        }
    }

    #[must_use]
    pub fn resolve(self) -> Self {
        match self {
            Self::Auto => {
                if std::io::stdout().is_terminal() {
                    Self::Human
                } else {
                    Self::Toon
                }
            }
            explicit => explicit,
        }
    }
}

pub fn render_value<T: Serialize>(value: &T, format: OutputFormat) -> Result<String> {
    match format.resolve() {
        OutputFormat::Toon | OutputFormat::Auto => {
            let json_val = serde_json::to_value(value).map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("serialization failed: {err}"))
            })?;
            Ok(toon::encode(json_val, None))
        }
        OutputFormat::Human => {
            let json_val = serde_json::to_value(value).map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("serialization failed: {err}"))
            })?;
            Ok(render_human(&json_val))
        }
        OutputFormat::Json => serde_json::to_string_pretty(value).map_err(|err| {
            SpotiError::new(ErrorCode::EInternal, format!("json encode failed: {err}"))
        }),
        OutputFormat::Compact => serde_json::to_string(value).map_err(|err| {
            SpotiError::new(
                ErrorCode::EInternal,
                format!("compact json encode failed: {err}"),
            )
        }),
        OutputFormat::Jsonl => {
            let json_val = serde_json::to_value(value).map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("jsonl encode failed: {err}"))
            })?;
            if let Some(items) = json_val.get("data").and_then(Value::as_array) {
                let mut lines = Vec::with_capacity(items.len() + 2);
                if let Some(meta) = json_val.get("meta") {
                    lines.push(
                        serde_json::to_string(&serde_json::json!({
                            "record": "begin",
                            "meta": meta,
                        }))
                        .unwrap_or_default(),
                    );
                }
                for row in items {
                    lines.push(serde_json::to_string(row).unwrap_or_default());
                }
                lines.push(
                    serde_json::to_string(&serde_json::json!({
                        "record": "end",
                        "count": items.len(),
                    }))
                    .unwrap_or_default(),
                );
                Ok(lines.join("\n"))
            } else {
                serde_json::to_string(&json_val).map_err(|err| {
                    SpotiError::new(ErrorCode::EInternal, format!("jsonl encode failed: {err}"))
                })
            }
        }
    }
}

pub fn render_human(value: &Value) -> String {
    if let Some(err_obj) = value.get("error").and_then(Value::as_object) {
        return render_error_envelope(err_obj);
    }

    if let Some(obj) = value.as_object()
        && let Some(meta) = obj.get("meta").and_then(Value::as_object)
        && let Some(data) = obj.get("data")
    {
        return render_response_envelope(meta, data, obj);
    }

    render_arbitrary(value, 0)
}

fn render_error_envelope(err: &Map<String, Value>) -> String {
    let mut lines = Vec::new();
    let code = err.get("code").and_then(Value::as_str).unwrap_or("ERROR");
    let msg = err
        .get("msg")
        .and_then(Value::as_str)
        .unwrap_or("unknown error");
    let header = match err.get("exit").and_then(Value::as_i64) {
        Some(exit) => format!("error [{code}] (exit {exit}): {msg}"),
        None => format!("error [{code}]: {msg}"),
    };
    lines.push(header);

    if let Some(fix) = err.get("fix").and_then(Value::as_str)
        && !fix.is_empty()
    {
        lines.push(format!("  fix: {fix}"));
    }

    if let Some(secs) = err
        .get("retry_after_s")
        .or_else(|| err.get("retry_after"))
        .and_then(Value::as_u64)
    {
        lines.push(format!("  retry_after: {secs}s"));
    }

    if let Some(examples) = err.get("examples").and_then(Value::as_array)
        && !examples.is_empty()
    {
        lines.push("  examples:".to_owned());
        for ex in examples {
            lines.push(format!("    - {}", format_scalar(ex)));
        }
    }

    if let Some(candidates) = err.get("candidates").and_then(Value::as_array)
        && !candidates.is_empty()
    {
        lines.push("  candidates:".to_owned());
        for cand in candidates {
            if let Some(c) = cand.as_object() {
                let r = c.get("ref").and_then(Value::as_str).unwrap_or("-");
                let name = c.get("name").and_then(Value::as_str).unwrap_or("");
                let owner = c.get("owner").and_then(Value::as_str).unwrap_or("");
                let items = c.get("items").and_then(Value::as_u64);
                let detail = match (owner.is_empty(), items) {
                    (false, Some(n)) => {
                        let unit = if n == 1 { "item" } else { "items" };
                        format!("({owner}, {n} {unit})")
                    }
                    (false, None) => format!("({owner})"),
                    (true, Some(n)) => {
                        let unit = if n == 1 { "item" } else { "items" };
                        format!("({n} {unit})")
                    }
                    (true, None) => String::new(),
                };
                if detail.is_empty() {
                    lines.push(format!("    {r}  {name}"));
                } else {
                    lines.push(format!("    {r}  {name}  {detail}"));
                }
            } else {
                lines.push(format!("    - {}", format_inline(cand)));
            }
        }
    }

    lines.join("\n")
}

fn render_response_envelope(
    meta: &Map<String, Value>,
    data: &Value,
    root: &Map<String, Value>,
) -> String {
    let mut lines = Vec::new();
    lines.push(render_meta_header(meta));

    let body = render_arbitrary(data, 0);
    if !body.is_empty() {
        lines.push(body);
    }

    let warnings = root
        .get("warnings")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty());
    let next_steps = root
        .get("next_steps")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty());

    if warnings.is_some() || next_steps.is_some() {
        lines.push(String::new());
    }

    if let Some(warns) = warnings {
        for warn in warns {
            lines.push(format!("warning: {}", format_scalar(warn)));
        }
    }

    if let Some(steps) = next_steps {
        lines.push("next:".to_owned());
        for step in steps {
            if let Some(s) = step.as_object() {
                let cmd = s.get("cmd").and_then(Value::as_str).unwrap_or("");
                let why = s.get("why").and_then(Value::as_str).unwrap_or("");
                if why.is_empty() {
                    lines.push(format!("  {cmd}"));
                } else {
                    lines.push(format!("  {cmd}  # {why}"));
                }
            } else {
                lines.push(format!("  {}", format_inline(step)));
            }
        }
    }

    lines.join("\n")
}

fn render_meta_header(meta: &Map<String, Value>) -> String {
    let kind = meta.get("kind").and_then(Value::as_str).unwrap_or("result");
    let mut parts = vec![format!("[{kind}]")];

    if let Some(selected) = meta.get("selected").and_then(Value::as_u64) {
        parts.push(format!("selected={selected}"));
    }
    if let Some(shown) = meta.get("shown").and_then(Value::as_u64) {
        parts.push(format!("shown={shown}"));
    }
    if let Some(view) = meta.get("view").and_then(Value::as_str)
        && !view.is_empty()
    {
        parts.push(format!("view={view}"));
    }
    if let Some(set) = meta.get("set").and_then(Value::as_str)
        && !set.is_empty()
    {
        parts.push(format!("set={set}"));
    }
    if let Some(coverage) = meta.get("coverage").and_then(Value::as_str)
        && !coverage.is_empty()
    {
        parts.push(format!("coverage={coverage}"));
    }
    if let Some(cursor) = meta.get("next_cursor").and_then(Value::as_str)
        && !cursor.is_empty()
    {
        parts.push(format!("cursor={cursor}"));
    }
    if let Some(took_ms) = meta.get("took_ms").and_then(Value::as_u64) {
        parts.push(format!("({took_ms}ms)"));
    }

    parts.join(" ")
}

fn render_arbitrary(value: &Value, indent: usize) -> String {
    match value {
        Value::Array(items) => render_array(items, indent),
        Value::Object(map) => render_object(map, indent),
        scalar => format!("{}{}", " ".repeat(indent), format_scalar(scalar)),
    }
}

fn render_array(items: &[Value], indent: usize) -> String {
    let pad = " ".repeat(indent);
    if items.is_empty() {
        return format!("{pad}(0 rows)");
    }
    if items.iter().all(Value::is_object) {
        if is_rich_object_array(items) {
            return items
                .iter()
                .filter_map(Value::as_object)
                .map(|obj| render_object(obj, indent))
                .collect::<Vec<_>>()
                .join("\n\n");
        }
        return render_table(items, indent);
    }
    items
        .iter()
        .map(|item| format!("{pad}- {}", format_inline(item)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_rich_object_array(items: &[Value]) -> bool {
    items.iter().any(|row| {
        row.as_object().is_some_and(|obj| {
            obj.values().any(|val| match val {
                Value::Object(_) => true,
                Value::Array(arr) => arr.iter().any(|el| {
                    el.is_object()
                        || el.is_array()
                        || el.as_str().is_some_and(|s| s.chars().count() > 48)
                }),
                _ => false,
            })
        })
    })
}

fn render_table(rows: &[Value], indent: usize) -> String {
    let pad = " ".repeat(indent);
    let mut columns: Vec<&str> = Vec::new();
    for row in rows {
        if let Some(obj) = row.as_object() {
            for key in obj.keys() {
                let key_str = key.as_str();
                if !columns.contains(&key_str) {
                    columns.push(key_str);
                }
            }
        }
    }

    columns.retain(|&col| {
        rows.iter().any(|row| {
            row.as_object()
                .and_then(|obj| obj.get(col))
                .is_some_and(|val| !is_empty_value(val))
        })
    });

    if columns.is_empty() {
        return format!("{pad}({} rows)", rows.len());
    }

    columns.sort_by(|a, b| {
        let pa = PRIORITY_COLUMNS.iter().position(|p| p == a);
        let pb = PRIORITY_COLUMNS.iter().position(|p| p == b);
        match (pa, pb) {
            (Some(ia), Some(ib)) => ia.cmp(&ib),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.cmp(b),
        }
    });

    let mut grid: Vec<Vec<String>> = Vec::with_capacity(rows.len());
    let mut widths: Vec<usize> = columns.iter().map(|c| c.chars().count()).collect();

    for row in rows {
        let obj = row.as_object();
        let mut cells = Vec::with_capacity(columns.len());
        for (&col, width) in columns.iter().zip(widths.iter_mut()) {
            let formatted = obj
                .and_then(|m| m.get(col))
                .map_or_else(|| "-".to_owned(), format_cell);
            let truncated = truncate_chars(&formatted, MAX_CELL_CHARS);
            let char_len = truncated.chars().count();
            if char_len > *width {
                *width = char_len;
            }
            cells.push(truncated);
        }
        grid.push(cells);
    }

    let mut lines = Vec::with_capacity(rows.len() + 2);
    lines.push(format_table_row(&pad, &columns, &widths));
    let sep: Vec<String> = widths.iter().map(|&w| "-".repeat(w)).collect();
    lines.push(format_table_row(&pad, &sep, &widths));
    for row_cells in &grid {
        lines.push(format_table_row(&pad, row_cells, &widths));
    }

    lines.join("\n")
}

fn format_table_row<S: AsRef<str>>(pad: &str, cells: &[S], widths: &[usize]) -> String {
    let mut out = String::from(pad);
    let last_idx = cells.len().saturating_sub(1);
    for (idx, (cell, &width)) in cells.iter().zip(widths.iter()).enumerate() {
        let text = cell.as_ref();
        if idx > 0 {
            out.push_str("  ");
        }
        out.push_str(text);
        if idx < last_idx {
            let char_len = text.chars().count();
            let extra = width.saturating_sub(char_len);
            for _ in 0..extra {
                out.push(' ');
            }
        }
    }
    out.trim_end().to_owned()
}

fn render_object(map: &Map<String, Value>, indent: usize) -> String {
    let pad = " ".repeat(indent);
    if map.is_empty() {
        return format!("{pad}(empty)");
    }

    let mut lines = Vec::new();
    for (key, val) in map {
        match val {
            Value::Object(sub) => {
                if sub.is_empty() {
                    lines.push(format!("{pad}{key}: (empty)"));
                } else {
                    lines.push(format!("{pad}{key}:"));
                    lines.push(render_object(sub, indent + 2));
                }
            }
            Value::Array(items) => {
                if items.is_empty() {
                    lines.push(format!("{pad}{key}: (none)"));
                } else if items.iter().all(Value::is_object) {
                    lines.push(format!("{pad}{key}:"));
                    lines.push(render_array(items, indent + 2));
                } else if items.iter().all(is_scalar) {
                    let inline = items
                        .iter()
                        .map(format_scalar)
                        .collect::<Vec<_>>()
                        .join(", ");
                    if inline.chars().count() <= INLINE_ARRAY_MAX_CHARS {
                        lines.push(format!("{pad}{key}: {inline}"));
                    } else {
                        lines.push(format!("{pad}{key}:"));
                        for item in items {
                            lines.push(format!("{pad}  - {}", format_scalar(item)));
                        }
                    }
                } else {
                    lines.push(format!("{pad}{key}:"));
                    lines.push(render_array(items, indent + 2));
                }
            }
            Value::String(s) if s.is_empty() => {
                lines.push(format!("{pad}{key}: (empty)"));
            }
            scalar => {
                lines.push(format!("{pad}{key}: {}", format_scalar(scalar)));
            }
        }
    }

    lines.join("\n")
}

fn is_empty_value(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        Value::Bool(_) | Value::Number(_) => false,
    }
}

const fn is_scalar(value: &Value) -> bool {
    matches!(
        value,
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)
    )
}

fn format_scalar(value: &Value) -> String {
    match value {
        Value::Null => "-".to_owned(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_owned(),
        Value::Number(n) => format_number(n),
        Value::String(s) => sanitize_single_line(s),
        other => format_inline(other),
    }
}

fn format_cell(value: &Value) -> String {
    match value {
        Value::Null => "-".to_owned(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_owned(),
        Value::Number(n) => format_number(n),
        Value::String(s) => sanitize_single_line(s),
        Value::Array(items) => items
            .iter()
            .map(format_inline)
            .collect::<Vec<_>>()
            .join(", "),
        Value::Object(map) => format_inline_object(map),
    }
}

fn format_inline(value: &Value) -> String {
    match value {
        Value::Array(items) => items
            .iter()
            .map(format_inline)
            .collect::<Vec<_>>()
            .join(", "),
        Value::Object(map) => format_inline_object(map),
        scalar => format_scalar(scalar),
    }
}

fn format_inline_object(map: &Map<String, Value>) -> String {
    map.iter()
        .filter(|(_, v)| !is_empty_value(v))
        .map(|(k, v)| format!("{k}={}", format_inline(v)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_number(n: &serde_json::Number) -> String {
    let raw = n.to_string();
    if n.is_i64() || n.is_u64() || raw.len() <= 8 {
        return raw;
    }
    if let Some(f) = n.as_f64() {
        let rounded = format!("{f:.3}");
        return rounded
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned();
    }
    raw
}

fn sanitize_single_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for ch in s.chars() {
        if matches!(ch, '\n' | '\r' | '\t') {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    if max_chars == 0 {
        return String::new();
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{CandidateMatch, ErrorCode, SpotiError};
    use crate::model::{Coverage, EnvelopeMeta, NextStep, ResponseEnvelope};

    #[test]
    fn human_output_is_distinct_from_toon() {
        let env = ResponseEnvelope {
            meta: EnvelopeMeta {
                v: 1,
                kind: "items".to_owned(),
                took_ms: 2,
                view: Some("v1".to_owned()),
                set: None,
                coverage: Some(Coverage::Complete),
                selected: Some(50),
                shown: Some(1),
                next_cursor: None,
            },
            data: vec![serde_json::json!({
                "occ": "v1/0",
                "artist": "Massive Attack",
                "title": "Teardrop",
                "tags": ["trip-hop", "bristol"],
                "bpm": null
            })],
            warnings: vec!["mirror is stale".to_owned()],
            next_steps: vec![NextStep {
                action: "sync".to_owned(),
                cmd: "spoticli sync".to_owned(),
                why: "refresh mirror".to_owned(),
            }],
        };

        let human = render_value(&env, OutputFormat::Human).expect("human render");
        let toon = render_value(&env, OutputFormat::Toon).expect("toon render");
        assert_ne!(human, toon);
        assert!(human.starts_with("[items] selected=50 shown=1 view=v1 coverage=complete (2ms)"));
        assert!(human.contains("trip-hop, bristol"));
        assert!(!human.contains("bpm"));
        assert!(human.contains("warning: mirror is stale"));
        assert!(human.contains("next:\n  spoticli sync  # refresh mirror"));
    }

    #[test]
    fn renders_error_envelope_with_all_fields() {
        let err = SpotiError::new(ErrorCode::EAmbiguous, "multiple playlists match `road`")
            .with_fix("pass an explicit ref like `p:12345`")
            .with_retry_after(30)
            .with_examples(vec![
                "spoticli items p:12345".to_owned(),
                "spoticli ls --query road".to_owned(),
            ])
            .with_candidates(vec![
                CandidateMatch {
                    r#ref: "p:12345".to_owned(),
                    name: "Roadtrip".to_owned(),
                    owner: "me".to_owned(),
                    items: Some(42),
                },
                CandidateMatch {
                    r#ref: "p:67890".to_owned(),
                    name: "Road Runner".to_owned(),
                    owner: "alice".to_owned(),
                    items: None,
                },
            ]);
        let wrapped = serde_json::json!({ "error": err.to_envelope() });
        let rendered = render_value(&wrapped, OutputFormat::Human).expect("error render");
        let toon = render_value(&wrapped, OutputFormat::Toon).expect("toon render");
        assert_ne!(rendered, toon);
        assert!(rendered.contains("error [E_AMBIGUOUS] (exit 4): multiple playlists match `road`"));
        assert!(rendered.contains("  fix: pass an explicit ref like `p:12345`"));
        assert!(rendered.contains("  retry_after: 30s"));
        assert!(rendered.contains("  examples:\n    - spoticli items p:12345"));
        assert!(rendered.contains("    p:12345  Roadtrip  (me, 42 items)"));
        assert!(rendered.contains("    p:67890  Road Runner  (alice)"));
    }

    #[test]
    fn renders_empty_array_as_zero_rows() {
        let env: ResponseEnvelope<Vec<serde_json::Value>> = ResponseEnvelope {
            meta: EnvelopeMeta {
                v: 1,
                kind: "items".to_owned(),
                took_ms: 1,
                view: None,
                set: Some("s:rock".to_owned()),
                coverage: None,
                selected: Some(0),
                shown: Some(0),
                next_cursor: None,
            },
            data: Vec::new(),
            warnings: Vec::new(),
            next_steps: Vec::new(),
        };
        let rendered = render_value(&env, OutputFormat::Human).expect("empty render");
        assert_eq!(
            rendered,
            "[items] selected=0 shown=0 set=s:rock (1ms)\n(0 rows)"
        );
    }

    #[test]
    fn renders_object_envelope_and_nested_structures() {
        let env = ResponseEnvelope {
            meta: EnvelopeMeta {
                v: 1,
                kind: "doctor".to_owned(),
                took_ms: 3,
                view: None,
                set: None,
                coverage: None,
                selected: None,
                shown: None,
                next_cursor: None,
            },
            data: serde_json::json!({
                "outcome_kind": "healthy",
                "auth": {
                    "logged_in": true,
                    "scopes": ["playlist-read-private", "user-library-read"]
                },
                "empty_list": []
            }),
            warnings: Vec::new(),
            next_steps: Vec::new(),
        };
        let rendered = render_value(&env, OutputFormat::Human).expect("object render");
        assert!(rendered.contains("[doctor] (3ms)"));
        assert!(rendered.contains("outcome_kind: healthy"));
        assert!(rendered.contains("auth:\n  logged_in: true"));
        assert!(rendered.contains("  scopes: playlist-read-private, user-library-read"));
        assert!(rendered.contains("empty_list: (none)"));
    }

    #[test]
    fn handles_unicode_alignment_and_truncation_safely() {
        let long_unicode = "Björk — Jóga (Live at Royal Opera House 🎵 宇多田ヒカル Extended)";
        let env = ResponseEnvelope {
            meta: EnvelopeMeta {
                v: 1,
                kind: "tracks".to_owned(),
                took_ms: 5,
                view: None,
                set: None,
                coverage: None,
                selected: Some(2),
                shown: Some(2),
                next_cursor: None,
            },
            data: vec![
                serde_json::json!({
                    "artist": "Björk",
                    "title": long_unicode
                }),
                serde_json::json!({
                    "artist": "Café del Mar",
                    "title": "Été\nMix"
                }),
            ],
            warnings: Vec::new(),
            next_steps: Vec::new(),
        };

        let rendered = render_value(&env, OutputFormat::Human).expect("unicode render");
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(lines.len(), 5);
        // Header + separator + 2 rows; verify truncation with ellipsis and char alignment.
        assert!(lines[3].contains('…'));
        assert!(lines[4].contains("Été Mix"));
        let artist_end_row0 = lines[3].find("Björk —").expect("title col start row 0");
        let artist_end_row1 = lines[4].find("Été Mix").expect("title col start row 1");
        assert_eq!(
            lines[3][..artist_end_row0].chars().count(),
            lines[4][..artist_end_row1].chars().count()
        );
    }

    #[test]
    fn fallback_renders_arbitrary_json_values() {
        let plain_obj = serde_json::json!({ "status": "ok", "count": 3 });
        let rendered = render_value(&plain_obj, OutputFormat::Human).expect("fallback obj");
        assert!(rendered.contains("status: ok"));
        assert!(rendered.contains("count: 3"));

        let scalar = serde_json::json!("hello world");
        assert_eq!(render_human(&scalar), "hello world");
    }
}
