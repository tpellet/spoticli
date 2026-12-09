use std::collections::{BTreeMap, HashMap, HashSet};
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use spoticli_api::{LIBRARY_URIS_BATCH_LIMIT, PLAYLIST_ITEMS_WRITE_LIMIT};
use spoticli_core::{
    Coverage, ErrorCode, ItemKind, OccurrenceRow, PlaylistRecord, Result, SpotiError,
};
use spoticli_graph::{ClusterCard, ClusterRun, RangeMove, apply_range_move};
use spoticli_tx::{
    OrphanPolicy, PlanStep, RemotePort, RunRecord, RunStatus, StepState, compile_lis_sort_plan,
    compile_remove_occurrences_plan, compile_split_plan, compile_undo_plan, execute_or_resume_plan,
    verify_expected_digest,
};

fn block_on<F: Future>(future: F) -> F::Output {
    let mut fut = pin!(future);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

#[derive(Debug, Clone)]
struct FakePlaylist {
    id: String,
    name: String,
    description: String,
    snapshot_id: String,
    items: Vec<String>,
    followed: bool,
}

#[derive(Debug, Default)]
struct FakeSpotifyServer {
    next_playlist_seq: usize,
    next_snapshot_seq: usize,
    playlists: BTreeMap<String, FakePlaylist>,
    liked: Vec<String>,
    create_calls: usize,
    append_calls: usize,
    unfollow_calls: Vec<String>,
    // One-shot fault injection knobs
    drop_after_create: bool,
    drop_after_update_description: bool,
    drop_after_first_append_mutates: bool,
    drop_after_first_reinsert: bool,
    corrupt_next_append: bool,
}

impl FakeSpotifyServer {
    fn next_snapshot(&mut self) -> String {
        self.next_snapshot_seq += 1;
        format!("snap_{}", self.next_snapshot_seq)
    }

    fn seed_playlist(&mut self, id: &str, name: &str, items: Vec<String>) -> String {
        let snapshot_id = self.next_snapshot();
        self.playlists.insert(
            id.to_owned(),
            FakePlaylist {
                id: id.to_owned(),
                name: name.to_owned(),
                description: String::new(),
                snapshot_id: snapshot_id.clone(),
                items,
                followed: true,
            },
        );
        snapshot_id
    }

    fn simulate_external_edit(&mut self, playlist_id: &str, extra_uri: Option<&str>) -> String {
        let pl = self
            .playlists
            .get_mut(playlist_id)
            .expect("seeded playlist must exist");
        if let Some(uri) = extra_uri {
            pl.items.push(uri.to_owned());
        }
        let next = self.next_snapshot();
        let pl = self
            .playlists
            .get_mut(playlist_id)
            .expect("seeded playlist must exist");
        pl.snapshot_id.clone_from(&next);
        next
    }
}

impl RemotePort for FakeSpotifyServer {
    fn list_owned_playlists(
        &mut self,
    ) -> impl std::future::Future<Output = Result<Vec<(String, String, String)>>> {
        std::future::ready(Ok(self
            .playlists
            .values()
            .filter(|pl| pl.followed)
            .map(|pl| (pl.id.clone(), pl.name.clone(), pl.description.clone()))
            .collect()))
    }

    fn create_private_playlist(
        &mut self,
        name: &str,
        description: &str,
    ) -> impl std::future::Future<Output = Result<String>> {
        let res = (|| {
            self.create_calls += 1;
            self.next_playlist_seq += 1;
            let id = format!("pl_new_{}", self.next_playlist_seq);
            let snapshot_id = self.next_snapshot();
            self.playlists.insert(
                id.clone(),
                FakePlaylist {
                    id: id.clone(),
                    name: name.to_owned(),
                    description: description.to_owned(),
                    snapshot_id,
                    items: Vec::new(),
                    followed: true,
                },
            );
            if self.drop_after_create {
                self.drop_after_create = false;
                return Err(SpotiError::new(
                    ErrorCode::ENetwork,
                    "simulated connection drop after create_private_playlist mutated server state",
                ));
            }
            Ok(id)
        })();
        std::future::ready(res)
    }

    fn update_playlist_description(
        &mut self,
        playlist_id: &str,
        description: &str,
    ) -> impl std::future::Future<Output = Result<()>> {
        let res = (|| {
            let pl = self.playlists.get_mut(playlist_id).ok_or_else(|| {
                SpotiError::new(
                    ErrorCode::ENotFound,
                    format!("playlist `{playlist_id}` not found"),
                )
            })?;
            description.clone_into(&mut pl.description);
            if self.drop_after_update_description {
                self.drop_after_update_description = false;
                return Err(SpotiError::new(
                    ErrorCode::ENetwork,
                    "simulated connection drop after update_playlist_description",
                ));
            }
            Ok(())
        })();
        std::future::ready(res)
    }

    fn fetch_playlist_state(
        &mut self,
        playlist_id: &str,
    ) -> impl std::future::Future<Output = Result<(Option<String>, Vec<String>)>> {
        let res = self
            .playlists
            .get(playlist_id)
            .map(|pl| (Some(pl.snapshot_id.clone()), pl.items.clone()))
            .ok_or_else(|| {
                SpotiError::new(
                    ErrorCode::ENotFound,
                    format!("playlist `{playlist_id}` not found"),
                )
            });
        std::future::ready(res)
    }

    fn append_uris(
        &mut self,
        playlist_id: &str,
        uris: &[String],
    ) -> impl std::future::Future<Output = Result<Option<String>>> {
        let res = (|| {
            if uris.len() > PLAYLIST_ITEMS_WRITE_LIMIT {
                return Err(SpotiError::new(
                    ErrorCode::EBadArg,
                    format!(
                        "append batch size {} exceeds PLAYLIST_ITEMS_WRITE_LIMIT ({PLAYLIST_ITEMS_WRITE_LIMIT})",
                        uris.len()
                    ),
                ));
            }
            self.append_calls += 1;
            let next_snap = self.next_snapshot();
            let pl = self.playlists.get_mut(playlist_id).ok_or_else(|| {
                SpotiError::new(
                    ErrorCode::ENotFound,
                    format!("playlist `{playlist_id}` not found"),
                )
            })?;
            if self.corrupt_next_append && !uris.is_empty() {
                self.corrupt_next_append = false;
                pl.items.extend_from_slice(&uris[..uris.len() - 1]);
            } else {
                pl.items.extend_from_slice(uris);
            }
            pl.snapshot_id.clone_from(&next_snap);

            if self.drop_after_first_append_mutates {
                self.drop_after_first_append_mutates = false;
                return Err(SpotiError::new(
                    ErrorCode::ENetwork,
                    "simulated connection drop after first 100-URI chunk mutated server state",
                ));
            }
            Ok(Some(next_snap))
        })();
        std::future::ready(res)
    }

    fn save_liked(&mut self, uris: &[String]) -> impl std::future::Future<Output = Result<()>> {
        let res = (|| {
            if uris.len() > LIBRARY_URIS_BATCH_LIMIT {
                return Err(SpotiError::new(
                    ErrorCode::EBadArg,
                    format!(
                        "save_liked batch size {} exceeds LIBRARY_URIS_BATCH_LIMIT ({LIBRARY_URIS_BATCH_LIMIT})",
                        uris.len()
                    ),
                ));
            }
            for uri in uris {
                if !self.liked.contains(uri) {
                    self.liked.push(uri.clone());
                }
            }
            Ok(())
        })();
        std::future::ready(res)
    }

    fn delete_uris(
        &mut self,
        playlist_id: &str,
        expected_snapshot: Option<&str>,
        uris: &[String],
    ) -> impl std::future::Future<Output = Result<Option<String>>> {
        let res = (|| {
            if uris.len() > PLAYLIST_ITEMS_WRITE_LIMIT {
                return Err(SpotiError::new(
                    ErrorCode::EBadArg,
                    format!(
                        "delete batch size {} exceeds PLAYLIST_ITEMS_WRITE_LIMIT ({PLAYLIST_ITEMS_WRITE_LIMIT})",
                        uris.len()
                    ),
                ));
            }
            {
                let pl = self.playlists.get(playlist_id).ok_or_else(|| {
                    SpotiError::new(
                        ErrorCode::ENotFound,
                        format!("playlist `{playlist_id}` not found"),
                    )
                })?;
                if let Some(exp) = expected_snapshot
                    && pl.snapshot_id != exp
                {
                    return Err(SpotiError::new(
                        ErrorCode::ESnapshotConflict,
                        format!(
                            "server snapshot mismatch on `{playlist_id}`: expected `{exp}`, live `{}`",
                            pl.snapshot_id
                        ),
                    ));
                }
            }
            let next_snap = self.next_snapshot();
            let to_delete: HashSet<&str> = uris.iter().map(String::as_str).collect();
            let pl = self.playlists.get_mut(playlist_id).expect("checked above");
            pl.items.retain(|u| !to_delete.contains(u.as_str()));
            pl.snapshot_id.clone_from(&next_snap);
            Ok(Some(next_snap))
        })();
        std::future::ready(res)
    }

    fn insert_uri_at(
        &mut self,
        playlist_id: &str,
        pos: usize,
        uri: &str,
    ) -> impl std::future::Future<Output = Result<Option<String>>> {
        let res = (|| {
            let next_snap = self.next_snapshot();
            let pl = self.playlists.get_mut(playlist_id).ok_or_else(|| {
                SpotiError::new(
                    ErrorCode::ENotFound,
                    format!("playlist `{playlist_id}` not found"),
                )
            })?;
            let idx = pos.min(pl.items.len());
            pl.items.insert(idx, uri.to_owned());
            pl.snapshot_id.clone_from(&next_snap);
            if self.drop_after_first_reinsert {
                self.drop_after_first_reinsert = false;
                return Err(SpotiError::new(
                    ErrorCode::ENetwork,
                    "simulated connection drop after first survived-duplicate reinsert",
                ));
            }
            Ok(Some(next_snap))
        })();
        std::future::ready(res)
    }

    fn range_move(
        &mut self,
        playlist_id: &str,
        expected_snapshot: Option<&str>,
        mv: &RangeMove,
    ) -> impl std::future::Future<Output = Result<Option<String>>> {
        let res = (|| {
            {
                let pl = self.playlists.get(playlist_id).ok_or_else(|| {
                    SpotiError::new(
                        ErrorCode::ENotFound,
                        format!("playlist `{playlist_id}` not found"),
                    )
                })?;
                if let Some(exp) = expected_snapshot
                    && pl.snapshot_id != exp
                {
                    return Err(SpotiError::new(
                        ErrorCode::ESnapshotConflict,
                        format!(
                            "server snapshot mismatch on `{playlist_id}`: expected `{exp}`, live `{}`",
                            pl.snapshot_id
                        ),
                    ));
                }
            }
            let next_snap = self.next_snapshot();
            let pl = self.playlists.get_mut(playlist_id).expect("checked above");
            apply_range_move(
                &mut pl.items,
                mv.range_start,
                mv.insert_before,
                mv.range_length,
            );
            pl.snapshot_id.clone_from(&next_snap);
            Ok(Some(next_snap))
        })();
        std::future::ready(res)
    }

    fn unfollow_uri(&mut self, uri: &str) -> impl std::future::Future<Output = Result<()>> {
        let res = (|| {
            self.unfollow_calls.push(uri.to_owned());
            if let Some(pid) = uri.strip_prefix("spotify:playlist:") {
                let pl = self.playlists.get_mut(pid).ok_or_else(|| {
                    SpotiError::new(ErrorCode::ENotFound, format!("playlist `{pid}` not found"))
                })?;
                pl.followed = false;
            }
            Ok(())
        })();
        std::future::ready(res)
    }

    fn follow_uri(&mut self, uri: &str) -> impl std::future::Future<Output = Result<()>> {
        let res = (|| {
            if let Some(pid) = uri.strip_prefix("spotify:playlist:") {
                let pl = self.playlists.get_mut(pid).ok_or_else(|| {
                    SpotiError::new(ErrorCode::ENotFound, format!("playlist `{pid}` not found"))
                })?;
                pl.followed = true;
            }
            Ok(())
        })();
        std::future::ready(res)
    }
}

fn make_track_occ(pos: usize, track_id: &str, liked: bool, playlist_count: usize) -> OccurrenceRow {
    OccurrenceRow {
        occ: format!("v1/{pos}"),
        pos,
        kind: ItemKind::Track,
        r#ref: Some(format!("t:{}", &track_id[..track_id.len().min(5)])),
        uri: Some(format!("spotify:track:{track_id}")),
        artist: format!("Artist {pos}"),
        title: format!("Track {pos}"),
        album: "Album".to_owned(),
        year: Some(2024),
        added_at: Some("2026-01-01T00:00:00Z".to_owned()),
        bpm: Some(120.0),
        energy: Some(0.7),
        valence: Some(0.6),
        tags: vec!["electronic".to_owned()],
        plays: 5,
        skip_rate: Some(0.1),
        playable: Some(true),
        playlist_count,
        liked,
    }
}

fn make_playlist_record(id: &str, name: &str, snapshot_id: Option<String>) -> PlaylistRecord {
    PlaylistRecord {
        id: id.to_owned(),
        short_ref: format!("p:{}", &id[..id.len().min(4)]),
        name: name.to_owned(),
        description: String::new(),
        owner_id: "me".to_owned(),
        owned_by_me: true,
        collaborative: false,
        public: Some(false),
        snapshot_id,
        coverage: Coverage::Complete,
        item_count: None,
        latest_view_id: Some(1),
        last_added_at: None,
    }
}

fn make_single_cluster_split_plan(
    plan_id: &str,
    count: usize,
) -> (spoticli_tx::CompiledPlan, Vec<String>) {
    let mut rows = Vec::with_capacity(count);
    let mut assignments = HashMap::with_capacity(count);
    let mut expected_uris = Vec::with_capacity(count);

    for i in 0..count {
        let tid = format!("trk_{i:04}");
        let row = make_track_occ(i, &tid, true, 1);
        expected_uris.push(row.uri.clone().expect("track uri"));
        assignments.insert(row.occ.clone(), 1);
        rows.push(row);
    }

    let cluster_run = ClusterRun {
        run_id: 1,
        source: "p:src0".to_owned(),
        input_occurrences: count,
        assigned_occurrences: count,
        held_occurrences: 0,
        boundary_occurrences: Vec::new(),
        clusters: vec![ClusterCard {
            group: 1,
            handle: "c:1.1".to_owned(),
            count,
            cohesion: 0.92,
            label_hint: "Night Drive".to_owned(),
            top_tags: vec!["synth".to_owned()],
            top_artists: vec!["Artist 0".to_owned()],
            median_bpm: Some(120.0),
            exemplars: vec!["Artist 0 — Track 0".to_owned()],
        }],
        assignments,
    };

    let plan = compile_split_plan(plan_id, &cluster_run, &rows, "[Split]");
    (plan, expected_uris)
}

#[test]
fn split_run_recovers_after_first_100_uri_chunk_drop_with_exact_230_items() {
    let (plan, expected_uris) = make_single_cluster_split_plan("p_split_230", 230);
    let mut run = RunRecord::new("run_split_230", &plan);
    let mut server = FakeSpotifyServer {
        drop_after_first_append_mutates: true,
        ..FakeSpotifyServer::default()
    };

    // First attempt: creates playlist, lands first 100 URIs on server, then connection drops.
    let err = block_on(execute_or_resume_plan(&mut run, &plan, &mut server))
        .expect_err("first attempt must fail on injected mid-chunk network drop");
    assert_eq!(err.code, ErrorCode::ENetwork);
    assert_eq!(run.status, RunStatus::Partial);
    assert!(matches!(run.step_states[0], StepState::Confirmed { .. }));
    assert!(matches!(
        run.step_states[1],
        StepState::Failed {
            code: ErrorCode::ENetwork,
            ..
        }
    ));
    assert_eq!(server.playlists.len(), 1);
    let created_id = run
        .resolved_refs
        .get("new:g1")
        .expect("new:g1 must be resolved")
        .clone();
    assert_eq!(server.playlists[&created_id].items.len(), 100);

    // Durable ledger round-trip via JSON serialization before resuming.
    let persisted = serde_json::to_string(&run).expect("serialize RunRecord");
    let mut resumed_run: RunRecord =
        serde_json::from_str(&persisted).expect("deserialize RunRecord");

    // Second attempt: reconciles 100-URI prefix, appends remaining 130 (100 + 30), verifies 230.
    block_on(execute_or_resume_plan(&mut resumed_run, &plan, &mut server))
        .expect("resume must complete cleanly");
    assert_eq!(resumed_run.status, RunStatus::Completed);
    assert!(
        resumed_run
            .step_states
            .iter()
            .all(|st| matches!(st, StepState::Confirmed { .. }))
    );

    // Zero duplicate playlists, zero duplicate tracks, exact 230 ordered URIs, marker cleared.
    assert_eq!(server.playlists.len(), 1);
    assert_eq!(server.create_calls, 1);
    assert_eq!(server.append_calls, 3); // 100 (pre-drop) + 100 + 30
    let target = &server.playlists[&created_id];
    assert_eq!(target.description, "");
    assert_eq!(target.items.len(), 230);
    assert_eq!(target.items, expected_uris);
    let unique_items: HashSet<&String> = target.items.iter().collect();
    assert_eq!(unique_items.len(), 230);
}

#[test]
fn split_run_recovers_after_create_drop_and_mid_append_drop_without_duplicates() {
    let (plan, expected_uris) = make_single_cluster_split_plan("p_split_double_fault", 230);
    let mut run = RunRecord::new("run_double_fault", &plan);
    let mut server = FakeSpotifyServer {
        drop_after_create: true,
        ..FakeSpotifyServer::default()
    };

    // Fault 1: connection drops right after create_private_playlist mutates server state.
    let err1 = block_on(execute_or_resume_plan(&mut run, &plan, &mut server))
        .expect_err("attempt 1 must fail after create drop");
    assert_eq!(err1.code, ErrorCode::ENetwork);
    assert_eq!(run.status, RunStatus::Partial);
    assert_eq!(run.resolved_refs.len(), 0);
    assert!(matches!(
        run.step_states[0],
        StepState::Failed {
            code: ErrorCode::ENetwork,
            ..
        }
    ));
    assert_eq!(server.playlists.len(), 1);
    assert_eq!(server.create_calls, 1);

    // Fault 2: on resume, marker reconciliation must reuse the existing playlist without creating
    // a duplicate, clear its marker, then hit a drop after the first 100-URI append chunk.
    server.drop_after_first_append_mutates = true;
    let err2 = block_on(execute_or_resume_plan(&mut run, &plan, &mut server))
        .expect_err("attempt 2 must fail after first 100-URI chunk");
    assert_eq!(err2.code, ErrorCode::ENetwork);
    assert_eq!(run.status, RunStatus::Partial);
    assert!(matches!(run.step_states[0], StepState::Confirmed { .. }));
    assert!(matches!(
        run.step_states[1],
        StepState::Failed {
            code: ErrorCode::ENetwork,
            ..
        }
    ));
    assert_eq!(
        server.playlists.len(),
        1,
        "must NOT create duplicate playlist"
    );
    assert_eq!(
        server.create_calls, 1,
        "create_private_playlist must NOT be called twice"
    );

    // Attempt 3: finishes remaining 130 URIs and confirms exact readback.
    block_on(execute_or_resume_plan(&mut run, &plan, &mut server))
        .expect("attempt 3 must finish cleanly");
    assert_eq!(run.status, RunStatus::Completed);
    let created_id = &run.resolved_refs["new:g1"];
    let pl = &server.playlists[created_id];
    assert_eq!(server.playlists.len(), 1);
    assert_eq!(pl.description, "");
    assert_eq!(pl.items, expected_uris);

    // Idempotent no-op if called again on a completed run.
    let append_calls_before = server.append_calls;
    block_on(execute_or_resume_plan(&mut run, &plan, &mut server))
        .expect("re-running completed plan must be a no-op");
    assert_eq!(server.append_calls, append_calls_before);
    assert_eq!(server.create_calls, 1);
}

#[test]
fn split_run_recovers_after_description_clear_drop_without_duplicate_playlist() {
    let (plan, expected_uris) = make_single_cluster_split_plan("p_desc_drop", 12);
    let mut run = RunRecord::new("run_desc_drop", &plan);
    let mut server = FakeSpotifyServer {
        drop_after_update_description: true,
        ..FakeSpotifyServer::default()
    };

    let err = block_on(execute_or_resume_plan(&mut run, &plan, &mut server))
        .expect_err("drop after description clear must fail");
    assert_eq!(err.code, ErrorCode::ENetwork);
    assert_eq!(run.status, RunStatus::Partial);
    assert!(
        run.resolved_refs.contains_key("new:g1"),
        "resolved_refs must already record playlist_id before clearing marker"
    );

    block_on(execute_or_resume_plan(&mut run, &plan, &mut server))
        .expect("resume must reuse resolved_refs without creating a duplicate");
    assert_eq!(run.status, RunStatus::Completed);
    assert_eq!(server.playlists.len(), 1);
    assert_eq!(server.create_calls, 1);
    let pl_id = &run.resolved_refs["new:g1"];
    assert_eq!(server.playlists[pl_id].items, expected_uris);
}

#[test]
fn add_items_readback_mismatch_returns_verify_failed() {
    let (plan, _) = make_single_cluster_split_plan("p_verify_fail", 15);
    let mut run = RunRecord::new("run_verify_fail", &plan);
    let mut server = FakeSpotifyServer {
        corrupt_next_append: true,
        ..FakeSpotifyServer::default()
    };

    let err = block_on(execute_or_resume_plan(&mut run, &plan, &mut server))
        .expect_err("readback mismatch must trigger EVerifyFailed");
    assert_eq!(err.code, ErrorCode::EVerifyFailed);
    assert_eq!(run.status, RunStatus::Partial);
    assert!(matches!(
        run.step_states[1],
        StepState::Failed {
            code: ErrorCode::EVerifyFailed,
            ..
        }
    ));
}

#[test]
fn concurrent_external_edit_triggers_snapshot_conflict() {
    let mut server = FakeSpotifyServer::default();
    let initial_uris = vec![
        "spotify:track:t_d".to_owned(),
        "spotify:track:t_a".to_owned(),
        "spotify:track:t_c".to_owned(),
        "spotify:track:t_b".to_owned(),
    ];
    let snap = server.seed_playlist("pl_main", "Main", initial_uris.clone());
    let pl_record = make_playlist_record("pl_main", "Main", Some(snap));
    let occs = vec![
        make_track_occ(0, "t_d", true, 2),
        make_track_occ(1, "t_a", true, 2),
        make_track_occ(2, "t_c", true, 2),
        make_track_occ(3, "t_b", true, 2),
    ];

    // Compile both a reorder plan and a removal plan anchored to the initial snapshot.
    let desired_order = vec![
        "v1/1".to_owned(),
        "v1/3".to_owned(),
        "v1/2".to_owned(),
        "v1/0".to_owned(),
    ];
    let sort_plan = compile_lis_sort_plan("p_sort_conflict", &pl_record, &occs, &desired_order)
        .expect("sort plan");
    let remove_set: HashSet<String> = ["v1/0".to_owned()].into_iter().collect();
    let remove_plan = compile_remove_occurrences_plan(
        "p_rm_conflict",
        &pl_record,
        &occs,
        &remove_set,
        OrphanPolicy::Forbid,
    )
    .expect("remove plan");

    // Simulate an external Spotify client editing the playlist concurrently.
    server.simulate_external_edit("pl_main", Some("spotify:track:t_ext"));
    let expected_after_ext = server.playlists["pl_main"].items.clone();

    let mut sort_run = RunRecord::new("run_sort_conflict", &sort_plan);
    let sort_err = block_on(execute_or_resume_plan(
        &mut sort_run,
        &sort_plan,
        &mut server,
    ))
    .expect_err("stale snapshot on LisRangeReorder must fail with ESnapshotConflict");
    assert_eq!(sort_err.code, ErrorCode::ESnapshotConflict);
    assert_eq!(sort_run.status, RunStatus::Partial);
    assert!(matches!(
        sort_run.step_states[0],
        StepState::Failed {
            code: ErrorCode::ESnapshotConflict,
            ..
        }
    ));

    let mut rm_run = RunRecord::new("run_rm_conflict", &remove_plan);
    let rm_err = block_on(execute_or_resume_plan(
        &mut rm_run,
        &remove_plan,
        &mut server,
    ))
    .expect_err("stale snapshot on DeleteUriFromPlaylist must fail with ESnapshotConflict");
    assert_eq!(rm_err.code, ErrorCode::ESnapshotConflict);
    assert_eq!(rm_run.status, RunStatus::Partial);
    assert!(matches!(
        rm_run.step_states[0],
        StepState::Failed {
            code: ErrorCode::ESnapshotConflict,
            ..
        }
    ));

    // Playlist contents must remain untouched by both rejected plans.
    assert_eq!(server.playlists["pl_main"].items, expected_after_ext);
}

#[test]
fn remove_occurrences_salvages_orphans_and_resumes_duplicate_reinsertion() {
    let mut server = FakeSpotifyServer {
        drop_after_first_reinsert: true,
        ..FakeSpotifyServer::default()
    };
    let initial_uris = vec![
        "spotify:track:a".to_owned(),
        "spotify:track:b".to_owned(),
        "spotify:track:a".to_owned(),
        "spotify:track:orphan".to_owned(),
        "spotify:track:a".to_owned(),
    ];
    let snap = server.seed_playlist("pl_dup", "Dupes", initial_uris);
    let pl_record = make_playlist_record("pl_dup", "Dupes", Some(snap));
    let occs = vec![
        make_track_occ(0, "a", true, 1),
        make_track_occ(1, "b", true, 1),
        make_track_occ(2, "a", true, 1),
        make_track_occ(3, "orphan", false, 1),
        make_track_occ(4, "a", true, 1),
    ];

    // Remove middle `a` (v1/2) and unique `orphan` (v1/3), salvaging orphan to Liked Songs.
    let remove_set: HashSet<String> = ["v1/2".to_owned(), "v1/3".to_owned()].into_iter().collect();
    let plan = compile_remove_occurrences_plan(
        "p_rm_dups",
        &pl_record,
        &occs,
        &remove_set,
        OrphanPolicy::SalvageToLiked,
    )
    .expect("compile remove plan");

    let mut run = RunRecord::new("run_rm_dups", &plan);
    let err = block_on(execute_or_resume_plan(&mut run, &plan, &mut server))
        .expect_err("drop after first survived-duplicate reinsert must fail");
    assert_eq!(err.code, ErrorCode::ENetwork);
    assert_eq!(run.status, RunStatus::Partial);

    // Resume must skip the already-reinserted index-0 `a` and only insert index-2 `a`.
    block_on(execute_or_resume_plan(&mut run, &plan, &mut server))
        .expect("resume must finish reinsertion cleanly");
    assert_eq!(run.status, RunStatus::Completed);
    assert_eq!(server.liked, vec!["spotify:track:orphan".to_owned()]);
    assert_eq!(
        server.playlists["pl_dup"].items,
        vec![
            "spotify:track:a".to_owned(),
            "spotify:track:b".to_owned(),
            "spotify:track:a".to_owned(),
        ]
    );
}

#[test]
fn compile_undo_plan_reverses_lis_reorder_to_exact_original_sequence() {
    let mut server = FakeSpotifyServer::default();
    let original_items = vec![
        "spotify:track:d".to_owned(),
        "spotify:track:a".to_owned(),
        "spotify:track:c".to_owned(),
        "spotify:track:a".to_owned(),
        "spotify:track:b".to_owned(),
        "spotify:track:f".to_owned(),
        "spotify:track:e".to_owned(),
        "spotify:track:b".to_owned(),
    ];
    let snap = server.seed_playlist("pl_sort", "Sortable", original_items.clone());
    let pl_record = make_playlist_record("pl_sort", "Sortable", Some(snap));
    let occs = vec![
        make_track_occ(0, "d", true, 1),
        make_track_occ(1, "a", true, 1),
        make_track_occ(2, "c", true, 1),
        make_track_occ(3, "a", true, 1),
        make_track_occ(4, "b", true, 1),
        make_track_occ(5, "f", true, 1),
        make_track_occ(6, "e", true, 1),
        make_track_occ(7, "b", true, 1),
    ];

    // Desired order rearranges multiple items in both directions (left and right moves).
    let desired_occ_order = vec![
        "v1/1".to_owned(), // a
        "v1/4".to_owned(), // b
        "v1/2".to_owned(), // c
        "v1/0".to_owned(), // d
        "v1/6".to_owned(), // e
        "v1/5".to_owned(), // f
        "v1/3".to_owned(), // a
        "v1/7".to_owned(), // b
    ];
    let expected_sorted = vec![
        "spotify:track:a".to_owned(),
        "spotify:track:b".to_owned(),
        "spotify:track:c".to_owned(),
        "spotify:track:d".to_owned(),
        "spotify:track:e".to_owned(),
        "spotify:track:f".to_owned(),
        "spotify:track:a".to_owned(),
        "spotify:track:b".to_owned(),
    ];

    let sort_plan = compile_lis_sort_plan("p_sort_1", &pl_record, &occs, &desired_occ_order)
        .expect("sort plan");
    let mut sort_run = RunRecord::new("run_sort_1", &sort_plan);
    block_on(execute_or_resume_plan(
        &mut sort_run,
        &sort_plan,
        &mut server,
    ))
    .expect("sort execution must succeed");
    assert_eq!(sort_run.status, RunStatus::Completed);
    assert_eq!(server.playlists["pl_sort"].items, expected_sorted);

    // Compile compensating undo plan and verify its BLAKE3 digest.
    let undo_plan =
        compile_undo_plan("p_undo_sort_1", &sort_run, &sort_plan).expect("compile undo sort plan");
    assert!(undo_plan.digest.starts_with("b3_"));
    verify_expected_digest(&undo_plan, &undo_plan.digest).expect("valid undo digest");

    // Execute undo plan and assert exact original sequence is restored.
    let mut undo_run = RunRecord::new("run_undo_sort_1", &undo_plan);
    block_on(execute_or_resume_plan(
        &mut undo_run,
        &undo_plan,
        &mut server,
    ))
    .expect("undo sort execution must succeed");
    assert_eq!(undo_run.status, RunStatus::Completed);
    assert_eq!(server.playlists["pl_sort"].items, original_items);

    // Also verify snapshot safety: an intervening edit after sort blocks undo with ESnapshotConflict.
    let mut guarded_server = FakeSpotifyServer::default();
    let snap2 = guarded_server.seed_playlist("pl_sort", "Sortable", original_items);
    let pl_record2 = make_playlist_record("pl_sort", "Sortable", Some(snap2));
    let sort_plan2 = compile_lis_sort_plan("p_sort_2", &pl_record2, &occs, &desired_occ_order)
        .expect("sort plan");
    let mut sort_run2 = RunRecord::new("run_sort_2", &sort_plan2);
    block_on(execute_or_resume_plan(
        &mut sort_run2,
        &sort_plan2,
        &mut guarded_server,
    ))
    .expect("sort 2 must succeed");
    let undo_plan2 =
        compile_undo_plan("p_undo_sort_2", &sort_run2, &sort_plan2).expect("compile undo 2");
    guarded_server.simulate_external_edit("pl_sort", Some("spotify:track:intervening"));

    let mut undo_run2 = RunRecord::new("run_undo_sort_2", &undo_plan2);
    let conflict = block_on(execute_or_resume_plan(
        &mut undo_run2,
        &undo_plan2,
        &mut guarded_server,
    ))
    .expect_err("intervening external edit must block compensating undo");
    assert_eq!(conflict.code, ErrorCode::ESnapshotConflict);
    assert_eq!(undo_run2.status, RunStatus::Partial);

    // Also verify multi-item range moves (range_length > 1) invert cleanly back to original order.
    let mut multi_server = FakeSpotifyServer::default();
    let base_seq: Vec<String> = (0..6).map(|i| format!("spotify:track:m{i}")).collect();
    let multi_snap = multi_server.seed_playlist("pl_multi", "Multi", base_seq.clone());
    let multi_moves = vec![
        RangeMove {
            range_start: 1,
            insert_before: 5,
            range_length: 2,
        },
        RangeMove {
            range_start: 4,
            insert_before: 0,
            range_length: 2,
        },
    ];
    let multi_steps = vec![PlanStep::LisRangeReorder {
        playlist_id: "pl_multi".to_owned(),
        expected_snapshot: Some(multi_snap),
        moves: multi_moves,
    }];
    let multi_accounting = spoticli_tx::ConservationAccounting {
        input_occurrences: 6,
        assigned_occurrences: 6,
        held_in_source: 6,
        source_removals: 0,
        orphaned_tracks: 0,
        local_preserved: 0,
        estimated_api_calls: 2,
    };
    let multi_digest = spoticli_core::PlanDigest::compute(&(&multi_steps, &multi_accounting)).0;
    let multi_plan = spoticli_tx::CompiledPlan {
        plan_id: "p_multi_range".to_owned(),
        digest: multi_digest,
        risk: "reorder_lis".to_owned(),
        source: "p:pl_m".to_owned(),
        accounting: multi_accounting,
        steps: multi_steps,
    };
    let mut multi_run = RunRecord::new("run_multi_range", &multi_plan);
    block_on(execute_or_resume_plan(
        &mut multi_run,
        &multi_plan,
        &mut multi_server,
    ))
    .expect("multi-item range reorder must succeed");
    assert_ne!(multi_server.playlists["pl_multi"].items, base_seq);

    let multi_undo =
        compile_undo_plan("p_undo_multi_range", &multi_run, &multi_plan).expect("undo multi");
    let mut multi_undo_run = RunRecord::new("run_undo_multi_range", &multi_undo);
    block_on(execute_or_resume_plan(
        &mut multi_undo_run,
        &multi_undo,
        &mut multi_server,
    ))
    .expect("undo multi-item range reorder must succeed");
    assert_eq!(multi_server.playlists["pl_multi"].items, base_seq);
}

#[test]
fn compile_undo_plan_unfollows_all_created_split_playlists_in_reverse_order() {
    let mut server = FakeSpotifyServer::default();
    let source_items = vec![
        "spotify:track:g1_a".to_owned(),
        "spotify:track:g2_a".to_owned(),
        "spotify:track:g3_a".to_owned(),
    ];
    server.seed_playlist("pl_source", "Big Potpourri", source_items.clone());

    let rows = vec![
        make_track_occ(0, "g1_a", true, 1),
        make_track_occ(1, "g2_a", true, 1),
        make_track_occ(2, "g3_a", true, 1),
    ];
    let assignments: HashMap<String, usize> = [
        ("v1/0".to_owned(), 1),
        ("v1/1".to_owned(), 2),
        ("v1/2".to_owned(), 3),
    ]
    .into_iter()
    .collect();

    let cluster_run = ClusterRun {
        run_id: 7,
        source: "p:pl_s".to_owned(),
        input_occurrences: 3,
        assigned_occurrences: 3,
        held_occurrences: 0,
        boundary_occurrences: Vec::new(),
        clusters: vec![
            ClusterCard {
                group: 1,
                handle: "c:7.1".to_owned(),
                count: 1,
                cohesion: 0.9,
                label_hint: "Ambient".to_owned(),
                top_tags: vec!["ambient".to_owned()],
                top_artists: vec!["Artist 0".to_owned()],
                median_bpm: Some(90.0),
                exemplars: vec!["Artist 0 — Track 0".to_owned()],
            },
            ClusterCard {
                group: 2,
                handle: "c:7.2".to_owned(),
                count: 1,
                cohesion: 0.9,
                label_hint: "House".to_owned(),
                top_tags: vec!["house".to_owned()],
                top_artists: vec!["Artist 1".to_owned()],
                median_bpm: Some(124.0),
                exemplars: vec!["Artist 1 — Track 1".to_owned()],
            },
            ClusterCard {
                group: 3,
                handle: "c:7.3".to_owned(),
                count: 1,
                cohesion: 0.9,
                label_hint: "DnB".to_owned(),
                top_tags: vec!["dnb".to_owned()],
                top_artists: vec!["Artist 2".to_owned()],
                median_bpm: Some(174.0),
                exemplars: vec!["Artist 2 — Track 2".to_owned()],
            },
        ],
        assignments,
    };

    let split_plan = compile_split_plan("p_split_multi", &cluster_run, &rows, "[Auto]");
    let mut split_run = RunRecord::new("run_split_multi", &split_plan);
    block_on(execute_or_resume_plan(
        &mut split_run,
        &split_plan,
        &mut server,
    ))
    .expect("split execution must succeed");
    assert_eq!(split_run.status, RunStatus::Completed);
    assert_eq!(split_run.resolved_refs.len(), 3);

    let pl1 = split_run.resolved_refs["new:g1"].clone();
    let pl2 = split_run.resolved_refs["new:g2"].clone();
    let pl3 = split_run.resolved_refs["new:g3"].clone();
    assert!(server.playlists[&pl1].followed);
    assert!(server.playlists[&pl2].followed);
    assert!(server.playlists[&pl3].followed);

    // Compile undo plan and verify valid BLAKE3 digest & reverse-order UnfollowPlaylist steps.
    let undo_plan = compile_undo_plan("p_undo_split_multi", &split_run, &split_plan)
        .expect("compile undo split plan");
    assert!(undo_plan.digest.starts_with("b3_"));
    verify_expected_digest(&undo_plan, &undo_plan.digest).expect("valid undo digest");
    assert_eq!(
        undo_plan.steps,
        vec![
            PlanStep::UnfollowPlaylist {
                playlist_id: pl3.clone(),
                uri: format!("spotify:playlist:{pl3}"),
            },
            PlanStep::UnfollowPlaylist {
                playlist_id: pl2.clone(),
                uri: format!("spotify:playlist:{pl2}"),
            },
            PlanStep::UnfollowPlaylist {
                playlist_id: pl1.clone(),
                uri: format!("spotify:playlist:{pl1}"),
            },
        ]
    );

    // Execute undo plan: all 3 created targets unfollowed in reverse order; source untouched.
    let mut undo_run = RunRecord::new("run_undo_split_multi", &undo_plan);
    block_on(execute_or_resume_plan(
        &mut undo_run,
        &undo_plan,
        &mut server,
    ))
    .expect("undo split execution must succeed");
    assert_eq!(undo_run.status, RunStatus::Completed);
    assert!(!server.playlists[&pl1].followed);
    assert!(!server.playlists[&pl2].followed);
    assert!(!server.playlists[&pl3].followed);
    assert_eq!(
        server.unfollow_calls,
        vec![
            format!("spotify:playlist:{pl3}"),
            format!("spotify:playlist:{pl2}"),
            format!("spotify:playlist:{pl1}"),
        ]
    );
    assert!(server.playlists["pl_source"].followed);
    assert_eq!(server.playlists["pl_source"].items, source_items);
}
