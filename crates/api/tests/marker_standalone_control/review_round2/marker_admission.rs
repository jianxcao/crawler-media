use super::{
    ControllableFingerprint, create_tv_marker_job, episode_admission::seed_tv_library_and_show,
    insert_file_in_root, insert_media_row, post_json, state_with_gated_tracks, test_state,
};
use api::probe_manager::{ProbeUnit, policy::ProbeRequestOrigin};
use axum::http::StatusCode;
use domain::{LedgerId, MediaKind, UnitKey};
use serde_json::json;
use std::{sync::atomic::Ordering, time::Duration};
use store::ProbeJobUnitSpec;

async fn wait_for_capture(store: &api::Store, job: &str) {
    loop {
        if store
            .list_fingerprint_attempts_for_job(job)
            .unwrap()
            .iter()
            .any(|a| a.status == "succeeded")
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_automatic_wait_releases_worker_before_unrelated_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("tv");
    std::fs::create_dir_all(&root).unwrap();
    let env = state_with_gated_tracks(dir.path(), root.join("blocked.mkv"));
    let state = &env.state;
    let store = state.store();
    let app = api::router(state.clone());
    let (lib, media) = seed_tv_library_and_show(&store, &root, "Priority", true);
    let (blocked, _) = insert_file_in_root(
        &store,
        &root,
        "blocked.mkv",
        media,
        UnitKey::new(1, 1),
        false,
    );
    let (automatic, _) =
        insert_file_in_root(&store, &root, "auto.mkv", media, UnitKey::new(1, 2), true);
    let (explicit, _) =
        insert_file_in_root(&store, &root, "manual.mkv", media, UnitKey::new(1, 3), true);
    let request = |id| {
        let row = store.file_coverage_by_id(id).unwrap().unwrap();
        state
            .probe
            .request_probe(&row, ProbeRequestOrigin::Detail)
            .unwrap()
    };
    state.probe.try_start_workers();
    request(blocked);
    env.entered_rx.recv_timeout(Duration::from_secs(4)).unwrap();
    request(automatic);
    let waiting = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(unit) = store
                .active_probe_unit_for_ledger(&automatic.to_string())
                .unwrap()
                && unit.status == "running"
                && unit.sampling_plan_json.is_some()
            {
                break unit.job_id;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("automatic capture did not reach the priority gate");
    let (status, receipt) = post_json(
        &app,
        &format!("/api/v1/libraries/{lib}/items/{media}/markers/detect"),
        json!({"season":1, "episode":3, "file_id":explicit.to_string(),"mode":"recapture"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let manual = receipt["job"]["id"].as_str().unwrap();
    // The automatic unit still holds the default single-worker slot.
    assert!(
        tokio::time::timeout(Duration::from_millis(150), wait_for_capture(&store, manual))
            .await
            .is_err()
    );
    let (status, cancel) = post_json(
        &app,
        "/api/v1/probe/fingerprint/cancel",
        json!({"file_id":automatic.to_string(),"include_running":true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cancel["aborted_running"], 1);
    let progressed =
        tokio::time::timeout(Duration::from_secs(3), wait_for_capture(&store, manual)).await;
    let still_blocked = store.get_file_meta(&blocked.to_string()).unwrap().is_none();
    env.release.store(true, Ordering::Release);
    state.probe.shutdown_workers().await.unwrap();
    assert!(still_blocked);
    progressed.expect("cancelled automatic capture retained the only fingerprint worker");
    assert_eq!(
        store.get_probe_job(&waiting).unwrap().unwrap().status,
        "cancelled"
    );
    assert!(
        store
            .list_fingerprint_attempts_for_job(&waiting)
            .unwrap()
            .is_empty()
    );
}

fn target(store: &api::Store, id: LedgerId) -> ProbeUnit {
    ProbeUnit {
        row: store.file_coverage_by_id(id).unwrap().unwrap(),
        kind: MediaKind::Tv,
        force_fingerprint: true,
        reuse_fingerprint_cache: false,
        overwrite_markers: true,
        reuse_media_info_cache: true,
        marker_refresh_id: None,
        job_id: None,
    }
}

#[test]
fn stale_season_scope_rejects_entire_batch_before_reservation() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let store = state.store();
    let (_, media, files, _) =
        super::super::seed_tv_library_and_episodes(&store, dir.path(), &[1, 2], false);
    let current = target(&store, files[0]);
    let stale = target(&store, files[1]);
    let mut version = stale.clone();
    version.row.file.version.revision += 1;
    let mut coverage = stale.clone();
    coverage.row.units = vec![UnitKey::new(1, 3)];
    let mut owner = stale.clone();
    owner.row.file.library_id = domain::LibraryId::new();
    for invalid in [version, coverage, owner] {
        assert_eq!(
            state
                .probe
                .enqueue_marker_refresh(vec![current.clone(), invalid]),
            0
        );
    }
    let other = insert_media_row(&store, MediaKind::Tv, "Other");
    store.rebind_scanned_ledger(files[1], other).unwrap();
    assert_eq!(
        state
            .probe
            .enqueue_marker_refresh(vec![current.clone(), stale]),
        0
    );
    assert!(
        store
            .latest_marker_refresh_for_season(&media.to_string(), 1)
            .unwrap()
            .is_none()
    );
    assert_eq!(state.probe.enqueue_marker_refresh(vec![current]), 1);
}

#[test]
fn rebind_retires_queued_marker_work_without_losing_history() {
    for scanned in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), ControllableFingerprint::fast());
        let store = state.store();
        let (_, media, files, _) =
            super::super::seed_tv_library_and_episodes(&store, dir.path(), &[1], false);
        let other = insert_media_row(&store, MediaKind::Tv, "Other");
        let file = files[0];
        let id = file.to_string();
        let old = target(&store, file);
        let version = old.row.file.version.clone();
        assert_eq!(state.probe.enqueue_marker_refresh(vec![old]), 1);
        let job = store
            .active_probe_unit_for_ledger(&id)
            .unwrap()
            .unwrap()
            .job_id;
        store.rebind_scanned_ledger(file, media).unwrap();
        assert!(store.is_probe_unit_active(&job, &id).unwrap());
        if scanned {
            store.rebind_scanned_ledger(file, other).unwrap();
        } else {
            store
                .reassign_files(
                    &store::library_write::ReassignFiles {
                        files: vec![(file, version.clone())],
                        from: media,
                        to: other,
                        expected_media_revision: store.media_revision(media).unwrap().unwrap(),
                    },
                    10,
                )
                .unwrap();
        }
        assert!(
            !store
                .start_probe_unit(&job, &id, store::ProbeDispatchStage::Metadata)
                .unwrap()
        );
        let receipt = store.get_probe_job(&job).unwrap().unwrap();
        assert_eq!(receipt.status, "cancelled");
        assert_eq!(receipt.completed, 1);
        assert_eq!(store.probe_job_units(&job).unwrap()[0].status, "cancelled");
        assert_eq!(target(&store, file).row.file.version, version);
        create_tv_marker_job(
            &store,
            "new-job",
            "marker_refresh",
            other,
            "new-scope",
            &[file],
        );
        assert!(
            store
                .start_probe_unit("new-job", &id, store::ProbeDispatchStage::Metadata)
                .unwrap()
        );
    }
}

#[test]
fn marker_job_cannot_reserve_a_rebound_file_for_its_previous_media() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let store = state.store();
    let (_, media, files, _) =
        super::super::seed_tv_library_and_episodes(&store, dir.path(), &[1, 2], false);
    let other = insert_media_row(&store, MediaKind::Tv, "Other");
    store.rebind_scanned_ledger(files[1], other).unwrap();
    let ids: Vec<_> = files.iter().map(ToString::to_string).collect();
    let specs: Vec<_> = ids
        .iter()
        .map(|ledger_id| ProbeJobUnitSpec {
            ledger_id,
            kind: "tv",
            force_fingerprint: true,
            overwrite_markers: true,
            reuse_fingerprint_cache: false,
            reuse_media_info_cache: true,
        })
        .collect();
    assert!(
        !store
            .create_probe_job(
                "old-job",
                "marker_refresh",
                &media.to_string(),
                Some(1),
                "scope",
                &specs
            )
            .unwrap()
    );
    assert!(store.get_probe_job("old-job").unwrap().is_none());
    assert!(
        store
            .active_probe_unit_for_ledger(&ids[0])
            .unwrap()
            .is_none()
    );
}
