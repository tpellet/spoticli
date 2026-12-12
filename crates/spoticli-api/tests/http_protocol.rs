#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use spoticli_api::{
    DEFAULT_SCOPES, RateBlock, RateBlockHook, RateBlockKind, ReccoBeatsClient,
    RemotePlaylistItemsOutcome, RequestBudget, RetryPolicy, SpotifyClient, TokenRefresher,
    parse_streaming_history_json,
};
use spoticli_core::{ErrorCode, ItemKind};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    target: String,
    auth: Option<String>,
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

    fn ok_json(payload: &Value) -> Self {
        Self::json(200, "OK", payload)
    }

    fn with_header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

async fn read_http_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    let header_end;

    loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }

    let header_text = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();

    let mut content_length = 0usize;
    let mut auth = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            } else if name.eq_ignore_ascii_case("authorization") {
                auth = Some(value.trim().to_owned());
            }
        }
    }

    while buf.len() < header_end + content_length {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }

    let body_end = (header_end + content_length).min(buf.len());
    let body = String::from_utf8_lossy(&buf[header_end..body_end]).into_owned();

    Some(RecordedRequest {
        method,
        target,
        auth,
        body,
    })
}

async fn spawn_mock_server<F>(handler: F) -> (String, Arc<Mutex<Vec<RecordedRequest>>>)
where
    F: Fn(usize, &RecordedRequest) -> MockResponse + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener local addr");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_bg = Arc::clone(&recorded);
    let handler = Arc::new(handler);

    tokio::spawn(async move {
        let mut seq = 0usize;
        while let Ok((mut stream, _)) = listener.accept().await {
            let Some(req) = read_http_request(&mut stream).await else {
                continue;
            };
            let idx = seq;
            seq += 1;
            {
                let mut guard = recorded_bg.lock().expect("lock recorded requests");
                guard.push(req.clone());
            }

            let resp = handler(idx, &req);
            let mut raw = format!(
                "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                resp.status,
                resp.reason,
                resp.body.len()
            );
            for (k, v) in resp.headers {
                use std::fmt::Write as _;
                let _ = write!(raw, "{k}: {v}\r\n");
            }
            raw.push_str("\r\n");
            raw.push_str(&resp.body);

            let _ = stream.write_all(raw.as_bytes()).await;
            let _ = stream.flush().await;
            let _ = stream.shutdown().await;
        }
    });

    (format!("http://{addr}"), recorded)
}

fn track_item_json(idx: usize, key: &str) -> Value {
    json!({
        "added_at": format!("2026-01-{:02}T12:00:00Z", (idx % 28) + 1),
        "is_local": false,
        key: {
            "type": "track",
            "id": format!("trk_{idx:03}"),
            "uri": format!("spotify:track:trk_{idx:03}"),
            "name": format!("Track {idx}"),
            "is_local": false,
            "is_playable": true,
            "artists": [{"name": "Artist One"}, {"name": "Artist Two"}],
            "album": {"name": "Album X", "release_date": "2024-06-15"},
            "external_ids": {"isrc": format!("USXYZ24{:05}", idx)}
        }
    })
}

