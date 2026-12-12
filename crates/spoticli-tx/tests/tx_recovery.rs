use std::collections::{BTreeMap, HashMap, HashSet};
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use spoticli_api::{LIBRARY_URIS_BATCH_LIMIT, PLAYLIST_ITEMS_WRITE_LIMIT};
use spoticli_core::{
    Coverage, ErrorCode, ItemKind, OccurrenceRow, PlaylistRecord, Result, SpotiError,
};
use spoticli_graph::{ClusterCard, ClusterRun, RangeMove, apply_range_move};
use spoticli_tx::{
    OrphanPolicy, PlanStep, RemotePort, RunRecord, RunStatus, StepState, compile_add_items_plan,
    compile_create_playlist_plan, compile_lis_sort_plan, compile_move_items_plan,
    compile_remove_occurrences_plan, compile_rename_playlist_plan, compile_split_plan,
    compile_undo_plan, compile_unfollow_plan, execute_or_resume_plan, verify_expected_digest,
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
    public: bool,
    snapshot_id: String,
    items: Vec<Option<String>>,
    followed: bool,
}

impl FakePlaylist {
    fn uris(&self) -> Vec<String> {
        self.items
            .iter()
            .map(|slot| slot.clone().expect("expected non-null track slot"))
            .collect()
    }
}

#[derive(Debug, Default)]
struct FakeSpotifyServer {
    next_playlist_seq: usize,
    next_snapshot_seq: usize,
    playlists: BTreeMap<String, FakePlaylist>,
    liked: Vec<String>,
    create_calls: usize,
    append_calls: usize,
    delete_calls: usize,
    range_move_calls: usize,
    unfollow_calls: Vec<String>,
    unfollow_batch_calls: Vec<Vec<String>>,
    follow_batch_calls: Vec<Vec<String>>,
    // One-shot fault injection knobs
    drop_after_create: bool,
    drop_after_update_description: bool,
    drop_after_first_append_mutates: bool,
    drop_after_first_reinsert: bool,
    corrupt_next_append: bool,
    fail_on_delete_call: Option<usize>,
    fail_on_range_move_call: Option<usize>,
}

impl FakeSpotifyServer {
    fn next_snapshot(&mut self) -> String {
        self.next_snapshot_seq += 1;
        format!("snap_{}", self.next_snapshot_seq)
    }

    fn seed_playlist(&mut self, id: &str, name: &str, items: Vec<String>) -> String {
        self.seed_playlist_slots(id, name, items.into_iter().map(Some).collect())
    }

