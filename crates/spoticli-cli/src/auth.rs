//! OAuth 2.0 PKCE login, token storage and refresh for commands that call Spotify.
//!
//! Tokens live in a JSON file readable only by the owner (mode `0600`). No client secret is
//! used or stored. `SPOTIFY_ACCESS_TOKEN` overrides the file for scripted runs and tests.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use spoticli_api::{
    AccountsClient, DEFAULT_SCOPES, PkceChallenge, RateBlockHook, RetryPolicy,
    SPOTIFY_ACCOUNTS_BASE_URL, SPOTIFY_API_BASE_URL, SpotifyClient, TOKEN_REFRESH_MARGIN_SECS,
    TokenRefresher, TokenResponse, random_oauth_state,
};
use spoticli_core::{ErrorCode, Result, SpotiError};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

pub const DEFAULT_REDIRECT_URI: &str = "http://127.0.0.1:8888/callback";
const MAX_REQUEST_HEAD_BYTES: usize = 16 * 1024;
static SAVE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredAuth {
    pub client_id: String,
    pub redirect_uri: String,
    pub access_token: String,
    pub refresh_token: String,
    /// Unix seconds when `access_token` expires.
    pub expires_at: u64,
    pub scope: String,
    pub user_id: String,
    pub display_name: Option<String>,
}

impl StoredAuth {
    fn apply_token(&mut self, token: TokenResponse) {
        self.access_token = token.access_token;
        self.expires_at = now_secs() + token.expires_in;
        if let Some(refresh) = token.refresh_token {
            self.refresh_token = refresh;
        }
        if let Some(scope) = token.scope {
            self.scope = scope;
        }
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub fn api_base_url() -> String {
    std::env::var("SPOTIFY_API_BASE_URL").unwrap_or_else(|_| SPOTIFY_API_BASE_URL.to_owned())
}

pub fn accounts_base_url() -> String {
    std::env::var("SPOTIFY_ACCOUNTS_BASE_URL")
        .unwrap_or_else(|_| SPOTIFY_ACCOUNTS_BASE_URL.to_owned())
}

pub fn load(path: &Path) -> Result<Option<StoredAuth>> {
    match std::fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str(&raw).map(Some).map_err(|err| {
            SpotiError::new(
                ErrorCode::EAuth,
                format!("auth file `{}` is unreadable: {err}", path.display()),
            )
            .with_fix("spoticli auth login")
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(SpotiError::new(
            ErrorCode::EInternal,
            format!("cannot read auth file `{}`: {err}", path.display()),
        )),
    }
}

/// Writes the auth file atomically with owner-only permissions.
pub fn save(path: &Path, auth: &StoredAuth) -> Result<()> {
    let io_err = |err: std::io::Error| {
        SpotiError::new(
            ErrorCode::EInternal,
            format!("cannot write auth file `{}`: {err}", path.display()),
        )
    };
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(io_err)?;
    }
    let seq = SAVE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = PathBuf::from(format!(
        "{}.tmp.{}.{seq}",
        path.display(),
        std::process::id()
    ));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp).map_err(io_err)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(io_err)?;
    }
    let body = serde_json::to_vec_pretty(auth).map_err(|err| {
        SpotiError::new(
            ErrorCode::EInternal,
            format!("auth serialize failed: {err}"),
        )
    })?;
    file.write_all(&body).map_err(io_err)?;
    file.sync_all().map_err(io_err)?;
    std::fs::rename(&tmp, path).map_err(io_err)
}

/// An authenticated Spotify client plus the current user's ID when already known.
/// `None` means callers that need it ask `GET /me` (env-token sessions without
/// `SPOTIFY_USER_ID`).
pub struct LiveSession {
    pub client: SpotifyClient,
    pub user_id: Option<String>,
}

