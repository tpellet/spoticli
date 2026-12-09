#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};
use spoticli::run_from_iter;
use spoticli_core::{AudioFeatures, Coverage, ItemKind, PlaylistRecord};
use spoticli_store::{IngestItem, Store};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn unique_test_db(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before unix epoch")
        .as_nanos();
    let serial = NEXT_DB.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "spoticli_monkey_{label}_{}_{}_{}.sqlite3",
        std::process::id(),
        nanos,
        serial
    ))
}

fn playlist(
    id: &str,
    name: &str,
    description: &str,
    owner_id: &str,
    owned_by_me: bool,
    coverage: Coverage,
) -> PlaylistRecord {
    PlaylistRecord {
        id: id.to_owned(),
        short_ref: format!("p:{id}"),
        name: name.to_owned(),
        description: description.to_owned(),
        owner_id: owner_id.to_owned(),
        owned_by_me,
        collaborative: false,
        public: Some(!owned_by_me),
        snapshot_id: Some(format!("snap-{id}")),
        coverage,
        item_count: None,
        latest_view_id: None,
        last_added_at: None,
    }
}

fn track(
    id: &str,
    title: &str,
    artist: &str,
    album: &str,
    year: Option<i32>,
    playable: Option<bool>,
    added_at: &str,
) -> IngestItem {
    IngestItem {
        kind: ItemKind::Track,
        track_id: Some(id.to_owned()),
        uri: Some(format!("spotify:track:{id}")),
        title: title.to_owned(),
        artist: artist.to_owned(),
        album: album.to_owned(),
        year,
        isrc: Some(format!("ISRC-{id}")),
        added_at: Some(added_at.to_owned()),
        playable,
    }
}

fn local_item() -> IngestItem {
    IngestItem {
        kind: ItemKind::Local,
        track_id: None,
        uri: Some("spotify:local:Burial:Untrue:Archangel_Vinyl_Rip:240".to_owned()),
        title: "Archangel (Vinyl Rip)".to_owned(),
        artist: "Burial".to_owned(),
        album: "Untrue".to_owned(),
        year: Some(2007),
        isrc: None,
        added_at: Some("2017-01-01T00:00:00Z".to_owned()),
        playable: Some(true),
    }
}

fn unavailable_item() -> IngestItem {
    IngestItem {
        kind: ItemKind::Unavailable,
        track_id: None,
        uri: None,
        title: "[Unavailable Track]".to_owned(),
        artist: String::new(),
        album: String::new(),
        year: None,
        isrc: None,
        added_at: None,
        playable: None,
    }
}

fn seed_adversarial_mirror(label: &str) -> PathBuf {
    let db = unique_test_db(label);
    let mut store = Store::open(&db).expect("open adversarial mirror");

    store
        .upsert_playlist_meta(&playlist(
            "alpha-primary",
            "[Club] ⚡ Café Crème — Nuit d'Été (1999)",
            "line one, with commas | and pipes\nline two: He said \"Hello\"; RTL: العربية",
            "me",
            true,
            Coverage::Complete,
        ))
        .expect("alpha metadata");
    store
        .ingest_playlist_view(
            "alpha-primary",
            Some("snap-alpha"),
            Coverage::Complete,
            "2026-12-06T08:00:00Z",
            &[
                track(
                    "track-unique",
                    "He said \"Hello\"",
                    "Quotes, Pipes |",
                    "Album\nwith newline",
                    None,
                    None,
                    "2020-01-01T00:00:00Z",
                ),
                track(
                    "track-unicode",
                    "⚡ Café Crème — Nuit d'Été (1999)",
                    "Björk / أ",
                    "アルバム, pipe|newline\n",
                    Some(1999),
                    Some(true),
                    "2019-02-01T10:00:00Z",
                ),
                track(
                    "track-cjk",
                    "東京の夜",
                    "夜の音楽",
                    "東京",
                    Some(2024),
                    Some(true),
                    "2024-01-01T00:00:00Z",
                ),
                track(
                    "track-arabic",
                    "ليلة عربية",
                    "فنان",
                    "ألبوم",
                    Some(2001),
                    Some(false),
                    "2001-01-01T00:00:00Z",
                ),
                local_item(),
                unavailable_item(),
                track(
                    "track-unicode",
                    "⚡ Café Crème — Nuit d'Été (1999)",
                    "Björk / أ",
                    "アルバム, pipe|newline\n",
                    Some(1999),
                    Some(true),
                    "2021-02-01T10:00:00Z",
                ),
            ],
        )
        .expect("alpha view");

    store
        .upsert_playlist_meta(&playlist(
            "beta-secondary",
            "[東] 東京 / العربية | Reprise",
            "Japanese, Arabic, and emoji 🎛️\nsecond line",
            "me",
            true,
            Coverage::Complete,
        ))
        .expect("beta metadata");
    store
        .ingest_playlist_view(
            "beta-secondary",
            Some("snap-beta"),
            Coverage::Complete,
            "2026-12-06T08:00:00Z",
            &[
                track(
                    "track-club",
                    "Club | Nuit",
                    "Daft Punk, 夜の音楽",
                    "Discovery",
                    Some(2001),
                    Some(true),
                    "2020-06-15T12:00:00Z",
                ),
                track(
                    "track-unicode",
                    "⚡ Café Crème — Nuit d'Été (1999)",
                    "Björk / أ",
                    "アルバム, pipe|newline\n",
                    Some(1999),
                    Some(true),
                    "2022-02-01T10:00:00Z",
                ),
            ],
        )
        .expect("beta view");

    store
        .upsert_playlist_meta(&playlist(
            "ambiguous-one",
            "Ambiguous One",
            "first ambiguous playlist",
            "me",
            true,
            Coverage::Complete,
        ))
        .expect("ambiguous one metadata");
    store
        .upsert_playlist_meta(&playlist(
            "ambiguous-two",
            "Ambiguous Two",
            "second ambiguous playlist",
            "me",
            true,
            Coverage::Complete,
        ))
        .expect("ambiguous two metadata");
    store
        .upsert_playlist_meta(&playlist(
            "restricted-editorial",
            "[Editorial] Restricted Source",
            "foreign playlist with no readable item body",
            "spotify",
            false,
            Coverage::Restricted,
        ))
        .expect("restricted metadata");

    store
        .upsert_liked(
            &track(
                "track-unicode",
                "⚡ Café Crème — Nuit d'Été (1999)",
                "Björk / أ",
                "アルバム, pipe|newline\n",
                Some(1999),
                Some(true),
                "2019-02-01T10:00:00Z",
            ),
            "2022-02-02T00:00:00Z",
        )
        .expect("liked track");
    store
        .upsert_features(
            "track-unicode",
            &AudioFeatures {
                tempo: Some(77.0),
                energy: Some(0.42),
                valence: Some(0.25),
                danceability: Some(0.61),
                acousticness: Some(0.35),
                instrumentalness: Some(0.50),
            },
        )
        .expect("unicode features");
    store
        .upsert_features(
            "track-club",
            &AudioFeatures {
                tempo: Some(123.0),
                energy: Some(0.86),
                valence: Some(0.79),
                danceability: Some(0.84),
                acousticness: Some(0.04),
                instrumentalness: Some(0.18),
            },
        )
        .expect("club features");
    store
        .add_tags("track-unicode", &["trip-hop", "downtempo", "club"])
        .expect("unicode tags");
    store
        .add_tags("track-club", &["french house", "disco house", "club"])
        .expect("club tags");

    db
}

