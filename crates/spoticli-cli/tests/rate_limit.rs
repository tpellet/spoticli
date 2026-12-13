#![forbid(unsafe_code)]
//! End-to-end rate-limit behaviour of the real `spoticli` binary against a local mock of
//! Spotify and `ReccoBeats`. Only the HTTP boundary is fake; nothing here reaches the network,
//! and every run uses its own temporary mirror and auth file.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use spoticli_store::Store;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// A scripted reply for one `GET /artists?ids=` request.
#[derive(Debug, Clone)]
struct Scripted {
    retry_after: u64,
    body: Value,
}

impl Scripted {
    /// An ordinary rate limit: no `reason` in the body.
    fn rate_limited(retry_after: u64) -> Self {
        Self {
            retry_after,
            body: json!({"error": {"status": 429, "message": "Too many requests"}}),
        }
    }

    /// An exhausted quota, as Spotify marks it since July 2026.
    fn quota_exceeded(retry_after: u64) -> Self {
        Self {
            retry_after,
            body: json!({"error": {
                "status": 429,
                "message": "Too many requests",
                "reason": "QUOTA_EXCEEDED"
            }}),
        }
    }
}

#[derive(Debug, Default)]
struct Mock {
    fail_closing_snapshot: bool,
    append_reply: Option<Value>,
    unplayable: Vec<String>,
    library: Vec<String>,
    foreign: Vec<String>,
    library_batches: Vec<usize>,
    features: Vec<Value>,
    /// Playlist ID -> (`snapshot_id`, artist IDs); each artist has one track `trk_<artist>`.
    playlists: BTreeMap<String, (String, Vec<String>)>,
    /// Genres per artist. An artist that is not listed answers `genres: []`.
    genres: BTreeMap<String, Vec<String>>,
    /// 429 replies for the n-th (0-based) artist request, retries included.
    artist_script: BTreeMap<usize, Scripted>,
    artist_calls: usize,
    /// Arrival time, method and target of every request.
    log: Vec<(Instant, String, String)>,
}

impl Mock {
    /// One playlist `pl_<n>` per chunk of `per_playlist` artists named `<prefix>_<nn>`.
    fn with_artists(prefix: &str, artists: usize, per_playlist: usize) -> Self {
        let ids: Vec<String> = (0..artists).map(|i| format!("{prefix}_{i:03}")).collect();
        let playlists = ids
            .chunks(per_playlist)
            .enumerate()
            .map(|(n, chunk)| (format!("pl_{n:03}"), ("snap_1".to_owned(), chunk.to_vec())))
            .collect();
        Self {
            playlists,
            ..Self::default()
        }
    }

    fn with_genres_for_all(mut self) -> Self {
        let artists: Vec<String> = self
            .playlists
            .values()
            .flat_map(|(_, artists)| artists.clone())
            .collect();
        for artist in artists {
            self.genres.insert(artist, vec!["deep house".to_owned()]);
        }
        self
    }

    fn respond(&mut self, method: &str, target: &str, body: &str) -> (u16, Option<u64>, Value) {
        self.log
            .push((Instant::now(), method.to_owned(), target.to_owned()));
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let query_value = |key: &str| {
            query
                .split('&')
                .filter_map(|pair| pair.split_once('='))
                .find_map(|(name, value)| (name == key).then_some(value))
        };
        let ok = |body: Value| (200, None, body);
        let page_start = query_value("offset")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);
        match (method, path) {
            ("GET", "/v1/me") => ok(json!({"id": "me", "display_name": "Rate Tester"})),
            ("GET", "/v1/me/playlists") => ok(json!({
                "next": (page_start + 50 < self.playlists.len()).then_some("more"),
                "items": self.playlists.iter().skip(page_start).take(50).map(|(id, (snapshot, artists))| json!({
                    "id": id,
                    "name": format!("Playlist {id}"),
                    "description": "",
                    "owner": {"id": if self.foreign.contains(id) { "other" } else { "me" }},
                    "collaborative": false,
                    "public": false,
                    "snapshot_id": snapshot,
                    "items": {"total": artists.len()}
                })).collect::<Vec<_>>()
            })),
            ("GET", "/v1/me/tracks") => {
                let tracks: Vec<_> = self.library.iter().filter_map(|uri| {
                    let id = uri.strip_prefix("spotify:track:")?;
                    Some(json!({"added_at":"2026-01-02T00:00:00Z","track":{
                        "id":id,"uri":uri,"name":id,"type":"track",
                        "is_playable": !self.unplayable.iter().any(|a| id == format!("trk_{a}")),
                        "artists":[{"name":"Test"}],
                        "album":{"id":"releaseA","name":"One","album_type":"compilation","total_tracks":45},
                        "disc_number":2,"track_number":3
                    }}))
                }).collect();
                ok(json!({"total":tracks.len(),"next":null,"items":tracks}))
            }
            ("GET", "/v1/me/library/contains") | ("PUT" | "DELETE", "/v1/me/library") => {
                let uris: Vec<_> = query_value("uris")
                    .unwrap()
                    .split(',')
                    .map(|u| u.replace("%3A", ":"))
                    .collect();
                if method == "GET" {
                    return ok(json!(
                        uris.iter()
                            .map(|u| self.library.contains(u))
                            .collect::<Vec<_>>()
                    ));
                }
                self.library_batches.push(uris.len());
                for uri in uris {
                    self.library.retain(|u| u != &uri);
                    if method == "PUT" {
                        self.library.push(uri);
                    }
                }
                ok(json!({}))
            }
            ("GET", "/v1/recco/audio-features") => ok(json!({"content": self.features})),
            ("GET", "/v1/tracks") => {
                let ids: Vec<_> = query_value("ids").unwrap_or_default().split(',').collect();
                if ids.len() > 100 || ids.contains(&"") {
                    return (400, None, json!({"error":"invalid track batch"}));
                }
                if ids.contains(&"blocked") {
                    return (429, Some(3600), Scripted::quota_exceeded(3600).body);
                }
                if ids.contains(&"retry") && self.count("GET", "/v1/tracks?ids=") == 1 {
                    return (429, Some(0), Scripted::rate_limited(0).body);
                }
                let tracks: Vec<_> = ids
                    .into_iter()
                    .map(|id| {
                        if id == "unknown" {
                            return Value::Null;
                        }
                        let id = if id == "relinked" { "alternative" } else { id };
                        json!({
                            "id":id, "uri":format!("spotify:track:{id}"), "type":"track",
                            "name":format!("Discovery {id}"), "is_playable":id != "grey",
                            "artists":[{"id":"lead","name":"First"},{"id":"guest","name":"Second"}],
                            "album":{"id":"record","name":"Signals","release_date":"2025-08-04",
                                "album_type":"album","total_tracks":10},
                            "disc_number":1,"track_number":3,"external_ids":{"isrc":"FRABC2500123"}
                        })
                    })
                    .collect();
                ok(json!({"tracks":tracks}))
            }
            ("POST", "/v1/accounts/api/token") => ok(json!({
                "access_token": "AT_refreshed",
                "token_type": "Bearer",
                "expires_in": 3600
            })),
            ("GET", "/v1/artists") => {
                let call = self.artist_calls;
                self.artist_calls += 1;
                if let Some(scripted) = self.artist_script.get(&call) {
                    return (429, Some(scripted.retry_after), scripted.body.clone());
                }
                let ids: Vec<&str> = query_value("ids").unwrap_or_default().split(',').collect();
                if ids.len() > 50 {
                    return (400, None, json!({"error": "more than 50 ids"}));
                }
                ok(json!({
                    "artists": ids.iter().map(|id| json!({
                        "id": id,
                        "name": format!("Name of {id}"),
                        "genres": self.genres.get(*id).cloned().unwrap_or_default()
                    })).collect::<Vec<_>>()
                }))
            }
            // Rename: the mock keeps no names, the request log is what the tests read.
            ("PUT", path) if path.starts_with("/v1/playlists/") && !path.ends_with("/items") => {
                if let Some((snapshot, _)) = self
                    .playlists
                    .get_mut(path.trim_start_matches("/v1/playlists/"))
                {
                    *snapshot = format!("renamed_{}", self.log.len());
                }
                ok(json!({}))
            }
            ("POST", path) if path.starts_with("/v1/playlists/") && path.ends_with("/items") => {
                let id = path
                    .trim_start_matches("/v1/playlists/")
                    .trim_end_matches("/items");
                let added: Vec<String> = serde_json::from_str::<Value>(body)
                    .ok()
                    .and_then(|body| body["uris"].as_array().cloned())
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|uri| uri.as_str()?.strip_prefix("spotify:track:trk_"))
                    .map(str::to_owned)
                    .collect();
                let writes = self.log.len();
                match self.playlists.get_mut(id) {
                    Some((snapshot, artists)) if added.len() <= 100 => {
                        artists.extend(added);
                        *snapshot = format!("snap_w{writes}");
                        ok(self
                            .append_reply
                            .clone()
                            .unwrap_or_else(|| json!({"snapshot_id": snapshot})))
                    }
                    Some(_) => (400, None, json!({"error": "more than 100 uris"})),
                    None => (404, None, json!({"error": "playlist not found"})),
                }
            }
            ("GET", path)
                if path.starts_with("/v1/playlists/") && query == "fields=snapshot_id" =>
            {
                if self.fail_closing_snapshot
                    && self.log.iter().filter(|(_, _, t)| t == target).count() == 2
                {
                    return ok(json!({}));
                }
                match self
                    .playlists
                    .get(path.trim_start_matches("/v1/playlists/"))
                {
                    Some((snapshot, _)) => ok(json!({"snapshot_id":snapshot})),
                    None => (404, None, json!({"error": "playlist not found"})),
                }
            }
            ("GET", path) if path.starts_with("/v1/playlists/") && path.ends_with("/items") => {
                let id = path
                    .trim_start_matches("/v1/playlists/")
                    .trim_end_matches("/items");
                let number = |key: &str| query_value(key).and_then(|raw| raw.parse::<usize>().ok());
                let offset = number("offset").unwrap_or(0);
                let limit = number("limit").unwrap_or(100).min(100);
                match self.playlists.get(id) {
                    Some((_, artists)) => ok(json!({
                        "total": artists.len(),
                        "next": (offset + limit < artists.len()).then_some("more"),
                        "items": artists.iter().skip(offset).take(limit).map(|artist| json!({
                            "added_at": "2026-01-01T12:00:00Z",
                            "is_local": false,
                            "item": {
                                "type": "track",
                                "id": format!("trk_{artist}"),
                                "uri": format!("spotify:track:trk_{artist}"),
                                "name": format!("Track by {artist}"),
                                "is_playable": !self.unplayable.contains(artist),
                                "artists": [{"id": artist, "name": format!("Name of {artist}")}],
                                "album": {"id":"releaseB","name": "Album", "release_date": "2024-06-15", "album_type":"album","total_tracks":10},
                                "disc_number":1,"track_number":7,"duration_ms":12500
                            }
                        })).collect::<Vec<_>>()
                    })),
                    None => (404, None, json!({"error": "playlist not found"})),
                }
            }
            _ => (
                404,
                None,
                json!({"error": format!("unexpected route {method} {target}")}),
            ),
        }
    }

    /// Requests that went to Spotify (Web API or accounts), not to `ReccoBeats`.
    fn spotify_log(&self) -> Vec<(Instant, String)> {
        self.log
            .iter()
            .filter(|(_, _, target)| !target.starts_with("/v1/recco/"))
            .map(|(at, method, target)| (*at, format!("{method} {target}")))
            .collect()
    }

    fn artist_requests(&self) -> usize {
        self.log
            .iter()
            .filter(|(_, _, target)| target.starts_with("/v1/artists?ids="))
            .count()
    }

    /// Requests with `method` whose target starts with `prefix`.
    fn count(&self, method: &str, prefix: &str) -> usize {
        self.log
            .iter()
            .filter(|(_, m, target)| m == method && target.starts_with(prefix))
            .count()
    }

    fn recco_requests(&self) -> usize {
        self.log.len() - self.spotify_log().len()
    }
}

