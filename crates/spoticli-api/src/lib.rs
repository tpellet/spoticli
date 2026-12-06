use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use spoticli_core::{AudioFeatures, ErrorCode, Result, SpotiError};

/// Verified 2026 Spotify Web API Development Mode protocol limits.
pub const PLAYLIST_ITEMS_READ_LIMIT: usize = 50;
pub const PLAYLIST_ITEMS_WRITE_LIMIT: usize = 100;
pub const LIBRARY_URIS_BATCH_LIMIT: usize = 40;
pub const CATALOG_SEARCH_DEV_LIMIT: usize = 10;
pub const RECCOBEATS_BATCH_LIMIT: usize = 40;

pub const DEFAULT_SCOPES: &[&str] = &[
    "playlist-read-private",
    "playlist-read-collaborative",
    "playlist-modify-private",
    "playlist-modify-public",
    "user-library-read",
    "user-library-modify",
    "user-read-playback-state",
    "user-modify-playback-state",
    "user-read-recently-played",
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

    pub fn authorization_url(&self, client_id: &str, state: &str, scopes: &[&str]) -> String {
        let scope_joined = scopes.join("%20");
        let encoded_redirect = url_encode(&self.redirect_uri);
        format!(
            "https://accounts.spotify.com/authorize?response_type=code&client_id={client_id}&redirect_uri={encoded_redirect}&code_challenge_method=S256&code_challenge={}&state={state}&scope={scope_joined}",
            self.challenge
        )
    }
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

#[derive(Debug, Clone)]
pub struct SpotifyClient {
    http: reqwest::Client,
    base_url: String,
    access_token: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreatePlaylistResponse {
    pub id: String,
    pub uri: String,
    pub snapshot_id: Option<String>,
}

impl SpotifyClient {
    pub fn new(access_token: impl Into<String>) -> Result<Self> {
        Self::with_base_url("https://api.spotify.com/v1", access_token)
    }

    pub fn with_base_url(
        base_url: impl Into<String>,
        access_token: impl Into<String>,
    ) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|err| {
                SpotiError::new(
                    ErrorCode::ENetwork,
                    format!("http client build failed: {err}"),
                )
            })?;
        Ok(Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            access_token: access_token.into(),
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
        let resp = self
            .http
            .post(url)
            .bearer_auth(&self.access_token)
            .json(&serde_json::json!({
                "name": name,
                "description": description,
                "public": public,
            }))
            .send()
            .await
            .map_err(|err| {
                SpotiError::new(ErrorCode::ENetwork, format!("request failed: {err}"))
            })?;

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
                .http
                .put(url)
                .bearer_auth(&self.access_token)
                .send()
                .await
                .map_err(|err| {
                    SpotiError::new(ErrorCode::ENetwork, format!("library save failed: {err}"))
                })?;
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
                .http
                .delete(url)
                .bearer_auth(&self.access_token)
                .send()
                .await
                .map_err(|err| {
                    SpotiError::new(ErrorCode::ENetwork, format!("library remove failed: {err}"))
                })?;
            Self::ensure_success(resp).await?;
            calls += 1;
        }
        Ok(calls)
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

    async fn map_http_error(resp: reqwest::Response) -> SpotiError {
        let status = resp.status().as_u16();
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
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

#[derive(Debug, Clone)]
pub struct ReccoBeatsClient {
    http: reqwest::Client,
    base_url: String,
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
    pub fn new() -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|err| {
                SpotiError::new(
                    ErrorCode::ENetwork,
                    format!("http client build failed: {err}"),
                )
            })?;
        Ok(Self {
            http,
            base_url: "https://api.reccobeats.com/v1".to_owned(),
        })
    }

    pub async fn fetch_audio_features(
        &self,
        spotify_track_ids: &[String],
    ) -> Result<Vec<(String, AudioFeatures)>> {
        let mut results = Vec::new();
        for chunk in spotify_track_ids.chunks(RECCOBEATS_BATCH_LIMIT) {
            let ids_param = chunk.join(",");
            let url = format!("{}/audio-features?ids={ids_param}", self.base_url);
            let resp = self.http.get(url).send().await.map_err(|err| {
                SpotiError::new(
                    ErrorCode::ENetwork,
                    format!("reccobeats request failed: {err}"),
                )
            })?;
            if !resp.status().is_success() {
                continue;
            }
            let payload: ReccoFeaturesBatch = resp.json().await.map_err(|err| {
                SpotiError::new(
                    ErrorCode::EInternal,
                    format!("reccobeats decode failed: {err}"),
                )
            })?;
            for item in payload.content {
                if let Some(href) = item.href
                    && let Some(tid) = href.rsplit('/').next()
                {
                    results.push((
                        tid.to_owned(),
                        AudioFeatures {
                            tempo: item.tempo,
                            energy: item.energy,
                            valence: item.valence,
                            danceability: item.danceability,
                            acousticness: item.acousticness,
                            instrumentalness: item.instrumentalness,
                        },
                    ));
                }
            }
        }
        Ok(results)
    }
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
