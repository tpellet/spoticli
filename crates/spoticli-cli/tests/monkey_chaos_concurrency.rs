#![forbid(unsafe_code)]

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Barrier, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use spoticli_core::{AudioFeatures, Coverage, ItemKind, PlaylistRecord};
use spoticli_store::{IngestItem, Store};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
struct ChildOutput {
    status: Option<i32>,
    stdout: String,
    stderr: String,
}

#[derive(Debug, Clone)]
struct HttpRequest {
    method: String,
    target: String,
    body: String,
}

fn unique_db(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock must be after UNIX_EPOCH")
        .as_nanos();
    let serial = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "spoticli_monkey_{label}_{}_{}_{}.sqlite3",
        std::process::id(),
        nanos,
        serial
    ))
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

fn run_cli<I, S>(db: &Path, args: I) -> ChildOutput
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = Command::new(env!("CARGO_BIN_EXE_spoticli"))
        .arg("--db")
        .arg(db)
        .arg("--json")
        .args(args)
        .output()
        .expect("spoticli subprocess must start");
    ChildOutput {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn run_cli_with_base_url<I, S>(db: &Path, args: I, base_url: &str) -> ChildOutput
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = Command::new(env!("CARGO_BIN_EXE_spoticli"))
        .arg("--db")
        .arg(db)
        .arg("--json")
        .env("SPOTIFY_ACCESS_TOKEN", "monkey-test-token")
        .env("SPOTIFY_API_BASE_URL", base_url)
        .args(args)
        .output()
        .expect("spoticli subprocess must start");
    ChildOutput {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn describe_child(label: &str, output: &ChildOutput) -> String {
    format!(
        "{label}: status={:?}\nstdout:\n{}\nstderr:\n{}",
        output.status, output.stdout, output.stderr
    )
}

fn track_item(id: &str, title: &str, artist: &str, pos: usize) -> IngestItem {
    IngestItem {
        kind: ItemKind::Track,
        track_id: Some(id.to_owned()),
        uri: Some(format!("spotify:track:{id}")),
        title: title.to_owned(),
        artist: artist.to_owned(),
        album: "Chaos Test Album".to_owned(),
        year: Some(2020 + pos as i32),
        isrc: Some(format!("USCHAOS{pos:06}")),
        added_at: Some(format!("2026-01-{day:02}T12:00:00Z", day = (pos % 28) + 1)),
        playable: Some(true),
    }
}

fn playlist(id: &str, name: &str, snapshot_id: &str, item_count: usize) -> PlaylistRecord {
    PlaylistRecord {
        id: id.to_owned(),
        short_ref: String::new(),
        name: name.to_owned(),
        description: "Monkey-test playlist".to_owned(),
        owner_id: "me".to_owned(),
        owned_by_me: true,
        collaborative: false,
        public: Some(false),
        snapshot_id: Some(snapshot_id.to_owned()),
        coverage: Coverage::Complete,
        item_count: Some(item_count),
        latest_view_id: None,
        last_added_at: None,
    }
}

fn seed_chaos_mirror(db: &Path) {
    let mut store = Store::open(db).expect("open chaos mirror");
    let playlist_id = "37i9CHAOSMIRROR001";
    let items: Vec<IngestItem> = (0..12)
        .map(|pos| {
            track_item(
                &format!("chaos_track_{pos:02}"),
                &format!("House Chaos Track {pos:02}"),
                if pos % 2 == 0 {
                    "House Mechanics"
                } else {
                    "Night House"
                },
                pos,
            )
        })
        .collect();
    store
        .upsert_playlist_meta(&playlist(
            playlist_id,
            "House Chaos Mirror",
            "snap_chaos_v1",
            items.len(),
        ))
        .expect("seed chaos playlist metadata");
    store
        .ingest_playlist_view(
            playlist_id,
            Some("snap_chaos_v1"),
            Coverage::Complete,
            "2026-12-06T08:00:00Z",
            &items,
        )
        .expect("seed chaos playlist items");

    for (pos, item) in items.iter().enumerate() {
        let track_id = item.track_id.as_deref().expect("track id in chaos seed");
        store
            .upsert_features(
                track_id,
                &AudioFeatures {
                    tempo: Some(90.0 + pos as f64),
                    energy: Some(0.35 + (pos as f64 / 40.0)),
                    valence: Some(0.45),
                    danceability: Some(0.72),
                    acousticness: Some(0.12),
                    instrumentalness: Some(0.08),
                },
            )
            .expect("seed chaos audio features");
        store
            .add_tags(track_id, &["house", "chaos", "concurrency"])
            .expect("seed chaos tags");
    }
}

fn seed_snapshot_mirror(db: &Path) {
    let mut store = Store::open(db).expect("open snapshot mirror");
    let playlist_id = "37i9SNAPSHOTCHAOS001";
    let items = vec![
        track_item("snapshot_zulu", "Zulu", "Snapshot Band", 0),
        track_item("snapshot_alpha", "Alpha", "Snapshot Band", 1),
    ];
    store
        .upsert_playlist_meta(&playlist(
            playlist_id,
            "Snapshot Conflict Playlist",
            "snap_v1",
            items.len(),
        ))
        .expect("seed snapshot playlist metadata");
    store
        .ingest_playlist_view(
            playlist_id,
            Some("snap_v1"),
            Coverage::Complete,
            "2026-12-06T08:00:00Z",
            &items,
        )
        .expect("seed snapshot playlist items");
}

fn seed_resolution_mirror(db: &Path) {
    let store = Store::open(db).expect("open resolution mirror");
    for (id, name) in [
        ("road_trip_0001", "Road Trip"),
        ("road_trip_2019_0001", "Road Trip 2019"),
        ("37i9AAAA", "Alpha Prefix A"),
        ("37i9AAAB", "Alpha Prefix B"),
    ] {
        store
            .upsert_playlist_meta(&playlist(id, name, "snap_resolution_v1", 0))
            .expect("seed resolution playlist metadata");
    }
}

fn assert_no_child_failures(outputs: &[(String, ChildOutput)]) {
    let failures: Vec<String> = outputs
        .iter()
        .filter_map(|(label, output)| {
            let combined = format!("{}\n{}", output.stdout, output.stderr);
            let lower = combined.to_ascii_lowercase();
            let lock_error = lower.contains("database is locked") || lower.contains("sqlite_busy");
            let panic_error = lower.contains("panicked at") || lower.contains("thread 'main'");
            if output.status != Some(0) || lock_error || panic_error {
                Some(describe_child(label, output))
            } else {
                None
            }
        })
        .collect();

    assert!(
        failures.is_empty(),
        "parallel CLI child failure or unhandled SQLite busy error:\n{}",
        failures.join("\n\n")
    );
}

fn find_error(stderr: &str) -> Value {
    serde_json::from_str(stderr.trim()).expect("CLI error must be JSON")
}

fn header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

async fn read_http_request(stream: &mut TcpStream) -> Option<HttpRequest> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0_u8; 2048];
    let header_end = loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = header_end(&buf) {
            break pos + 4;
        }
    };

    let headers = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = headers.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let content_length = lines
        .filter_map(|line| line.split_once(':'))
        .find_map(|(name, value)| {
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap_or_default())
        })
        .unwrap_or_default();

    while buf.len() < header_end + content_length {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body_end = (header_end + content_length).min(buf.len());
    Some(HttpRequest {
        method,
        target,
        body: String::from_utf8_lossy(&buf[header_end..body_end]).into_owned(),
    })
}