/// Builds a live session, refreshing the stored access token when it is about to expire.
pub fn live_session(auth_path: &Path, retry: RetryPolicy) -> Result<LiveSession> {
    if let Ok(token) = std::env::var("SPOTIFY_ACCESS_TOKEN") {
        let client = SpotifyClient::with_base_url(api_base_url(), token)?.with_retry_policy(retry);
        let user_id = std::env::var("SPOTIFY_USER_ID")
            .ok()
            .filter(|id| !id.is_empty());
        return Ok(LiveSession { client, user_id });
    }

    let Some(mut auth) = load(auth_path)? else {
        return Err(
            SpotiError::new(ErrorCode::EAuth, "not logged in to Spotify")
                .with_fix("spoticli auth login --client-id <your app's client id>"),
        );
    };
    if auth.expires_at <= now_secs() + TOKEN_REFRESH_MARGIN_SECS {
        let accounts = AccountsClient::new(accounts_base_url())?;
        let token = super::block_on_async(accounts.refresh(&auth.client_id, &auth.refresh_token))??;
        auth.apply_token(token);
        save(auth_path, &auth)?;
    }
    let refresh_path = auth_path.to_path_buf();
    let refresher: TokenRefresher = Arc::new(move || {
        let path = refresh_path.clone();
        Box::pin(async move {
            let mut stored = load(&path)?.ok_or_else(|| {
                SpotiError::new(ErrorCode::EAuth, "not logged in to Spotify")
                    .with_fix("spoticli auth login --client-id <your app's client id>")
            })?;
            let accounts = AccountsClient::new(accounts_base_url())?;
            let token = accounts
                .refresh(&stored.client_id, &stored.refresh_token)
                .await?;
            stored.apply_token(token);
            save(&path, &stored)?;
            Ok(stored.access_token)
        })
    });
    let client = SpotifyClient::with_base_url(api_base_url(), auth.access_token.clone())?
        .with_retry_policy(retry)
        .with_token_refresher(refresher);
    Ok(LiveSession {
        client,
        user_id: Some(auth.user_id),
    })
}

pub struct LoginOptions {
    pub client_id: String,
    pub redirect_uri: String,
    pub open_browser: bool,
    pub timeout: Duration,
    /// Records a 429 block from the `GET /me` call that ends the login.
    pub on_rate_block: Option<RateBlockHook>,
}

/// Runs the interactive PKCE login: prints the authorize URL, waits for the redirect on the
/// loopback listener or for a pasted redirect URL on stdin, exchanges the code, reads `/me`,
/// and stores the tokens.
pub async fn login(auth_path: &Path, opts: &LoginOptions) -> Result<StoredAuth> {
    let pkce = PkceChallenge::generate(&opts.redirect_uri)?;
    let state = random_oauth_state()?;
    let accounts_base = accounts_base_url();
    let url = pkce.authorization_url(&accounts_base, &opts.client_id, &state, DEFAULT_SCOPES);
    let (bind_addr, callback_path) = loopback_listener_target(&opts.redirect_uri)?;

    let listener = match TcpListener::bind(&bind_addr).await {
        Ok(listener) => Some(listener),
        Err(err) => {
            eprintln!(
                "spoticli: cannot listen on {bind_addr} ({err}); paste the redirect URL instead."
            );
            None
        }
    };

    eprintln!(
        "spoticli: open this URL and approve access:\n\n{url}\n\n\
         Waiting for Spotify to redirect to {redirect} (timeout {secs}s).\n\
         If the browser runs on another machine, approve there, copy the URL it lands on\n\
         (it starts with {redirect}?code=), paste it here and press Enter.",
        redirect = opts.redirect_uri,
        secs = opts.timeout.as_secs(),
    );
    if opts.open_browser {
        open_in_browser(&url);
    }

    let query = tokio::time::timeout(opts.timeout, wait_for_redirect(listener, &callback_path))
        .await
        .map_err(|_| {
            SpotiError::new(
                ErrorCode::EAuth,
                "timed out waiting for the Spotify redirect",
            )
            .with_fix("spoticli auth login")
        })??;

    let params = parse_query(&query);
    if let Some(error) = params.get("error") {
        return Err(SpotiError::new(
            ErrorCode::EAuth,
            format!("Spotify authorization failed: {error}"),
        ));
    }
    if params.get("state").map(String::as_str) != Some(state.as_str()) {
        return Err(SpotiError::new(
            ErrorCode::EAuth,
            "OAuth state mismatch: the redirect does not belong to this login attempt",
        )
        .with_fix("spoticli auth login"));
    }
    let code = params
        .get("code")
        .filter(|c| !c.is_empty())
        .ok_or_else(|| {
            SpotiError::new(ErrorCode::EAuth, "redirect URL has no authorization code")
        })?;

    let accounts = AccountsClient::new(&accounts_base)?;
    let token = accounts.exchange_code(&opts.client_id, code, &pkce).await?;
    let refresh_token = token
        .refresh_token
        .clone()
        .ok_or_else(|| SpotiError::new(ErrorCode::EAuth, "Spotify returned no refresh token"))?;
    let mut client = SpotifyClient::with_base_url(api_base_url(), token.access_token.clone())?;
    if let Some(hook) = &opts.on_rate_block {
        client = client.with_rate_block_hook(Arc::clone(hook));
    }
    let me = client.current_user().await?;

    let auth = StoredAuth {
        client_id: opts.client_id.clone(),
        redirect_uri: opts.redirect_uri.clone(),
        access_token: token.access_token,
        refresh_token,
        expires_at: now_secs() + token.expires_in,
        scope: token.scope.unwrap_or_default(),
        user_id: me.id,
        display_name: me.display_name,
    };
    save(auth_path, &auth)?;
    Ok(auth)
}

