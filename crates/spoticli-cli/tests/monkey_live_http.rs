#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use spoticli_core::AudioFeatures;
use spoticli_store::Store;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Debug, Clone)]
struct HttpRequest {
    method: String,
    target: String,
    authorization: Option<String>,
    body: String,
}

#[derive(Debug, Clone)]
struct MockResponse {
    status: u16,
    reason: &'static str,
    headers: Vec<(&'static str, String)>,
    body: String,
}

impl MockResponse {
    fn json(status: u16, reason: &'static str, payload: &Value) -> Self {
        Self {
            status,
            reason,
            headers: Vec::new(),
            body: payload.to_string(),
        }
    }

    fn ok(payload: &Value) -> Self {
        Self::json(200, "OK", payload)
    }

    fn with_header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }
}

#[derive(Debug)]
enum MockReply {
    Response(MockResponse),
    DropConnection,
}

#[derive(Debug, Clone)]
struct MockPlaylist {
    id: String,
    name: String,
    description: String,
    owner_id: String,
    snapshot_id: String,
    fixed_entries: Option<Vec<Value>>,
    uris: Vec<String>,
    restricted: bool,
    followed: bool,
}

impl MockPlaylist {
    fn fixed(
        id: &str,
        name: &str,
        description: &str,
        owner_id: &str,
        snapshot_id: &str,
        entries: Vec<Value>,
        restricted: bool,
    ) -> Self {
        let uris = entries.iter().filter_map(entry_uri).collect();
        Self {
            id: id.to_owned(),
            name: name.to_owned(),
            description: description.to_owned(),
            owner_id: owner_id.to_owned(),
            snapshot_id: snapshot_id.to_owned(),
            fixed_entries: Some(entries),
            uris,
            restricted,
            followed: true,
        }
    }

    fn generic(
        id: &str,
        name: &str,
        description: &str,
        owner_id: &str,
        snapshot_id: &str,
        uris: Vec<String>,
    ) -> Self {
        Self {
            id: id.to_owned(),
            name: name.to_owned(),
            description: description.to_owned(),
            owner_id: owner_id.to_owned(),
            snapshot_id: snapshot_id.to_owned(),
            fixed_entries: None,
            uris,
            restricted: false,
            followed: true,
        }
    }

    fn entries(&self) -> Vec<Value> {
        self.fixed_entries.clone().unwrap_or_else(|| {
            self.uris
                .iter()
                .map(|uri| track_entry_from_uri(uri))
                .collect()
        })
    }
}

#[derive(Debug)]
struct MockState {
    playlists: BTreeMap<String, MockPlaylist>,
    next_playlist_id: usize,
    next_snapshot_id: usize,
    retry_once_offset: Option<usize>,
    append_500_once: bool,
    drop_create_once: bool,
    /// Artist ID -> genres served by `GET /artists?ids=`; other IDs come back as `null`.
    artist_genres: BTreeMap<String, Vec<String>>,
    /// Track ID -> (tempo, energy, valence) served by the `ReccoBeats` route.
    features: BTreeMap<String, (f64, f64, f64)>,
    /// Liked Songs served by `GET /me/tracks` (newest first, like Spotify).
    liked_tracks: Vec<Value>,
    /// Optional mid-run 401 trigger for `GET /artists?ids=`:
    /// `(allowed_stale_calls, stale_bearer, fresh_bearer)`.
    /// Calls `<= allowed_stale_calls` succeed with `stale_bearer`; later calls return 401
    /// unless the request carries `fresh_bearer`.
    artist_token_rollover: Option<(usize, String, String)>,
    artist_gets_seen: usize,
    requests: Vec<HttpRequest>,
}

impl MockState {
    fn with_playlists(playlists: Vec<MockPlaylist>) -> Self {
        Self {
            playlists: playlists
                .into_iter()
                .map(|playlist| (playlist.id.clone(), playlist))
                .collect(),
            next_playlist_id: 0,
            next_snapshot_id: 0,
            retry_once_offset: None,
            append_500_once: false,
            drop_create_once: false,
            artist_genres: BTreeMap::new(),
            features: BTreeMap::new(),
            liked_tracks: Vec::new(),
            artist_token_rollover: None,
            artist_gets_seen: 0,
            requests: Vec::new(),
        }
    }

    fn count_requests(&self, method: &str, path_prefix: &str) -> usize {
        self.requests
            .iter()
            .filter(|r| r.method == method && r.target.starts_with(path_prefix))
            .count()
    }

    fn bump_snapshot(&mut self) -> String {
        self.next_snapshot_id += 1;
        format!("server_snap_{:04}", self.next_snapshot_id)
    }
}

struct MockServer {
    base_url: String,
    state: Arc<Mutex<MockState>>,
    _task: tokio::task::JoinHandle<()>,
}

async fn spawn_mock_server(state: MockState) -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let address = listener.local_addr().expect("read listener address");
    let shared = Arc::new(Mutex::new(state));
    let task_state = Arc::clone(&shared);

    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _peer)) = listener.accept().await else {
                break;
            };
            let Some(request) = read_http_request(&mut stream).await else {
                continue;
            };
            match handle_request(&task_state, &request) {
                MockReply::Response(response) => write_http_response(&mut stream, response).await,
                MockReply::DropConnection => {}
            }
        }
    });

    MockServer {
        base_url: format!("http://{address}/v1"),
        state: shared,
        _task: task,
    }
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn read_http_request(stream: &mut TcpStream) -> Option<HttpRequest> {
    let mut bytes = Vec::with_capacity(4096);
    let mut chunk = [0_u8; 4096];
    let header_end;

    loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        bytes.extend_from_slice(&chunk[..read]);
        if let Some(position) = find_subsequence(&bytes, b"\r\n\r\n") {
            header_end = position + 4;
            break;
        }
    }

    let headers = String::from_utf8_lossy(&bytes[..header_end]);
    let mut lines = headers.split("\r\n");
    let request_line = lines.next()?;
    let mut request_parts = request_line.split_whitespace();
    let method = request_parts.next()?.to_owned();
    let target = request_parts.next()?.to_owned();
    let mut content_length = 0_usize;
    let mut authorization = None;

    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            } else if name.eq_ignore_ascii_case("authorization") {
                authorization = Some(value.trim().to_owned());
            }
        }
    }

    while bytes.len() < header_end + content_length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
    }

    let body_end = (header_end + content_length).min(bytes.len());
    Some(HttpRequest {
        method,
        target,
        authorization,
        body: String::from_utf8_lossy(&bytes[header_end..body_end]).into_owned(),
    })
}

async fn write_http_response(stream: &mut TcpStream, response: MockResponse) {
    let mut raw = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        response.status,
        response.reason,
        response.body.len()
    );
    for (name, value) in response.headers {
        let _ = writeln!(raw, "{name}: {value}");
    }
    raw.push_str("\r\n");
    raw.push_str(&response.body);
    let _ = stream.write_all(raw.as_bytes()).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

fn handle_request(shared: &Arc<Mutex<MockState>>, request: &HttpRequest) -> MockReply {
    let mut state = shared.lock().expect("lock mock server state");
    state.requests.push(request.clone());

    let (raw_path, query) = request
        .target
        .split_once('?')
        .map_or((request.target.as_str(), ""), |(path, query)| (path, query));
    let path = raw_path.strip_prefix("/v1").unwrap_or(raw_path);

    match (request.method.as_str(), path) {
        ("GET", "/me/playlists") => list_playlists(&state, query),
        ("GET", "/me/tracks") => fetch_liked_tracks(&state, query),
        ("POST", "/me/playlists") => create_playlist(&mut state, request),
        ("PUT" | "DELETE", "/me/library") => {
            update_library_state(&mut state, request.method == "PUT", query);
            MockReply::Response(MockResponse::ok(&json!({})))
        }
        ("GET", "/me") => MockReply::Response(MockResponse::ok(&json!({
            "id": "me",
            "display_name": "Monkey Listener"
        }))),
        ("POST", "/accounts/api/token") => token_endpoint(&request.body),
        ("GET", "/recco/audio-features") => recco_features(&state, query),
        ("GET", "/artists") => fetch_artists(&mut state, query, request),
        ("GET", path) if path.starts_with("/playlists/") && path.ends_with("/items") => {
            fetch_playlist_items(&mut state, path, query)
        }
        ("GET", path) if path.starts_with("/playlists/") && query == "fields=snapshot_id" => {
            match state.playlists.get(path.trim_start_matches("/playlists/")) {
                Some(pl) => {
                    MockReply::Response(MockResponse::ok(&json!({"snapshot_id":pl.snapshot_id})))
                }
                None => not_found("playlist not found"),
            }
        }
        ("POST", path) if path.starts_with("/playlists/") && path.ends_with("/items") => {
            append_playlist_items(&mut state, path, request)
        }
        ("DELETE", path) if path.starts_with("/playlists/") && path.ends_with("/items") => {
            delete_playlist_items(&mut state, path, request)
        }
        ("PUT", path) if path.starts_with("/playlists/") && path.ends_with("/items") => {
            move_playlist_items(&mut state, path, request)
        }
        ("PUT", path) if path.starts_with("/playlists/") => {
            update_playlist(&mut state, path, request)
        }
        _ => MockReply::Response(MockResponse::json(
            404,
            "Not Found",
            &json!({"error": format!("unexpected route {} {}", request.method, request.target)}),
        )),
    }
}

fn list_playlists(state: &MockState, query: &str) -> MockReply {
    let offset = query_value(query, "offset").unwrap_or(0);
    let limit = query_value(query, "limit").unwrap_or(50).max(1);
    let all: Vec<Value> = state
        .playlists
        .values()
        .filter(|playlist| playlist.followed)
        .map(|playlist| {
            json!({
                "id": playlist.id,
                "name": playlist.name,
                "description": playlist.description,
                "owner": {"id": playlist.owner_id},
                "collaborative": false,
                "public": false,
                "snapshot_id": playlist.snapshot_id,
                "items": {"total": playlist.entries().len()}
            })
        })
        .collect();
    let end = (offset + limit).min(all.len());
    let items = if offset < all.len() {
        all[offset..end].to_vec()
    } else {
        Vec::new()
    };
    let next = (end < all.len())
        .then(|| format!("http://127.0.0.1/mock/v1/me/playlists?limit={limit}&offset={end}"));
    MockReply::Response(MockResponse::ok(&json!({
        "total": all.len(),
        "next": next,
        "items": items
    })))
}

