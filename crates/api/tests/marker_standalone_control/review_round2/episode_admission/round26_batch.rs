//! Round 26 item 3 regressions: multi-version single-episode marker detection
//! admits or rejects all matching files atomically in one Library transaction.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use domain::UnitKey;
use parking_lot::Mutex;
use serde_json::json;
use tower::ServiceExt;

use super::super::super::{StubTracks, common, wait_until_unit_inactive};
use super::super::{insert_file_in_root, post_json, state_with_tracks_probe, wait_job_terminal};
use super::seed_tv_library_and_show;

struct SelectiveGatedTracks {
    blocker: Mutex<Option<std::path::PathBuf>>,
    entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    release: Arc<AtomicBool>,
}

impl api::probe_manager::TracksProbe for SelectiveGatedTracks {
    fn probe(
        &self,
        path: &std::path::Path,
        control: &library::WorkControl,
    ) -> Result<(library::Tracks, Option<i64>), library::LibraryError> {
        if self.blocker.lock().as_deref() == Some(path) {
            if let Some(tx) = self.entered.lock().take() {
                let _ = tx.send(());
            }
            let started = Instant::now();
            while !self.release.load(Ordering::Acquire)
                && !control.is_cancelled()
                && started.elapsed() < Duration::from_secs(10)
            {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        StubTracks.probe(path, control)
    }
}

async fn post_raw(
    app: &axum::Router,
    url: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let resp = app
        .clone()
        .oneshot(common::request(
            "POST",
            url,
            Some("management-secret"),
            body,
        ))
        .await
        .unwrap();
    (resp.status(), common::json_body(resp).await)
}

async fn run_atomic_conflict_case(blocker_first: bool, pre_seed_sibling_explicit_job: bool) {
    let dir = tempfile::tempdir().unwrap();
    let tv_root = dir.path().join("tv-batch-atomic");
    std::fs::create_dir_all(&tv_root).unwrap();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let release = Arc::new(AtomicBool::new(false));
    let tracks = Arc::new(SelectiveGatedTracks {
        blocker: Mutex::new(None),
        entered: Mutex::new(Some(entered_tx)),
        release: release.clone(),
    });
    let state = state_with_tracks_probe(dir.path(), tracks.clone());
    let app = api::router(state.clone());

    let (lib_id, media_id) =
        seed_tv_library_and_show(&state.store(), &tv_root, "Batch Atomic TV", true);
    let f1 = insert_file_in_root(
        &state.store(),
        &tv_root,
        "Batch.S01E01.1080p.mkv",
        media_id,
        UnitKey::new(1, 1),
        false,
    );
    let f2 = insert_file_in_root(
        &state.store(),
        &tv_root,
        "Batch.S01E01.2160p.mkv",
        media_id,
        UnitKey::new(1, 1),
        false,
    );
    let (low, high) = if f1.0.to_string() < f2.0.to_string() {
        (f1, f2)
    } else {
        (f2, f1)
    };
    let ((blocker_fid, blocker_path), (sibling_fid, _)) = if blocker_first {
        (low, high)
    } else {
        (high, low)
    };
    *tracks.blocker.lock() = Some(blocker_path);
    state.probe.try_start_workers();

    // Pause blocker in plain media-info probe (tracks stage).
    let cov = state
        .store()
        .file_coverage_by_id(blocker_fid)
        .unwrap()
        .unwrap();
    state
        .probe
        .request_probe(&cov, api::probe_manager::policy::ProbeRequestOrigin::Detail)
        .unwrap();
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("blocker must enter plain tracks probe");

    let detect_url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect");
    let pre_existing_sibling_job = if pre_seed_sibling_explicit_job {
        let (st_pre, pre) = post_json(
            &app,
            &detect_url,
            json!({
                "season": 1,
                "episode": 1,
                "file_id": sibling_fid.to_string(),
                "mode": "recapture"
            }),
        )
        .await;
        assert_eq!(st_pre, StatusCode::OK, "{pre}");
        Some(pre["job"]["id"].as_str().unwrap().to_string())
    } else {
        None
    };

    // Omit file_id so both versions of S01E01 are targeted in one batch.
    let (status, body) = post_raw(
        &app,
        &detect_url,
        json!({ "season": 1, "episode": 1, "mode": "recapture" }),
    )
    .await;

    let sibling_jobs_before_release = state
        .store()
        .probe_jobs_for_file_since(&sibling_fid.to_string(), 0, None, 16)
        .unwrap();

    release.store(true, Ordering::Release);
    wait_until_unit_inactive(&state.store(), blocker_fid, "blocker plain probe").await;

    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "blocker_first={blocker_first}, pre_seed={pre_seed_sibling_explicit_job}: {body}"
    );
    assert_eq!(body["error"]["code"], "markers.conflict", "{body}");
    if let Some(expected_job_id) = pre_existing_sibling_job {
        assert_eq!(sibling_jobs_before_release.len(), 1);
        assert_eq!(sibling_jobs_before_release[0].id, expected_job_id);
        let done = wait_job_terminal(&state.store(), &expected_job_id).await;
        assert_eq!(done.status, "succeeded");
    } else {
        assert!(
            sibling_jobs_before_release.is_empty(),
            "sibling must NOT receive any new job when batch conflicts: {sibling_jobs_before_release:?}"
        );
    }
    state.probe.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round26_episode_batch_conflict_is_atomic() {
    run_atomic_conflict_case(true, false).await;
    run_atomic_conflict_case(false, false).await;
    run_atomic_conflict_case(true, true).await;
    run_atomic_conflict_case(false, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round26_episode_batch_mixed_reuse_all_reuse_and_explicit_file() {
    let dir = tempfile::tempdir().unwrap();
    let tv_root = dir.path().join("tv-batch-mixed");
    std::fs::create_dir_all(&tv_root).unwrap();
    let state = super::super::super::test_state(
        dir.path(),
        super::super::super::ControllableFingerprint::fast(),
    );
    let app = api::router(state.clone());
    let (lib_id, media_id) =
        seed_tv_library_and_show(&state.store(), &tv_root, "Batch Mixed TV", false);
    let (f1_id, _) = insert_file_in_root(
        &state.store(),
        &tv_root,
        "Mixed.S01E01.1080p.mkv",
        media_id,
        UnitKey::new(1, 1),
        true,
    );
    let (f2_id, _) = insert_file_in_root(
        &state.store(),
        &tv_root,
        "Mixed.S01E01.2160p.mkv",
        media_id,
        UnitKey::new(1, 1),
        true,
    );
    let (low_id, high_id) = if f1_id.to_string() < f2_id.to_string() {
        (f1_id, f2_id)
    } else {
        (f2_id, f1_id)
    };
    let detect_url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect");

    // 1) Explicit file_id queues only low_id (workers not started so jobs stay queued).
    let (st1, d1) = post_json(
        &app,
        &detect_url,
        json!({ "season": 1, "episode": 1, "file_id": low_id.to_string(), "mode": "recapture" }),
    )
    .await;
    assert_eq!((st1, d1["queued"].as_bool()), (StatusCode::OK, Some(true)));
    let low_job = d1["job"]["id"].as_str().unwrap().to_string();

    // 2) Mixed reuse (low_id) + new (high_id) -> returns newly created high_id job, preserves low_job.
    let (st2, d2) = post_json(
        &app,
        &detect_url,
        json!({ "season": 1, "episode": 1, "mode": "recapture" }),
    )
    .await;
    assert_eq!(
        (st2, d2["queued"].as_bool(), d2["already_running"].as_bool()),
        (StatusCode::OK, Some(true), Some(false)),
        "{d2}"
    );
    let high_job = d2["job"]["id"].as_str().unwrap().to_string();
    assert_ne!(high_job, low_job);
    let low_jobs = state
        .store()
        .probe_jobs_for_file_since(&low_id.to_string(), 0, None, 16)
        .unwrap();
    assert_eq!(low_jobs.len(), 1);
    assert_eq!(low_jobs[0].id, low_job);

    // 3) All reuse -> returns already_running=true with first file_id-ordered job (low_job), zero new jobs.
    let (st3, d3) = post_json(
        &app,
        &detect_url,
        json!({ "season": 1, "episode": 1, "mode": "recapture" }),
    )
    .await;
    assert_eq!(
        (st3, d3["queued"].as_bool(), d3["already_running"].as_bool()),
        (StatusCode::OK, Some(false), Some(true)),
        "{d3}"
    );
    assert_eq!(d3["job"]["id"], low_job);
    assert_eq!(
        state
            .store()
            .probe_jobs_for_file_since(&high_id.to_string(), 0, None, 16)
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round26_episode_batch_rolls_back_dormant_cancel_on_second_target_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let tv_root = dir.path().join("tv-batch-dormant-rb");
    std::fs::create_dir_all(&tv_root).unwrap();
    let state = super::super::super::test_state(
        dir.path(),
        super::super::super::ControllableFingerprint::fast(),
    );
    let app = api::router(state.clone());
    let (lib_id, media_id) =
        seed_tv_library_and_show(&state.store(), &tv_root, "Batch Dormant TV", true);
    let (f1_id, _) = insert_file_in_root(
        &state.store(),
        &tv_root,
        "Dormant.S01E01.A.mkv",
        media_id,
        UnitKey::new(1, 1),
        false,
    );
    let (f2_id, _) = insert_file_in_root(
        &state.store(),
        &tv_root,
        "Dormant.S01E01.B.mkv",
        media_id,
        UnitKey::new(1, 1),
        false,
    );
    let (first_id, second_id) = if f1_id.to_string() < f2_id.to_string() {
        (f1_id, f2_id)
    } else {
        (f2_id, f1_id)
    };
    state.probe.pause_background();

    // First target has a dormant queued automatic media_probe; second target has a running plain media_probe.
    assert!(
        state
            .store()
            .create_probe_job(
                "dormant-first",
                "media_probe",
                &media_id.to_string(),
                Some(1),
                &format!("ledger:{first_id}"),
                &[store::ProbeJobUnitSpec {
                    ledger_id: &first_id.to_string(),
                    kind: "tv",
                    force_fingerprint: false,
                    reuse_fingerprint_cache: true,
                    overwrite_markers: false,
                    reuse_media_info_cache: true,
                }],
            )
            .unwrap()
    );
    assert!(
        state
            .store()
            .create_probe_job(
                "running-second",
                "media_probe",
                &media_id.to_string(),
                Some(1),
                &format!("ledger:{second_id}"),
                &[store::ProbeJobUnitSpec {
                    ledger_id: &second_id.to_string(),
                    kind: "tv",
                    force_fingerprint: false,
                    reuse_fingerprint_cache: true,
                    overwrite_markers: false,
                    reuse_media_info_cache: true,
                }],
            )
            .unwrap()
    );
    assert!(
        state
            .store()
            .start_probe_unit(
                "running-second",
                &second_id.to_string(),
                store::ProbeDispatchStage::Metadata
            )
            .unwrap()
    );

    let detect_url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect");
    let (status, body) = post_raw(
        &app,
        &detect_url,
        json!({ "season": 1, "episode": 1, "mode": "recapture" }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "markers.conflict");
    // Dormant unit on first_id must remain queued (rolled back), with zero new jobs created.
    assert_eq!(
        state
            .store()
            .get_probe_job("dormant-first")
            .unwrap()
            .unwrap()
            .status,
        "queued"
    );
    assert_eq!(
        state
            .store()
            .probe_jobs_for_file_since(&first_id.to_string(), 0, None, 16)
            .unwrap()
            .len(),
        1
    );
}