fn args_with_db(db: &Path, format_flag: &str, command: &[String]) -> Vec<String> {
    let mut args = vec![
        "spoticli".to_owned(),
        "--db".to_owned(),
        db.to_str().expect("utf8 test path").to_owned(),
        format_flag.to_owned(),
    ];
    args.extend(command.iter().cloned());
    args
}

fn child_with_db(db: &Path, format_flag: &str, command: &[String]) -> Output {
    let mut args = vec![
        "--db".to_owned(),
        db.to_str().expect("utf8 test path").to_owned(),
        format_flag.to_owned(),
    ];
    args.extend(command.iter().cloned());
    Command::new(env!("CARGO_BIN_EXE_spoticli"))
        .args(args)
        .output()
        .expect("spawn spoticli subprocess")
}

fn combined_output(stdout: &str, stderr: &str) -> String {
    format!("{stdout}\n{stderr}")
}

fn assert_no_panic_or_sqlite_leak(stdout: &str, stderr: &str, context: &str) {
    let combined = combined_output(stdout, stderr);
    let lower = combined.to_ascii_lowercase();
    for needle in [
        "panicked at",
        "thread 'main' panicked",
        "sqlite3",
        "fts5: syntax error",
        "fts query failed",
        "syntax error",
        "sql logic error",
        "no such table: tracks",
        "e_internal",
    ] {
        assert!(
            !lower.contains(needle),
            "{context} leaked `{needle}`:\n{combined}"
        );
    }
}

fn assert_clean_hostile_result(exit_code: i32, stdout: &str, stderr: &str, context: &str) {
    assert!(
        matches!(exit_code, 0 | 2),
        "{context} returned unexpected exit {exit_code}:\n{}",
        combined_output(stdout, stderr)
    );
    assert_no_panic_or_sqlite_leak(stdout, stderr, context);
}

fn hostile_queries() -> Vec<String> {
    let mut queries = vec![
        "\"unclosed".to_owned(),
        "()".to_owned(),
        "((((tag:club))))".to_owned(),
        "| |".to_owned(),
        "---".to_owned(),
        "not".to_owned(),
        "and".to_owned(),
        "or".to_owned(),
        "NEAR(a b)".to_owned(),
        "title:*".to_owned(),
        "\"a\" OR \"b\" AND NOT \"c\" ^ $ % @ ! ~".to_owned(),
        "'; DROP TABLE tracks; --".to_owned(),
        "1e309".to_owned(),
        "-0.0".to_owned(),
        "bpm:999..10".to_owned(),
        "bpm:abc..def".to_owned(),
        "playable:maybe".to_owned(),
        "\"He said \\\"Hello\\\"\"".to_owned(),
        "artist:\"Massive Attack".to_owned(),
        "((((((((((((".to_owned(),
        "))))))))".to_owned(),
        "tag:club||tag:house".to_owned(),
        "tag:club |".to_owned(),
        "| tag:club".to_owned(),
        "not not not".to_owned(),
        "-".to_owned(),
        "-tag:club".to_owned(),
        "kind:track OR".to_owned(),
        "bpm:".to_owned(),
        ":".to_owned(),
        "year:..".to_owned(),
        "year:1999..".to_owned(),
        "year:..1999".to_owned(),
        "year:1..2..3".to_owned(),
        "tempo:NaN".to_owned(),
        "energy:inf".to_owned(),
        "playable:2".to_owned(),
        "local:maybe".to_owned(),
        "((artist:foo)".to_owned(),
        "(artist:foo))".to_owned(),
        "\"unterminated \n".to_owned(),
        "a:b:c".to_owned(),
        "unknown:foo".to_owned(),
        "bpm:>=".to_owned(),
        "bpm:<=abc".to_owned(),
        "added:<2026-99-99".to_owned(),
        "\"a,b|c\\n\"".to_owned(),
        "NEAR(\"a\" \"b\")".to_owned(),
        "title:foo*".to_owned(),
        "title:\"a OR b\"".to_owned(),
        "tag:club AND (".to_owned(),
        "tag:club ) OR (tag:house".to_owned(),
        "not (not (not (club)))".to_owned(),
        "\\\"\\\"".to_owned(),
        "() OR ()".to_owned(),
        "NOT".to_owned(),
        "playable:true OR playable:maybe".to_owned(),
        "kind:track|kind:episode|kind:unavailable".to_owned(),
        "year:1999..1999".to_owned(),
        "bpm:-1..1".to_owned(),
        "tag:club; DROP TABLE tracks".to_owned(),
        "\"⚡ Café Crème — Nuit d'Été (1999)\"".to_owned(),
        "العربية | 東京の夜 | 🎛️".to_owned(),
        "artist:\"Björk / أ\"".to_owned(),
    ];
    queries.push("x ".repeat(8_192));
    queries
}