/// Splits `http://127.0.0.1:8888/callback` into the bind address and the callback path.
fn loopback_listener_target(redirect_uri: &str) -> Result<(String, String)> {
    let bad = || {
        SpotiError::new(
            ErrorCode::EBadArg,
            format!(
                "redirect URI `{redirect_uri}` must look like http://127.0.0.1:<port>/<path> for the local listener"
            ),
        )
        .with_fix(DEFAULT_REDIRECT_URI)
    };
    let rest = redirect_uri.strip_prefix("http://").ok_or_else(bad)?;
    let (authority, path) = rest.split_once('/').ok_or_else(bad)?;
    let (host, port) = authority.rsplit_once(':').ok_or_else(bad)?;
    if !matches!(host, "127.0.0.1" | "[::1]") || port.parse::<u16>().is_err() {
        return Err(bad());
    }
    Ok((authority.to_owned(), format!("/{path}")))
}

async fn accept_next(listener: Option<&TcpListener>) -> std::io::Result<TcpStream> {
    match listener {
        Some(listener) => listener.accept().await.map(|(stream, _)| stream),
        None => std::future::pending().await,
    }
}

/// Returns the redirect query string from whichever arrives first: the browser hitting the
/// loopback listener, or a redirect URL pasted on stdin.
async fn wait_for_redirect(listener: Option<TcpListener>, callback_path: &str) -> Result<String> {
    let mut stdin_lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdin_open = true;
    loop {
        tokio::select! {
            accepted = accept_next(listener.as_ref()) => {
                let mut stream = accepted.map_err(|err| {
                    SpotiError::new(ErrorCode::ENetwork, format!("callback accept failed: {err}"))
                })?;
                if let Some(query) = answer_callback(&mut stream, callback_path).await {
                    return Ok(query);
                }
            }
            line = stdin_lines.next_line(), if stdin_open => {
                if let Ok(Some(line)) = line {
                    if let Some(query) = query_from_pasted(&line) {
                        return Ok(query);
                    }
                    if !line.trim().is_empty() {
                        eprintln!("spoticli: that is not the redirect URL (it must contain ?code= or ?error=)");
                    }
                } else {
                    stdin_open = false;
                    if listener.is_none() {
                        return Err(SpotiError::new(
                            ErrorCode::EAuth,
                            "no loopback listener and stdin is closed: nothing can deliver the redirect",
                        ));
                    }
                }
            }
        }
    }
}

/// Reads one HTTP request; answers the browser and returns the query when it is the callback.
async fn answer_callback(stream: &mut TcpStream, callback_path: &str) -> Option<String> {
    let mut head = Vec::new();
    let mut chunk = [0u8; 2048];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < MAX_REQUEST_HEAD_BYTES {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        head.extend_from_slice(&chunk[..n]);
    }
    let head = String::from_utf8_lossy(&head);
    let target = head.lines().next()?.split_whitespace().nth(1)?.to_owned();
    let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
    let params = parse_query(query);
    let is_callback =
        path == callback_path && (params.contains_key("code") || params.contains_key("error"));

    let (status, body) = if is_callback {
        (
            "200 OK",
            "<!doctype html><title>spoticli</title><p>spoticli received the Spotify authorization. You can close this tab.</p>",
        )
    } else {
        ("404 Not Found", "not found")
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
    is_callback.then(|| query.to_owned())
}

fn query_from_pasted(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let query = trimmed.split_once('?').map_or(trimmed, |(_, q)| q);
    let query = query.split('#').next().unwrap_or_default();
    let params = parse_query(query);
    (params.contains_key("code") || params.contains_key("error")).then(|| query.to_owned())
}

fn parse_query(query: &str) -> BTreeMap<String, String> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (percent_decode(k), percent_decode(v)))
        .collect()
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = raw.get(i + 1..i + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Opens the URL in the local browser unless this is an SSH session (no local display).
fn open_in_browser(url: &str) {
    if std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some() {
        return;
    }
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(opener)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}