#[tokio::test]
async fn fetch_playlist_items_paginates_55_mixed_items_across_two_pages() {
    let (base_url, recorded) = spawn_mock_server(|_idx, req| {
        if req.target == "/playlists/pl_mix?fields=snapshot_id" {
            return MockResponse::ok_json(&json!({"snapshot_id":"snap_55"}));
        }
        // A server can return a short first page. Advance by observed items, not requested limit.
        if req.target == "/playlists/pl_mix/items?limit=100&offset=0" {
            let mut items = Vec::with_capacity(50);
            for i in 0..47 {
                items.push(track_item_json(i, "item"));
            }
            items.push(json!({
                "added_at": "2023-02-01T00:00:00Z",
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
            items.push(json!({
                "added_at": "2025-05-01T09:30:00Z",
                "is_local": false,
                "item": {
                    "type": "episode",
                    "id": "ep_42",
                    "uri": "spotify:episode:ep_42",
                    "name": "Episode 42",
                    "release_date": "2025-04-29",
                    "is_playable": true,
                    "show": {"name": "Sound Cast", "publisher": "Wave Media"}
                }
            }));
            items.push(json!({
                "added_at": "2020-07-01T00:00:00Z",
                "is_local": false,
                "item": null
            }));
            MockResponse::ok_json(&json!({
                "total": 55,
                "next": "https://api.spotify.com/v1/playlists/pl_mix/items?limit=100&offset=50",
                "items": items
            }))
        } else if req.target == "/playlists/pl_mix/items?limit=100&offset=50" {
            let items = vec![
                track_item_json(50, "track"),
                track_item_json(51, "track"),
                track_item_json(52, "item"),
                track_item_json(53, "item"),
                json!({
                    "added_at": "2019-01-01T00:00:00Z",
                    "is_local": false,
                    "track": null
                }),
            ];
            MockResponse::ok_json(&json!({
                "total": 55,
                "next": null,
                "items": items
            }))
        } else {
            MockResponse::json(404, "Not Found", &json!({"error": "unexpected target"}))
        }
    })
    .await;

    let client = SpotifyClient::with_base_url(&base_url, "test-token").expect("build client");
    let outcome = client
        .fetch_playlist_state("pl_mix")
        .await
        .expect("fetch paginated items");

    let RemotePlaylistItemsOutcome::Hydrated { snapshot_id, items } = outcome else {
        panic!("expected Hydrated outcome");
    };
    assert_eq!(snapshot_id.as_deref(), Some("snap_55"));
    assert_eq!(items.len(), 55);

    assert_eq!(items[0].kind, ItemKind::Track);
    assert_eq!(items[0].track_id.as_deref(), Some("trk_000"));
    assert_eq!(items[0].artist, "Artist One, Artist Two");
    assert_eq!(items[0].album, "Album X");
    assert_eq!(items[0].year, Some(2024));
    assert_eq!(items[0].isrc.as_deref(), Some("USXYZ2400000"));
    assert_eq!(items[0].playable, Some(true));

    assert_eq!(items[47].kind, ItemKind::Local);
    assert_eq!(items[47].track_id, None);
    assert_eq!(
        items[47].uri.as_deref(),
        Some("spotify:local:Burial:Untrue:Archangel:240")
    );
    assert_eq!(items[47].title, "Archangel (Vinyl Rip)");

    assert_eq!(items[48].kind, ItemKind::Episode);
    assert_eq!(items[48].track_id.as_deref(), Some("ep_42"));
    assert_eq!(items[48].artist, "Wave Media");
    assert_eq!(items[48].album, "Sound Cast");
    assert_eq!(items[48].year, Some(2025));

    assert_eq!(items[49].kind, ItemKind::Unavailable);
    assert_eq!(items[49].track_id, None);
    assert_eq!(items[49].uri, None);
    assert_eq!(items[49].playable, Some(false));

    assert_eq!(items[50].kind, ItemKind::Track);
    assert_eq!(items[50].track_id.as_deref(), Some("trk_050"));
    assert_eq!(items[54].kind, ItemKind::Unavailable);

    let reqs = recorded.lock().expect("lock recorded");
    assert_eq!(reqs.len(), 4);
    assert!(
        reqs.iter()
            .all(|r| r.method == "GET" && r.auth.as_deref() == Some("Bearer test-token"))
    );
    assert_eq!(reqs[0].target, "/playlists/pl_mix?fields=snapshot_id");
    assert_eq!(reqs[1].target, "/playlists/pl_mix/items?limit=100&offset=0");
    assert_eq!(
        reqs[2].target,
        "/playlists/pl_mix/items?limit=100&offset=50"
    );
    assert_eq!(reqs[3].target, reqs[0].target);
}

#[tokio::test]
async fn snapshot_change_discards_mixed_pages_and_restarts_at_zero() {
    let (base_url, recorded) = spawn_mock_server(|idx, req| match req.target.as_str() {
        "/playlists/moving?fields=snapshot_id" => MockResponse::ok_json(&json!({
            "snapshot_id": if idx == 0 { "old" } else { "current" }
        })),
        "/playlists/moving/items?limit=100&offset=0" => MockResponse::ok_json(&json!({
            "items":[track_item_json(idx, "item")], "next":"more"
        })),
        "/playlists/moving/items?limit=100&offset=1" => MockResponse::ok_json(&json!({
            "items":[track_item_json(idx, "item")], "next":null
        })),
        _ => MockResponse::json(404, "Not Found", &json!({})),
    })
    .await;
    let client = SpotifyClient::with_base_url(&base_url, "test-token").unwrap();
    let RemotePlaylistItemsOutcome::Hydrated { snapshot_id, items } =
        client.fetch_playlist_state("moving").await.unwrap()
    else {
        panic!("expected accessible playlist");
    };
    assert_eq!(snapshot_id.as_deref(), Some("current"));
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].track_id.as_deref(), Some("trk_005"));
    assert_eq!(items[1].track_id.as_deref(), Some("trk_006"));
    assert_eq!(recorded.lock().unwrap().len(), 8);
}

#[tokio::test]
async fn unstable_or_missing_snapshot_fails_closed_after_at_most_three_retries() {
    for missing in [false, true] {
        let (base_url, recorded) = spawn_mock_server(move |idx, req| {
            if req.target == "/playlists/moving?fields=snapshot_id" {
                if missing {
                    return MockResponse::ok_json(&json!({}));
                }
                return MockResponse::ok_json(&json!({"snapshot_id":format!("v{idx}")}));
            }
            MockResponse::ok_json(&json!({"items":[], "next":null}))
        })
        .await;
        let client = SpotifyClient::with_base_url(&base_url, "test-token").unwrap();
        let err = client.fetch_playlist_state("moving").await.unwrap_err();
        assert_eq!(err.code, ErrorCode::ESnapshotConflict);
        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), if missing { 1 } else { 12 });
        assert!(reqs.iter().all(|r| r.method == "GET"));
    }
}

#[tokio::test]
async fn fetch_playlist_items_returns_restricted_on_403() {
    let (base_url, recorded) = spawn_mock_server(|_idx, _req| {
        MockResponse::json(
            403,
            "Forbidden",
            &json!({"error": {"status": 403, "message": "Forbidden in Development Mode"}}),
        )
    })
    .await;

    let client = SpotifyClient::with_base_url(&base_url, "test-token").expect("build client");
    let outcome = client
        .fetch_playlist_items("37i9dQZF1DXcBWIGoYBM5M")
        .await
        .expect("403 must map to Restricted, not Err");

    assert_eq!(outcome, RemotePlaylistItemsOutcome::Restricted);
    let reqs = recorded.lock().expect("lock recorded");
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0].target,
        "/playlists/37i9dQZF1DXcBWIGoYBM5M/items?limit=100&offset=0"
    );
}