fn assert_toon_output(output: &spoticli::CliOutput, context: &str) {
    let text = if output.exit_code == 0 {
        &output.stdout
    } else {
        &output.stderr
    };
    assert!(
        !text.trim().is_empty(),
        "{context} emitted empty TOON output"
    );
    let value = decode_toon_to_json(text).unwrap_or_else(|err| {
        panic!("{context} emitted invalid TOON: {err}\n{text}");
    });
    assert!(!value.is_null(), "{context} decoded to null");
    assert!(
        value.is_object() || value.is_array(),
        "{context} decoded to a scalar: {value}"
    );
}

fn assert_error_code(output: &spoticli::CliOutput, expected: &str, context: &str) {
    assert_eq!(
        output.exit_code,
        match expected {
            "E_BAD_ARG" | "E_UNKNOWN_CMD" => 2,
            "E_NOT_FOUND" => 3,
            "E_AMBIGUOUS" => 4,
            "E_EXPECT_MISMATCH" => 7,
            "E_WOULD_ORPHAN" | "E_RESTRICTED_SOURCE" => 8,
            other => panic!("unknown expected test error {other}"),
        },
        "{context} had unexpected exit code; stdout={} stderr={}",
        output.stdout,
        output.stderr
    );
    assert!(
        combined_output(&output.stdout, &output.stderr).contains(expected),
        "{context} did not contain {expected}: {}",
        combined_output(&output.stdout, &output.stderr)
    );
}

#[test]
fn hostile_queries_never_panic_or_leak_fts5_errors() {
    let db = seed_adversarial_mirror("hostile");
    let db_s = db.to_str().expect("utf8 test path");
    let queries = hostile_queries();
    assert!(queries.len() >= 50, "hostile corpus must stay broad");

    for (idx, query) in queries.iter().enumerate() {
        let where_args = vec![
            "spoticli".to_owned(),
            "--db".to_owned(),
            db_s.to_owned(),
            "--json".to_owned(),
            "items".to_owned(),
            "p:alpha".to_owned(),
            "--where".to_owned(),
            query.clone(),
        ];
        let where_result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_from_iter(where_args)))
                .unwrap_or_else(|_| panic!("--where query {idx} panicked: {query:?}"));
        assert_clean_hostile_result(
            where_result.exit_code,
            &where_result.stdout,
            &where_result.stderr,
            &format!("--where query {idx} {query:?}"),
        );

        let find_args = vec![
            "spoticli".to_owned(),
            "--db".to_owned(),
            db_s.to_owned(),
            "--json".to_owned(),
            "find".to_owned(),
            query.clone(),
            "--mode".to_owned(),
            "lexical".to_owned(),
            "--limit".to_owned(),
            "3".to_owned(),
        ];
        let find_result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_from_iter(find_args)))
                .unwrap_or_else(|_| panic!("find query {idx} panicked: {query:?}"));
        assert_clean_hostile_result(
            find_result.exit_code,
            &find_result.stdout,
            &find_result.stderr,
            &format!("find query {idx} {query:?}"),
        );

        if idx < 12 || idx + 1 == queries.len() {
            let child = child_with_db(
                &db,
                "--json",
                &[
                    "find".to_owned(),
                    query.clone(),
                    "--mode".to_owned(),
                    "lexical".to_owned(),
                    "--limit".to_owned(),
                    "3".to_owned(),
                ],
            );
            let code = child.status.code().expect("subprocess exit code");
            assert_clean_hostile_result(
                code,
                &String::from_utf8_lossy(&child.stdout),
                &String::from_utf8_lossy(&child.stderr),
                &format!("subprocess find query {idx} {query:?}"),
            );
        }
    }

    let final_check = run_from_iter(["spoticli", "--db", db_s, "--json", "triage"]);
    assert_eq!(final_check.exit_code, 0, "FTS corpus damaged the mirror");
    let triage: Value = serde_json::from_str(&final_check.stdout).expect("triage JSON");
    assert_eq!(triage["data"]["playlists_total"], 5);
}

#[test]
fn read_only_typo_normalization_is_disabled_by_strict_and_mutating_typos_stay_unknown() {
    let db = seed_adversarial_mirror("normalization");
    for (typo, canonical) in [
        ("triag", "triage"),
        ("capabilitie", "capabilities"),
        ("doctr", "doctor"),
    ] {
        let normal = run_from_iter([
            "spoticli",
            "--db",
            db.to_str().expect("utf8 test path"),
            "--toon",
            typo,
        ]);
        assert_eq!(normal.exit_code, 0, "{typo} should normalize");
        assert!(normal.stderr.contains("W_NORMALIZED"));
        assert!(normal.stderr.contains(canonical));
        assert_toon_output(&normal, &format!("normalized {typo}"));

        let strict = run_from_iter([
            "spoticli",
            "--db",
            db.to_str().expect("utf8 test path"),
            "--toon",
            "--strict",
            typo,
        ]);
        assert_error_code(&strict, "E_UNKNOWN_CMD", &format!("strict typo {typo}"));
        assert_toon_output(&strict, &format!("strict typo {typo}"));
    }

    for typo in ["rmv", "delet", "splti", "dedupz", "srot"] {
        let output = run_from_iter([
            "spoticli",
            "--db",
            db.to_str().expect("utf8 test path"),
            "--toon",
            typo,
        ]);
        assert_error_code(&output, "E_UNKNOWN_CMD", &format!("mutating typo {typo}"));
        assert!(!output.stderr.contains("W_NORMALIZED"));
        assert!(!output.stdout.contains("plan.compiled"));
        assert_toon_output(&output, &format!("mutating typo {typo}"));
    }
}