struct MockServer {
    base_url: String,
    state: Arc<Mutex<Mock>>,
}

impl MockServer {
    fn lock(&self) -> std::sync::MutexGuard<'_, Mock> {
        self.state.lock().expect("lock mock state")
    }
}

/// Method, target and body of one request.
async fn read_request(stream: &mut TcpStream) -> Option<(String, String, String)> {
    let mut bytes = Vec::with_capacity(2048);
    let mut chunk = [0_u8; 2048];
    let head_end = loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        bytes.extend_from_slice(&chunk[..read]);
        if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&bytes[..head_end]).into_owned();
    let content_length = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while bytes.len() < head_end + content_length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    let body = String::from_utf8_lossy(&bytes[head_end..]).into_owned();
    let mut parts = head.lines().next()?.split_whitespace();
    Some((parts.next()?.to_owned(), parts.next()?.to_owned(), body))
}

async fn spawn_mock(mock: Mock) -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let address = listener.local_addr().expect("listener address");
    let state = Arc::new(Mutex::new(mock));
    let shared = Arc::clone(&state);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let Some((method, target, body)) = read_request(&mut stream).await else {
                continue;
            };
            let (status, retry_after, body) = shared
                .lock()
                .expect("lock mock state")
                .respond(&method, &target, &body);
            let body = body.to_string();
            let retry_after =
                retry_after.map_or_else(String::new, |secs| format!("Retry-After: {secs}\r\n"));
            let raw = format!(
                "HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{retry_after}\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(raw.as_bytes()).await;
            let _ = stream.flush().await;
            let _ = stream.shutdown().await;
        }
    });
    MockServer {
        base_url: format!("http://{address}/v1"),
        state,
    }
}

fn unique_test_db(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "spoticli_ratelimit_{label}_{}_{nanos}.sqlite3",
        std::process::id()
    ))
}

struct CliResult {
    code: i32,
    stdout: String,
    stderr: String,
}

impl CliResult {
    fn data(&self) -> Value {
        assert_eq!(
            self.code, 0,
            "spoticli failed\nstdout:\n{}\nstderr:\n{}",
            self.stdout, self.stderr
        );
        self.envelope()["data"].clone()
    }

    fn envelope(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|err| {
            panic!(
                "expected JSON stdout ({err})\nstdout:\n{}\nstderr:\n{}",
                self.stdout, self.stderr
            )
        })
    }

    fn warnings(&self) -> String {
        self.envelope()["warnings"].to_string()
    }

    /// The `{"error": ...}` object on stderr: the last top-level JSON value, after notices.
    fn error(&self) -> Value {
        let text = self.stderr.trim();
        let start = text.rfind("\n{").map_or(0, |idx| idx + 1);
        serde_json::from_str::<Value>(&text[start..])
            .unwrap_or_else(|err| panic!("expected a JSON error on stderr ({err}):\n{text}"))
            ["error"]
            .clone()
    }
}

/// The binary pointed at the mock with a per-test mirror and auth file. Both budgets are far
/// above what a test sends, so only the tests that set a budget are paced.
fn spoticli(db: &Path, base_url: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_spoticli"));
    cmd.arg("--db")
        .arg(db)
        .arg("--json")
        .env("SPOTIFY_API_BASE_URL", base_url)
        .env("SPOTIFY_ACCOUNTS_BASE_URL", format!("{base_url}/accounts"))
        .env("RECCOBEATS_BASE_URL", format!("{base_url}/recco"))
        .env("SPOTICLI_AUTH_FILE", db.with_extension("auth.json"))
        .env("SPOTIFY_ACCESS_TOKEN", "test_tok")
        .env("SPOTIFY_USER_ID", "me")
        .env("SPOTICLI_SPOTIFY_BUDGET", "100000")
        .env("SPOTICLI_RECCOBEATS_BUDGET", "100000")
        .env_remove("SPOTICLI_DB")
        .env_remove("SPOTICLI_FORMAT");
    cmd
}