#[tokio::test]
async fn retry_after_429_retries_automatically_and_succeeds_on_second_attempt() {
    let (base_url, recorded) = spawn_mock_server(|idx, _req| {
        if idx == 0 {
            MockResponse::json(429, "Too Many Requests", &json!({"error": "rate_limited"}))
                .with_header("Retry-After", "1")
        } else {
            MockResponse::ok_json(&json!({
                "next": null,
                "items": [track_item_json(1, "item")]
            }))
        }
    })
    .await;

    let client = SpotifyClient::with_base_url(&base_url, "test-token").expect("build client");
    let started = Instant::now();
    let outcome = client
        .fetch_playlist_items("pl_retry")
        .await
        .expect("should succeed after 429 retry");
    let elapsed = started.elapsed();

    assert!(
        elapsed.as_millis() >= 900,
        "expected ~1s Retry-After sleep, elapsed={elapsed:?}"
    );
    let RemotePlaylistItemsOutcome::Hydrated { snapshot_id, items } = outcome else {
        panic!("expected Hydrated outcome after retry");
    };
    assert_eq!(snapshot_id, None);
    assert_eq!(items.len(), 1);

    let reqs = recorded.lock().expect("lock recorded");
    assert_eq!(reqs.len(), 2);
}

#[tokio::test]
async fn retry_after_429_enforces_max_sleep_threshold_and_retry_cap() {
    let (long_url, long_recorded) = spawn_mock_server(|_idx, _req| {
        MockResponse::json(429, "Too Many Requests", &json!({"error": "rate_limited"}))
            .with_header("Retry-After", "10")
    })
    .await;

    let long_client = SpotifyClient::with_base_url(&long_url, "test-token").expect("build client");
    let started = Instant::now();
    let err = long_client
        .list_user_playlists()
        .await
        .expect_err("Retry-After > 2s must return ERateLimited without sleeping");
    assert!(
        started.elapsed().as_secs() < 2,
        "must not sleep when Retry-After > 2s"
    );
    assert_eq!(err.code, ErrorCode::ERateLimited);
    assert_eq!(err.retry_after_s, Some(10));
    assert_eq!(long_recorded.lock().expect("lock").len(), 1);

    let (cap_url, cap_recorded) = spawn_mock_server(|_idx, _req| {
        MockResponse::json(429, "Too Many Requests", &json!({"error": "rate_limited"}))
            .with_header("Retry-After", "0")
    })
    .await;

    let cap_client = SpotifyClient::with_base_url(&cap_url, "test-token").expect("build client");
    let err = cap_client
        .list_user_playlists()
        .await
        .expect_err("the second 429 of a run must stop it");
    assert_eq!(err.code, ErrorCode::ERateLimited);
    assert_eq!(
        err.retry_after_s,
        Some(30),
        "a repeated 429 blocks for at least one full 30 s window"
    );
    assert_eq!(
        cap_recorded.lock().expect("lock").len(),
        2,
        "one retry after the first 429, none after the second"
    );
}

/// Collects every [`RateBlock`] a client reports.
fn block_recorder() -> (RateBlockHook, Arc<Mutex<Vec<RateBlock>>>) {
    let blocks = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&blocks);
    let hook: RateBlockHook = Arc::new(move |block: &RateBlock| {
        sink.lock().expect("lock blocks").push(block.clone());
    });
    (hook, blocks)
}

/// 40 requests per rolling 2 s: 10 back to back, then one every 66 ms (133 ms after a 429).
const QUICK_BUDGET: RequestBudget = RequestBudget {
    max_requests: 40,
    window: Duration::from_secs(2),
    burst: 10,
};

#[tokio::test]
async fn budget_caps_request_starts_in_every_rolling_window() {
    let arrivals = Arc::new(Mutex::new(Vec::new()));
    let arrivals_bg = Arc::clone(&arrivals);
    let (base_url, _) = spawn_mock_server(move |_idx, _req| {
        arrivals_bg
            .lock()
            .expect("lock arrivals")
            .push(Instant::now());
        MockResponse::ok_json(&json!({"artists": [null]}))
    })
    .await;

    // 6 requests per rolling second: 2 back to back, then one every 250 ms.
    let budget = RequestBudget {
        max_requests: 6,
        window: Duration::from_secs(1),
        burst: 2,
    };
    let client = SpotifyClient::with_base_url(&base_url, "test-token")
        .expect("build client")
        .with_budget(budget);
    let started = Instant::now();
    for idx in 0..12 {
        client
            .get_artists(&[format!("artist_{idx}")])
            .await
            .expect("get artists");
    }
    let elapsed = started.elapsed();

    let arrivals = arrivals.lock().expect("lock arrivals");
    assert_eq!(arrivals.len(), 12);
    assert_eq!(client.requests_sent(), 12);
    let busiest = (0..arrivals.len())
        .map(|lo| {
            arrivals[lo..]
                .iter()
                .take_while(|at| at.duration_since(arrivals[lo]) < budget.window)
                .count()
        })
        .max()
        .unwrap_or(0);
    assert!(
        busiest <= 6,
        "{busiest} requests arrived inside one rolling second; the budget is 6"
    );
    assert!(
        elapsed >= Duration::from_millis(2_400),
        "12 requests at 6 per second with a burst of 2 need 10 x 250 ms, took {elapsed:?}"
    );
}

