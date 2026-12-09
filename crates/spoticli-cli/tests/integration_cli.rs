use std::path::{Path, PathBuf};

use spoticli::run_from_iter;
use spoticli_core::{AudioFeatures, Coverage, ItemKind, PlaylistRecord};
use spoticli_store::{IngestItem, Store};

fn unique_test_db(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    std::env::temp_dir().join(format!("spoticli_it_{label}_{nanos}.sqlite3"))
}

fn populate_realistic_mirror(db_path: &Path) {
    let mut store = Store::open(db_path).expect("open store");

    // 1. Potpourri playlist containing duplicate `[A, B, A]`, a `spotify:local:` vinyl rip,
    //    an unavailable `null` slot, and distinct genres/tempos.
    store
        .upsert_playlist_meta(&PlaylistRecord {
            id: "37i9PotpourriMega001".to_owned(),
            short_ref: "p:37i9".to_owned(),
            name: "[Vault] Everything Potpourri".to_owned(),
            description: "Years of mixed tracks".to_owned(),
            owner_id: "me".to_owned(),
            owned_by_me: true,
            collaborative: false,
            public: Some(false),
            snapshot_id: Some("snap_pot_1".to_owned()),
            coverage: Coverage::Complete,
            item_count: None,
            latest_view_id: None,
            last_added_at: None,
        })
        .expect("meta");

    let pot_items = vec![
        IngestItem {
            kind: ItemKind::Track,
            track_id: Some("4uLU6hMCjMI75M1A2tKUQC".to_owned()),
            uri: Some("spotify:track:4uLU6hMCjMI75M1A2tKUQC".to_owned()),
            title: "Teardrop".to_owned(),
            artist: "Massive Attack".to_owned(),
            album: "Mezzanine".to_owned(),
            year: Some(1998),
            isrc: Some("GBAAA9800001".to_owned()),
            added_at: Some("2019-02-01T10:00:00Z".to_owned()),
            playable: Some(true),
        },
        IngestItem {
            kind: ItemKind::Track,
            track_id: Some("2Foc5Q5nqNiosCNqttzHof".to_owned()),
            uri: Some("spotify:track:2Foc5Q5nqNiosCNqttzHof".to_owned()),
            title: "One More Time".to_owned(),
            artist: "Daft Punk".to_owned(),
            album: "Discovery".to_owned(),
            year: Some(2001),
            isrc: Some("FRZ010000120".to_owned()),
            added_at: Some("2020-06-15T12:00:00Z".to_owned()),
            playable: Some(true),
        },
        // Intentional duplicate of `Teardrop` at pos 2 (`[A, B, A]` edge case!)
        IngestItem {
            kind: ItemKind::Track,
            track_id: Some("4uLU6hMCjMI75M1A2tKUQC".to_owned()),
            uri: Some("spotify:track:4uLU6hMCjMI75M1A2tKUQC".to_owned()),
            title: "Teardrop".to_owned(),
            artist: "Massive Attack".to_owned(),
            album: "Mezzanine".to_owned(),
            year: Some(1998),
            isrc: Some("GBAAA9800001".to_owned()),
            added_at: Some("2023-11-04T09:00:00Z".to_owned()),
            playable: Some(true),
        },
        IngestItem {
            kind: ItemKind::Track,
            track_id: Some("0bXpmJyHHYPk6QBFj25bYF".to_owned()),
            uri: Some("spotify:track:0bXpmJyHHYPk6QBFj25bYF".to_owned()),
            title: "Roads".to_owned(),
            artist: "Portishead".to_owned(),
            album: "Dummy".to_owned(),
            year: Some(1994),
            isrc: Some("GBAAA9400009".to_owned()),
            added_at: Some("2018-09-10T00:00:00Z".to_owned()),
            playable: Some(true),
        },
        IngestItem {
            kind: ItemKind::Track,
            track_id: Some("7AzlLxHn24DxjgQX73F9fU".to_owned()),
            uri: Some("spotify:track:7AzlLxHn24DxjgQX73F9fU".to_owned()),
            title: "Music Sounds Better With You".to_owned(),
            artist: "Stardust".to_owned(),
            album: "Music Sounds Better With You".to_owned(),
            year: Some(1998),
            isrc: Some("FRZ029800777".to_owned()),
            added_at: Some("2021-07-19T18:00:00Z".to_owned()),
            playable: Some(true),
        },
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
        },
        IngestItem {
            kind: ItemKind::Unavailable,
            track_id: None,
            uri: None,
            title: "[Unavailable Track]".to_owned(),
            artist: String::new(),
            album: String::new(),
            year: None,
            isrc: None,
            added_at: Some("2016-05-01T00:00:00Z".to_owned()),
            playable: Some(false),
        },
    ];

    store
        .ingest_playlist_view(
            "37i9PotpourriMega001",
            Some("snap_pot_1"),
            Coverage::Complete,
            "2026-12-06T08:00:00Z",
            &pot_items,
        )
        .expect("ingest potpourri");

    // 2. Dead tiny/default-named subsumed playlist
    store
        .upsert_playlist_meta(&PlaylistRecord {
            id: "9xQaDeadStub0002".to_owned(),
            short_ref: "p:9xQa".to_owned(),
            name: "My Playlist #14".to_owned(),
            description: String::new(),
            owner_id: "me".to_owned(),
            owned_by_me: true,
            collaborative: false,
            public: Some(false),
            snapshot_id: Some("snap_dead_1".to_owned()),
            coverage: Coverage::Complete,
            item_count: None,
            latest_view_id: None,
            last_added_at: None,
        })
        .expect("dead meta");

    store
        .ingest_playlist_view(
            "9xQaDeadStub0002",
            Some("snap_dead_1"),
            Coverage::Complete,
            "2026-12-06T08:00:00Z",
            &pot_items[1..2],
        )
        .expect("ingest dead");

    // 3. Restricted foreign playlist (non-owned, 2026 Dev Mode 403)
    store
        .upsert_playlist_meta(&PlaylistRecord {
            id: "5Kz2RestrictedEditorial".to_owned(),
            short_ref: "p:5Kz2".to_owned(),
            name: "[Club] French Touch Editorial".to_owned(),
            description: "Editorial".to_owned(),
            owner_id: "spotify".to_owned(),
            owned_by_me: false,
            collaborative: false,
            public: Some(true),
            snapshot_id: Some("snap_ed_1".to_owned()),
            coverage: Coverage::Restricted,
            item_count: None,
            latest_view_id: None,
            last_added_at: None,
        })
        .expect("restricted meta");

    // Enrich features & tags
    store
        .upsert_features(
            "4uLU6hMCjMI75M1A2tKUQC",
            &AudioFeatures {
                tempo: Some(77.0),
                energy: Some(0.42),
                valence: Some(0.25),
                danceability: Some(0.61),
                acousticness: Some(0.35),
                instrumentalness: Some(0.50),
            },
        )
        .expect("feat");
    store
        .add_tags(
            "4uLU6hMCjMI75M1A2tKUQC",
            &["trip-hop", "downtempo", "bristol"],
        )
        .expect("tags");

    store
        .upsert_features(
            "0bXpmJyHHYPk6QBFj25bYF",
            &AudioFeatures {
                tempo: Some(74.0),
                energy: Some(0.35),
                valence: Some(0.19),
                danceability: Some(0.52),
                acousticness: Some(0.60),
                instrumentalness: Some(0.12),
            },
        )
        .expect("feat");
    store
        .add_tags(
            "0bXpmJyHHYPk6QBFj25bYF",
            &["trip-hop", "downtempo", "melancholic"],
        )
        .expect("tags");

    store
        .upsert_features(
            "2Foc5Q5nqNiosCNqttzHof",
            &AudioFeatures {
                tempo: Some(123.0),
                energy: Some(0.86),
                valence: Some(0.79),
                danceability: Some(0.84),
                acousticness: Some(0.04),
                instrumentalness: Some(0.18),
            },
        )
        .expect("feat");
    store
        .add_tags(
            "2Foc5Q5nqNiosCNqttzHof",
            &["french house", "disco house", "club"],
        )
        .expect("tags");

    store
        .upsert_features(
            "7AzlLxHn24DxjgQX73F9fU",
            &AudioFeatures {
                tempo: Some(124.0),
                energy: Some(0.82),
                valence: Some(0.83),
                danceability: Some(0.86),
                acousticness: Some(0.02),
                instrumentalness: Some(0.30),
            },
        )
        .expect("feat");
    store
        .add_tags(
            "7AzlLxHn24DxjgQX73F9fU",
            &["french house", "disco house", "club"],
        )
        .expect("tags");
}

