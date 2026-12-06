use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use spoticli_core::{ErrorCode, ItemKind, OccurrenceRow};
use spoticli_graph::{
    DedupeBy, KeepOccurrence, apply_cluster_overrides, apply_range_move, boundary_candidates,
    cluster_occurrences, compute_lis_range_moves, plan_dedupe_removals, sequence_energy_arc,
};

#[allow(clippy::too_many_arguments)]
fn make_row(
    pos: usize,
    kind: ItemKind,
    uri: Option<&str>,
    artist: &str,
    title: &str,
    added_at: Option<&str>,
    bpm: Option<f64>,
    energy: Option<f64>,
    valence: Option<f64>,
    tags: &[&str],
) -> OccurrenceRow {
    OccurrenceRow {
        occ: format!("v1/{pos}"),
        pos,
        kind,
        r#ref: uri.map(|u| format!("t:{u}")),
        uri: uri.map(str::to_owned),
        artist: artist.to_owned(),
        title: title.to_owned(),
        album: "Synthetic Album".to_owned(),
        year: Some(2020),
        added_at: added_at.map(str::to_owned),
        bpm,
        energy,
        valence,
        tags: tags.iter().map(|&t| t.to_owned()).collect(),
        plays: 10,
        skip_rate: Some(0.1),
        playable: Some(kind == ItemKind::Track),
        playlist_count: 1,
        liked: false,
    }
}