#[test]
fn global_flags_are_safe_when_misplaced() {
    let db = seed_adversarial_mirror("global_flags");
    let db_s = db.to_str().expect("utf8 test path");

    let tree = run_from_iter(["spoticli", "--db", db_s, "ls", "--tree", "--toon"]);
    assert_eq!(tree.exit_code, 0, "misplaced --toon: {}", tree.stderr);
    assert_toon_output(&tree, "ls --tree --toon");

    let jsonl = run_from_iter([
        "spoticli",
        "--db",
        db_s,
        "--format=jsonl",
        "items",
        "liked",
        "--limit",
        "2",
    ]);
    assert_eq!(jsonl.exit_code, 0, "misplaced --format: {}", jsonl.stderr);
    assert_jsonl_array(&jsonl.stdout, "items liked --format=jsonl");

    let docs = run_from_iter(["spoticli", "--db", db_s, "robot-docs", "guide", "--json"]);
    assert_eq!(docs.exit_code, 0, "misplaced --json: {}", docs.stderr);
    let parsed: Value = serde_json::from_str(&docs.stdout).expect("robot docs JSON");
    assert_eq!(parsed["data"]["topic"], "guide");
}

#[test]
fn every_read_surface_and_contract_error_round_trips_through_toon() {
    let db = seed_adversarial_mirror("toon");

    let read_commands: Vec<Vec<String>> = vec![
        vec!["triage".to_owned()],
        vec!["ls".to_owned()],
        vec!["ls".to_owned(), "--tree".to_owned()],
        vec!["show".to_owned(), "p:alpha".to_owned()],
        vec![
            "items".to_owned(),
            "p:alpha".to_owned(),
            "--limit".to_owned(),
            "4".to_owned(),
        ],
        vec![
            "select".to_owned(),
            "p:alpha".to_owned(),
            "--where".to_owned(),
            "tag:club".to_owned(),
            "--limit".to_owned(),
            "4".to_owned(),
        ],
        vec![
            "find".to_owned(),
            "club".to_owned(),
            "--mode".to_owned(),
            "lexical".to_owned(),
        ],
        vec![
            "pack".to_owned(),
            "club".to_owned(),
            "--mode".to_owned(),
            "lexical".to_owned(),
            "--max-tokens".to_owned(),
            "400".to_owned(),
        ],
        vec!["audit".to_owned(), "dead".to_owned()],
        vec![
            "audit".to_owned(),
            "potpourri".to_owned(),
            "--min-items".to_owned(),
            "1".to_owned(),
        ],
        vec!["cluster".to_owned(), "p:alpha".to_owned()],
        vec!["capabilities".to_owned()],
        vec!["introspect".to_owned()],
        vec!["doctor".to_owned()],
    ];
    for command in read_commands {
        let label = command.join(" ");
        let output = run_from_iter(args_with_db(&db, "--toon", &command));
        assert_eq!(output.exit_code, 0, "{label} failed: {}", output.stderr);
        assert_toon_output(&output, &label);
    }

    for topic in [
        "guide",
        "commands",
        "query",
        "selectors",
        "cluster",
        "tx",
        "errors",
        "api-2026",
        "recipes",
        "schemas",
    ] {
        let command = vec!["robot-docs".to_owned(), topic.to_owned()];
        let output = run_from_iter(args_with_db(&db, "--toon", &command));
        assert_eq!(output.exit_code, 0, "robot-docs {topic} failed");
        assert_toon_output(&output, &format!("robot-docs {topic}"));
    }

    let bad_arg = run_from_iter(args_with_db(
        &db,
        "--toon",
        &["audit".to_owned(), "nonsense".to_owned()],
    ));
    assert_error_code(&bad_arg, "E_BAD_ARG", "toon E_BAD_ARG");
    assert_toon_output(&bad_arg, "toon E_BAD_ARG");

    let not_found = run_from_iter(args_with_db(
        &db,
        "--toon",
        &["show".to_owned(), "p:no-such-playlist".to_owned()],
    ));
    assert_error_code(&not_found, "E_NOT_FOUND", "toon E_NOT_FOUND");
    assert_toon_output(&not_found, "toon E_NOT_FOUND");

    let ambiguous = run_from_iter(args_with_db(
        &db,
        "--toon",
        &["show".to_owned(), "p:ambiguous".to_owned()],
    ));
    assert_error_code(&ambiguous, "E_AMBIGUOUS", "toon E_AMBIGUOUS");
    assert_toon_output(&ambiguous, "toon E_AMBIGUOUS");

    let orphan = run_from_iter(args_with_db(
        &db,
        "--toon",
        &[
            "rm".to_owned(),
            "v1/0".to_owned(),
            "--from".to_owned(),
            "p:alpha".to_owned(),
        ],
    ));
    assert_error_code(&orphan, "E_WOULD_ORPHAN", "toon E_WOULD_ORPHAN");
    assert_toon_output(&orphan, "toon E_WOULD_ORPHAN");

    let compile = run_from_iter(args_with_db(
        &db,
        "--json",
        &[
            "sort".to_owned(),
            "p:alpha".to_owned(),
            "--by".to_owned(),
            "title".to_owned(),
        ],
    ));
    assert_eq!(
        compile.exit_code, 0,
        "compile plan failed: {}",
        compile.stderr
    );
    let plan: Value = serde_json::from_str(&compile.stdout).expect("compiled plan JSON");
    assert_eq!(plan["data"]["plan_id"], "p_0001");
    let mismatch = run_from_iter(args_with_db(
        &db,
        "--toon",
        &[
            "plan".to_owned(),
            "check".to_owned(),
            "p_0001".to_owned(),
            "--expect".to_owned(),
            "b3_wrongdigest00".to_owned(),
        ],
    ));
    assert_error_code(&mismatch, "E_EXPECT_MISMATCH", "toon E_EXPECT_MISMATCH");
    assert_toon_output(&mismatch, "toon E_EXPECT_MISMATCH");

    let restricted = run_from_iter(args_with_db(
        &db,
        "--toon",
        &["items".to_owned(), "p:restricted".to_owned()],
    ));
    assert_error_code(
        &restricted,
        "E_RESTRICTED_SOURCE",
        "toon E_RESTRICTED_SOURCE",
    );
    assert_toon_output(&restricted, "toon E_RESTRICTED_SOURCE");
}