fn fetch_liked_tracks(state: &MockState, query: &str) -> MockReply {
    let offset = query_value(query, "offset").unwrap_or(0);
    let limit = query_value(query, "limit").unwrap_or(50).max(1);
    let total = state.liked_tracks.len();
    let end = (offset + limit).min(total);
    let items = if offset < total {
        state.liked_tracks[offset..end].to_vec()
    } else {
        Vec::new()
    };
    let next = (end < total)
        .then(|| format!("http://127.0.0.1/mock/v1/me/tracks?limit={limit}&offset={end}"));
    MockReply::Response(MockResponse::ok(&json!({
        "total": total,
        "next": next,
        "items": items
    })))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn fetch_artists(state: &mut MockState, query: &str, request: &HttpRequest) -> MockReply {
    state.artist_gets_seen += 1;
    if let Some((allowed_stale, stale, fresh)) = &state.artist_token_rollover {
        let presented = request
            .authorization
            .as_deref()
            .and_then(|value| value.strip_prefix("Bearer "));
        let expected = if state.artist_gets_seen > *allowed_stale {
            fresh.as_str()
        } else {
            stale.as_str()
        };
        let authorized =
            presented.is_some_and(|val| constant_time_eq(val.as_bytes(), expected.as_bytes()));
        if !authorized {
            return MockReply::Response(MockResponse::json(
                401,
                "Unauthorized",
                &json!({"error": {"status": 401, "message": "The access token expired"}}),
            ));
        }
    }

    let ids: Vec<&str> = query_value_string(query, "ids")
        .unwrap_or_default()
        .split(',')
        .filter(|id| !id.is_empty())
        .collect();
    if ids.is_empty() || ids.len() > 50 {
        return MockReply::Response(MockResponse::json(
            400,
            "Bad Request",
            &json!({"error": {"status": 400, "message": "ids: 1 to 50 required"}}),
        ));
    }
    // Like Spotify: one entry per requested ID, `null` for an ID the catalog does not know.
    let artists: Vec<Value> = ids
        .into_iter()
        .map(|artist_id| match state.artist_genres.get(artist_id) {
            Some(genres) => json!({
                "id": artist_id,
                "name": format!("Name of {artist_id}"),
                "genres": genres
            }),
            None => Value::Null,
        })
        .collect();
    MockReply::Response(MockResponse::ok(&json!({ "artists": artists })))
}

fn create_playlist(state: &mut MockState, request: &HttpRequest) -> MockReply {
    let body: Value = serde_json::from_str(&request.body).unwrap_or(Value::Null);
    let name = body["name"].as_str().unwrap_or_default().to_owned();
    let description = body["description"].as_str().unwrap_or_default().to_owned();
    state.next_playlist_id += 1;
    let id = format!("created_playlist_{:04}", state.next_playlist_id);
    let snapshot_id = state.bump_snapshot();
    state.playlists.insert(
        id.clone(),
        MockPlaylist::generic(&id, &name, &description, "me", &snapshot_id, Vec::new()),
    );

    if state.drop_create_once {
        state.drop_create_once = false;
        return MockReply::DropConnection;
    }

    MockReply::Response(MockResponse::ok(&json!({
        "id": id,
        "uri": format!("spotify:playlist:{id}"),
        "snapshot_id": snapshot_id
    })))
}

fn fetch_playlist_items(state: &mut MockState, path: &str, query: &str) -> MockReply {
    let Some(playlist_id) = playlist_id_from_items_path(path) else {
        return not_found("malformed playlist item path");
    };
    let offset = query_value(query, "offset").unwrap_or(0);

    if state.retry_once_offset == Some(offset) {
        state.retry_once_offset = None;
        return MockReply::Response(
            MockResponse::json(429, "Too Many Requests", &json!({"error": "rate_limited"}))
                .with_header("Retry-After", "1"),
        );
    }

    let Some(playlist) = state.playlists.get(playlist_id) else {
        return not_found("playlist not found");
    };
    if playlist.restricted {
        return MockReply::Response(MockResponse::json(
            403,
            "Forbidden",
            &json!({"error": {"status": 403, "message": "restricted in Development Mode"}}),
        ));
    }

    let entries = playlist.entries();
    let end = (offset + 100).min(entries.len());
    let page_items = if offset < entries.len() {
        entries[offset..end].to_vec()
    } else {
        Vec::new()
    };
    let next = (end < entries.len()).then(|| {
        format!("http://127.0.0.1/mock/v1/playlists/{playlist_id}/items?limit=100&offset={end}")
    });
    MockReply::Response(MockResponse::ok(&json!({
        "total": entries.len(),
        "next": next,
        "items": page_items
    })))
}

fn append_playlist_items(state: &mut MockState, path: &str, request: &HttpRequest) -> MockReply {
    let Some(playlist_id) = playlist_id_from_items_path(path) else {
        return not_found("malformed playlist item path");
    };
    let body: Value = serde_json::from_str(&request.body).unwrap_or(Value::Null);
    let uris: Vec<String> = body["uris"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let position = body["position"].as_u64().map(|value| value as usize);
    let should_fail = state.append_500_once;
    state.append_500_once = false;
    let next_snapshot = state.bump_snapshot();
    let Some(playlist) = state.playlists.get_mut(playlist_id) else {
        return not_found("playlist not found");
    };
    if let Some(pos) = position {
        let insert_at = pos.min(playlist.uris.len());
        for (offset, uri) in uris.iter().enumerate() {
            playlist.uris.insert(insert_at + offset, uri.clone());
        }
        if let Some(entries) = playlist.fixed_entries.as_mut() {
            let entry_pos = pos.min(entries.len());
            for (offset, uri) in uris.iter().enumerate() {
                entries.insert(entry_pos + offset, track_entry_from_uri(uri));
            }
        }
    } else {
        if let Some(entries) = playlist.fixed_entries.as_mut() {
            entries.extend(uris.iter().map(|uri| track_entry_from_uri(uri)));
        }
        playlist.uris.extend(uris);
    }
    playlist.snapshot_id.clone_from(&next_snapshot);

    if should_fail {
        MockReply::Response(MockResponse::json(
            500,
            "Internal Server Error",
            &json!({"error": "injected after mutation"}),
        ))
    } else {
        MockReply::Response(MockResponse::ok(&json!({
            "snapshot_id": next_snapshot
        })))
    }
}

fn delete_playlist_items(state: &mut MockState, path: &str, request: &HttpRequest) -> MockReply {
    let Some(playlist_id) = playlist_id_from_items_path(path) else {
        return not_found("malformed playlist item path");
    };
    let body: Value = serde_json::from_str(&request.body).unwrap_or(Value::Null);
    let delete_uris: Vec<String> = body["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["uri"].as_str())
        .map(str::to_owned)
        .collect();
    let Some(playlist) = state.playlists.get(playlist_id) else {
        return not_found("playlist not found");
    };
    if let Some(expected) = body["snapshot_id"].as_str()
        && expected != playlist.snapshot_id
    {
        return MockReply::Response(MockResponse::json(
            409,
            "Conflict",
            &json!({"error": "snapshot conflict"}),
        ));
    }

    let next_snapshot = state.bump_snapshot();
    let playlist = state
        .playlists
        .get_mut(playlist_id)
        .expect("playlist checked above");
    playlist
        .uris
        .retain(|uri| !delete_uris.iter().any(|target| target == uri));
    if let Some(entries) = playlist.fixed_entries.as_mut() {
        entries.retain(|entry| {
            entry_uri(entry).is_none_or(|uri| !delete_uris.iter().any(|target| target == &uri))
        });
    }
    playlist.snapshot_id.clone_from(&next_snapshot);
    MockReply::Response(MockResponse::ok(&json!({
        "snapshot_id": next_snapshot
    })))
}

fn update_playlist(state: &mut MockState, path: &str, request: &HttpRequest) -> MockReply {
    let Some(playlist_id) = path.strip_prefix("/playlists/") else {
        return not_found("malformed playlist path");
    };
    let body: Value = serde_json::from_str(&request.body).unwrap_or(Value::Null);
    let next_snapshot = state.bump_snapshot();
    let Some(playlist) = state.playlists.get_mut(playlist_id) else {
        return not_found("playlist not found");
    };
    if let Some(name) = body["name"].as_str() {
        name.clone_into(&mut playlist.name);
    }
    if let Some(description) = body["description"].as_str() {
        description.clone_into(&mut playlist.description);
    }
    playlist.snapshot_id = next_snapshot;
    MockReply::Response(MockResponse::ok(&json!({})))
}

fn move_playlist_items(state: &mut MockState, path: &str, request: &HttpRequest) -> MockReply {
    let Some(playlist_id) = playlist_id_from_items_path(path) else {
        return not_found("malformed playlist item path");
    };
    let body: Value = serde_json::from_str(&request.body).unwrap_or(Value::Null);
    let Some(range_start) = body["range_start"].as_u64().map(|value| value as usize) else {
        return bad_request("range_start missing");
    };
    let Some(insert_before) = body["insert_before"].as_u64().map(|value| value as usize) else {
        return bad_request("insert_before missing");
    };
    let Some(range_length) = body["range_length"].as_u64().map(|value| value as usize) else {
        return bad_request("range_length missing");
    };

    let Some(playlist) = state.playlists.get(playlist_id) else {
        return not_found("playlist not found");
    };
    if let Some(expected) = body["snapshot_id"].as_str()
        && expected != playlist.snapshot_id
    {
        return MockReply::Response(MockResponse::json(
            409,
            "Conflict",
            &json!({"error": "snapshot conflict"}),
        ));
    }
    if range_start
        .checked_add(range_length)
        .is_none_or(|end| end > playlist.uris.len())
        || insert_before > playlist.uris.len()
    {
        return bad_request("range move out of bounds");
    }

    let next_snapshot = state.bump_snapshot();
    let playlist = state
        .playlists
        .get_mut(playlist_id)
        .expect("playlist checked above");
    apply_range_move(&mut playlist.uris, range_start, insert_before, range_length);
    playlist.snapshot_id.clone_from(&next_snapshot);
    MockReply::Response(MockResponse::ok(&json!({
        "snapshot_id": next_snapshot
    })))
}

/// Accounts token endpoint: `good_code` logs in, refresh token `RT_one_91b2` rotates to
/// `RT_two_c4`; anything else is `invalid_grant`.
fn token_endpoint(form: &str) -> MockReply {
    let grant = query_value_string(form, "grant_type").unwrap_or_default();
    let payload = match grant {
        "authorization_code" if query_value_string(form, "code") == Some("good_code") => json!({
            "access_token": "AT_login_7f3c",
            "token_type": "Bearer",
            "expires_in": 3600,
            "refresh_token": "RT_one_91b2",
            "scope": "playlist-read-private user-library-read"
        }),
        "refresh_token" if query_value_string(form, "refresh_token") == Some("RT_one_91b2") => {
            json!({
                "access_token": "AT_fresh_55",
                "token_type": "Bearer",
                "expires_in": 3600,
                "refresh_token": "RT_two_c4",
                "scope": "playlist-read-private user-library-read"
            })
        }
        _ => {
            return MockReply::Response(MockResponse::json(
                400,
                "Bad Request",
                &json!({"error": "invalid_grant"}),
            ));
        }
    };
    MockReply::Response(MockResponse::ok(&payload))
}

fn recco_features(state: &MockState, query: &str) -> MockReply {
    let ids = query_value_string(query, "ids").unwrap_or_default();
    let content: Vec<Value> = ids
        .split(',')
        .filter_map(|id| {
            let (tempo, energy, valence) = state.features.get(id)?;
            Some(json!({
                "id": format!("recco-{id}"),
                "href": format!("https://open.spotify.com/track/{id}"),
                "tempo": tempo,
                "energy": energy,
                "valence": valence
            }))
        })
        .collect();
    MockReply::Response(MockResponse::ok(&json!({ "content": content })))
}

fn update_library_state(state: &mut MockState, save: bool, query: &str) {
    let Some(encoded) = query_value_string(query, "uris") else {
        return;
    };
    for encoded_uri in encoded.split(',') {
        if let Some(id) = encoded_uri
            .strip_prefix("spotify%3Aplaylist%3A")
            .or_else(|| encoded_uri.strip_prefix("spotify:playlist:"))
        {
            if let Some(playlist) = state.playlists.get_mut(id) {
                playlist.followed = save;
            }
            continue;
        }
        if let Some(track_id) = encoded_uri
            .strip_prefix("spotify%3Atrack%3A")
            .or_else(|| encoded_uri.strip_prefix("spotify:track:"))
        {
            let target_uri = format!("spotify:track:{track_id}");
            if save {
                let exists = state
                    .liked_tracks
                    .iter()
                    .any(|entry| entry_uri(entry).as_deref() == Some(target_uri.as_str()));
                if !exists {
                    let index = state.liked_tracks.len();
                    state
                        .liked_tracks
                        .insert(0, track_entry(track_id, index + 1));
                }
            } else {
                state
                    .liked_tracks
                    .retain(|entry| entry_uri(entry).as_deref() != Some(target_uri.as_str()));
            }
        }
    }
}

fn playlist_id_from_items_path(path: &str) -> Option<&str> {
    path.strip_prefix("/playlists/")?.strip_suffix("/items")
}

fn query_value(query: &str, key: &str) -> Option<usize> {
    query_value_string(query, key)?.parse().ok()
}

fn query_value_string<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == key).then_some(value)
    })
}