#[test]
fn potpourri_5000_cluster_and_active_learning_overrides_preserve_conservation() {
    let archetypes: &[(&str, &str, f64, f64, f64)] = &[
        ("jazz", "acoustic", 92.0, 0.35, 0.55),
        ("techno", "club", 132.0, 0.90, 0.45),
        ("indie", "guitar", 114.0, 0.65, 0.72),
        ("ambient", "drone", 70.0, 0.15, 0.30),
        ("hiphop", "boombap", 96.0, 0.70, 0.60),
    ];

    let mut rows = Vec::with_capacity(5000);
    for pos in 0..5000usize {
        if pos < 20 {
            rows.push(make_row(
                pos,
                ItemKind::Local,
                Some(&format!("spotify:local:artist:album:track{pos}:180")),
                "Local Band",
                &format!("Local Rip {pos}"),
                Some("2022-01-01T00:00:00Z"),
                Some(120.0),
                Some(0.5),
                Some(0.5),
                &["jazz"],
            ));
        } else if pos < 40 {
            rows.push(make_row(
                pos,
                ItemKind::Unavailable,
                None,
                "Ghost Artist",
                &format!("Removed Track {pos}"),
                Some("2021-01-01T00:00:00Z"),
                None,
                None,
                None,
                &[],
            ));
        } else if pos < 90 {
            // Untagged & featureless tracks -> held in group 0.
            rows.push(make_row(
                pos,
                ItemKind::Track,
                Some(&format!("spotify:track:held{pos}")),
                "Mystery Artist",
                &format!("Unclassified {pos}"),
                Some("2023-01-01T00:00:00Z"),
                None,
                None,
                None,
                &[],
            ));
        } else if pos < 190 {
            // Borderline tracks sitting midway between jazz (0) and hiphop (4).
            rows.push(make_row(
                pos,
                ItemKind::Track,
                Some(&format!("spotify:track:border{pos}")),
                "Crossover Collective",
                &format!("Jazz Hop Bridge {pos}"),
                Some("2023-06-01T00:00:00Z"),
                Some(94.0),
                Some(0.52),
                Some(0.58),
                &["jazz", "hiphop"],
            ));
        } else {
            let (t1, t2, base_bpm, base_e, base_v) = archetypes[pos % archetypes.len()];
            let jitter = ((pos % 7) as f64 - 3.0) * 1.5;
            rows.push(make_row(
                pos,
                ItemKind::Track,
                Some(&format!("spotify:track:tr{pos}")),
                &format!("Artist {}", pos % 120),
                &format!("Track {pos}"),
                Some("2024-01-01T00:00:00Z"),
                Some(base_bpm + jitter),
                Some((base_e + jitter * 0.01).clamp(0.05, 0.99)),
                Some((base_v + jitter * 0.01).clamp(0.05, 0.99)),
                &[t1, t2],
            ));
        }
    }

    assert_eq!(rows.len(), 5000);

    let started = Instant::now();
    let mut run = cluster_occurrences(42, "p:mega5k", &rows, Some(5), &[]);
    let cluster_elapsed = started.elapsed();

    assert!(
        cluster_elapsed < Duration::from_secs(2),
        "5,000-item clustering took too long: {cluster_elapsed:?}"
    );
    assert_eq!(run.input_occurrences, 5000);
    assert_eq!(
        run.assigned_occurrences + run.held_occurrences,
        5000,
        "conservation invariant broken after cluster_occurrences"
    );
    assert_eq!(
        run.clusters.iter().map(|c| c.count).sum::<usize>(),
        run.assigned_occurrences
    );
    assert!(run.clusters.len() >= 4, "expected distinct genre clusters");

    // Local and Unavailable items must stay held in group 0.
    for pos in 0..40 {
        let occ = format!("v1/{pos}");
        assert_eq!(run.assignments.get(&occ).copied(), Some(0));
    }

    // Active-learning boundary extraction.
    let candidates = boundary_candidates(&run, &rows, 30);
    assert_ne!(candidates.len(), 0);
    assert!(candidates.len() <= 30);
    for cand in &candidates {
        let pos: usize = cand
            .occ
            .strip_prefix("v1/")
            .and_then(|s| s.parse().ok())
            .expect("valid occ format");
        assert_eq!(rows[pos].kind, ItemKind::Track);
        assert!(cand.margin.is_finite());
    }

    // Atomic validation checks: unknown occ, Local -> non-zero, Unavailable -> non-zero must fail cleanly.
    let snapshot_assigned = run.assigned_occurrences;
    let snapshot_held = run.held_occurrences;

    let err_missing = apply_cluster_overrides(
        &mut run,
        &rows,
        &[("v1/999999".to_owned(), 1)],
        &BTreeMap::new(),
    )
    .expect_err("missing occ must error");
    assert_eq!(err_missing.code, ErrorCode::ENotFound);

    let err_local =
        apply_cluster_overrides(&mut run, &rows, &[("v1/0".to_owned(), 1)], &BTreeMap::new())
            .expect_err("assigning local item to non-zero group must error");
    assert_eq!(err_local.code, ErrorCode::ELocalUnrepresentable);

    let err_unavail = apply_cluster_overrides(
        &mut run,
        &rows,
        &[("v1/25".to_owned(), 2)],
        &BTreeMap::new(),
    )
    .expect_err("assigning unavailable item to non-zero group must error");
    assert_eq!(err_unavail.code, ErrorCode::EBadArg);

    assert_eq!(run.assigned_occurrences, snapshot_assigned);
    assert_eq!(run.held_occurrences, snapshot_held);

    // Apply real overrides: promote held tracks, reassign boundary candidates, create group 9,
    // and explicitly keep Local item at group 0.
    let mut overrides: Vec<(String, usize)> = Vec::new();
    for (idx, cand) in candidates.iter().enumerate() {
        let target = match idx % 4 {
            0 => 1,
            1 => 2,
            2 => 9,
            _ => 0,
        };
        overrides.push((cand.occ.clone(), target));
    }
    overrides.push(("v1/45".to_owned(), 9)); // promote held track into new group 9
    overrides.push(("v1/0".to_owned(), 0)); // explicit group 0 for Local is valid

    let mut label_overrides = BTreeMap::new();
    label_overrides.insert(1, "Late Night Jazz".to_owned());
    label_overrides.insert(9, "Curated Crossover".to_owned());

    let override_started = Instant::now();
    apply_cluster_overrides(&mut run, &rows, &overrides, &label_overrides)
        .expect("valid overrides must succeed");
    let override_elapsed = override_started.elapsed();

    assert!(
        override_elapsed < Duration::from_secs(2),
        "5,000-item apply_cluster_overrides took too long: {override_elapsed:?}"
    );
    assert_eq!(run.input_occurrences, 5000);
    assert_eq!(
        run.assigned_occurrences + run.held_occurrences,
        5000,
        "conservation invariant broken after apply_cluster_overrides"
    );
    assert_eq!(
        run.clusters.iter().map(|c| c.count).sum::<usize>(),
        run.assigned_occurrences
    );

    let group1 = run
        .clusters
        .iter()
        .find(|c| c.group == 1)
        .expect("group 1 card exists");
    assert_eq!(group1.label_hint, "Late Night Jazz");
    assert_eq!(group1.handle, "c:42.1");

    let group9 = run
        .clusters
        .iter()
        .find(|c| c.group == 9)
        .expect("new group 9 card created");
    assert_eq!(group9.label_hint, "Curated Crossover");
    assert_eq!(group9.handle, "c:42.9");
    assert_eq!(run.assignments.get("v1/45").copied(), Some(9));

    // Overridden items are resolved and no longer appear in boundary_occurrences.
    for cand in &candidates {
        assert!(!run.boundary_occurrences.contains(&cand.occ));
    }
    // Local & Unavailable items remain strictly held in group 0.
    for pos in 0..40 {
        assert_eq!(run.assignments.get(&format!("v1/{pos}")).copied(), Some(0));
    }
}

