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
    /// Artist ID -> genres served by `GET /artists/{id}`; other IDs answer 404.
    artist_genres: BTreeMap<String, Vec<String>>,
    /// Track ID -> (tempo, energy, valence) served by the `ReccoBeats` route.
    features: BTreeMap<String, (f64, f64, f64)>,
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

    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().unwrap_or(0);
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
        ("GET", "/me/playlists") => list_playlists(&state),
        ("GET", "/me/tracks") => MockReply::Response(MockResponse::ok(&json!({
            "total": 0,
            "next": null,
            "items": []
        }))),
        ("POST", "/me/playlists") => create_playlist(&mut state, request),
        ("PUT" | "DELETE", "/me/library") => {
            update_followed_state(&mut state, request.method == "PUT", query);
            MockReply::Response(MockResponse::ok(&json!({})))
        }
        ("GET", "/me") => MockReply::Response(MockResponse::ok(&json!({
            "id": "me",
            "display_name": "Monkey Listener"
        }))),
        ("POST", "/accounts/api/token") => token_endpoint(&request.body),
        ("GET", "/recco/audio-features") => recco_features(&state, query),
        ("GET", path) if path.starts_with("/artists/") => {
            let artist_id = path.trim_start_matches("/artists/");
            match state.artist_genres.get(artist_id) {
                Some(genres) => MockReply::Response(MockResponse::ok(&json!({
                    "id": artist_id,
                    "name": format!("Name of {artist_id}"),
                    "genres": genres
                }))),
                None => not_found("artist not found"),
            }
        }
        ("GET", path) if path.starts_with("/playlists/") && path.ends_with("/items") => {
            fetch_playlist_items(&mut state, path, query)
        }
        ("POST", path) if path.starts_with("/playlists/") && path.ends_with("/items") => {
            append_playlist_items(&mut state, path, request)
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

fn list_playlists(state: &MockState) -> MockReply {
    let items: Vec<Value> = state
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
    MockReply::Response(MockResponse::ok(&json!({
        "next": null,
        "items": items
    })))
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
    let end = (offset + 50).min(entries.len());
    let page_items = if offset < entries.len() {
        entries[offset..end].to_vec()
    } else {
        Vec::new()
    };
    let next = (end < entries.len()).then(|| {
        format!("http://127.0.0.1/mock/v1/playlists/{playlist_id}/items?limit=50&offset={end}")
    });
    MockReply::Response(MockResponse::ok(&json!({
        "snapshot_id": playlist.snapshot_id,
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
    let should_fail = state.append_500_once;
    state.append_500_once = false;
    let next_snapshot = state.bump_snapshot();
    let Some(playlist) = state.playlists.get_mut(playlist_id) else {
        return not_found("playlist not found");
    };
    playlist.uris.extend(uris);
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

fn update_followed_state(state: &mut MockState, follow: bool, query: &str) {
    let Some(encoded) = query_value_string(query, "uris") else {
        return;
    };
    for encoded_uri in encoded.split(',') {
        let Some(id) = encoded_uri
            .strip_prefix("spotify%3Aplaylist%3A")
            .or_else(|| encoded_uri.strip_prefix("spotify:playlist:"))
        else {
            continue;
        };
        if let Some(playlist) = state.playlists.get_mut(id) {
            playlist.followed = follow;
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
/// `ReccoBeats` under `/v1/recco`, and a per-test auth file (never the real one).
fn cli_command(db: &Path, base_url: &str, auth_file: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_spoticli"));
    cmd.arg("--db")
        .arg(db)
        .arg("--json")
        .env("SPOTIFY_API_BASE_URL", base_url)
        .env("SPOTIFY_ACCOUNTS_BASE_URL", format!("{base_url}/accounts"))
        .env("RECCOBEATS_BASE_URL", format!("{base_url}/recco"))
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
    server.state.lock().expect("lock state").retry_once_offset = Some(50);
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
    assert_eq!(data["artists_fetched"], 3, "the 404 artist is recorded too");
    assert_eq!(data["tracks_with_audio_features"], 12);
    assert_eq!(data["tracks_with_tags"], 12, "ghost_artist has no genres");
    assert_eq!(data["remaining_feature_lookups"], 0);
    assert_eq!(data["remaining_artist_lookups"], 0);

    let (recco_calls, artist_calls) = {
        let st = server.state.lock().expect("lock state");
        (
            st.count_requests("GET", "/v1/recco/"),
            st.count_requests("GET", "/v1/artists/"),
        )
    };
    assert_eq!(recco_calls, 1, "13 IDs fit one ReccoBeats batch");
    assert_eq!(artist_calls, 3);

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
            st.count_requests("GET", "/v1/artists/"),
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
