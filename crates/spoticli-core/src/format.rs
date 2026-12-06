use std::io::IsTerminal;

use serde::Serialize;

use crate::error::{ErrorCode, Result, SpotiError};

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
        OutputFormat::Toon | OutputFormat::Human | OutputFormat::Auto => {
            let json_val = serde_json::to_value(value).map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("serialization failed: {err}"))
            })?;
            Ok(toon::encode(json_val, None))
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
            if let Some(items) = json_val.get("data").and_then(serde_json::Value::as_array) {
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