fn not_found(message: &str) -> MockReply {
    MockReply::Response(MockResponse::json(
        404,
        "Not Found",
        &json!({"error": message}),
    ))
}

fn bad_request(message: &str) -> MockReply {
    MockReply::Response(MockResponse::json(
        400,
        "Bad Request",
        &json!({"error": message}),
    ))
}

fn apply_range_move(
    items: &mut Vec<String>,
    range_start: usize,
    insert_before: usize,
    range_length: usize,
) {
    let extracted: Vec<String> = items
        .drain(range_start..range_start + range_length)
        .collect();
    let adjusted = if insert_before > range_start {
        insert_before - range_length
    } else {
        insert_before
    };
    for (offset, item) in extracted.into_iter().enumerate() {
        items.insert(adjusted + offset, item);
    }
}

fn entry_uri(entry: &Value) -> Option<String> {
    ["item", "track"].into_iter().find_map(|key| {
        entry[key]
            .as_object()
            .and_then(|item| item.get("uri"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    })
}

fn track_entry(id: &str, index: usize) -> Value {
    track_entry_by(id, index, &format!("artist_{index}"))
}

fn track_entry_by(id: &str, index: usize, artist_id: &str) -> Value {
    let uri = format!("spotify:track:{id}");
    json!({
        "added_at": format!("2026-01-{:02}T12:00:00Z", index % 28 + 1),
        "is_local": false,
        "item": {
            "type": "track",
            "id": id,
            "uri": uri,
            "name": format!("Track {id}"),
            "is_local": false,
            "is_playable": true,
            "artists": [{"id": artist_id, "name": format!("Artist {index}")}],
            "album": {"name": "Monkey Album", "release_date": "2024-06-15"},
            "external_ids": {"isrc": format!("USMONKEY{index:06}")}
        }
    })
}

fn track_entry_from_uri(uri: &str) -> Value {
    let id = uri.strip_prefix("spotify:track:").unwrap_or(uri);
    track_entry(id, 0)
}

fn track_entry_with_added_at(id: &str, index: usize, added_at: &str) -> Value {
    let mut entry = track_entry(id, index);
    entry["added_at"] = json!(added_at);
    entry
}

fn potpourri_entries() -> (Vec<Value>, Vec<String>) {
    let mut entries = vec![
        track_entry("pot_a", 0),
        track_entry("pot_b", 1),
        track_entry("pot_a", 2),
    ];
    let mut track_ids = vec!["pot_a".to_owned(), "pot_b".to_owned(), "pot_a".to_owned()];
    entries.push(json!({
        "added_at": "2020-01-01T00:00:00Z",
        "is_local": true,
        "item": {
            "type": "track",
            "id": null,
            "uri": "spotify:local:Burial:Untrue:Archangel:240",
            "name": "Archangel (Vinyl Rip)",
            "is_local": true,
            "artists": [{"name": "Burial"}],
            "album": {"name": "Untrue"}
        }
    }));
    entries.push(json!({
        "added_at": "2025-04-29T00:00:00Z",
        "is_local": false,
        "item": {
            "type": "episode",
            "id": "episode_42",
            "uri": "spotify:episode:episode_42",
            "name": "Episode 42",
            "release_date": "2025-04-29",
            "is_playable": true,
            "show": {"name": "Sound Cast", "publisher": "Wave Media"}
        }
    }));
    entries.push(json!({
        "added_at": "2016-05-01T00:00:00Z",
        "is_local": false,
        "item": null
    }));

    for index in 0..124 {
        let id = format!("pot_{index:03}");
        entries.push(track_entry(&id, index + 6));
        track_ids.push(id);
    }
    assert_eq!(entries.len(), 130);
    (entries, track_ids)
}

fn unique_test_db(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "spoticli_monkey_{label}_{}_{}.sqlite3",
        std::process::id(),
        nanos
    ))
}

struct CliResult {
    stdout: String,
    stderr: String,
    code: i32,
}

fn run_cli<I, S>(db: &Path, base_url: &str, args: I) -> CliResult
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = cli_command(db, base_url, &db.with_extension("auth.json"))
        .args(args)
        .env("SPOTIFY_ACCESS_TOKEN", "test_tok")
        .env("SPOTIFY_USER_ID", "me")
        .output()
        .expect("spawn compiled spoticli binary");
    cli_result(&output)
}

/// The binary pointed at the mock: Spotify API under `/v1`, accounts under `/v1/accounts`,
/// `ReccoBeats` under `/v1/recco`, and a per-test auth file (never the real one). The request
/// budgets are far above what these tests send; `tests/rate_limit.rs` covers pacing.
fn cli_command(db: &Path, base_url: &str, auth_file: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_spoticli"));
    cmd.arg("--db")
        .arg(db)
        .arg("--json")
        .env("SPOTIFY_API_BASE_URL", base_url)
        .env("SPOTIFY_ACCOUNTS_BASE_URL", format!("{base_url}/accounts"))
        .env("RECCOBEATS_BASE_URL", format!("{base_url}/recco"))
        .env("SPOTICLI_SPOTIFY_BUDGET", "100000")
        .env("SPOTICLI_RECCOBEATS_BUDGET", "100000")
        .env("SPOTICLI_AUTH_FILE", auth_file)
        .env_remove("SPOTIFY_ACCESS_TOKEN")
        .env_remove("SPOTIFY_USER_ID")
        .env_remove("SPOTIFY_CLIENT_ID");
    cmd
}

fn cli_result(output: &std::process::Output) -> CliResult {
    CliResult {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        code: output.status.code().unwrap_or(-1),
    }
}

/// Runs the binary with only the stored auth file as credentials.
fn run_cli_with_auth<I, S>(db: &Path, base_url: &str, auth_file: &Path, args: I) -> CliResult
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = cli_command(db, base_url, auth_file)
        .args(args)
        .output()
        .expect("spawn compiled spoticli binary");
    cli_result(&output)
}

/// The `{"error": ...}` object printed on stderr (the last top-level JSON value, after any
/// prompts).
fn error_of(result: &CliResult) -> Value {
    let text = result.stderr.trim();
    let start = text.rfind("\n{").map_or(0, |idx| idx + 1);
    serde_json::from_str::<Value>(&text[start..])
        .unwrap_or_else(|err| panic!("expected a JSON error on stderr ({err}):\n{text}"))["error"]
        .clone()
}

fn assert_success(result: &CliResult) {
    assert_eq!(
        result.code, 0,
        "spoticli failed with code {}\nstdout:\n{}\nstderr:\n{}",
        result.code, result.stdout, result.stderr
    );
}

fn parse_stdout(result: &CliResult) -> Value {
    serde_json::from_str(&result.stdout).unwrap_or_else(|error| {
        panic!(
            "expected JSON stdout ({error})\nstdout:\n{}\nstderr:\n{}",
            result.stdout, result.stderr
        )
    })
}

fn apply_plan(db: &Path, base_url: &str, plan_json: &Value) -> Value {
    let plan_id = plan_json["data"]["plan_id"]
        .as_str()
        .expect("compiled plan id");
    let digest = plan_json["data"]["digest"]
        .as_str()
        .expect("compiled plan digest");
    let applied = run_cli(db, base_url, ["plan", "apply", plan_id, "--expect", digest]);
    assert_success(&applied);
    let body = parse_stdout(&applied);
    assert_eq!(body["data"]["status"], "completed");
    body
}

fn add_shared_tag(db: &Path, track_ids: &[String]) {
    let store = Store::open(db).expect("open synced store for enrichment");
    for track_id in track_ids {
        store
            .add_tags(track_id, &["monkey-http"])
            .expect("add shared clustering tag");
    }
}

fn add_arc_features(db: &Path, track_ids: &[String]) {
    let store = Store::open(db).expect("open synced store for arc enrichment");
    let energies = [0.92, 0.12, 0.80, 0.24, 0.70, 0.36, 0.58, 0.46];
    for (index, track_id) in track_ids.iter().enumerate() {
        let energy = energies[index];
        store
            .upsert_features(
                track_id,
                &AudioFeatures {
                    tempo: Some(80.0 + index as f64 * 9.0),
                    energy: Some(energy),
                    valence: Some(energy),
                    danceability: Some(energy),
                    acousticness: Some(1.0 - energy),
                    instrumentalness: Some(0.1),
                },
            )
            .expect("add arc features");
    }
}