#[tokio::test]
async fn second_429_in_one_run_stops_it_and_nothing_more_is_sent() {
    let (base_url, recorded) = spawn_mock_server(|idx, _req| match idx {
        0 | 2 => MockResponse::json(
            429,
            "Too Many Requests",
            &json!({"error": {"status": 429, "message": "API rate limit exceeded"}}),
        )
        .with_header("Retry-After", "1"),
        _ => MockResponse::ok_json(&json!({"next": null, "items": []})),
    })
    .await;
    let (hook, blocks) = block_recorder();
    let client = SpotifyClient::with_base_url(&base_url, "test-token")
        .expect("build client")
        .with_retry_policy(RetryPolicy::PATIENT)
        .with_budget(QUICK_BUDGET)
        .with_rate_block_hook(hook);

    let started = Instant::now();
    client
        .list_user_playlists()
        .await
        .expect("the first 429 is waited out and retried once");
    assert!(
        started.elapsed() >= Duration::from_millis(900),
        "the retry must wait for Retry-After: 1"
    );

    let err = client
        .list_user_playlists()
        .await
        .expect_err("the second 429 of the run must stop it, even under the patient policy");
    assert_eq!(err.code, ErrorCode::ERateLimited);
    assert_eq!(
        err.retry_after_s,
        Some(2),
        "the block lasts max(Retry-After, one budget window)"
    );
    assert_eq!(recorded.lock().expect("lock").len(), 3);

    let again = client
        .fetch_playlist_items("pl_after_stop")
        .await
        .expect_err("a stopped client must refuse every later request");
    assert_eq!(again.code, ErrorCode::ERateLimited);
    assert!(again.retry_after_s.is_some());
    assert_eq!(
        recorded.lock().expect("lock").len(),
        3,
        "no request may be sent after the stop"
    );

    let blocks = blocks.lock().expect("lock blocks");
    let kinds: Vec<RateBlockKind> = blocks.iter().map(|b| b.kind).collect();
    assert_eq!(
        kinds,
        [RateBlockKind::Pause, RateBlockKind::RepeatedRateLimit]
    );
    assert_eq!(blocks[0].retry_after_secs, 1);
    assert_eq!(blocks[1].retry_after_secs, 2);
    assert_eq!(blocks[1].upstream, "Spotify");
    assert_eq!(blocks[1].context, "list playlists");
    assert_eq!(blocks[1].requests_sent, 3);
}

#[tokio::test]
async fn quota_exceeded_and_long_retry_after_stop_without_any_retry() {
    let (quota_url, quota_recorded) = spawn_mock_server(|_idx, _req| {
        MockResponse::json(
            429,
            "Too Many Requests",
            &json!({"error": {
                "status": 429,
                "message": "Too many requests",
                "reason": "QUOTA_EXCEEDED"
            }}),
        )
        .with_header("Retry-After", "1")
    })
    .await;
    let (hook, blocks) = block_recorder();
    let client = SpotifyClient::with_base_url(&quota_url, "test-token")
        .expect("build client")
        .with_retry_policy(RetryPolicy::PATIENT)
        .with_rate_block_hook(hook);
    let err = client
        .get_artists(&["artist_a".to_owned()])
        .await
        .expect_err("a quota 429 must never be retried, however short its Retry-After");
    assert_eq!(err.code, ErrorCode::EQuota);
    assert_eq!(err.retry_after_s, Some(1));
    let again = client
        .get_artists(&["artist_b".to_owned()])
        .await
        .expect_err("the client stays stopped after a quota 429");
    assert_eq!(again.code, ErrorCode::EQuota);
    assert_eq!(quota_recorded.lock().expect("lock").len(), 1);
    {
        let blocks = blocks.lock().expect("lock blocks");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].kind, RateBlockKind::QuotaExceeded);
        assert_eq!(blocks[0].context, "get artists");
    }

    // The 2026-12-09 lockout: an ordinary 429 with `Retry-After: 86331`.
    let (long_url, long_recorded) = spawn_mock_server(|_idx, _req| {
        MockResponse::json(
            429,
            "Too Many Requests",
            &json!({"error": {"status": 429, "message": "Too many requests"}}),
        )
        .with_header("Retry-After", "86331")
    })
    .await;
    let (hook, blocks) = block_recorder();
    let client = SpotifyClient::with_base_url(&long_url, "test-token")
        .expect("build client")
        .with_retry_policy(RetryPolicy::PATIENT)
        .with_rate_block_hook(hook);
    let started = Instant::now();
    let err = client
        .get_artists(&["artist_a".to_owned()])
        .await
        .expect_err("a day-long Retry-After must fail at once");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(err.code, ErrorCode::ERateLimited);
    assert_eq!(err.retry_after_s, Some(86_331));
    assert_eq!(long_recorded.lock().expect("lock").len(), 1);
    let blocks = blocks.lock().expect("lock blocks");
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].kind, RateBlockKind::LongRetryAfter);
    assert_eq!(blocks[0].retry_after_secs, 86_331);
}

#[tokio::test]
async fn server_errors_are_retried_for_reads_but_never_for_adds() {
    let (read_url, read_recorded) = spawn_mock_server(|idx, _req| {
        if idx == 0 {
            MockResponse::json(503, "Service Unavailable", &json!({"error": "busy"}))
        } else {
            MockResponse::ok_json(&json!({"next": null, "items": []}))
        }
    })
    .await;
    let client = SpotifyClient::with_base_url(&read_url, "test-token").expect("build client");
    let playlists = client
        .list_user_playlists()
        .await
        .expect("a read must survive one 503");
    assert!(playlists.is_empty());
    assert_eq!(read_recorded.lock().expect("lock").len(), 2);

    let (add_url, add_recorded) = spawn_mock_server(|_idx, _req| {
        MockResponse::json(
            500,
            "Internal Server Error",
            &json!({"error": "maybe applied"}),
        )
    })
    .await;
    let client = SpotifyClient::with_base_url(&add_url, "test-token").expect("build client");
    let err = client
        .add_playlist_items("pl_edit", &["spotify:track:a".to_owned()], None)
        .await
        .expect_err("an add answered with 500 may have been applied, so it must not be resent");
    assert_eq!(err.code, ErrorCode::ENetwork);
    assert_eq!(add_recorded.lock().expect("lock").len(), 1);
}

