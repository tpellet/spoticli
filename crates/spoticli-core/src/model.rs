use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    Track,
    Episode,
    Local,
    Unavailable,
}

impl ItemKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Track => "track",
            Self::Episode => "episode",
            Self::Local => "local",
            Self::Unavailable => "unavailable",
        }
    }

    pub fn from_db(raw: &str) -> Self {
        match raw {
            "episode" => Self::Episode,
            "local" => Self::Local,
            "unavailable" => Self::Unavailable,
            _ => Self::Track,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Coverage {
    Complete,
    Partial,
    Restricted,
    Unobserved,
}

impl Coverage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Restricted => "restricted",
            Self::Unobserved => "unobserved",
        }
    }

    pub fn from_db(raw: &str) -> Self {
        match raw {
            "complete" => Self::Complete,
            "partial" => Self::Partial,
            "restricted" => Self::Restricted,
            _ => Self::Unobserved,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OccId {
    pub view_id: u64,
    pub position: usize,
}

impl OccId {
    pub fn format_short(&self) -> String {
        format!("v{}/{}", self.view_id, self.position)
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let rest = raw.strip_prefix('v')?;
        let (v, p) = rest.split_once('/')?;
        Some(Self {
            view_id: v.parse().ok()?,
            position: p.parse().ok()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefKind {
    Liked,
    PlaylistPrefix(String),
    TrackPrefix(String),
    Set(String),
    Cluster { run: u64, group: Option<usize> },
    Occurrence(OccId),
    SpotifyUri { entity: String, id: String },
    ExactName(String),
    BareToken(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRef {
    pub raw: String,
    pub kind: RefKind,
}

pub fn parse_ref(input: &str) -> ParsedRef {
    let trimmed = input.trim();
    if trimmed.eq_ignore_ascii_case("liked") {
        return ParsedRef {
            raw: trimmed.to_owned(),
            kind: RefKind::Liked,
        };
    }
    if let Some(occ) = OccId::parse(trimmed) {
        return ParsedRef {
            raw: trimmed.to_owned(),
            kind: RefKind::Occurrence(occ),
        };
    }
    if let Some(rest) = trimmed.strip_prefix("p:") {
        return ParsedRef {
            raw: trimmed.to_owned(),
            kind: RefKind::PlaylistPrefix(rest.to_owned()),
        };
    }
    if let Some(rest) = trimmed.strip_prefix("t:") {
        return ParsedRef {
            raw: trimmed.to_owned(),
            kind: RefKind::TrackPrefix(rest.to_owned()),
        };
    }
    if let Some(rest) = trimmed.strip_prefix("s:") {
        return ParsedRef {
            raw: trimmed.to_owned(),
            kind: RefKind::Set(rest.to_owned()),
        };
    }
    if let Some(rest) = trimmed.strip_prefix("c:") {
        if let Some((r, g)) = rest.split_once('.') {
            if let (Ok(run), Ok(group)) = (r.parse::<u64>(), g.parse::<usize>()) {
                return ParsedRef {
                    raw: trimmed.to_owned(),
                    kind: RefKind::Cluster {
                        run,
                        group: Some(group),
                    },
                };
            }
        } else if let Ok(run) = rest.parse::<u64>() {
            return ParsedRef {
                raw: trimmed.to_owned(),
                kind: RefKind::Cluster { run, group: None },
            };
        }
    }
    if let Some(rest) = trimmed.strip_prefix("name:") {
        return ParsedRef {
            raw: trimmed.to_owned(),
            kind: RefKind::ExactName(rest.trim_matches('"').to_owned()),
        };
    }
    if let Some(rest) = trimmed.strip_prefix("spotify:") {
        let mut parts = rest.split(':');
        if let (Some(entity), Some(id)) = (parts.next(), parts.next()) {
            return ParsedRef {
                raw: trimmed.to_owned(),
                kind: RefKind::SpotifyUri {
                    entity: entity.to_owned(),
                    id: id.to_owned(),
                },
            };
        }
    }
    if let Some(url_tail) = trimmed
        .strip_prefix("https://open.spotify.com/")
        .or_else(|| trimmed.strip_prefix("http://open.spotify.com/"))
    {
        let without_query = url_tail.split('?').next().unwrap_or(url_tail);
        let segs: Vec<&str> = without_query.split('/').filter(|s| !s.is_empty()).collect();
        if segs.len() >= 2 {
            let idx = usize::from(segs[0].starts_with("intl-"));
            if segs.len() >= idx + 2 {
                return ParsedRef {
                    raw: trimmed.to_owned(),
                    kind: RefKind::SpotifyUri {
                        entity: segs[idx].to_owned(),
                        id: segs[idx + 1].to_owned(),
                    },
                };
            }
        }
    }

    ParsedRef {
        raw: trimmed.to_owned(),
        kind: RefKind::BareToken(trimmed.to_owned()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackRelease {
    pub track_id: String,
    pub album_id: String,
    pub album_type: Option<String>,
    pub total_tracks: Option<u32>,
    pub disc_number: Option<u32>,
    pub track_number: Option<u32>,
    pub duration_ms: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioFeatures {
    pub tempo: Option<f64>,
    pub energy: Option<f64>,
    pub valence: Option<f64>,
    pub danceability: Option<f64>,
    pub acousticness: Option<f64>,
    pub instrumentalness: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackRecord {
    pub id: String,
    pub uri: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub year: Option<i32>,
    pub duration_ms: Option<u32>,
    pub explicit: bool,
    pub isrc: Option<String>,
    pub playable: Option<bool>,
    pub features: Option<AudioFeatures>,
    pub tags: Vec<String>,
    pub plays: u32,
    pub skip_rate: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistRecord {
    pub id: String,
    pub short_ref: String,
    pub name: String,
    pub description: String,
    pub owner_id: String,
    pub owned_by_me: bool,
    pub collaborative: bool,
    pub public: Option<bool>,
    pub snapshot_id: Option<String>,
    pub coverage: Coverage,
    pub item_count: Option<usize>,
    pub latest_view_id: Option<u64>,
    pub last_added_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OccurrenceRow {
    pub occ: String,
    pub pos: usize,
    pub kind: ItemKind,
    pub r#ref: Option<String>,
    pub uri: Option<String>,
    pub artist: String,
    pub title: String,
    pub album: String,
    pub year: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub isrc: Option<String>,
    pub added_at: Option<String>,
    pub bpm: Option<f64>,
    pub energy: Option<f64>,
    pub valence: Option<f64>,
    pub tags: Vec<String>,
    pub plays: u32,
    pub skip_rate: Option<f64>,
    pub playable: Option<bool>,
    pub playlist_count: usize,
    pub liked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanDigest(pub String);

impl PlanDigest {
    pub fn compute<T: Serialize>(payload: &T) -> Self {
        let bytes = serde_json::to_vec(payload).unwrap_or_default();
        let hash = blake3::hash(&bytes);
        let hex = hash.to_hex();
        Self(format!("b3_{}", &hex.as_str()[..16]))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextStep {
    pub action: String,
    pub cmd: String,
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvelopeMeta {
    pub v: u8,
    pub kind: String,
    pub took_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub set: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<Coverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shown: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResponseEnvelope<T> {
    pub meta: EnvelopeMeta,
    pub data: T,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub next_steps: Vec<NextStep>,
}