#[test]
fn bare_invocation_prints_compact_quickstart_without_touching_db() {
    let out = run_from_iter(["spoticli"]);
    assert_eq!(out.exit_code, 0);
    assert!(out.stdout.contains("spoticli 0.1.0"));
    assert!(out.stdout.contains("spoticli robot-docs"));
    assert!(out.stdout.split_whitespace().count() < 150);
}

#[test]
fn limit_bounds_preview_only_while_save_as_preserves_full_membership() {
    let db = unique_test_db("limit_vs_take");
    populate_realistic_mirror(&db);
    let db_s = db.to_str().expect("utf8");

    // Select all tracks with bpm > 70, preview only 1 row (--limit 1), save as s:all_enriched
    let sel = run_from_iter([
        "spoticli",
        "--db",
        db_s,
        "--json",
        "select",
        "p:37i9",
        "--where",
        "bpm:>70",
        "--limit",
        "1",
        "--save-as",
        "s:all_enriched",
    ]);
    assert_eq!(sel.exit_code, 0, "stderr: {}", sel.stderr);
    let parsed: serde_json::Value = serde_json::from_str(&sel.stdout).expect("valid json");
    assert_eq!(parsed["meta"]["selected"], 5);
    assert_eq!(parsed["meta"]["shown"], 1);

    // Reading back s:all_enriched proves all 5 occurrences were persisted, NOT truncated to 1!
    let back = run_from_iter([
        "spoticli",
        "--db",
        db_s,
        "--json",
        "items",
        "s:all_enriched",
        "--all",
    ]);
    assert_eq!(back.exit_code, 0);
    let back_json: serde_json::Value = serde_json::from_str(&back.stdout).expect("json");
    assert_eq!(back_json["meta"]["selected"], 5);
    assert_eq!(back_json["data"].as_array().expect("rows").len(), 5);
}