#[tokio::test]
async fn a_rate_limit_spaces_out_every_later_request() {
    let (calm_url, _) =
        spawn_mock_server(|_idx, _req| MockResponse::ok_json(&json!({"next": null, "items": []})))
            .await;
    let calm = SpotifyClient::with_base_url(&calm_url, "test-token").expect("build client");
    let started = Instant::now();
    for _ in 0..4 {
        calm.list_user_playlists().await.expect("list playlists");
    }
    let calm_elapsed = started.elapsed();

    let (limited_url, limited_recorded) = spawn_mock_server(|idx, _req| {
        if idx == 0 {
            MockResponse::json(429, "Too Many Requests", &json!({"error": "rate_limited"}))
                .with_header("Retry-After", "0")
        } else {
            MockResponse::ok_json(&json!({"next": null, "items": []}))
        }
    })
    .await;
    let limited = SpotifyClient::with_base_url(&limited_url, "test-token")
        .expect("build client")
        .with_budget(QUICK_BUDGET);
    limited
        .list_user_playlists()
        .await
        .expect("retried after the 429");
    let started = Instant::now();
    for _ in 0..3 {
        limited.list_user_playlists().await.expect("list playlists");
    }
    let limited_elapsed = started.elapsed();

    assert!(
        calm_elapsed.as_millis() < 200,
        "a short command fits in the burst and must not wait: {calm_elapsed:?}"
    );
    assert!(
        limited_elapsed.as_millis() >= 380,
        "after a 429 the burst is gone and starts are 133 ms apart (twice the 66 ms spacing): {limited_elapsed:?}"
    );
    assert_eq!(limited_recorded.lock().expect("lock").len(), 5);
}

#[tokio::test]
async fn reccobeats_waits_out_a_rate_limit_instead_of_failing() {
    let (base_url, recorded) = spawn_mock_server(|idx, _req| {
        if idx == 0 {
            MockResponse::json(429, "Too Many Requests", &json!({"error": "slow down"}))
                .with_header("Retry-After", "1")
        } else {
            MockResponse::ok_json(&json!({"content": [{
                "id": "0b6c5b1e-recco",
                "href": "https://open.spotify.com/track/trk_a",
                "tempo": 121.0,
                "energy": 0.8,
                "valence": 0.4
            }]}))
        }
    })
    .await;
    let client = ReccoBeatsClient::new(&base_url).expect("build client");
    let started = Instant::now();
    let found = client
        .fetch_audio_features_batch(&["trk_a".to_owned(), "trk_unknown".to_owned()])
        .await
        .expect("a 429 must be waited out");

    assert!(
        started.elapsed().as_millis() >= 900,
        "expected the 1 s Retry-After wait"
    );
    assert_eq!(found.len(), 1, "unknown tracks are omitted, not errors");
    assert_eq!(found[0].0, "trk_a");
    assert!(found[0].1.tempo.is_some_and(|t| (t - 121.0).abs() < 1e-9));
    assert_eq!(recorded.lock().expect("lock").len(), 2);
}

#[tokio::test]
async fn save_library_uris_batches_45_uris_into_two_requests() {
    let (base_url, recorded) =
        spawn_mock_server(|_idx, _req| MockResponse::ok_json(&json!({}))).await;

    let client = SpotifyClient::with_base_url(&base_url, "test-token").expect("build client");
    let uris: Vec<String> = (0..45)
        .map(|i| format!("spotify:track:lib_{i:03}"))
        .collect();

    let calls = client
        .save_library_uris(&uris)
        .await
        .expect("save library uris");
    assert_eq!(calls, 2);

    let reqs = recorded.lock().expect("lock recorded");
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].method, "PUT");
    assert_eq!(reqs[1].method, "PUT");

    let first_uris = reqs[0]
        .target
        .strip_prefix("/me/library?uris=")
        .expect("batch 1 target prefix");
    let second_uris = reqs[1]
        .target
        .strip_prefix("/me/library?uris=")
        .expect("batch 2 target prefix");
    assert_eq!(first_uris.split(',').count(), 40);
    assert_eq!(second_uris.split(',').count(), 5);
    assert!(first_uris.contains("spotify%3Atrack%3Alib_000"));
    assert!(second_uris.contains("spotify%3Atrack%3Alib_044"));
}

#[tokio::test]
async fn list_user_playlists_paginates_across_pages() {
    let (base_url, recorded) = spawn_mock_server(|_idx, req| {
        if req.target == "/me/playlists?limit=50&offset=0" {
            MockResponse::ok_json(&json!({
                "next": "https://api.spotify.com/v1/me/playlists?limit=50&offset=2",
                "items": [
                    {
                        "id": "pl_1",
                        "name": "Late Night",
                        "description": null,
                        "owner": {"id": "user_me"},
                        "collaborative": false,
                        "public": false,
                        "snapshot_id": "snap_1",
                        "items": {"total": 18}
                    },
                    null
                ]
            }))
        } else if req.target == "/me/playlists?limit=50&offset=2" {
            MockResponse::ok_json(&json!({
                "next": null,
                "items": [
                    {
                        "id": "pl_2",
                        "name": "Shared Crate",
                        "description": "Collab mix",
                        "owner": {"id": "friend_1"},
                        "collaborative": true,
                        "public": null,
                        "snapshot_id": "snap_2",
                        "tracks": {"total": 7}
                    }
                ]
            }))
        } else {
            MockResponse::json(404, "Not Found", &json!({"error": "unexpected"}))
        }
    })
    .await;

    let client = SpotifyClient::with_base_url(&base_url, "test-token").expect("build client");
    let playlists = client.list_user_playlists().await.expect("list playlists");

    assert_eq!(playlists.len(), 2);
    assert_eq!(playlists[0].id, "pl_1");
    assert_eq!(playlists[0].description, "");
    assert_eq!(playlists[0].owner_id, "user_me");
    assert!(!playlists[0].collaborative);
    assert_eq!(playlists[0].public, Some(false));
    assert_eq!(playlists[0].tracks_total, Some(18));

    assert_eq!(playlists[1].id, "pl_2");
    assert_eq!(playlists[1].description, "Collab mix");
    assert_eq!(playlists[1].owner_id, "friend_1");
    assert!(playlists[1].collaborative);
    assert_eq!(playlists[1].public, None);
    assert_eq!(playlists[1].tracks_total, Some(7));

    assert_eq!(recorded.lock().expect("lock").len(), 2);
}