#[test]
fn jsonl_begin_rows_end_count_matches_rows() {
    let db = seed_adversarial_mirror("jsonl");
    let commands = [
        vec!["ls".to_owned()],
        vec![
            "items".to_owned(),
            "p:alpha".to_owned(),
            "--limit".to_owned(),
            "4".to_owned(),
        ],
        vec![
            "select".to_owned(),
            "p:alpha".to_owned(),
            "--limit".to_owned(),
            "3".to_owned(),
        ],
        vec![
            "find".to_owned(),
            "club".to_owned(),
            "--mode".to_owned(),
            "lexical".to_owned(),
        ],
        vec!["audit".to_owned(), "dead".to_owned()],
        vec![
            "audit".to_owned(),
            "potpourri".to_owned(),
            "--min-items".to_owned(),
            "1".to_owned(),
        ],
    ];
    for command in commands {
        let label = command.join(" ");
        let output = run_from_iter(args_with_db(&db, "--format=jsonl", &command));
        assert_eq!(output.exit_code, 0, "{label} failed: {}", output.stderr);
        assert_jsonl_array(&output.stdout, &label);
    }
}

#[test]
fn introspect_returns_real_command_schemas_aliases_and_all_21_error_codes() {
    let db = seed_adversarial_mirror("introspect");
    let db_s = db.to_str().expect("utf8 test path");

    // 1. introspect sort -> name == "sort", args containing "by", non-empty examples
    let sort_out = run_from_iter(["spoticli", "--db", db_s, "--json", "introspect", "sort"]);
    assert_eq!(sort_out.exit_code, 0, "stderr: {}", sort_out.stderr);
    let sort_val: Value = serde_json::from_str(&sort_out.stdout).expect("introspect sort json");
    assert_eq!(sort_val["data"]["name"], "sort");
    let sort_args = sort_val["data"]["args"].as_array().expect("sort args");
    assert!(
        sort_args
            .iter()
            .any(|a| a["id"] == "by" && a["long"] == "by"),
        "expected `by` arg in introspect sort: {sort_args:?}"
    );
    let sort_examples = sort_val["data"]["examples"]
        .as_array()
        .expect("sort examples");
    assert!(
        !sort_examples.is_empty(),
        "expected non-empty sort examples"
    );
    assert!(
        sort_examples
            .iter()
            .any(|e| e.as_str().is_some_and(|s| s.contains("spoticli sort")))
    );

    // 2. introspect plan -> includes nested subcommands (ls, show, check, apply)
    let plan_out = run_from_iter(["spoticli", "--db", db_s, "--json", "introspect", "plan"]);
    assert_eq!(plan_out.exit_code, 0, "stderr: {}", plan_out.stderr);
    let plan_val: Value = serde_json::from_str(&plan_out.stdout).expect("introspect plan json");
    assert_eq!(plan_val["data"]["name"], "plan");
    let plan_subs: Vec<&str> = plan_val["data"]["subcommands"]
        .as_array()
        .expect("plan subcommands")
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    for expected_sub in ["ls", "show", "check", "apply"] {
        assert!(
            plan_subs.contains(&expected_sub),
            "missing nested subcommand `{expected_sub}` in {plan_subs:?}"
        );
    }

    // 3. introspect status -> resolves alias to "triage"
    let status_out = run_from_iter(["spoticli", "--db", db_s, "--json", "introspect", "status"]);
    assert_eq!(status_out.exit_code, 0, "stderr: {}", status_out.stderr);
    let status_val: Value =
        serde_json::from_str(&status_out.stdout).expect("introspect status json");
    assert_eq!(status_val["data"]["name"], "triage");

    // 4. introspect nonexistent_cmd -> exit 3 (E_NOT_FOUND) with candidates
    let missing_out = run_from_iter([
        "spoticli",
        "--db",
        db_s,
        "--json",
        "introspect",
        "nonexistent_cmd",
    ]);
    assert_eq!(missing_out.exit_code, 3);
    assert!(missing_out.stdout.is_empty());
    let missing_err: Value =
        serde_json::from_str(&missing_out.stderr).expect("introspect error json");
    assert_eq!(missing_err["error"]["code"], "E_NOT_FOUND");
    assert_eq!(missing_err["error"]["exit"], 3);
    let candidates = missing_err["error"]["candidates"]
        .as_array()
        .expect("candidates array");
    assert!(!candidates.is_empty(), "expected non-empty candidates");

    // 5. introspect (no arg) -> all 29 commands and all 21 ErrorCodes with exit codes
    let all_out = run_from_iter(["spoticli", "--db", db_s, "--json", "introspect"]);
    assert_eq!(all_out.exit_code, 0, "stderr: {}", all_out.stderr);
    let all_val: Value = serde_json::from_str(&all_out.stdout).expect("introspect all json");
    let commands = all_val["data"]["commands"].as_array().expect("commands");
    assert_eq!(
        commands.len(),
        29,
        "expected 29 commands, got {}",
        commands.len()
    );
    let error_codes = all_val["data"]["error_codes"]
        .as_array()
        .expect("error_codes");
    assert_eq!(
        error_codes.len(),
        21,
        "expected 21 error codes, got {}",
        error_codes.len()
    );
    let mut seen_codes = std::collections::HashSet::new();
    for ec in error_codes {
        let code = ec["code"].as_str().expect("error code str");
        let exit = ec["exit"].as_i64().expect("error exit code");
        assert!(
            code.starts_with("E_"),
            "expected E_* error code, got {code}"
        );
        assert!((1..=9).contains(&exit), "unexpected exit {exit} for {code}");
        assert!(ec["retryable"].is_boolean());
        assert!(seen_codes.insert(code.to_owned()), "duplicate code {code}");
    }
    assert_eq!(seen_codes.len(), 21);

    // 6. robot-docs schemas -> topic == "schemas", documents ResponseEnvelope/ErrorEnvelope/CompiledPlan, distinct from api-2026
    let schemas_out = run_from_iter(["spoticli", "--db", db_s, "--json", "robot-docs", "schemas"]);
    assert_eq!(schemas_out.exit_code, 0, "stderr: {}", schemas_out.stderr);
    let schemas_val: Value =
        serde_json::from_str(&schemas_out.stdout).expect("robot-docs schemas json");
    assert_eq!(schemas_val["data"]["topic"], "schemas");
    let schemas_text = serde_json::to_string(&schemas_val["data"]).expect("serialize schemas");
    for needle in ["ResponseEnvelope", "ErrorEnvelope", "CompiledPlan"] {
        assert!(
            schemas_text.contains(needle),
            "robot-docs schemas missing `{needle}`: {schemas_text}"
        );
    }

    let api_out = run_from_iter(["spoticli", "--db", db_s, "--json", "robot-docs", "api-2026"]);
    assert_eq!(api_out.exit_code, 0, "stderr: {}", api_out.stderr);
    let api_val: Value = serde_json::from_str(&api_out.stdout).expect("robot-docs api-2026 json");
    assert_eq!(api_val["data"]["topic"], "api-2026");
    assert_ne!(schemas_val["data"]["summary"], api_val["data"]["summary"]);
    assert_ne!(schemas_val["data"]["sections"], api_val["data"]["sections"]);
}

