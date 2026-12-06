#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use spoticli::run_from_iter;
use spoticli_core::{AudioFeatures, Coverage, ItemKind, PlaylistRecord};
use spoticli_store::{IngestItem, Store};

const REGIMES: [(&str, &str, f64, f64, f64); 6] = [
    ("jazz", "acoustic", 92.0, 0.35, 0.55),
    ("techno", "club", 132.0, 0.90, 0.45),
    ("indie", "guitar", 114.0, 0.65, 0.72),
    ("ambient", "drone", 70.0, 0.15, 0.30),
    ("hiphop", "boombap", 96.0, 0.70, 0.60),
    ("soul", "groove", 108.0, 0.55, 0.80),
];

fn unique_path(label: &str, suffix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    std::env::temp_dir().join(format!("spoticli_monkey_{label}_{nanos}{suffix}"))
}

fn playlist(id: &str, short_ref: &str, name: &str) -> PlaylistRecord {
    PlaylistRecord {
        id: id.to_owned(),
        short_ref: short_ref.to_owned(),
        name: name.to_owned(),
        description: "Synthetic monkey-test playlist".to_owned(),
        owner_id: "me".to_owned(),
        owned_by_me: true,
        collaborative: false,
        public: Some(false),
        snapshot_id: Some(format!("snapshot-{id}")),
        coverage: Coverage::Complete,
        item_count: None,
        latest_view_id: None,
        last_added_at: None,
    }
}

fn track_item(
    id: &str,
    uri: &str,
    title: &str,
    artist: &str,
    year: i32,
    isrc: Option<&str>,
    added_at: &str,
) -> IngestItem {
    IngestItem {
        kind: ItemKind::Track,
        track_id: Some(id.to_owned()),
        uri: Some(uri.to_owned()),
        title: title.to_owned(),
        artist: artist.to_owned(),
        album: "Synthetic Album".to_owned(),
        year: Some(year),
        isrc: isrc.map(str::to_owned),
        added_at: Some(added_at.to_owned()),
        playable: Some(true),
    }
}

fn local_item(index: usize, title: &str) -> IngestItem {
    IngestItem {
        kind: ItemKind::Local,
        track_id: None,
        uri: Some(format!("spotify:local:Vinyl:Rip:{title}:{index}:240")),
        title: title.to_owned(),
        artist: "Local Vinyl Band".to_owned(),
        album: "Local Rips".to_owned(),
        year: Some(2024),
        isrc: None,
        added_at: Some(format!("2024-01-01T00:{index:02}:00Z")),
        playable: Some(true),
    }
}

fn episode_item(index: usize) -> IngestItem {
    IngestItem {
        kind: ItemKind::Episode,
        track_id: None,
        uri: Some(format!("spotify:episode:synthetic-{index:03}")),
        title: format!("Podcast Episode {index}"),
        artist: "Synthetic Podcast".to_owned(),
        album: "Synthetic Episodes".to_owned(),
        year: Some(2025),
        isrc: None,
        added_at: Some(format!("2025-01-01T00:{index:02}:00Z")),
        playable: Some(true),
    }
}

fn unavailable_item(index: usize) -> IngestItem {
    IngestItem {
        kind: ItemKind::Unavailable,
        track_id: None,
        uri: None,
        title: format!("Unavailable Slot {index}"),
        artist: String::new(),
        album: String::new(),
        year: None,
        isrc: None,
        added_at: Some(format!("2020-01-01T00:{index:02}:00Z")),
        playable: Some(false),
    }
}

fn json_output(out: &spoticli::CliOutput, context: &str) -> Value {
    assert_eq!(out.exit_code, 0, "{context} failed: {}", out.stderr);
    serde_json::from_str(&out.stdout).unwrap_or_else(|err| {
        panic!(
            "{context} returned invalid JSON: {err}; stdout={}",
            out.stdout
        )
    })
}