#[test]
fn duplicate_occurrence_delete_and_orphan_guard_work_end_to_end() {
    let db = unique_test_db("dup_and_orphan");
    populate_realistic_mirror(&db);
    let db_s = db.to_str().expect("utf8");

    // 1. Removing unique track `Roads` (v1/3) must trip `E_WOULD_ORPHAN` (exit 8) by default!
    let orphan_attempt = run_from_iter([
        "spoticli", "--db", db_s, "--toon", "rm", "v1/3", "--from", "p:37i9",
    ]);
    assert_eq!(orphan_attempt.exit_code, 8);
    assert!(orphan_attempt.stderr.contains("E_WOULD_ORPHAN"));

    // 2. Removing only the SECOND copy of `Teardrop` (`v1/2`) in `[Teardrop, One More Time, Teardrop, ...]`
    //    succeeds AND journals `reinsert_survived_duplicates` for `v1/0`!
    let dup_rm = run_from_iter([
        "spoticli", "--db", db_s, "--json", "rm", "v1/2", "--from", "p:37i9",
    ]);
    assert_eq!(dup_rm.exit_code, 0, "stderr: {}", dup_rm.stderr);
    let plan_val: serde_json::Value = serde_json::from_str(&dup_rm.stdout).expect("json");
    let steps = plan_val["data"]["steps"].as_array().expect("steps");
    assert!(
        steps
            .iter()
            .any(|s| s["op"] == "reinsert_survived_duplicates"),
        "expected survived duplicate re-insert step, got: {steps:?}"
    );
}

#[test]
fn toon_output_audit_split_and_forgiving_parser_work_end_to_end() {
    let db = unique_test_db("toon_flow");
    populate_realistic_mirror(&db);
    let db_s = db.to_str().expect("utf8");

    // Forgiving read-only typo (`triag` -> `triage`) emits W_NORMALIZED warning and valid TOON via `tru`
    let triage = run_from_iter(["spoticli", "--db", db_s, "--toon", "triag"]);
    assert_eq!(triage.exit_code, 0, "stderr: {}", triage.stderr);
    assert!(triage.stderr.contains("W_NORMALIZED"));
    assert!(triage.stdout.contains("playlists_total"));

    // Dead playlist audit flags `My Playlist #14` (`default-name`, `tiny`, `subsumed`) and foreign playlist
    let audit = run_from_iter(["spoticli", "--db", db_s, "--json", "audit", "dead"]);
    assert_eq!(audit.exit_code, 0);
    let audit_val: serde_json::Value = serde_json::from_str(&audit.stdout).expect("json");
    let rows = audit_val["data"].as_array().expect("array");
    assert!(rows.iter().any(|r| r["name"] == "My Playlist #14"));

    // Split potpourri playlist into verified Audition-Before-Retirement plan (`source_removals == 0`)
    let split = run_from_iter([
        "spoticli", "--db", db_s, "--json", "split", "p:37i9", "--k", "2",
    ]);
    assert_eq!(split.exit_code, 0, "stderr: {}", split.stderr);
    let split_val: serde_json::Value = serde_json::from_str(&split.stdout).expect("json");
    assert_eq!(split_val["data"]["accounting"]["source_removals"], 0);
    assert_eq!(split_val["data"]["accounting"]["orphaned_tracks"], 0);
    assert_eq!(split_val["data"]["accounting"]["local_preserved"], 1);

    // Mismatched `--expect` digest is rejected with exit 7 (`E_EXPECT_MISMATCH`)
    let plan_id = split_val["data"]["plan_id"].as_str().expect("plan_id");
    let bad_apply = run_from_iter([
        "spoticli",
        "--db",
        db_s,
        "--toon",
        "plan",
        "apply",
        plan_id,
        "--expect",
        "b3_wrongdigest00",
    ]);
    assert_eq!(bad_apply.exit_code, 7);
    assert!(bad_apply.stderr.contains("E_EXPECT_MISMATCH"));
}