#[test]
fn boundary_candidates_backfills_held_tracks_and_excludes_local_and_unavailable() {
    let rows = vec![
        make_row(
            0,
            ItemKind::Track,
            Some("spotify:track:j1"),
            "Miles",
            "Blue",
            None,
            Some(90.0),
            Some(0.3),
            Some(0.5),
            &["jazz"],
        ),
        make_row(
            1,
            ItemKind::Track,
            Some("spotify:track:j2"),
            "Coltrane",
            "Naima",
            None,
            Some(92.0),
            Some(0.32),
            Some(0.48),
            &["jazz"],
        ),
        make_row(
            2,
            ItemKind::Track,
            Some("spotify:track:t1"),
            "Klock",
            "Subzero",
            None,
            Some(132.0),
            Some(0.92),
            Some(0.40),
            &["techno"],
        ),
        make_row(
            3,
            ItemKind::Track,
            Some("spotify:track:t2"),
            "Dettmann",
            "Core",
            None,
            Some(134.0),
            Some(0.90),
            Some(0.42),
            &["techno"],
        ),
        // Borderline between jazz & techno.
        make_row(
            4,
            ItemKind::Track,
            Some("spotify:track:mid"),
            "Hybrid",
            "Between Worlds",
            None,
            Some(112.0),
            Some(0.61),
            Some(0.45),
            &["jazz", "techno"],
        ),
        // Held track (no tags or audio features).
        make_row(
            5,
            ItemKind::Track,
            Some("spotify:track:held1"),
            "Unknown",
            "Held One",
            None,
            None,
            None,
            None,
            &[],
        ),
        // Held track #2.
        make_row(
            6,
            ItemKind::Track,
            Some("spotify:track:held2"),
            "Unknown",
            "Held Two",
            None,
            None,
            None,
            None,
            &[],
        ),
        // Local and Unavailable must never appear as boundary candidates.
        make_row(
            7,
            ItemKind::Local,
            Some("spotify:local:a:b:c:100"),
            "Local",
            "Vinyl",
            None,
            None,
            None,
            None,
            &[],
        ),
        make_row(
            8,
            ItemKind::Unavailable,
            None,
            "Gone",
            "Unavailable",
            None,
            None,
            None,
            None,
            &[],
        ),
    ];

    let run = cluster_occurrences(1, "p:small", &rows, Some(2), &[]);
    assert_eq!(boundary_candidates(&run, &rows, 0).len(), 0);

    let cands = boundary_candidates(&run, &rows, 10);
    let occs: Vec<&str> = cands.iter().map(|c| c.occ.as_str()).collect();

    assert!(occs.contains(&"v1/4"), "borderline track must be included");
    assert!(occs.contains(&"v1/5"), "held track 1 must backfill");
    assert!(occs.contains(&"v1/6"), "held track 2 must backfill");
    assert!(!occs.contains(&"v1/7"), "Local must never be returned");
    assert!(
        !occs.contains(&"v1/8"),
        "Unavailable must never be returned"
    );
    // Boundary item comes before held backfill items.
    assert_eq!(cands[0].occ, "v1/4");
}