fn populate_monster_mirror(db_path: &Path) {
    let mut store = Store::open(db_path).expect("open monster store");
    let monster = playlist(
        "monster-5000",
        "p:monster",
        "[Monkey] 5,000 Occurrence Monster Potpourri",
    );
    store.upsert_playlist_meta(&monster).expect("monster meta");

    let mut items = Vec::with_capacity(5_000);
    for pos in 0..4_500 {
        let (genre, mood, bpm, energy, valence) = REGIMES[pos % REGIMES.len()];
        let id = format!("monster-track-{pos:04}");
        let uri = format!("spotify:track:{id}");
        let title = format!("{genre} Track {pos}");
        let artist = format!("{genre} Artist {}", pos % 90);
        let isrc = format!("USMONSTER{pos:06}");
        let added_at = format!("2020-{:02}-{:02}T00:00:00Z", (pos % 12) + 1, (pos % 27) + 1);
        items.push(track_item(
            &id,
            &uri,
            &title,
            &artist,
            1980 + (pos % 45) as i32,
            Some(&isrc),
            &added_at,
        ));
        assert!(genre != mood || bpm > 0.0 || energy > 0.0 || valence > 0.0);
    }

    // Add 300 occurrences using the explicit [A, B, A, C, A] duplicate pattern.
    let duplicate_positions = [0usize, 1, 0, 2, 0];
    for duplicate_index in 0..300 {
        let source =
            items[duplicate_positions[duplicate_index % duplicate_positions.len()]].clone();
        let mut duplicate = source;
        duplicate.added_at = Some(format!(
            "2025-{:02}-{:02}T12:00:00Z",
            (duplicate_index % 12) + 1,
            (duplicate_index % 27) + 1
        ));
        items.push(duplicate);
    }

    // These tracks deliberately have neither tags nor audio features.
    for index in 0..100 {
        let id = format!("monster-unannotated-{index:03}");
        let uri = format!("spotify:track:{id}");
        items.push(track_item(
            &id,
            &uri,
            &format!("Unannotated Track {index}"),
            "Unknown Artist",
            2026,
            None,
            "2026-01-01T00:00:00Z",
        ));
    }
    for index in 0..50 {
        items.push(local_item(index, &format!("Vinyl Rip {index}")));
    }
    for index in 0..30 {
        items.push(episode_item(index));
    }
    for index in 0..20 {
        items.push(unavailable_item(index));
    }

    assert_eq!(items.len(), 5_000);
    assert_eq!(
        items
            .iter()
            .filter(|item| item.kind == ItemKind::Local)
            .count(),
        50
    );
    assert_eq!(
        items
            .iter()
            .filter(|item| item.kind == ItemKind::Episode)
            .count(),
        30
    );
    assert_eq!(
        items
            .iter()
            .filter(|item| item.kind == ItemKind::Unavailable)
            .count(),
        20
    );

    store
        .ingest_playlist_view(
            &monster.id,
            monster.snapshot_id.as_deref(),
            Coverage::Complete,
            "2026-12-06T08:00:00Z",
            &items,
        )
        .expect("ingest monster");

    for pos in 0..4_500 {
        let (genre, mood, bpm, energy, valence) = REGIMES[pos % REGIMES.len()];
        let id = format!("monster-track-{pos:04}");
        store
            .upsert_features(
                &id,
                &AudioFeatures {
                    tempo: Some(bpm),
                    energy: Some(energy),
                    valence: Some(valence),
                    danceability: Some((energy + 0.1).min(1.0)),
                    acousticness: Some((1.0 - energy).max(0.0)),
                    instrumentalness: Some((pos % 10) as f64 / 10.0),
                },
            )
            .expect("feature enrichment");
        store.add_tags(&id, &[genre, mood]).expect("tag enrichment");
    }

    let seed_a = playlist("seed-jazz", "p:seed-jazz", "Seed Jazz");
    let seed_b = playlist("seed-club", "p:seed-club", "Seed Club");
    store.upsert_playlist_meta(&seed_a).expect("seed a meta");
    store.upsert_playlist_meta(&seed_b).expect("seed b meta");
    let jazz_seed_items = vec![items[0].clone(), items[6].clone(), items[12].clone()];
    let club_seed_items = vec![items[1].clone(), items[7].clone(), items[13].clone()];
    store
        .ingest_playlist_view(
            &seed_a.id,
            seed_a.snapshot_id.as_deref(),
            Coverage::Complete,
            "2026-12-06T08:00:00Z",
            &jazz_seed_items,
        )
        .expect("ingest seed a");
    store
        .ingest_playlist_view(
            &seed_b.id,
            seed_b.snapshot_id.as_deref(),
            Coverage::Complete,
            "2026-12-06T08:00:00Z",
            &club_seed_items,
        )
        .expect("ingest seed b");
}