fn finish(mut cmd: Command) -> CliResult {
    let output = cmd.output().expect("spawn compiled spoticli binary");
    CliResult {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn run(db: &Path, server: &MockServer, args: &[&str]) -> CliResult {
    let mut cmd = spoticli(db, &server.base_url);
    cmd.args(args);
    finish(cmd)
}

fn meta(db: &Path, key: &str) -> Option<String> {
    Store::open(db)
        .expect("open test mirror")
        .get_meta(key)
        .expect("read mirror_meta")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn select_audio_ranges_preserve_unknowns_and_saved_membership() {
    let mut mock = Mock::with_artists("feat", 3, 3);
    mock.features = vec![
        json!({"href":"https://open.spotify.com/track/trk_feat_000","danceability":0.6,"instrumentalness":0.9,"acousticness":0.5}),
        json!({"href":"https://open.spotify.com/track/trk_feat_001","danceability":0.3,"instrumentalness":0.2,"acousticness":0.1}),
    ];
    let server = spawn_mock(mock).await;
    let db = unique_test_db("query_features");
    let call = |args: &[&str]| run(&db, &server, args);
    call(&["sync"]).data();
    call(&["enrich", "--skip-genres"]).data();
    let rows = call(&[
        "select",
        "p:pl_000",
        "--where",
        "danceability:0.6..0.7 instrumentalness:>0.8 acousticness:0.5",
        "--save-as",
        "s:quiet",
    ])
    .data();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["uri"], "spotify:track:trk_feat_000");
    assert_eq!(
        call(&["select", "s:quiet", "--where", "acousticness:>=0.5"]).data(),
        rows
    );
    let neg = call(&["select", "p:pl_000", "--where", "-instrumentalness:>0.8"]).data();
    assert_eq!(neg.as_array().unwrap().len(), 1);
    assert_eq!(neg[0]["uri"], "spotify:track:trk_feat_001");
    assert_eq!(
        call(&["select", "p:pl_000", "--where", "danceability:NaN"]).error()["code"],
        "E_BAD_ARG"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_merges_exports_preserves_short_plays_and_rejects_broken_batches() {
    let server = spawn_mock(Mock::with_artists("x", 2, 2)).await;
    let db = unique_test_db("events");
    let call = |args: &[&str]| run(&db, &server, args);
    call(&["sync"]).data();
    let a = db.with_extension("extended.json");
    let b = db.with_extension("account.json");
    let c = db.with_extension("extended2.json");
    let event = json!({"ts":"2025-01-01T12:00:18Z","spotify_track_uri":"spotify:track:trk_x_000","ms_played":5000,"reason_end":"trackdone"});
    std::fs::write(&a, json!([event,{"ts":"2025-01-01T12:02:00Z","spotify_track_uri":"spotify:track:unknown","ms_played":60000}]).to_string()).unwrap();
    std::fs::write(&b, json!([
        {"endTime":"2025-01-01 12:00","artistName":"Name of x_000","trackName":"Track by x_000","msPlayed":5000},
        {"endTime":"2025-02-01 12:00","artistName":"Name of x_000","trackName":"Track by x_000","msPlayed":12500},
        {"endTime":"2025-05-01 12:00","artistName":"Missing","trackName":"Missing","msPlayed":33000}
    ]).to_string()).unwrap();
    std::fs::write(&c, json!([event,{"ts":"2025-03-01T12:02:00Z","spotify_track_uri":"spotify:track:trk_x_000","ms_played":5000,"reason_end":"fwdbtn"}]).to_string()).unwrap();
    let import = || {
        call(&[
            "history",
            "import",
            b.to_str().unwrap(),
            a.to_str().unwrap(),
            c.to_str().unwrap(),
        ])
    };
    let r = import().data();
    assert_eq!(r["matched_events"], 3);
    assert_eq!(r["skipped_events"], 2);
    assert_eq!(r["duplicate_events"], 2);
    assert_eq!(r["first_date"], "2025-01-01");
    assert_eq!(r["last_date"], "2025-03-01");
    assert_eq!(r["track_stats_applied"], 1);
    std::fs::write(&c, "invalid").unwrap();
    assert_eq!(import().error()["code"], "E_BAD_ARG");
    let selected = call(&["select", "p:pl_000", "--where", "plays:2 skip_rate:<0.34"]).data();
    assert_eq!(selected[0]["uri"], "spotify:track:trk_x_000");
    assert!((selected[0]["skip_rate"].as_f64().unwrap() - 1.0 / 3.0).abs() < 1e-8);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unlike_checks_exact_owned_homes_and_undo_restores_batches() {
    let mut mock = Mock::with_artists("x", 43, 42);
    mock.library = (0..43)
        .map(|i| format!("spotify:track:trk_x_{i:03}"))
        .collect();
    mock.foreign.push("pl_001".into());
    mock.unplayable.push("x_041".into());
    let server = spawn_mock(mock).await;
    let db = unique_test_db("unlike");
    let call = |args: &[&str]| run(&db, &server, args);
    call(&["sync"]).data();
    assert_eq!(call(&["unlike", "liked"]).error()["code"], "E_WOULD_ORPHAN");
    let plan = call(&["unlike", "p:pl_000"]).data();
    assert_eq!(plan["accounting"]["held_in_source"], 1);
    let all = call(&["unlike", "p:pl_000", "--allow-unplayable"]).data();
    assert_eq!(all["accounting"]["assigned_occurrences"], 42);
    let id = plan["plan_id"].as_str().unwrap();
    assert_ne!(call(&["plan", "apply", id, "--expect", "bad"]).code, 0);
    let apply = |p: &Value| {
        call(&[
            "plan",
            "apply",
            p["plan_id"].as_str().unwrap(),
            "--expect",
            p["digest"].as_str().unwrap(),
        ])
    };
    let lost = server
        .lock()
        .playlists
        .get_mut("pl_000")
        .unwrap()
        .1
        .pop()
        .unwrap();
    let held = server
        .lock()
        .playlists
        .get_mut("pl_000")
        .unwrap()
        .1
        .pop()
        .unwrap();
    assert_eq!(apply(&plan).error()["code"], "E_WOULD_ORPHAN");
    assert!(server.lock().library_batches.is_empty());
    server
        .lock()
        .playlists
        .get_mut("pl_000")
        .unwrap()
        .1
        .extend([held, lost]);
    let run = apply(&plan).data();
    assert_eq!(server.lock().library_batches, [40, 1]);
    assert_eq!(ledger_units(&db, "write"), 2);
    assert_eq!(
        call(&["items", "liked", "--all"])
            .data()
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let undo = call(&["run", "undo", run["run_id"].as_str().unwrap()]).data();
    apply(&undo).data();
    assert_eq!(server.lock().library.len(), 43);
    assert_eq!(server.lock().library_batches, [40, 1, 1, 40]);
    assert_eq!(ledger_units(&db, "write"), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_plan_retirement_or_track_removal_blocks_unlike_before_any_write() {
    use spoticli_core::PlanDigest;
    use spoticli_tx::{CompiledPlan, PlanStep};
    let mut mock = Mock::with_artists("home", 1, 1);
    let track = "spotify:track:trk_home_000";
    mock.library.push(track.to_owned());
    let server = spawn_mock(mock).await;
    let db = unique_test_db("retiring_home");
    let call = |args: &[&str]| run(&db, &server, args);
    call(&["sync"]).data();
    let original: CompiledPlan = serde_json::from_value(call(&["unlike", "liked"]).data()).unwrap();
    let mut store = Store::open(&db).unwrap();
    let before = server.lock().log.len();
    for removal in [
        PlanStep::UnfollowPlaylist {
            playlist_id: "pl_000".into(),
            uri: "spotify:playlist:pl_000".into(),
        },
        PlanStep::DeleteUriFromPlaylist {
            playlist_id: "pl_000".into(),
            expected_snapshot: None,
            uris: vec![track.to_owned()],
        },
    ] {
        // Compose two individually valid operations under a single reviewed digest.
        let plan = store
            .compile_and_save_plan("2026-01-01", |id| {
                let mut plan = original.clone();
                plan.plan_id = id.to_owned();
                plan.steps.push(removal);
                plan.digest = PlanDigest::compute(&(&plan.steps, &plan.accounting)).0;
                Ok((
                    plan.digest.clone(),
                    plan.risk.clone(),
                    serde_json::to_string(&plan).unwrap(),
                    plan,
                ))
            })
            .unwrap();
        for action in ["check", "apply"] {
            assert_eq!(
                call(&["plan", action, &plan.plan_id, "--expect", &plan.digest]).error()["code"],
                "E_WOULD_ORPHAN"
            );
        }
    }
    assert_eq!(server.lock().log.len(), before);
    assert_eq!(server.lock().library, [track]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unlike_quota_stop_rechecks_remaining_home_and_resumes_only_the_tail() {
    let mut mock = Mock::with_artists("tail", 41, 41);
    mock.library = (0..41)
        .map(|i| format!("spotify:track:trk_tail_{i:03}"))
        .collect();
    let server = spawn_mock(mock).await;
    let db = unique_test_db("unlike_resume");
    let call = |args: &[&str]| run(&db, &server, args);
    call(&["sync"]).data();
    let plan = call(&["unlike", "p:pl_000"]).data();
    let mut cmd = spoticli(&db, &server.base_url);
    cmd.env("SPOTICLI_SPOTIFY_DAILY_CAPS", "write=1").args([
        "plan",
        "apply",
        plan["plan_id"].as_str().unwrap(),
        "--expect",
        plan["digest"].as_str().unwrap(),
    ]);
    let error = finish(cmd).error();
    assert_eq!(error["code"], "E_QUOTA");
    let id = error["fix"]
        .as_str()
        .unwrap()
        .strip_prefix("spoticli run resume ")
        .unwrap();
    assert_eq!(server.lock().library_batches, [40]);
    server.lock().foreign.push("pl_000".to_owned());
    assert_eq!(
        call(&["run", "resume", id]).error()["code"],
        "E_WOULD_ORPHAN"
    );
    assert_eq!(server.lock().library_batches, [40]);
    server.lock().foreign.clear();
    let resumed = call(&["run", "resume", id]).data();
    assert_eq!(resumed["status"], "completed");
    assert_eq!(
        resumed["request_estimate"]["quota_24h"]["write"]["needed"],
        1
    );
    assert_eq!(server.lock().library_batches, [40, 1]);
    assert!(server.lock().library.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn synced_release_identity_and_live_album_membership_guard_unlike() {
    let mut mock = Mock::with_artists("x", 1, 1);
    mock.library.push("spotify:track:loose".into());
    let server = spawn_mock(mock).await;
    let db = unique_test_db("release");
    let call = |args: &[&str]| run(&db, &server, args);
    let apply = |p: &Value| {
        call(&[
            "plan",
            "apply",
            p["plan_id"].as_str().unwrap(),
            "--expect",
            p["digest"].as_str().unwrap(),
        ])
    };
    assert_eq!(call(&["sync"]).data()["spotify_requests"], 3);
    let store = Store::open(&db).unwrap();
    let r = store.track_release("loose").unwrap().unwrap();
    assert_eq!(r.album_id, "releaseA");
    assert_eq!(r.album_type.as_deref(), Some("compilation"));
    assert_eq!(
        (r.total_tracks, r.disc_number, r.track_number),
        (Some(45), Some(2), Some(3))
    );
    assert_eq!(
        store.track_release("trk_x_000").unwrap().unwrap().album_id,
        "releaseB"
    );
    assert_eq!(store.track_release("unknown").unwrap(), None);
    assert_eq!(call(&["unlike", "liked"]).error()["code"], "E_WOULD_ORPHAN");
    let save = apply(&call(&["save-album", "spotify:album:releaseA"]).data()).data();
    let plan = call(&["unlike", "liked"]).data();
    server
        .lock()
        .library
        .retain(|u| !u.starts_with("spotify:album:"));
    assert_eq!(apply(&plan).error()["code"], "E_WOULD_ORPHAN");
    server.lock().library.push("spotify:album:releaseA".into());
    let removed = apply(&plan).data();
    let undo = |r: &Value| call(&["run", "undo", r["run_id"].as_str().unwrap()]).data();
    let unsave = undo(&save);
    assert_eq!(apply(&unsave).error()["code"], "E_WOULD_ORPHAN");
    apply(&undo(&removed)).data();
    apply(&unsave).data();
    assert_eq!(server.lock().library, ["spotify:track:loose"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn album_undo_preserves_preexisting_saves() {
    let mut mock = Mock::default();
    mock.library.push("spotify:album:old".into());
    let server = spawn_mock(mock).await;
    let db = unique_test_db("save_album");
    let call = |args: &[&str]| run(&db, &server, args);
    let apply = |p: &Value| {
        call(&[
            "plan",
            "apply",
            p["plan_id"].as_str().unwrap(),
            "--expect",
            p["digest"].as_str().unwrap(),
        ])
        .data()
    };
    assert_eq!(
        call(&["save-album", "spotify:track:bad"]).error()["code"],
        "E_BAD_ARG"
    );
    let plan = call(&[
        "save-album",
        "spotify:album:old",
        "spotify:album:new",
        "spotify:album:new",
    ])
    .data();
    assert!(server.lock().log.is_empty());
    let saved = apply(&plan);
    assert_eq!(server.lock().library.len(), 2);
    let undo = call(&["run", "undo", saved["run_id"].as_str().unwrap()]).data();
    apply(&undo);
    assert_eq!(server.lock().library, ["spotify:album:old"]);
    assert_eq!(server.lock().library_batches, [1, 1]);
    assert_eq!(ledger_units(&db, "write"), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordered_set_import_feeds_create_and_add_without_remote_writes() {
    let mut mock = Mock::with_artists("x", 4, 3);
    mock.unplayable.push("x_001".into());
    let server = spawn_mock(mock).await;
    let db = unique_test_db("manifest");
    let call = |args: &[&str]| run(&db, &server, args);
    call(&["sync"]).data();
    let before = server.lock().log.len();
    let file = db.with_extension("txt");
    let import = || {
        call(&[
            "set",
            "import",
            file.to_str().unwrap(),
            "--save-as",
            "s:m",
            "--provenance",
            "review",
            "--offline",
        ])
    };
    std::fs::write(&file, "# first\nspotify:track:trk_x_002 # intro\n\nspotify:track:trk_x_001\nspotify:track:absent\nspotify:track:trk_x_002\nspotify:track:trk_x_000\n").unwrap();
    let data = import().data();
    assert_eq!(data["accepted"], 2);
    assert_eq!(data["fetched"], json!([]));
    assert_eq!(data["spotify_requests"], 0);
    assert_eq!(data["duplicates"], json!(["spotify:track:trk_x_002"]));
    assert_eq!(data["unplayable"], json!(["spotify:track:trk_x_001"]));
    assert_eq!(data["absent"], json!(["spotify:track:absent"]));
    for bad in ["# empty", "spotify:track:trk_x_000\nspotify:album:x"] {
        std::fs::write(&file, bad).unwrap();
        assert_eq!(import().error()["code"], "E_BAD_ARG");
    }
    let expected = json!(["spotify:track:trk_x_002", "spotify:track:trk_x_000"]);
    assert_eq!(
        call(&["create", "Pilot", "--from", "s:m"]).data()["steps"][1]["uris"],
        expected
    );
    assert_eq!(
        call(&["add", "s:m", "--to", "p:pl_001"]).data()["steps"][0]["uris"],
        expected
    );
    assert_eq!(server.lock().log.len(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_import_resolves_only_missing_ids_and_preserves_create_order() {
    let server = spawn_mock(Mock::with_artists("x", 1, 1)).await;
    let db = unique_test_db("catalog_manifest");
    let call = |args: &[&str]| run(&db, &server, args);
    call(&["sync"]).data();
    let before = server.lock().log.len();
    let read_units = ledger_units(&db, "read");
    let file = db.with_extension("txt");
    let import = [
        "set",
        "import",
        file.to_str().unwrap(),
        "--save-as",
        "s:mix",
    ];
    std::fs::write(
        &file,
        concat!(
            "spotify:track:newB # opener\nspotify:track:unknown\nspotify:track:trk_x_000\n",
            "spotify:track:newB\nspotify:track:grey\nspotify:track:relinked\nspotify:track:newA\n"
        ),
    )
    .unwrap();
    let result = call(&import);
    let data = result.data();
    assert!(
        result
            .stderr
            .contains("spoticli set import: 1 Spotify requests")
    );
    assert_eq!(data["accepted"], 3);
    assert_eq!(
        data["fetched"],
        json!([
            "spotify:track:newB",
            "spotify:track:grey",
            "spotify:track:newA"
        ])
    );
    assert_eq!(
        data["absent"],
        json!(["spotify:track:unknown", "spotify:track:relinked"])
    );
    assert_eq!(data["unplayable"], json!(["spotify:track:grey"]));
    assert_eq!(data["duplicates"], json!(["spotify:track:newB"]));
    assert_eq!(
        data["request_estimate"]["quota_24h"]["catalog"]["needed"],
        5
    );
    assert_eq!(data["request_estimate"]["quota_24h"]["total"]["needed"], 5);
    assert_eq!(data["spotify_requests"], 1);
    assert_eq!(
        server.lock().log[before].2,
        "/v1/tracks?ids=newB,unknown,grey,relinked,newA"
    );
    assert_eq!(ledger_units(&db, "catalog"), 5);
    assert_eq!(ledger_units(&db, "read"), read_units);
    assert_eq!(ledger_units(&db, "write"), 0);
    let plan = call(&["create", "Discoveries", "--from", "s:mix"]).data();
    assert_eq!(
        plan["steps"][1]["uris"],
        json!([
            "spotify:track:newB",
            "spotify:track:trk_x_000",
            "spotify:track:newA"
        ])
    );
    let store = Store::open(&db).unwrap();
    let rows = store.load_set("mix").unwrap();
    assert_eq!(rows[0].title, "Discovery newB");
    assert_eq!(rows[0].artist, "First, Second");
    assert_eq!(rows[0].album, "Signals");
    assert_eq!(rows[0].year, Some(2025));
    assert_eq!(rows[0].isrc.as_deref(), Some("FRABC2500123"));
    assert_eq!(rows[0].playable, Some(true));
    assert_eq!(
        store.track_release("newB").unwrap().unwrap().album_id,
        "record"
    );
    assert_eq!(
        store.pending_artist_lookups().unwrap(),
        ["guest", "lead", "x_000"]
    );
    assert_eq!(store.fts_search_tracks("Discovery", 10).unwrap().len(), 3);
    assert!(store.liked_track_set().unwrap().is_empty());
    assert_eq!(store.track_playlist_counts().unwrap().len(), 1);
    assert_eq!(store.list_playlists().unwrap().len(), 1);
    std::fs::write(&file, "spotify:track:grey\nspotify:track:newA\n").unwrap();
    let mut archive = import.to_vec();
    archive.push("--keep-unplayable");
    let cached = call(&archive).data();
    assert_eq!(cached["accepted"], 2);
    assert_eq!(cached["spotify_requests"], 0);
    assert_eq!(store.load_set("mix").unwrap()[0].playable, Some(false));
    assert_eq!(server.lock().log.len(), before + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_import_preflights_both_caps_and_keeps_the_previous_selection() {
    let server = spawn_mock(Mock::default()).await;
    let db = unique_test_db("manifest_quota");
    let file = db.with_extension("txt");
    let import = |caps: &str| {
        let mut cmd = spoticli(&db, &server.base_url);
        cmd.env("SPOTICLI_SPOTIFY_DAILY_CAPS", caps).args([
            "set",
            "import",
            file.to_str().unwrap(),
            "--save-as",
            "s:mix",
        ]);
        finish(cmd)
    };
    std::fs::write(&file, "spotify:track:new\nspotify:album:bad\n").unwrap();
    assert_eq!(import("catalog=50").error()["code"], "E_BAD_ARG");
    let mut manifest = String::new();
    for n in 0..50 {
        writeln!(manifest, "spotify:track:pick{n}").unwrap();
    }
    std::fs::write(&file, manifest).unwrap();
    for caps in ["catalog=49", "total=49"] {
        let stopped = import(caps);
        assert_eq!(stopped.code, 6);
        assert_eq!(stopped.error()["code"], "E_QUOTA");
        assert!(Store::open(&db).unwrap().load_set("mix").is_err());
    }
    assert!(server.lock().log.is_empty());
    let saved = import("catalog=50,total=50").data();
    assert_eq!(saved["accepted"], 50);
    assert_eq!(saved["spotify_requests"], 1);
    assert_eq!(ledger_units(&db, "catalog"), 50);
    std::fs::write(&file, "spotify:track:pick1\nspotify:track:other\n").unwrap();
    let stopped = import("catalog=50");
    assert_eq!(stopped.error()["code"], "E_QUOTA");
    assert!(stopped.error()["retry_after_s"].as_u64().unwrap() > 0);
    assert_eq!(server.lock().log.len(), 1);
    assert_eq!(Store::open(&db).unwrap().load_set("mix").unwrap().len(), 50);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_import_rechecks_quota_on_rate_limit_retry() {
    for (cap, expected_requests) in [("catalog=2", 1), ("catalog=4", 2)] {
        let server = spawn_mock(Mock::default()).await;
        let db = unique_test_db("manifest_retry");
        let file = db.with_extension("txt");
        std::fs::write(&file, "spotify:track:retry\nspotify:track:next").unwrap();
        let mut cmd = spoticli(&db, &server.base_url);
        cmd.env("SPOTICLI_SPOTIFY_DAILY_CAPS", cap).args([
            "set",
            "import",
            file.to_str().unwrap(),
            "--save-as",
            "s:mix",
        ]);
        let result = finish(cmd);
        if expected_requests == 1 {
            assert_eq!(result.error()["code"], "E_QUOTA");
            assert!(Store::open(&db).unwrap().load_set("mix").is_err());
        } else {
            assert_eq!(result.data()["spotify_requests"], 2);
            assert_eq!(result.data()["accepted"], 2);
        }
        assert_eq!(server.lock().log.len(), expected_requests);
        assert_eq!(ledger_units(&db, "catalog"), 2 * expected_requests as u64);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_import_second_batch_quota_error_preserves_set_and_charges_attempts() {
    let server = spawn_mock(Mock::with_artists("old", 1, 1)).await;
    let db = unique_test_db("manifest_second_batch");
    let file = db.with_extension("txt");
    let call = |args: &[&str]| run(&db, &server, args);
    call(&["sync"]).data();
    let args = [
        "set",
        "import",
        file.to_str().unwrap(),
        "--save-as",
        "s:mix",
    ];
    std::fs::write(&file, "spotify:track:trk_old_000").unwrap();
    call(&args).data();
    let mut manifest = String::new();
    for n in 0..100 {
        writeln!(manifest, "spotify:track:id{n}").unwrap();
    }
    manifest.push_str("spotify:track:blocked\n");
    std::fs::write(&file, manifest).unwrap();
    let result = call(&args);
    assert_eq!(result.error()["code"], "E_QUOTA");
    assert!(
        result
            .stderr
            .contains("spoticli set import: 2 Spotify requests")
    );
    assert_eq!(server.lock().count("GET", "/v1/tracks?ids="), 2);
    assert_eq!(ledger_units(&db, "catalog"), 101);
    let store = Store::open(&db).unwrap();
    let rows = store.load_set("mix").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].uri.as_deref(), Some("spotify:track:trk_old_000"));
    assert!(store.fts_search_tracks("Discovery", 10).unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_genres_stop_the_genre_phase_after_one_batch_and_reruns_skip_it() {
    // 2026 Development Mode: every artist answers `genres: []`.
    let server = spawn_mock(Mock::with_artists("art", 30, 30)).await;
    let db = unique_test_db("empty_genres");
    run(&db, &server, &["sync"]).data();

    let enrich = run(&db, &server, &["enrich", "--skip-features"]);
    let data = enrich.data();
    assert_eq!(data["artists_fetched"], 20, "one probe batch, then stop");
    assert_eq!(
        data["spotify_requests"], 1,
        "the probe batch is one request"
    );
    assert_eq!(data["genres_unavailable"], true);
    assert_eq!(data["remaining_artist_lookups"], 10);
    assert_eq!(data["tracks_with_tags"], 0);
    assert!(
        enrich.warnings().contains("W_GENRES_UNAVAILABLE"),
        "the envelope must carry the warning: {}",
        enrich.stdout
    );
    assert!(
        enrich.stderr.contains("W_GENRES_UNAVAILABLE"),
        "the warning must be printed on stderr too: {}",
        enrich.stderr
    );
    assert_eq!(server.lock().artist_requests(), 1);
    assert!(
        meta(&db, "genres_unavailable").is_some(),
        "mirror_meta must record genres_unavailable"
    );

    // A rerun, with the audio-feature phase this time, sends no artist request at all.
    let rerun = run(&db, &server, &["enrich"]);
    let rerun_data = rerun.data();
    assert_eq!(rerun_data["artists_fetched"], 0);
    assert_eq!(rerun_data["spotify_requests"], 0);
    assert_eq!(rerun_data["reccobeats_requests"], 1);
    assert_eq!(rerun_data["genres_unavailable"], true);
    assert!(rerun.warnings().contains("genre phase skipped"));
    assert_eq!(server.lock().artist_requests(), 1);

    let doctor = run(&db, &server, &["doctor"]).data();
    assert!(doctor["rate_limits"]["genres_unavailable_since"].is_string());

    // `--recheck-genres` clears the record and probes again. Only 10 artists are left, fewer
    // than a probe batch, so the run fetches them and draws no conclusion.
    let recheck = run(
        &db,
        &server,
        &["enrich", "--skip-features", "--recheck-genres"],
    )
    .data();
    assert_eq!(recheck["artists_fetched"], 10);
    assert_eq!(recheck["genres_unavailable"], false);
    assert_eq!(recheck["remaining_artist_lookups"], 0);
    assert_eq!(server.lock().artist_requests(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_retry_after_is_recorded_and_later_processes_send_nothing() {
    // The 2026-12-09 lockout: an artist lookup answers 429 with `Retry-After: 86331`.
    let mut mock = Mock::with_artists("art", 3, 3).with_genres_for_all();
    mock.artist_script.insert(0, Scripted::rate_limited(86_331));
    let server = spawn_mock(mock).await;
    let db = unique_test_db("long_retry_after");
    run(&db, &server, &["sync"]).data();

    let started = Instant::now();
    let first = run(&db, &server, &["enrich", "--skip-features"]);
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "a day-long Retry-After must not be waited out"
    );
    assert_eq!(first.code, 6, "{}", first.stderr);
    let error = first.error();
    assert_eq!(error["code"], "E_RATE_LIMITED");
    assert_eq!(error["retry_after_s"], 86_331);
    assert!(
        error["msg"]
            .as_str()
            .is_some_and(|msg| msg.contains("progress saved")),
        "{error}"
    );
    assert!(
        first.stderr.contains("Spotify blocked until"),
        "the block and its end time must be announced: {}",
        first.stderr
    );
    assert_eq!(server.lock().artist_requests(), 1, "no retry after the 429");
    let recorded: Value = serde_json::from_str(
        &meta(&db, "rate_block.spotify").expect("the block must be recorded in mirror_meta"),
    )
    .expect("block record is JSON");
    assert_eq!(recorded["kind"], "long_retry_after");
    assert_eq!(recorded["context"], "get artists");
    let sent_before = server.lock().spotify_log().len();

    // Every later process that would call Spotify fails fast with zero requests.
    let blocked = |result: &CliResult, what: &str| {
        assert_eq!(result.code, 6, "{what}: {}", result.stderr);
        let error = result.error();
        assert_eq!(error["code"], "E_RATE_LIMITED", "{what}");
        let retry_after = error["retry_after_s"].as_u64().expect("retry_after_s");
        assert!(
            (86_000..=86_331).contains(&retry_after),
            "{what}: retry_after_s={retry_after}"
        );
        let msg = error["msg"].as_str().unwrap_or_default();
        assert!(
            msg.contains("Spotify blocked until") && msg.contains("no request was sent"),
            "{what}: {msg}"
        );
        assert_eq!(
            server.lock().spotify_log().len(),
            sent_before,
            "{what} must not send any request to Spotify: {:?}",
            server.lock().spotify_log()
        );
    };
    blocked(
        &run(&db, &server, &["enrich", "--skip-features"]),
        "second enrich",
    );
    blocked(&run(&db, &server, &["sync"]), "sync");
    blocked(
        &run(
            &db,
            &server,
            &[
                "auth",
                "login",
                "--client-id",
                "cid",
                "--no-browser",
                "--timeout-secs",
                "2",
            ],
        ),
        "auth login",
    );

    // An expired stored token would need a refresh at accounts.spotify.com: not sent either.
    let auth_file = db.with_extension("expired.auth.json");
    std::fs::write(
        &auth_file,
        json!({
            "client_id": "cid",
            "redirect_uri": "http://127.0.0.1:8888/callback",
            "access_token": "AT_expired",
            "refresh_token": "RT_one",
            "expires_at": 0,
            "scope": "playlist-read-private",
            "user_id": "me",
            "display_name": null
        })
        .to_string(),
    )
    .expect("write test auth file");
    let mut with_stored_token = spoticli(&db, &server.base_url);
    with_stored_token
        .env("SPOTICLI_AUTH_FILE", &auth_file)
        .env_remove("SPOTIFY_ACCESS_TOKEN")
        .env_remove("SPOTIFY_USER_ID")
        .arg("sync");
    blocked(
        &finish(with_stored_token),
        "sync with an expired stored token",
    );

    // `doctor` reports the block and its end time from the mirror, without calling Spotify.
    let doctor = run(&db, &server, &["doctor"]).data();
    assert_eq!(doctor["outcome_kind"], "rate_limited");
    let spotify = &doctor["rate_limits"]["spotify"];
    assert_eq!(spotify["blocked"], true);
    assert_eq!(spotify["kind"], "long_retry_after");
    assert_eq!(spotify["until"], recorded["until"]);
    assert!(
        spotify["until"]
            .as_str()
            .is_some_and(|until| until.len() == 20 && until.ends_with('Z')),
        "{spotify}"
    );
    assert!(
        spotify["retry_after_s"]
            .as_u64()
            .is_some_and(|s| s > 86_000)
    );
    assert_eq!(doctor["rate_limits"]["reccobeats"]["blocked"], false);
    assert_eq!(server.lock().spotify_log().len(), sent_before);

    // The block is Spotify's: the ReccoBeats phase still runs when the genre phase is skipped.
    let features_only = run(&db, &server, &["enrich", "--skip-genres"]).data();
    assert_eq!(features_only["reccobeats_requests"], 1);
    assert_eq!(server.lock().recco_requests(), 1);
    assert_eq!(server.lock().spotify_log().len(), sent_before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_exceeded_stops_at_once_and_is_recorded_as_e_quota() {
    // 23 artists: the 20-artist probe batch passes, the batch with the last 3 hits the quota.
    let mut mock = Mock::with_artists("art", 23, 23).with_genres_for_all();
    // Short `Retry-After` on purpose: a quota 429 is never retried, whatever its length.
    mock.artist_script
        .insert(1, Scripted::quota_exceeded(3_600));
    let server = spawn_mock(mock).await;
    let db = unique_test_db("quota");
    run(&db, &server, &["sync"]).data();

    let first = run(&db, &server, &["enrich", "--skip-features"]);
    assert_eq!(first.code, 6, "{}", first.stderr);
    let error = first.error();
    assert_eq!(error["code"], "E_QUOTA");
    assert_eq!(error["retry_after_s"], 3_600);
    assert_eq!(error["retryable"], false);
    assert!(
        error["msg"]
            .as_str()
            .is_some_and(|msg| msg.contains("20 artists fetched")),
        "the batch fetched before the quota error stays saved: {error}"
    );
    assert_eq!(server.lock().artist_requests(), 2);
    let sent_before = server.lock().spotify_log().len();

    let second = run(&db, &server, &["enrich", "--skip-features"]);
    assert_eq!(second.code, 6, "{}", second.stderr);
    assert_eq!(second.error()["code"], "E_QUOTA");
    assert_eq!(server.lock().spotify_log().len(), sent_before);

    let doctor = run(&db, &server, &["doctor"]).data();
    assert_eq!(doctor["rate_limits"]["spotify"]["kind"], "quota_exceeded");
    assert_eq!(server.lock().spotify_log().len(), sent_before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_429_in_one_run_stops_enrich_and_the_rest_resumes_later() {
    // 75 artists in batches of 20 (probe), 50 and 5.
    let mut mock = Mock::with_artists("art", 75, 75).with_genres_for_all();
    // Artist requests: #0 ok, #1 429, #2 retry ok, #3 429 -> the run must stop there.
    mock.artist_script.insert(1, Scripted::rate_limited(1));
    mock.artist_script.insert(3, Scripted::rate_limited(1));
    let server = spawn_mock(mock).await;
    let db = unique_test_db("second_429");
    run(&db, &server, &["sync"]).data();

    let stopped = run(&db, &server, &["enrich", "--skip-features"]);
    assert_eq!(stopped.code, 6, "{}", stopped.stderr);
    let error = stopped.error();
    assert_eq!(error["code"], "E_RATE_LIMITED");
    assert_eq!(
        error["retry_after_s"], 30,
        "a repeated 429 blocks for at least one full 30 s window"
    );
    let msg = error["msg"].as_str().unwrap_or_default();
    assert!(msg.contains("429 twice"), "{msg}");
    assert!(
        msg.contains("progress saved") && msg.contains("70 artists fetched"),
        "{msg}"
    );
    assert_eq!(error["fix"], "spoticli enrich");
    assert_eq!(
        server.lock().artist_requests(),
        4,
        "nothing may be sent after the second 429"
    );

    // An immediate rerun is inside the recorded block: zero requests.
    let sent_before = server.lock().spotify_log().len();
    let too_soon = run(&db, &server, &["enrich", "--skip-features"]);
    assert_eq!(too_soon.code, 6, "{}", too_soon.stderr);
    assert_eq!(too_soon.error()["code"], "E_RATE_LIMITED");
    assert_eq!(server.lock().spotify_log().len(), sent_before);

    // Stand in for the 30 s passing: move the recorded end time into the past.
    let mut block: Value =
        serde_json::from_str(&meta(&db, "rate_block.spotify").expect("the block must be recorded"))
            .expect("block record is JSON");
    assert_eq!(block["kind"], "repeated_429");
    block["until_unix"] = json!(1);
    Store::open(&db)
        .expect("open test mirror")
        .set_meta("rate_block.spotify", &block.to_string())
        .expect("expire the block");

    let resumed = run(&db, &server, &["enrich", "--skip-features"]).data();
    assert_eq!(resumed["artists_fetched"], 5, "only the artists left over");
    assert_eq!(resumed["remaining_artist_lookups"], 0);
    assert_eq!(resumed["tracks_with_tags"], 75);
    assert_eq!(server.lock().artist_requests(), 5);
}

/// Gaps between consecutive Spotify request arrivals, from request `from` (0-based) on.
fn gaps_from(server: &MockServer, from: usize) -> Vec<Duration> {
    let log = server.lock().spotify_log();
    log.windows(2)
        .skip(from.saturating_sub(1))
        .map(|pair| pair[1].0.duration_since(pair[0].0))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_budget_paces_a_sync_before_any_429() {
    // 1 playlist listing + 11 playlists + Liked Songs = 13 requests: 10 back to back, then
    // one every 600 ms under the default 60 requests per 30 s.
    let server = spawn_mock(Mock::with_artists("art", 11, 1)).await;
    let db = unique_test_db("default_budget");
    let mut cmd = spoticli(&db, &server.base_url);
    cmd.env_remove("SPOTICLI_SPOTIFY_BUDGET").arg("sync");
    let data = finish(cmd).data();
    assert_eq!(data["spotify_requests"], 13);
    assert_eq!(data["playlists_hydrated"], 11);

    let paced = gaps_from(&server, 10);
    assert_eq!(paced.len(), 3);
    for gap in &paced {
        assert!(
            *gap >= Duration::from_millis(500),
            "requests past the burst must start 600 ms apart, saw {paced:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_budget_holds_for_a_whole_sync_and_the_cost_is_reported() {
    // SPOTICLI_SPOTIFY_BUDGET=200 per 30 s: 10 back to back, then one every 158 ms.
    let server = spawn_mock(Mock::with_artists("art", 25, 1)).await;
    let db = unique_test_db("configured_budget");
    let mut cmd = spoticli(&db, &server.base_url);
    cmd.env("SPOTICLI_SPOTIFY_BUDGET", "200").arg("sync");
    let data = finish(cmd).data();
    assert_eq!(
        data["spotify_requests"], 27,
        "1 listing + 25 playlists + Liked Songs"
    );
    // The estimate made after the listing: what is left to send, and how long it takes at
    // the budget. The real run below stays inside it.
    let estimate = &data["request_estimate"]["after_listing"];
    assert_eq!(estimate["spotify_requests"], 26);
    assert_eq!(estimate["window_budget"], "200 requests per 30 s");
    assert_eq!(estimate["duration_s"], 5, "26 requests, one per 158 ms");
    assert_eq!(estimate["quota_24h"]["read"]["needed"], 26);

    let log = server.lock().spotify_log();
    assert_eq!(log.len(), 27);
    let paced_span = log[26].0.duration_since(log[9].0);
    assert!(
        paced_span >= Duration::from_millis(2_500),
        "17 paced requests need 17 x 158 ms, took {paced_span:?}"
    );
    // GCRA bound for any 1 s: burst 10 + 1 s / 158 ms + 1 = 17.
    let busiest_second = (0..log.len())
        .map(|lo| {
            log[lo..]
                .iter()
                .take_while(|(at, _)| at.duration_since(log[lo].0) < Duration::from_secs(1))
                .count()
        })
        .max()
        .unwrap_or(0);
    assert!(
        busiest_second <= 17,
        "{busiest_second} requests arrived inside one second"
    );

    let bad = {
        let mut cmd = spoticli(&db, &server.base_url);
        cmd.env("SPOTICLI_SPOTIFY_BUDGET", "fast").arg("sync");
        finish(cmd)
    };
    assert_eq!(bad.code, 2, "{}", bad.stderr);
    assert_eq!(bad.error()["code"], "E_BAD_ARG");
    assert_eq!(server.lock().spotify_log().len(), 27);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn happy_path_fetches_every_genre_and_a_second_sync_skips_unchanged_snapshots() {
    let server = spawn_mock(Mock::with_artists("art", 25, 25).with_genres_for_all()).await;
    let db = unique_test_db("happy");

    let sync = run(&db, &server, &["sync"]).data();
    assert_eq!(sync["playlists_hydrated"], 1);
    assert_eq!(
        sync["spotify_requests"], 3,
        "listing, one playlist, Liked Songs"
    );

    let enrich = run(&db, &server, &["enrich"]);
    let data = enrich.data();
    assert_eq!(
        data["artists_fetched"], 25,
        "a probe batch with genres does not stop the phase"
    );
    assert_eq!(
        data["spotify_requests"], 2,
        "the 20-artist probe batch, then the last 5"
    );
    let estimate = &data["request_estimate"];
    assert_eq!(estimate["reccobeats_requests"], 1);
    assert_eq!(
        estimate["spotify"]["spotify_requests"], 2,
        "the estimate made before the first request matches what was sent"
    );
    assert_eq!(
        estimate["spotify"]["quota_24h"]["catalog"],
        json!({"needed": 25, "used_24h": 0, "cap": 300, "left": 300}),
        "each artist costs one catalog quota unit"
    );
    assert_eq!(estimate["spotify"]["fits_now"], true);
    assert_eq!(data["reccobeats_requests"], 1);
    assert_eq!(data["genres_unavailable"], false);
    assert_eq!(data["artist_lookups_deferred"], 0);
    assert_eq!(data["remaining_artist_lookups"], 0);
    assert_eq!(data["tracks_with_tags"], 25);
    assert!(
        !enrich.stdout.contains("W_GENRES_UNAVAILABLE")
            && !enrich.stdout.contains("W_ARTIST_BUDGET"),
        "{}",
        enrich.stdout
    );
    assert!(
        enrich.stderr.contains("plan: 1 ReccoBeats requests")
            && enrich.stderr.contains("up to 2 Spotify requests")
            && enrich.stderr.contains("catalog 25 of 300 left"),
        "enrich must print its planned request counts and quota use: {}",
        enrich.stderr
    );
    assert_eq!(meta(&db, "genres_unavailable"), None);
    assert_eq!(meta(&db, "rate_block.spotify"), None);

    let doctor = run(&db, &server, &["doctor"]).data();
    assert_eq!(doctor["outcome_kind"], "healthy");
    assert_eq!(doctor["rate_limits"]["spotify"]["blocked"], false);
    assert_eq!(
        doctor["rate_limits"]["spotify"]["budget"],
        "100000 requests per 30 s"
    );
    // The quota ledger: 3 read requests by `sync`, 25 catalog units by `enrich`.
    let quota = &doctor["rate_limits"]["spotify_quota_24h"];
    assert_eq!(
        quota["read"],
        json!({"used_24h": 3, "cap": 600, "left": 597})
    );
    assert_eq!(
        quota["catalog"],
        json!({"used_24h": 25, "cap": 300, "left": 275})
    );
    assert_eq!(
        quota["total"],
        json!({"used_24h": 28, "cap": 600, "left": 572})
    );

    let items_before = server
        .lock()
        .spotify_log()
        .iter()
        .filter(|(_, request)| request.contains("/items"))
        .count();
    let again = run(&db, &server, &["sync"]).data();
    assert_eq!(again["playlists_unchanged_skipped"], 1);
    assert_eq!(again["playlists_hydrated"], 0);
    assert_eq!(again["spotify_requests"], 2, "listing and Liked Songs only");
    let items_after = server
        .lock()
        .spotify_log()
        .iter()
        .filter(|(_, request)| request.contains("/items"))
        .count();
    assert_eq!(
        items_after, items_before,
        "an unchanged snapshot costs no request"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn artist_budget_caps_lookups_per_24_hours() {
    let server = spawn_mock(Mock::with_artists("art", 5, 5).with_genres_for_all()).await;
    let db = unique_test_db("artist_budget");
    run(&db, &server, &["sync"]).data();

    let capped = run(
        &db,
        &server,
        &["enrich", "--skip-features", "--artist-budget", "3"],
    );
    let data = capped.data();
    assert_eq!(data["artists_fetched"], 3);
    assert_eq!(data["artist_lookups_deferred"], 2);
    assert_eq!(data["remaining_artist_lookups"], 2);
    assert!(capped.warnings().contains("W_ARTIST_BUDGET"));

    // The three lookups stay counted for 24 h: the same budget sends nothing more.
    let spent = run(
        &db,
        &server,
        &["enrich", "--skip-features", "--artist-budget", "3"],
    )
    .data();
    assert_eq!(spent["artists_fetched"], 0);
    assert_eq!(spent["spotify_requests"], 0);
    assert_eq!(server.lock().artist_requests(), 1, "one batch of 3");

    // The daily catalog cap does the same without the flag.
    let mut by_cap = spoticli(&db, &server.base_url);
    by_cap
        .env("SPOTICLI_SPOTIFY_DAILY_CAPS", "catalog=3")
        .args(["enrich", "--skip-features"]);
    let by_cap = finish(by_cap);
    assert_eq!(by_cap.data()["artists_fetched"], 0);
    assert!(by_cap.warnings().contains("W_ARTIST_BUDGET"));
    assert_eq!(server.lock().artist_requests(), 1);

    let raised = run(
        &db,
        &server,
        &["enrich", "--skip-features", "--artist-budget", "10"],
    )
    .data();
    assert_eq!(raised["artists_fetched"], 2);
    assert_eq!(raised["remaining_artist_lookups"], 0);
    assert_eq!(server.lock().artist_requests(), 2);
}

/// Units the quota ledger holds for `bucket`, read from the mirror.
fn ledger_units(db: &Path, bucket: &str) -> u64 {
    Store::open(db)
        .expect("open test mirror")
        .quota_units_since("spotify", 0)
        .expect("read quota ledger")
        .into_iter()
        .filter(|(name, _, _)| name == bucket)
        .map(|(_, _, units)| units)
        .sum()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daily_read_cap_stops_a_sync_at_a_resumable_point_and_later_runs_send_nothing() {
    // 20 playlists: a full sync is 1 listing + 20 playlists + Liked Songs = 22 read requests.
    let server = spawn_mock(Mock::with_artists("cap", 40, 2)).await;
    let db = unique_test_db("daily_read_cap");
    let capped_sync = |caps: &str| {
        let mut cmd = spoticli(&db, &server.base_url);
        cmd.env("SPOTICLI_SPOTIFY_DAILY_CAPS", caps).arg("sync");
        finish(cmd)
    };

    let stopped = capped_sync("read=10");
    assert_eq!(stopped.code, 6, "{}", stopped.stderr);
    let error = stopped.error();
    assert_eq!(error["code"], "E_QUOTA");
    let retry_after = error["retry_after_s"].as_u64().expect("retry_after_s");
    assert!(
        (82_800..=90_000).contains(&retry_after),
        "the cap frees when the counted hour is 24 h old: {retry_after}"
    );
    let msg = error["msg"].as_str().unwrap_or_default();
    assert!(
        msg.contains("daily cap reached, request not sent")
            && msg.contains("read bucket 10/10")
            && msg.contains("10 Spotify requests sent")
            && msg.contains("rerun to fetch the rest"),
        "{msg}"
    );
    assert_eq!(error["fix"], "spoticli sync");
    assert!(
        stopped
            .stderr
            .contains("needs 3 days: the run stops at the daily cap"),
        "the estimate after the listing must say the run does not fit: {}",
        stopped.stderr
    );
    assert_eq!(
        server.lock().spotify_log().len(),
        10,
        "the listing and 9 playlists, then nothing"
    );
    assert_eq!(ledger_units(&db, "read"), 10);
    assert_eq!(meta(&db, "rate_block.spotify"), None, "no upstream block");

    // A later process under the same cap sends nothing at all.
    let again = capped_sync("read=10");
    assert_eq!(again.code, 6, "{}", again.stderr);
    assert_eq!(again.error()["code"], "E_QUOTA");
    assert_eq!(server.lock().spotify_log().len(), 10);
    assert_eq!(ledger_units(&db, "read"), 10);

    // With room under the cap the rerun fetches only what is left.
    let resumed = capped_sync("read=100").data();
    assert_eq!(resumed["playlists_unchanged_skipped"], 9);
    assert_eq!(resumed["playlists_hydrated"], 11);
    assert_eq!(
        resumed["spotify_requests"], 13,
        "listing, 11 playlists, Liked Songs"
    );
    let estimate = &resumed["request_estimate"];
    assert_eq!(
        estimate["from_mirror"]["spotify_requests"], 12,
        "before the first request: the listing, the 10 playlists the mirror knows, Liked Songs"
    );
    assert_eq!(
        estimate["after_listing"]["spotify_requests"], 12,
        "after the listing: 11 playlists and Liked Songs"
    );
    assert_eq!(
        estimate["after_listing"]["quota_24h"]["read"],
        json!({"needed": 12, "used_24h": 11, "cap": 100, "left": 89})
    );
    assert_eq!(estimate["after_listing"]["fits_now"], true);
    assert_eq!(estimate["after_listing"]["days_needed"], 1);
    assert_eq!(server.lock().spotify_log().len(), 23);
    assert_eq!(ledger_units(&db, "read"), 23);

    let bad = capped_sync("reads=5");
    assert_eq!(bad.code, 2, "{}", bad.stderr);
    assert_eq!(bad.error()["code"], "E_BAD_ARG");
    assert_eq!(server.lock().spotify_log().len(), 23);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_213_playlists_uses_100_item_pages_and_exact_read_budget() {
    let mut mock = Mock::with_artists("page", 213, 1);
    mock.playlists
        .get_mut("pl_000")
        .unwrap()
        .1
        .extend((0..100).map(|n| format!("extra{n}")));
    mock.playlists.get_mut("pl_001").unwrap().1.clear();
    let server = spawn_mock(mock).await;
    let db = unique_test_db("pages");
    let sync = run(&db, &server, &["sync", "--full"]).data();
    assert_eq!(sync["playlists_hydrated"], 213);
    assert_eq!(sync["spotify_requests"], 220);
    assert_eq!(ledger_units(&db, "read"), 220);
    let mock = server.lock();
    assert_eq!(mock.count("GET", "/v1/me/playlists?limit=50"), 5);
    assert_eq!(mock.count("GET", "/v1/playlists/"), 214);
    assert_eq!(
        mock.count("GET", "/v1/playlists/pl_000/items?limit=100&offset=100"),
        1
    );
    assert_eq!(mock.count("GET", "/v1/me/tracks?limit=50"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paced_refresh_failure_blocks_new_and_precompiled_writes_until_sync() {
    // A rename plus nine pages and two snapshots goes beyond the burst of ten.
    for fail in [true, false] {
        let server = spawn_mock(Mock::with_artists("long", 801, 801)).await;
        let db = unique_test_db(if fail {
            "failed_refresh"
        } else {
            "paced_refresh"
        });
        let call = |args: &[&str]| run(&db, &server, args);
        call(&["sync"]).data();
        let rename = |name: &str| call(&["rename", "p:pl_000", name]);
        let first = rename("First").data();
        let next = rename("Next").data();
        let apply = |plan: &Value| {
            let mut command = spoticli(&db, &server.base_url);
            command.env("SPOTICLI_SPOTIFY_BUDGET", "200").args([
                "plan",
                "apply",
                plan["plan_id"].as_str().unwrap(),
                "--expect",
                plan["digest"].as_str().unwrap(),
            ]);
            finish(command)
        };
        server.lock().fail_closing_snapshot = fail;
        let start = server.lock().log.len();
        let result = apply(&first);
        assert_eq!(result.data()["status"], "completed");
        let mock = server.lock();
        let requests = &mock.log[start..];
        assert_eq!(requests.len(), 12);
        assert_eq!(requests[0].1, "PUT");
        assert!(requests[11].2.ends_with("?fields=snapshot_id"));
        assert!(requests[11].0.duration_since(requests[0].0).as_millis() >= 280);
        let snapshot = mock.playlists["pl_000"].0.clone();
        drop(mock);
        assert_eq!(result.warnings().contains("W_MIRROR_STALE"), fail);
        if fail {
            let row = Store::open(&db)
                .unwrap()
                .list_playlists()
                .unwrap()
                .remove(0);
            assert!(row.snapshot_id.is_none() && row.latest_view_id.is_none());
            for blocked in [rename("Blocked"), apply(&next)] {
                assert_eq!(blocked.error()["code"], "E_STALE");
                assert!(blocked.stderr.contains("sync first"));
            }
            assert_eq!(server.lock().log.len(), start + 12);
            call(&["sync"]).data();
            rename("Recovered").data();
        }
        let row = Store::open(&db)
            .unwrap()
            .resolve_playlist("p:pl_000")
            .unwrap();
        assert_eq!(row.snapshot_id, Some(snapshot));
        assert_eq!(row.item_count, Some(801));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_add_checks_snapshot_and_reuses_verified_pages_in_five_requests() {
    for size in [5, 100] {
        let server = spawn_mock(Mock::with_artists("add", 2 * size, size)).await;
        let db = unique_test_db("bounded_add");
        let call = |args: &[&str]| run(&db, &server, args);
        call(&["sync"]).data();
        let plan = call(&["add", "p:pl_000", "--to", "p:pl_001"]).data();
        let args = [
            "plan",
            "apply",
            plan["plan_id"].as_str().unwrap(),
            "--expect",
            plan["digest"].as_str().unwrap(),
        ];
        let start = server.lock().log.len();
        let result = call(&args).data();
        let expected = if size == 5 { 4 } else { 5 };
        assert_eq!(result["spotify_requests"], expected);
        assert_eq!(result["request_estimate"]["spotify_requests"], expected);
        let mock = server.lock();
        let requests = &mock.log[start..];
        assert_eq!(requests.len(), expected);
        assert!(requests[0].2.ends_with("?fields=snapshot_id"));
        assert_eq!(requests[1].1, "POST");
        assert!(requests[2].2.ends_with("/items?limit=100&offset=0"));
        assert!(requests[expected - 1].2.ends_with("?fields=snapshot_id"));
        let store = Store::open(&db).unwrap();
        let pl = store.resolve_playlist("p:pl_001").unwrap();
        assert_eq!(pl.snapshot_id.as_ref(), Some(&mock.playlists["pl_001"].0));
        assert_eq!(
            store.load_playlist_occurrences(&pl).unwrap().len(),
            2 * size
        );
        drop(mock);
        // A replay must check the changed snapshot and verify the existing tail without appending again.
        call(&args).data();
        assert_eq!(server.lock().count("POST", "/v1/playlists/"), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_or_outdated_post_snapshot_requires_guarded_readback_without_reposting() {
    for (reply, expected) in [(json!({}), 5), (json!({"snapshot_id":"superseded"}), 7)] {
        let mut mock = Mock::with_artists("guard", 4, 2);
        mock.append_reply = Some(reply);
        let server = spawn_mock(mock).await;
        let db = unique_test_db("post_fallback");
        let call = |args: &[&str]| run(&db, &server, args);
        call(&["sync"]).data();
        let plan = call(&["add", "p:pl_000", "--to", "p:pl_001"]).data();
        let result = call(&[
            "plan",
            "apply",
            plan["plan_id"].as_str().unwrap(),
            "--expect",
            plan["digest"].as_str().unwrap(),
        ])
        .data();
        assert_eq!(result["spotify_requests"], expected);
        let row = Store::open(&db)
            .unwrap()
            .resolve_playlist("p:pl_001")
            .unwrap();
        assert_eq!(row.item_count, Some(4));
        let mock = server.lock();
        assert_eq!(mock.count("POST", "/v1/playlists/"), 1);
        assert_eq!(row.snapshot_id.as_ref(), Some(&mock.playlists["pl_001"].0));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changed_append_base_never_posts_against_stale_slots() {
    let server = spawn_mock(Mock::with_artists("base", 4, 2)).await;
    let db = unique_test_db("stale_append");
    let call = |args: &[&str]| run(&db, &server, args);
    call(&["sync"]).data();
    let plan = call(&["add", "p:pl_000", "--to", "p:pl_001"]).data();
    server.lock().playlists.get_mut("pl_001").unwrap().0 = "phone_edit".into();
    let result = call(&[
        "plan",
        "apply",
        plan["plan_id"].as_str().unwrap(),
        "--expect",
        plan["digest"].as_str().unwrap(),
    ]);
    assert_eq!(result.error()["code"], "E_SNAPSHOT_CONFLICT");
    assert_eq!(server.lock().count("POST", "/v1/playlists/"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_apply_estimates_writes_and_never_crosses_the_daily_write_cap() {
    // `pl_000` holds 250 tracks, `pl_001` holds 10.
    let server = spawn_mock(Mock::with_artists("w", 260, 250)).await;
    let db = unique_test_db("plan_apply_cap");
    run(&db, &server, &["sync"]).data();
    let plan_cmd = |caps: &str, args: &[&str]| {
        let mut cmd = spoticli(&db, &server.base_url);
        cmd.env("SPOTICLI_SPOTIFY_DAILY_CAPS", caps).args(args);
        finish(cmd)
    };
    let writes = || {
        let mock = server.lock();
        mock.count("POST", "/v1/playlists/") + mock.count("PUT", "/v1/playlists/")
    };

    // One rename plus the bracketed one-page readback of the new snapshot and slots.
    let rename = run(&db, &server, &["rename", "Playlist pl_001", "Renamed"]).data();
    let renamed = run(
        &db,
        &server,
        &[
            "plan",
            "apply",
            rename["plan_id"].as_str().expect("plan id"),
            "--expect",
            rename["digest"].as_str().expect("digest"),
        ],
    )
    .data();
    assert_eq!(renamed["status"], "completed");
    assert_eq!(renamed["spotify_requests"], 4);
    assert_eq!(renamed["request_estimate"]["spotify_requests"], 4);
    assert_eq!(
        renamed["request_estimate"]["quota_24h"]["write"],
        json!({"needed": 1, "used_24h": 0, "cap": 300, "left": 300})
    );
    assert_eq!(writes(), 1);
    assert_eq!(ledger_units(&db, "write"), 1);

    // Append the 250 tracks of `pl_000` to the 10 of `pl_001`: 3 write requests of at most
    // 100 URIs, 1 preflight snapshot, 3 item pages and 1 closing snapshot.
    let add = run(&db, &server, &["add", "Playlist pl_000", "--to", "Renamed"]).data();
    let plan_id = add["plan_id"].as_str().expect("plan id").to_owned();
    let digest = add["digest"].as_str().expect("digest").to_owned();
    let shown = run(&db, &server, &["plan", "show", &plan_id]).data();
    let estimate = &shown["request_estimate"];
    assert_eq!(estimate["spotify_requests"], 8);
    assert_eq!(
        estimate["quota_24h"]["write"],
        json!({"needed": 3, "used_24h": 1, "cap": 300, "left": 299})
    );
    assert_eq!(estimate["quota_24h"]["read"]["needed"], 5);
    assert_eq!(estimate["quota_24h"]["total"]["needed"], 8);
    assert_eq!(estimate["window_budget"], "100000 requests per 30 s");
    assert_eq!(estimate["fits_now"], true);
    assert_eq!(estimate["days_needed"], 1);
    let sent_before = server.lock().spotify_log().len();
    let apply = [
        "plan",
        "apply",
        plan_id.as_str(),
        "--expect",
        digest.as_str(),
    ];

    // Cap 3, 1 used: the 3 writes fit once the counted hour is 24 h old. The plan is refused
    // before any request, and stderr is one JSON error.
    let refused = plan_cmd("write=3", &apply);
    assert_eq!(refused.code, 6, "{}", refused.stderr);
    let error: Value = serde_json::from_str(refused.stderr.trim())
        .unwrap_or_else(|err| panic!("stderr must be pure JSON ({err}): {}", refused.stderr));
    let error = &error["error"];
    assert_eq!(error["code"], "E_QUOTA");
    assert!(
        error["retry_after_s"]
            .as_u64()
            .is_some_and(|secs| (82_800..=90_000).contains(&secs)),
        "{error}"
    );
    let msg = error["msg"].as_str().unwrap_or_default();
    assert!(
        msg.contains("plan apply not started and no request sent")
            && msg.contains("write 3 of 2 left"),
        "{msg}"
    );
    assert_eq!(server.lock().spotify_log().len(), sent_before);
    assert_eq!(ledger_units(&db, "write"), 1);

    // Cap 2, 1 used: the plan needs more than one day of writes however long it waits, so it
    // runs in daily slices. Today's slice is one write; the run stops there and can resume.
    let sliced = plan_cmd("write=2", &apply);
    assert_eq!(sliced.code, 6, "{}", sliced.stderr);
    let error = sliced.error();
    assert_eq!(error["code"], "E_QUOTA");
    let fix = error["fix"].as_str().unwrap_or_default().to_owned();
    assert!(fix.starts_with("spoticli run resume "), "{error}");
    assert_eq!(writes(), 2, "one more write, then the cap");
    assert_eq!(ledger_units(&db, "write"), 2);
    assert_eq!(server.lock().playlists["pl_001"].1.len(), 110);
    let run_id = fix.trim_start_matches("spoticli run resume ");
    assert_eq!(
        run(&db, &server, &["run", "show", run_id]).data()["status"],
        "partial"
    );

    // Still at the cap: the resume sends no write.
    let too_soon = plan_cmd("write=2", &["run", "resume", run_id]);
    assert_eq!(too_soon.code, 6, "{}", too_soon.stderr);
    assert_eq!(too_soon.error()["code"], "E_QUOTA");
    assert_eq!(writes(), 2);

    // With room under the cap the resume sends the two batches that are left.
    let resumed = run(&db, &server, &["run", "resume", run_id]).data();
    assert_eq!(resumed["status"], "completed");
    assert_eq!(
        resumed["request_estimate"]["quota_24h"]["write"]["needed"],
        3
    );
    assert_eq!(writes(), 4);
    assert_eq!(ledger_units(&db, "write"), 4);
    assert_eq!(server.lock().playlists["pl_001"].1.len(), 260);
    let doctor = run(&db, &server, &["doctor"]).data();
    assert_eq!(
        doctor["rate_limits"]["spotify_quota_24h"]["write"],
        json!({"used_24h": 4, "cap": 300, "left": 296})
    );
}