async fn spawn_snapshot_server() -> (String, Arc<Mutex<Vec<HttpRequest>>>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind snapshot mock server");
    let address = listener.local_addr().expect("snapshot mock server address");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let requests_bg = Arc::clone(&requests);

    let _server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let requests = Arc::clone(&requests_bg);
            tokio::spawn(async move {
                let Some(request) = read_http_request(&mut stream).await else {
                    return;
                };
                requests
                    .lock()
                    .expect("snapshot request mutex")
                    .push(request);
                let body = json!({
                    "snapshot_id": "snap_external_phone_edit_v2",
                    "total": 0,
                    "next": null,
                    "items": []
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    (format!("http://{address}"), requests)
}

#[test]
fn sixteen_processes_hammer_one_shared_sqlite_mirror() {
    let db = unique_db("parallel_hammer");
    seed_chaos_mirror(&db);

    let mut jobs = Vec::with_capacity(16);
    jobs.push(("triage-1".to_owned(), strings(&["triage"])));
    jobs.push(("triage-2".to_owned(), strings(&["triage"])));
    jobs.push((
        "find-house".to_owned(),
        strings(&["find", "house", "--mode", "hybrid"]),
    ));
    for index in 1..=8 {
        jobs.push((
            format!("select-w{index}"),
            vec![
                "select".to_owned(),
                "p:37i9".to_owned(),
                "--where".to_owned(),
                "bpm:>0".to_owned(),
                "--save-as".to_owned(),
                format!("s:w{index}"),
            ],
        ));
    }
    jobs.push((
        "split-1".to_owned(),
        strings(&["split", "p:37i9", "--k", "3"]),
    ));
    jobs.push((
        "split-2".to_owned(),
        strings(&["split", "p:37i9", "--k", "4"]),
    ));
    jobs.push(("audit-dead".to_owned(), strings(&["audit", "dead"])));
    jobs.push((
        "audit-potpourri".to_owned(),
        strings(&["audit", "potpourri", "--min-items", "1"]),
    ));
    jobs.push(("plan-ls".to_owned(), strings(&["plan", "ls"])));
    debug_assert_eq!(jobs.len(), 16);

    let barrier = Arc::new(Barrier::new(jobs.len() + 1));
    let handles: Vec<_> = jobs
        .into_iter()
        .map(|(label, args)| {
            let barrier = Arc::clone(&barrier);
            let db = db.clone();
            thread::spawn(move || {
                barrier.wait();
                (label, run_cli(&db, &args))
            })
        })
        .collect();
    barrier.wait();

    let outputs: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().expect("hammer worker thread must finish"))
        .collect();
    assert_no_child_failures(&outputs);

    let store = Store::open(&db).expect("shared mirror must reopen after hammer");
    let summary = store.triage().expect("shared mirror must remain queryable");
    assert_eq!(summary.playlists_total, 1);
    assert_eq!(summary.tracks_total, 12);
    assert_eq!(
        summary.sets_saved, 8,
        "all eight named-set writes must survive"
    );
    let plans = store
        .list_plans()
        .expect("shared plan table must be readable");
    assert_eq!(
        plans.len(),
        2,
        "both concurrent split plan writes must survive without count-derived ID collision; persisted plans: {plans:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn external_snapshot_conflict_aborts_before_remote_mutation_and_records_partial_run() {
    let db = unique_db("snapshot_conflict");
    seed_snapshot_mirror(&db);

    let sort = run_cli(
        &db,
        strings(&["sort", "p:37i9SNAPSHOTCHAOS001", "--by", "title"]),
    );
    assert_eq!(sort.status, Some(0), "{}", describe_child("sort", &sort));
    let sort_json: Value = serde_json::from_str(&sort.stdout).expect("sort output must be JSON");
    let plan_id = sort_json["data"]["plan_id"]
        .as_str()
        .expect("sort plan id")
        .to_owned();
    let digest = sort_json["data"]["digest"]
        .as_str()
        .expect("sort plan digest")
        .to_owned();
    assert_eq!(
        sort_json["data"]["steps"][0]["expected_snapshot"],
        "snap_v1"
    );

    let (base_url, requests) = spawn_snapshot_server().await;
    let apply_args = vec![
        "plan".to_owned(),
        "apply".to_owned(),
        plan_id.clone(),
        "--expect".to_owned(),
        digest,
    ];
    let apply = run_cli_with_base_url(&db, &apply_args, &base_url);
    assert_eq!(
        apply.status,
        Some(7),
        "snapshot conflict must use E_SNAPSHOT_CONFLICT exit code: {}",
        describe_child("plan apply", &apply)
    );
    let apply_error = find_error(&apply.stderr);
    assert_eq!(apply_error["error"]["code"], "E_SNAPSHOT_CONFLICT");
    assert!(
        apply_error["error"]["msg"]
            .as_str()
            .is_some_and(|msg| msg.contains("snap_external_phone_edit_v2")),
        "error must name the external snapshot: {apply_error}"
    );

    let run_ls = run_cli(&db, strings(&["run", "ls"]));
    assert_eq!(
        run_ls.status,
        Some(0),
        "{}",
        describe_child("run ls", &run_ls)
    );
    let run_json: Value = serde_json::from_str(&run_ls.stdout).expect("run ls output must be JSON");
    let runs = run_json["data"].as_array().expect("run list array");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["plan_id"], plan_id);
    assert_eq!(runs[0]["status"], "partial");

    let observed = requests.lock().expect("snapshot request mutex").clone();
    assert!(
        !observed.is_empty(),
        "plan apply must fetch the live playlist snapshot"
    );
    // Items pages carry no snapshot_id on Spotify, so the guard reads the playlist snapshot
    // before and after paging and compares the two.
    let targets: Vec<&str> = observed
        .iter()
        .map(|request| request.target.as_str())
        .collect();
    assert_eq!(
        targets,
        [
            "/playlists/37i9SNAPSHOTCHAOS001?fields=snapshot_id",
            "/playlists/37i9SNAPSHOTCHAOS001/items?limit=100&offset=0",
            "/playlists/37i9SNAPSHOTCHAOS001?fields=snapshot_id",
        ],
        "snapshot check must issue only the expected GET requests: {observed:?}"
    );
    assert!(
        observed
            .iter()
            .all(|request| request.method == "GET" && request.body.is_empty()),
        "snapshot check must only read: {observed:?}"
    );
    assert!(
        observed
            .iter()
            .all(|request| !matches!(request.method.as_str(), "POST" | "PUT" | "DELETE")),
        "snapshot conflict must abort before any remote mutation: {observed:?}"
    );
}

#[test]
fn ambiguous_prefix_name_resolution_and_pkce_exit_contracts_are_stable() {
    let db = unique_db("resolution_contracts");
    seed_resolution_mirror(&db);

    let exact_name = run_cli(&db, strings(&["show", "Road Trip"]));
    assert_eq!(
        exact_name.status,
        Some(0),
        "exact name must resolve: {}",
        describe_child("show Road Trip", &exact_name)
    );
    let exact_json: Value =
        serde_json::from_str(&exact_name.stdout).expect("exact show output must be JSON");
    assert_eq!(exact_json["data"]["name"], "Road Trip");

    let ambiguous_name = run_cli(&db, strings(&["show", "Road"]));
    assert_eq!(ambiguous_name.status, Some(4));
    let ambiguous_name_error = find_error(&ambiguous_name.stderr);
    assert_eq!(ambiguous_name_error["error"]["code"], "E_AMBIGUOUS");
    let name_candidates = ambiguous_name_error["error"]["candidates"]
        .as_array()
        .expect("name ambiguity candidates");
    assert!(
        name_candidates
            .iter()
            .any(|candidate| { candidate["name"].as_str() == Some("Road Trip") })
    );
    assert!(
        name_candidates
            .iter()
            .any(|candidate| { candidate["name"].as_str() == Some("Road Trip 2019") })
    );

    let ambiguous_prefix = run_cli(&db, strings(&["show", "p:37i9AAA"]));
    assert_eq!(ambiguous_prefix.status, Some(4));
    let ambiguous_prefix_error = find_error(&ambiguous_prefix.stderr);
    assert_eq!(ambiguous_prefix_error["error"]["code"], "E_AMBIGUOUS");
    let prefix_candidates = ambiguous_prefix_error["error"]["candidates"]
        .as_array()
        .expect("prefix ambiguity candidates");
    assert_eq!(prefix_candidates.len(), 2);

    let unique_prefix = run_cli(&db, strings(&["show", "p:37i9AAAA"]));
    assert_eq!(
        unique_prefix.status,
        Some(0),
        "full unique prefix must resolve: {}",
        describe_child("show p:37i9AAAA", &unique_prefix)
    );
    let unique_json: Value =
        serde_json::from_str(&unique_prefix.stdout).expect("unique prefix output must be JSON");
    assert_eq!(unique_json["data"]["id"], "37i9AAAA");

    let bad_redirect = run_cli(
        &db,
        strings(&[
            "auth",
            "login",
            "--no-browser",
            "--client-id",
            "abc",
            "--redirect-uri",
            "http://localhost:8888/callback",
        ]),
    );
    assert_eq!(bad_redirect.status, Some(2));
    let bad_redirect_error = find_error(&bad_redirect.stderr);
    assert_eq!(bad_redirect_error["error"]["code"], "E_BAD_ARG");
    let bad_redirect_msg = bad_redirect_error["error"]["msg"]
        .as_str()
        .expect("bad redirect error message");
    assert!(bad_redirect_msg.contains("localhost"));
    assert!(
        bad_redirect_error["error"]["fix"]
            .as_str()
            .is_some_and(|fix| fix.contains("127.0.0.1")),
        "bad redirect fix must explain the explicit loopback IP rule: {bad_redirect_error}"
    );
}
