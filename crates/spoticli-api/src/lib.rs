#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use spoticli_core::{AudioFeatures, ErrorCode, ItemKind, Result, SpotiError};

pub mod limits;

pub use limits::{
    ARTISTS_BATCH_LIMIT, CATALOG_SEARCH_DEV_LIMIT, GENRE_PROBE_BATCH, LIBRARY_URIS_BATCH_LIMIT,
    PLAYLIST_ITEMS_READ_LIMIT, PLAYLIST_ITEMS_WRITE_LIMIT, PLAYLIST_MAX_ITEMS,
    PLAYLISTS_PAGE_LIMIT, QuotaBucket, RECCOBEATS_BATCH_LIMIT, SAVED_TRACKS_PAGE_LIMIT,
    TOKEN_REFRESH_MARGIN_SECS, TRACKS_BATCH_LIMIT,
};

pub const SPOTIFY_API_BASE_URL: &str = "https://api.spotify.com/v1";
pub const SPOTIFY_ACCOUNTS_BASE_URL: &str = "https://accounts.spotify.com";
pub const RECCOBEATS_BASE_URL: &str = "https://api.reccobeats.com/v1";

const STREAMING_PLAY_THRESHOLD_MS: u64 = 30_000;

/// How long a client waits out rate limits and transient failures before giving up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Automatic retries per request after a 5xx or a dropped connection, only for requests
    /// that are safe to send twice. A 429 does not use this count: the first one in a run is
    /// waited out and retried once, the second one stops the run (see [`RateBlockKind`]).
    pub max_retries: usize,
    /// Longest single pause the client accepts; a longer `Retry-After` fails with
    /// `E_RATE_LIMITED` and its `retry_after`.
    pub max_wait_secs: u64,
}

/// Proactive request budget for one upstream: at most `max_requests` requests start in any
/// rolling `window`. Up to `burst` requests may start back to back; after that, starts are
/// spaced `window / (max_requests - burst)` apart, so short commands stay fast and long runs
/// send an even stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestBudget {
    pub max_requests: u32,
    pub window: Duration,
    pub burst: u32,
}

impl RequestBudget {
    /// Spotify Web API: 60 requests per rolling 30 s (10 back to back, then one every 600 ms).
    /// The numbers and their evidence are in [`limits`].
    pub const SPOTIFY: Self = Self {
        max_requests: limits::SPOTIFY_REQUESTS_PER_WINDOW,
        window: Duration::from_secs(limits::SPOTIFY_WINDOW_SECS),
        burst: limits::SPOTIFY_BURST,
    };
    /// `ReccoBeats`: 120 requests per rolling 30 s (10 back to back, then one every 273 ms).
    /// The numbers and their evidence are in [`limits`].
    pub const RECCOBEATS: Self = Self {
        max_requests: limits::RECCOBEATS_REQUESTS_PER_WINDOW,
        window: Duration::from_secs(limits::RECCOBEATS_WINDOW_SECS),
        burst: limits::RECCOBEATS_BURST,
    };

    /// The same window with another request count; the burst never exceeds half of it.
    #[must_use]
    pub fn with_max_requests(self, max_requests: u32) -> Self {
        let max_requests = max_requests.max(1);
        Self {
            max_requests,
            window: self.window,
            burst: self.burst.min(max_requests / 2),
        }
    }

    fn effective_burst(self) -> u32 {
        self.burst
            .clamp(1, self.max_requests.saturating_sub(1).max(1))
    }

    /// Spacing between request starts once the burst is spent.
    pub fn interval(self) -> Duration {
        let paced = self
            .max_requests
            .saturating_sub(self.effective_burst())
            .max(1);
        self.window / paced
    }

    fn tolerance(self) -> Duration {
        self.interval() * (self.effective_burst() - 1)
    }
}

/// Why an upstream told the client to stop sending requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateBlockKind {
    /// First 429 of the run with a short `Retry-After`: the client waits and retries once.
    Pause,
    /// 429 with `"reason": "QUOTA_EXCEEDED"`: Spotify says to stop and not retry automatically.
    QuotaExceeded,
    /// `Retry-After` longer than [`RetryPolicy::max_wait_secs`].
    LongRetryAfter,
    /// Second 429 of the run: the budget is wrong or a penalty is building, so the run stops.
    RepeatedRateLimit,
}

impl RateBlockKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::QuotaExceeded => "quota_exceeded",
            Self::LongRetryAfter => "long_retry_after",
            Self::RepeatedRateLimit => "repeated_429",
        }
    }
}

/// A period during which no request may be sent to `upstream`. Reported through a
/// [`RateBlockHook`] the moment the 429 arrives, so the caller can record it durably.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateBlock {
    pub upstream: &'static str,
    pub kind: RateBlockKind,
    pub retry_after_secs: u64,
    /// The request that received the 429, such as `get artist`.
    pub context: String,
    /// Requests this client had sent to the upstream when the 429 arrived.
    pub requests_sent: u64,
}

