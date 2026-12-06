use std::path::{Path, PathBuf};

use spoticli_cli::run_from_iter;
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