#[test]
fn human_format_renders_distinct_from_toon_for_data_and_errors() {
    let db = unique_test_db("human_vs_toon");
    populate_realistic_mirror(&db);
    let db_s = db.to_str().expect("utf8");

    // 1. triage
    let triage_human = run_from_iter([
        "spoticli",
        "--db",
        db_s,
        "--robot-format",
        "human",
        "triage",
    ]);
    let triage_toon = run_from_iter(["spoticli", "--db", db_s, "--toon", "triage"]);
    assert_eq!(triage_human.exit_code, 0, "stderr: {}", triage_human.stderr);
    assert_eq!(triage_toon.exit_code, 0, "stderr: {}", triage_toon.stderr);
    assert_ne!(triage_human.stdout, triage_toon.stdout);
    assert!(
        triage_human.stdout.starts_with("[triage]"),
        "expected [triage] header, got:\n{}",
        triage_human.stdout
    );
    assert!(triage_human.stdout.contains("playlists_total: 3"));
    assert!(triage_human.stdout.contains("next:"));
    assert!(!triage_human.stdout.starts_with("meta:\n"));

    // 2. ls
    let ls_human = run_from_iter(["spoticli", "--db", db_s, "--robot-format", "human", "ls"]);
    let ls_toon = run_from_iter(["spoticli", "--db", db_s, "--toon", "ls"]);
    assert_eq!(ls_human.exit_code, 0, "stderr: {}", ls_human.stderr);
    assert_eq!(ls_toon.exit_code, 0, "stderr: {}", ls_toon.stderr);
    assert_ne!(ls_human.stdout, ls_toon.stdout);
    assert!(
        ls_human
            .stdout
            .starts_with("[playlists] selected=3 shown=3"),
        "expected [playlists] header, got:\n{}",
        ls_human.stdout
    );
    assert!(ls_human.stdout.contains("short_ref"));
    assert!(ls_human.stdout.contains("name"));
    assert!(ls_human.stdout.contains("[Vault] Everything Potpourri"));
    assert!(ls_human.stdout.contains("---"));

    // 3. items p:37i9 --limit 3
    let items_human = run_from_iter([
        "spoticli",
        "--db",
        db_s,
        "--robot-format",
        "human",
        "items",
        "p:37i9",
        "--limit",
        "3",
    ]);
    let items_toon = run_from_iter([
        "spoticli", "--db", db_s, "--toon", "items", "p:37i9", "--limit", "3",
    ]);
    assert_eq!(items_human.exit_code, 0, "stderr: {}", items_human.stderr);
    assert_eq!(items_toon.exit_code, 0, "stderr: {}", items_toon.stderr);
    assert_ne!(items_human.stdout, items_toon.stdout);
    assert!(
        items_human
            .stdout
            .starts_with("[items] selected=7 shown=3 view=v1 coverage=complete cursor=off_3"),
        "expected [items] header, got:\n{}",
        items_human.stdout
    );
    assert!(items_human.stdout.contains("occ"));
    assert!(items_human.stdout.contains("artist"));
    assert!(items_human.stdout.contains("title"));
    assert!(items_human.stdout.contains("Massive Attack"));
    assert!(items_human.stdout.contains("Teardrop"));
    assert!(items_human.stdout.contains("Daft Punk"));
    assert!(items_human.stdout.contains("One More Time"));
    assert!(items_human.stdout.contains("next:"));

    // 4. show p:doesnotexist (exit 3)
    let err_human = run_from_iter([
        "spoticli",
        "--db",
        db_s,
        "--robot-format",
        "human",
        "show",
        "p:doesnotexist",
    ]);
    let err_toon = run_from_iter(["spoticli", "--db", db_s, "--toon", "show", "p:doesnotexist"]);
    assert_eq!(err_human.exit_code, 3);
    assert_eq!(err_toon.exit_code, 3);
    assert!(err_human.stdout.is_empty());
    assert!(err_toon.stdout.is_empty());
    assert_ne!(err_human.stderr, err_toon.stderr);
    assert!(
        err_human.stderr.contains("error [E_NOT_FOUND] (exit 3):"),
        "expected human error line, got:\n{}",
        err_human.stderr
    );
    assert!(!err_human.stderr.starts_with("error:\n"));
}

