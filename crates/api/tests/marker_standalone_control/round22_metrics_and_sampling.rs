//! Round 22 Diagnostics Items 2 & 3 TDD:
//! - Item 2: `input_bytes` & `measurement_complete` strictly computed from actual capture metrics.
//! - Item 3: terminal job `sampling_mode` read from persisted plan only (never global fallback).

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::{
    ControllableFingerprint, common, seed_tv_library_and_episodes, test_state,
    wait_season_markers_done,
};

async fn run_three_ep_detect_and_read_metrics(
    fp: Arc<ControllableFingerprint>,
) -> (
    Value,
    usize,
    tempfile::TempDir,
    api::ApiState,
    String,
    domain::MediaId,
) {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let state = test_state(dir.path(), fp.clone());
    state.probe.try_start_workers();
    let app = api::router(state.clone());
    let (lib_id, media_id, _ep_ids, _) =
        seed_tv_library_and_episodes(&state.store(), dir.path(), &[1, 2, 3], false);

    let detect = app
        .clone()
        .oneshot(common::request(
            "POST",
            &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect"),
            Some("management-secret"),
            json!({ "season": 1, "mode": "recapture" }),
        ))
        .await
        .unwrap();
    assert_eq!(detect.status(), StatusCode::OK);
    let diag = wait_season_markers_done(&app, &lib_id, media_id).await;
    let captures = fp.captured_paths.lock().len();
    state.probe.shutdown_workers().await.unwrap();
    (diag, captures, dir, state, lib_id, media_id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detect_metrics_aggregate_input_bytes_and_completeness_from_actual_captures() {
    // 1. All 6 captures return unknown bytes & measurement_complete=false -> (null, false).
    let (diag_unknown, cap1, _, _, _, _) =
        run_three_ep_detect_and_read_metrics(ControllableFingerprint::with_metrics(|_| {
            (None, false)
        }))
        .await;
    assert_eq!(cap1, 6, "3 episodes must execute 6 captures");
    assert_eq!(
        diag_unknown["job"]["metrics"],
        json!({ "input_bytes": null, "measurement_complete": false }),
        "all unknown captures must report (null, false): {}",
        diag_unknown["job"]
    );

    // 2. 3x 64B complete + 3x unknown -> (null, false) (must NOT report partial 192, true).
    let (diag_mixed, cap2, _, _, _, _) =
        run_three_ep_detect_and_read_metrics(ControllableFingerprint::with_metrics(|seq| {
            if seq < 3 {
                (Some(64), true)
            } else {
                (None, false)
            }
        }))
        .await;
    assert_eq!(cap2, 6);
    assert_eq!(
        diag_mixed["job"]["metrics"],
        json!({ "input_bytes": null, "measurement_complete": false }),
        "partial known captures must report (null, false): {}",
        diag_mixed["job"]
    );

    // 3. All 6 captures 64B complete -> (384, true) (pcm_bytes must not be mixed in).
    let (diag_complete, cap3, _, _, _, _) =
        run_three_ep_detect_and_read_metrics(ControllableFingerprint::with_metrics(|_| {
            (Some(64), true)
        }))
        .await;
    assert_eq!(cap3, 6);
    assert_eq!(
        diag_complete["job"]["metrics"],
        json!({ "input_bytes": 384, "measurement_complete": true }),
        "all complete 64B captures must report (384, true): {}",
        diag_complete["job"]
    );

    // 4. Known 0 bytes & complete -> (0, true).
    let (diag_zero, cap4, _, _, _, _) =
        run_three_ep_detect_and_read_metrics(ControllableFingerprint::with_metrics(|_| {
            (Some(0), true)
        }))
        .await;
    assert_eq!(cap4, 6);
    assert_eq!(
        diag_zero["job"]["metrics"],
        json!({ "input_bytes": 0, "measurement_complete": true }),
        "known 0B complete captures must report (0, true): {}",
        diag_zero["job"]
    );

    // 5. Partial bytes marked measurement_complete=false on one attempt -> (null, false).
    let (diag_partial_flag, cap5, _, _, _, _) =
        run_three_ep_detect_and_read_metrics(ControllableFingerprint::with_metrics(|seq| {
            if seq < 5 {
                (Some(64), true)
            } else {
                (Some(64), false)
            }
        }))
        .await;
    assert_eq!(cap5, 6);
    assert_eq!(
        diag_partial_flag["job"]["metrics"],
        json!({ "input_bytes": null, "measurement_complete": false }),
        "known bytes with measurement_complete=false must report (null, false): {}",
        diag_partial_flag["job"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detect_metrics_cover_active_cache_only_missing_snapshot_and_empty_cancel() {
    // A. Cache-only hit after initial detect -> (0, true), AND reopened state without
    //    in-memory timing snapshot -> (null, false).
    let fp = ControllableFingerprint::with_metrics(|_| (Some(64), true));
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let state = test_state(dir.path(), fp.clone());
    state.probe.try_start_workers();
    let app = api::router(state.clone());
    let (lib_id, media_id, _ep_ids, _) =
        seed_tv_library_and_episodes(&state.store(), dir.path(), &[1, 2, 3], false);

    let first_req = app
        .clone()
        .oneshot(common::request(
            "POST",
            &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect"),
            Some("management-secret"),
            json!({ "season": 1, "mode": "recapture" }),
        ))
        .await
        .unwrap();
    assert_eq!(first_req.status(), StatusCode::OK);
    let first_diag = wait_season_markers_done(&app, &lib_id, media_id).await;
    assert_eq!(
        first_diag["job"]["metrics"],
        json!({ "input_bytes": 384, "measurement_complete": true })
    );
    let first_job_id = first_diag["job"]["id"].as_str().unwrap().to_string();
    fp.captured_paths.lock().clear();

    // Second run with mode=reuse_valid -> 0 physical captures, cache hits only -> (0, true)!
    let reuse_req = app
        .clone()
        .oneshot(common::request(
            "POST",
            &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect"),
            Some("management-secret"),
            json!({ "season": 1, "mode": "reuse_valid" }),
        ))
        .await
        .unwrap();
    assert_eq!(reuse_req.status(), StatusCode::OK);
    let deadline = Instant::now() + Duration::from_secs(5);
    let cache_diag = loop {
        let res = app
            .clone()
            .oneshot(common::request(
                "GET",
                &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1"),
                Some("management-secret"),
                Value::Null,
            ))
            .await
            .unwrap();
        let data = common::json_data(res).await;
        if data["active"] == false
            && data["job"]["status"] == "succeeded"
            && data["job"]["id"].as_str() != Some(first_job_id.as_str())
        {
            break data;
        }
        assert!(
            Instant::now() < deadline,
            "cache-only detect did not finish: {data}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert_eq!(
        fp.captured_paths.lock().len(),
        0,
        "cache-only run must do 0 physical captures"
    );
    assert_eq!(
        cache_diag["job"]["metrics"],
        json!({ "input_bytes": 0, "measurement_complete": true }),
        "cache-only hit must report (0, true): {}",
        cache_diag["job"]
    );
    state.probe.shutdown_workers().await.unwrap();
    drop(app);
    drop(state);

    // B. Reopen ApiState (no in-memory timing snapshot for terminal job) -> (null, false).
    let reopened = test_state(dir.path(), ControllableFingerprint::fast());
    let reopened_app = api::router(reopened);
    let no_snap_res = reopened_app
        .oneshot(common::request(
            "GET",
            &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1"),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    let no_snap = common::json_data(no_snap_res).await;
    assert_eq!(
        no_snap["job"]["metrics"],
        json!({ "input_bytes": null, "measurement_complete": false }),
        "missing timing snapshot must report (null, false): {}",
        no_snap["job"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detect_metrics_active_job_and_unmeasured_empty_attempts_stay_incomplete() {
    // 1. Active job mid-capture (first capture completes, second blocks) -> must NOT claim final total!
    let (fp, entered_rx) = ControllableFingerprint::blocking_with_metrics(|_| (Some(64), true));
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let state = test_state(dir.path(), fp.clone());
    state.probe.try_start_workers();
    let app = api::router(state.clone());
    let (lib_id, media_id, _ep_ids, _) =
        seed_tv_library_and_episodes(&state.store(), dir.path(), &[1, 2], false);

    let detect = app
        .clone()
        .oneshot(common::request(
            "POST",
            &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect"),
            Some("management-secret"),
            json!({ "season": 1, "mode": "recapture" }),
        ))
        .await
        .unwrap();
    assert_eq!(detect.status(), StatusCode::OK);
    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("capture did not start");

    let active_res = app
        .clone()
        .oneshot(common::request(
            "GET",
            &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1"),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    let active_diag = common::json_data(active_res).await;
    assert_eq!(active_diag["active"], true);
    assert_eq!(
        active_diag["job"]["metrics"],
        json!({ "input_bytes": null, "measurement_complete": false }),
        "active job must not declare final input_bytes: {}",
        active_diag["job"]
    );

    // Release capture and let it finish cleanly.
    fp.block_capture.store(false, Ordering::Release);
    let done = wait_season_markers_done(&app, &lib_id, media_id).await;
    assert_eq!(
        done["job"]["metrics"],
        json!({ "input_bytes": 256, "measurement_complete": true })
    );
    state.probe.shutdown_workers().await.unwrap();

    // 2. Queued then cancelled before any capture runs (empty attempts, 0 cache hits) -> (null, false).
    let dir2 = tempfile::tempdir_in("/tmp").unwrap();
    let state2 = test_state(dir2.path(), ControllableFingerprint::fast());
    let app2 = api::router(state2.clone());
    let (lib2, media2, _, _) =
        seed_tv_library_and_episodes(&state2.store(), dir2.path(), &[1, 2], false);
    let q = app2
        .clone()
        .oneshot(common::request(
            "POST",
            &format!("/api/v1/libraries/{lib2}/items/{media2}/markers/detect"),
            Some("management-secret"),
            json!({ "season": 1, "mode": "recapture" }),
        ))
        .await
        .unwrap();
    assert_eq!(q.status(), StatusCode::OK);
    let cancel = app2
        .clone()
        .oneshot(common::request(
            "POST",
            "/api/v1/probe/fingerprint/cancel",
            Some("management-secret"),
            json!({ "media_id": media2.to_string(), "season": 1, "include_running": true }),
        ))
        .await
        .unwrap();
    assert_eq!(cancel.status(), StatusCode::OK);
    let cancelled_res = app2
        .clone()
        .oneshot(common::request(
            "GET",
            &format!("/api/v1/libraries/{lib2}/items/{media2}/markers?season=1"),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    let cancelled_diag = common::json_data(cancelled_res).await;
    assert_eq!(cancelled_diag["job"]["status"], "cancelled");
    assert_eq!(
        cancelled_diag["job"]["metrics"],
        json!({ "input_bytes": null, "measurement_complete": false }),
        "cancelled empty-attempt job must report (null, false): {}",
        cancelled_diag["job"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_job_sampling_mode_comes_only_from_persisted_plan_not_global_setting() {
    // 1. Queue 2 episodes without starting workers -> cancel -> GET -> change global setting
    //    to full_window -> GET again -> both terminal GETs must return sampling_mode=null.
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let app = api::router(state.clone());
    let (lib_id, media_id, _, _) =
        seed_tv_library_and_episodes(&state.store(), dir.path(), &[1, 2], false);

    let detect = app
        .clone()
        .oneshot(common::request(
            "POST",
            &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect"),
            Some("management-secret"),
            json!({ "season": 1, "mode": "recapture" }),
        ))
        .await
        .unwrap();
    assert_eq!(detect.status(), StatusCode::OK);

    // Active queued job may display expected global sampling mode.
    let active_res = app
        .clone()
        .oneshot(common::request(
            "GET",
            &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1"),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    let active_diag = common::json_data(active_res).await;
    assert_eq!(active_diag["active"], true);
    assert_eq!(active_diag["job"]["sampling_mode"], "adaptive");

    // Cancel before any sampling starts.
    let cancel = app
        .clone()
        .oneshot(common::request(
            "POST",
            "/api/v1/probe/fingerprint/cancel",
            Some("management-secret"),
            json!({ "media_id": media_id.to_string(), "season": 1, "include_running": true }),
        ))
        .await
        .unwrap();
    assert_eq!(cancel.status(), StatusCode::OK);

    let first_get = common::json_data(
        app.clone()
            .oneshot(common::request(
                "GET",
                &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1"),
                Some("management-secret"),
                Value::Null,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(first_get["job"]["status"], "cancelled");
    assert!(
        first_get["job"]["sampling_mode"].is_null(),
        "never-sampled cancelled job must report sampling_mode=null: {}",
        first_get["job"]
    );
    let cancelled_job_id = first_get["job"]["id"].as_str().unwrap().to_string();

    // Mutate global fingerprint_sampling_mode to full_window via HTTP settings API.
    let put_cfg = app
        .clone()
        .oneshot(common::request(
            "PUT",
            "/api/v1/settings/scrape",
            Some("management-secret"),
            json!({ "setting": { "fingerprint_sampling_mode": "full_window" } }),
        ))
        .await
        .unwrap();
    assert_eq!(put_cfg.status(), StatusCode::OK);

    let second_get = common::json_data(
        app.clone()
            .oneshot(common::request(
                "GET",
                &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1"),
                Some("management-secret"),
                Value::Null,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(second_get["job"]["id"], cancelled_job_id);
    assert_eq!(second_get["job"]["status"], "cancelled");
    assert!(
        second_get["job"]["sampling_mode"].is_null(),
        "changing global setting must not rewrite terminal cancelled job sampling_mode: {}",
        second_get["job"]
    );

    // 2. A job that actually started sampling persists its plan mode ("adaptive") and retains it
    //    even after global settings are switched to "full_window".
    assert_sampled_job_preserves_plan_mode_after_global_change().await;
}

async fn assert_sampled_job_preserves_plan_mode_after_global_change() {
    let dir2 = tempfile::tempdir_in("/tmp").unwrap();
    let state2 = test_state(dir2.path(), ControllableFingerprint::fast());
    state2.probe.try_start_workers();
    let app2 = api::router(state2.clone());
    let (lib2, media2, _, _) =
        seed_tv_library_and_episodes(&state2.store(), dir2.path(), &[1, 2], false);
    let detect2 = app2
        .clone()
        .oneshot(common::request(
            "POST",
            &format!("/api/v1/libraries/{lib2}/items/{media2}/markers/detect"),
            Some("management-secret"),
            json!({ "season": 1, "mode": "recapture" }),
        ))
        .await
        .unwrap();
    assert_eq!(detect2.status(), StatusCode::OK);
    let done2 = wait_season_markers_done(&app2, &lib2, media2).await;
    assert_eq!(done2["job"]["sampling_mode"], "adaptive");

    let put_cfg2 = app2
        .clone()
        .oneshot(common::request(
            "PUT",
            "/api/v1/settings/scrape",
            Some("management-secret"),
            json!({ "setting": { "fingerprint_sampling_mode": "full_window" } }),
        ))
        .await
        .unwrap();
    assert_eq!(put_cfg2.status(), StatusCode::OK);

    let after_change = common::json_data(
        app2.clone()
            .oneshot(common::request(
                "GET",
                &format!("/api/v1/libraries/{lib2}/items/{media2}/markers?season=1"),
                Some("management-secret"),
                Value::Null,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(after_change["job"]["id"], done2["job"]["id"]);
    assert_eq!(
        after_change["job"]["sampling_mode"], "adaptive",
        "sampled job must preserve persisted plan sampling_mode after global change: {}",
        after_change["job"]
    );
    state2.probe.shutdown_workers().await.unwrap();
}
