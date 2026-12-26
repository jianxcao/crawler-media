//! Round 6 item 2 regressions: cancelling pending fingerprint handoff on running explicit
//! metadata probes (both before and after handoff) while preserving sibling episodes.

use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::http::StatusCode;
use domain::UnitKey;
use serde_json::json;

use super::super::super::{ControllableFingerprint, test_state, wait_until_unit_inactive};
use super::super::{insert_file_in_root, post_json, state_with_gated_tracks, wait_job_terminal};
use super::seed_tv_library_and_show;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_running_explicit_metadata_skips_fingerprint_handoff_and_preserves_sibling() {
    let dir = tempfile::tempdir().unwrap();
    let tv_root = dir.path().join("tv-meta-handoff-cancel");
    std::fs::create_dir_all(&tv_root).unwrap();
    let ep1_path = tv_root.join("Handoff.S01E01.mkv");
    let env = state_with_gated_tracks(dir.path(), ep1_path.clone());
    let state = env.state.clone();
    let app = api::router(state.clone());

    let (lib_id, media_id) =
        seed_tv_library_and_show(&state.store(), &tv_root, "Handoff Cancel TV", false);
    let (ep1_fid, _) = insert_file_in_root(
        &state.store(),
        &tv_root,
        "Handoff.S01E01.mkv",
        media_id,
        UnitKey::new(1, 1),
        false,
    );
    let (ep2_fid, ep2_path) = insert_file_in_root(
        &state.store(),
        &tv_root,
        "Handoff.S01E02.mkv",
        media_id,
        UnitKey::new(1, 2),
        true,
    );
    state.probe.try_start_workers();
    let detect_url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect");

    let (st1, det1) = post_json(
        &app,
        &detect_url,
        json!({ "season": 1, "episode": 1, "file_id": ep1_fid.to_string(), "mode": "recapture" }),
    )
    .await;
    assert_eq!(st1, StatusCode::OK, "{det1}");
    let ep1_job = det1["job"]["id"].as_str().unwrap().to_string();
    env.entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("ep1 must enter metadata/running");

    let (st2, det2) = post_json(
        &app,
        &detect_url,
        json!({ "season": 1, "episode": 2, "file_id": ep2_fid.to_string(), "mode": "recapture" }),
    )
    .await;
    assert_eq!(st2, StatusCode::OK, "{det2}");

    let cancel_body = json!({ "file_id": ep1_fid.to_string(), "include_running": true });
    let (st_c1, c1) = post_json(
        &app,
        "/api/v1/probe/fingerprint/cancel",
        cancel_body.clone(),
    )
    .await;
    assert_eq!(
        (
            st_c1,
            c1["cancelled_units"].as_u64(),
            c1["aborted_running"].as_u64()
        ),
        (StatusCode::OK, Some(1), Some(0)),
        "{c1}"
    );
    let (st_c2, c2) = post_json(&app, "/api/v1/probe/fingerprint/cancel", cancel_body).await;
    assert_eq!(
        (
            st_c2,
            c2["cancelled_units"].as_u64(),
            c2["aborted_running"].as_u64()
        ),
        (StatusCode::OK, Some(0), Some(0)),
        "{c2}"
    );

    env.release.store(true, Ordering::Release);
    wait_until_unit_inactive(&state.store(), ep1_fid, "ep1 after release").await;
    wait_until_unit_inactive(&state.store(), ep2_fid, "ep2 sibling capture").await;
    assert!(
        state
            .store()
            .get_file_meta(&ep1_fid.to_string())
            .unwrap()
            .is_some_and(|m| m.video.is_some())
    );
    assert_eq!(
        state
            .store()
            .get_probe_job(&ep1_job)
            .unwrap()
            .unwrap()
            .status,
        "cancelled"
    );
    assert!(!env.fp.captured_paths.lock().contains(&ep1_path));
    assert!(env.fp.captured_paths.lock().contains(&ep2_path));
    let ep1_attempts = state
        .store()
        .list_season_fingerprint_attempts(media_id, 1, 100)
        .unwrap()
        .into_iter()
        .filter(|a| a.ledger_id == ep1_fid.to_string())
        .count();
    assert_eq!(ep1_attempts, 0);
    state.probe.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_after_metadata_handoff_cancels_queued_fingerprint_and_preserves_running_sibling() {
    let dir = tempfile::tempdir().unwrap();
    let (fp, entered_rx) = ControllableFingerprint::blocking();
    let state = test_state(dir.path(), fp.clone());
    let app = api::router(state.clone());
    let tv_root = dir.path().join("tv-post-handoff-cancel");
    std::fs::create_dir_all(&tv_root).unwrap();
    let (lib_id, media_id) =
        seed_tv_library_and_show(&state.store(), &tv_root, "Post Handoff TV", false);
    let (ep1_fid, ep1_path) = insert_file_in_root(
        &state.store(),
        &tv_root,
        "Post.S01E01.mkv",
        media_id,
        UnitKey::new(1, 1),
        true,
    );
    let (ep2_fid, ep2_path) = insert_file_in_root(
        &state.store(),
        &tv_root,
        "Post.S01E02.mkv",
        media_id,
        UnitKey::new(1, 2),
        false,
    );
    state.probe.try_start_workers();
    let detect_url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect");
    let (st1, _) = post_json(
        &app,
        &detect_url,
        json!({ "season": 1, "episode": 1, "file_id": ep1_fid.to_string(), "mode": "recapture" }),
    )
    .await;
    assert_eq!(st1, StatusCode::OK);
    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("ep1 must occupy fingerprint worker");

    let (st2, det2) = post_json(
        &app,
        &detect_url,
        json!({ "season": 1, "episode": 2, "file_id": ep2_fid.to_string(), "mode": "recapture" }),
    )
    .await;
    assert_eq!(st2, StatusCode::OK, "{det2}");
    let ep2_meta_job = det2["job"]["id"].as_str().unwrap().to_string();
    assert_eq!(
        wait_job_terminal(&state.store(), &ep2_meta_job)
            .await
            .status,
        "succeeded"
    );

    let (st_c, c) = post_json(
        &app,
        "/api/v1/probe/fingerprint/cancel",
        json!({ "file_id": ep2_fid.to_string(), "include_running": true }),
    )
    .await;
    assert_eq!(
        (
            st_c,
            c["cancelled_units"].as_u64(),
            c["aborted_running"].as_u64()
        ),
        (StatusCode::OK, Some(1), Some(0)),
        "{c}"
    );
    fp.block_capture.store(false, Ordering::Release);
    wait_until_unit_inactive(&state.store(), ep1_fid, "ep1 done").await;
    wait_until_unit_inactive(&state.store(), ep2_fid, "ep2 cancelled").await;
    assert!(fp.captured_paths.lock().contains(&ep1_path));
    assert!(!fp.captured_paths.lock().contains(&ep2_path));

    // Retrying ep2 after post-handoff cancel creates a new job and actually captures ep2.
    let (st3, det3) = post_json(
        &app,
        &detect_url,
        json!({ "season": 1, "episode": 2, "file_id": ep2_fid.to_string(), "mode": "recapture" }),
    )
    .await;
    assert_eq!(st3, StatusCode::OK, "{det3}");
    let ep2_retry_job = det3["job"]["id"].as_str().unwrap().to_string();
    assert_ne!(ep2_retry_job, ep2_meta_job);
    assert_eq!(
        wait_job_terminal(&state.store(), &ep2_retry_job)
            .await
            .status,
        "succeeded"
    );
    assert!(fp.captured_paths.lock().contains(&ep2_path));
    state.probe.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_recapture_after_cancelled_metadata_handoff_conflicts_then_runs_new_job() {
    let dir = tempfile::tempdir().unwrap();
    let tv_root = dir.path().join("tv-retry-handoff");
    std::fs::create_dir_all(&tv_root).unwrap();
    let ep1_path = tv_root.join("RetryHandoff.S01E01.mkv");
    let env = state_with_gated_tracks(dir.path(), ep1_path.clone());
    let state = env.state.clone();
    let app = api::router(state.clone());

    let (lib_id, media_id) =
        seed_tv_library_and_show(&state.store(), &tv_root, "Retry Handoff TV", false);
    let (ep1_fid, _) = insert_file_in_root(
        &state.store(),
        &tv_root,
        "RetryHandoff.S01E01.mkv",
        media_id,
        UnitKey::new(1, 1),
        false,
    );
    state.probe.try_start_workers();
    let detect_url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect");
    let detect_body =
        json!({ "season": 1, "episode": 1, "file_id": ep1_fid.to_string(), "mode": "recapture" });

    // 1) Initial recapture enters metadata/running; ordinary duplicate submit reuses same job ID.
    let (st1, det1) = post_json(&app, &detect_url, detect_body.clone()).await;
    assert_eq!(st1, StatusCode::OK, "{det1}");
    let job1 = det1["job"]["id"].as_str().unwrap().to_string();
    env.entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("ep1 must enter metadata/running");

    let (st_dup, det_dup) = post_json(&app, &detect_url, detect_body.clone()).await;
    assert_eq!(st_dup, StatusCode::OK, "{det_dup}");
    assert_eq!(det_dup["already_running"], true, "{det_dup}");
    assert_eq!(det_dup["job"]["id"], job1, "{det_dup}");

    // 2) Cancel fingerprint handoff while metadata is still running.
    let (st_c, c) = post_json(
        &app,
        "/api/v1/probe/fingerprint/cancel",
        json!({ "file_id": ep1_fid.to_string(), "include_running": true }),
    )
    .await;
    assert_eq!(st_c, StatusCode::OK, "{c}");
    assert_eq!(c["cancelled_units"], 1, "{c}");

    // 3) Immediate retry while metadata is draining must return 409 markers.conflict, NOT reuse job1!
    let retry_resp = tower::ServiceExt::oneshot(
        app.clone(),
        super::super::super::common::request(
            "POST",
            &detect_url,
            Some("management-secret"),
            detect_body.clone(),
        ),
    )
    .await
    .unwrap();
    let retry_status = retry_resp.status();
    let retry_body = super::super::super::common::json_body(retry_resp).await;
    assert_eq!(retry_status, StatusCode::CONFLICT, "{retry_body}");
    assert_eq!(
        retry_body["error"]["code"], "markers.conflict",
        "{retry_body}"
    );

    // 4) Release metadata: metadata persists, job1 terminates cancelled, zero fingerprint captures.
    env.release.store(true, Ordering::Release);
    let job1_done = wait_job_terminal(&state.store(), &job1).await;
    assert_eq!(job1_done.status, "cancelled");
    assert!(
        state
            .store()
            .get_file_meta(&ep1_fid.to_string())
            .unwrap()
            .is_some_and(|m| m.video.is_some())
    );
    assert_eq!(env.fp.captured_paths.lock().len(), 0);

    // 5) Retry after old job finishes creates a brand-new job and actually captures.
    let (st2, det2) = post_json(&app, &detect_url, detect_body).await;
    assert_eq!(st2, StatusCode::OK, "{det2}");
    assert_eq!(det2["queued"], true, "{det2}");
    let job2 = det2["job"]["id"].as_str().unwrap().to_string();
    assert_ne!(job2, job1);
    let job2_done = wait_job_terminal(&state.store(), &job2).await;
    assert_eq!(job2_done.status, "succeeded");
    assert!(env.fp.captured_paths.lock().contains(&ep1_path));
    assert!(
        state
            .store()
            .list_fingerprint_attempts_for_job(&job1)
            .unwrap()
            .is_empty()
    );
    assert!(
        !state
            .store()
            .list_fingerprint_attempts_for_job(&job2)
            .unwrap()
            .is_empty()
    );
    state.probe.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round26_season_retry_after_cancelled_handoff() {
    let dir = tempfile::tempdir().unwrap();
    let tv_root = dir.path().join("tv-season-retry-handoff");
    std::fs::create_dir_all(&tv_root).unwrap();
    let ep1_path = tv_root.join("SeasonRetry.S01E01.mkv");
    let env = state_with_gated_tracks(dir.path(), ep1_path.clone());
    let state = env.state.clone();
    let app = api::router(state.clone());

    let (lib_id, media_id) =
        seed_tv_library_and_show(&state.store(), &tv_root, "Season Retry Handoff TV", false);
    let (ep1_fid, _) = insert_file_in_root(
        &state.store(),
        &tv_root,
        "SeasonRetry.S01E01.mkv",
        media_id,
        UnitKey::new(1, 1),
        false,
    );
    state.probe.try_start_workers();
    let detect_url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect");
    let detect_body = json!({ "season": 1, "mode": "recapture" });

    // 1) Initial season recapture enters metadata/running; ordinary duplicate reuses job1.
    let (st1, det1) = post_json(&app, &detect_url, detect_body.clone()).await;
    assert_eq!(st1, StatusCode::OK, "{det1}");
    let job1 = det1["job"]["id"].as_str().unwrap().to_string();
    env.entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("season ep1 must enter metadata/running");

    let (st_dup, det_dup) = post_json(&app, &detect_url, detect_body.clone()).await;
    assert_eq!(st_dup, StatusCode::OK, "{det_dup}");
    assert_eq!(det_dup["already_running"], true, "{det_dup}");
    assert_eq!(det_dup["job"]["id"], job1, "{det_dup}");

    // 2) Cancel ep1 fingerprint handoff while tracks probe is blocked.
    let (st_c, c) = post_json(
        &app,
        "/api/v1/probe/fingerprint/cancel",
        json!({ "file_id": ep1_fid.to_string(), "include_running": true }),
    )
    .await;
    assert_eq!(st_c, StatusCode::OK, "{c}");
    assert_eq!(c["cancelled_units"], 1, "{c}");

    // 3) Retry whole season while tracks probe is still blocked, save response, then release probe.
    let retry_resp = tower::ServiceExt::oneshot(
        app.clone(),
        super::super::super::common::request(
            "POST",
            &detect_url,
            Some("management-secret"),
            detect_body.clone(),
        ),
    )
    .await
    .unwrap();
    let retry_status = retry_resp.status();
    let retry_body = super::super::super::common::json_body(retry_resp).await;

    env.release.store(true, Ordering::Release);
    let job1_done = wait_job_terminal(&state.store(), &job1).await;

    assert_eq!(retry_status, StatusCode::CONFLICT, "{retry_body}");
    assert_eq!(
        retry_body["error"]["code"], "markers.conflict",
        "{retry_body}"
    );
    assert_eq!(job1_done.status, "cancelled");
    assert_eq!(env.fp.captured_paths.lock().len(), 0);
    assert!(
        state
            .store()
            .list_fingerprint_attempts_for_job(&job1)
            .unwrap()
            .is_empty()
    );

    // 4) After job1 finishes, retrying whole season creates a new job and produces attempts.
    let (st2, det2) = post_json(&app, &detect_url, detect_body).await;
    assert_eq!(st2, StatusCode::OK, "{det2}");
    assert_eq!(det2["queued"], true, "{det2}");
    let job2 = det2["job"]["id"].as_str().unwrap().to_string();
    assert_ne!(job2, job1);
    let job2_done = wait_job_terminal(&state.store(), &job2).await;
    assert_eq!(job2_done.status, "succeeded");
    assert!(env.fp.captured_paths.lock().contains(&ep1_path));
    assert!(
        !state
            .store()
            .list_fingerprint_attempts_for_job(&job2)
            .unwrap()
            .is_empty()
    );
    state.probe.shutdown_workers().await.unwrap();
}

struct DynamicGatedTracksProbe {
    blocker: parking_lot::Mutex<Option<std::path::PathBuf>>,
    entered: parking_lot::Mutex<Option<std::sync::mpsc::Sender<()>>>,
    release: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl api::probe_manager::TracksProbe for DynamicGatedTracksProbe {
    fn probe(
        &self,
        path: &std::path::Path,
        control: &library::WorkControl,
    ) -> Result<(library::Tracks, Option<i64>), library::LibraryError> {
        if self.blocker.lock().as_deref() == Some(path) {
            if let Some(tx) = self.entered.lock().take() {
                let _ = tx.send(());
            }
            let started = std::time::Instant::now();
            while !self.release.load(Ordering::Acquire)
                && !control.is_cancelled()
                && started.elapsed() < Duration::from_secs(10)
            {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        super::super::super::StubTracks.probe(path, control)
    }
}

async fn post_raw(
    app: &axum::Router,
    url: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let resp = tower::ServiceExt::oneshot(
        app.clone(),
        super::super::super::common::request("POST", url, Some("management-secret"), body),
    )
    .await
    .unwrap();
    (
        resp.status(),
        super::super::super::common::json_body(resp).await,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round26_season_retry_multi_episode_and_cross_library_controls() {
    let dir = tempfile::tempdir().unwrap();
    let tv_root = dir.path().join("tv-season-multi");
    let tv_root_b = dir.path().join("tv-season-multi-lib-b");
    std::fs::create_dir_all(&tv_root).unwrap();
    std::fs::create_dir_all(&tv_root_b).unwrap();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let release = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let tracks = std::sync::Arc::new(DynamicGatedTracksProbe {
        blocker: parking_lot::Mutex::new(None),
        entered: parking_lot::Mutex::new(Some(entered_tx)),
        release: release.clone(),
    });
    let state = super::super::state_with_tracks_probe(dir.path(), tracks.clone());
    let app = api::router(state.clone());

    let (lib_a, media_id) =
        seed_tv_library_and_show(&state.store(), &tv_root, "Multi Season TV", false);
    let ep_a = insert_file_in_root(
        &state.store(),
        &tv_root,
        "Multi.S01E01.mkv",
        media_id,
        UnitKey::new(1, 1),
        false,
    );
    let ep_b = insert_file_in_root(
        &state.store(),
        &tv_root,
        "Multi.S01E02.mkv",
        media_id,
        UnitKey::new(1, 2),
        false,
    );
    let ((first_fid, _), (second_fid, second_path)) = if ep_a.0.to_string() < ep_b.0.to_string() {
        (ep_a, ep_b)
    } else {
        (ep_b, ep_a)
    };
    *tracks.blocker.lock() = Some(second_path);
    let lib_b = state
        .store()
        .create_library(
            domain::MediaKind::Tv,
            "Multi Season TV Lib B",
            &[tv_root_b.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap()
        .id;
    let _ = insert_file_in_root(
        &state.store(),
        &tv_root_b,
        "Multi.S01E01.mkv",
        media_id,
        UnitKey::new(1, 1),
        true,
    );
    state.probe.try_start_workers();
    let detect_a = format!("/api/v1/libraries/{lib_a}/items/{media_id}/markers/detect");
    let detect_b = format!("/api/v1/libraries/{lib_b}/items/{media_id}/markers/detect");
    let body = json!({ "season": 1, "mode": "recapture" });

    // 1) Start 2-ep season on lib A; first unit reaches Analysis while second blocks in tracks.
    let (st1, det1) = post_json(&app, &detect_a, body.clone()).await;
    assert_eq!(st1, StatusCode::OK, "{det1}");
    let job_a = det1["job"]["id"].as_str().unwrap().to_string();
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("second episode must enter tracks");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !state
        .store()
        .probe_job_units(&job_a)
        .unwrap()
        .iter()
        .any(|u| {
            u.ledger_id == first_fid.to_string()
                && (u.status == "succeeded" || u.stage == store::ProbeDispatchStage::Analysis)
        })
    {
        assert!(
            std::time::Instant::now() < deadline,
            "first ep must complete capture"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    state
        .store()
        .finish_probe_unit(&job_a, &first_fid.to_string(), true, None)
        .unwrap();
    assert!(
        state
            .store()
            .probe_job_units(&job_a)
            .unwrap()
            .iter()
            .any(|u| u.ledger_id == first_fid.to_string() && u.status == "succeeded")
    );

    // 2) One succeeded + one running -> season retry reuses job_a.
    let (st_reuse, det_reuse) = post_json(&app, &detect_a, body.clone()).await;
    assert_eq!(
        (st_reuse, det_reuse["already_running"].as_bool()),
        (StatusCode::OK, Some(true))
    );
    assert_eq!(det_reuse["job"]["id"], job_a);

    // 3) Same media + same season in another Library is independent.
    let (st_b, det_b) = post_json(&app, &detect_b, body.clone()).await;
    assert_eq!(
        (st_b, det_b["queued"].as_bool()),
        (StatusCode::OK, Some(true))
    );
    let job_b = det_b["job"]["id"].as_str().unwrap().to_string();
    assert_ne!(job_b, job_a);

    // 4) Cancel only the running episode -> season retry conflicts (409).
    let (st_c, c) = post_json(
        &app,
        "/api/v1/probe/fingerprint/cancel",
        json!({ "file_id": second_fid.to_string(), "include_running": true }),
    )
    .await;
    assert_eq!(
        (st_c, c["cancelled_units"].as_u64()),
        (StatusCode::OK, Some(1))
    );
    let (one_cancel_status, one_cancel_body) = post_raw(&app, &detect_a, body.clone()).await;

    // 5) Whole-season cancel while still blocked -> retry also conflicts (409).
    let (st_cs, _) = post_json(
        &app,
        "/api/v1/probe/fingerprint/cancel",
        json!({ "library_id": lib_a, "media_id": media_id.to_string(), "season": 1, "include_running": true }),
    )
    .await;
    assert_eq!(st_cs, StatusCode::OK);
    let (season_cancel_status, _) = post_raw(&app, &detect_a, body).await;

    release.store(true, Ordering::Release);
    let _ = wait_job_terminal(&state.store(), &job_a).await;
    let _ = wait_job_terminal(&state.store(), &job_b).await;

    assert_eq!(one_cancel_status, StatusCode::CONFLICT, "{one_cancel_body}");
    assert_eq!(one_cancel_body["error"]["code"], "markers.conflict");
    assert_eq!(season_cancel_status, StatusCode::CONFLICT);
    state.probe.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_f462_season_recapture_during_reuse() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("tv-review");
    std::fs::create_dir_all(&root).unwrap();
    let name = "SeasonRetry.S01E01.mkv";
    let env = state_with_gated_tracks(dir.path(), root.join(name));
    let state = env.state.clone();
    let app = api::router(state.clone());
    let (lib_id, media_id) = seed_tv_library_and_show(&state.store(), &root, "Season Retry", false);
    insert_file_in_root(
        &state.store(),
        &root,
        name,
        media_id,
        UnitKey::new(1, 1),
        false,
    );
    state.probe.try_start_workers();
    let url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect");
    let reuse = json!({"season":1, "mode":"reuse_valid"});
    let (st1, det1) = post_json(&app, &url, reuse.clone()).await;
    assert_eq!(st1, StatusCode::OK, "{det1}");
    let job = det1["job"]["id"].as_str().unwrap();
    env.entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let (st2, det2) = post_json(&app, &url, reuse).await;
    let res = tower::ServiceExt::oneshot(
        app,
        super::super::super::common::request(
            "POST",
            &url,
            Some("management-secret"),
            json!({"season":1,"mode":"recapture"}),
        ),
    )
    .await
    .unwrap();
    let status = res.status();
    let body = super::super::super::common::json_body(res).await;
    env.release.store(true, Ordering::Release);
    let _ = wait_job_terminal(&state.store(), job).await;
    state.probe.shutdown_workers().await.unwrap();
    state.probe.shutdown_workers().await.unwrap();
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(det2["already_running"], true);
    assert_eq!(det2["job"]["id"], job);
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "reuse job={job} forced result={body}"
    );
    assert_eq!(body["error"]["code"], "markers.conflict");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn season_policy_reuse_matrix() {
    let cases = [
        ("reuse_valid", "reuse_valid", StatusCode::OK, true),
        ("reuse_valid", "recapture", StatusCode::CONFLICT, false),
        ("recapture", "recapture", StatusCode::OK, true),
        ("recapture", "reuse_valid", StatusCode::OK, true),
    ];
    for (first_mode, second_mode, expected_status, expect_same_job) in cases {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("tv-matrix");
        std::fs::create_dir_all(&root).unwrap();
        let name = format!("Matrix_{first_mode}_{second_mode}.S01E01.mkv");
        let env = state_with_gated_tracks(dir.path(), root.join(&name));
        let state = env.state.clone();
        let app = api::router(state.clone());
        let (lib_id, media_id) =
            seed_tv_library_and_show(&state.store(), &root, "Season Matrix", false);
        insert_file_in_root(
            &state.store(),
            &root,
            &name,
            media_id,
            UnitKey::new(1, 1),
            false,
        );
        state.probe.try_start_workers();
        let url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect");
        let (st1, det1) = post_json(&app, &url, json!({"season": 1, "mode": first_mode})).await;
        assert_eq!(st1, StatusCode::OK, "{first_mode}->{second_mode}: {det1}");
        let job_id = det1["job"]["id"].as_str().unwrap().to_string();
        env.entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let res2 = tower::ServiceExt::oneshot(
            app.clone(),
            super::super::super::common::request(
                "POST",
                &url,
                Some("management-secret"),
                json!({"season": 1, "mode": second_mode}),
            ),
        )
        .await
        .unwrap();
        let st2 = res2.status();
        let raw2 = super::super::super::common::json_body(res2).await;
        assert_eq!(st2, expected_status, "{first_mode}->{second_mode}: {raw2}");
        if expect_same_job {
            let det2 = &raw2["data"];
            assert_eq!(det2["already_running"], true);
            assert_eq!(det2["job"]["id"], job_id);
        } else {
            assert_eq!(raw2["error"]["code"], "markers.conflict");
        }
        let active_jobs = state
            .store()
            .active_probe_jobs_by_kind("marker_refresh")
            .unwrap()
            .into_iter()
            .filter(|(j, _)| j.media_id == media_id.to_string())
            .count();
        assert_eq!(active_jobs, 1, "{first_mode}->{second_mode}");

        env.release.store(true, Ordering::Release);
        let term = wait_job_terminal(&state.store(), &job_id).await;
        assert_eq!(term.status, "succeeded", "{first_mode}->{second_mode}");
        state.probe.shutdown_workers().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn season_partial_or_paused_does_not_drop_recapture() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("tv-partial");
    std::fs::create_dir_all(&root).unwrap();
    let ep1 = "Partial.S01E01.mkv";
    let ep2 = "Partial.S01E02.mkv";
    let env = state_with_gated_tracks(dir.path(), root.join(ep2));
    let state = env.state.clone();
    let app = api::router(state.clone());
    let (lib_id, media_id) =
        seed_tv_library_and_show(&state.store(), &root, "Season Partial", false);
    insert_file_in_root(
        &state.store(),
        &root,
        ep1,
        media_id,
        UnitKey::new(1, 1),
        false,
    );
    insert_file_in_root(
        &state.store(),
        &root,
        ep2,
        media_id,
        UnitKey::new(1, 2),
        false,
    );
    state.probe.try_start_workers();
    let url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect");

    let (st1, det1) = post_json(&app, &url, json!({"season": 1, "mode": "reuse_valid"})).await;
    assert_eq!(st1, StatusCode::OK, "{det1}");
    let job1 = det1["job"]["id"].as_str().unwrap().to_string();
    env.entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // Pause metadata queue while ep2 is in flight so a conflicting recapture must
    // NOT supersede or drop the active explicit batch.
    state.probe.pause_background();

    let conflict_res = tower::ServiceExt::oneshot(
        app.clone(),
        super::super::super::common::request(
            "POST",
            &url,
            Some("management-secret"),
            json!({"season": 1, "mode": "recapture"}),
        ),
    )
    .await
    .unwrap();
    let st_conflict = conflict_res.status();
    let body_conflict = super::super::super::common::json_body(conflict_res).await;
    assert_eq!(st_conflict, StatusCode::CONFLICT, "{body_conflict}");
    assert_eq!(body_conflict["error"]["code"], "markers.conflict");

    // Resume and let original batch finish completely.
    state.probe.resume_background();
    env.release.store(true, Ordering::Release);
    let term1 = wait_job_terminal(&state.store(), &job1).await;
    assert_eq!(term1.status, "succeeded");

    // Now a fresh recapture creates a brand new job ID.
    let (st_next, det_next) =
        post_json(&app, &url, json!({"season": 1, "mode": "recapture"})).await;
    assert_eq!(st_next, StatusCode::OK, "{det_next}");
    let job2 = det_next["job"]["id"].as_str().unwrap().to_string();
    assert_ne!(job1, job2);
    let _ = wait_job_terminal(&state.store(), &job2).await;
    state.probe.shutdown_workers().await.unwrap();
}