fn populate_dedupe_mirror(db_path: &Path) {
    let mut store = Store::open(db_path).expect("open dedupe store");
    let pl = playlist("dedupe-tricky", "p:dedupe", "Dedupe Tricky Cases");
    store.upsert_playlist_meta(&pl).expect("dedupe meta");

    let uri_a = "spotify:track:dedupe-a";
    let items = vec![
        track_item(
            "dedupe-a",
            uri_a,
            "A",
            "Synthetic Artist",
            2022,
            None,
            "2022-01-01T00:00:00Z",
        ),
        track_item(
            "dedupe-b",
            "spotify:track:dedupe-b",
            "B",
            "Synthetic Artist",
            2020,
            None,
            "2020-01-01T00:00:00Z",
        ),
        track_item(
            "dedupe-a",
            uri_a,
            "A",
            "Synthetic Artist",
            2018,
            None,
            "2018-01-01T00:00:00Z",
        ),
        track_item(
            "dedupe-a",
            uri_a,
            "A",
            "Synthetic Artist",
            2024,
            None,
            "2024-01-01T00:00:00Z",
        ),
        track_item(
            "dedupe-isrc-a",
            "spotify:track:dedupe-isrc-a",
            "ISRC A",
            "ISRC Artist",
            2021,
            Some("USRC19900001"),
            "2021-01-01T00:00:00Z",
        ),
        track_item(
            "dedupe-isrc-b",
            "spotify:track:dedupe-isrc-b",
            "ISRC B",
            "ISRC Artist",
            2019,
            Some("us-rc-1990-0001"),
            "2019-01-01T00:00:00Z",
        ),
        track_item(
            "dedupe-heroes-remaster",
            "spotify:track:dedupe-heroes-remaster",
            "Heroes - 2017 Remaster",
            "David Bowie",
            2017,
            None,
            "2022-01-01T00:00:00Z",
        ),
        track_item(
            "dedupe-heroes",
            "spotify:track:dedupe-heroes",
            "Heroes",
            "David Bowie",
            1977,
            None,
            "2017-01-01T00:00:00Z",
        ),
        IngestItem {
            kind: ItemKind::Local,
            track_id: None,
            uri: Some("spotify:local:David Bowie:Heroes:Heroes Vinyl 1:240".to_owned()),
            title: "Heroes".to_owned(),
            artist: "David Bowie".to_owned(),
            album: "Local Heroes".to_owned(),
            year: Some(1977),
            isrc: None,
            added_at: Some("2016-01-01T00:00:00Z".to_owned()),
            playable: Some(true),
        },
        IngestItem {
            kind: ItemKind::Local,
            track_id: None,
            uri: Some("spotify:local:David Bowie:Heroes:Heroes Vinyl 2:240".to_owned()),
            title: "Heroes".to_owned(),
            artist: "David Bowie".to_owned(),
            album: "Local Heroes".to_owned(),
            year: Some(1977),
            isrc: None,
            added_at: Some("2015-01-01T00:00:00Z".to_owned()),
            playable: Some(true),
        },
    ];
    assert_eq!(items.len(), 10);
    store
        .ingest_playlist_view(
            &pl.id,
            pl.snapshot_id.as_deref(),
            Coverage::Complete,
            "2026-12-06T08:00:00Z",
            &items,
        )
        .expect("ingest dedupe playlist");
}