#[test]
fn ls_where_filters_pagination_and_middle_dot_tree() {
    let db = unique_test_db("ls_where_page_tree");
    populate_realistic_mirror(&db);
    let db_s = db.to_str().expect("utf8");

    // 1. ls --where owned:true returns ONLY owned playlists (never 0)
    let owned = run_from_iter([
        "spoticli",
        "--db",
        db_s,
        "--json",
        "ls",
        "--where",
        "owned:true",
    ]);
    assert_eq!(owned.exit_code, 0, "stderr: {}", owned.stderr);
    let owned_val: serde_json::Value = serde_json::from_str(&owned.stdout).expect("owned json");
    let owned_rows = owned_val["data"].as_array().expect("owned array");
    assert_eq!(
        owned_rows.len(),
        2,
        "expected 2 owned playlists: {owned_rows:?}"
    );
    assert!(
        owned_rows
            .iter()
            .all(|row| row["owned_by_me"].as_bool() == Some(true))
    );

    // 2. ls --where "coverage:complete items:>=5" filters properly
    let big_complete = run_from_iter([
        "spoticli",
        "--db",
        db_s,
        "--json",
        "ls",
        "--where",
        "coverage:complete items:>=5",
    ]);
    assert_eq!(big_complete.exit_code, 0, "stderr: {}", big_complete.stderr);
    let big_val: serde_json::Value =
        serde_json::from_str(&big_complete.stdout).expect("big complete json");
    let big_rows = big_val["data"].as_array().expect("big array");
    assert_eq!(big_rows.len(), 1, "expected 1 playlist: {big_rows:?}");
    assert_eq!(big_rows[0]["short_ref"], "p:37i9");
    assert_eq!(big_rows[0]["coverage"], "complete");
    assert!(big_rows[0]["item_count"].as_u64().expect("item_count") >= 5);

    // 3. ls --where "-owned:true" returns only non-owned playlists
    let non_owned = run_from_iter([
        "spoticli",
        "--db",
        db_s,
        "--json",
        "ls",
        "--where",
        "-owned:true",
    ]);
    assert_eq!(non_owned.exit_code, 0, "stderr: {}", non_owned.stderr);
    let non_owned_val: serde_json::Value =
        serde_json::from_str(&non_owned.stdout).expect("non-owned json");
    let non_owned_rows = non_owned_val["data"].as_array().expect("non-owned array");
    assert_eq!(
        non_owned_rows.len(),
        1,
        "expected 1 non-owned playlist: {non_owned_rows:?}"
    );
    assert_eq!(non_owned_rows[0]["short_ref"], "p:5Kz2");
    assert_eq!(non_owned_rows[0]["owned_by_me"], false);

    // 4. ls --limit 1 --offset 0 sets meta.selected == 3, meta.shown == 1, meta.next_cursor == "off_1"
    let paged = run_from_iter([
        "spoticli", "--db", db_s, "--json", "ls", "--limit", "1", "--offset", "0",
    ]);
    assert_eq!(paged.exit_code, 0, "stderr: {}", paged.stderr);
    let paged_val: serde_json::Value = serde_json::from_str(&paged.stdout).expect("paged json");
    assert_eq!(paged_val["meta"]["selected"], 3);
    assert_eq!(paged_val["meta"]["shown"], 1);
    assert_eq!(paged_val["meta"]["next_cursor"], "off_1");
    assert_eq!(paged_val["data"].as_array().expect("paged rows").len(), 1);
    assert!(
        paged_val["next_steps"]
            .as_array()
            .expect("next_steps")
            .iter()
            .any(|s| s["cmd"].as_str().is_some_and(|c| c.contains("--offset 1")))
    );

    // 5. Add a playlist named "Crate · French House" and assert ls --tree places it under "Crate"
    let store = Store::open(&db).expect("reopen store");
    store
        .upsert_playlist_meta(&PlaylistRecord {
            id: "8mNrCrateHouse0004".to_owned(),
            short_ref: "p:8mNr".to_owned(),
            name: "Crate \u{00b7} French House".to_owned(),
            description: "Middle-dot folder test".to_owned(),
            owner_id: "me".to_owned(),
            owned_by_me: true,
            collaborative: false,
            public: Some(false),
            snapshot_id: Some("snap_crate_1".to_owned()),
            coverage: Coverage::Complete,
            item_count: Some(0),
            latest_view_id: None,
            last_added_at: None,
        })
        .expect("upsert middle-dot playlist");

    let tree = run_from_iter(["spoticli", "--db", db_s, "--json", "ls", "--tree"]);
    assert_eq!(tree.exit_code, 0, "stderr: {}", tree.stderr);
    let tree_val: serde_json::Value = serde_json::from_str(&tree.stdout).expect("tree json");
    let crate_group = tree_val["data"]["Crate"]
        .as_array()
        .expect("Crate virtual folder in ls --tree");
    assert_eq!(crate_group.len(), 1);
    assert_eq!(crate_group[0]["name"], "Crate \u{00b7} French House");
    assert!(tree_val["data"]["Vault"].is_array());
    assert!(tree_val["data"]["Club"].is_array());
    assert!(tree_val["data"]["(root)"].is_array());
}