#[test]
fn dedupe_uri_isrc_and_fuzzy_respect_keep_policies_and_protect_local() {
    // 1. DedupeBy::Uri across First, Last, OldestAdded + Local/Unavailable protection.
    let uri_rows = vec![
        make_row(
            0,
            ItemKind::Track,
            Some("spotify:track:alpha"),
            "Daft Punk",
            "Aerodynamic",
            Some("2024-05-01T00:00:00Z"),
            Some(123.0),
            Some(0.8),
            Some(0.6),
            &["house"],
        ),
        make_row(
            1,
            ItemKind::Local,
            Some("spotify:track:alpha"),
            "Daft Punk",
            "Aerodynamic",
            Some("2018-01-01T00:00:00Z"),
            None,
            None,
            None,
            &[],
        ),
        make_row(
            2,
            ItemKind::Track,
            Some("spotify:track:alpha"),
            "Daft Punk",
            "Aerodynamic",
            Some("2019-03-15T00:00:00Z"),
            Some(123.0),
            Some(0.8),
            Some(0.6),
            &["house"],
        ),
        make_row(
            3,
            ItemKind::Unavailable,
            Some("spotify:track:alpha"),
            "Daft Punk",
            "Aerodynamic",
            Some("2017-01-01T00:00:00Z"),
            None,
            None,
            None,
            &[],
        ),
        make_row(
            4,
            ItemKind::Track,
            Some("spotify:track:beta"),
            "Justice",
            "D.A.N.C.E.",
            Some("2023-01-01T00:00:00Z"),
            Some(113.0),
            Some(0.85),
            Some(0.8),
            &["electro"],
        ),
        make_row(
            5,
            ItemKind::Track,
            Some("spotify:track:alpha"),
            "Daft Punk",
            "Aerodynamic",
            Some("2021-07-01T00:00:00Z"),
            Some(123.0),
            Some(0.8),
            Some(0.6),
            &["house"],
        ),
        make_row(
            6,
            ItemKind::Track,
            Some("spotify:track:beta"),
            "Justice",
            "D.A.N.C.E.",
            Some("2020-02-01T00:00:00Z"),
            Some(113.0),
            Some(0.85),
            Some(0.8),
            &["electro"],
        ),
    ];

    let empty_isrc = BTreeMap::new();
    assert_eq!(
        plan_dedupe_removals(&uri_rows, &empty_isrc, DedupeBy::Uri, KeepOccurrence::First),
        vec!["v1/2", "v1/5", "v1/6"]
    );
    assert_eq!(
        plan_dedupe_removals(&uri_rows, &empty_isrc, DedupeBy::Uri, KeepOccurrence::Last),
        vec!["v1/0", "v1/2", "v1/4"]
    );
    assert_eq!(
        plan_dedupe_removals(
            &uri_rows,
            &empty_isrc,
            DedupeBy::Uri,
            KeepOccurrence::OldestAdded
        ),
        vec!["v1/0", "v1/4", "v1/5"]
    );

    // 2. DedupeBy::Isrc across distinct URIs sharing normalized ISRC + Local protection.
    let isrc_rows = vec![
        make_row(
            0,
            ItemKind::Track,
            Some("spotify:track:orig"),
            "Fleetwood Mac",
            "Dreams",
            Some("2023-01-01T00:00:00Z"),
            Some(120.0),
            Some(0.5),
            Some(0.7),
            &["rock"],
        ),
        make_row(
            1,
            ItemKind::Track,
            Some("spotify:track:deluxe"),
            "Fleetwood Mac",
            "Dreams - 2004 Remaster",
            Some("2019-06-01T00:00:00Z"),
            Some(120.0),
            Some(0.5),
            Some(0.7),
            &["rock"],
        ),
        make_row(
            2,
            ItemKind::Local,
            Some("spotify:track:local_isrc"),
            "Fleetwood Mac",
            "Dreams",
            Some("2015-01-01T00:00:00Z"),
            None,
            None,
            None,
            &[],
        ),
        make_row(
            3,
            ItemKind::Track,
            Some("spotify:track:comp"),
            "Fleetwood Mac",
            "Dreams",
            Some("2021-01-01T00:00:00Z"),
            Some(120.0),
            Some(0.5),
            Some(0.7),
            &["rock"],
        ),
        make_row(
            4,
            ItemKind::Track,
            Some("spotify:track:no_isrc"),
            "Fleetwood Mac",
            "The Chain",
            Some("2020-01-01T00:00:00Z"),
            Some(151.0),
            Some(0.7),
            Some(0.6),
            &["rock"],
        ),
    ];
    let mut isrc_by_uri = BTreeMap::new();
    isrc_by_uri.insert("spotify:track:orig".to_owned(), "USWB10100123".to_owned());
    isrc_by_uri.insert(
        "spotify:track:deluxe".to_owned(),
        "us-wb1-01-00123".to_owned(),
    );
    isrc_by_uri.insert(
        "spotify:track:local_isrc".to_owned(),
        "USWB10100123".to_owned(),
    );
    isrc_by_uri.insert("spotify:track:comp".to_owned(), "USWB10100123".to_owned());

    assert_eq!(
        plan_dedupe_removals(
            &isrc_rows,
            &isrc_by_uri,
            DedupeBy::Isrc,
            KeepOccurrence::First
        ),
        vec!["v1/1", "v1/3"]
    );
    assert_eq!(
        plan_dedupe_removals(
            &isrc_rows,
            &isrc_by_uri,
            DedupeBy::Isrc,
            KeepOccurrence::Last
        ),
        vec!["v1/0", "v1/1"]
    );
    assert_eq!(
        plan_dedupe_removals(
            &isrc_rows,
            &isrc_by_uri,
            DedupeBy::Isrc,
            KeepOccurrence::OldestAdded
        ),
        vec!["v1/0", "v1/3"]
    );

    // 3. DedupeBy::FuzzySignature: remaster & radio-edit stripping, preserving distinct editions & Local.
    let fuzzy_rows = vec![
        make_row(
            0,
            ItemKind::Track,
            Some("spotify:track:f0"),
            "The Midnight",
            "Song - 2019 Remaster",
            Some("2023-05-01T00:00:00Z"),
            Some(118.0),
            Some(0.7),
            Some(0.6),
            &["synthwave"],
        ),
        make_row(
            1,
            ItemKind::Local,
            Some("spotify:local:the_midnight:album:song:200"),
            "The Midnight",
            "Song",
            Some("2017-01-01T00:00:00Z"),
            None,
            None,
            None,
            &[],
        ),
        make_row(
            2,
            ItemKind::Track,
            Some("spotify:track:f2"),
            "the midnight",
            "Song",
            Some("2020-01-01T00:00:00Z"),
            Some(118.0),
            Some(0.7),
            Some(0.6),
            &["synthwave"],
        ),
        make_row(
            3,
            ItemKind::Track,
            Some("spotify:track:f3"),
            "THE MIDNIGHT",
            "Song (Remaster 2021)",
            Some("2022-01-01T00:00:00Z"),
            Some(118.0),
            Some(0.7),
            Some(0.6),
            &["synthwave"],
        ),
        make_row(
            4,
            ItemKind::Track,
            Some("spotify:track:f4"),
            "The Midnight",
            "Song - Radio Edit",
            Some("2024-01-01T00:00:00Z"),
            Some(118.0),
            Some(0.7),
            Some(0.6),
            &["synthwave"],
        ),
        make_row(
            5,
            ItemKind::Track,
            Some("spotify:track:f5"),
            "The Midnight",
            "Song Remastered",
            Some("2021-01-01T00:00:00Z"),
            Some(118.0),
            Some(0.7),
            Some(0.6),
            &["synthwave"],
        ),
        // Distinct editions must NOT be merged with base "Song".
        make_row(
            6,
            ItemKind::Track,
            Some("spotify:track:f6"),
            "The Midnight",
            "Song (Live)",
            Some("2022-06-01T00:00:00Z"),
            Some(118.0),
            Some(0.8),
            Some(0.7),
            &["synthwave"],
        ),
        make_row(
            7,
            ItemKind::Track,
            Some("spotify:track:f7"),
            "The Midnight",
            "Song (Club Remix)",
            Some("2022-08-01T00:00:00Z"),
            Some(126.0),
            Some(0.9),
            Some(0.7),
            &["synthwave"],
        ),
    ];

    assert_eq!(
        plan_dedupe_removals(
            &fuzzy_rows,
            &empty_isrc,
            DedupeBy::FuzzySignature,
            KeepOccurrence::First
        ),
        vec!["v1/2", "v1/3", "v1/4", "v1/5"]
    );
    assert_eq!(
        plan_dedupe_removals(
            &fuzzy_rows,
            &empty_isrc,
            DedupeBy::FuzzySignature,
            KeepOccurrence::Last
        ),
        vec!["v1/0", "v1/2", "v1/3", "v1/4"]
    );
    assert_eq!(
        plan_dedupe_removals(
            &fuzzy_rows,
            &empty_isrc,
            DedupeBy::FuzzySignature,
            KeepOccurrence::OldestAdded
        ),
        vec!["v1/0", "v1/3", "v1/4", "v1/5"]
    );
}