fn populate_history_mirror(db_path: &Path) {
    let mut store = Store::open(db_path).expect("open history store");
    let pl = playlist("history-playlist", "p:history", "History Filter Playlist");
    store.upsert_playlist_meta(&pl).expect("history meta");
    let items = vec![
        track_item(
            "history-a",
            "spotify:track:history-a",
            "History A",
            "History Artist",
            2020,
            None,
            "2020-01-01T00:00:00Z",
        ),
        track_item(
            "history-b",
            "spotify:track:history-b",
            "History B",
            "History Artist",
            2021,
            None,
            "2021-01-01T00:00:00Z",
        ),
        track_item(
            "history-c",
            "spotify:track:history-c",
            "History C",
            "History Artist",
            2022,
            None,
            "2022-01-01T00:00:00Z",
        ),
    ];
    store
        .ingest_playlist_view(
            &pl.id,
            pl.snapshot_id.as_deref(),
            Coverage::Complete,
            "2026-12-06T08:00:00Z",
            &items,
        )
        .expect("ingest history playlist");
}

#[test]
fn monster_5000_split_preserves_occurrence_conservation_and_non_api_items() {
    let db = unique_path("monster", ".sqlite3");
    populate_monster_mirror(&db);
    let db_s = db.to_str().expect("db path");
    let store = Store::open(&db).expect("reopen monster store");
    let monster = store
        .resolve_playlist("p:monster")
        .expect("resolve monster");
    let rows = store
        .load_playlist_occurrences(&monster)
        .expect("load monster rows");
    assert_eq!(rows.len(), 5_000);
    assert_eq!(
        rows.iter()
            .filter(|row| row.kind == ItemKind::Local)
            .count(),
        50
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row.kind == ItemKind::Episode)
            .count(),
        30
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row.kind == ItemKind::Unavailable)
            .count(),
        20
    );

    let cluster_without_seeds = run_from_iter([
        "spoticli",
        "--db",
        db_s,
        "--json",
        "cluster",
        "p:monster",
        "--k",
        "6",
        "--ask-boundary",
        "25",
    ]);
    let cluster_without_seeds = json_output(&cluster_without_seeds, "cluster without seeds");
    assert_eq!(cluster_without_seeds["data"]["input_occurrences"], 5_000);
    assert_eq!(
        cluster_without_seeds["data"]["assigned_occurrences"]
            .as_u64()
            .unwrap()
            + cluster_without_seeds["data"]["held_occurrences"]
                .as_u64()
                .unwrap(),
        5_000
    );
    assert!(
        cluster_without_seeds["data"]["boundary_prompts"]
            .as_array()
            .is_some_and(|prompts| prompts.len() <= 25)
    );

    let cluster_with_seeds = run_from_iter([
        "spoticli",
        "--db",
        db_s,
        "--json",
        "cluster",
        "p:monster",
        "--seeds",
        "p:seed-jazz,p:seed-club",
        "--ask-boundary",
        "25",
    ]);
    let cluster_with_seeds = json_output(&cluster_with_seeds, "cluster with seeds");
    assert_eq!(cluster_with_seeds["data"]["input_occurrences"], 5_000);
    assert_eq!(
        cluster_with_seeds["data"]["assigned_occurrences"]
            .as_u64()
            .unwrap()
            + cluster_with_seeds["data"]["held_occurrences"]
                .as_u64()
                .unwrap(),
        5_000
    );
    assert!(
        cluster_with_seeds["data"]["boundary_prompts"]
            .as_array()
            .is_some_and(|prompts| prompts.len() <= 25)
    );

    let split = run_from_iter([
        "spoticli",
        "--db",
        db_s,
        "--json",
        "split",
        "p:monster",
        "--seeds",
        "p:seed-jazz,p:seed-club",
    ]);
    let split = json_output(&split, "split monster");
    let accounting = &split["data"]["accounting"];
    assert_eq!(accounting["input_occurrences"], 5_000);
    assert_eq!(
        accounting["assigned_occurrences"].as_u64().unwrap()
            + accounting["held_in_source"].as_u64().unwrap(),
        5_000
    );
    assert_eq!(accounting["local_preserved"], 50);
    assert_eq!(accounting["source_removals"], 0);
    assert_eq!(accounting["orphaned_tracks"], 0);

    let local_uris: Vec<String> = (0..50)
        .map(|index| format!("spotify:local:Vinyl:Rip:Vinyl Rip {index}:{index}:240"))
        .collect();
    let steps = split["data"]["steps"].as_array().expect("split steps");
    for step in steps {
        if step["op"] != "add_items_and_verify" {
            continue;
        }
        for uri in step["uris"].as_array().expect("add step uris") {
            let uri = uri.as_str().expect("URI string");
            assert!(
                !uri.starts_with("spotify:local:") && !uri.starts_with("spotify:episode:"),
                "non-track item leaked into AddItemsAndVerify: {uri}"
            );
            assert!(!local_uris.iter().any(|local| local == uri));
        }
    }
}