#[test]
fn find_structured_hybrid_isrc_membership_and_liked_only_fts() {
    let db = unique_test_db("find_structured_isrc_liked");
    populate_realistic_mirror(&db);
    let db_s = db.to_str().expect("utf8");

    // Upsert a Liked-only track (in no playlist) without extra tag writes so upsert_liked FTS is exercised directly.
    let store = Store::open(&db).expect("reopen store");
    let liked_only = IngestItem {
        kind: ItemKind::Track,
        track_id: Some("9zXyLikedOnlySolo0001".to_owned()),
        uri: Some("spotify:track:9zXyLikedOnlySolo0001".to_owned()),
        title: "Roygbiv".to_owned(),
        artist: "Boards of Canada".to_owned(),
        album: "House of Mirrors".to_owned(),
        year: Some(1998),
        isrc: Some("GBWAR9800001".to_owned()),
        added_at: Some("2024-03-01T00:00:00Z".to_owned()),
        playable: Some(true),
    };
    store
        .upsert_liked(&liked_only, "2024-03-01T00:00:00Z")
        .expect("upsert liked-only track");

    // 1. find "bpm:120..130" (default hybrid mode) returns Daft Punk & Stardust (NOT 0!)
    let bpm_out = run_from_iter(["spoticli", "--db", db_s, "--json", "find", "bpm:120..130"]);
    assert_eq!(bpm_out.exit_code, 0, "stderr: {}", bpm_out.stderr);
    let bpm_val: serde_json::Value = serde_json::from_str(&bpm_out.stdout).expect("bpm json");
    let bpm_hits = bpm_val["data"].as_array().expect("bpm hits");
    assert_eq!(
        bpm_hits.len(),
        2,
        "expected 2 hits for bpm:120..130: {bpm_hits:?}"
    );
    let bpm_artists: Vec<&str> = bpm_hits
        .iter()
        .filter_map(|h| h["artist"].as_str())
        .collect();
    assert!(bpm_artists.contains(&"Daft Punk"));
    assert!(bpm_artists.contains(&"Stardust"));

    // 2. find "isrc:GB-AAA-9800001" returns Teardrop
    let isrc_out = run_from_iter([
        "spoticli",
        "--db",
        db_s,
        "--json",
        "find",
        "isrc:GB-AAA-9800001",
    ]);
    assert_eq!(isrc_out.exit_code, 0, "stderr: {}", isrc_out.stderr);
    let isrc_val: serde_json::Value = serde_json::from_str(&isrc_out.stdout).expect("isrc json");
    let isrc_hits = isrc_val["data"].as_array().expect("isrc hits");
    assert_eq!(isrc_hits.len(), 1, "expected 1 hit for ISRC: {isrc_hits:?}");
    assert_eq!(isrc_hits[0]["title"], "Teardrop");
    assert_eq!(isrc_hits[0]["artist"], "Massive Attack");

    // 3. find "in:p:37i9 house" filters by playlist membership
    let member_out = run_from_iter([
        "spoticli",
        "--db",
        db_s,
        "--json",
        "find",
        "in:p:37i9 house",
    ]);
    assert_eq!(member_out.exit_code, 0, "stderr: {}", member_out.stderr);
    let member_val: serde_json::Value =
        serde_json::from_str(&member_out.stdout).expect("member json");
    let member_hits = member_val["data"].as_array().expect("member hits");
    let member_uris: Vec<&str> = member_hits
        .iter()
        .filter_map(|h| h["uri"].as_str())
        .collect();
    assert!(
        member_uris.contains(&"spotify:track:2Foc5Q5nqNiosCNqttzHof"),
        "expected Daft Punk in p:37i9 house hits: {member_hits:?}"
    );
    assert!(
        member_uris.contains(&"spotify:track:7AzlLxHn24DxjgQX73F9fU"),
        "expected Stardust in p:37i9 house hits: {member_hits:?}"
    );
    assert!(
        !member_uris.contains(&"spotify:track:9zXyLikedOnlySolo0001"),
        "liked-only track outside p:37i9 must be excluded: {member_hits:?}"
    );

    // Narrower playlist p:9xQa (only Daft Punk) excludes Stardust too
    let narrow_out = run_from_iter([
        "spoticli",
        "--db",
        db_s,
        "--json",
        "find",
        "in:p:9xQa house",
    ]);
    assert_eq!(narrow_out.exit_code, 0, "stderr: {}", narrow_out.stderr);
    let narrow_val: serde_json::Value =
        serde_json::from_str(&narrow_out.stdout).expect("narrow json");
    let narrow_hits = narrow_val["data"].as_array().expect("narrow hits");
    assert_eq!(
        narrow_hits.len(),
        1,
        "expected only Daft Punk in p:9xQa: {narrow_hits:?}"
    );
    assert_eq!(narrow_hits[0]["artist"], "Daft Punk");

    // 4. Liked-only track (in no playlist) is returned by both --mode lexical and --mode hybrid
    for mode in ["lexical", "hybrid"] {
        let liked_out = run_from_iter([
            "spoticli", "--db", db_s, "--json", "find", "Roygbiv", "--mode", mode,
        ]);
        assert_eq!(
            liked_out.exit_code, 0,
            "mode {mode} stderr: {}",
            liked_out.stderr
        );
        let liked_val: serde_json::Value =
            serde_json::from_str(&liked_out.stdout).expect("liked json");
        let liked_hits = liked_val["data"].as_array().expect("liked hits");
        assert_eq!(
            liked_hits.len(),
            1,
            "expected Liked-only track in --mode {mode}, got: {liked_hits:?}"
        );
        assert_eq!(liked_hits[0]["title"], "Roygbiv");
        assert_eq!(liked_hits[0]["artist"], "Boards of Canada");
        assert!(
            liked_hits[0]["lexical_rank"].as_u64().is_some(),
            "expected FTS5 lexical_rank for Liked-only track in --mode {mode}"
        );
    }
}