fn plan_uris(plan: &Value) -> Vec<String> {
    plan["data"]["steps"]
        .as_array()
        .expect("plan steps")
        .iter()
        .filter(|step| step["op"] == "add_items_and_verify")
        .flat_map(|step| step["uris"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_sync_delta_restricted_retry_and_split_resume_are_wire_exact() {
    let (potpourri, track_ids) = potpourri_entries();
    let state = MockState::with_playlists(vec![
        MockPlaylist::fixed(
            "potpourri_live_001",
            "Potpourri Live",
            "130 mixed entries",
            "me",
            "pot_snap_1",
            potpourri,
            false,
        ),
        MockPlaylist::generic(
            "empty_live_002",
            "Empty Live",
            "",
            "me",
            "empty_snap_1",
            Vec::new(),
        ),
        MockPlaylist::fixed(
            "editorial_live_003",
            "Editorial Live",
            "restricted",
            "spotify",
            "editorial_snap_1",
            vec![track_entry("editorial_1", 0)],
            true,
        ),
    ]);
    let server = spawn_mock_server(state).await;
    server.state.lock().expect("lock state").retry_once_offset = Some(100);
    let db = unique_test_db("sync_split");

    let started = Instant::now();
    let first_sync = run_cli(&db, &server.base_url, ["sync"]);
    let elapsed = started.elapsed();
    assert_success(&first_sync);
    assert!(
        elapsed >= Duration::from_millis(900),
        "Retry-After: 1 must delay the real subprocess sync, elapsed={elapsed:?}"
    );
    let first_json = parse_stdout(&first_sync);
    assert_eq!(first_json["data"]["playlists_hydrated"], 2);
    assert_eq!(first_json["data"]["playlists_restricted"], 1);
    assert_eq!(first_json["data"]["playlists_unchanged_skipped"], 0);
    assert_eq!(first_json["data"]["liked_items_fetched"], 0);

    let items = run_cli(&db, &server.base_url, ["items", "Potpourri Live", "--all"]);
    assert_success(&items);
    let items_json = parse_stdout(&items);
    let rows = items_json["data"].as_array().expect("synced item rows");
    assert_eq!(rows.len(), 130);
    assert!(rows.iter().any(|row| row["kind"] == "local"));
    assert!(rows.iter().any(|row| row["kind"] == "episode"));
    assert!(rows.iter().any(|row| row["kind"] == "unavailable"));
    let duplicate_a_count = rows
        .iter()
        .filter(|row| row["uri"] == "spotify:track:pot_a")
        .count();
    assert_eq!(duplicate_a_count, 2);

    let second_sync = run_cli(&db, &server.base_url, ["sync"]);
    assert_success(&second_sync);
    let second_json = parse_stdout(&second_sync);
    assert_eq!(second_json["data"]["playlists_unchanged_skipped"], 2);
    assert_eq!(second_json["data"]["playlists_hydrated"], 0);
    assert_eq!(second_json["data"]["playlists_restricted"], 1);

    add_shared_tag(&db, &track_ids);
    let split = run_cli(
        &db,
        &server.base_url,
        ["split", "Potpourri Live", "--k", "2"],
    );
    assert_success(&split);
    let split_json = parse_stdout(&split);
    let plan_id = split_json["data"]["plan_id"]
        .as_str()
        .expect("split plan id")
        .to_owned();
    let digest = split_json["data"]["digest"]
        .as_str()
        .expect("split digest")
        .to_owned();
    let planned_uris = plan_uris(&split_json);
    assert!(
        planned_uris.len() > 100,
        "split must exercise the 100-URI write cap"
    );
    assert_eq!(split_json["data"]["accounting"]["source_removals"], 0);
    assert_eq!(split_json["data"]["accounting"]["local_preserved"], 1);

    server.state.lock().expect("lock state").append_500_once = true;
    let apply = run_cli(
        &db,
        &server.base_url,
        ["plan", "apply", &plan_id, "--expect", &digest],
    );
    assert_ne!(
        apply.code, 0,
        "injected post-mutation 500 must fail the first apply"
    );

    let runs = run_cli(&db, &server.base_url, ["run", "ls"]);
    assert_success(&runs);
    let runs_json = parse_stdout(&runs);
    let partial = runs_json["data"]
        .as_array()
        .expect("run list")
        .iter()
        .find(|run| run["run_id"] == "r_0001")
        .expect("partial r_0001");
    assert_eq!(partial["status"], "partial");

    {
        let guard = server.state.lock().expect("lock state");
        let created: Vec<&MockPlaylist> = guard
            .playlists
            .values()
            .filter(|playlist| playlist.id.starts_with("created_playlist_"))
            .collect();
        assert_eq!(created.len(), 1);
        assert_eq!(created[0].uris.len(), 100);
        let create_body = guard
            .requests
            .iter()
            .find(|request| request.method == "POST" && request.target == "/v1/me/playlists")
            .map(|request| serde_json::from_str::<Value>(&request.body).expect("create body"))
            .expect("create request");
        assert!(
            create_body["description"]
                .as_str()
                .is_some_and(|description| description.contains("[spoticli-plan:"))
        );
    }

    let resume = run_cli(&db, &server.base_url, ["run", "resume", "r_0001"]);
    assert_success(&resume);
    let resume_json = parse_stdout(&resume);
    assert_eq!(resume_json["data"]["run_id"], "r_0001");
    assert_eq!(resume_json["data"]["status"], "completed");

    let guard = server.state.lock().expect("lock state");
    let created: Vec<&MockPlaylist> = guard
        .playlists
        .values()
        .filter(|playlist| playlist.id.starts_with("created_playlist_"))
        .collect();
    assert_eq!(
        created.len(),
        1,
        "resume must not create a duplicate playlist"
    );
    assert_eq!(created[0].uris, planned_uris);
    assert_eq!(created[0].description, "");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_arc_sort_apply_and_http_compensating_undo_restore_exact_order() {
    let initial_uris: Vec<String> = (0..8)
        .map(|index| format!("spotify:track:arc_{index}"))
        .collect();
    let track_ids: Vec<String> = (0..8).map(|index| format!("arc_{index}")).collect();
    let state = MockState::with_playlists(vec![MockPlaylist::generic(
        "arc_playlist_001",
        "Arc Sort Live",
        "sortable",
        "me",
        "arc_snap_1",
        initial_uris.clone(),
    )]);
    let server = spawn_mock_server(state).await;
    let db = unique_test_db("arc_undo");

    let sync = run_cli(&db, &server.base_url, ["sync"]);
    assert_success(&sync);
    add_arc_features(&db, &track_ids);

    let sort = run_cli(
        &db,
        &server.base_url,
        ["sort", "Arc Sort Live", "--by", "arc"],
    );
    assert_success(&sort);
    let sort_json = parse_stdout(&sort);
    let sort_plan_id = sort_json["data"]["plan_id"]
        .as_str()
        .expect("sort plan id")
        .to_owned();
    let sort_digest = sort_json["data"]["digest"]
        .as_str()
        .expect("sort digest")
        .to_owned();
    let move_count = sort_json["data"]["steps"][0]["moves"]
        .as_array()
        .expect("LIS moves")
        .len();
    assert!(
        move_count > 0,
        "arc fixture must compile at least one LIS move"
    );

    let apply = run_cli(
        &db,
        &server.base_url,
        ["plan", "apply", &sort_plan_id, "--expect", &sort_digest],
    );
    assert_success(&apply);
    let apply_json = parse_stdout(&apply);
    assert_eq!(apply_json["data"]["status"], "completed");
    let sorted_uris = server
        .state
        .lock()
        .expect("lock state")
        .playlists
        .get("arc_playlist_001")
        .expect("arc playlist")
        .uris
        .clone();
    assert_ne!(sorted_uris, initial_uris);
    assert_eq!(sorted_uris.len(), initial_uris.len());

    let undo = run_cli(&db, &server.base_url, ["run", "undo", "r_0001"]);
    assert_success(&undo);
    let undo_json = parse_stdout(&undo);
    let undo_plan_id = undo_json["data"]["plan_id"]
        .as_str()
        .expect("undo plan id")
        .to_owned();
    let undo_digest = undo_json["data"]["digest"]
        .as_str()
        .expect("undo digest")
        .to_owned();

    let undo_apply = run_cli(
        &db,
        &server.base_url,
        ["plan", "apply", &undo_plan_id, "--expect", &undo_digest],
    );
    assert_success(&undo_apply);
    let undo_apply_json = parse_stdout(&undo_apply);
    assert_eq!(undo_apply_json["data"]["status"], "completed");

    let final_uris = server
        .state
        .lock()
        .expect("lock state")
        .playlists
        .get("arc_playlist_001")
        .expect("arc playlist")
        .uris
        .clone();
    assert_eq!(final_uris, initial_uris);
    let put_count = server
        .state
        .lock()
        .expect("lock state")
        .requests
        .iter()
        .filter(|request| {
            request.method == "PUT" && request.target == "/v1/playlists/arc_playlist_001/items"
        })
        .count();
    assert_eq!(put_count, move_count * 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enrich_fills_features_and_genres_once_and_cluster_splits_on_them() {
    let mut entries: Vec<Value> = (0..12)
        .map(|i| {
            let artist = if i < 6 { "calm_artist" } else { "loud_artist" };
            track_entry_by(&format!("mix_{i:02}"), i, artist)
        })
        .collect();
    entries.push(track_entry_by("mix_ghost", 12, "ghost_artist"));
    let mut state = MockState::with_playlists(vec![MockPlaylist::fixed(
        "mix_live_001",
        "Mix Live",
        "",
        "me",
        "mix_snap_1",
        entries,
        false,
    )]);
    state.artist_genres.insert(
        "calm_artist".to_owned(),
        vec!["ambient".to_owned(), "drone".to_owned()],
    );
    state
        .artist_genres
        .insert("loud_artist".to_owned(), vec!["techno".to_owned()]);
    for i in 0..12_u32 {
        let features = if i < 6 {
            (70.0 + f64::from(i), 0.15, 0.2)
        } else {
            (140.0 + f64::from(i), 0.9, 0.8)
        };
        state.features.insert(format!("mix_{i:02}"), features);
    }
    let server = spawn_mock_server(state).await;
    let db = unique_test_db("enrich_cluster");

    assert_success(&run_cli(&db, &server.base_url, ["sync"]));

    let early = run_cli(&db, &server.base_url, ["cluster", "Mix Live", "--k", "2"]);
    assert_eq!(
        early.code, 7,
        "cluster before enrich must exit 7: {}",
        early.stderr
    );
    assert_eq!(error_of(&early)["code"], "E_NOT_ENRICHED");

    let enrich = run_cli(&db, &server.base_url, ["enrich"]);
    assert_success(&enrich);
    let data = parse_stdout(&enrich)["data"].clone();
    assert_eq!(data["features_looked_up"], 13);
    assert_eq!(
        data["features_found"], 12,
        "ReccoBeats does not know mix_ghost"
    );
    assert_eq!(
        data["artists_fetched"], 3,
        "the artist Spotify does not know is recorded too"
    );
    assert_eq!(data["tracks_with_audio_features"], 12);
    assert_eq!(data["tracks_with_tags"], 12, "ghost_artist has no genres");
    assert_eq!(data["remaining_feature_lookups"], 0);
    assert_eq!(data["remaining_artist_lookups"], 0);

    let (recco_calls, artist_calls) = {
        let st = server.state.lock().expect("lock state");
        (
            st.count_requests("GET", "/v1/recco/"),
            st.count_requests("GET", "/v1/artists?ids="),
        )
    };
    assert_eq!(recco_calls, 1, "13 IDs fit one ReccoBeats batch");
    assert_eq!(artist_calls, 1, "3 artists fit one `GET /artists` batch");

    let rerun = run_cli(&db, &server.base_url, ["enrich"]);
    assert_success(&rerun);
    let rerun_data = parse_stdout(&rerun)["data"].clone();
    assert_eq!(rerun_data["features_looked_up"], 0);
    assert_eq!(rerun_data["artists_fetched"], 0);
    {
        let st = server.state.lock().expect("lock state");
        assert_eq!(
            st.count_requests("GET", "/v1/recco/"),
            recco_calls,
            "a rerun must not call ReccoBeats again"
        );
        assert_eq!(
            st.count_requests("GET", "/v1/artists?ids="),
            artist_calls,
            "a rerun must not refetch artists"
        );
    }

    let cluster = run_cli(&db, &server.base_url, ["cluster", "Mix Live", "--k", "2"]);
    assert_success(&cluster);
    let cards = parse_stdout(&cluster)["data"]["clusters"]
        .as_array()
        .expect("cluster cards")
        .clone();
    assert_eq!(cards.len(), 2, "{cards:?}");
    let has_tag = |card: &Value, tag: &str| {
        card["top_tags"]
            .as_array()
            .is_some_and(|tags| tags.iter().any(|t| t == tag))
    };
    let calm = cards
        .iter()
        .find(|card| has_tag(card, "ambient"))
        .unwrap_or_else(|| panic!("a cluster tagged ambient: {cards:?}"));
    let loud = cards
        .iter()
        .find(|card| has_tag(card, "techno"))
        .unwrap_or_else(|| panic!("a cluster tagged techno: {cards:?}"));
    assert!(
        calm["median_bpm"].as_f64().is_some_and(|bpm| bpm < 100.0),
        "{calm}"
    );
    assert!(
        loud["median_bpm"].as_f64().is_some_and(|bpm| bpm > 130.0),
        "{loud}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unfollow_guards_orphans_across_the_set_salvages_to_liked_and_undo_refollows() {
    let playlist = |id: &str, name: &str, tracks: &[&str]| {
        MockPlaylist::generic(
            id,
            name,
            "",
            "me",
            &format!("{id}_snap"),
            tracks
                .iter()
                .map(|t| format!("spotify:track:{t}"))
                .collect(),
        )
    };
    let state = MockState::with_playlists(vec![
        playlist("old_a", "Old A", &["t1", "t2"]),
        playlist("old_b", "Old B", &["t2", "t3"]),
        playlist("keep_c", "Keep C", &["t4"]),
    ]);
    let server = spawn_mock_server(state).await;
    let db = unique_test_db("unfollow");
    assert_success(&run_cli(&db, &server.base_url, ["sync"]));

    let guarded = run_cli(&db, &server.base_url, ["unfollow", "Old A"]);
    assert_eq!(guarded.code, 8, "{}", guarded.stderr);
    let err = error_of(&guarded);
    assert_eq!(err["code"], "E_WOULD_ORPHAN");
    assert!(
        err["msg"]
            .as_str()
            .is_some_and(|m| m.contains("1 track(s)")),
        "only t1 lives nowhere else: {err}"
    );

    let both = run_cli(&db, &server.base_url, ["unfollow", "Old A", "Old B"]);
    assert_eq!(both.code, 8, "{}", both.stderr);
    assert!(
        error_of(&both)["msg"]
            .as_str()
            .is_some_and(|m| m.contains("3 track(s)")),
        "t2 sits only in the two playlists being unfollowed: {}",
        both.stderr
    );

    let plan = run_cli(
        &db,
        &server.base_url,
        ["unfollow", "Old A", "--orphans", "liked"],
    );
    assert_success(&plan);
    let plan_json = parse_stdout(&plan);
    let steps = plan_json["data"]["steps"].as_array().expect("plan steps");
    assert_eq!(steps.len(), 2, "{steps:?}");
    assert_eq!(steps[0]["op"], "save_to_liked");
    assert_eq!(steps[0]["uris"], json!(["spotify:track:t1"]));
    assert_eq!(steps[1]["op"], "unfollow_playlist");
    let plan_id = plan_json["data"]["plan_id"]
        .as_str()
        .expect("plan id")
        .to_owned();
    let digest = plan_json["data"]["digest"]
        .as_str()
        .expect("digest")
        .to_owned();

    let apply = run_cli(
        &db,
        &server.base_url,
        ["plan", "apply", &plan_id, "--expect", &digest],
    );
    assert_success(&apply);
    assert_eq!(parse_stdout(&apply)["data"]["status"], "completed");
    {
        let st = server.state.lock().expect("lock state");
        assert!(!st.playlists["old_a"].followed);
        let position = |method: &str, needle: &str| {
            st.requests
                .iter()
                .position(|r| r.method == method && r.target.contains(needle))
        };
        let saved = position("PUT", "spotify%3Atrack%3At1").expect("t1 saved to Liked Songs");
        let unfollowed =
            position("DELETE", "spotify%3Aplaylist%3Aold_a").expect("Old A unfollowed");
        assert!(saved < unfollowed, "orphans are saved before any unfollow");
    }

    let after = run_cli(&db, &server.base_url, ["unfollow", "Old B"]);
    assert_eq!(after.code, 8, "{}", after.stderr);
    assert!(
        error_of(&after)["msg"]
            .as_str()
            .is_some_and(|m| m.contains("2 track(s)")),
        "Old A left the mirror, so t2 now lives only in Old B: {}",
        after.stderr
    );

    let undo = run_cli(&db, &server.base_url, ["run", "undo", "r_0001"]);
    assert_success(&undo);
    let undo_json = parse_stdout(&undo);
    assert_eq!(undo_json["data"]["steps"][0]["op"], "follow_playlist");
    let undo_id = undo_json["data"]["plan_id"]
        .as_str()
        .expect("undo plan id")
        .to_owned();
    let undo_digest = undo_json["data"]["digest"]
        .as_str()
        .expect("undo digest")
        .to_owned();
    let undo_apply = run_cli(
        &db,
        &server.base_url,
        ["plan", "apply", &undo_id, "--expect", &undo_digest],
    );
    assert_success(&undo_apply);
    assert!(
        server.state.lock().expect("lock state").playlists["old_a"].followed,
        "undo re-follows Old A"
    );

    server
        .state
        .lock()
        .expect("lock state")
        .playlists
        .get_mut("keep_c")
        .expect("keep_c")
        .followed = false;
    let resync = run_cli(&db, &server.base_url, ["sync"]);
    assert_success(&resync);
    let resync_data = parse_stdout(&resync)["data"].clone();
    assert_eq!(
        resync_data["playlists_hydrated"], 1,
        "Old A is mirrored again"
    );
    assert_eq!(
        resync_data["playlists_no_longer_followed"], 1,
        "Keep C was unfollowed in the Spotify app"
    );
}

fn free_loopback_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind a free port")
        .local_addr()
        .expect("free port address")
        .port()
}

fn spawn_login(
    db: &Path,
    base_url: &str,
    auth_file: &Path,
    redirect_uri: &str,
) -> (Child, Receiver<String>) {
    let mut child = cli_command(db, base_url, auth_file)
        .args([
            "auth",
            "login",
            "--client-id",
            "test_client",
            "--redirect-uri",
            redirect_uri,
            "--no-browser",
            "--timeout-secs",
            "30",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn auth login");
    let stderr = child.stderr.take().expect("login stderr pipe");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufRead::lines(std::io::BufReader::new(stderr)).map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    (child, rx)
}

/// Reads the login prompt up to the authorize URL and returns its `state`.
fn wait_for_state(lines: &Receiver<String>, seen: &mut Vec<String>) -> String {
    loop {
        let line = lines
            .recv_timeout(Duration::from_secs(20))
            .unwrap_or_else(|_| panic!("no authorize URL; stderr so far:\n{}", seen.join("\n")));
        seen.push(line.clone());
        if let Some((_, rest)) = line.split_once("state=") {
            return rest.split('&').next().unwrap_or_default().to_owned();
        }
    }
}

fn paste_line(child: &mut Child, line: &str) {
    let stdin = child.stdin.as_mut().expect("login stdin pipe");
    std::io::Write::write_all(stdin, format!("{line}\n").as_bytes()).expect("paste redirect");
    std::io::Write::flush(stdin).expect("flush paste");
}

fn hit_callback(port: u16, query: &str) -> String {
    let mut stream =
        std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect to login listener");
    let request = format!(
        "GET /callback?{query} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    std::io::Write::write_all(&mut stream, request.as_bytes()).expect("send callback");
    let mut page = String::new();
    let _ = std::io::Read::read_to_string(&mut stream, &mut page);
    page
}

fn finish_login(child: Child, lines: &Receiver<String>, mut seen: Vec<String>) -> CliResult {
    let output = child.wait_with_output().expect("auth login exits");
    seen.extend(lines.iter());
    CliResult {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: seen.join("\n"),
        code: output.status.code().unwrap_or(-1),
    }
}

fn read_auth(auth_file: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(auth_file).expect("auth file written"))
        .expect("auth file is JSON")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auth_login_by_callback_or_paste_rejects_forged_state_and_refreshes_during_sync() {
    let state = MockState::with_playlists(vec![MockPlaylist::generic(
        "solo_001",
        "Solo",
        "",
        "me",
        "solo_snap",
        vec!["spotify:track:s1".to_owned()],
    )]);
    let server = spawn_mock_server(state).await;
    let db = unique_test_db("auth_login");
    let auth_file = db.with_extension("auth.json");

    // Browser on this machine: Spotify redirects to the loopback listener.
    let port = free_loopback_port();
    let (child, lines) = spawn_login(
        &db,
        &server.base_url,
        &auth_file,
        &format!("http://127.0.0.1:{port}/callback"),
    );
    let mut seen = Vec::new();
    let oauth_state = wait_for_state(&lines, &mut seen);
    let page = hit_callback(port, &format!("code=good_code&state={oauth_state}"));
    assert!(page.starts_with("HTTP/1.1 200"), "{page}");
    let login = finish_login(child, &lines, seen);
    assert_success(&login);
    assert_eq!(parse_stdout(&login)["data"]["user_id"], "me");

    let stored = read_auth(&auth_file);
    assert_eq!(stored["access_token"], "AT_login_7f3c");
    assert_eq!(stored["refresh_token"], "RT_one_91b2");
    assert_eq!(stored["client_id"], "test_client");
    let mode = std::os::unix::fs::PermissionsExt::mode(
        &std::fs::metadata(&auth_file)
            .expect("stat auth file")
            .permissions(),
    );
    assert_eq!(
        mode & 0o777,
        0o600,
        "tokens must be readable only by the user"
    );
    {
        let st = server.state.lock().expect("lock state");
        let exchange = st
            .requests
            .iter()
            .find(|r| r.target == "/v1/accounts/api/token")
            .expect("code exchange request");
        assert!(exchange.body.contains("grant_type=authorization_code"));
        assert!(exchange.body.contains("code_verifier="));
        assert!(exchange.body.contains("client_id=test_client"));
        assert!(
            !exchange.body.contains("client_secret"),
            "PKCE sends no secret"
        );
    }

    let status = run_cli_with_auth(&db, &server.base_url, &auth_file, ["auth", "status"]);
    assert_success(&status);
    assert_eq!(parse_stdout(&status)["data"]["logged_in"], true);
    for secret in ["AT_login_7f3c", "RT_one_91b2"] {
        assert!(
            !status.stdout.contains(secret),
            "auth status printed a token"
        );
        assert!(
            !login.stdout.contains(secret) && !login.stderr.contains(secret),
            "auth login printed a token"
        );
    }

    // A pasted redirect from another login attempt is refused; the stored login stays.
    let port = free_loopback_port();
    let redirect = format!("http://127.0.0.1:{port}/callback");
    let (mut child, lines) = spawn_login(&db, &server.base_url, &auth_file, &redirect);
    let mut seen = Vec::new();
    let _ = wait_for_state(&lines, &mut seen);
    paste_line(
        &mut child,
        &format!("{redirect}?code=good_code&state=forged"),
    );
    let forged = finish_login(child, &lines, seen);
    assert_ne!(forged.code, 0, "{}", forged.stderr);
    assert_eq!(error_of(&forged)["code"], "E_AUTH");
    assert_eq!(read_auth(&auth_file)["refresh_token"], "RT_one_91b2");

    // Browser on another machine: the user pastes the URL it landed on.
    let port = free_loopback_port();
    let redirect = format!("http://127.0.0.1:{port}/callback");
    let (mut child, lines) = spawn_login(&db, &server.base_url, &auth_file, &redirect);
    let mut seen = Vec::new();
    let oauth_state = wait_for_state(&lines, &mut seen);
    paste_line(
        &mut child,
        &format!("{redirect}?code=good_code&state={oauth_state}"),
    );
    assert_success(&finish_login(child, &lines, seen));

    // An expired access token is refreshed before sync; the rotated refresh token is kept.
    let mut expired = read_auth(&auth_file);
    expired["expires_at"] = json!(1);
    std::fs::write(&auth_file, expired.to_string()).expect("write expired auth");
    let sync = run_cli_with_auth(&db, &server.base_url, &auth_file, ["sync"]);
    assert_success(&sync);
    let refreshed = read_auth(&auth_file);
    assert_eq!(refreshed["access_token"], "AT_fresh_55");
    assert_eq!(refreshed["refresh_token"], "RT_two_c4");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_secs();
    assert!(refreshed["expires_at"].as_u64().is_some_and(|t| t > now));
    assert!(
        server
            .state
            .lock()
            .expect("lock state")
            .requests
            .iter()
            .any(|r| r.target == "/v1/accounts/api/token"
                && r.body.contains("grant_type=refresh_token")
                && r.body.contains("refresh_token=RT_one_91b2")),
        "sync must refresh with the stored refresh token"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rename_then_dedupe_uses_the_refreshed_snapshot_without_sync() {
    let pl = MockPlaylist::generic(
        "dups",
        "Original",
        "",
        "me",
        "old",
        ["a", "b", "a"]
            .map(|id| format!("spotify:track:{id}"))
            .to_vec(),
    );
    let server = spawn_mock_server(MockState::with_playlists(vec![pl])).await;
    let db = unique_test_db("rename_dedupe");
    let call = |args: &[&str]| {
        let result = run_cli(&db, &server.base_url, args);
        assert_success(&result);
        parse_stdout(&result)
    };
    call(&["sync"]);
    let mirrored = || {
        Store::open(&db)
            .unwrap()
            .resolve_playlist("p:dups")
            .unwrap()
    };
    apply_plan(
        &db,
        &server.base_url,
        &call(&["rename", "Original", "After"]),
    );
    let renamed = server.state.lock().unwrap().playlists["dups"]
        .snapshot_id
        .clone();
    assert_ne!(renamed, "old");
    assert_eq!(mirrored().snapshot_id.as_ref(), Some(&renamed));
    let plan = call(&["dedupe", "After", "--by", "uri", "--keep", "first"]);
    assert_eq!(plan["data"]["steps"][0]["expected_snapshot"], renamed);
    apply_plan(&db, &server.base_url, &plan);
    let state = server.state.lock().unwrap();
    let remote = &state.playlists["dups"];
    assert_eq!(remote.uris, ["spotify:track:a", "spotify:track:b"]);
    assert_ne!(remote.snapshot_id, renamed);
    assert_eq!(mirrored().snapshot_id.as_ref(), Some(&remote.snapshot_id));
    assert_eq!(mirrored().item_count, Some(2));
    assert_eq!(state.count_requests("GET", "/v1/me/playlists"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keep_unplayable_import_preserves_create_and_add_wire_order() {
    let mut grey = track_entry("grey", 1);
    grey["item"]["is_playable"] = json!(false);
    let server = spawn_mock_server(MockState::with_playlists(vec![
        MockPlaylist::fixed(
            "src",
            "Source",
            "",
            "me",
            "src0",
            vec![track_entry("one", 0), grey, track_entry("two", 2)],
            false,
        ),
        MockPlaylist::generic("dest", "Destination", "", "me", "dst0", vec![]),
    ]))
    .await;
    let db = unique_test_db("keep_grey");
    let call = |args: &[&str]| {
        let result = run_cli(&db, &server.base_url, args);
        assert_success(&result);
        parse_stdout(&result)
    };
    call(&["sync"]);
    let file = db.with_extension("txt");
    std::fs::write(
        &file,
        concat!(
            "spotify:track:two\nspotify:track:grey # unavailable\n",
            "spotify:track:one\nspotify:track:grey\nspotify:track:absent\n",
        ),
    )
    .unwrap();
    let mut args = vec![
        "set",
        "import",
        file.to_str().unwrap(),
        "--save-as",
        "s:archive",
        "--offline",
    ];
    assert_eq!(call(&args)["data"]["accepted"], 2);
    args.push("--keep-unplayable");
    let report = call(&args);
    assert_eq!(report["data"]["accepted"], 3);
    assert_eq!(report["data"]["unplayable"], json!(["spotify:track:grey"]));
    assert_eq!(report["data"]["duplicates"], json!(["spotify:track:grey"]));
    assert_eq!(report["data"]["absent"], json!(["spotify:track:absent"]));
    assert_eq!(
        call(&["items", "s:archive", "--all"])["data"][1]["playable"],
        false
    );
    for plan in [
        call(&["create", "Archive", "--from", "s:archive"]),
        call(&["add", "s:archive", "--to", "Destination"]),
    ] {
        apply_plan(&db, &server.base_url, &plan);
    }
    let state = server.state.lock().unwrap();
    let bodies: Vec<_> = state
        .requests
        .iter()
        .filter(|r| r.method == "POST" && r.target.ends_with("/items"))
        .map(|r| serde_json::from_str::<Value>(&r.body).unwrap()["uris"].clone())
        .collect();
    let expected = json!([
        "spotify:track:two",
        "spotify:track:grey",
        "spotify:track:one"
    ]);
    assert_eq!(bodies, [expected.clone(), expected]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_surgery_create_add_move_rename_and_undo_keep_mirror_fresh() {
    let state = MockState::with_playlists(vec![
        MockPlaylist::generic(
            "src_live_001",
            "Source Crate",
            "source desc",
            "me",
            "src_snap_1",
            vec![
                "spotify:track:house_1".to_owned(),
                "spotify:track:house_2".to_owned(),
                "spotify:track:ambient_3".to_owned(),
            ],
        ),
        MockPlaylist::generic(
            "dst_live_002",
            "Dest Crate",
            "Original desc",
            "me",
            "dst_snap_1",
            vec!["spotify:track:dst_0".to_owned()],
        ),
    ]);
    let server = spawn_mock_server(state).await;
    let db = unique_test_db("surgery_mirror");

    let synced = run_cli(&db, &server.base_url, ["sync"]);
    assert_success(&synced);
    assert_eq!(parse_stdout(&synced)["data"]["playlists_hydrated"], 2);

    // 1. select -> create -> plan apply -> immediately visible in ls and show without manual sync.
    let selected = run_cli(
        &db,
        &server.base_url,
        [
            "select",
            "Source Crate",
            "--where",
            "title:house",
            "--save-as",
            "s:crate",
        ],
    );
    assert_success(&selected);
    let selected_json = parse_stdout(&selected);
    assert_eq!(selected_json["meta"]["set"], "s:crate");
    assert_eq!(selected_json["meta"]["selected"], 2);

    let create_plan = run_cli(
        &db,
        &server.base_url,
        ["create", "Crate · House", "--from", "s:crate"],
    );
    assert_success(&create_plan);
    let create_plan_json = parse_stdout(&create_plan);
    let _ = apply_plan(&db, &server.base_url, &create_plan_json);

    let created_id = {
        let guard = server.state.lock().expect("lock state");
        let created = guard
            .playlists
            .values()
            .find(|pl| pl.name == "Crate · House")
            .expect("created playlist on mock Spotify");
        assert_eq!(
            created.uris,
            vec![
                "spotify:track:house_1".to_owned(),
                "spotify:track:house_2".to_owned()
            ]
        );
        created.id.clone()
    };

    let ls_after_create = run_cli(&db, &server.base_url, ["ls"]);
    assert_success(&ls_after_create);
    let ls_rows = parse_stdout(&ls_after_create)["data"]
        .as_array()
        .expect("playlist rows")
        .clone();
    let mirrored_created = ls_rows
        .iter()
        .find(|row| row["id"] == created_id)
        .expect("newly created playlist immediately mirrored in ls");
    assert_eq!(mirrored_created["name"], "Crate · House");
    assert_eq!(mirrored_created["item_count"], 2);

    let show_created = run_cli(&db, &server.base_url, ["show", "Crate · House"]);
    assert_success(&show_created);
    let show_data = parse_stdout(&show_created)["data"].clone();
    assert_eq!(show_data["id"], created_id);
    assert_eq!(show_data["name"], "Crate · House");
    assert_eq!(show_data["total_occurrences"], 2);

    // 2. add s:crate --to dst -> plan apply -> tracks appended on mock Spotify.
    let add_plan = run_cli(
        &db,
        &server.base_url,
        ["add", "s:crate", "--to", "Dest Crate"],
    );
    assert_success(&add_plan);
    let _ = apply_plan(&db, &server.base_url, &parse_stdout(&add_plan));
    assert_eq!(
        server.state.lock().expect("lock state").playlists["dst_live_002"].uris,
        vec![
            "spotify:track:dst_0".to_owned(),
            "spotify:track:house_1".to_owned(),
            "spotify:track:house_2".to_owned(),
        ]
    );

    // 3. move <occ> --from src --to dst -> plan apply -> copied to dst, deleted from src, mirror refreshed.
    let src_items = run_cli(&db, &server.base_url, ["items", "Source Crate", "--all"]);
    assert_success(&src_items);
    let ambient_occ = parse_stdout(&src_items)["data"]
        .as_array()
        .expect("source items")
        .iter()
        .find(|row| row["uri"] == "spotify:track:ambient_3")
        .and_then(|row| row["occ"].as_str())
        .expect("ambient_3 occurrence")
        .to_owned();

    let move_plan = run_cli(
        &db,
        &server.base_url,
        [
            "move",
            &ambient_occ,
            "--from",
            "Source Crate",
            "--to",
            "Dest Crate",
        ],
    );
    assert_success(&move_plan);
    let _ = apply_plan(&db, &server.base_url, &parse_stdout(&move_plan));

    {
        let guard = server.state.lock().expect("lock state");
        assert_eq!(
            guard.playlists["dst_live_002"].uris,
            vec![
                "spotify:track:dst_0".to_owned(),
                "spotify:track:house_1".to_owned(),
                "spotify:track:house_2".to_owned(),
                "spotify:track:ambient_3".to_owned(),
            ]
        );
        assert_eq!(
            guard.playlists["src_live_001"].uris,
            vec![
                "spotify:track:house_1".to_owned(),
                "spotify:track:house_2".to_owned(),
            ]
        );
    }

    let src_after_move = run_cli(&db, &server.base_url, ["items", "Source Crate", "--all"]);
    assert_success(&src_after_move);
    let src_uris_local: Vec<String> = parse_stdout(&src_after_move)["data"]
        .as_array()
        .expect("mirrored src items")
        .iter()
        .filter_map(|row| row["uri"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        src_uris_local,
        vec![
            "spotify:track:house_1".to_owned(),
            "spotify:track:house_2".to_owned(),
        ]
    );

    let dst_after_move = run_cli(&db, &server.base_url, ["items", "Dest Crate", "--all"]);
    assert_success(&dst_after_move);
    let dst_uris_local: Vec<String> = parse_stdout(&dst_after_move)["data"]
        .as_array()
        .expect("mirrored dst items")
        .iter()
        .filter_map(|row| row["uri"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        dst_uris_local,
        vec![
            "spotify:track:dst_0".to_owned(),
            "spotify:track:house_1".to_owned(),
            "spotify:track:house_2".to_owned(),
            "spotify:track:ambient_3".to_owned(),
        ]
    );

    // 4. rename dst -> plan apply -> verified on mock Spotify and local ls -> run undo -> plan apply -> restored.
    let rename_plan = run_cli(
        &db,
        &server.base_url,
        [
            "rename",
            "Dest Crate",
            "Crate · Renamed",
            "--description",
            "Fresh desc",
        ],
    );
    assert_success(&rename_plan);
    let rename_run = apply_plan(&db, &server.base_url, &parse_stdout(&rename_plan));
    let rename_run_id = rename_run["data"]["run_id"]
        .as_str()
        .expect("rename run id")
        .to_owned();

    {
        let guard = server.state.lock().expect("lock state");
        assert_eq!(guard.playlists["dst_live_002"].name, "Crate · Renamed");
        assert_eq!(guard.playlists["dst_live_002"].description, "Fresh desc");
    }
    let ls_renamed = run_cli(&db, &server.base_url, ["ls"]);
    assert_success(&ls_renamed);
    let renamed_row = parse_stdout(&ls_renamed)["data"]
        .as_array()
        .expect("ls rows")
        .iter()
        .find(|row| row["id"] == "dst_live_002")
        .expect("renamed playlist in ls")
        .clone();
    assert_eq!(renamed_row["name"], "Crate · Renamed");
    assert_eq!(renamed_row["description"], "Fresh desc");

    let undo_plan = run_cli(&db, &server.base_url, ["run", "undo", &rename_run_id]);
    assert_success(&undo_plan);
    let _ = apply_plan(&db, &server.base_url, &parse_stdout(&undo_plan));

    {
        let guard = server.state.lock().expect("lock state");
        assert_eq!(guard.playlists["dst_live_002"].name, "Dest Crate");
        assert_eq!(guard.playlists["dst_live_002"].description, "Original desc");
    }
    let ls_restored = run_cli(&db, &server.base_url, ["ls"]);
    assert_success(&ls_restored);
    let restored_row = parse_stdout(&ls_restored)["data"]
        .as_array()
        .expect("ls rows")
        .iter()
        .find(|row| row["id"] == "dst_live_002")
        .expect("restored playlist in ls")
        .clone();
    assert_eq!(restored_row["name"], "Dest Crate");
    assert_eq!(restored_row["description"], "Original desc");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_unfollow_allows_restricted_foreign_playlists_and_batches_45_playlists() {
    // Part A: Restricted (HTTP 403) foreign playlist -> audit dead -> unfollow with warning -> apply -> undo.
    let foreign_state = MockState::with_playlists(vec![MockPlaylist::fixed(
        "foreign_editorial_001",
        "Foreign Editorial",
        "editorial",
        "spotify",
        "foreign_snap_1",
        vec![track_entry("ed_1", 0)],
        true,
    )]);
    let foreign_server = spawn_mock_server(foreign_state).await;
    let foreign_db = unique_test_db("unfollow_restricted");

    let sync_foreign = run_cli(&foreign_db, &foreign_server.base_url, ["sync"]);
    assert_success(&sync_foreign);
    assert_eq!(
        parse_stdout(&sync_foreign)["data"]["playlists_restricted"],
        1
    );

    let dead = run_cli(&foreign_db, &foreign_server.base_url, ["audit", "dead"]);
    assert_success(&dead);
    let dead_row = parse_stdout(&dead)["data"]
        .as_array()
        .expect("audit dead rows")
        .iter()
        .find(|row| row["name"] == "Foreign Editorial")
        .expect("foreign playlist flagged by audit dead")
        .clone();
    assert!(
        dead_row["flags"]
            .as_array()
            .is_some_and(|flags| flags.iter().any(|flag| flag == "foreign")),
        "expected foreign flag: {dead_row}"
    );
    let foreign_ref = dead_row["ref"]
        .as_str()
        .expect("foreign short ref")
        .to_owned();
    assert!(foreign_ref.starts_with("p:"), "{foreign_ref}");
    assert_eq!(
        dead_row["suggested_action"],
        format!("spoticli unfollow {foreign_ref}")
    );

    let unfollow_foreign = run_cli(
        &foreign_db,
        &foreign_server.base_url,
        ["unfollow", &foreign_ref],
    );
    assert_success(&unfollow_foreign);
    let unfollow_foreign_json = parse_stdout(&unfollow_foreign);
    assert!(
        unfollow_foreign_json["warnings"]
            .as_array()
            .is_some_and(|warnings| warnings.iter().any(|w| {
                w.as_str()
                    .is_some_and(|msg| msg.contains("restricted playlist"))
            })),
        "unfollow on restricted playlist must emit a warning: {unfollow_foreign_json}"
    );

    let unfollow_run = apply_plan(
        &foreign_db,
        &foreign_server.base_url,
        &unfollow_foreign_json,
    );
    let unfollow_run_id = unfollow_run["data"]["run_id"]
        .as_str()
        .expect("unfollow run id")
        .to_owned();
    assert!(
        !foreign_server.state.lock().expect("lock state").playlists["foreign_editorial_001"]
            .followed
    );
    let ls_after_unfollow = run_cli(&foreign_db, &foreign_server.base_url, ["ls"]);
    assert_success(&ls_after_unfollow);
    assert_eq!(
        parse_stdout(&ls_after_unfollow)["data"]
            .as_array()
            .expect("ls rows")
            .len(),
        0,
        "unfollowed foreign playlist must leave the local mirror"
    );

    let undo_foreign = run_cli(
        &foreign_db,
        &foreign_server.base_url,
        ["run", "undo", &unfollow_run_id],
    );
    assert_success(&undo_foreign);
    let undo_foreign_json = parse_stdout(&undo_foreign);
    assert_eq!(
        undo_foreign_json["data"]["steps"][0]["op"],
        "follow_playlist"
    );
    let _ = apply_plan(&foreign_db, &foreign_server.base_url, &undo_foreign_json);
    assert!(
        foreign_server.state.lock().expect("lock state").playlists["foreign_editorial_001"]
            .followed,
        "undo must re-follow the foreign playlist on mock Spotify"
    );

    // Part B: 45 empty owned playlists unfollowed in one command -> 2 batched DELETE /v1/me/library requests (40 + 5).
    let batch_playlists: Vec<MockPlaylist> = (0..45)
        .map(|i| {
            MockPlaylist::generic(
                &format!("batch_empty_{i:02}"),
                &format!("Batch Empty {i:02}"),
                "",
                "me",
                &format!("batch_snap_{i:02}"),
                Vec::new(),
            )
        })
        .collect();
    let batch_server = spawn_mock_server(MockState::with_playlists(batch_playlists)).await;
    let batch_db = unique_test_db("unfollow_batch45");

    let sync_batch = run_cli(&batch_db, &batch_server.base_url, ["sync"]);
    assert_success(&sync_batch);
    assert_eq!(parse_stdout(&sync_batch)["data"]["playlists_hydrated"], 45);

    let mut unfollow_args = Vec::with_capacity(46);
    unfollow_args.push("unfollow".to_owned());
    for i in 0..45 {
        unfollow_args.push(format!("Batch Empty {i:02}"));
    }
    let batch_plan = run_cli(&batch_db, &batch_server.base_url, &unfollow_args);
    assert_success(&batch_plan);
    let batch_plan_json = parse_stdout(&batch_plan);
    assert_eq!(
        batch_plan_json["data"]["steps"]
            .as_array()
            .expect("batch steps")
            .len(),
        45
    );
    assert_eq!(
        batch_plan_json["data"]["accounting"]["estimated_api_calls"],
        2
    );

    let _ = apply_plan(&batch_db, &batch_server.base_url, &batch_plan_json);

    let guard = batch_server.state.lock().expect("lock state");
    let delete_calls: Vec<&HttpRequest> = guard
        .requests
        .iter()
        .filter(|r| r.method == "DELETE" && r.target.starts_with("/v1/me/library"))
        .collect();
    assert_eq!(
        delete_calls.len(),
        2,
        "45 playlists must batch into exactly 2 DELETE /v1/me/library calls, got {}",
        delete_calls.len()
    );
    let batch_sizes: Vec<usize> = delete_calls
        .iter()
        .map(|req| {
            let query = req.target.split_once('?').map_or("", |(_, q)| q);
            query_value_string(query, "uris")
                .map_or(0, |uris| uris.split(',').filter(|s| !s.is_empty()).count())
        })
        .collect();
    assert_eq!(batch_sizes, vec![40, 5]);
    assert!(
        guard.playlists.values().all(|pl| !pl.followed),
        "all 45 playlists must be unfollowed on mock Spotify"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_tagless_acoustic_cluster_persists_c_handle_refines_and_splits() {
    let mut entries = Vec::with_capacity(12);
    let mut expected_calm = Vec::with_capacity(6);
    let mut expected_peak = Vec::with_capacity(6);
    for i in 0..6_usize {
        let calm_id = format!("calm_{i:02}");
        entries.push(track_entry_by(&calm_id, i, "devmode_calm_artist"));
        expected_calm.push(format!("spotify:track:{calm_id}"));
    }
    for i in 0..6_usize {
        let peak_id = format!("peak_{i:02}");
        entries.push(track_entry_by(&peak_id, i + 6, "devmode_peak_artist"));
        expected_peak.push(format!("spotify:track:{peak_id}"));
    }

    let mut state = MockState::with_playlists(vec![MockPlaylist::fixed(
        "tagless_live_001",
        "Tagless Acoustic",
        "2026 Dev Mode empty artist genres",
        "me",
        "tagless_snap_1",
        entries,
        false,
    )]);
    // 2026 Development Mode: artists return empty `genres: []`.
    state
        .artist_genres
        .insert("devmode_calm_artist".to_owned(), Vec::new());
    state
        .artist_genres
        .insert("devmode_peak_artist".to_owned(), Vec::new());
    for i in 0..6_u32 {
        state
            .features
            .insert(format!("calm_{i:02}"), (72.0 + f64::from(i), 0.15, 0.20));
        state
            .features
            .insert(format!("peak_{i:02}"), (134.0 + f64::from(i), 0.90, 0.80));
    }

    let server = spawn_mock_server(state).await;
    let db = unique_test_db("tagless_acoustic");

    assert_success(&run_cli(&db, &server.base_url, ["sync"]));

    let enrich = run_cli(&db, &server.base_url, ["enrich"]);
    assert_success(&enrich);
    let enrich_data = parse_stdout(&enrich)["data"].clone();
    assert_eq!(enrich_data["features_found"], 12);
    assert_eq!(enrich_data["artists_fetched"], 2);
    assert_eq!(enrich_data["tracks_with_audio_features"], 12);
    assert_eq!(enrich_data["tracks_with_tags"], 0);

    let cluster = run_cli(
        &db,
        &server.base_url,
        ["cluster", "Tagless Acoustic", "--k", "2"],
    );
    assert_success(&cluster);
    let cluster_data = parse_stdout(&cluster)["data"].clone();
    assert_eq!(cluster_data["run"], "c:1");
    let cards = cluster_data["clusters"]
        .as_array()
        .expect("acoustic cluster cards");
    assert_eq!(cards.len(), 2, "{cards:?}");
    for card in cards {
        assert_ne!(
            card["label_hint"], "Cluster 1",
            "acoustic clustering must not collapse to fallback Cluster 1: {card}"
        );
        assert_eq!(card["count"], 6, "{card}");
    }
    assert!(
        cards[0]["median_bpm"]
            .as_f64()
            .is_some_and(|bpm| bpm < 90.0),
        "group 1 should be the calm ~74 BPM regime: {}",
        cards[0]
    );
    assert!(
        cards[1]["median_bpm"]
            .as_f64()
            .is_some_and(|bpm| bpm > 120.0),
        "group 2 should be the peak ~136 BPM regime: {}",
        cards[1]
    );

    let group1_items = run_cli(&db, &server.base_url, ["items", "c:1.1", "--all"]);
    assert_success(&group1_items);
    let group1_uris: Vec<String> = parse_stdout(&group1_items)["data"]
        .as_array()
        .expect("c:1.1 items")
        .iter()
        .filter_map(|row| row["uri"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(group1_uris, expected_calm);

    let relabel = run_cli(
        &db,
        &server.base_url,
        [
            "cluster",
            "c:1",
            "--label",
            "1=Mood · Calm",
            "--label",
            "2=Mood · Peak",
        ],
    );
    assert_success(&relabel);
    let relabeled_cards = parse_stdout(&relabel)["data"]["clusters"]
        .as_array()
        .expect("relabeled cards")
        .clone();
    assert_eq!(relabeled_cards[0]["label_hint"], "Mood · Calm");
    assert_eq!(relabeled_cards[1]["label_hint"], "Mood · Peak");

    let split_plan = run_cli(&db, &server.base_url, ["split", "c:1", "--prefix", ""]);
    assert_success(&split_plan);
    let _ = apply_plan(&db, &server.base_url, &parse_stdout(&split_plan));

    let guard = server.state.lock().expect("lock state");
    let calm_pl = guard
        .playlists
        .values()
        .find(|pl| pl.name == "Mood · Calm")
        .expect("Mood · Calm playlist created on mock Spotify");
    let peak_pl = guard
        .playlists
        .values()
        .find(|pl| pl.name == "Mood · Peak")
        .expect("Mood · Peak playlist created on mock Spotify");
    assert_eq!(calm_pl.uris, expected_calm);
    assert_eq!(peak_pl.uris, expected_peak);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_sync_prunes_unliked_tracks_and_rm_refreshes_mirror_for_orphan_guard() {
    // Part A: Sync prunes unliked tracks so orphan guard catches newly-unprotected tracks.
    let mut state_a = MockState::with_playlists(vec![MockPlaylist::generic(
        "p1_liked_guard",
        "Liked Guard",
        "",
        "me",
        "p1_snap_1",
        vec!["spotify:track:t_unliked".to_owned()],
    )]);
    // Newest first (Spotify ordering): `t_keep` is watermark so removing `t_unliked` exercises
    // the total-drop pruning path too.
    state_a.liked_tracks = vec![
        track_entry_with_added_at("t_keep", 1, "2026-01-05T12:00:00Z"),
        track_entry_with_added_at("t_unliked", 2, "2026-01-01T12:00:00Z"),
    ];
    let server_a = spawn_mock_server(state_a).await;
    let db_a = unique_test_db("sync_prune_liked");

    let first_sync = run_cli(&db_a, &server_a.base_url, ["sync"]);
    assert_success(&first_sync);
    let first_sync_data = parse_stdout(&first_sync)["data"].clone();
    assert_eq!(first_sync_data["liked_items_fetched"], 2);
    assert_eq!(first_sync_data["liked_items_pruned"], 0);

    // Initially `unfollow p1` compiles cleanly because `t_unliked` is saved in Liked Songs.
    let initial_unfollow = run_cli(&db_a, &server_a.base_url, ["unfollow", "Liked Guard"]);
    assert_success(&initial_unfollow);

    // Remove `t_unliked` from Liked Songs on the mock server and re-sync.
    server_a
        .state
        .lock()
        .expect("lock state")
        .liked_tracks
        .retain(|entry| entry_uri(entry).as_deref() != Some("spotify:track:t_unliked"));

    let second_sync = run_cli(&db_a, &server_a.base_url, ["sync"]);
    assert_success(&second_sync);
    assert_eq!(parse_stdout(&second_sync)["data"]["liked_items_pruned"], 1);

    let blocked_unfollow = run_cli(&db_a, &server_a.base_url, ["unfollow", "Liked Guard"]);
    assert_eq!(blocked_unfollow.code, 8, "{}", blocked_unfollow.stderr);
    assert_eq!(error_of(&blocked_unfollow)["code"], "E_WOULD_ORPHAN");

    // Part B: `rm` + `plan apply` refreshes the mirror immediately so `unfollow pl_b` catches the orphan without `sync`.
    let state_b = MockState::with_playlists(vec![
        MockPlaylist::generic(
            "pl_a_001",
            "Shared A",
            "",
            "me",
            "pl_a_snap_1",
            vec![
                "spotify:track:t_shared".to_owned(),
                "spotify:track:t_only_a".to_owned(),
            ],
        ),
        MockPlaylist::generic(
            "pl_b_002",
            "Shared B",
            "",
            "me",
            "pl_b_snap_1",
            vec!["spotify:track:t_shared".to_owned()],
        ),
    ]);
    let server_b = spawn_mock_server(state_b).await;
    let db_b = unique_test_db("rm_mirror_orphan");

    assert_success(&run_cli(&db_b, &server_b.base_url, ["sync"]));

    let items_a = run_cli(&db_b, &server_b.base_url, ["items", "Shared A", "--all"]);
    assert_success(&items_a);
    let shared_occ = parse_stdout(&items_a)["data"]
        .as_array()
        .expect("Shared A items")
        .iter()
        .find(|row| row["uri"] == "spotify:track:t_shared")
        .and_then(|row| row["occ"].as_str())
        .expect("t_shared occurrence in Shared A")
        .to_owned();

    let rm_plan = run_cli(
        &db_b,
        &server_b.base_url,
        ["rm", &shared_occ, "--from", "Shared A"],
    );
    assert_success(&rm_plan);
    let _ = apply_plan(&db_b, &server_b.base_url, &parse_stdout(&rm_plan));
    assert_eq!(
        server_b.state.lock().expect("lock state").playlists["pl_a_001"].uris,
        vec!["spotify:track:t_only_a".to_owned()]
    );

    // Immediately unfollow Shared B WITHOUT running `sync` -> must fail with exit 8 (E_WOULD_ORPHAN).
    let unfollow_b = run_cli(&db_b, &server_b.base_url, ["unfollow", "Shared B"]);
    assert_eq!(unfollow_b.code, 8, "{}", unfollow_b.stderr);
    assert_eq!(error_of(&unfollow_b)["code"], "E_WOULD_ORPHAN");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_enrich_refreshes_expired_token_mid_run_on_401() {
    // 23 artists: the first `GET /artists` request carries the 20-artist genre probe, the
    // second one the last 3.
    let artist_ids: Vec<String> = (1..=23).map(|i| format!("artist_{i:02}")).collect();
    let entries: Vec<Value> = artist_ids
        .iter()
        .enumerate()
        .map(|(i, artist)| track_entry_by(&format!("ref_t{:02}", i + 1), i + 1, artist))
        .collect();
    let mut state = MockState::with_playlists(vec![MockPlaylist::fixed(
        "refresh_live_001",
        "Refresh Live",
        "",
        "me",
        "refresh_snap_1",
        entries,
        false,
    )]);
    for artist in &artist_ids {
        state
            .artist_genres
            .insert(artist.clone(), vec!["jazz".to_owned()]);
    }

    let server = spawn_mock_server(state).await;
    let db = unique_test_db("enrich_midrun_401");
    let auth_file = db.with_extension("auth.json");

    assert_success(&run_cli(&db, &server.base_url, ["sync"]));

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_secs();
    let stored_auth = json!({
        "client_id": "test_client",
        "redirect_uri": "http://127.0.0.1:8888/callback",
        "access_token": "AT_stale_old",
        "refresh_token": "RT_one_91b2",
        "expires_at": now + 3600,
        "scope": "playlist-read-private user-library-read",
        "user_id": "me",
        "display_name": "Monkey Listener"
    });
    std::fs::write(&auth_file, stored_auth.to_string()).expect("write initial auth.json");

    // 1st GET /artists succeeds with AT_stale_old; 2nd returns 401 for AT_stale_old and 200 for AT_fresh_55.
    server
        .state
        .lock()
        .expect("lock state")
        .artist_token_rollover = Some((1, "AT_stale_old".to_owned(), "AT_fresh_55".to_owned()));

    let enrich = run_cli_with_auth(
        &db,
        &server.base_url,
        &auth_file,
        ["enrich", "--skip-features"],
    );
    assert_success(&enrich);
    let enrich_data = parse_stdout(&enrich)["data"].clone();
    assert_eq!(enrich_data["artists_fetched"], 23);
    assert_eq!(enrich_data["remaining_artist_lookups"], 0);
    assert_eq!(enrich_data["tracks_with_tags"], 23);

    let rotated = read_auth(&auth_file);
    assert_eq!(rotated["access_token"], "AT_fresh_55");
    assert_eq!(rotated["refresh_token"], "RT_two_c4");

    let guard = server.state.lock().expect("lock state");
    let artist_reqs: Vec<(usize, &HttpRequest)> = guard
        .requests
        .iter()
        .enumerate()
        .filter(|(_, r)| r.method == "GET" && r.target.starts_with("/v1/artists?ids="))
        .collect();
    // 2 batches + 1 retry after the mid-run 401 = 3 GET /v1/artists requests.
    assert_eq!(artist_reqs.len(), 3, "{artist_reqs:?}");
    assert_eq!(
        artist_reqs[0].1.authorization.as_deref(),
        Some("Bearer AT_stale_old")
    );
    assert_eq!(
        artist_reqs[1].1.authorization.as_deref(),
        Some("Bearer AT_stale_old")
    );
    assert_eq!(
        artist_reqs[2].1.authorization.as_deref(),
        Some("Bearer AT_fresh_55")
    );
    let token_refresh_pos = guard
        .requests
        .iter()
        .position(|r| {
            r.method == "POST"
                && r.target == "/v1/accounts/api/token"
                && r.body.contains("grant_type=refresh_token")
                && r.body.contains("refresh_token=RT_one_91b2")
        })
        .expect("mid-run token refresh request");
    assert!(
        artist_reqs[1].0 < token_refresh_pos && token_refresh_pos < artist_reqs[2].0,
        "token refresh must happen strictly mid-run after the 401 on the 2nd artist batch and before its retry"
    );
}