#[test]
fn sequence_energy_arc_orders_dj_curve_and_roundtrips_with_lis() {
    type ArcSpec = (ItemKind, Option<f64>, Option<f64>, Option<f64>);

    // Shuffled 20 active tracks across low -> peak energy/BPM + 3 Local/Unavailable scattered inside.
    let specs: &[ArcSpec] = &[
        (ItemKind::Local, None, None, None), // v1/0 (tail #1)
        (ItemKind::Track, Some(134.0), Some(0.95), Some(0.70)), // v1/1 peak
        (ItemKind::Track, Some(78.0), Some(0.12), Some(0.30)), // v1/2 low
        (ItemKind::Track, Some(122.0), Some(0.72), Some(0.60)), // v1/3 peak
        (ItemKind::Track, Some(98.0), Some(0.36), Some(0.50)), // v1/4 low
        (ItemKind::Unavailable, None, None, None), // v1/5 (tail #2)
        (ItemKind::Track, Some(130.0), Some(0.88), Some(0.65)), // v1/6 peak
        (ItemKind::Track, Some(84.0), Some(0.20), Some(0.35)), // v1/7 low
        (ItemKind::Track, Some(126.0), Some(0.84), Some(0.75)), // v1/8 peak
        (ItemKind::Track, Some(106.0), Some(0.45), Some(0.55)), // v1/9 low
        (ItemKind::Track, Some(124.0), Some(0.78), Some(0.62)), // v1/10 peak
        (ItemKind::Local, Some(150.0), Some(0.99), Some(0.90)), // v1/11 (tail #3)
        (ItemKind::Track, Some(90.0), Some(0.28), Some(0.40)), // v1/12 low
        (ItemKind::Track, Some(128.0), Some(0.90), Some(0.68)), // v1/13 peak
        (ItemKind::Track, Some(112.0), Some(0.52), Some(0.58)), // v1/14 low
        (ItemKind::Track, Some(132.0), Some(0.92), Some(0.72)), // v1/15 peak
        (ItemKind::Track, Some(80.0), Some(0.16), Some(0.32)), // v1/16 low
        (ItemKind::Track, Some(120.0), Some(0.68), Some(0.60)), // v1/17 peak
        (ItemKind::Track, Some(102.0), Some(0.40), Some(0.52)), // v1/18 low
        (ItemKind::Track, Some(125.0), Some(0.81), Some(0.64)), // v1/19 peak
        (ItemKind::Track, Some(94.0), Some(0.32), Some(0.45)), // v1/20 low
        (ItemKind::Track, Some(129.0), Some(0.86), Some(0.66)), // v1/21 peak
        (ItemKind::Track, Some(108.0), Some(0.48), Some(0.54)), // v1/22 low
    ];

    let rows: Vec<OccurrenceRow> = specs
        .iter()
        .enumerate()
        .map(|(pos, &(kind, bpm, energy, valence))| {
            let uri = (kind == ItemKind::Track).then(|| format!("spotify:track:arc{pos}"));
            make_row(
                pos,
                kind,
                uri.as_deref(),
                "DJ",
                &format!("Cut {pos}"),
                None,
                bpm,
                energy,
                valence,
                &["house"],
            )
        })
        .collect();

    let original: Vec<String> = rows.iter().map(|r| r.occ.clone()).collect();
    let arc = sequence_energy_arc(&rows);

    // 1. Exact permutation check.
    assert_eq!(arc.len(), original.len());
    let mut orig_sorted = original.clone();
    let mut arc_sorted = arc.clone();
    orig_sorted.sort();
    arc_sorted.sort();
    assert_eq!(orig_sorted, arc_sorted);

    // 2. Local and Unavailable items stay stably at the tail in original relative order.
    assert_eq!(&arc[20..], &["v1/0", "v1/5", "v1/11"]);

    // 3. Check warmup (~5) -> peak (~10) -> cooldown (~5) energy curve and smooth peak BPM.
    let by_occ: HashMap<&str, &OccurrenceRow> = rows.iter().map(|r| (r.occ.as_str(), r)).collect();
    let warmup_energies: Vec<f64> = arc[..5]
        .iter()
        .map(|occ| by_occ[occ.as_str()].energy.expect("warmup energy"))
        .collect();
    let peak_energies: Vec<f64> = arc[5..15]
        .iter()
        .map(|occ| by_occ[occ.as_str()].energy.expect("peak energy"))
        .collect();
    let peak_bpms: Vec<f64> = arc[5..15]
        .iter()
        .map(|occ| by_occ[occ.as_str()].bpm.expect("peak bpm"))
        .collect();
    let cooldown_energies: Vec<f64> = arc[15..20]
        .iter()
        .map(|occ| by_occ[occ.as_str()].energy.expect("cooldown energy"))
        .collect();

    assert!(
        warmup_energies.windows(2).all(|w| w[0] <= w[1]),
        "warmup should ascend: {warmup_energies:?}"
    );
    assert!(
        cooldown_energies.windows(2).all(|w| w[0] >= w[1]),
        "cooldown should descend: {cooldown_energies:?}"
    );

    let mean = |vals: &[f64]| vals.iter().sum::<f64>() / vals.len() as f64;
    assert!(
        mean(&peak_energies) > mean(&warmup_energies)
            && mean(&peak_energies) > mean(&cooldown_energies),
        "peak mean energy must exceed warmup and cooldown"
    );

    let max_peak_bpm_jump = peak_bpms
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0_f64, f64::max);
    assert!(
        max_peak_bpm_jump <= 4.0,
        "expected smooth BPM progression in peak, got max jump {max_peak_bpm_jump} across {peak_bpms:?}"
    );

    // 4. LIS round-trip: replaying compute_lis_range_moves transforms original into arc identically.
    let moves = compute_lis_range_moves(&original, &arc)
        .expect("arc order must be a valid permutation for LIS");
    let mut replayed = original;
    for mv in moves {
        apply_range_move(
            &mut replayed,
            mv.range_start,
            mv.insert_before,
            mv.range_length,
        );
    }
    assert_eq!(replayed, arc);
}

