#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use spoticli_core::{AudioFeatures, ErrorCode, ItemKind, Result, SpotiError};

/// Verified 2026 Spotify Web API Development Mode protocol limits.
pub const PLAYLIST_ITEMS_READ_LIMIT: usize = 50;
pub const PLAYLIST_ITEMS_WRITE_LIMIT: usize = 100;
pub const LIBRARY_URIS_BATCH_LIMIT: usize = 40;
pub const CATALOG_SEARCH_DEV_LIMIT: usize = 10;
pub const RECCOBEATS_BATCH_LIMIT: usize = 40;

pub const SPOTIFY_API_BASE_URL: &str = "https://api.spotify.com/v1";
pub const SPOTIFY_ACCOUNTS_BASE_URL: &str = "https://accounts.spotify.com";
pub const RECCOBEATS_BASE_URL: &str = "https://api.reccobeats.com/v1";

const STREAMING_PLAY_THRESHOLD_MS: u64 = 30_000;

/// How long a client waits out rate limits and transient failures before giving up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Automatic retries per request: 429s always, 5xx and dropped connections only for
    /// requests that are safe to send twice.
    pub max_retries: usize,
    /// Longest single pause the client accepts; a longer `Retry-After` fails with
    /// `E_RATE_LIMITED` and its `retry_after`.
    pub max_wait_secs: u64,
}

impl RetryPolicy {
    /// Fails fast: short interactive commands return `retry_after` to the caller.
    pub const FAIL_FAST: Self = Self {
        max_retries: 2,
        max_wait_secs: 2,
    };
    /// Waits out rate limits during long, resumable runs (`sync`, `enrich`, `plan apply`).
    pub const PATIENT: Self = Self {
        max_retries: 8,
        max_wait_secs: 300,
    };
}

/// Whether a request may be sent again after a 5xx or a dropped connection. A 429 is always
/// retried: the server rejected the request without applying it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Replay {
    /// Reads and idempotent writes (library save/remove, playlist details).
    Safe,
    /// Adds, deletes, reorders and creates: a lost response can hide an applied change, so the
    /// plan ledger verifies and resumes instead of the HTTP layer resending.
    RateLimitOnly,
}

const THROTTLE_MIN_GAP: Duration = Duration::from_millis(250);
const THROTTLE_MAX_GAP: Duration = Duration::from_secs(5);

/// Paces requests to one upstream. A 429 holds every request until `Retry-After` has passed and
/// doubles the spacing between request starts (250 ms up to 5 s); each success shrinks it by 1%,
/// so a long run settles just under the upstream's limit.
#[derive(Debug, Default)]
struct Throttle {
    state: std::sync::Mutex<ThrottleState>,
}

#[derive(Debug, Default)]
struct ThrottleState {
    next_start: Option<tokio::time::Instant>,
    gap: Duration,
}

impl Throttle {
    fn lock(&self) -> std::sync::MutexGuard<'_, ThrottleState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn wait_turn(&self) {
        let start = {
            let mut st = self.lock();
            let now = tokio::time::Instant::now();
            let start = st.next_start.map_or(now, |at| at.max(now));
            st.next_start = Some(start + st.gap);
            start
        };
        tokio::time::sleep_until(start).await;
    }

    fn pause(&self, wait: Duration) {
        let mut st = self.lock();
        let until = tokio::time::Instant::now() + wait;
        st.next_start = Some(st.next_start.map_or(until, |at| at.max(until)));
    }

    fn slow_down(&self) {
        let mut st = self.lock();
        st.gap = (st.gap * 2).clamp(THROTTLE_MIN_GAP, THROTTLE_MAX_GAP);
    }

    fn speed_up(&self) {
        let mut st = self.lock();
        let gap = st.gap.saturating_sub(st.gap / 100);
        st.gap = if gap < Duration::from_millis(10) {
            Duration::ZERO
        } else {
            gap
        };
    }
}