#[tokio::test]
async fn playlist_write_methods_chunk_and_forward_snapshots() {
    let (base_url, recorded) = spawn_mock_server(|idx, _req| {
        MockResponse::ok_json(&json!({"snapshot_id": format!("snap_{}", idx + 1)}))
    })
    .await;

    let client = SpotifyClient::with_base_url(&base_url, "test-token").expect("build client");
    let uris: Vec<String> = (0..105)
        .map(|i| format!("spotify:track:w_{i:03}"))
        .collect();

    let add_snap = client
        .add_playlist_items("pl_edit", &uris, Some(3))
        .await
        .expect("add playlist items");
    assert_eq!(add_snap.as_deref(), Some("snap_2"));

    let del_snap = client
        .delete_playlist_uris("pl_edit", &uris, Some("snap_init"))
        .await
        .expect("delete playlist uris");
    assert_eq!(del_snap.as_deref(), Some("snap_4"));

    let move_snap = client
        .range_move_playlist_item("pl_edit", 10, 2, 3, Some("snap_4"))
        .await
        .expect("range move item");
    assert_eq!(move_snap.as_deref(), Some("snap_5"));

    client
        .update_playlist_details("pl_edit", Some("Renamed"), None, Some(false))
        .await
        .expect("update playlist details");

    let reqs = recorded.lock().expect("lock recorded");
    assert_eq!(reqs.len(), 6);

    assert_eq!(reqs[0].method, "POST");
    assert_eq!(reqs[0].target, "/playlists/pl_edit/items");
    let add_body_0: Value = serde_json::from_str(&reqs[0].body).expect("parse add chunk 0");
    assert_eq!(
        add_body_0["uris"].as_array().expect("uris array").len(),
        100
    );
    assert_eq!(add_body_0["position"], json!(3));

    let add_body_1: Value = serde_json::from_str(&reqs[1].body).expect("parse add chunk 1");
    assert_eq!(add_body_1["uris"].as_array().expect("uris array").len(), 5);
    assert_eq!(add_body_1["position"], json!(103));

    assert_eq!(reqs[2].method, "DELETE");
    assert_eq!(reqs[2].target, "/playlists/pl_edit/items");
    let del_body_0: Value = serde_json::from_str(&reqs[2].body).expect("parse del chunk 0");
    assert_eq!(
        del_body_0["items"].as_array().expect("items array").len(),
        100
    );
    assert_eq!(del_body_0["items"][0]["uri"], json!("spotify:track:w_000"));
    assert_eq!(del_body_0["snapshot_id"], json!("snap_init"));

    let del_body_1: Value = serde_json::from_str(&reqs[3].body).expect("parse del chunk 1");
    assert_eq!(
        del_body_1["items"].as_array().expect("items array").len(),
        5
    );
    assert_eq!(del_body_1["snapshot_id"], json!("snap_3"));

    assert_eq!(reqs[4].method, "PUT");
    assert_eq!(reqs[4].target, "/playlists/pl_edit/items");
    let move_body: Value = serde_json::from_str(&reqs[4].body).expect("parse move body");
    assert_eq!(
        move_body,
        json!({
            "range_start": 10,
            "insert_before": 2,
            "range_length": 3,
            "snapshot_id": "snap_4"
        })
    );

    assert_eq!(reqs[5].method, "PUT");
    assert_eq!(reqs[5].target, "/playlists/pl_edit");
    let update_body: Value = serde_json::from_str(&reqs[5].body).expect("parse update body");
    assert_eq!(update_body, json!({"name": "Renamed", "public": false}));
}

#[tokio::test]
async fn fetch_liked_tracks_stops_early_when_watermark_matches() {
    let (base_url, recorded) = spawn_mock_server(|_idx, req| {
        if req.target == "/me/tracks?limit=50&offset=0" {
            MockResponse::ok_json(&json!({
                "total": 120,
                "next": "https://api.spotify.com/v1/me/tracks?limit=50&offset=3",
                "items": [
                    {
                        "added_at": "2026-03-03T10:00:00Z",
                        "track": {
                            "type": "track",
                            "id": "liked_new_1",
                            "uri": "spotify:track:liked_new_1",
                            "name": "Fresh One",
                            "artists": [{"name": "Band A"}],
                            "album": {"name": "LP 1", "release_date": "2026-01-01"}
                        }
                    },
                    {
                        "added_at": "2026-03-02T10:00:00Z",
                        "track": {
                            "type": "track",
                            "id": "liked_new_2",
                            "uri": "spotify:track:liked_new_2",
                            "name": "Fresh Two",
                            "artists": [{"name": "Band B"}],
                            "album": {"name": "LP 2", "release_date": "2025-11-01"}
                        }
                    },
                    {
                        "added_at": "2026-03-01T10:00:00Z",
                        "track": {
                            "type": "track",
                            "id": "liked_wm",
                            "uri": "spotify:track:liked_wm",
                            "name": "Watermark Song",
                            "artists": [{"name": "Band C"}],
                            "album": {"name": "LP 3", "release_date": "2024-01-01"}
                        }
                    }
                ]
            }))
        } else {
            MockResponse::ok_json(&json!({
                "total": 120,
                "next": null,
                "items": [
                    {
                        "added_at": "2026-02-01T10:00:00Z",
                        "track": {
                            "type": "track",
                            "id": "liked_older",
                            "uri": "spotify:track:liked_older",
                            "name": "Older Song",
                            "artists": [{"name": "Band D"}],
                            "album": {"name": "LP 4", "release_date": "2020-01-01"}
                        }
                    }
                ]
            }))
        }
    })
    .await;

    let client = SpotifyClient::with_base_url(&base_url, "test-token").expect("build client");
    let hit = client
        .fetch_liked_tracks(Some(("liked_wm", "2026-03-01T10:00:00Z")))
        .await
        .expect("watermark sync");
    assert!(hit.hit_watermark);
    assert_eq!(hit.total, 120);
    assert_eq!(hit.items.len(), 2);
    assert_eq!(hit.items[0].track_id.as_deref(), Some("liked_new_1"));
    assert_eq!(hit.items[1].track_id.as_deref(), Some("liked_new_2"));
    assert_eq!(recorded.lock().expect("lock").len(), 1);

    let miss = client
        .fetch_liked_tracks(Some(("deleted_wm", "2025-01-01T00:00:00Z")))
        .await
        .expect("watermark miss falls back to full scan");
    assert!(!miss.hit_watermark);
    assert_eq!(miss.total, 120);
    assert_eq!(miss.items.len(), 4);
    assert_eq!(recorded.lock().expect("lock").len(), 3);
}