    fn seed_playlist_slots(&mut self, id: &str, name: &str, items: Vec<Option<String>>) -> String {
        let snapshot_id = self.next_snapshot();
        self.playlists.insert(
            id.to_owned(),
            FakePlaylist {
                id: id.to_owned(),
                name: name.to_owned(),
                description: String::new(),
                public: false,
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
            pl.items.push(Some(uri.to_owned()));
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
                    public: false,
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

    fn update_playlist_details(
        &mut self,
        playlist_id: &str,
        name: Option<&str>,
        description: Option<&str>,
        public: Option<bool>,
    ) -> impl std::future::Future<Output = Result<()>> {
        let res = (|| {
            let pl = self.playlists.get_mut(playlist_id).ok_or_else(|| {
                SpotiError::new(
                    ErrorCode::ENotFound,
                    format!("playlist `{playlist_id}` not found"),
                )
            })?;
            if let Some(new_name) = name {
                new_name.clone_into(&mut pl.name);
            }
            if let Some(new_desc) = description {
                new_desc.clone_into(&mut pl.description);
            }
            if let Some(new_public) = public {
                pl.public = new_public;
            }
            Ok(())
        })();
        std::future::ready(res)
    }

    fn fetch_playlist_state(
        &mut self,
        playlist_id: &str,
    ) -> impl std::future::Future<Output = Result<(Option<String>, Vec<Option<String>>)>> {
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
                pl.items
                    .extend(uris[..uris.len() - 1].iter().cloned().map(Some));
            } else {
                pl.items.extend(uris.iter().cloned().map(Some));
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

    async fn library_contains(&mut self, uris: &[String]) -> Result<Vec<bool>> {
        Ok(uris.iter().map(|u| self.liked.contains(u)).collect())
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
            self.delete_calls += 1;
            if self.fail_on_delete_call == Some(self.delete_calls) {
                self.fail_on_delete_call = None;
                return Err(SpotiError::new(
                    ErrorCode::ENetwork,
                    format!(
                        "simulated connection drop on delete_uris call {}",
                        self.delete_calls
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
            pl.items
                .retain(|slot| slot.as_deref().is_none_or(|u| !to_delete.contains(u)));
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
            pl.items.insert(idx, Some(uri.to_owned()));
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
            self.range_move_calls += 1;
            if self.fail_on_range_move_call == Some(self.range_move_calls) {
                self.fail_on_range_move_call = None;
                return Err(SpotiError::new(
                    ErrorCode::ENetwork,
                    format!(
                        "simulated connection drop on range_move call {}",
                        self.range_move_calls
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

    fn unfollow_uris(&mut self, uris: &[String]) -> impl std::future::Future<Output = Result<()>> {
        let res = (|| {
            if uris.len() > LIBRARY_URIS_BATCH_LIMIT {
                return Err(SpotiError::new(
                    ErrorCode::EBadArg,
                    format!(
                        "unfollow batch size {} exceeds LIBRARY_URIS_BATCH_LIMIT ({LIBRARY_URIS_BATCH_LIMIT})",
                        uris.len()
                    ),
                ));
            }
            self.unfollow_batch_calls.push(uris.to_vec());
            for uri in uris {
                self.unfollow_calls.push(uri.clone());
                if let Some(pid) = uri.strip_prefix("spotify:playlist:") {
                    let pl = self.playlists.get_mut(pid).ok_or_else(|| {
                        SpotiError::new(ErrorCode::ENotFound, format!("playlist `{pid}` not found"))
                    })?;
                    pl.followed = false;
                }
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

    fn follow_uris(&mut self, uris: &[String]) -> impl std::future::Future<Output = Result<()>> {
        let res = (|| {
            if uris.len() > LIBRARY_URIS_BATCH_LIMIT {
                return Err(SpotiError::new(
                    ErrorCode::EBadArg,
                    format!(
                        "follow batch size {} exceeds LIBRARY_URIS_BATCH_LIMIT ({LIBRARY_URIS_BATCH_LIMIT})",
                        uris.len()
                    ),
                ));
            }
            self.follow_batch_calls.push(uris.to_vec());
            for uri in uris {
                if let Some(pid) = uri.strip_prefix("spotify:playlist:") {
                    let pl = self.playlists.get_mut(pid).ok_or_else(|| {
                        SpotiError::new(ErrorCode::ENotFound, format!("playlist `{pid}` not found"))
                    })?;
                    pl.followed = true;
                }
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
        isrc: None,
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
    assert_eq!(target.uris(), expected_uris);
    let unique_items: HashSet<String> = target.uris().into_iter().collect();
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
    assert_eq!(pl.uris(), expected_uris);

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
    assert_eq!(server.playlists[pl_id].uris(), expected_uris);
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
        server.playlists["pl_dup"].uris(),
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
    assert_eq!(server.playlists["pl_sort"].uris(), expected_sorted);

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
    assert_eq!(server.playlists["pl_sort"].uris(), original_items);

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
    assert_ne!(multi_server.playlists["pl_multi"].uris(), base_seq);

    let multi_undo =
        compile_undo_plan("p_undo_multi_range", &multi_run, &multi_plan).expect("undo multi");
    let mut multi_undo_run = RunRecord::new("run_undo_multi_range", &multi_undo);
    block_on(execute_or_resume_plan(
        &mut multi_undo_run,
        &multi_undo,
        &mut multi_server,
    ))
    .expect("undo multi-item range reorder must succeed");
    assert_eq!(multi_server.playlists["pl_multi"].uris(), base_seq);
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
    assert_eq!(server.playlists["pl_source"].uris(), source_items);
}

fn make_unavailable_occ(pos: usize) -> OccurrenceRow {
    OccurrenceRow {
        occ: format!("v1/{pos}"),
        pos,
        kind: ItemKind::Unavailable,
        r#ref: None,
        uri: None,
        artist: String::new(),
        title: String::new(),
        album: String::new(),
        year: None,
        isrc: None,
        added_at: None,
        bpm: None,
        energy: None,
        valence: None,
        tags: Vec::new(),
        plays: 0,
        skip_rate: None,
        playable: Some(false),
        playlist_count: 1,
        liked: false,
    }
}

fn make_local_occ(pos: usize) -> OccurrenceRow {
    OccurrenceRow {
        occ: format!("v1/{pos}"),
        pos,
        kind: ItemKind::Local,
        r#ref: None,
        uri: Some(format!("spotify:local:Artist:Album:Track+{pos}:180")),
        artist: format!("Local Artist {pos}"),
        title: format!("Local Track {pos}"),
        album: "Local Album".to_owned(),
        year: None,
        isrc: None,
        added_at: None,
        bpm: None,
        energy: None,
        valence: None,
        tags: Vec::new(),
        plays: 0,
        skip_rate: None,
        playable: Some(false),
        playlist_count: 1,
        liked: false,
    }
}

#[test]
fn delete_uris_150_items_resumes_from_chunk_2_without_snapshot_conflict() {
    let mut server = FakeSpotifyServer {
        fail_on_delete_call: Some(2),
        ..FakeSpotifyServer::default()
    };
    let mut initial_uris = Vec::with_capacity(160);
    let mut occs = Vec::with_capacity(160);
    let mut remove_set = HashSet::new();
    for i in 0..160 {
        let tid = format!("del_{i:04}");
        let row = make_track_occ(i, &tid, true, 1);
        initial_uris.push(row.uri.clone().expect("uri"));
        if i < 150 {
            remove_set.insert(row.occ.clone());
        }
        occs.push(row);
    }
    let expected_remaining: Vec<String> = initial_uris[150..].to_vec();
    let snap = server.seed_playlist("pl_del150", "Bulk Delete", initial_uris);
    let pl_record = make_playlist_record("pl_del150", "Bulk Delete", Some(snap));

    let plan = compile_remove_occurrences_plan(
        "p_del_150",
        &pl_record,
        &occs,
        &remove_set,
        OrphanPolicy::Forbid,
    )
    .expect("compile 150-URI delete plan");

    let mut run = RunRecord::new("run_del_150", &plan);
    let err = block_on(execute_or_resume_plan(&mut run, &plan, &mut server))
        .expect_err("chunk 2 delete must fail with injected network drop");
    assert_eq!(err.code, ErrorCode::ENetwork);
    assert_eq!(run.status, RunStatus::Partial);
    assert_eq!(
        run.step_progress.get(&0).map(|p| p.completed_units),
        Some(1)
    );
    assert_eq!(
        run.step_progress
            .get(&0)
            .and_then(|p| p.last_snapshot.as_deref()),
        Some(server.playlists["pl_del150"].snapshot_id.as_str())
    );
    assert_eq!(server.playlists["pl_del150"].items.len(), 60);

    // Durable ledger JSON round-trip preserves step_progress.
    let serialized = serde_json::to_string(&run).expect("serialize RunRecord");
    let mut resumed: RunRecord = serde_json::from_str(&serialized).expect("deserialize RunRecord");
    assert_eq!(resumed.step_progress, run.step_progress);

    // Resume completes chunk 2 cleanly without ESnapshotConflict and without re-running chunk 1.
    block_on(execute_or_resume_plan(&mut resumed, &plan, &mut server))
        .expect("resume must finish chunk 2 without snapshot conflict");
    assert_eq!(resumed.status, RunStatus::Completed);
    assert_eq!(server.delete_calls, 3); // chunk 1 ok, chunk 2 failed, chunk 2 retried ok
    assert_eq!(server.playlists["pl_del150"].uris(), expected_remaining);
    assert_eq!(resumed.step_progress[&0].completed_units, 2);

    // Verify that an external edit between chunk 1 and resume still triggers ESnapshotConflict.
    let mut conflict_server = FakeSpotifyServer {
        fail_on_delete_call: Some(2),
        ..FakeSpotifyServer::default()
    };
    let all_uris: Vec<String> = occs.iter().map(|r| r.uri.clone().unwrap()).collect();
    let snap2 = conflict_server.seed_playlist("pl_del150", "Bulk Delete", all_uris);
    let pl_record2 = make_playlist_record("pl_del150", "Bulk Delete", Some(snap2));
    let plan2 = compile_remove_occurrences_plan(
        "p_del_150_conflict",
        &pl_record2,
        &occs,
        &remove_set,
        OrphanPolicy::Forbid,
    )
    .expect("compile second delete plan");
    let mut run2 = RunRecord::new("run_del_150_conflict", &plan2);
    let err2 = block_on(execute_or_resume_plan(
        &mut run2,
        &plan2,
        &mut conflict_server,
    ))
    .expect_err("chunk 2 must fail");
    assert_eq!(err2.code, ErrorCode::ENetwork);
    conflict_server.simulate_external_edit("pl_del150", Some("spotify:track:ext"));
    let conflict = block_on(execute_or_resume_plan(
        &mut run2,
        &plan2,
        &mut conflict_server,
    ))
    .expect_err("external edit after chunk 1 must cause ESnapshotConflict");
    assert_eq!(conflict.code, ErrorCode::ESnapshotConflict);
}

#[test]
fn lis_reorder_mid_step_failure_resumes_and_supports_partial_undo() {
    // 6-element reversed sequence requires 5 single-element LIS moves.
    let original_items: Vec<String> = (0..6).map(|i| format!("spotify:track:ord_{i}")).collect();
    let occs: Vec<OccurrenceRow> = (0..6)
        .map(|i| make_track_occ(i, &format!("ord_{i}"), true, 1))
        .collect();
    let desired_occ_order: Vec<String> = (0..6).rev().map(|i| format!("v1/{i}")).collect();
    let expected_sorted: Vec<String> = original_items.iter().rev().cloned().collect();

    // Case 1: Fail after 2 of 5 moves, then resume to exact sorted order.
    let mut resume_server = FakeSpotifyServer {
        fail_on_range_move_call: Some(3),
        ..FakeSpotifyServer::default()
    };
    let snap = resume_server.seed_playlist("pl_lis5", "LIS 5", original_items.clone());
    let pl_record = make_playlist_record("pl_lis5", "LIS 5", Some(snap));
    let sort_plan = compile_lis_sort_plan("p_lis5_resume", &pl_record, &occs, &desired_occ_order)
        .expect("compile 5-move LIS plan");
    let PlanStep::LisRangeReorder { moves, .. } = &sort_plan.steps[0] else {
        panic!("expected LisRangeReorder step");
    };
    assert_eq!(moves.len(), 5, "reversed 6-item list must emit 5 LIS moves");

    let mut run = RunRecord::new("run_lis5_resume", &sort_plan);
    let err = block_on(execute_or_resume_plan(
        &mut run,
        &sort_plan,
        &mut resume_server,
    ))
    .expect_err("move 3 must fail with injected network drop");
    assert_eq!(err.code, ErrorCode::ENetwork);
    assert_eq!(run.status, RunStatus::Partial);
    assert_eq!(
        run.step_progress.get(&0).map(|p| p.completed_units),
        Some(2)
    );
    assert_ne!(resume_server.playlists["pl_lis5"].uris(), original_items);
    assert_ne!(resume_server.playlists["pl_lis5"].uris(), expected_sorted);

    // Round-trip durable ledger through JSON, then resume to completion.
    let mut resumed: RunRecord =
        serde_json::from_str(&serde_json::to_string(&run).expect("serialize"))
            .expect("deserialize");
    block_on(execute_or_resume_plan(
        &mut resumed,
        &sort_plan,
        &mut resume_server,
    ))
    .expect("resume must finish remaining 3 moves cleanly");
    assert_eq!(resumed.status, RunStatus::Completed);
    assert_eq!(resume_server.playlists["pl_lis5"].uris(), expected_sorted);
    assert_eq!(resume_server.range_move_calls, 6); // 2 ok + 1 failed + 3 ok

    // Case 2: Fail after 2 of 5 moves, then compile_undo_plan restores exact original order.
    let mut undo_server = FakeSpotifyServer {
        fail_on_range_move_call: Some(3),
        ..FakeSpotifyServer::default()
    };
    let snap_u = undo_server.seed_playlist("pl_lis5_u", "LIS 5 Undo", original_items.clone());
    let pl_record_u = make_playlist_record("pl_lis5_u", "LIS 5 Undo", Some(snap_u));
    let sort_plan_u = compile_lis_sort_plan("p_lis5_undo", &pl_record_u, &occs, &desired_occ_order)
        .expect("compile 5-move LIS plan for undo");
    let mut partial_run = RunRecord::new("run_lis5_partial", &sort_plan_u);
    let err_u = block_on(execute_or_resume_plan(
        &mut partial_run,
        &sort_plan_u,
        &mut undo_server,
    ))
    .expect_err("move 3 must fail");
    assert_eq!(err_u.code, ErrorCode::ENetwork);
    assert_eq!(partial_run.status, RunStatus::Partial);
    assert_eq!(partial_run.step_progress[&0].completed_units, 2);
    assert_ne!(undo_server.playlists["pl_lis5_u"].uris(), original_items);

    let undo_plan = compile_undo_plan("p_undo_lis5_partial", &partial_run, &sort_plan_u)
        .expect("compile partial undo plan");
    assert_eq!(undo_plan.risk, "undo_reorder_lis");
    let PlanStep::LisRangeReorder {
        moves: undo_moves,
        expected_snapshot,
        ..
    } = &undo_plan.steps[0]
    else {
        panic!("expected LisRangeReorder in undo plan");
    };
    assert_eq!(
        undo_moves.len(),
        2,
        "must invert only the 2 completed moves"
    );
    assert_eq!(
        *expected_snapshot,
        partial_run.step_progress[&0].last_snapshot
    );

    let mut undo_run = RunRecord::new("run_undo_lis5_partial", &undo_plan);
    block_on(execute_or_resume_plan(
        &mut undo_run,
        &undo_plan,
        &mut undo_server,
    ))
    .expect("partial undo must restore exact original order");
    assert_eq!(undo_run.status, RunStatus::Completed);
    assert_eq!(undo_server.playlists["pl_lis5_u"].uris(), original_items);
}

#[test]
fn reinsert_survived_duplicates_preserves_exact_indices_with_unavailable_slots() {
    let mut server = FakeSpotifyServer {
        drop_after_first_reinsert: true,
        ..FakeSpotifyServer::default()
    };
    let initial_slots = vec![
        None,                               // 0: unavailable
        Some("spotify:track:a".to_owned()), // 1: a (survives)
        None,                               // 2: unavailable
        Some("spotify:track:b".to_owned()), // 3: b (survives)
        Some("spotify:track:a".to_owned()), // 4: a (removed)
        None,                               // 5: unavailable
        Some("spotify:track:a".to_owned()), // 6: a (survives)
    ];
    let snap = server.seed_playlist_slots("pl_unavail", "With Unavailable", initial_slots);
    let pl_record = make_playlist_record("pl_unavail", "With Unavailable", Some(snap));
    let occs = vec![
        make_unavailable_occ(0),
        make_track_occ(1, "a", true, 1),
        make_unavailable_occ(2),
        make_track_occ(3, "b", true, 1),
        make_track_occ(4, "a", true, 1),
        make_unavailable_occ(5),
        make_track_occ(6, "a", true, 1),
    ];

    let remove_set: HashSet<String> = ["v1/4".to_owned()].into_iter().collect();
    let plan = compile_remove_occurrences_plan(
        "p_unavail_dup",
        &pl_record,
        &occs,
        &remove_set,
        OrphanPolicy::Forbid,
    )
    .expect("compile removal plan with unavailable slots");

    let mut run = RunRecord::new("run_unavail_dup", &plan);
    let err = block_on(execute_or_resume_plan(&mut run, &plan, &mut server))
        .expect_err("drop after first reinsert must fail");
    assert_eq!(err.code, ErrorCode::ENetwork);
    assert_eq!(run.status, RunStatus::Partial);

    // Resume must skip index-1 `a` (preserving None at index 0) and insert index-5 `a`.
    block_on(execute_or_resume_plan(&mut run, &plan, &mut server))
        .expect("resume must complete cleanly");
    assert_eq!(run.status, RunStatus::Completed);
    assert_eq!(
        server.playlists["pl_unavail"].items,
        vec![
            None,
            Some("spotify:track:a".to_owned()),
            None,
            Some("spotify:track:b".to_owned()),
            None,
            Some("spotify:track:a".to_owned()),
        ]
    );

    // AddItemsAndVerify must also reject a None (Unavailable) slot in the existing prefix.
    let (split_plan, _) = make_single_cluster_split_plan("p_prefix_none", 3);
    let mut none_server = FakeSpotifyServer::default();
    none_server.seed_playlist_slots("pl_pref_none", "Prefix None", vec![None]);
    let mut none_run = RunRecord::new("run_prefix_none", &split_plan);
    none_run
        .resolved_refs
        .insert("new:g1".to_owned(), "pl_pref_none".to_owned());
    none_run.step_states[0] = StepState::Confirmed { snapshot_id: None };
    let verify_err = block_on(execute_or_resume_plan(
        &mut none_run,
        &split_plan,
        &mut none_server,
    ))
    .expect_err("None slot in AddItemsAndVerify prefix must fail with EVerifyFailed");
    assert_eq!(verify_err.code, ErrorCode::EVerifyFailed);
}

#[test]
fn create_playlist_plan_executes_with_details_and_undoes() {
    // Rejects empty/whitespace name.
    let bad = compile_create_playlist_plan("p_bad", "   ", None, false, "empty", &[])
        .expect_err("empty playlist name must fail with EBadArg");
    assert_eq!(bad.code, ErrorCode::EBadArg);

    // Empty rows, private, no description -> single CreatePrivatePlaylist step.
    let empty_plan =
        compile_create_playlist_plan("p_create_empty", "Empty Box", None, false, "none", &[])
            .expect("compile empty create plan");
    assert_eq!(empty_plan.risk, "create_playlist");
    assert_eq!(empty_plan.steps.len(), 1);
    assert!(matches!(
        empty_plan.steps[0],
        PlanStep::CreatePrivatePlaylist { .. }
    ));

    // Populated rows with local track preserved, description, and public=true.
    let rows = vec![
        make_track_occ(0, "c0", true, 1),
        make_local_occ(1),
        make_track_occ(2, "c1", true, 1),
    ];
    let plan = compile_create_playlist_plan(
        "p_create_full",
        "Late Night Mix",
        Some("Curated ambient"),
        true,
        "s:late",
        &rows,
    )
    .expect("compile populated create plan");
    assert_eq!(plan.risk, "create_playlist");
    assert_eq!(plan.accounting.local_preserved, 1);
    assert_eq!(plan.accounting.assigned_occurrences, 2);
    assert_eq!(plan.steps.len(), 3);

    let mut server = FakeSpotifyServer::default();
    let mut run = RunRecord::new("run_create_full", &plan);
    block_on(execute_or_resume_plan(&mut run, &plan, &mut server))
        .expect("create playlist plan must execute cleanly");
    assert_eq!(run.status, RunStatus::Completed);
    let created_id = run.resolved_refs["new:c0"].clone();
    let created = &server.playlists[&created_id];
    assert_eq!(created.name, "Late Night Mix");
    assert_eq!(created.description, "Curated ambient");
    assert!(created.public);
    assert!(created.followed);
    assert_eq!(
        created.uris(),
        vec!["spotify:track:c0".to_owned(), "spotify:track:c1".to_owned()]
    );

    // Undo unfollows the created playlist.
    let undo_plan =
        compile_undo_plan("p_undo_create", &run, &plan).expect("compile undo for create_playlist");
    assert_eq!(undo_plan.steps.len(), 1);
    let mut undo_run = RunRecord::new("run_undo_create", &undo_plan);
    block_on(execute_or_resume_plan(
        &mut undo_run,
        &undo_plan,
        &mut server,
    ))
    .expect("undo create_playlist must succeed");
    assert_eq!(undo_run.status, RunStatus::Completed);
    assert!(!server.playlists[&created_id].followed);
}

#[test]
fn add_items_plan_recovers_mid_append_and_guards_snapshot() {
    let mut server = FakeSpotifyServer {
        drop_after_first_append_mutates: true,
        ..FakeSpotifyServer::default()
    };
    let base_slots = vec![
        Some("spotify:track:base_0".to_owned()),
        None, // unavailable slot in base playlist must remain intact
        Some("spotify:track:base_2".to_owned()),
    ];
    let snap = server.seed_playlist_slots("pl_add", "Target", base_slots.clone());
    let target = make_playlist_record("pl_add", "Target", Some(snap));

    // Rejects empty/non-addable source.
    let empty_err = compile_add_items_plan(
        "p_add_empty",
        &target,
        3,
        "s:empty",
        &[make_local_occ(0), make_unavailable_occ(1)],
    )
    .expect_err("no addable URIs must fail with EBadArg");
    assert_eq!(empty_err.code, ErrorCode::EBadArg);

    let rows: Vec<OccurrenceRow> = (0..150)
        .map(|i| make_track_occ(i, &format!("add_{i:04}"), true, 1))
        .collect();
    let added_uris: Vec<String> = rows.iter().map(|r| r.uri.clone().unwrap()).collect();

    let plan = compile_add_items_plan("p_add_150", &target, 3, "s:batch", &rows)
        .expect("compile add items plan");
    assert_eq!(plan.risk, "additive_add");

    let mut run = RunRecord::new("run_add_150", &plan);
    let err = block_on(execute_or_resume_plan(&mut run, &plan, &mut server))
        .expect_err("first 100-URI chunk must trigger simulated drop");
    assert_eq!(err.code, ErrorCode::ENetwork);
    assert_eq!(run.status, RunStatus::Partial);
    assert_eq!(server.playlists["pl_add"].items.len(), 103);

    // Resume must reconcile 100 already-appended items without ESnapshotConflict, append remaining 50.
    block_on(execute_or_resume_plan(&mut run, &plan, &mut server))
        .expect("resume append must complete cleanly");
    assert_eq!(run.status, RunStatus::Completed);
    assert_eq!(server.append_calls, 2); // 100 + 50
    let mut expected_slots = base_slots;
    expected_slots.extend(added_uris.into_iter().map(Some));
    assert_eq!(server.playlists["pl_add"].items, expected_slots);

    // Snapshot conflict when already_appended == 0 and live snapshot drifted.
    let mut conflict_server = FakeSpotifyServer::default();
    let snap_c = conflict_server.seed_playlist(
        "pl_add_c",
        "Target Conflict",
        vec!["spotify:track:x".to_owned()],
    );
    let target_c = make_playlist_record("pl_add_c", "Target Conflict", Some(snap_c));
    let plan_c = compile_add_items_plan(
        "p_add_conflict",
        &target_c,
        1,
        "s:one",
        &[make_track_occ(0, "y", true, 1)],
    )
    .expect("compile conflict add plan");
    conflict_server.simulate_external_edit("pl_add_c", None);
    let mut run_c = RunRecord::new("run_add_conflict", &plan_c);
    let conflict = block_on(execute_or_resume_plan(
        &mut run_c,
        &plan_c,
        &mut conflict_server,
    ))
    .expect_err("snapshot drift before any append must return ESnapshotConflict");
    assert_eq!(conflict.code, ErrorCode::ESnapshotConflict);
}

#[test]
fn move_items_plan_copies_first_deletes_and_reinserts_survived_duplicates() {
    let mut server = FakeSpotifyServer::default();
    let src_slots = vec![
        None,
        Some("spotify:track:a".to_owned()),
        Some("spotify:track:b".to_owned()),
        Some("spotify:track:a".to_owned()),
        Some("spotify:track:unique_unliked".to_owned()),
    ];
    let src_snap = server.seed_playlist_slots("pl_src", "Source", src_slots);
    let dst_snap = server.seed_playlist(
        "pl_dst",
        "Destination",
        vec!["spotify:track:existing".to_owned()],
    );
    let src_rec = make_playlist_record("pl_src", "Source", Some(src_snap));
    let dst_rec = make_playlist_record("pl_dst", "Destination", Some(dst_snap));

    let src_occs = vec![
        make_unavailable_occ(0),
        make_track_occ(1, "a", true, 1),
        make_track_occ(2, "b", true, 1),
        make_track_occ(3, "a", true, 1),
        make_track_occ(4, "unique_unliked", false, 1),
    ];

    // Validation errors: identical playlists, empty set, missing occ, local item, unavailable-only.
    let one_occ: HashSet<String> = ["v1/1".to_owned()].into_iter().collect();
    assert_eq!(
        compile_move_items_plan("p_m1", &src_rec, &src_occs, &one_occ, &src_rec, 5)
            .expect_err("same playlist")
            .code,
        ErrorCode::EBadArg
    );
    assert_eq!(
        compile_move_items_plan("p_m2", &src_rec, &src_occs, &HashSet::new(), &dst_rec, 1)
            .expect_err("empty move set")
            .code,
        ErrorCode::EBadArg
    );
    let missing_occ: HashSet<String> = ["v1/99".to_owned()].into_iter().collect();
    assert_eq!(
        compile_move_items_plan("p_m3", &src_rec, &src_occs, &missing_occ, &dst_rec, 1)
            .expect_err("missing occ")
            .code,
        ErrorCode::ENotFound
    );
    let local_occs = vec![make_local_occ(0)];
    let local_set: HashSet<String> = ["v1/0".to_owned()].into_iter().collect();
    assert_eq!(
        compile_move_items_plan("p_m4", &src_rec, &local_occs, &local_set, &dst_rec, 1)
            .expect_err("local item")
            .code,
        ErrorCode::ELocalUnrepresentable
    );
    let unavail_set: HashSet<String> = ["v1/0".to_owned()].into_iter().collect();
    assert_eq!(
        compile_move_items_plan("p_m5", &src_rec, &src_occs, &unavail_set, &dst_rec, 1)
            .expect_err("0 movable URIs")
            .code,
        ErrorCode::EBadArg
    );

    // Move duplicate `a` (v1/3) and unique unliked track (v1/4) -> 0 orphans possible!
    let move_set: HashSet<String> = ["v1/3".to_owned(), "v1/4".to_owned()].into_iter().collect();
    let plan = compile_move_items_plan("p_move_ok", &src_rec, &src_occs, &move_set, &dst_rec, 1)
        .expect("compile move plan");
    assert_eq!(plan.risk, "move_items");
    assert_eq!(plan.accounting.orphaned_tracks, 0);
    assert_eq!(plan.accounting.source_removals, 2);
    assert_eq!(plan.steps.len(), 3);
    assert!(matches!(
        plan.steps[0],
        PlanStep::AppendItemsToPlaylist { .. }
    ));
    assert!(matches!(
        plan.steps[1],
        PlanStep::DeleteUriFromPlaylist { .. }
    ));
    assert!(matches!(
        plan.steps[2],
        PlanStep::ReinsertSurvivedDuplicates { .. }
    ));

    // If step 0 (AppendItemsToPlaylist) fails on target, source remains 100% untouched (0 orphans).
    let mut fail_server = FakeSpotifyServer {
        corrupt_next_append: true,
        ..FakeSpotifyServer::default()
    };
    let f_src_snap = fail_server.seed_playlist_slots(
        "pl_src",
        "Source",
        server.playlists["pl_src"].items.clone(),
    );
    let f_dst_snap = fail_server.seed_playlist(
        "pl_dst",
        "Destination",
        vec!["spotify:track:existing".to_owned()],
    );
    let f_src_rec = make_playlist_record("pl_src", "Source", Some(f_src_snap));
    let f_dst_rec = make_playlist_record("pl_dst", "Destination", Some(f_dst_snap));
    let fail_plan = compile_move_items_plan(
        "p_move_fail",
        &f_src_rec,
        &src_occs,
        &move_set,
        &f_dst_rec,
        1,
    )
    .expect("compile move plan");
    let expected_src_untouched = fail_server.playlists["pl_src"].items.clone();
    let mut fail_run = RunRecord::new("run_move_fail", &fail_plan);
    let fail_err = block_on(execute_or_resume_plan(
        &mut fail_run,
        &fail_plan,
        &mut fail_server,
    ))
    .expect_err("corrupt append on target must fail before deleting from source");
    assert_eq!(fail_err.code, ErrorCode::EVerifyFailed);
    assert_eq!(fail_server.delete_calls, 0);
    assert_eq!(
        fail_server.playlists["pl_src"].items,
        expected_src_untouched
    );

    let mut run = RunRecord::new("run_move_ok", &plan);
    block_on(execute_or_resume_plan(&mut run, &plan, &mut server))
        .expect("move execution must succeed");
    assert_eq!(run.status, RunStatus::Completed);
    assert_eq!(
        server.playlists["pl_dst"].uris(),
        vec![
            "spotify:track:existing".to_owned(),
            "spotify:track:a".to_owned(),
            "spotify:track:unique_unliked".to_owned(),
        ]
    );
    assert_eq!(
        server.playlists["pl_src"].items,
        vec![
            None,
            Some("spotify:track:a".to_owned()),
            Some("spotify:track:b".to_owned()),
        ]
    );
}

#[test]
fn rename_playlist_plan_executes_undoes_and_redoes() {
    let mut server = FakeSpotifyServer::default();
    let snap = server.seed_playlist("pl_ren", "Original Title", vec![]);
    server.playlists.get_mut("pl_ren").unwrap().description = "Original Desc".to_owned();
    let mut pl_record = make_playlist_record("pl_ren", "Original Title", Some(snap));
    pl_record.description = "Original Desc".to_owned();
    pl_record.public = Some(false);

    // Rejects all-None or blank name.
    assert_eq!(
        compile_rename_playlist_plan("p_r_none", &pl_record, None, None, None)
            .expect_err("all None must fail")
            .code,
        ErrorCode::EBadArg
    );
    assert_eq!(
        compile_rename_playlist_plan("p_r_blank", &pl_record, Some("   "), None, None)
            .expect_err("blank name must fail")
            .code,
        ErrorCode::EBadArg
    );

    let plan = compile_rename_playlist_plan(
        "p_rename_1",
        &pl_record,
        Some("Renamed Title"),
        Some("Updated Desc"),
        Some(true),
    )
    .expect("compile rename plan");
    assert_eq!(plan.risk, "rename");

    let mut run = RunRecord::new("run_rename_1", &plan);
    block_on(execute_or_resume_plan(&mut run, &plan, &mut server))
        .expect("rename execution must succeed");
    assert_eq!(run.status, RunStatus::Completed);
    assert_eq!(server.playlists["pl_ren"].name, "Renamed Title");
    assert_eq!(server.playlists["pl_ren"].description, "Updated Desc");
    assert!(server.playlists["pl_ren"].public);

    // Undo restores original name, description, and public flag.
    let undo_plan =
        compile_undo_plan("p_undo_rename_1", &run, &plan).expect("compile undo for rename");
    assert_eq!(undo_plan.risk, "undo_rename");
    let mut undo_run = RunRecord::new("run_undo_rename_1", &undo_plan);
    block_on(execute_or_resume_plan(
        &mut undo_run,
        &undo_plan,
        &mut server,
    ))
    .expect("undo rename must succeed");
    assert_eq!(undo_run.status, RunStatus::Completed);
    assert_eq!(server.playlists["pl_ren"].name, "Original Title");
    assert_eq!(server.playlists["pl_ren"].description, "Original Desc");
    assert!(!server.playlists["pl_ren"].public);

    // Undoing an `undo_rename` re-applies the renamed values.
    let redo_plan = compile_undo_plan("p_redo_rename_1", &undo_run, &undo_plan)
        .expect("compile undo for undo_rename");
    assert_eq!(redo_plan.risk, "undo_rename");
    let mut redo_run = RunRecord::new("run_redo_rename_1", &redo_plan);
    block_on(execute_or_resume_plan(
        &mut redo_run,
        &redo_plan,
        &mut server,
    ))
    .expect("undo of undo_rename must succeed");
    assert_eq!(server.playlists["pl_ren"].name, "Renamed Title");
    assert_eq!(server.playlists["pl_ren"].description, "Updated Desc");
    assert!(server.playlists["pl_ren"].public);

    // Partial rename (only name) leaves description and public untouched on forward & undo.
    let mut partial_pl = make_playlist_record("pl_ren", "Renamed Title", None);
    partial_pl.description = "Updated Desc".to_owned();
    partial_pl.public = Some(true);
    let partial_plan = compile_rename_playlist_plan(
        "p_rename_partial",
        &partial_pl,
        Some("Only Name"),
        None,
        None,
    )
    .expect("compile partial rename");
    let mut partial_run = RunRecord::new("run_rename_partial", &partial_plan);
    block_on(execute_or_resume_plan(
        &mut partial_run,
        &partial_plan,
        &mut server,
    ))
    .expect("partial rename must succeed");
    assert_eq!(server.playlists["pl_ren"].name, "Only Name");
    assert_eq!(server.playlists["pl_ren"].description, "Updated Desc");
    assert!(server.playlists["pl_ren"].public);

    let partial_undo = compile_undo_plan("p_undo_partial", &partial_run, &partial_plan)
        .expect("compile undo for partial rename");
    let mut partial_undo_run = RunRecord::new("run_undo_partial", &partial_undo);
    block_on(execute_or_resume_plan(
        &mut partial_undo_run,
        &partial_undo,
        &mut server,
    ))
    .expect("undo partial rename must succeed");
    assert_eq!(server.playlists["pl_ren"].name, "Renamed Title");
    assert_eq!(server.playlists["pl_ren"].description, "Updated Desc");
    assert!(server.playlists["pl_ren"].public);
}

#[test]
fn batched_unfollow_45_playlists_triggers_two_batches_of_40_and_5() {
    let mut server = FakeSpotifyServer::default();
    let mut targets = Vec::with_capacity(45);
    for i in 0..45 {
        let id = format!("pl_batch_{i:02}");
        let name = format!("Batch Playlist {i:02}");
        let snap = server.seed_playlist(&id, &name, vec![format!("spotify:track:b_{i:02}")]);
        let rec = make_playlist_record(&id, &name, Some(snap));
        let rows = vec![make_track_occ(0, &format!("b_{i:02}"), true, 1)];
        targets.push((rec, rows));
    }

    let plan = compile_unfollow_plan("p_unfollow_45", &targets, OrphanPolicy::Forbid)
        .expect("compile 45-playlist unfollow plan");
    assert_eq!(plan.steps.len(), 45);
    assert_eq!(plan.accounting.estimated_api_calls, 2);

    let mut run = RunRecord::new("run_unfollow_45", &plan);
    block_on(execute_or_resume_plan(&mut run, &plan, &mut server))
        .expect("batched unfollow of 45 playlists must succeed");
    assert_eq!(run.status, RunStatus::Completed);
    assert!(
        run.step_states
            .iter()
            .all(|st| matches!(st, StepState::Confirmed { snapshot_id: None }))
    );
    assert_eq!(server.unfollow_batch_calls.len(), 2);
    assert_eq!(server.unfollow_batch_calls[0].len(), 40);
    assert_eq!(server.unfollow_batch_calls[1].len(), 5);
    assert!(server.playlists.values().all(|pl| !pl.followed));

    // Compensating undo also batches 45 FollowPlaylist steps into 40 + 5.
    let undo_plan =
        compile_undo_plan("p_undo_unfollow_45", &run, &plan).expect("compile undo unfollow");
    assert_eq!(undo_plan.steps.len(), 45);
    assert_eq!(undo_plan.accounting.estimated_api_calls, 2);
    let mut undo_run = RunRecord::new("run_undo_unfollow_45", &undo_plan);
    block_on(execute_or_resume_plan(
        &mut undo_run,
        &undo_plan,
        &mut server,
    ))
    .expect("batched follow undo must succeed");
    assert_eq!(undo_run.status, RunStatus::Completed);
    assert_eq!(server.follow_batch_calls.len(), 2);
    assert_eq!(server.follow_batch_calls[0].len(), 40);
    assert_eq!(server.follow_batch_calls[1].len(), 5);
    assert!(server.playlists.values().all(|pl| pl.followed));
}

#[test]
fn remove_occurrences_rejects_unknown_occ_and_compiles_noop_when_empty() {
    let pl_record = make_playlist_record("pl_noop", "Noop", Some("snap_1".to_owned()));
    let occs = vec![make_track_occ(0, "t0", true, 1), make_unavailable_occ(1)];

    // Unknown occurrence ID -> ENotFound.
    let unknown: HashSet<String> = ["v1/404".to_owned()].into_iter().collect();
    let err = compile_remove_occurrences_plan(
        "p_rm_unknown",
        &pl_record,
        &occs,
        &unknown,
        OrphanPolicy::Forbid,
    )
    .expect_err("unknown occ ID must return ENotFound");
    assert_eq!(err.code, ErrorCode::ENotFound);

    // Empty remove_occ_ids -> 0-step no-op plan with estimated_api_calls == 0.
    let empty_plan = compile_remove_occurrences_plan(
        "p_rm_empty",
        &pl_record,
        &occs,
        &HashSet::new(),
        OrphanPolicy::Forbid,
    )
    .expect("empty remove set must compile a 0-step no-op plan");
    assert!(empty_plan.steps.is_empty());
    assert_eq!(empty_plan.accounting.estimated_api_calls, 0);
    assert_eq!(empty_plan.accounting.source_removals, 0);

    let mut server = FakeSpotifyServer::default();
    let mut run = RunRecord::new("run_rm_empty", &empty_plan);
    block_on(execute_or_resume_plan(&mut run, &empty_plan, &mut server))
        .expect("0-step no-op plan must complete without calling API");
    assert_eq!(run.status, RunStatus::Completed);
    assert_eq!(server.delete_calls, 0);

    // Selecting only an unavailable slot also compiles a 0-step no-op plan.
    let only_unavail: HashSet<String> = ["v1/1".to_owned()].into_iter().collect();
    let unavail_plan = compile_remove_occurrences_plan(
        "p_rm_unavail_only",
        &pl_record,
        &occs,
        &only_unavail,
        OrphanPolicy::Forbid,
    )
    .expect("unavailable-only remove set must compile a 0-step no-op plan");
    assert!(unavail_plan.steps.is_empty());
    assert_eq!(unavail_plan.accounting.estimated_api_calls, 0);
}