fn parse_retry_after(resp: &reqwest::Response) -> Option<u64> {
    resp.headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

/// Sends one request through `throttle`. Waits out 429s (`Retry-After`, else 1 s, 2 s, 4 s ...),
/// and for [`Replay::Safe`] requests also retries 5xx responses and dropped connections with the
/// same backoff. Returns the first non-retried response; the caller maps its status.
async fn send_paced<F>(
    throttle: &Throttle,
    retry: RetryPolicy,
    upstream: &str,
    context: &str,
    replay: Replay,
    mut build_req: F,
) -> Result<reqwest::Response>
where
    F: FnMut() -> reqwest::RequestBuilder,
{
    let backoff_secs = |attempt: usize| (1u64 << attempt.min(8)).min(retry.max_wait_secs);
    let mut attempt = 0usize;
    loop {
        throttle.wait_turn().await;
        let can_retry = attempt < retry.max_retries;
        let (wait_secs, reason) = match build_req().send().await {
            Ok(resp) if resp.status().as_u16() == 429 => {
                throttle.slow_down();
                let wait = parse_retry_after(&resp).unwrap_or_else(|| backoff_secs(attempt));
                if !can_retry || wait > retry.max_wait_secs {
                    return Err(SpotiError::new(
                        ErrorCode::ERateLimited,
                        format!(
                            "{upstream} rate limit reached during {context} (retry after {wait}s)"
                        ),
                    )
                    .with_retry_after(wait));
                }
                let _ = resp.bytes().await;
                (wait, "rate limit")
            }
            Ok(resp) if resp.status().is_server_error() && replay == Replay::Safe && can_retry => {
                let _ = resp.bytes().await;
                (backoff_secs(attempt), "server error")
            }
            Ok(resp) => {
                if resp.status().is_success() {
                    throttle.speed_up();
                }
                return Ok(resp);
            }
            Err(_) if replay == Replay::Safe && can_retry => {
                (backoff_secs(attempt), "connection error")
            }
            Err(err) => {
                return Err(SpotiError::new(
                    ErrorCode::ENetwork,
                    format!("{context} failed: {err}"),
                ));
            }
        };
        throttle.pause(Duration::from_secs(wait_secs));
        attempt += 1;
        if wait_secs >= 2 {
            eprintln!(
                "spoticli: {upstream} {reason} during {context}; waiting {wait_secs}s (retry {attempt}/{})",
                retry.max_retries
            );
        }
    }
}

fn random_url_safe(bytes: usize) -> Result<String> {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).map_err(|err| {
        SpotiError::new(
            ErrorCode::EInternal,
            format!("system random source failed: {err}"),
        )
    })?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

/// Returns a fresh random OAuth `state` value (128 bits, URL-safe).
pub fn random_oauth_state() -> Result<String> {
    random_url_safe(16)
}

pub const DEFAULT_SCOPES: &[&str] = &[
    "playlist-read-private",
    "playlist-read-collaborative",
    "playlist-modify-private",
    "playlist-modify-public",
    "user-library-read",
    "user-library-modify",
    "user-follow-read",
    "user-follow-modify",
    "user-read-private",
    "user-read-playback-state",
    "user-modify-playback-state",
    "user-read-currently-playing",
    "user-read-recently-played",
    "user-read-playback-position",
    "user-top-read",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PkceChallenge {
    pub verifier: String,
    pub challenge: String,
    pub redirect_uri: String,
}

impl PkceChallenge {
    pub fn from_verifier_and_redirect(
        verifier: impl Into<String>,
        redirect_uri: &str,
    ) -> Result<Self> {
        validate_loopback_redirect(redirect_uri)?;
        let verifier = verifier.into();
        if verifier.len() < 43 || verifier.len() > 128 {
            return Err(SpotiError::new(
                ErrorCode::EBadArg,
                "PKCE code_verifier must be between 43 and 128 characters",
            ));
        }
        let digest = Sha256::digest(verifier.as_bytes());
        let challenge = URL_SAFE_NO_PAD.encode(digest);
        Ok(Self {
            verifier,
            challenge,
            redirect_uri: redirect_uri.to_owned(),
        })
    }

    /// Generates a fresh random 86-character verifier (64 random bytes) for one login.
    pub fn generate(redirect_uri: &str) -> Result<Self> {
        Self::from_verifier_and_redirect(random_url_safe(64)?, redirect_uri)
    }

    pub fn authorization_url(
        &self,
        accounts_base_url: &str,
        client_id: &str,
        state: &str,
        scopes: &[&str],
    ) -> String {
        let scope_joined = scopes.join("%20");
        format!(
            "{}/authorize?response_type=code&client_id={}&redirect_uri={}&code_challenge_method=S256&code_challenge={}&state={}&scope={scope_joined}",
            accounts_base_url.trim_end_matches('/'),
            url_encode(client_id),
            url_encode(&self.redirect_uri),
            self.challenge,
            url_encode(state),
        )
    }
}

/// Token payload from `POST /api/token` (authorization code or refresh grant).
#[derive(Debug, Clone, Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub expires_in: u64,
    pub refresh_token: Option<String>,
    pub scope: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TokenErrorBody {
    error: Option<String>,
    error_description: Option<String>,
}

/// PKCE client for the Spotify Accounts service (no client secret).
#[derive(Debug, Clone)]
pub struct AccountsClient {
    http: reqwest::Client,
    base_url: String,
}

impl AccountsClient {
    pub fn new(base_url: impl Into<String>) -> Result<Self> {
        Ok(Self {
            http: build_http_client()?,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
        })
    }

    /// Exchanges an authorization code for tokens (`grant_type=authorization_code`).
    pub async fn exchange_code(
        &self,
        client_id: &str,
        code: &str,
        pkce: &PkceChallenge,
    ) -> Result<TokenResponse> {
        self.token_request(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", &pkce.redirect_uri),
            ("client_id", client_id),
            ("code_verifier", &pkce.verifier),
        ])
        .await
    }

    /// Exchanges a refresh token for a new access token (`grant_type=refresh_token`).
    /// Spotify may rotate the refresh token; callers must store the returned one when present.
    pub async fn refresh(&self, client_id: &str, refresh_token: &str) -> Result<TokenResponse> {
        self.token_request(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", client_id),
        ])
        .await
    }

    async fn token_request(&self, form: &[(&str, &str)]) -> Result<TokenResponse> {
        let url = format!("{}/api/token", self.base_url);
        let resp = self
            .http
            .post(&url)
            .form(form)
            .send()
            .await
            .map_err(|err| {
                SpotiError::new(ErrorCode::ENetwork, format!("token request failed: {err}"))
            })?;
        let status = resp.status().as_u16();
        let body = resp.text().await.map_err(|err| {
            SpotiError::new(
                ErrorCode::ENetwork,
                format!("token response read failed: {err}"),
            )
        })?;
        if (200..300).contains(&status) {
            return serde_json::from_str(&body).map_err(|err| {
                SpotiError::new(
                    ErrorCode::EInternal,
                    format!("unexpected token JSON payload: {err}"),
                )
            });
        }
        let detail = serde_json::from_str::<TokenErrorBody>(&body)
            .ok()
            .map(|e| {
                format!(
                    "{}: {}",
                    e.error.unwrap_or_default(),
                    e.error_description.unwrap_or_default()
                )
            })
            .unwrap_or(body);
        Err(SpotiError::new(
            ErrorCode::EAuth,
            format!("Spotify token endpoint returned HTTP {status} ({detail})"),
        )
        .with_fix("spoticli auth login"))
    }
}