/// Callback that records a [`RateBlock`] (the CLI writes it to the mirror).
pub type RateBlockHook = std::sync::Arc<dyn Fn(&RateBlock) + Send + Sync>;

/// Called before every Spotify request, retries included, with the request's quota bucket and
/// its cost in quota units. `Ok` means the caller counted the units and the request may go;
/// an error refuses the request before it is sent (the CLI's daily quota ledger).
pub type QuotaGate = std::sync::Arc<dyn Fn(QuotaBucket, u64) -> Result<()> + Send + Sync>;

impl RetryPolicy {
    /// Fails fast: short interactive commands return `retry_after` to the caller.
    pub const FAIL_FAST: Self = Self {
        max_retries: 2,
        max_wait_secs: limits::FAIL_FAST_MAX_WAIT_SECS,
    };
    /// Waits out rate limits during long, resumable runs (`sync`, `enrich`, `plan apply`).
    pub const PATIENT: Self = Self {
        max_retries: 8,
        max_wait_secs: limits::PATIENT_MAX_WAIT_SECS,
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

/// The upstream stopped this run: every later request fails without being sent.
#[derive(Debug, Clone)]
struct Stop {
    code: ErrorCode,
    message: String,
    until: tokio::time::Instant,
}

impl Stop {
    fn to_error(&self, now: tokio::time::Instant) -> SpotiError {
        SpotiError::new(self.code, self.message.clone())
            .with_retry_after(self.until.saturating_duration_since(now).as_secs())
    }
}

/// Paces requests to one upstream inside a [`RequestBudget`] before any 429 arrives. The first
/// 429 of a run holds every request until `Retry-After` has passed, removes the burst and
/// doubles the spacing for the rest of the run. A stop is final for this client.
#[derive(Debug)]
struct Pacer {
    budget: RequestBudget,
    state: std::sync::Mutex<PacerState>,
    sent: std::sync::atomic::AtomicU64,
}

#[derive(Debug)]
struct PacerState {
    /// Start of the next evenly spaced slot (GCRA theoretical arrival time).
    next_slot: Option<tokio::time::Instant>,
    interval: Duration,
    /// How far ahead of `next_slot` a request may start: this is what allows the burst.
    tolerance: Duration,
    /// No request starts before this (a `Retry-After` or backoff pause).
    hold_until: Option<tokio::time::Instant>,
    rate_limit_hits: u32,
    stopped: Option<Stop>,
}

impl Pacer {
    fn new(budget: RequestBudget) -> Self {
        Self {
            budget,
            state: std::sync::Mutex::new(PacerState {
                next_slot: None,
                interval: budget.interval(),
                tolerance: budget.tolerance(),
                hold_until: None,
                rate_limit_hits: 0,
                stopped: None,
            }),
            sent: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PacerState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn sent(&self) -> u64 {
        self.sent.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Claims a request start at `now` (`Ok(None)`), or returns the instant to sleep until
    /// before asking again. Claiming at the real start time, after the sleep, keeps the window
    /// bound exact even when a timer fires late.
    fn try_start(&self, now: tokio::time::Instant) -> Result<Option<tokio::time::Instant>> {
        let mut st = self.lock();
        if let Some(stop) = &st.stopped {
            return Err(stop.to_error(now));
        }
        let slot = st
            .next_slot
            .map_or(now, |slot| slot.checked_sub(st.tolerance).unwrap_or(now));
        let earliest = st.hold_until.map_or(slot, |hold| hold.max(slot));
        if earliest > now {
            return Ok(Some(earliest));
        }
        st.next_slot = Some(st.next_slot.map_or(now, |slot| slot.max(now)) + st.interval);
        self.sent.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(None)
    }

    async fn wait_turn(&self) -> Result<()> {
        while let Some(at) = self.try_start(tokio::time::Instant::now())? {
            tokio::time::sleep_until(at).await;
        }
        Ok(())
    }

    fn pause(&self, wait: Duration) {
        let mut st = self.lock();
        let until = tokio::time::Instant::now() + wait;
        st.hold_until = Some(st.hold_until.map_or(until, |at| at.max(until)));
    }

    /// Records a 429: holds requests for `wait`, drops the burst, doubles the spacing.
    /// Returns how many 429s this run has seen.
    fn rate_limited(&self, wait: Duration) -> u32 {
        self.pause(wait);
        let mut st = self.lock();
        st.rate_limit_hits += 1;
        st.tolerance = Duration::ZERO;
        st.interval *= 2;
        st.rate_limit_hits
    }

    fn stop(&self, stop: Stop) {
        self.lock().stopped = Some(stop);
    }
}

fn parse_retry_after(resp: &reqwest::Response) -> Option<u64> {
    resp.headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

/// Spotify marks an exhausted quota with `{"error": {"reason": "QUOTA_EXCEEDED"}}` (July 2026);
/// a plain rate limit has no `reason`.
fn is_quota_exceeded(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| {
            v.pointer("/error/reason")
                .and_then(serde_json::Value::as_str)
                .map(|reason| reason == "QUOTA_EXCEEDED")
        })
        .unwrap_or(false)
}

/// One upstream's pacing state and 429 policy. Clones share the pacer: the upstream limits the
/// app, not one client value.
#[derive(Clone)]
struct Channel {
    upstream: &'static str,
    pacer: std::sync::Arc<Pacer>,
    retry: RetryPolicy,
    on_block: Option<RateBlockHook>,
    quota_gate: Option<QuotaGate>,
}

impl std::fmt::Debug for Channel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Channel")
            .field("upstream", &self.upstream)
            .field("pacer", &self.pacer)
            .field("retry", &self.retry)
            .field("has_block_hook", &self.on_block.is_some())
            .field("has_quota_gate", &self.quota_gate.is_some())
            .finish()
    }
}

impl Channel {
    fn new(upstream: &'static str, budget: RequestBudget, retry: RetryPolicy) -> Self {
        Self {
            upstream,
            pacer: std::sync::Arc::new(Pacer::new(budget)),
            retry,
            on_block: None,
            quota_gate: None,
        }
    }

    fn report(&self, kind: RateBlockKind, retry_after_secs: u64, context: &str) {
        if let Some(hook) = &self.on_block {
            hook(&RateBlock {
                upstream: self.upstream,
                kind,
                retry_after_secs,
                context: context.to_owned(),
                requests_sent: self.pacer.sent(),
            });
        }
    }

    /// Ends the run for this upstream and returns the error every later request also gets.
    fn stop(&self, kind: RateBlockKind, wait_secs: u64, context: &str) -> SpotiError {
        let upstream = self.upstream;
        let (code, block_secs, message) = match kind {
            RateBlockKind::QuotaExceeded => (
                ErrorCode::EQuota,
                wait_secs,
                format!(
                    "{upstream} quota exceeded during {context} (QUOTA_EXCEEDED); blocked for {wait_secs}s"
                ),
            ),
            RateBlockKind::RepeatedRateLimit => {
                // At least one full window, so the next run starts with a clean one.
                let block = wait_secs.max(self.pacer.budget.window.as_secs());
                (
                    ErrorCode::ERateLimited,
                    block,
                    format!(
                        "{upstream} answered 429 twice in this run (last during {context}); stopped instead of retrying (retry after {block}s)"
                    ),
                )
            }
            RateBlockKind::Pause | RateBlockKind::LongRetryAfter => (
                ErrorCode::ERateLimited,
                wait_secs,
                format!(
                    "{upstream} rate limit reached during {context} (retry after {wait_secs}s)"
                ),
            ),
        };
        self.pacer.stop(Stop {
            code,
            message: message.clone(),
            until: tokio::time::Instant::now() + Duration::from_secs(block_secs),
        });
        self.report(kind, block_secs, context);
        SpotiError::new(code, message).with_retry_after(block_secs)
    }

    /// Sends one request inside the budget. 429 rule: a quota 429 or a `Retry-After` above
    /// `max_wait_secs` stops the run at once; the first ordinary 429 is waited out
    /// (`Retry-After`, else 1 s) and retried once; the second 429 of the run stops it. For
    /// [`Replay::Safe`] requests a 5xx or a dropped connection is retried with 1 s, 2 s, 4 s ...
    /// backoff. Returns the first non-retried response; the caller maps its status.
    ///
    /// `quota` is the request's bucket and cost for the [`QuotaGate`]. The gate runs before
    /// every attempt, so a retry is counted like the request it repeats.
    async fn send<F>(
        &self,
        context: &str,
        quota: Option<(QuotaBucket, u64)>,
        replay: Replay,
        mut build_req: F,
    ) -> Result<reqwest::Response>
    where
        F: FnMut() -> reqwest::RequestBuilder,
    {
        let retry = self.retry;
        let upstream = self.upstream;
        let backoff_secs = |attempt: usize| (1u64 << attempt.min(8)).min(retry.max_wait_secs);
        let mut attempt = 0usize;
        loop {
            if let (Some(gate), Some((bucket, units))) = (&self.quota_gate, quota) {
                gate(bucket, units)?;
            }
            self.pacer.wait_turn().await?;
            let can_retry = attempt < retry.max_retries;
            let wait_secs = match build_req().send().await {
                Ok(resp) if resp.status().as_u16() == 429 => {
                    let retry_after = parse_retry_after(&resp);
                    let quota = is_quota_exceeded(&resp.text().await.unwrap_or_default());
                    let wait = retry_after.unwrap_or_else(|| {
                        if quota {
                            limits::QUOTA_FALLBACK_WAIT_SECS
                        } else {
                            backoff_secs(attempt)
                        }
                    });
                    let hits = self.pacer.rate_limited(Duration::from_secs(wait));
                    let stop_kind = if quota {
                        Some(RateBlockKind::QuotaExceeded)
                    } else if hits > limits::RATE_LIMIT_RETRIES_PER_RUN {
                        Some(RateBlockKind::RepeatedRateLimit)
                    } else if wait > retry.max_wait_secs {
                        Some(RateBlockKind::LongRetryAfter)
                    } else {
                        None
                    };
                    if let Some(kind) = stop_kind {
                        return Err(self.stop(kind, wait, context));
                    }
                    if wait > 0 {
                        self.report(RateBlockKind::Pause, wait, context);
                    }
                    eprintln!(
                        "spoticli: {upstream} rate limit during {context}; waiting {wait}s, then one retry at half speed (a second 429 stops the run)"
                    );
                    wait
                }
                Ok(resp)
                    if resp.status().is_server_error() && replay == Replay::Safe && can_retry =>
                {
                    let _ = resp.bytes().await;
                    let wait = backoff_secs(attempt);
                    if wait >= 2 {
                        eprintln!(
                            "spoticli: {upstream} server error during {context}; waiting {wait}s (retry {}/{})",
                            attempt + 1,
                            retry.max_retries
                        );
                    }
                    wait
                }
                Ok(resp) => return Ok(resp),
                Err(_) if replay == Replay::Safe && can_retry => {
                    let wait = backoff_secs(attempt);
                    if wait >= 2 {
                        eprintln!(
                            "spoticli: {upstream} connection error during {context}; waiting {wait}s (retry {}/{})",
                            attempt + 1,
                            retry.max_retries
                        );
                    }
                    wait
                }
                Err(err) => {
                    return Err(SpotiError::new(
                        ErrorCode::ENetwork,
                        format!("{context} failed: {err}"),
                    ));
                }
            };
            self.pacer.pause(Duration::from_secs(wait_secs));
            attempt += 1;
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
        .timeout(Duration::from_secs(limits::HTTP_TIMEOUT_SECS))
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
    channel: Channel,
}

impl std::fmt::Debug for SpotifyClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpotifyClient")
            .field("http", &self.http)
            .field("base_url", &self.base_url)
            .field("access_token", &"<redacted>")
            .field("has_refresher", &self.refresher.is_some())
            .field("channel", &self.channel)
            .finish_non_exhaustive()
    }
}

/// `GET /me` profile (Development Mode keeps `id` and `display_name`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserProfile {
    pub id: String,
    pub display_name: Option<String>,
}

/// Artist object subset used for genre tags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtistInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub genres: Vec<String>,
}

/// `GET /artists?ids=` response: one entry per requested ID, `null` for an unknown one.
#[derive(Debug, Deserialize)]
struct SpotifyArtistsBatch {
    #[serde(default)]
    artists: Vec<Option<ArtistInfo>>,
}

#[derive(Debug, Deserialize)]
struct SpotifyTracksBatch {
    tracks: Vec<Option<SpotifyMediaObject>>,
}

/// Quota cost of one library or playlist read request.
const READ: (QuotaBucket, u64) = (QuotaBucket::Read, 1);
/// Quota cost of one write request.
const WRITE: (QuotaBucket, u64) = (QuotaBucket::Write, 1);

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
    pub release: Option<spoticli_core::model::TrackRelease>,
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
    /// Spotify artist IDs and names in credit order.
    pub artist_credits: Vec<(String, String)>,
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
    disc_number: Option<u32>,
    track_number: Option<u32>,
    duration_ms: Option<u32>,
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
    id: Option<String>,
    album_type: Option<String>,
    total_tracks: Option<u32>,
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
                    release: None,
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
                    artist_credits: Vec::new(),
                }
            } else {
                RemoteItem {
                    release: None,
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
                    artist_credits: Vec::new(),
                }
            };
        };

        media.into_remote_item(added_at, entry_is_local)
    }
}