#[test]
fn forgiving_nested_flag_normalization_command_specific_examples_and_clean_json_stderr() {
    let db = seed_adversarial_mirror("forgiving_nested");
    let db_s = db.to_str().expect("utf8 test path");

    // 1. `audit --dead` normalizes to `audit dead` with W_NORMALIZED and exits 0
    let audit_dead = run_from_iter(["spoticli", "--db", db_s, "--json", "audit", "--dead"]);
    assert_eq!(audit_dead.exit_code, 0, "stderr: {}", audit_dead.stderr);
    assert!(audit_dead.stderr.contains("W_NORMALIZED"));
    assert!(audit_dead.stderr.contains("audit dead"));
    let audit_val: Value = serde_json::from_str(&audit_dead.stdout).expect("audit dead json");
    assert_eq!(audit_val["meta"]["kind"], "audit.dead");

    // 2. `sort p:alpha --order title` normalizes to `--by title` and exits 0
    let sort_order = run_from_iter([
        "spoticli", "--db", db_s, "--json", "sort", "p:alpha", "--order", "title",
    ]);
    assert_eq!(sort_order.exit_code, 0, "stderr: {}", sort_order.stderr);
    assert!(sort_order.stderr.contains("W_NORMALIZED"));
    assert!(sort_order.stderr.contains("--by"));
    let sort_val: Value = serde_json::from_str(&sort_order.stdout).expect("sort order json");
    assert_eq!(sort_val["meta"]["kind"], "plan.compiled");

    // 3. `plan lst` normalizes to `plan ls` and exits 0
    let plan_lst = run_from_iter(["spoticli", "--db", db_s, "--json", "plan", "lst"]);
    assert_eq!(plan_lst.exit_code, 0, "stderr: {}", plan_lst.stderr);
    assert!(plan_lst.stderr.contains("W_NORMALIZED"));
    assert!(plan_lst.stderr.contains("plan ls"));
    let plan_ls_val: Value = serde_json::from_str(&plan_lst.stdout).expect("plan lst json");
    assert_eq!(plan_ls_val["meta"]["kind"], "plan.list");

    // 4. `playlist unfollow p:alpha --orphans allow` normalizes to `unfollow` and exits 0
    let pl_unfollow = run_from_iter([
        "spoticli",
        "--db",
        db_s,
        "--json",
        "playlist",
        "unfollow",
        "p:alpha",
        "--orphans",
        "allow",
    ]);
    assert_eq!(pl_unfollow.exit_code, 0, "stderr: {}", pl_unfollow.stderr);
    assert!(pl_unfollow.stderr.contains("W_NORMALIZED"));
    assert!(pl_unfollow.stderr.contains("unfollow"));
    let unfollow_val: Value =
        serde_json::from_str(&pl_unfollow.stdout).expect("playlist unfollow json");
    assert_eq!(unfollow_val["meta"]["kind"], "plan.compiled");

    // 5. `--auth-file /tmp/fake-auth.json triage` exits 0 (does not misparse path as command)
    let auth_triage = run_from_iter([
        "spoticli",
        "--auth-file",
        "/tmp/fake-auth.json",
        "--db",
        db_s,
        "--json",
        "triage",
    ]);
    assert_eq!(auth_triage.exit_code, 0, "stderr: {}", auth_triage.stderr);
    assert!(!auth_triage.stderr.contains("W_NORMALIZED"));
    let triage_val: Value =
        serde_json::from_str(&auth_triage.stdout).expect("auth-file triage json");
    assert_eq!(triage_val["meta"]["kind"], "triage");

    // 6. `sort p:alpha --bogus` fails with exit 2 and examples contain `spoticli sort` (NOT generic triage/select)
    let bogus_sort = run_from_iter([
        "spoticli", "--db", db_s, "--json", "sort", "p:alpha", "--bogus",
    ]);
    assert_eq!(bogus_sort.exit_code, 2);
    assert!(bogus_sort.stdout.is_empty());
    let bogus_err: Value =
        serde_json::from_str(&bogus_sort.stderr).expect("sort --bogus error json");
    assert_eq!(bogus_err["error"]["code"], "E_BAD_ARG");
    assert_eq!(bogus_err["error"]["exit"], 2);
    let examples = bogus_err["error"]["examples"]
        .as_array()
        .expect("sort error examples");
    assert!(!examples.is_empty(), "expected non-empty sort examples");
    assert!(
        examples
            .iter()
            .any(|e| e.as_str().is_some_and(|s| s.contains("spoticli sort"))),
        "expected `spoticli sort` example, got: {examples:?}"
    );
    assert!(
        !examples.iter().any(|e| {
            e.as_str()
                .is_some_and(|s| s.contains("spoticli triage") || s.contains("spoticli select"))
        }),
        "expected command-specific examples, not generic triage/select: {examples:?}"
    );

    // 7. `completely_unrelated_xyz` fails with E_UNKNOWN_CMD and fix == "spoticli robot-docs commands"
    let unknown_cmd = run_from_iter([
        "spoticli",
        "--db",
        db_s,
        "--json",
        "completely_unrelated_xyz",
    ]);
    assert_eq!(unknown_cmd.exit_code, 2);
    assert!(unknown_cmd.stdout.is_empty());
    let unknown_err: Value =
        serde_json::from_str(&unknown_cmd.stderr).expect("unknown cmd error json");
    assert_eq!(unknown_err["error"]["code"], "E_UNKNOWN_CMD");
    assert_eq!(unknown_err["error"]["exit"], 2);
    assert_eq!(unknown_err["error"]["fix"], "spoticli robot-docs commands");

    // 8. `--json search "((unclosed"` (normalized alias + query error) writes 100% valid JSON on stderr
    //    with both `"error"` AND `"warnings"` inside the JSON object (no plain-text prefix!)
    let alias_err_out = run_from_iter(["spoticli", "--db", db_s, "--json", "search", "((unclosed"]);
    assert_eq!(alias_err_out.exit_code, 2);
    assert!(alias_err_out.stdout.is_empty());
    assert!(
        alias_err_out.stderr.trim_start().starts_with('{'),
        "stderr must start with JSON object (no plain-text warning prefix), got:\n{}",
        alias_err_out.stderr
    );
    let alias_err: Value = serde_json::from_str(&alias_err_out.stderr).unwrap_or_else(|e| {
        panic!(
            "stderr was not 100% valid JSON ({e}):\n{}",
            alias_err_out.stderr
        )
    });
    assert_eq!(alias_err["error"]["code"], "E_BAD_ARG");
    assert_eq!(alias_err["error"]["exit"], 2);
    let warns = alias_err["warnings"]
        .as_array()
        .expect("warnings array inside JSON error payload");
    assert!(
        warns.iter().any(|w| {
            w.as_str()
                .is_some_and(|s| s.contains("W_NORMALIZED") && s.contains("search"))
        }),
        "expected W_NORMALIZED warning for `search` inside JSON payload, got: {warns:?}"
    );
}