fn build_http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|err| {
            SpotiError::new(
                ErrorCode::ENetwork,
                format!("http client build failed: {err}"),
            )
        })
}

/// Enforces Spotify's 2025-2026 loopback redirect URI rule:
/// `http://localhost` is rejected upstream (`INVALID_CLIENT`); local loopback must use
/// explicit IP literals (`http://127.0.0.1` or `http://[::1]`) or `https://` remote hosts.
pub fn validate_loopback_redirect(uri: &str) -> Result<()> {
    if uri.starts_with("http://localhost") || uri.starts_with("https://localhost") {
        return Err(SpotiError::new(
            ErrorCode::EBadArg,
            "Spotify banned `localhost` redirect URIs; register an explicit loopback IP literal instead",
        )
        .with_fix("http://127.0.0.1:8888/callback"));
    }
    if uri.starts_with("http://127.0.0.1")
        || uri.starts_with("http://[::1]")
        || uri.starts_with("https://")
    {
        Ok(())
    } else {
        Err(SpotiError::new(
            ErrorCode::EBadArg,
            format!(
                "invalid redirect URI `{uri}`: must use `http://127.0.0.1:<port>/...` or `https://`"
            ),
        )
        .with_fix("http://127.0.0.1:8888/callback"))
    }
}

fn url_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 12);
    for b in raw.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(b));
            }
            _ => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

/// Async future returned by a [`TokenRefresher`] callback to obtain a fresh OAuth access token.
pub type TokenRefreshFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<String>> + Send>>;

/// Callback invoked by [`SpotifyClient`] to refresh the bearer token after an HTTP `401`.
pub type TokenRefresher = std::sync::Arc<dyn Fn() -> TokenRefreshFuture + Send + Sync>;

#[derive(Clone)]
pub struct SpotifyClient {
    http: reqwest::Client,
    base_url: String,
    access_token: std::sync::Arc<std::sync::RwLock<String>>,
    refresher: Option<TokenRefresher>,
    refresh_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
    retry: RetryPolicy,
    /// Shared by clones: Spotify limits the app, not one client value.
    throttle: std::sync::Arc<Throttle>,
}

impl std::fmt::Debug for SpotifyClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpotifyClient")
            .field("http", &self.http)
            .field("base_url", &self.base_url)
            .field("access_token", &"<redacted>")
            .field("has_refresher", &self.refresher.is_some())
            .field("retry", &self.retry)
            .field("throttle", &self.throttle)
            .finish_non_exhaustive()
    }
}

/// `GET /me` profile (Development Mode keeps `id` and `display_name`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserProfile {
    pub id: String,
    pub display_name: Option<String>,
}