#[test]
fn plan_summary_truncates_over_200_uris_and_full_flag_expands() {
    let db = unique_test_db("plan_compact_full");
    populate_realistic_mirror(&db);
    let db_s = db.to_str().expect("utf8");

    // Populate a 250-track enriched playlist
    {
        let mut store = Store::open(&db).expect("open store");
        store
            .upsert_playlist_meta(&PlaylistRecord {
                id: "mega250Playlist0001".to_owned(),
                short_ref: "p:mega".to_owned(),
                name: "[Vault] Mega 250".to_owned(),
                description: "250 enriched tracks for plan truncation".to_owned(),
                owner_id: "me".to_owned(),
                owned_by_me: true,
                collaborative: false,
                public: Some(false),
                snapshot_id: Some("snap_mega_1".to_owned()),
                coverage: Coverage::Complete,
                item_count: None,
                latest_view_id: None,
                last_added_at: None,
            })
            .expect("upsert mega meta");

        let items: Vec<IngestItem> = (0..250)
            .map(|idx| {
                let tid = format!("megaTrackId{idx:04}000001");
                IngestItem {
                    kind: ItemKind::Track,
                    track_id: Some(tid.clone()),
                    uri: Some(format!("spotify:track:{tid}")),
                    title: format!("House Anthem #{idx:03}"),
                    artist: format!("Artist {}", idx % 10),
                    album: "Mega Compilation".to_owned(),
                    year: Some(2005),
                    isrc: Some(format!("FRMEG05{idx:05}")),
                    added_at: Some("2025-01-01T00:00:00Z".to_owned()),
                    playable: Some(true),
                }
            })
            .collect();

        store
            .ingest_playlist_view(
                "mega250Playlist0001",
                Some("snap_mega_1"),
                Coverage::Complete,
                "2026-12-06T09:00:00Z",
                &items,
            )
            .expect("ingest 250 tracks");

        let features = AudioFeatures {
            tempo: Some(124.0),
            energy: Some(0.84),
            valence: Some(0.76),
            danceability: Some(0.82),
            acousticness: Some(0.05),
            instrumentalness: Some(0.15),
        };
        for idx in 0..250 {
            let tid = format!("megaTrackId{idx:04}000001");
            store
                .upsert_features(&tid, &features)
                .expect("upsert mega features");
            store
                .add_tags(&tid, &["french house"])
                .expect("add mega tag");
        }
    }

    // 1. Run `split` without `--full` -> compact truncation to 20 URIs with totals & next_steps hint
    let split = run_from_iter([
        "spoticli", "--db", db_s, "--json", "split", "p:mega", "--k", "1",
    ]);
    assert_eq!(split.exit_code, 0, "stderr: {}", split.stderr);
    let split_val: serde_json::Value = serde_json::from_str(&split.stdout).expect("split json");
    let plan_id = split_val["data"]["plan_id"]
        .as_str()
        .expect("plan_id")
        .to_owned();
    let digest = split_val["data"]["digest"]
        .as_str()
        .expect("digest")
        .to_owned();
    let add_step = split_val["data"]["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .find(|s| s["op"] == "add_items_and_verify")
        .expect("add_items_and_verify step");
    assert_eq!(add_step["uris"].as_array().expect("uris").len(), 20);
    assert_eq!(add_step["uris_total"], 250);
    assert_eq!(add_step["uris_truncated"], true);

    let expected_full_cmd = format!("plan show {plan_id} --full");
    let next_steps = split_val["next_steps"].as_array().expect("next_steps");
    assert!(
        next_steps.iter().any(|s| {
            s["cmd"]
                .as_str()
                .is_some_and(|cmd| cmd.contains(&expected_full_cmd))
        }),
        "expected next_steps to suggest `{expected_full_cmd}`, got: {next_steps:?}"
    );

    // 2. Run `plan show <id> --full` -> expands to all 250 URIs and clears truncation markers
    let full = run_from_iter([
        "spoticli", "--db", db_s, "--json", "plan", "show", &plan_id, "--full",
    ]);
    assert_eq!(full.exit_code, 0, "stderr: {}", full.stderr);
    let full_val: serde_json::Value = serde_json::from_str(&full.stdout).expect("full json");
    assert_eq!(full_val["data"]["digest"], digest);
    let full_step = full_val["data"]["steps"]
        .as_array()
        .expect("full steps")
        .iter()
        .find(|s| s["op"] == "add_items_and_verify")
        .expect("full add_items_and_verify step");
    assert_eq!(full_step["uris"].as_array().expect("full uris").len(), 250);
    assert!(
        full_step
            .get("uris_truncated")
            .is_none_or(|v| v.as_bool() == Some(false)),
        "uris_truncated should be absent/false with --full: {full_step:?}"
    );

    // 3. `dedupe` on a playlist with 0 duplicates produces a 0-step, estimated_api_calls == 0 plan
    let dedupe = run_from_iter(["spoticli", "--db", db_s, "--json", "dedupe", "p:mega"]);
    assert_eq!(dedupe.exit_code, 0, "stderr: {}", dedupe.stderr);
    let dedupe_val: serde_json::Value = serde_json::from_str(&dedupe.stdout).expect("dedupe json");
    assert!(
        dedupe_val["data"]["steps"]
            .as_array()
            .expect("dedupe steps")
            .is_empty(),
        "expected 0 steps for duplicate-free playlist: {dedupe_val}"
    );
    assert_eq!(dedupe_val["data"]["accounting"]["estimated_api_calls"], 0);
    assert_eq!(dedupe_val["data"]["accounting"]["source_removals"], 0);

    // 4. `rm v1/999 --from p:37i9` returns exit 3 (`E_NOT_FOUND`)
    let missing_rm = run_from_iter([
        "spoticli", "--db", db_s, "--json", "rm", "v1/999", "--from", "p:37i9",
    ]);
    assert_eq!(missing_rm.exit_code, 3);
    assert!(missing_rm.stdout.is_empty());
    let missing_err: serde_json::Value =
        serde_json::from_str(&missing_rm.stderr).expect("error json on stderr");
    assert_eq!(missing_err["error"]["code"], "E_NOT_FOUND");
    assert_eq!(missing_err["error"]["exit"], 3);
}