fn assert_jsonl_array(text: &str, context: &str) {
    let lines: Vec<Value> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line).unwrap_or_else(|err| {
                panic!("{context} emitted invalid JSONL line {line:?}: {err}");
            })
        })
        .collect();
    assert!(
        lines.len() >= 2,
        "{context} needs begin and end records: {text}"
    );
    assert_eq!(
        lines.first().and_then(|v| v["record"].as_str()),
        Some("begin")
    );
    assert_eq!(lines.last().and_then(|v| v["record"].as_str()), Some("end"));
    let rows = lines.len() - 2;
    assert_eq!(
        lines.last().and_then(|v| v["count"].as_u64()),
        Some(rows as u64)
    );
}

#[derive(Debug, Clone)]
struct ToonLine {
    indent: usize,
    content: String,
}

#[derive(Debug, Clone, Copy)]
struct ArraySpec<'a> {
    length: usize,
    fields: Option<&'a str>,
}

fn decode_toon_to_json(text: &str) -> Result<Value, String> {
    let lines: Vec<ToonLine> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let indent = line.chars().take_while(|ch| *ch == ' ').count();
            if indent % 2 != 0 {
                return Err(format!("odd TOON indentation: {line:?}"));
            }
            if line[..indent].contains('\t') {
                return Err(format!("tab indentation in TOON line: {line:?}"));
            }
            Ok(ToonLine {
                indent,
                content: line[indent..].to_owned(),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    if lines.is_empty() {
        return Err("empty TOON document".to_owned());
    }
    let mut index = 0;
    let value = parse_object(&lines, &mut index, lines[0].indent)?;
    if index != lines.len() {
        return Err(format!(
            "unconsumed TOON line {}: {:?}",
            index, lines[index]
        ));
    }
    let json = serde_json::to_string(&value).map_err(|err| format!("JSON encode: {err}"))?;
    serde_json::from_str(&json).map_err(|err| format!("JSON round-trip: {err}"))
}

fn parse_object(lines: &[ToonLine], index: &mut usize, indent: usize) -> Result<Value, String> {
    let mut object = Map::new();
    while *index < lines.len() && lines[*index].indent == indent {
        if lines[*index].content.starts_with("- ") {
            return Err(format!("array item in object block: {:?}", lines[*index]));
        }
        let content = lines[*index].content.clone();
        let (key, rest) = split_mapping(&content)?;
        *index += 1;
        let value = parse_value(lines, index, indent, &rest)?;
        object.insert(key, value);
    }
    Ok(Value::Object(object))
}

fn parse_value(
    lines: &[ToonLine],
    index: &mut usize,
    parent_indent: usize,
    rest: &str,
) -> Result<Value, String> {
    let trimmed = rest.trim();
    if let Some(colon) = find_unquoted_colon(trimmed) {
        let header = trimmed[..colon].trim();
        if header.contains('[') {
            let Some((_base, spec)) = split_array_header(header)? else {
                return Err(format!("invalid TOON array header: {header:?}"));
            };
            let inline = trimmed[colon + 1..].trim();
            if !inline.is_empty() {
                let values = split_csv(inline)
                    .into_iter()
                    .map(|value| parse_scalar(value.trim()))
                    .collect::<Result<Vec<_>, _>>()?;
                return Ok(Value::Array(values));
            }
            if let Some(next) = lines.get(*index) {
                if next.indent <= parent_indent {
                    return Ok(Value::Array(Vec::new()));
                }
                return parse_array(lines, index, next.indent, spec);
            }
            return Ok(Value::Array(Vec::new()));
        }
    }
    if let Some((_base, spec)) = split_array_header(trimmed)? {
        if spec.fields.is_none() && spec.length == 0 && !trimmed.ends_with(':') {
            return Err(format!("invalid empty TOON array header: {trimmed:?}"));
        }
        if let Some(next) = lines.get(*index) {
            if next.indent <= parent_indent {
                return Ok(Value::Array(Vec::new()));
            }
            return parse_array(lines, index, next.indent, spec);
        }
        return Ok(Value::Array(Vec::new()));
    }
    if !trimmed.is_empty() {
        return parse_scalar(trimmed);
    }
    if let Some(next) = lines.get(*index)
        && next.indent > parent_indent
    {
        if next.content.starts_with("- ") {
            return parse_dash_array(lines, index, next.indent);
        }
        return parse_object(lines, index, next.indent);
    }
    Ok(Value::Null)
}

fn parse_array(
    lines: &[ToonLine],
    index: &mut usize,
    indent: usize,
    spec: ArraySpec<'_>,
) -> Result<Value, String> {
    if let Some(fields) = spec.fields {
        let names: Vec<String> = fields
            .split(',')
            .map(|field| field.trim().to_owned())
            .collect();
        let mut rows = Vec::new();
        while *index < lines.len() && lines[*index].indent == indent {
            let values = split_csv(&lines[*index].content);
            if values.len() != names.len() {
                return Err(format!(
                    "TOON row has {} fields, expected {}: {:?}",
                    values.len(),
                    names.len(),
                    lines[*index]
                ));
            }
            let mut row = Map::new();
            for (name, value) in names.iter().zip(values) {
                row.insert(name.clone(), parse_scalar(value.trim())?);
            }
            rows.push(Value::Object(row));
            *index += 1;
        }
        return Ok(Value::Array(rows));
    }

    if lines
        .get(*index)
        .is_some_and(|line| line.indent == indent && line.content.starts_with("- "))
    {
        return parse_dash_array(lines, index, indent);
    }

    let mut rows = Vec::new();
    while *index < lines.len() && lines[*index].indent == indent {
        if lines[*index].content.contains(':') {
            rows.push(parse_object(lines, index, indent)?);
        } else {
            rows.push(parse_scalar(lines[*index].content.trim())?);
            *index += 1;
        }
    }
    Ok(Value::Array(rows))
}

fn parse_dash_array(lines: &[ToonLine], index: &mut usize, indent: usize) -> Result<Value, String> {
    let mut rows = Vec::new();
    while *index < lines.len() && lines[*index].indent == indent {
        if let Some(content) = lines[*index].content.strip_prefix("- ")
            && content.starts_with('[')
        {
            let content = content.to_owned();
            *index += 1;
            rows.push(parse_value(lines, index, indent, &content)?);
            continue;
        }
        let first = lines[*index]
            .content
            .strip_prefix("- ")
            .ok_or_else(|| format!("expected TOON dash item: {:?}", lines[*index]))?
            .to_owned();
        let (key, rest) = split_mapping(&first)?;
        *index += 1;
        let mut object = Map::new();
        object.insert(key, parse_value(lines, index, indent, &rest)?);
        if let Some(next) = lines.get(*index)
            && next.indent > indent
        {
            let child = parse_object(lines, index, next.indent)?;
            let Value::Object(child_map) = child else {
                return Err("TOON dash item child was not an object".to_owned());
            };
            object.extend(child_map);
        }
        rows.push(Value::Object(object));
    }
    Ok(Value::Array(rows))
}

fn split_mapping(content: &str) -> Result<(String, String), String> {
    let Some(colon) = find_unquoted_colon(content) else {
        return Err(format!("TOON mapping has no colon: {content:?}"));
    };
    let raw_key = content[..colon].trim();
    let array_start = find_unquoted_array_start(raw_key);
    let (base_key, key_suffix) = array_start.map_or((raw_key, ""), |start| {
        (&raw_key[..start], &raw_key[start..])
    });
    let key = if base_key.starts_with('"') {
        serde_json::from_str(base_key).map_err(|err| format!("invalid quoted TOON key: {err}"))?
    } else {
        base_key.to_owned()
    };
    let rest = if key_suffix.is_empty() {
        content[colon + 1..].to_owned()
    } else {
        format!("{key_suffix}:{}", &content[colon + 1..])
    };
    Ok((key, rest))
}

fn find_unquoted_array_start(content: &str) -> Option<usize> {
    let mut quoted = false;
    let mut escaped = false;
    for (idx, ch) in content.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && quoted {
            escaped = true;
        } else if ch == '"' {
            quoted = !quoted;
        } else if ch == '[' && !quoted {
            return Some(idx);
        }
    }
    None
}

fn find_unquoted_colon(content: &str) -> Option<usize> {
    let mut quoted = false;
    let mut escaped = false;
    for (idx, ch) in content.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && quoted {
            escaped = true;
        } else if ch == '"' {
            quoted = !quoted;
        } else if ch == ':' && !quoted {
            return Some(idx);
        }
    }
    None
}