#[test]
fn parse_streaming_history_json_computes_exact_plays_skips_and_ordering() {
    let raw = r#"[
        {
            "ts": "2025-02-10T14:00:00Z",
            "ms_played": 210000,
            "spotify_track_uri": "spotify:track:trk_b",
            "reason_end": "trackdone"
        },
        {
            "ts": "2025-02-12T18:30:00Z",
            "ms_played": 45000,
            "spotify_track_uri": "spotify:track:trk_b",
            "reason_end": "fwdbtn"
        },
        {
            "ts": "2025-01-01T08:00:00Z",
            "ms_played": 215000,
            "spotify_track_uri": "spotify:track:trk_a",
            "reason_end": "trackdone"
        },
        {
            "ts": "2025-01-05T09:00:00Z",
            "ms_played": 30000,
            "spotify_track_uri": "spotify:track:trk_a",
            "reason_end": "endplay"
        },
        {
            "ts": "2025-01-03T10:00:00Z",
            "ms_played": 12000,
            "spotify_track_uri": "spotify:track:trk_a",
            "reason_end": "fwdbtn"
        },
        {
            "ts": "2025-01-04T11:00:00Z",
            "ms_played": 5000,
            "spotify_track_uri": "spotify:track:trk_a",
            "reason_end": "endplay"
        },
        {
            "ts": "2025-01-02T07:00:00Z",
            "ms_played": 180000,
            "spotify_track_uri": "spotify:track:trk_a",
            "reason_end": "trackdone"
        },
        {
            "ts": "2025-01-06T00:00:00Z",
            "ms_played": 900000,
            "spotify_track_uri": null,
            "reason_end": "trackdone"
        },
        {
            "ts": "2025-01-07T00:00:00Z",
            "ms_played": 600000,
            "spotify_track_uri": "spotify:episode:ep_ignored",
            "reason_end": "trackdone"
        }
    ]"#;

    let stats = parse_streaming_history_json(raw).expect("parse streaming history");
    assert_eq!(stats.len(), 2);

    assert_eq!(stats[0].track_id, "trk_a");
    assert_eq!(stats[0].uri, "spotify:track:trk_a");
    assert_eq!(stats[0].plays, 3);
    assert_eq!(stats[0].skips, 2);
    assert!((stats[0].skip_rate - 0.4).abs() < 1e-9);
    assert_eq!(
        stats[0].last_played_at.as_deref(),
        Some("2025-01-05T09:00:00Z")
    );

    assert_eq!(stats[1].track_id, "trk_b");
    assert_eq!(stats[1].uri, "spotify:track:trk_b");
    assert_eq!(stats[1].plays, 2);
    assert_eq!(stats[1].skips, 1);
    assert!((stats[1].skip_rate - 0.5).abs() < 1e-9);
    assert_eq!(
        stats[1].last_played_at.as_deref(),
        Some("2025-02-12T18:30:00Z")
    );

    let err = parse_streaming_history_json("{not-an-array")
        .expect_err("malformed JSON must return EBadArg");
    assert_eq!(err.code, ErrorCode::EBadArg);
}

