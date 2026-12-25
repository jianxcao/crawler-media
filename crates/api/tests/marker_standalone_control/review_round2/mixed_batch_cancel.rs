//! Round 7 Item 7 regressions: scoped cancellation preserves out-of-scope units in
//! mixed-library and multi-file `marker_refresh` batches while whole-batch cancel cancels all.

use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::http::StatusCode;
use domain::UnitKey;
use serde_json::json;

use super::super::{ControllableFingerprint, common, test_state};
use super::{
    create_tv_marker_job, get_markers_json, insert_file_in_root, post_json,
    seed_two_libraries_shared_tv, wait_job_terminal,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn library_scoped_cancel_preserves_other_library_unit_in_shared_marker_refresh_batch() {
    let dir = tempfile::tempdir().unwrap();
    let fp = ControllableFingerprint::fast();
    let state = test_state(dir.path(), fp.clone());
    let app = api::router(state.clone());
    let (lib_a, _lib_b, shared, fid_a, fid_b) =
        seed_two_libraries_shared_tv(&state.store(), dir.path(), true);

    let units: Vec<_> = [fid_a, fid_b]
        .into_iter()
        .map(|fid| api::probe_manager::ProbeUnit {
            row: state.store().file_coverage_by_id(fid).unwrap().unwrap(),
            kind: domain::MediaKind::Tv,
            force_fingerprint: true,
            reuse_fingerprint_cache: false,
            overwrite_markers: true,
            reuse_media_info_cache: false,
            marker_refresh_id: None,
            job_id: None,
        })
        .collect();
    assert_eq!(
        state
            .probe
            .enqueue_forced_item_refresh_for_test(units)
            .unwrap(),
        2
    );

    let unit_a = state
        .store()
        .latest_probe_unit_for_ledger(&fid_a.to_string())
        .unwrap()
        .expect("unit A");
    let unit_b = state
        .store()
        .latest_probe_unit_for_ledger(&fid_b.to_string())
        .unwrap()
        .expect("unit B");
    assert_eq!(unit_a.job_id, unit_b.job_id, "shared marker_refresh batch");
    let shared_job_id = unit_a.job_id.clone();

    let cancel_body = json!({
        "library_id": lib_a,
        "media_id": shared.to_string(),
        "season": 1,
        "file_id": fid_a.to_string(),
        "include_running": true
    });
    let (st_c1, c1) = post_json(
        &app,
        "/api/v1/probe/fingerprint/cancel",
        cancel_body.clone(),
    )
    .await;
    assert_eq!(st_c1, StatusCode::OK, "{c1}");
    assert_eq!(c1["cancelled_units"], 1, "{c1}");
    assert_eq!(c1["aborted_running"], 0, "{c1}");

    let units_after = state.store().probe_job_units(&shared_job_id).unwrap();
    let ua = units_after
        .iter()
        .find(|u| u.ledger_id == fid_a.to_string())
        .unwrap();
    let ub = units_after
        .iter()
        .find(|u| u.ledger_id == fid_b.to_string())
        .unwrap();
    assert_eq!(ua.status, "cancelled");
    assert_eq!(ub.status, "queued");

    let (st_c2, c2) = post_json(&app, "/api/v1/probe/fingerprint/cancel", cancel_body).await;
    assert_eq!(st_c2, StatusCode::OK, "{c2}");
    assert_eq!(c2["cancelled_units"], 0, "{c2}");

    state.probe.try_start_workers();
    let terminal = wait_job_terminal(&state.store(), &shared_job_id).await;
    assert_eq!(terminal.status, "succeeded");
    let captured = fp.captured_paths.lock().clone();
    assert!(captured.iter().any(|p| p.ends_with("Shared.S01E01.B.mkv")));
    assert!(!captured.iter().any(|p| p.ends_with("Shared.S01E01.A.mkv")));
    state.probe.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn library_scoped_cancel_does_not_abort_running_other_library_unit_in_same_batch() {
    let dir = tempfile::tempdir().unwrap();
    let (fp, entered_rx) = ControllableFingerprint::blocking();
    let state = test_state(dir.path(), fp.clone());
    let app = api::router(state.clone());
    let (lib_a, _lib_b, shared, fid_a, fid_b) =
        seed_two_libraries_shared_tv(&state.store(), dir.path(), true);

    // Put both files in one marker_refresh where B is already running in fingerprint stage
    // and A is queued in fingerprint stage.
    let job_id = "mixed-running-b-job";
    let fid_a_s = fid_a.to_string();
    let fid_b_s = fid_b.to_string();
    assert!(
        state
            .store()
            .create_probe_job(
                job_id,
                "marker_refresh",
                &shared.to_string(),
                Some(1),
                &format!("marker_refresh:{shared}:1"),
                &[
                    store::ProbeJobUnitSpec {
                        ledger_id: &fid_b_s,
                        kind: "tv",
                        force_fingerprint: true,
                        reuse_fingerprint_cache: false,
                        overwrite_markers: true,
                        reuse_media_info_cache: true,
                    },
                    store::ProbeJobUnitSpec {
                        ledger_id: &fid_a_s,
                        kind: "tv",
                        force_fingerprint: true,
                        reuse_fingerprint_cache: false,
                        overwrite_markers: true,
                        reuse_media_info_cache: true,
                    },
                ],
            )
            .unwrap()
    );
    state.probe.try_start_workers();
    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("unit B must enter fingerprint capture");

    let (st_c, c) = post_json(
        &app,
        "/api/v1/probe/fingerprint/cancel",
        json!({
            "library_id": lib_a,
            "media_id": shared.to_string(),
            "season": 1,
            "file_id": fid_a_s,
            "include_running": true
        }),
    )
    .await;
    assert_eq!(st_c, StatusCode::OK, "{c}");
    assert_eq!(c["cancelled_units"], 1, "{c}");
    assert_eq!(c["aborted_running"], 0, "must not abort running B: {c}");

    fp.block_capture.store(false, Ordering::Release);
    let terminal = wait_job_terminal(&state.store(), job_id).await;
    assert_eq!(terminal.status, "succeeded");
    let captured = fp.captured_paths.lock().clone();
    assert!(captured.iter().any(|p| p.ends_with("Shared.S01E01.B.mkv")));
    assert!(!captured.iter().any(|p| p.ends_with("Shared.S01E01.A.mkv")));
    state.probe.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn library_scoped_cancel_supports_same_library_file_scope_and_explicit_whole_batch_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let fp = ControllableFingerprint::fast();
    let state = test_state(dir.path(), fp.clone());
    let app = api::router(state.clone());
    let root = dir.path().join("tv-single");
    std::fs::create_dir_all(&root).unwrap();
    let (lib_id, media_id) =
        super::episode_admission::seed_tv_library_and_show(&state.store(), &root, "TwoEp", false);
    let (f1, _) = insert_file_in_root(
        &state.store(),
        &root,
        "TwoEp.S01E01.mkv",
        media_id,
        UnitKey::new(1, 1),
        true,
    );
    let (f2, _) = insert_file_in_root(
        &state.store(),
        &root,
        "TwoEp.S01E02.mkv",
        media_id,
        UnitKey::new(1, 2),
        true,
    );

    // 1) File-scoped cancel in same-library batch preserves sibling f2.
    let units: Vec<_> = [f1, f2]
        .into_iter()
        .map(|fid| api::probe_manager::ProbeUnit {
            row: state.store().file_coverage_by_id(fid).unwrap().unwrap(),
            kind: domain::MediaKind::Tv,
            force_fingerprint: true,
            reuse_fingerprint_cache: false,
            overwrite_markers: true,
            reuse_media_info_cache: false,
            marker_refresh_id: None,
            job_id: None,
        })
        .collect();
    assert_eq!(
        state
            .probe
            .enqueue_forced_item_refresh_for_test(units)
            .unwrap(),
        2
    );
    let job1 = state
        .store()
        .latest_probe_unit_for_ledger(&f1.to_string())
        .unwrap()
        .unwrap()
        .job_id;
    let (st_cf, cf) = post_json(
        &app,
        "/api/v1/probe/fingerprint/cancel",
        json!({
            "library_id": lib_id,
            "media_id": media_id.to_string(),
            "season": 1,
            "file_id": f1.to_string(),
            "include_running": true
        }),
    )
    .await;
    assert_eq!(st_cf, StatusCode::OK, "{cf}");
    assert_eq!(cf["cancelled_units"], 1, "{cf}");
    let units1 = state.store().probe_job_units(&job1).unwrap();
    assert_eq!(
        units1
            .iter()
            .find(|u| u.ledger_id == f1.to_string())
            .unwrap()
            .status,
        "cancelled"
    );
    assert_eq!(
        units1
            .iter()
            .find(|u| u.ledger_id == f2.to_string())
            .unwrap()
            .status,
        "queued"
    );

    // 2) Explicit whole-batch cancel cancels remaining units and terminalizes job as cancelled.
    let (st_all, all) = post_json(
        &app,
        "/api/v1/probe/fingerprint/cancel",
        json!({
            "library_id": lib_id,
            "media_id": media_id.to_string(),
            "season": 1,
            "include_running": true
        }),
    )
    .await;
    assert_eq!(st_all, StatusCode::OK, "{all}");
    assert_eq!(all["cancelled_units"], 1, "{all}");
    assert_eq!(
        state.store().get_probe_job(&job1).unwrap().unwrap().status,
        "cancelled"
    );
    state.probe.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_aborts_only_exact_cancelled_job_unit_pairs_and_preserves_newer_job_on_same_file() {
    use std::sync::{Arc, mpsc};

    let dir = tempfile::tempdir().unwrap();
    let (fp, entered_rx) = ControllableFingerprint::blocking();
    let (tx_committed, rx_committed) = mpsc::channel::<()>();
    let (tx_release, rx_release) = mpsc::channel::<()>();
    let rx_release = Arc::new(parking_lot::Mutex::new(Some(rx_release)));
    let state = test_state(dir.path(), fp.clone()).with_fingerprint_cancel_after_write_barrier(
        Arc::new(move || {
            let _ = tx_committed.send(());
            if let Some(rx) = rx_release.lock().take() {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
        }),
    );
    let app = api::router(state.clone());
    let root = dir.path().join("tv-precision");
    std::fs::create_dir_all(&root).unwrap();
    let (lib_id, media_id) = super::episode_admission::seed_tv_library_and_show(
        &state.store(),
        &root,
        "PrecisionShow",
        false,
    );
    let (file_id, _) = insert_file_in_root(
        &state.store(),
        &root,
        "PrecisionShow.S01E01.mkv",
        media_id,
        UnitKey::new(1, 1),
        true,
    );
    let fid = file_id.to_string();

    // Pause standalone fingerprint queue so old job A stays queued & undispatched.
    let (st_pause, _) = post_json(&app, "/api/v1/probe/fingerprint/pause", json!({})).await;
    assert_eq!(st_pause, StatusCode::OK);

    let job_a = "old-queued-job-a";
    assert!(
        state
            .store()
            .create_probe_job(
                job_a,
                "fingerprint_probe",
                &media_id.to_string(),
                Some(1),
                &format!("fp:{lib_id}:{fid}:old"),
                &[store::ProbeJobUnitSpec {
                    ledger_id: &fid,
                    kind: "tv",
                    force_fingerprint: true,
                    reuse_fingerprint_cache: false,
                    overwrite_markers: true,
                    reuse_media_info_cache: true,
                }],
            )
            .unwrap()
    );
    state.probe.try_start_workers();

    // Start cancelling old job A; it will pause right after SQLite commit and before aborting controls.
    let app_cancel = app.clone();
    let fid_cancel = fid.clone();
    let lib_cancel = lib_id.clone();
    let cancel_task = tokio::spawn(async move {
        post_json(
            &app_cancel,
            "/api/v1/probe/fingerprint/cancel",
            json!({
                "library_id": lib_cancel,
                "file_id": fid_cancel,
                "include_running": true
            }),
        )
        .await
    });

    tokio::task::spawn_blocking(move || rx_committed.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("cancel tx must commit before explicit detect B");

    // Create explicit pause-exempt detection job B for the SAME file_id while cancel is between tx & abort.
    let (st_b, body_b) = post_json(
        &app,
        &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect"),
        json!({ "season": 1, "file_id": fid, "mode": "recapture" }),
    )
    .await;
    assert_eq!(st_b, StatusCode::OK, "{body_b}");
    let job_b = body_b["job"]["id"].as_str().expect("job_b id").to_string();
    assert_ne!(job_b, job_a);

    // Wait until B is actively running inside fake capture.
    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("job B must enter fake capture before cancel releases");

    // Release cancel handler to finish aborting matching controls.
    tx_release.send(()).unwrap();
    let (st_c, cancel_resp) = cancel_task.await.unwrap();
    assert_eq!(st_c, StatusCode::OK, "{cancel_resp}");
    assert_eq!(cancel_resp["cancelled_units"], 1, "{cancel_resp}");
    assert_eq!(
        cancel_resp["aborted_running"], 0,
        "cancel of old queued job A must NOT abort running new job B on same file_id: {cancel_resp}"
    );
    assert_eq!(
        state.store().get_probe_job(job_a).unwrap().unwrap().status,
        "cancelled"
    );

    // Unblock fake capture -> job B must complete with succeeded (never aborted).
    fp.block_capture.store(false, Ordering::Release);
    let term_b = wait_job_terminal(&state.store(), &job_b).await;
    assert_eq!(
        term_b.status, "succeeded",
        "newer explicit job B must finish succeeded: {term_b:?}"
    );

    // Controls: running job cancelled with include_running=false is NOT aborted; with include_running=true IS aborted.
    let (fp2, entered_rx2) = ControllableFingerprint::blocking();
    let ctrl_dir = dir.path().join("ctrl");
    std::fs::create_dir_all(&ctrl_dir).unwrap();
    let state2 = test_state(&ctrl_dir, fp2.clone());
    let app2 = api::router(state2.clone());
    let root2 = ctrl_dir.join("tv");
    std::fs::create_dir_all(&root2).unwrap();
    let (lib2, media2) = super::episode_admission::seed_tv_library_and_show(
        &state2.store(),
        &root2,
        "CtrlShow",
        false,
    );
    let (f2_a, _) = insert_file_in_root(
        &state2.store(),
        &root2,
        "CtrlShow.S01E01.mkv",
        media2,
        UnitKey::new(1, 1),
        true,
    );
    let (f2_b, _) = insert_file_in_root(
        &state2.store(),
        &root2,
        "CtrlShow.S01E02.mkv",
        media2,
        UnitKey::new(1, 2),
        true,
    );
    let job_ctrl = "running-ctrl-job";
    assert!(
        state2
            .store()
            .create_probe_job(
                job_ctrl,
                "fingerprint_probe",
                &media2.to_string(),
                Some(1),
                &format!("fp:{lib2}:ctrl"),
                &[
                    store::ProbeJobUnitSpec {
                        ledger_id: &f2_a.to_string(),
                        kind: "tv",
                        force_fingerprint: true,
                        reuse_fingerprint_cache: false,
                        overwrite_markers: true,
                        reuse_media_info_cache: true,
                    },
                    store::ProbeJobUnitSpec {
                        ledger_id: &f2_b.to_string(),
                        kind: "tv",
                        force_fingerprint: true,
                        reuse_fingerprint_cache: false,
                        overwrite_markers: true,
                        reuse_media_info_cache: true,
                    },
                ],
            )
            .unwrap()
    );
    state2.probe.try_start_workers();
    tokio::task::spawn_blocking(move || entered_rx2.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("ctrl unit A must enter capture");

    // include_running=false on running unit A -> 0 cancelled, 0 aborted.
    let (st_no, no_resp) = post_json(
        &app2,
        "/api/v1/probe/fingerprint/cancel",
        json!({ "library_id": lib2, "file_id": f2_a.to_string(), "include_running": false }),
    )
    .await;
    assert_eq!(st_no, StatusCode::OK, "{no_resp}");
    assert_eq!(no_resp["cancelled_units"], 0, "{no_resp}");
    assert_eq!(no_resp["aborted_running"], 0, "{no_resp}");

    // include_running=true on running unit A -> 1 cancelled, 1 aborted; sibling f2_b stays active and finishes.
    let (st_yes, yes_resp) = post_json(
        &app2,
        "/api/v1/probe/fingerprint/cancel",
        json!({ "library_id": lib2, "file_id": f2_a.to_string(), "include_running": true }),
    )
    .await;
    assert_eq!(st_yes, StatusCode::OK, "{yes_resp}");
    assert_eq!(yes_resp["cancelled_units"], 1, "{yes_resp}");
    assert_eq!(yes_resp["aborted_running"], 1, "{yes_resp}");

    fp2.block_capture.store(false, Ordering::Release);
    let term_ctrl = wait_job_terminal(&state2.store(), job_ctrl).await;
    let units = state2.store().probe_job_units(job_ctrl).unwrap();
    assert_eq!(
        units
            .iter()
            .find(|u| u.ledger_id == f2_a.to_string())
            .unwrap()
            .status,
        "cancelled"
    );
    assert_eq!(
        units
            .iter()
            .find(|u| u.ledger_id == f2_b.to_string())
            .unwrap()
            .status,
        "succeeded",
        "sibling unit f2_b in same job must be preserved and succeed: {term_ctrl:?}"
    );

    state.probe.shutdown_workers().await.unwrap();
    state2.probe.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_job_tracks_only_visible_active_units() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let app = api::router(state.clone());
    let (lib_a, lib_b, shared, fid_a, fid_b) =
        seed_two_libraries_shared_tv(&state.store(), dir.path(), true);
    let (_uid, member_token) = common::create_member(&app, "mixed-active-member").await;
    let url_a = format!("/api/v1/libraries/{lib_a}/items/{shared}/markers?season=1");
    let url_b = format!("/api/v1/libraries/{lib_b}/items/{shared}/markers?season=1");

    // Seed an older terminal single-library job in Library A to verify an active mixed batch
    // does not surface that stale terminal job summary as the active phase.
    create_tv_marker_job(
        &state.store(),
        "stale-terminal-a",
        "marker_refresh",
        shared,
        &format!("stale-a:{shared}:1"),
        &[fid_a],
    );
    let (st_ca, ca) = post_json(
        &app,
        "/api/v1/probe/fingerprint/cancel",
        json!({
            "library_id": lib_a,
            "media_id": shared.to_string(),
            "season": 1,
            "include_running": true
        }),
    )
    .await;
    assert_eq!(st_ca, StatusCode::OK, "{ca}");
    assert_eq!(
        state
            .store()
            .get_probe_job("stale-terminal-a")
            .unwrap()
            .unwrap()
            .status,
        "cancelled"
    );

    // Enqueue mixed-library marker_refresh batch containing both A and B.
    let units: Vec<_> = [fid_a, fid_b]
        .into_iter()
        .map(|fid| api::probe_manager::ProbeUnit {
            row: state.store().file_coverage_by_id(fid).unwrap().unwrap(),
            kind: domain::MediaKind::Tv,
            force_fingerprint: true,
            reuse_fingerprint_cache: false,
            overwrite_markers: true,
            reuse_media_info_cache: false,
            marker_refresh_id: None,
            job_id: None,
        })
        .collect();
    assert_eq!(
        state
            .probe
            .enqueue_forced_item_refresh_for_test(units)
            .unwrap(),
        2
    );

    // 1) Normal member GET Library A -> active=true, job=null, episodes has only A's file.
    let (st_a1, body_a1) = get_markers_json(&app, &url_a, &member_token).await;
    assert_eq!(st_a1, StatusCode::OK, "{body_a1}");
    assert_eq!(body_a1["data"]["active"], true, "{body_a1}");
    assert!(
        body_a1["data"]["job"].is_null(),
        "active mixed batch must not leak cross-library job or stale terminal job: {body_a1}"
    );
    let eps_a1 = body_a1["data"]["episodes"].as_array().unwrap();
    assert_eq!(eps_a1.len(), 1, "{body_a1}");
    assert_eq!(eps_a1[0]["file_id"], fid_a.to_string());
    assert_eq!(eps_a1[0]["detection"]["status"], "queued");

    // 2) Admin cancels A's file -> A becomes active=false while B admin still sees active=true.
    let (st_c, c) = post_json(
        &app,
        "/api/v1/probe/fingerprint/cancel",
        json!({
            "library_id": lib_a,
            "media_id": shared.to_string(),
            "season": 1,
            "file_id": fid_a.to_string(),
            "include_running": true
        }),
    )
    .await;
    assert_eq!(st_c, StatusCode::OK, "{c}");
    assert_eq!(c["cancelled_units"], 1, "{c}");

    let (st_a2, body_a2) = get_markers_json(&app, &url_a, &member_token).await;
    assert_eq!(st_a2, StatusCode::OK, "{body_a2}");
    assert_eq!(body_a2["data"]["active"], false, "{body_a2}");
    assert_eq!(
        body_a2["data"]["episodes"][0]["detection"]["status"],
        "cancelled"
    );

    let (st_b, body_b) = get_markers_json(&app, &url_b, "management-secret").await;
    assert_eq!(st_b, StatusCode::OK, "{body_b}");
    assert_eq!(body_b["data"]["active"], true, "{body_b}");
    assert!(body_b["data"]["job"].is_null(), "{body_b}");
    let eps_b = body_b["data"]["episodes"].as_array().unwrap();
    assert_eq!(eps_b.len(), 1, "{body_b}");
    assert_eq!(eps_b[0]["file_id"], fid_b.to_string());
    assert_eq!(eps_b[0]["detection"]["status"], "queued");

    // 3) Only-B queued control: A must return active=false from the very first GET.
    let dir2 = tempfile::tempdir().unwrap();
    let state2 = test_state(dir2.path(), ControllableFingerprint::fast());
    let app2 = api::router(state2.clone());
    let (lib_a2, _lib_b2, shared2, _fid_a2, fid_b2) =
        seed_two_libraries_shared_tv(&state2.store(), dir2.path(), true);
    let (_uid2, member_token2) = common::create_member(&app2, "mixed-only-b-member").await;
    create_tv_marker_job(
        &state2.store(),
        "only-b-queued",
        "marker_refresh",
        shared2,
        &format!("only-b:{shared2}:1"),
        &[fid_b2],
    );
    let url_a2 = format!("/api/v1/libraries/{lib_a2}/items/{shared2}/markers?season=1");
    let (st_only_b, body_only_b) = get_markers_json(&app2, &url_a2, &member_token2).await;
    assert_eq!(st_only_b, StatusCode::OK, "{body_only_b}");
    assert_eq!(body_only_b["data"]["active"], false, "{body_only_b}");
    assert!(body_only_b["data"]["job"].is_null(), "{body_only_b}");

    state.probe.shutdown_workers().await.unwrap();
    state2.probe.shutdown_workers().await.unwrap();
}