impl SpotifyMediaObject {
    fn into_remote_item(self, added_at: Option<String>, entry_is_local: bool) -> RemoteItem {
        let media = self;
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
        let artist_credits = if kind == ItemKind::Track {
            artists
                .iter()
                .filter_map(|a| {
                    let id = a.id.as_ref().filter(|id| !id.is_empty())?;
                    Some((id.clone(), a.name.clone().unwrap_or_default()))
                })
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

        let release = media.album.and_then(|a| {
            let id = track_id.as_ref()?;
            if kind != ItemKind::Track || uri.as_deref()?.strip_prefix("spotify:track:")? != id {
                return None;
            }
            Some(spoticli_core::model::TrackRelease {
                track_id: id.clone(),
                album_id: a.id.filter(|id| !id.is_empty())?,
                album_type: a.album_type,
                total_tracks: a.total_tracks,
                disc_number: media.disc_number,
                track_number: media.track_number,
                duration_ms: media.duration_ms,
            })
        });
        RemoteItem {
            release,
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
            artist_credits,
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
            channel: Channel::new("Spotify", RequestBudget::SPOTIFY, RetryPolicy::FAIL_FAST),
        })
    }

    #[must_use]
    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.channel.retry = retry;
        self
    }

    /// Replaces the request budget ([`RequestBudget::SPOTIFY`] by default). Call it before the
    /// first request: it starts a fresh pacer.
    #[must_use]
    pub fn with_budget(mut self, budget: RequestBudget) -> Self {
        self.channel.pacer = std::sync::Arc::new(Pacer::new(budget));
        self
    }

    /// Reports every 429 pause and stop to `hook` as it happens.
    #[must_use]
    pub fn with_rate_block_hook(mut self, hook: RateBlockHook) -> Self {
        self.channel.on_block = Some(hook);
        self
    }

    /// Asks `gate` before every request, retries included (the CLI's daily quota ledger).
    #[must_use]
    pub fn with_quota_gate(mut self, gate: QuotaGate) -> Self {
        self.channel.quota_gate = Some(gate);
        self
    }

    /// Requests this client and its clones have sent to Spotify, retries included.
    pub fn requests_sent(&self) -> u64 {
        self.channel.pacer.sent()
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
            .send_with_backoff("get current user", READ, Replay::Safe, || {
                self.http.get(&url)
            })
            .await?;
        Self::decode_response(resp).await
    }

    /// Fetches up to [`ARTISTS_BATCH_LIMIT`] (50) artists in one request via
    /// `GET /artists?ids=`. Spotify removed this endpoint for Development Mode apps in
    /// February 2026 and listed it again for the Personal tier on 2026-12-08. One request
    /// counts once against the rate limit, but each ID costs one quota unit.
    ///
    /// The result has one entry per requested ID, in order; `None` marks an ID the catalog
    /// does not know. `genres` can be empty for every artist: the live run of 2026-12-09 got
    /// `genres: []` for all 601 artists it fetched.
    pub async fn get_artists(&self, artist_ids: &[String]) -> Result<Vec<Option<ArtistInfo>>> {
        if artist_ids.is_empty() {
            return Ok(Vec::new());
        }
        if artist_ids.len() > ARTISTS_BATCH_LIMIT {
            return Err(SpotiError::new(
                ErrorCode::EBadArg,
                format!("Spotify accepts at most {ARTISTS_BATCH_LIMIT} artist ids per request"),
            ));
        }
        let ids = artist_ids
            .iter()
            .map(|id| url_encode(id))
            .collect::<Vec<_>>()
            .join(",");
        let url = format!("{}/artists?ids={ids}", self.base_url);
        let quota = (QuotaBucket::Catalog, artist_ids.len() as u64);
        let resp = self
            .send_with_backoff("get artists", quota, Replay::Safe, || self.http.get(&url))
            .await?;
        let batch: SpotifyArtistsBatch = Self::decode_response(resp).await?;
        let mut by_id: BTreeMap<String, ArtistInfo> = batch
            .artists
            .into_iter()
            .flatten()
            .map(|artist| (artist.id.clone(), artist))
            .collect();
        Ok(artist_ids.iter().map(|id| by_id.remove(id)).collect())
    }

    /// Resolve exact catalog IDs. A null slot or a relink to a different recording
    /// cannot supply the URI the user requested. Never cache a substitute.
    pub async fn get_tracks(&self, ids: &[&str]) -> Result<Vec<RemoteItem>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        if ids.len() > TRACKS_BATCH_LIMIT {
            return Err(SpotiError::new(
                ErrorCode::EBadArg,
                format!("Spotify accepts at most {TRACKS_BATCH_LIMIT} track IDs per request"),
            ));
        }
        let query = ids
            .iter()
            .map(|id| url_encode(id))
            .collect::<Vec<_>>()
            .join(",");
        let url = format!("{}/tracks?ids={query}", self.base_url);
        let quota = (QuotaBucket::Catalog, ids.len() as u64);
        let response = self
            .send_with_backoff("get tracks", quota, Replay::Safe, || self.http.get(&url))
            .await?;
        let batch: SpotifyTracksBatch = Self::decode_response(response).await?;
        let mut by_id = BTreeMap::new();
        for media in batch.tracks.into_iter().flatten() {
            let item = media.into_remote_item(None, false);
            if let Some(id) = &item.track_id
                && item.kind == ItemKind::Track
                && item
                    .uri
                    .as_deref()
                    .and_then(|u| u.strip_prefix("spotify:track:"))
                    == Some(id.as_str())
            {
                by_id.insert(id.clone(), item);
            }
        }
        Ok(ids.iter().filter_map(|id| by_id.remove(*id)).collect())
    }

    /// Lists all playlists visible to the authenticated user via paginated `GET /me/playlists`.
    pub async fn list_user_playlists(&self) -> Result<Vec<RemotePlaylistMeta>> {
        let mut playlists = Vec::new();
        let mut offset = 0usize;

        loop {
            let url = format!(
                "{}/me/playlists?limit={PLAYLISTS_PAGE_LIMIT}&offset={offset}",
                self.base_url
            );
            let resp = self
                .send_with_backoff("list playlists", READ, Replay::Safe, || self.http.get(&url))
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

    pub async fn playlist_snapshot(&self, playlist_id: &str) -> Result<String> {
        let url = format!(
            "{}/playlists/{}?fields=snapshot_id",
            self.base_url,
            url_encode(playlist_id)
        );
        let response = self
            .send_with_backoff("playlist snapshot", READ, Replay::Safe, || {
                self.http.get(&url)
            })
            .await?;
        Self::decode_snapshot_response(response)
            .await?
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| {
                SpotiError::new(
                    ErrorCode::ESnapshotConflict,
                    format!("playlist `{playlist_id}` metadata did not contain a snapshot_id"),
                )
            })
    }

    /// Guarded reads for plan execution and post-write mirror refresh. The items endpoint
    /// does not include a snapshot. Never combine slots from two different versions.
    pub async fn fetch_playlist_state(
        &self,
        playlist_id: &str,
    ) -> Result<RemotePlaylistItemsOutcome> {
        self.fetch_playlist_state_since(playlist_id, None).await
    }

    /// A snapshot returned by the immediately preceding GET or POST can open the first
    /// read bracket. A changed closing snapshot still forces a full guarded retry.
    pub async fn fetch_playlist_state_since(
        &self,
        playlist_id: &str,
        mut opening: Option<String>,
    ) -> Result<RemotePlaylistItemsOutcome> {
        const MAX_RETRIES: usize = 3;
        let mut retries = 0;
        loop {
            let before = match opening.take().filter(|id| !id.trim().is_empty()) {
                Some(snapshot) => snapshot,
                None => self.playlist_snapshot(playlist_id).await?,
            };
            let RemotePlaylistItemsOutcome::Hydrated { items, .. } =
                self.fetch_playlist_items(playlist_id).await?
            else {
                return Ok(RemotePlaylistItemsOutcome::Restricted);
            };
            let after = self.playlist_snapshot(playlist_id).await?;
            if before == after {
                return Ok(RemotePlaylistItemsOutcome::Hydrated {
                    snapshot_id: Some(after),
                    items,
                });
            }
            if retries == MAX_RETRIES {
                return Err(SpotiError::new(
                    ErrorCode::ESnapshotConflict,
                    format!(
                        "playlist `{playlist_id}` changed during paging ({before} to {after}) after {MAX_RETRIES} retries"
                    ),
                ));
            }
            retries += 1;
        }
    }

    /// Fetches item pages for bulk sync, which already has the listing snapshot.
    /// Transactional callers must use [`Self::fetch_playlist_state`].
    ///
    /// Returns [`RemotePlaylistItemsOutcome::Restricted`] instead of an error when Spotify
    /// responds with HTTP `403` (2026 Development Mode restriction on non-owned playlists).
    pub async fn fetch_playlist_items(
        &self,
        playlist_id: &str,
    ) -> Result<RemotePlaylistItemsOutcome> {
        let encoded_id = url_encode(playlist_id);
        let mut items = Vec::new();
        let mut offset = 0usize;

        loop {
            let url = format!(
                "{}/playlists/{encoded_id}/items?limit={PLAYLIST_ITEMS_READ_LIMIT}&offset={offset}",
                self.base_url
            );
            let resp = self
                .send_with_backoff("fetch playlist items", READ, Replay::Safe, || {
                    self.http.get(&url)
                })
                .await?;
            if resp.status().as_u16() == 403 {
                return Ok(RemotePlaylistItemsOutcome::Restricted);
            }

            let page: SpotifyPage<SpotifyPlaylistEntry> = Self::decode_response(resp).await?;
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

        Ok(RemotePlaylistItemsOutcome::Hydrated {
            snapshot_id: None,
            items,
        })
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
                .send_with_backoff("add playlist items", WRITE, Replay::RateLimitOnly, || {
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
                .send_with_backoff(
                    "delete playlist items",
                    WRITE,
                    Replay::RateLimitOnly,
                    || self.http.delete(&url).json(&body),
                )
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
            .send_with_backoff(
                "reorder playlist items",
                WRITE,
                Replay::RateLimitOnly,
                || self.http.put(&url).json(&body),
            )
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
            .send_with_backoff("update playlist details", WRITE, Replay::Safe, || {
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
                "{}/me/tracks?limit={SAVED_TRACKS_PAGE_LIMIT}&offset={offset}",
                self.base_url
            );
            let resp = self
                .send_with_backoff("fetch liked tracks", READ, Replay::Safe, || {
                    self.http.get(&url)
                })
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
            .send_with_backoff("create playlist", WRITE, Replay::RateLimitOnly, || {
                self.http.post(&url).json(&body)
            })
            .await?;

        Self::decode_response(resp).await
    }

    /// Positional membership results. A partial response cannot prove a home or an undo baseline.
    pub async fn library_contains(&self, uris: &[String]) -> Result<Vec<bool>> {
        let mut saved = Vec::with_capacity(uris.len());
        for chunk in uris.chunks(LIBRARY_URIS_BATCH_LIMIT) {
            let joined = chunk
                .iter()
                .map(|u| url_encode(u))
                .collect::<Vec<_>>()
                .join(",");
            let url = format!("{}/me/library/contains?uris={joined}", self.base_url);
            let resp = self
                .send_with_backoff("library check", READ, Replay::Safe, || self.http.get(&url))
                .await?;
            let flags: Vec<bool> = Self::decode_response(resp).await?;
            if flags.len() != chunk.len() {
                return Err(SpotiError::new(
                    ErrorCode::EVerifyFailed,
                    "incomplete library membership response",
                ));
            }
            saved.extend(flags);
        }
        Ok(saved)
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
                .send_with_backoff("library save", WRITE, Replay::Safe, || self.http.put(&url))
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
                .send_with_backoff("library remove", WRITE, Replay::Safe, || {
                    self.http.delete(&url)
                })
                .await?;
            Self::ensure_success(resp).await?;
            calls += 1;
        }
        Ok(calls)
    }

    async fn send_with_backoff<F>(
        &self,
        context: &str,
        quota: (QuotaBucket, u64),
        replay: Replay,
        mut build_req: F,
    ) -> Result<reqwest::Response>
    where
        F: FnMut() -> reqwest::RequestBuilder,
    {
        let mut last_token = String::new();
        let resp = self
            .channel
            .send(context, Some(quota), replay, || {
                last_token = self.current_token();
                build_req().bearer_auth(&last_token)
            })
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
            return self
                .channel
                .send(context, Some(quota), replay, || {
                    let token = self.current_token();
                    build_req().bearer_auth(&token)
                })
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
pub struct StreamingHistoryEntry {
    pub spotify_track_uri: Option<String>,
    #[serde(alias = "msPlayed")]
    pub ms_played: Option<i64>,
    pub reason_end: Option<String>,
    #[serde(alias = "endTime")]
    pub ts: Option<String>,
    #[serde(rename = "artistName")]
    pub artist: Option<String>,
    #[serde(rename = "trackName")]
    pub title: Option<String>,
    #[serde(skip)]
    pub duration_ms: Option<u32>,
}

#[derive(Debug, Default)]
struct TrackHistoryAcc {
    uri: String,
    plays: u32,
    skips: u32,
    events: u32,
    last_played_at: Option<String>,
}

/// Parse a single Extended or Account Data export before cross-file reconciliation.
pub fn parse_history_events(raw_json: &str) -> Result<Vec<StreamingHistoryEntry>> {
    serde_json::from_str(raw_json).map_err(|err| {
        SpotiError::new(
            ErrorCode::EBadArg,
            format!("invalid streaming history JSON: {err}"),
        )
    })
}

/// Standalone Extended export with embedded track URIs.
pub fn parse_streaming_history_json(raw_json: &str) -> Result<Vec<StreamingTrackStats>> {
    Ok(history_statistics(parse_history_events(raw_json)?))
}

pub fn history_statistics(entries: Vec<StreamingHistoryEntry>) -> Vec<StreamingTrackStats> {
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
        let forwarded = entry.reason_end.as_deref() == Some("fwdbtn");
        let completed = ms_played > 0
            && !forwarded
            && (entry.reason_end.as_deref() == Some("trackdone")
                || entry
                    .duration_ms
                    .is_some_and(|d| d > 0 && ms_played >= (u64::from(d) * 9).div_ceil(10)));
        let is_play = ms_played >= STREAMING_PLAY_THRESHOLD_MS || completed;
        let is_skip = forwarded || !is_play;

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

    by_track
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
        .collect()
}

/// `ReccoBeats` audio-features client with its own request budget
/// ([`RequestBudget::RECCOBEATS`]). It follows `RetryPolicy::PATIENT`, since only the resumable
/// `enrich` run uses it.
#[derive(Debug, Clone)]
pub struct ReccoBeatsClient {
    http: reqwest::Client,
    base_url: String,
    channel: Channel,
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
            channel: Channel::new(
                "ReccoBeats",
                RequestBudget::RECCOBEATS,
                RetryPolicy::PATIENT,
            ),
        })
    }

    /// Replaces the request budget. Call it before the first request: it starts a fresh pacer.
    #[must_use]
    pub fn with_budget(mut self, budget: RequestBudget) -> Self {
        self.channel.pacer = std::sync::Arc::new(Pacer::new(budget));
        self
    }

    /// Reports every 429 pause and stop to `hook` as it happens.
    #[must_use]
    pub fn with_rate_block_hook(mut self, hook: RateBlockHook) -> Self {
        self.channel.on_block = Some(hook);
        self
    }

    /// Requests this client and its clones have sent to `ReccoBeats`, retries included.
    pub fn requests_sent(&self) -> u64 {
        self.channel.pacer.sent()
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
        let resp = self
            .channel
            .send("audio features lookup", None, Replay::Safe, || {
                self.http.get(&url)
            })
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

    /// Start times, in milliseconds from the first one, of `count` requests sent as fast as
    /// `budget` allows on a simulated clock. `idle_ms(i)` is how long the caller does nothing
    /// before request `i`; `rate_limited_at` marks one request as answered with a 429.
    fn simulated_starts(
        budget: RequestBudget,
        count: usize,
        idle_ms: impl Fn(usize) -> u64,
        rate_limited_at: Option<usize>,
    ) -> Vec<u128> {
        let pacer = Pacer::new(budget);
        let origin = tokio::time::Instant::now();
        let mut now = origin;
        let mut starts = Vec::with_capacity(count);
        for idx in 0..count {
            now += Duration::from_millis(idle_ms(idx));
            while let Some(at) = pacer.try_start(now).expect("pacer is not stopped") {
                now = at;
            }
            starts.push(now.duration_since(origin).as_millis());
            if rate_limited_at == Some(idx) {
                let mut st = pacer.lock();
                st.rate_limit_hits += 1;
                st.tolerance = Duration::ZERO;
                st.interval *= 2;
            }
        }
        starts
    }

    /// Most request starts inside any closed window of `window_ms`.
    fn busiest_window(starts: &[u128], window_ms: u128) -> usize {
        let mut busiest = 0usize;
        let mut lo = 0usize;
        for hi in 0..starts.len() {
            while starts[hi] - starts[lo] > window_ms {
                lo += 1;
            }
            busiest = busiest.max(hi - lo + 1);
        }
        busiest
    }

    #[test]
    fn default_budgets_hold_in_every_rolling_window_for_the_2026_12_09_library() {
        // Full sync of 213 playlists / 29,454 playlist tracks / 7,904 liked songs is about
        // 865 Spotify requests; enrich is 737 ReccoBeats batches.
        let spotify = simulated_starts(RequestBudget::SPOTIFY, 865, |_| 0, None);
        assert_eq!(busiest_window(&spotify, 30_000), 60);
        assert_eq!(spotify[9], 0, "the first 10 requests start back to back");
        assert_eq!(spotify[10], 600, "then one request every 600 ms");
        assert_eq!(*spotify.last().expect("starts"), 855 * 600);

        let recco = simulated_starts(RequestBudget::RECCOBEATS, 737, |_| 0, None);
        assert!(busiest_window(&recco, 30_000) <= 120);

        // Stop-and-go callers (deterministic idle gaps of 0 to 45 s) regain the burst after a
        // quiet spell but still never exceed the budget.
        let bursty = simulated_starts(
            RequestBudget::SPOTIFY,
            5_000,
            |idx| {
                if idx % 97 == 0 {
                    (idx as u64 * 7_919) % 45_000
                } else {
                    0
                }
            },
            None,
        );
        assert!(busiest_window(&bursty, 30_000) <= 60);

        // After a 429 the burst is gone and the spacing doubles for the rest of the run.
        let slowed = simulated_starts(RequestBudget::SPOTIFY, 200, |_| 0, Some(40));
        assert_eq!(slowed[42] - slowed[41], 1_200);
        assert!(busiest_window(&slowed[41..], 30_000) <= 26);

        // A tiny override keeps the bound too.
        let tiny = simulated_starts(RequestBudget::SPOTIFY.with_max_requests(3), 50, |_| 0, None);
        assert!(busiest_window(&tiny, 30_000) <= 3);
    }

    #[test]
    fn a_run_larger_than_the_window_budget_paces_itself_inside_its_estimate() {
        // 61: one request more than the window budget. 315: the write requests of the
        // planned library reorganization (198 Liked Songs removals, 7 album saves, 100
        // renames, 10 adds). 600: a full day of the total daily cap in one run.
        let budget = RequestBudget::SPOTIFY;
        for requests in [61_usize, 315, 600] {
            let starts = simulated_starts(budget, requests, |_| 0, None);
            assert!(
                busiest_window(&starts, 30_000) <= 60,
                "{requests} requests: no rolling 30 s may hold more than the budget"
            );
            // The CLI prints `requests x interval` as the expected duration. The run takes
            // exactly that minus the 10 requests of the burst.
            let estimate_ms = budget.interval().as_millis() * requests as u128;
            let took_ms = *starts.last().expect("starts");
            assert_eq!(took_ms, (requests as u128 - 10) * 600);
            assert_eq!(estimate_ms - took_ms, 6_000);
        }
    }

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