#[test]
fn limit_take_boundary_matrix_preserves_saved_membership_on_5000_rows() {
    let db = unique_path("limit_take", ".sqlite3");
    populate_monster_mirror(&db);
    let db_s = db.to_str().expect("db path");
    let limits = [0usize, 1, 5_000, 99_999];
    let takes = [Some(0usize), Some(10), Some(5_000), None];
    let matching_rows = 4_900usize;

    for limit in limits {
        for take in takes {
            let set_name =
                take.map_or_else(|| "s:test".to_owned(), |n| format!("s:matrix_l{limit}_{n}"));
            let mut args = vec![
                "spoticli".to_owned(),
                "--db".to_owned(),
                db_s.to_owned(),
                "--json".to_owned(),
                "select".to_owned(),
                "p:monster".to_owned(),
                "--where".to_owned(),
                "kind:track".to_owned(),
                "--limit".to_owned(),
                limit.to_string(),
                "--save-as".to_owned(),
                set_name.clone(),
            ];
            if let Some(take) = take {
                args.push("--take".to_owned());
                args.push(take.to_string());
            }

            let selection = run_from_iter(args);
            let selection = json_output(&selection, "limit/take selection");
            let expected_selected = take.map_or(matching_rows, |n| n.min(matching_rows));
            let expected_shown = expected_selected.min(limit);
            assert_eq!(
                selection["meta"]["selected"].as_u64().unwrap(),
                expected_selected as u64,
                "limit={limit}, take={take:?}"
            );
            assert_eq!(
                selection["meta"]["shown"].as_u64().unwrap(),
                expected_shown as u64,
                "limit={limit}, take={take:?}"
            );
            assert_eq!(
                selection["data"].as_array().unwrap().len(),
                expected_shown,
                "limit={limit}, take={take:?}"
            );

            let saved = run_from_iter([
                "spoticli", "--db", db_s, "--json", "items", &set_name, "--all",
            ]);
            let saved = json_output(&saved, "saved set readback");
            assert_eq!(
                saved["meta"]["selected"].as_u64().unwrap(),
                expected_selected as u64,
                "saved cardinality for limit={limit}, take={take:?}"
            );
            assert_eq!(
                saved["meta"]["shown"].as_u64().unwrap(),
                expected_selected as u64,
                "saved display cardinality for limit={limit}, take={take:?}"
            );
            assert_eq!(
                saved["data"].as_array().unwrap().len(),
                expected_selected,
                "saved rows for limit={limit}, take={take:?}"
            );
        }
    }
}

