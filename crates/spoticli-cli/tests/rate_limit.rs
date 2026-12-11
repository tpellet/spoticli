#![forbid(unsafe_code)]
//! End-to-end rate-limit behaviour of the real `spoticli` binary against a local mock of
//! Spotify and `ReccoBeats`. Only the HTTP boundary is fake; nothing here reaches the network,
//! and every run uses its own temporary mirror and auth file.

use std::collections::BTreeMap;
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
        match (method, path) {
            ("GET", "/v1/me") => ok(json!({"id": "me", "display_name": "Rate Tester"})),
            ("GET", "/v1/me/playlists") => ok(json!({
                "next": null,
                "items": self.playlists.iter().map(|(id, (snapshot, artists))| json!({
                    "id": id,
                    "name": format!("Playlist {id}"),
                    "description": "",
                    "owner": {"id": "me"},
                    "collaborative": false,
                    "public": false,
                    "snapshot_id": snapshot,
                    "items": {"total": artists.len()}
                })).collect::<Vec<_>>()
            })),
            ("GET", "/v1/me/tracks") => ok(json!({"total": 0, "next": null, "items": []})),
            ("GET", "/v1/recco/audio-features") => ok(json!({"content": []})),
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
                        ok(json!({"snapshot_id": snapshot}))
                    }
                    Some(_) => (400, None, json!({"error": "more than 100 uris"})),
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
                    Some((snapshot, artists)) => ok(json!({
                        "snapshot_id": snapshot,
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
                                "is_playable": true,
                                "artists": [{"id": artist, "name": format!("Name of {artist}")}],
                                "album": {"name": "Album", "release_date": "2024-06-15"}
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
        json!({"used_24h": 3, "cap": 800, "left": 797})
    );
    assert_eq!(
        quota["catalog"],
        json!({"used_24h": 25, "cap": 300, "left": 275})
    );
    assert_eq!(
        quota["total"],
        json!({"used_24h": 28, "cap": 1100, "left": 1072})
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

    // One rename: one write request, reported with its estimate.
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
    assert_eq!(renamed["spotify_requests"], 1);
    assert_eq!(renamed["request_estimate"]["spotify_requests"], 1);
    assert_eq!(
        renamed["request_estimate"]["quota_24h"]["write"],
        json!({"needed": 1, "used_24h": 0, "cap": 300, "left": 300})
    );
    assert_eq!(writes(), 1);
    assert_eq!(ledger_units(&db, "write"), 1);

    // Append the 250 tracks of `pl_000` to the 10 of `pl_001`: 3 write requests of at most
    // 100 URIs, 1 + 6 pages to read the target before and after, 6 pages to refresh the mirror.
    let add = run(&db, &server, &["add", "Playlist pl_000", "--to", "Renamed"]).data();
    let plan_id = add["plan_id"].as_str().expect("plan id").to_owned();
    let digest = add["digest"].as_str().expect("digest").to_owned();
    let shown = run(&db, &server, &["plan", "show", &plan_id]).data();
    let estimate = &shown["request_estimate"];
    assert_eq!(estimate["spotify_requests"], 16);
    assert_eq!(
        estimate["quota_24h"]["write"],
        json!({"needed": 3, "used_24h": 1, "cap": 300, "left": 299})
    );
    assert_eq!(estimate["quota_24h"]["read"]["needed"], 13);
    assert_eq!(estimate["quota_24h"]["total"]["needed"], 16);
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