#[test]
fn sequence_energy_arc_handles_small_missing_and_nan_inputs_cleanly() {
    assert_eq!(sequence_energy_arc(&[]).len(), 0);

    let edge_rows = vec![
        make_row(
            0,
            ItemKind::Local,
            Some("spotify:local:a:b:c:10"),
            "L",
            "Local",
            None,
            Some(f64::NAN),
            Some(f64::INFINITY),
            None,
            &[],
        ),
        make_row(
            1,
            ItemKind::Track,
            Some("spotify:track:x1"),
            "A",
            "Missing Features",
            None,
            None,
            None,
            None,
            &[],
        ),
        make_row(
            2,
            ItemKind::Track,
            Some("spotify:track:x2"),
            "B",
            "High Energy",
            None,
            Some(130.0),
            Some(0.9),
            Some(0.8),
            &[],
        ),
        make_row(
            3,
            ItemKind::Track,
            Some("spotify:track:x3"),
            "C",
            "Low Energy",
            None,
            Some(75.0),
            Some(0.1),
            Some(0.2),
            &[],
        ),
    ];

    let original: Vec<String> = edge_rows.iter().map(|r| r.occ.clone()).collect();
    let arc = sequence_energy_arc(&edge_rows);
    assert_eq!(arc, vec!["v1/3", "v1/2", "v1/1", "v1/0"]);

    let moves = compute_lis_range_moves(&original, &arc).expect("exact permutation");
    let mut replayed = original;
    for mv in moves {
        apply_range_move(
            &mut replayed,
            mv.range_start,
            mv.insert_before,
            mv.range_length,
        );
    }
    assert_eq!(replayed, arc);
}