#[tokio::test]
async fn token_refresh_on_401_retries_once_and_persists_across_reads_and_mutations() {
    let (base_url, recorded) = spawn_mock_server(|_idx, req| {
        if req.target == "/me" {
            if req.auth.as_deref() == Some("Bearer fresh-token-1") {
                MockResponse::ok_json(&json!({"id": "user_me", "display_name": "Listener"}))
            } else {
                MockResponse::json(401, "Unauthorized", &json!({"error": "expired"}))
            }
        } else if req.method == "POST" && req.target == "/playlists/pl_edit/items" {
            if req.auth.as_deref() == Some("Bearer fresh-token-2") {
                MockResponse::ok_json(&json!({"snapshot_id": "snap_after_refresh"}))
            } else {
                MockResponse::json(401, "Unauthorized", &json!({"error": "expired"}))
            }
        } else {
            MockResponse::json(404, "Not Found", &json!({"error": "unexpected"}))
        }
    })
    .await;

    let refresh_calls = Arc::new(AtomicUsize::new(0));
    let refresh_calls_cb = Arc::clone(&refresh_calls);
    let refresher: TokenRefresher = Arc::new(move || {
        let n = refresh_calls_cb.fetch_add(1, Ordering::SeqCst) + 1;
        Box::pin(async move { Ok(format!("fresh-token-{n}")) })
    });

    let client = SpotifyClient::with_base_url(&base_url, "expired-token")
        .expect("build client")
        .with_token_refresher(refresher);
    let cloned = client.clone();

    // Read request hits 401 -> refreshes once -> succeeds with fresh-token-1.
    let profile = client
        .current_user()
        .await
        .expect("401 read should recover via refresher");
    assert_eq!(profile.id, "user_me");
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);

    // Subsequent read on cloned client reuses persisted fresh-token-1 with no extra refresh.
    let profile_again = cloned
        .current_user()
        .await
        .expect("cloned client should observe refreshed token");
    assert_eq!(profile_again.id, "user_me");
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);

    // POST mutation (Replay::RateLimitOnly) hitting 401 -> refreshes to fresh-token-2 and retries once.
    let snap = client
        .add_playlist_items("pl_edit", &["spotify:track:t1".to_owned()], None)
        .await
        .expect("401 POST mutation should refresh and retry once");
    assert_eq!(snap.as_deref(), Some("snap_after_refresh"));
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 2);

    // Subsequent POST mutation reuses persisted fresh-token-2 directly.
    let snap_again = cloned
        .add_playlist_items("pl_edit", &["spotify:track:t2".to_owned()], None)
        .await
        .expect("subsequent POST should reuse refreshed token");
    assert_eq!(snap_again.as_deref(), Some("snap_after_refresh"));
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 2);

    let reqs = recorded.lock().expect("lock recorded");
    assert_eq!(reqs.len(), 6);
    assert_eq!(reqs[0].method, "GET");
    assert_eq!(reqs[0].auth.as_deref(), Some("Bearer expired-token"));
    assert_eq!(reqs[1].method, "GET");
    assert_eq!(reqs[1].auth.as_deref(), Some("Bearer fresh-token-1"));
    assert_eq!(reqs[2].method, "GET");
    assert_eq!(reqs[2].auth.as_deref(), Some("Bearer fresh-token-1"));
    assert_eq!(reqs[3].method, "POST");
    assert_eq!(reqs[3].auth.as_deref(), Some("Bearer fresh-token-1"));
    assert_eq!(reqs[4].method, "POST");
    assert_eq!(reqs[4].auth.as_deref(), Some("Bearer fresh-token-2"));
    assert_eq!(reqs[5].method, "POST");
    assert_eq!(reqs[5].auth.as_deref(), Some("Bearer fresh-token-2"));
}

#[tokio::test]
async fn consecutive_401_after_refresh_does_not_loop_and_returns_eauth() {
    let (base_url, recorded) = spawn_mock_server(|_idx, _req| {
        MockResponse::json(401, "Unauthorized", &json!({"error": "invalid_token"}))
    })
    .await;

    let refresh_calls = Arc::new(AtomicUsize::new(0));
    let refresh_calls_cb = Arc::clone(&refresh_calls);
    let refresher: TokenRefresher = Arc::new(move || {
        refresh_calls_cb.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok("refreshed-but-still-rejected".to_owned()) })
    });

    let client = SpotifyClient::with_base_url(&base_url, "expired-token")
        .expect("build client")
        .with_token_refresher(refresher);

    let err = client
        .current_user()
        .await
        .expect_err("second consecutive 401 must fail with EAuth");
    assert_eq!(err.code, ErrorCode::EAuth);
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);

    let reqs = recorded.lock().expect("lock recorded");
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].auth.as_deref(), Some("Bearer expired-token"));
    assert_eq!(
        reqs[1].auth.as_deref(),
        Some("Bearer refreshed-but-still-rejected")
    );
}

#[tokio::test]
async fn reccobeats_parses_href_with_query_fragment_trailing_slash_and_rejects_empty() {
    let (base_url, _recorded) = spawn_mock_server(|_idx, _req| {
        MockResponse::ok_json(&json!({"content": [
            {
                "href": "https://open.spotify.com/track/trk_query?si=abc&foo=bar",
                "tempo": 120.0
            },
            {
                "href": "https://open.spotify.com/track/trk_frag#frag",
                "energy": 0.75
            },
            {
                "href": "https://open.spotify.com/track/trk_both/?si=abc&foo=bar#frag",
                "valence": 0.5
            },
            {
                "href": "https://open.spotify.com/track/trk_slash/",
                "danceability": 0.65
            },
            {
                "href": "",
                "tempo": 99.0
            },
            {
                "href": "/",
                "tempo": 99.0
            },
            {
                "href": "?si=onlyquery",
                "tempo": 99.0
            },
            {
                "href": "#onlyfrag",
                "tempo": 99.0
            },
            {
                "href": null,
                "tempo": 99.0
            }
        ]}))
    })
    .await;

    let client = ReccoBeatsClient::new(&base_url).expect("build client");
    let found = client
        .fetch_audio_features_batch(&[
            "trk_query".to_owned(),
            "trk_frag".to_owned(),
            "trk_both".to_owned(),
            "trk_slash".to_owned(),
        ])
        .await
        .expect("fetch audio features");

    let ids: Vec<&str> = found.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, vec!["trk_query", "trk_frag", "trk_both", "trk_slash"]);
    assert!(found[0].1.tempo.is_some_and(|t| (t - 120.0).abs() < 1e-9));
    assert!(found[1].1.energy.is_some_and(|e| (e - 0.75).abs() < 1e-9));
    assert!(found[2].1.valence.is_some_and(|v| (v - 0.5).abs() < 1e-9));
    assert!(
        found[3]
            .1
            .danceability
            .is_some_and(|d| (d - 0.65).abs() < 1e-9)
    );
}

#[test]
fn default_scopes_contains_valid_web_api_scopes_and_excludes_invalid_names() {
    let expected = [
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
    assert_eq!(DEFAULT_SCOPES, expected);

    for invalid in [
        "playlist-read",
        "playlist-modify",
        "user-modify",
        "app-remote-control",
        "streaming",
    ] {
        assert!(
            !DEFAULT_SCOPES.contains(&invalid),
            "DEFAULT_SCOPES must not include invalid/non-Web-API scope `{invalid}`"
        );
    }
}