#[test]
fn dedupe_matrix_compiles_occurrence_safe_plans_and_protects_local_items() {
    let db = unique_path("dedupe", ".sqlite3");
    populate_dedupe_mirror(&db);
    let db_s = db.to_str().expect("db path");
    let local_one = "spotify:local:David Bowie:Heroes:Heroes Vinyl 1:240";
    let local_two = "spotify:local:David Bowie:Heroes:Heroes Vinyl 2:240";
    let uri_a = "spotify:track:dedupe-a";

    for by in ["uri", "isrc", "fuzzy"] {
        for keep in ["first", "last", "oldest"] {
            let out = run_from_iter([
                "spoticli",
                "--db",
                db_s,
                "--json",
                "dedupe",
                "p:dedupe",
                "--by",
                by,
                "--keep",
                keep,
                "--orphans",
                "allow",
            ]);
            let plan = json_output(&out, "dedupe matrix");
            let accounting = &plan["data"]["accounting"];
            let expected_removals = match by {
                "uri" => 2,
                "isrc" => 1,
                "fuzzy" => 3,
                _ => unreachable!("matrix only contains known dedupe keys"),
            };
            assert_eq!(accounting["input_occurrences"], 10);
            assert_eq!(
                accounting["source_removals"], expected_removals,
                "unexpected removal count for by={by}, keep={keep}: {plan}"
            );

            let steps = plan["data"]["steps"].as_array().expect("dedupe steps");
            let delete_step = steps
                .iter()
                .find(|step| step["op"] == "delete_uri_from_playlist")
                .expect("delete step");
            let deleted_uris = delete_step["uris"].as_array().expect("deleted URI list");
            assert!(deleted_uris.iter().all(|uri| {
                let uri = uri.as_str().expect("deleted URI string");
                uri != local_one && uri != local_two && !uri.starts_with("spotify:local:")
            }));

            if by == "uri" {
                assert_eq!(deleted_uris.len(), 1);
                assert_eq!(deleted_uris[0], uri_a);
                let reinsert = steps
                    .iter()
                    .find(|step| step["op"] == "reinsert_survived_duplicates")
                    .expect("surviving A occurrence must be reinserted");
                let items = reinsert["items"].as_array().expect("reinsert items");
                assert_eq!(items.len(), 1);
                assert_eq!(items[0][1], uri_a);
                let expected_final_position = u64::from(keep != "first");
                assert_eq!(
                    items[0][0].as_u64().unwrap(),
                    expected_final_position,
                    "unexpected surviving A position for keep={keep}"
                );
            } else {
                let expected_unique_uris = if by == "fuzzy" { 2 } else { 1 };
                assert_eq!(deleted_uris.len(), expected_unique_uris);
            }
        }
    }

    let rows = run_from_iter([
        "spoticli", "--db", db_s, "--json", "items", "p:dedupe", "--all",
    ]);
    let rows = json_output(&rows, "dedupe source rows");
    let rows = rows["data"].as_array().expect("dedupe source rows");
    assert_eq!(rows[0]["added_at"], "2022-01-01T00:00:00Z");
    assert_eq!(rows[2]["added_at"], "2018-01-01T00:00:00Z");
    assert_eq!(rows[3]["added_at"], "2024-01-01T00:00:00Z");
    assert_eq!(rows[8]["kind"], "local");
    assert_eq!(rows[9]["kind"], "local");
}