/// `GET /artists/{id}` subset used for genre tags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtistInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub genres: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreatePlaylistResponse {
    pub id: String,
    pub uri: String,
    pub snapshot_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemotePlaylistMeta {
    pub id: String,
    pub name: String,
    pub description: String,
    pub owner_id: String,
    pub collaborative: bool,
    pub public: Option<bool>,
    pub snapshot_id: Option<String>,
    pub tracks_total: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteItem {
    pub kind: ItemKind,
    pub track_id: Option<String>,
    pub uri: Option<String>,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub year: Option<i32>,
    pub isrc: Option<String>,
    pub added_at: Option<String>,
    pub playable: Option<bool>,
    /// Spotify artist IDs in credit order (empty for local files, episodes and unavailable slots).
    pub artist_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemotePlaylistItemsOutcome {
    Hydrated {
        snapshot_id: Option<String>,
        items: Vec<RemoteItem>,
    },
    Restricted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LikedSyncOutcome {
    pub items: Vec<RemoteItem>,
    pub total: usize,
    pub hit_watermark: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamingTrackStats {
    pub track_id: String,
    pub uri: String,
    pub plays: u32,
    pub skips: u32,
    pub skip_rate: f64,
    pub last_played_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SpotifyPage<T> {
    items: Option<Vec<T>>,
    next: Option<String>,
    total: Option<usize>,
    snapshot_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SpotifyPlaylistItem {
    id: String,
    name: Option<String>,
    description: Option<String>,
    owner: Option<SpotifyOwner>,
    collaborative: Option<bool>,
    public: Option<bool>,
    snapshot_id: Option<String>,
    tracks: Option<SpotifyTracksRef>,
    items: Option<SpotifyTracksRef>,
}

#[derive(Debug, Deserialize)]
struct SpotifyOwner {
    id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SpotifyTracksRef {
    total: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct SpotifyPlaylistEntry {
    added_at: Option<String>,
    is_local: Option<bool>,
    item: Option<SpotifyMediaObject>,
    track: Option<SpotifyMediaObject>,
}

#[derive(Debug, Deserialize)]
struct SpotifyMediaObject {
    id: Option<String>,
    uri: Option<String>,
    #[serde(rename = "type")]
    item_type: Option<String>,
    name: Option<String>,
    is_local: Option<bool>,
    is_playable: Option<bool>,
    artists: Option<Vec<SpotifyArtist>>,
    album: Option<SpotifyAlbum>,
    show: Option<SpotifyShow>,
    release_date: Option<String>,
    external_ids: Option<SpotifyExternalIds>,
}

#[derive(Debug, Deserialize)]
struct SpotifyArtist {
    id: Option<String>,
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SpotifyAlbum {
    name: Option<String>,
    release_date: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SpotifyShow {
    name: Option<String>,
    publisher: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SpotifyExternalIds {
    isrc: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SnapshotResponse {
    snapshot_id: Option<String>,
}

fn extract_year(release_date: Option<&str>) -> Option<i32> {
    let raw = release_date?.trim();
    let prefix = raw.get(..4)?;
    let year = prefix.parse::<i32>().ok()?;
    (year > 0).then_some(year)
}

impl SpotifyPlaylistEntry {
    fn into_remote_item(self) -> RemoteItem {
        let added_at = self.added_at.filter(|s| !s.is_empty());
        let entry_is_local = self.is_local.unwrap_or(false);
        let Some(media) = self.item.or(self.track) else {
            return if entry_is_local {
                RemoteItem {
                    kind: ItemKind::Local,
                    track_id: None,
                    uri: None,
                    title: String::new(),
                    artist: String::new(),
                    album: String::new(),
                    year: None,
                    isrc: None,
                    added_at,
                    playable: None,
                    artist_ids: Vec::new(),
                }
            } else {
                RemoteItem {
                    kind: ItemKind::Unavailable,
                    track_id: None,
                    uri: None,
                    title: "[Unavailable]".to_owned(),
                    artist: String::new(),
                    album: String::new(),
                    year: None,
                    isrc: None,
                    added_at,
                    playable: Some(false),
                    artist_ids: Vec::new(),
                }
            };
        };

        let uri = media.uri.filter(|s| !s.is_empty());
        let is_local = entry_is_local
            || media.is_local.unwrap_or(false)
            || uri
                .as_deref()
                .is_some_and(|u| u.starts_with("spotify:local:"));

        let kind = if is_local {
            ItemKind::Local
        } else if media.item_type.as_deref() == Some("episode") {
            ItemKind::Episode
        } else {
            ItemKind::Track
        };

        let track_id = media.id.filter(|s| !s.is_empty());
        let title = media.name.unwrap_or_default();

        let artists = media.artists.unwrap_or_default();
        let artist_ids: Vec<String> = if kind == ItemKind::Track {
            artists
                .iter()
                .filter_map(|a| a.id.clone())
                .filter(|id| !id.is_empty())
                .collect()
        } else {
            Vec::new()
        };
        let artists_joined = artists
            .into_iter()
            .filter_map(|a| a.name)
            .filter(|n| !n.is_empty())
            .collect::<Vec<_>>()
            .join(", ");

        let show_name = media
            .show
            .as_ref()
            .and_then(|s| s.name.as_deref())
            .filter(|n| !n.is_empty());
        let show_publisher = media
            .show
            .as_ref()
            .and_then(|s| s.publisher.as_deref())
            .filter(|p| !p.is_empty());

        let artist = if artists_joined.is_empty() {
            show_publisher.or(show_name).unwrap_or_default().to_owned()
        } else {
            artists_joined
        };

        let album = media
            .album
            .as_ref()
            .and_then(|a| a.name.as_deref())
            .filter(|n| !n.is_empty())
            .or(show_name)
            .unwrap_or_default()
            .to_owned();

        let year = extract_year(
            media
                .album
                .as_ref()
                .and_then(|a| a.release_date.as_deref())
                .or(media.release_date.as_deref()),
        );

        let isrc = media
            .external_ids
            .and_then(|e| e.isrc)
            .filter(|s| !s.is_empty());

        RemoteItem {
            kind,
            track_id,
            uri,
            title,
            artist,
            album,
            year,
            isrc,
            added_at,
            playable: media.is_playable,
            artist_ids,
        }
    }
}

impl SpotifyClient {
    pub fn new(access_token: impl Into<String>) -> Result<Self> {
        Self::with_base_url(SPOTIFY_API_BASE_URL, access_token)
    }

    pub fn with_base_url(
        base_url: impl Into<String>,
        access_token: impl Into<String>,
    ) -> Result<Self> {
        Ok(Self {
            http: build_http_client()?,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            access_token: std::sync::Arc::new(std::sync::RwLock::new(access_token.into())),
            refresher: None,
            refresh_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            retry: RetryPolicy::FAIL_FAST,
            throttle: std::sync::Arc::default(),
        })
    }

    #[must_use]
    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    #[must_use]
    pub fn with_token_refresher(mut self, refresher: TokenRefresher) -> Self {
        self.refresher = Some(refresher);
        self
    }

    fn current_token(&self) -> String {
        self.access_token
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set_token(&self, token: String) {
        *self
            .access_token
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = token;
    }

    /// Returns the authenticated user's profile via `GET /me`.
    pub async fn current_user(&self) -> Result<UserProfile> {
        let url = format!("{}/me", self.base_url);
        let resp = self
            .send_with_backoff("get current user", Replay::Safe, || self.http.get(&url))
            .await?;
        Self::decode_response(resp).await
    }

    /// Fetches one artist via `GET /artists/{id}` (the batch `GET /artists` endpoint was
    /// removed for Development Mode in February 2026).
    pub async fn get_artist(&self, artist_id: &str) -> Result<ArtistInfo> {
        let url = format!("{}/artists/{}", self.base_url, url_encode(artist_id));
        let resp = self
            .send_with_backoff("get artist", Replay::Safe, || self.http.get(&url))
            .await?;
        Self::decode_response(resp).await
    }

    /// Lists all playlists visible to the authenticated user via paginated `GET /me/playlists`.
    pub async fn list_user_playlists(&self) -> Result<Vec<RemotePlaylistMeta>> {
        let mut playlists = Vec::new();
        let mut offset = 0usize;

        loop {
            let url = format!(
                "{}/me/playlists?limit={PLAYLIST_ITEMS_READ_LIMIT}&offset={offset}",
                self.base_url
            );
            let resp = self
                .send_with_backoff("list playlists", Replay::Safe, || self.http.get(&url))
                .await?;
            let page: SpotifyPage<Option<SpotifyPlaylistItem>> =
                Self::decode_response(resp).await?;
            let raw_items = page.items.unwrap_or_default();
            let page_len = raw_items.len();

            for item in raw_items.into_iter().flatten() {
                let tracks_total = item
                    .items
                    .and_then(|t| t.total)
                    .or_else(|| item.tracks.and_then(|t| t.total));
                playlists.push(RemotePlaylistMeta {
                    id: item.id,
                    name: item.name.unwrap_or_default(),
                    description: item.description.unwrap_or_default(),
                    owner_id: item.owner.and_then(|o| o.id).unwrap_or_default(),
                    collaborative: item.collaborative.unwrap_or(false),
                    public: item.public,
                    snapshot_id: item.snapshot_id,
                    tracks_total,
                });
            }

            let has_next = page.next.as_deref().is_some_and(|s| !s.is_empty());
            if !has_next || page_len == 0 {
                break;
            }
            offset += page_len;
        }

        Ok(playlists)
    }

    /// Fetches all items in a playlist via paginated `GET /playlists/{playlist_id}/items`.
    ///
    /// Returns [`RemotePlaylistItemsOutcome::Restricted`] instead of an error when Spotify
    /// responds with HTTP `403` (2026 Development Mode restriction on non-owned playlists).
    pub async fn fetch_playlist_items(
        &self,
        playlist_id: &str,
    ) -> Result<RemotePlaylistItemsOutcome> {
        let encoded_id = url_encode(playlist_id);
        let mut items = Vec::new();
        let mut snapshot_id = None;
        let mut offset = 0usize;

        loop {
            let url = format!(
                "{}/playlists/{encoded_id}/items?limit={PLAYLIST_ITEMS_READ_LIMIT}&offset={offset}",
                self.base_url
            );
            let resp = self
                .send_with_backoff("fetch playlist items", Replay::Safe, || self.http.get(&url))
                .await?;
            if resp.status().as_u16() == 403 {
                return Ok(RemotePlaylistItemsOutcome::Restricted);
            }

            let page: SpotifyPage<SpotifyPlaylistEntry> = Self::decode_response(resp).await?;
            if let Some(sid) = page.snapshot_id {
                snapshot_id = Some(sid);
            }
            let raw_items = page.items.unwrap_or_default();
            let page_len = raw_items.len();
            items.extend(
                raw_items
                    .into_iter()
                    .map(SpotifyPlaylistEntry::into_remote_item),
            );

            let has_next = page.next.as_deref().is_some_and(|s| !s.is_empty());
            if !has_next || page_len == 0 {
                break;
            }
            offset += page_len;
        }

        Ok(RemotePlaylistItemsOutcome::Hydrated { snapshot_id, items })
    }

    /// Adds URIs to a playlist via `POST /playlists/{playlist_id}/items`, chunked by
    /// [`PLAYLIST_ITEMS_WRITE_LIMIT`] (100), returning the latest `snapshot_id`.
    pub async fn add_playlist_items(
        &self,
        playlist_id: &str,
        uris: &[String],
        position: Option<usize>,
    ) -> Result<Option<String>> {
        if uris.is_empty() {
            return Ok(None);
        }

        let encoded_id = url_encode(playlist_id);
        let url = format!("{}/playlists/{encoded_id}/items", self.base_url);
        let mut latest_snapshot = None;
        let mut inserted = 0usize;

        for chunk in uris.chunks(PLAYLIST_ITEMS_WRITE_LIMIT) {
            let mut body = serde_json::Map::new();
            body.insert("uris".to_owned(), serde_json::json!(chunk));
            if let Some(pos) = position {
                body.insert("position".to_owned(), serde_json::json!(pos + inserted));
            }
            let resp = self
                .send_with_backoff("add playlist items", Replay::RateLimitOnly, || {
                    self.http.post(&url).json(&body)
                })
                .await?;
            if let Some(snap) = Self::decode_snapshot_response(resp).await? {
                latest_snapshot = Some(snap);
            }
            inserted += chunk.len();
        }

        Ok(latest_snapshot)
    }

    /// Deletes URIs from a playlist via `DELETE /playlists/{playlist_id}/items`, chunked by
    /// [`PLAYLIST_ITEMS_WRITE_LIMIT`] (100), returning the latest `snapshot_id`.
    pub async fn delete_playlist_uris(
        &self,
        playlist_id: &str,
        uris: &[String],
        snapshot_id: Option<&str>,
    ) -> Result<Option<String>> {
        if uris.is_empty() {
            return Ok(None);
        }

        let encoded_id = url_encode(playlist_id);
        let url = format!("{}/playlists/{encoded_id}/items", self.base_url);
        let track_snapshot = snapshot_id.is_some();
        let mut active_snapshot = snapshot_id.map(str::to_owned);
        let mut latest_snapshot = None;

        for chunk in uris.chunks(PLAYLIST_ITEMS_WRITE_LIMIT) {
            let items_payload: Vec<serde_json::Value> = chunk
                .iter()
                .map(|uri| serde_json::json!({ "uri": uri }))
                .collect();
            let mut body = serde_json::Map::new();
            body.insert("items".to_owned(), serde_json::Value::Array(items_payload));
            if let Some(ref snap) = active_snapshot {
                body.insert(
                    "snapshot_id".to_owned(),
                    serde_json::Value::String(snap.clone()),
                );
            }
            let resp = self
                .send_with_backoff("delete playlist items", Replay::RateLimitOnly, || {
                    self.http.delete(&url).json(&body)
                })
                .await?;
            if let Some(snap) = Self::decode_snapshot_response(resp).await? {
                if track_snapshot {
                    active_snapshot = Some(snap.clone());
                }
                latest_snapshot = Some(snap);
            }
        }

        Ok(latest_snapshot)
    }

    /// Reorders a contiguous range of items via `PUT /playlists/{playlist_id}/items`.
    pub async fn range_move_playlist_item(
        &self,
        playlist_id: &str,
        range_start: usize,
        insert_before: usize,
        range_length: usize,
        snapshot_id: Option<&str>,
    ) -> Result<Option<String>> {
        let encoded_id = url_encode(playlist_id);
        let url = format!("{}/playlists/{encoded_id}/items", self.base_url);
        let mut body = serde_json::Map::new();
        body.insert("range_start".to_owned(), serde_json::json!(range_start));
        body.insert("insert_before".to_owned(), serde_json::json!(insert_before));
        body.insert("range_length".to_owned(), serde_json::json!(range_length));
        if let Some(snap) = snapshot_id {
            body.insert(
                "snapshot_id".to_owned(),
                serde_json::Value::String(snap.to_owned()),
            );
        }

        let resp = self
            .send_with_backoff("reorder playlist items", Replay::RateLimitOnly, || {
                self.http.put(&url).json(&body)
            })
            .await?;
        Self::decode_snapshot_response(resp).await
    }

    /// Updates playlist metadata via `PUT /playlists/{playlist_id}`.
    pub async fn update_playlist_details(
        &self,
        playlist_id: &str,
        name: Option<&str>,
        description: Option<&str>,
        public: Option<bool>,
    ) -> Result<()> {
        let mut body = serde_json::Map::new();
        if let Some(n) = name {
            body.insert("name".to_owned(), serde_json::Value::String(n.to_owned()));
        }
        if let Some(d) = description {
            body.insert(
                "description".to_owned(),
                serde_json::Value::String(d.to_owned()),
            );
        }
        if let Some(p) = public {
            body.insert("public".to_owned(), serde_json::Value::Bool(p));
        }
        if body.is_empty() {
            return Ok(());
        }

        let encoded_id = url_encode(playlist_id);
        let url = format!("{}/playlists/{encoded_id}", self.base_url);
        let resp = self
            .send_with_backoff("update playlist details", Replay::Safe, || {
                self.http.put(&url).json(&body)
            })
            .await?;
        Self::ensure_success(resp).await
    }

    /// Syncs the user's Liked Songs via paginated `GET /me/tracks`, stopping early when
    /// `(track_id, added_at)` matches `watermark`.
    pub async fn fetch_liked_tracks(
        &self,
        watermark: Option<(&str, &str)>,
    ) -> Result<LikedSyncOutcome> {
        let mut items = Vec::new();
        let mut reported_total = None;
        let mut hit_watermark = false;
        let mut offset = 0usize;

        loop {
            let url = format!(
                "{}/me/tracks?limit={PLAYLIST_ITEMS_READ_LIMIT}&offset={offset}",
                self.base_url
            );
            let resp = self
                .send_with_backoff("fetch liked tracks", Replay::Safe, || self.http.get(&url))
                .await?;
            let page: SpotifyPage<SpotifyPlaylistEntry> = Self::decode_response(resp).await?;
            if let Some(total) = page.total {
                reported_total = Some(total);
            }

            let raw_items = page.items.unwrap_or_default();
            let page_len = raw_items.len();

            for entry in raw_items {
                let remote = entry.into_remote_item();
                if let Some((wm_track_id, wm_added_at)) = watermark
                    && remote.track_id.as_deref() == Some(wm_track_id)
                    && remote.added_at.as_deref() == Some(wm_added_at)
                {
                    hit_watermark = true;
                    break;
                }
                items.push(remote);
            }

            let has_next = page.next.as_deref().is_some_and(|s| !s.is_empty());
            if hit_watermark || !has_next || page_len == 0 {
                break;
            }
            offset += page_len;
        }

        let total = reported_total.unwrap_or(items.len());
        Ok(LikedSyncOutcome {
            items,
            total,
            hit_watermark,
        })
    }

    /// Creates a playlist for the authenticated user via modern 2026 `POST /me/playlists`
    /// (`POST /users/{id}/playlists` was removed in February 2026).
    pub async fn create_playlist(
        &self,
        name: &str,
        description: &str,
        public: bool,
    ) -> Result<CreatePlaylistResponse> {
        let url = format!("{}/me/playlists", self.base_url);
        let body = serde_json::json!({
            "name": name,
            "description": description,
            "public": public,
        });
        let resp = self
            .send_with_backoff("create playlist", Replay::RateLimitOnly, || {
                self.http.post(&url).json(&body)
            })
            .await?;

        Self::decode_response(resp).await
    }

    /// Saves URIs (tracks, playlists, albums, artists, shows) in batches of 40 via `PUT /me/library`.
    pub async fn save_library_uris(&self, uris: &[String]) -> Result<usize> {
        let mut calls = 0usize;
        for chunk in uris.chunks(LIBRARY_URIS_BATCH_LIMIT) {
            let joined = chunk
                .iter()
                .map(|s| url_encode(s))
                .collect::<Vec<_>>()
                .join(",");
            let url = format!("{}/me/library?uris={joined}", self.base_url);
            let resp = self
                .send_with_backoff("library save", Replay::Safe, || self.http.put(&url))
                .await?;
            Self::ensure_success(resp).await?;
            calls += 1;
        }
        Ok(calls)
    }

    /// Removes/unfollows URIs in batches of 40 via `DELETE /me/library`.
    pub async fn remove_library_uris(&self, uris: &[String]) -> Result<usize> {
        let mut calls = 0usize;
        for chunk in uris.chunks(LIBRARY_URIS_BATCH_LIMIT) {
            let joined = chunk
                .iter()
                .map(|s| url_encode(s))
                .collect::<Vec<_>>()
                .join(",");
            let url = format!("{}/me/library?uris={joined}", self.base_url);
            let resp = self
                .send_with_backoff("library remove", Replay::Safe, || self.http.delete(&url))
                .await?;
            Self::ensure_success(resp).await?;
            calls += 1;
        }
        Ok(calls)
    }

    async fn send_with_backoff<F>(
        &self,
        context: &str,
        replay: Replay,
        mut build_req: F,
    ) -> Result<reqwest::Response>
    where
        F: FnMut() -> reqwest::RequestBuilder,
    {
        let mut last_token = String::new();
        let resp = send_paced(
            &self.throttle,
            self.retry,
            "Spotify",
            context,
            replay,
            || {
                last_token = self.current_token();
                build_req().bearer_auth(&last_token)
            },
        )
        .await?;

        if resp.status().as_u16() == 401
            && let Some(refresher) = &self.refresher
        {
            let _ = resp.bytes().await;
            {
                let _guard = self.refresh_lock.lock().await;
                if self.current_token() == last_token {
                    let fresh = refresher().await?;
                    self.set_token(fresh);
                }
            }
            return send_paced(
                &self.throttle,
                self.retry,
                "Spotify",
                context,
                replay,
                || {
                    let token = self.current_token();
                    build_req().bearer_auth(&token)
                },
            )
            .await;
        }

        Ok(resp)
    }

    async fn ensure_success(resp: reqwest::Response) -> Result<()> {
        let status = resp.status();
        if status.is_success() {
            return Ok(());
        }
        Err(Self::map_http_error(resp).await)
    }

    async fn decode_response<T: for<'de> Deserialize<'de>>(resp: reqwest::Response) -> Result<T> {
        if !resp.status().is_success() {
            return Err(Self::map_http_error(resp).await);
        }
        resp.json::<T>().await.map_err(|err| {
            SpotiError::new(
                ErrorCode::EInternal,
                format!("unexpected response JSON payload: {err}"),
            )
        })
    }

    async fn decode_snapshot_response(resp: reqwest::Response) -> Result<Option<String>> {
        if !resp.status().is_success() {
            return Err(Self::map_http_error(resp).await);
        }
        let body = resp.text().await.map_err(|err| {
            SpotiError::new(
                ErrorCode::ENetwork,
                format!("failed reading response body: {err}"),
            )
        })?;
        if body.trim().is_empty() {
            return Ok(None);
        }
        let parsed: SnapshotResponse = serde_json::from_str(&body).map_err(|err| {
            SpotiError::new(
                ErrorCode::EInternal,
                format!("unexpected snapshot JSON payload: {err}"),
            )
        })?;
        Ok(parsed.snapshot_id)
    }

    async fn map_http_error(resp: reqwest::Response) -> SpotiError {
        let status = resp.status().as_u16();
        let retry_after = parse_retry_after(&resp);
        let body = resp.text().await.unwrap_or_default();

        match status {
            401 => SpotiError::new(ErrorCode::EAuth, "Spotify token expired or invalid")
                .with_fix("spoticli auth login"),
            403 => SpotiError::new(
                ErrorCode::EScope,
                format!("Spotify returned 403 Forbidden (check Dev Mode Premium, scopes, or playlist ownership): {body}"),
            )
            .with_fix("spoticli doctor"),
            404 => SpotiError::new(ErrorCode::ENotFound, "upstream Spotify resource not found"),
            429 => {
                let wait = retry_after.unwrap_or(5);
                SpotiError::new(
                    ErrorCode::ERateLimited,
                    format!("Spotify rate limit reached (retry after {wait}s)"),
                )
                .with_retry_after(wait)
            }
            _ => SpotiError::new(
                ErrorCode::ENetwork,
                format!("Spotify HTTP {status}: {body}"),
            ),
        }
    }
}

#[derive(Debug, Deserialize)]
struct StreamingHistoryEntry {
    spotify_track_uri: Option<String>,
    ms_played: Option<i64>,
    reason_end: Option<String>,
    ts: Option<String>,
}

#[derive(Debug, Default)]
struct TrackHistoryAcc {
    uri: String,
    plays: u32,
    skips: u32,
    events: u32,
    last_played_at: Option<String>,
}

/// Parses a GDPR Spotify Extended Streaming History (`Streaming_History_Audio_*.json`) array
/// into deterministic per-track play and skip statistics sorted by `track_id`.
///
/// An event counts as a play when `ms_played >= 30_000` and as a skip when
/// `reason_end == "fwdbtn"` or `ms_played < 30_000`.
pub fn parse_streaming_history_json(raw_json: &str) -> Result<Vec<StreamingTrackStats>> {
    let entries: Vec<StreamingHistoryEntry> = serde_json::from_str(raw_json).map_err(|err| {
        SpotiError::new(
            ErrorCode::EBadArg,
            format!("invalid streaming history JSON: {err}"),
        )
    })?;

    let mut by_track: BTreeMap<String, TrackHistoryAcc> = BTreeMap::new();

    for entry in entries {
        let Some(uri) = entry.spotify_track_uri.as_deref() else {
            continue;
        };
        let Some(track_id) = uri
            .strip_prefix("spotify:track:")
            .filter(|id| !id.is_empty())
        else {
            continue;
        };

        let ms_played = u64::try_from(entry.ms_played.unwrap_or(0).max(0)).unwrap_or(0);
        let is_play = ms_played >= STREAMING_PLAY_THRESHOLD_MS;
        let is_skip = entry.reason_end.as_deref() == Some("fwdbtn")
            || ms_played < STREAMING_PLAY_THRESHOLD_MS;

        let acc = by_track
            .entry(track_id.to_owned())
            .or_insert_with(|| TrackHistoryAcc {
                uri: uri.to_owned(),
                ..TrackHistoryAcc::default()
            });

        acc.events = acc.events.saturating_add(1);
        if is_play {
            acc.plays = acc.plays.saturating_add(1);
        }
        if is_skip {
            acc.skips = acc.skips.saturating_add(1);
        }
        if let Some(ts) = entry.ts.filter(|s| !s.is_empty())
            && acc
                .last_played_at
                .as_deref()
                .is_none_or(|prev| ts.as_str() > prev)
        {
            acc.last_played_at = Some(ts);
        }
    }

    let stats = by_track
        .into_iter()
        .map(|(track_id, acc)| {
            let skip_rate = if acc.events == 0 {
                0.0
            } else {
                f64::from(acc.skips) / f64::from(acc.events)
            };
            StreamingTrackStats {
                track_id,
                uri: acc.uri,
                plays: acc.plays,
                skips: acc.skips,
                skip_rate,
                last_played_at: acc.last_played_at,
            }
        })
        .collect();

    Ok(stats)
}

/// `ReccoBeats` audio-features client. It waits out rate limits like `RetryPolicy::PATIENT`,
/// since only the resumable `enrich` run uses it.
#[derive(Debug, Clone)]
pub struct ReccoBeatsClient {
    http: reqwest::Client,
    base_url: String,
    throttle: std::sync::Arc<Throttle>,
}

#[derive(Debug, Deserialize)]
struct ReccoFeaturesBatch {
    content: Vec<ReccoFeatureItem>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReccoFeatureItem {
    href: Option<String>,
    tempo: Option<f64>,
    energy: Option<f64>,
    valence: Option<f64>,
    danceability: Option<f64>,
    acousticness: Option<f64>,
    instrumentalness: Option<f64>,
}

impl ReccoBeatsClient {
    pub fn new(base_url: impl Into<String>) -> Result<Self> {
        Ok(Self {
            http: build_http_client()?,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            throttle: std::sync::Arc::default(),
        })
    }

    /// Fetches audio features for one batch of at most [`RECCOBEATS_BATCH_LIMIT`] Spotify track
    /// IDs. `ReccoBeats` omits tracks it does not know, so the result can be shorter than the input.
    pub async fn fetch_audio_features_batch(
        &self,
        spotify_track_ids: &[String],
    ) -> Result<Vec<(String, AudioFeatures)>> {
        if spotify_track_ids.len() > RECCOBEATS_BATCH_LIMIT {
            return Err(SpotiError::new(
                ErrorCode::EBadArg,
                format!("ReccoBeats accepts at most {RECCOBEATS_BATCH_LIMIT} ids per request"),
            ));
        }
        let ids_param = spotify_track_ids
            .iter()
            .map(|id| url_encode(id))
            .collect::<Vec<_>>()
            .join(",");
        let url = format!("{}/audio-features?ids={ids_param}", self.base_url);
        let resp = send_paced(
            &self.throttle,
            RetryPolicy::PATIENT,
            "ReccoBeats",
            "audio features lookup",
            Replay::Safe,
            || self.http.get(&url),
        )
        .await?;
        let status = resp.status().as_u16();
        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(SpotiError::new(
                ErrorCode::ENetwork,
                format!("ReccoBeats HTTP {status}: {body}"),
            ));
        }
        let payload: ReccoFeaturesBatch = resp.json().await.map_err(|err| {
            SpotiError::new(
                ErrorCode::EInternal,
                format!("reccobeats decode failed: {err}"),
            )
        })?;
        Ok(payload
            .content
            .into_iter()
            .filter_map(|item| {
                let tid = extract_spotify_track_id_from_href(item.href.as_deref()?)?;
                Some((
                    tid,
                    AudioFeatures {
                        tempo: item.tempo,
                        energy: item.energy,
                        valence: item.valence,
                        danceability: item.danceability,
                        acousticness: item.acousticness,
                        instrumentalness: item.instrumentalness,
                    },
                ))
            })
            .collect())
    }
}

fn extract_spotify_track_id_from_href(href: &str) -> Option<String> {
    let base = href.split(['?', '#']).next()?.trim().trim_end_matches('/');
    let tid = base.rsplit('/').next()?.trim();
    (!tid.is_empty()).then(|| tid.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_localhost_redirect_per_2026_oauth_rules() {
        let err = validate_loopback_redirect("http://localhost:8888/callback")
            .expect_err("localhost must fail");
        assert_eq!(err.code, ErrorCode::EBadArg);
        assert!(validate_loopback_redirect("http://127.0.0.1:8888/callback").is_ok());
    }

    #[test]
    fn builds_valid_rfc7636_s256_pkce_challenge() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let pkce =
            PkceChallenge::from_verifier_and_redirect(verifier, "http://127.0.0.1:8888/callback")
                .expect("valid pkce");
        assert_eq!(
            pkce.challenge,
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }
}