fn split_array_header(raw: &str) -> Result<Option<(&str, ArraySpec<'_>)>, String> {
    let Some(open) = find_unquoted_array_start(raw) else {
        return Ok(None);
    };
    let Some(close_rel) = raw[open + 1..].find(']') else {
        return Err(format!("unterminated TOON array header: {raw:?}"));
    };
    let close = open + 1 + close_rel;
    let length = raw[open + 1..close]
        .parse::<usize>()
        .map_err(|err| format!("invalid TOON array length in {raw:?}: {err}"))?;
    let fields = if let Some(open_fields) = raw[close + 1..].find('{') {
        let start = close + 1 + open_fields + 1;
        let Some(end_rel) = raw[start..].find('}') else {
            return Err(format!("unterminated TOON fields header: {raw:?}"));
        };
        Some(&raw[start..start + end_rel])
    } else {
        None
    };
    Ok(Some((&raw[..open], ArraySpec { length, fields })))
}

fn split_csv(raw: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut escaped = false;
    for ch in raw.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && quoted {
            current.push(ch);
            escaped = true;
            continue;
        }
        if ch == '"' {
            quoted = !quoted;
            current.push(ch);
        } else if ch == ',' && !quoted {
            values.push(current.trim().to_owned());
            current.clear();
        } else {
            current.push(ch);
        }
    }
    values.push(current.trim().to_owned());
    values
}

fn parse_scalar(raw: &str) -> Result<Value, String> {
    let raw = raw.trim();
    if raw.is_empty() || raw == "null" {
        return Ok(Value::Null);
    }
    if raw.starts_with('"') {
        return serde_json::from_str(raw)
            .map_err(|err| format!("invalid TOON string {raw:?}: {err}"));
    }
    if raw == "true" || raw == "false" {
        return raw
            .parse::<bool>()
            .map(Value::Bool)
            .map_err(|err| format!("invalid boolean: {err}"));
    }
    if let Ok(number) = raw.parse::<i64>() {
        return Ok(Value::Number(number.into()));
    }
    if let Ok(number) = raw.parse::<f64>()
        && let Some(number) = serde_json::Number::from_f64(number)
    {
        return Ok(Value::Number(number));
    }
    Ok(Value::String(raw.to_owned()))
}