#[test]
fn history_import_filters_play_statistics_and_exports_valid_toon_archive() {
    let db = unique_path("history", ".sqlite3");
    populate_history_mirror(&db);
    let db_s = db.to_str().expect("db path");
    let history_zero = unique_path("history_zero", ".json");
    let history_one = unique_path("history_one", ".json");
    let export_dir = unique_path("history_export", "");

    let file_zero = json!([
        {
            "ts": "2025-01-01T00:00:00Z",
            "spotify_track_uri": "spotify:track:history-a",
            "ms_played": 240_000,
            "reason_end": "trackdone"
        },
        {
            "ts": "2025-01-02T00:00:00Z",
            "spotify_track_uri": "spotify:track:history-a",
            "ms_played": 240_000,
            "reason_end": "trackdone"
        },
        {
            "ts": "2025-01-03T00:00:00Z",
            "spotify_track_uri": "spotify:track:history-a",
            "ms_played": 5_000,
            "reason_end": "fwdbtn"
        },
        {
            "ts": "2025-01-04T00:00:00Z",
            "spotify_track_uri": null,
            "ms_played": 240_000,
            "reason_end": "trackdone"
        }
    ]);
    let file_one = json!([
        {
            "ts": "2025-02-01T00:00:00Z",
            "spotify_track_uri": "spotify:track:history-b",
            "ms_played": 240_000,
            "reason_end": "trackdone"
        },
        {
            "ts": "2025-02-02T00:00:00Z",
            "spotify_track_uri": "spotify:track:history-b",
            "ms_played": 240_000,
            "reason_end": "trackdone"
        },
        {
            "ts": "2025-02-03T00:00:00Z",
            "spotify_track_uri": "spotify:track:history-b",
            "ms_played": 5_000,
            "reason_end": "fwdbtn"
        },
        {
            "ts": "2025-02-04T00:00:00Z",
            "spotify_track_uri": "spotify:track:history-b",
            "ms_played": 5_000,
            "reason_end": "trackdone"
        },
        {
            "ts": "2025-02-05T00:00:00Z",
            "spotify_track_uri": "spotify:episode:podcast-entry",
            "ms_played": 240_000,
            "reason_end": "trackdone"
        },
        {
            "ts": "2025-02-06T00:00:00Z",
            "spotify_track_uri": null,
            "ms_played": 5_000,
            "reason_end": "fwdbtn"
        }
    ]);
    fs::write(
        &history_zero,
        serde_json::to_vec(&file_zero).expect("history zero JSON"),
    )
    .expect("write history zero");
    fs::write(
        &history_one,
        serde_json::to_vec(&file_one).expect("history one JSON"),
    )
    .expect("write history one");

    let imported = run_from_iter([
        "spoticli",
        "--db",
        db_s,
        "--json",
        "history",
        "import",
        history_zero.to_str().expect("history zero path"),
        history_one.to_str().expect("history one path"),
    ]);
    let imported = json_output(&imported, "history import");
    assert_eq!(imported["data"]["files_processed"], 2);
    assert_eq!(imported["data"]["track_stats_applied"], 2);

    let selected = run_from_iter([
        "spoticli",
        "--db",
        db_s,
        "--json",
        "select",
        "p:history",
        "--where",
        "plays:>=2 skip_rate:<0.5",
        "--limit",
        "99999",
    ]);
    let selected = json_output(&selected, "history filter");
    assert_eq!(selected["meta"]["selected"], 1);
    assert_eq!(selected["meta"]["shown"], 1);
    assert_eq!(selected["data"][0]["uri"], "spotify:track:history-a");
    assert_eq!(selected["data"][0]["plays"], 2);
    let skip_rate = selected["data"][0]["skip_rate"].as_f64().unwrap();
    assert!((skip_rate - (1.0 / 3.0)).abs() < 1e-9);

    let exported = run_from_iter([
        "spoticli",
        "--db",
        db_s,
        "--json",
        "export",
        "--dir",
        export_dir.to_str().expect("export directory path"),
    ]);
    let exported = json_output(&exported, "history export");
    assert_eq!(exported["data"]["playlists_exported"], 1);
    let archive = export_dir.join("history-playlist.toon");
    assert!(
        archive.is_file(),
        "expected archive at {}",
        archive.display()
    );
    let archive_text = fs::read_to_string(&archive).expect("read TOON archive");
    assert!(!archive_text.trim().is_empty());
    assert!(archive_text.contains("playlist"));
    assert!(archive_text.contains("items"));
    assert!(archive_text.ends_with('\n'));
}
