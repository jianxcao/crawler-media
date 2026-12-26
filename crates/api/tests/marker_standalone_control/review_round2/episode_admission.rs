//! TDD regressions for round-three items 1 & 2:
//! 1. Explicit single-episode marker detect runs through capture even when automatic
//!    `enable_fingerprint` is disabled on the Library (both hot and cold media-info cache).
//! 2. An unrelated plain `media_probe` on `ledger:{file_id}` returns `409 markers.conflict`
//!    instead of masquerading as `already_running`, while repeating the explicit request reuses it.

#[path = "episode_admission/handoff_cancel.rs"]
mod handoff_cancel;
#[path = "episode_admission/round26_batch.rs"]
mod round26_batch;
#[path = "episode_admission/round30_probes.rs"]
mod round30_probes;

use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::http::StatusCode;
use domain::{MediaKind, UnitKey};
use serde_json::json;
use tower::ServiceExt;

use super::super::{ControllableFingerprint, common, test_state};
use super::{
    get_markers_json, insert_file_in_root, post_json, state_with_gated_tracks,
    state_with_tracks_probe, wait_job_terminal,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_episode_runs_with_automatic_fingerprint_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let (fp, entered_rx) = ControllableFingerprint::blocking();
    let state = test_state(dir.path(), fp.clone());
    let app = api::router(state.clone());

    let tv_root = dir.path().join("tv-disabled");
    std::fs::create_dir_all(&tv_root).unwrap();
    let lib = state
        .store()
        .create_library(
            MediaKind::Tv,
            "Disabled Auto FP",
            &[tv_root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    state
        .store()
        .set_library_intro_settings(&lib.id, true, false)
        .unwrap();
    let media_id = domain::MediaId::new();
    state
        .store()
        .insert_media(&domain::Media {
            id: media_id,
            kind: MediaKind::Tv,
            title: "Explicit Single Ep".into(),
            year: Some(2025),
            original_title: None,
            aliases: Vec::new(),
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();

    // Hot-cache E01, cold-cache E02, and plain media-info control E03.
    let (hot_fid, hot_path) = insert_file_in_root(
        &state.store(),
        &tv_root,
        "Show.S01E01.mkv",
        media_id,
        UnitKey::new(1, 1),
        true,
    );
    let (cold_fid, cold_path) = insert_file_in_root(
        &state.store(),
        &tv_root,
        "Show.S01E02.mkv",
        media_id,
        UnitKey::new(1, 2),
        false,
    );
    let (plain_fid, plain_path) = insert_file_in_root(
        &state.store(),
        &tv_root,
        "Show.S01E03.mkv",
        media_id,
        UnitKey::new(1, 3),
        false,
    );

    state.probe.try_start_workers();
    let detect_url = format!(
        "/api/v1/libraries/{}/items/{media_id}/markers/detect",
        lib.id
    );
    let diag_url = format!(
        "/api/v1/libraries/{}/items/{media_id}/markers?season=1",
        lib.id
    );

    // 1. Hot-cache single episode must enqueue (not 409) and enter capture.
    let (st_hot, rec_hot) = post_json(
        &app,
        &detect_url,
        json!({ "season": 1, "episode": 1, "file_id": hot_fid.to_string(), "mode": "recapture" }),
    )
    .await;
    assert_eq!(
        st_hot,
        StatusCode::OK,
        "hot-cache explicit detect failed: {rec_hot}"
    );
    assert_eq!(rec_hot["queued"], true);
    let hot_job = rec_hot["job"]["id"]
        .as_str()
        .expect("hot job id")
        .to_string();
    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("hot-cache explicit detect must enter fingerprint capture");
    fp.block_capture.store(false, Ordering::Release);
    assert_eq!(
        wait_job_terminal(&state.store(), &hot_job).await.status,
        "succeeded"
    );
    assert!(fp.captured_paths.lock().contains(&hot_path));

    // 2. Cold-cache single episode must run metadata AND hand off to fingerprint capture.
    let entered_cold = fp.reset_entered();
    fp.block_capture.store(true, Ordering::Release);
    let (st_cold, rec_cold) = post_json(
        &app,
        &detect_url,
        json!({ "season": 1, "episode": 2, "file_id": cold_fid.to_string(), "mode": "recapture" }),
    )
    .await;
    assert_eq!(
        st_cold,
        StatusCode::OK,
        "cold-cache explicit detect failed: {rec_cold}"
    );
    assert_eq!(rec_cold["queued"], true);
    tokio::task::spawn_blocking(move || entered_cold.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("cold-cache explicit detect must enter fingerprint capture after metadata");
    fp.block_capture.store(false, Ordering::Release);
    super::super::wait_until_unit_inactive(&state.store(), cold_fid, "cold-cache explicit capture")
        .await;
    assert!(fp.captured_paths.lock().contains(&cold_path));

    // Diagnostics must show terminal state for the season.
    let (st_diag, diag) = get_markers_json(&app, &diag_url, "management-secret").await;
    assert_eq!(st_diag, StatusCode::OK);
    assert_eq!(diag["data"]["active"], false);

    // 3. Control: ordinary media_probe in the same disabled Library must NOT run fingerprint capture.
    let plain_cov = state
        .store()
        .file_coverage_by_id(plain_fid)
        .unwrap()
        .unwrap();
    state
        .probe
        .request_probe(
            &plain_cov,
            api::probe_manager::policy::ProbeRequestOrigin::Detail,
        )
        .unwrap();
    super::super::wait_until_unit_inactive(&state.store(), plain_fid, "plain media probe").await;
    assert!(
        !fp.captured_paths.lock().contains(&plain_path),
        "ordinary media probe must still obey enable_fingerprint=false"
    );

    state.probe.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_media_probe_conflicts_with_episode_recapture() {
    let dir = tempfile::tempdir().unwrap();
    let tv_root = dir.path().join("tv-conflict");
    std::fs::create_dir_all(&tv_root).unwrap();
    let ep1_path = tv_root.join("Conflict.S01E01.mkv");
    let env = state_with_gated_tracks(dir.path(), ep1_path.clone());
    let state = env.state.clone();
    let app = api::router(state.clone());

    let lib = state
        .store()
        .create_library(
            MediaKind::Tv,
            "Conflict TV",
            &[tv_root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    state
        .store()
        .set_library_intro_settings(&lib.id, true, true)
        .unwrap();
    let media_id = domain::MediaId::new();
    state
        .store()
        .insert_media(&domain::Media {
            id: media_id,
            kind: MediaKind::Tv,
            title: "Conflict Media".into(),
            year: Some(2025),
            original_title: None,
            aliases: Vec::new(),
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();
    let (ep1_fid, _) = insert_file_in_root(
        &state.store(),
        &tv_root,
        "Conflict.S01E01.mkv",
        media_id,
        UnitKey::new(1, 1),
        false,
    );

    state.probe.try_start_workers();

    // 1. Plain media-info refresh occupies `ledger:{ep1_fid}` and blocks inside GatedTracksProbe.
    let (st_mi, _) = post_json(
        &app,
        &format!("/api/v1/libraries/{}/media-info/refresh", lib.id),
        json!({ "mode": "missing", "request_id": uuid::Uuid::new_v4().to_string() }),
    )
    .await;
    assert_eq!(st_mi, StatusCode::OK);
    env.entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("plain media-info refresh must enter tracks probe");

    // 2. Explicit recapture on ep1 must get 409 markers.conflict, NOT 200 already_running.
    let detect_url = format!(
        "/api/v1/libraries/{}/items/{media_id}/markers/detect",
        lib.id
    );
    let conflict_resp = app
        .clone()
        .oneshot(common::request(
            "POST",
            &detect_url,
            Some("management-secret"),
            json!({ "season": 1, "episode": 1, "file_id": ep1_fid.to_string(), "mode": "recapture" }),
        ))
        .await
        .unwrap();
    let conflict_status = conflict_resp.status();
    let conflict_body = common::json_body(conflict_resp).await;
    assert_eq!(conflict_status, StatusCode::CONFLICT, "{conflict_body}");
    assert_eq!(
        conflict_body["error"]["code"], "markers.conflict",
        "{conflict_body}"
    );

    // 3. Control: repeating an explicit single-episode detect on a fresh ep2 returns already_running with exact job ID.
    let (ep2_fid, _) = insert_file_in_root(
        &state.store(),
        &tv_root,
        "Conflict.S01E02.mkv",
        media_id,
        UnitKey::new(1, 2),
        false,
    );
    state.probe.pause_background();
    let (st_first, first) = post_json(
        &app,
        &detect_url,
        json!({ "season": 1, "episode": 2, "file_id": ep2_fid.to_string(), "mode": "recapture" }),
    )
    .await;
    assert_eq!(st_first, StatusCode::OK, "{first}");
    assert_eq!(first["queued"], true);
    let first_id = first["job"]["id"].as_str().expect("first explicit job id");

    let (st_dup, dup) = post_json(
        &app,
        &detect_url,
        json!({ "season": 1, "episode": 2, "file_id": ep2_fid.to_string(), "mode": "recapture" }),
    )
    .await;
    assert_eq!(st_dup, StatusCode::OK, "{dup}");
    assert_eq!(dup["queued"], false);
    assert_eq!(dup["already_running"], true);
    assert_eq!(dup["job"]["id"], first_id);

    env.release.store(true, Ordering::Release);
    state.probe.shutdown_workers().await.unwrap();
}

pub(super) fn seed_tv_library_and_show(
    store: &api::Store,
    tv_root: &std::path::Path,
    name: &str,
    enable_fingerprint: bool,
) -> (String, domain::MediaId) {
    let lib = store
        .create_library(
            MediaKind::Tv,
            name,
            &[tv_root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    store
        .set_library_intro_settings(&lib.id, true, enable_fingerprint)
        .unwrap();
    let media_id = domain::MediaId::new();
    store
        .insert_media(&domain::Media {
            id: media_id,
            kind: MediaKind::Tv,
            title: name.into(),
            year: Some(2025),
            original_title: None,
            aliases: Vec::new(),
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();
    (lib.id, media_id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_preserves_automatic_metadata_with_fingerprint_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let tv_root = dir.path().join("tv-cancel-auto");
    std::fs::create_dir_all(&tv_root).unwrap();
    let ep1_path = tv_root.join("AutoMeta.S01E01.mkv");
    let env = state_with_gated_tracks(dir.path(), ep1_path);
    let state = env.state.clone();
    let app = api::router(state.clone());

    let (lib_id, media_id) =
        seed_tv_library_and_show(&state.store(), &tv_root, "Auto Meta TV", true);
    let fids: Vec<_> = (1..=4)
        .map(|ep| {
            insert_file_in_root(
                &state.store(),
                &tv_root,
                &format!("AutoMeta.S01E{ep:02}.mkv"),
                media_id,
                UnitKey::new(1, ep),
                false,
            )
            .0
        })
        .collect();

    state.probe.try_start_workers();

    // 1. Occupy the sole metadata worker with ep1 via request_probe(Detail).
    let cov1 = state.store().file_coverage_by_id(fids[0]).unwrap().unwrap();
    state
        .probe
        .request_probe(
            &cov1,
            api::probe_manager::policy::ProbeRequestOrigin::Detail,
        )
        .unwrap();
    env.entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("ep1 must occupy metadata worker");

    // 2. Queue cold-cache ep2 via ordinary request_probe(Detail) while fingerprint is enabled.
    let cov2 = state.store().file_coverage_by_id(fids[1]).unwrap().unwrap();
    state
        .probe
        .request_probe(
            &cov2,
            api::probe_manager::policy::ProbeRequestOrigin::Detail,
        )
        .unwrap();

    // 3. Fingerprint cancel for ep2 suppresses its automatic fingerprint handoff
    //    exactly once while keeping the queued metadata unit itself alive.
    for (include_running, expected_cancelled) in [(false, 1), (true, 0)] {
        let (st, data) = post_json(
            &app,
            "/api/v1/probe/fingerprint/cancel",
            json!({ "file_id": fids[1].to_string(), "include_running": include_running }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{data}");
        assert_eq!(
            data["cancelled_units"], expected_cancelled,
            "automatic metadata handoff cancel mismatch (include_running={include_running}): {data}"
        );
        assert_eq!(data["aborted_running"], 0, "{data}");
    }

    // 4. Control: explicit single-episode recapture queued in metadata stage IS cancelled.
    let detect_url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect");
    for (idx, include_running) in [(2usize, false), (3usize, true)] {
        let ep_num = (idx + 1) as u32;
        let (st_det, det) = post_json(
            &app,
            &detect_url,
            json!({
                "season": 1,
                "episode": ep_num,
                "file_id": fids[idx].to_string(),
                "mode": "recapture"
            }),
        )
        .await;
        assert_eq!(st_det, StatusCode::OK, "{det}");
        assert_eq!(det["queued"], true);
        let (st_c, cancel_data) = post_json(
            &app,
            "/api/v1/probe/fingerprint/cancel",
            json!({ "file_id": fids[idx].to_string(), "include_running": include_running }),
        )
        .await;
        assert_eq!(st_c, StatusCode::OK, "{cancel_data}");
        assert_eq!(
            cancel_data["cancelled_units"], 1,
            "explicit recapture metadata unit must be cancelled (include_running={include_running}): {cancel_data}"
        );
    }

    // 5. Release worker -> ep2 completes metadata probe and persists its tracks.
    env.release.store(true, Ordering::Release);
    super::super::wait_until_unit_inactive(&state.store(), fids[1], "ep2 automatic metadata").await;
    let meta2 = state
        .store()
        .get_file_meta(&fids[1].to_string())
        .unwrap()
        .expect("ep2 must persist probed tracks after worker release");
    assert!(meta2.video.is_some());

    state.probe.shutdown_workers().await.unwrap();
}

struct FailingTracksProbe;
impl api::probe_manager::TracksProbe for FailingTracksProbe {
    fn probe(
        &self,
        _path: &std::path::Path,
        _control: &library::WorkControl,
    ) -> Result<(library::Tracks, Option<i64>), library::LibraryError> {
        Err(library::LibraryError::Probe(
            "simulated metadata failure".into(),
        ))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_episode_cancelled_or_failed_in_metadata_stays_in_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let tv_root = dir.path().join("tv-meta-term");
    std::fs::create_dir_all(&tv_root).unwrap();
    let ep1_path = tv_root.join("MetaTerm.S01E01.mkv");
    let env = state_with_gated_tracks(dir.path(), ep1_path);
    let state = env.state.clone();
    let app = api::router(state.clone());

    let (lib_id, media_id) =
        seed_tv_library_and_show(&state.store(), &tv_root, "Meta Term Show", false);
    let (ep1_fid, _) = insert_file_in_root(
        &state.store(),
        &tv_root,
        "MetaTerm.S01E01.mkv",
        media_id,
        UnitKey::new(1, 1),
        false,
    );
    let (ep2_fid, _) = insert_file_in_root(
        &state.store(),
        &tv_root,
        "MetaTerm.S01E02.mkv",
        media_id,
        UnitKey::new(1, 2),
        false,
    );
    let (ep3_fid, _) = insert_file_in_root(
        &state.store(),
        &tv_root,
        "MetaTerm.S01E03.mkv",
        media_id,
        UnitKey::new(1, 3),
        false,
    );

    // Seed an older succeeded fingerprint_probe job as control.
    assert!(
        state
            .store()
            .create_probe_job(
                "old-succeeded-fp",
                "fingerprint_probe",
                &media_id.to_string(),
                Some(1),
                "old-fp-scope",
                &[store::ProbeJobUnitSpec {
                    ledger_id: &ep2_fid.to_string(),
                    kind: "tv",
                    force_fingerprint: true,
                    reuse_fingerprint_cache: true,
                    overwrite_markers: true,
                    reuse_media_info_cache: true,
                }],
            )
            .unwrap()
    );
    state
        .store()
        .finish_probe_unit("old-succeeded-fp", &ep2_fid.to_string(), true, None)
        .unwrap();

    state.probe.try_start_workers();
    let cov1 = state.store().file_coverage_by_id(ep1_fid).unwrap().unwrap();
    state
        .probe
        .request_probe(
            &cov1,
            api::probe_manager::policy::ProbeRequestOrigin::Detail,
        )
        .unwrap();
    env.entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("ep1 must occupy metadata worker");

    // Submit explicit recapture on cold-cache ep2, cancel while queued in metadata, and inspect GET markers.
    let detect_url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect");
    let diag_url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1");
    let (st_det, det) = post_json(
        &app,
        &detect_url,
        json!({ "season": 1, "episode": 2, "file_id": ep2_fid.to_string(), "mode": "recapture" }),
    )
    .await;
    assert_eq!(st_det, StatusCode::OK, "{det}");
    let submitted_id = det["job"]["id"].as_str().expect("job id").to_string();

    let (st_c, c_data) = post_json(
        &app,
        "/api/v1/probe/fingerprint/cancel",
        json!({ "file_id": ep2_fid.to_string(), "include_running": true }),
    )
    .await;
    assert_eq!(st_c, StatusCode::OK, "{c_data}");
    assert_eq!(c_data["cancelled_units"], 1);

    // Release ep1 and also run a plain automatic media_probe on ep3 -> must NOT crowd out submitted_id!
    env.release.store(true, Ordering::Release);
    super::super::wait_until_unit_inactive(&state.store(), ep1_fid, "ep1 done").await;
    let cov3 = state.store().file_coverage_by_id(ep3_fid).unwrap().unwrap();
    state
        .probe
        .request_probe(
            &cov3,
            api::probe_manager::policy::ProbeRequestOrigin::Detail,
        )
        .unwrap();
    super::super::wait_until_unit_inactive(&state.store(), ep3_fid, "ep3 auto done").await;

    let (st_diag, diag) = get_markers_json(&app, &diag_url, "management-secret").await;
    assert_eq!(st_diag, StatusCode::OK, "{diag}");
    assert_eq!(diag["data"]["active"], false, "{diag}");
    assert_eq!(diag["data"]["job"]["id"], submitted_id, "{diag}");
    assert_eq!(diag["data"]["job"]["status"], "cancelled", "{diag}");
    let ep2_row = diag["data"]["episodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["file_id"] == ep2_fid.to_string())
        .expect("ep2 row");
    assert_eq!(ep2_row["detection"]["job_id"], submitted_id);
    assert_eq!(ep2_row["file_name"], "MetaTerm.S01E02.mkv");
    state.probe.shutdown_workers().await.unwrap();

    assert_failed_metadata_explicit_detect_stays_in_diagnostics().await;
}

async fn assert_failed_metadata_explicit_detect_stays_in_diagnostics() {
    let dir2 = tempfile::tempdir().unwrap();
    let tv_root2 = dir2.path().join("tv-meta-fail");
    std::fs::create_dir_all(&tv_root2).unwrap();
    let state2 = state_with_tracks_probe(dir2.path(), std::sync::Arc::new(FailingTracksProbe));
    let app2 = api::router(state2.clone());
    let (lib2, media2) = seed_tv_library_and_show(&state2.store(), &tv_root2, "Fail Meta", false);
    let (f_fail, _) = insert_file_in_root(
        &state2.store(),
        &tv_root2,
        "FailMeta.S01E01.mkv",
        media2,
        UnitKey::new(1, 1),
        false,
    );
    state2.probe.try_start_workers();
    let (st_f, det_f) = post_json(
        &app2,
        &format!("/api/v1/libraries/{lib2}/items/{media2}/markers/detect"),
        json!({ "season": 1, "episode": 1, "file_id": f_fail.to_string(), "mode": "recapture" }),
    )
    .await;
    assert_eq!(st_f, StatusCode::OK, "{det_f}");
    let failed_id = det_f["job"]["id"]
        .as_str()
        .expect("failed job id")
        .to_string();
    super::super::wait_until_unit_inactive(&state2.store(), f_fail, "failed metadata unit").await;
    let (st_d2, diag2) = get_markers_json(
        &app2,
        &format!("/api/v1/libraries/{lib2}/items/{media2}/markers?season=1"),
        "management-secret",
    )
    .await;
    assert_eq!(st_d2, StatusCode::OK, "{diag2}");
    assert_eq!(diag2["data"]["active"], false);
    assert_eq!(diag2["data"]["job"]["id"], failed_id, "{diag2}");
    assert_eq!(diag2["data"]["job"]["status"], "failed", "{diag2}");
    assert_eq!(
        diag2["data"]["episodes"][0]["file_name"],
        "FailMeta.S01E01.mkv"
    );
    state2.probe.shutdown_workers().await.unwrap();
}

#[tokio::test]
async fn chapter_refresh_does_not_report_an_episode_job_as_a_season_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let tv = dir.path().join("chapter-scope");
    std::fs::create_dir_all(&tv).unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let app = api::router(state.clone());
    let store = state.store();
    let (lib, show) = seed_tv_library_and_show(&store, &tv, "Chapter Scope", true);
    let episode = |number| {
        insert_file_in_root(
            &store,
            &tv,
            &format!("Scope.S01E{number:02}.mkv"),
            show,
            UnitKey::new(1, number),
            true,
        )
        .0
    };
    let (first, second) = (episode(1), episode(2));
    // Leave the queue idle: a genuine single-episode receipt owns only E01.
    let base = format!("/api/v1/libraries/{lib}/items/{show}");
    let (status, single) = post_json(
        &app,
        &format!("{base}/markers/detect"),
        json!({"season":1,"episode":1,"file_id":first.to_string(),"mode":"recapture"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{single}");
    assert_eq!(single["queued"], true, "{single}");
    let job_id = single["job"]["id"].as_str().unwrap();
    let (status, refresh) = post_json(
        &app,
        &format!("{base}/chapters/refresh?file_id={second}&season=1&episode=2"),
        json!({"capture_policy":"recapture"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{refresh}");
    assert!(refresh["chapters"].is_array());
    assert_eq!(
        refresh["fingerprint_refresh_already_running"], false,
        "{refresh}"
    );
    assert_eq!(refresh["fingerprint_refresh_queued"], false);
    assert!(refresh["fingerprint_refresh_job"].is_null());
    assert!(
        refresh["fingerprint_refresh_error"]
            .as_str()
            .is_some_and(|e| !e.is_empty())
    );
    assert!(store.get_probe_job(job_id).unwrap().unwrap().is_active());
    assert!(!store.is_probe_queued(&second.to_string()).unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_976_missing_duration() {
    let dir = tempfile::tempdir().unwrap();
    let fp = ControllableFingerprint::fast();
    let state = test_state(dir.path(), fp.clone());
    let app = api::router(state.clone());

    let tv_root = dir.path().join("tv-disabled");
    std::fs::create_dir_all(&tv_root).unwrap();
    let lib = state
        .store()
        .create_library(
            MediaKind::Tv,
            "Disabled Auto FP",
            &[tv_root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    state
        .store()
        .set_library_intro_settings(&lib.id, true, false)
        .unwrap();
    let media_id = domain::MediaId::new();
    state
        .store()
        .insert_media(&domain::Media {
            id: media_id,
            kind: MediaKind::Tv,
            title: "Explicit Single Ep".into(),
            year: Some(2025),
            original_title: None,
            aliases: Vec::new(),
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();

    let (hot_fid, hot_path) = insert_file_in_root(
        &state.store(),
        &tv_root,
        "Show.S01E01.mkv",
        media_id,
        UnitKey::new(1, 1),
        true,
    );
    let source = api::fingerprint_job::current_source_version(&hot_path);
    let (mut tracks, _) = api::probe_manager::TracksProbe::probe(
        &super::super::StubTracks,
        &hot_path,
        &library::WorkControl::default(),
    )
    .unwrap();
    tracks.video.as_mut().unwrap().duration_secs = None;
    let ledger = hot_fid.to_string();
    state
        .store()
        .put_file_meta_versioned(&ledger, &tracks, Some(&source), None)
        .unwrap();
    state.probe.try_start_workers();
    let (st, rec) = post_json(
        &app,
        &format!(
            "/api/v1/libraries/{}/items/{media_id}/markers/detect",
            lib.id
        ),
        json!({"season":1,"episode":1,"file_id":ledger,"mode":"recapture"}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{rec}");
    let job_id = rec["job"]["id"].as_str().unwrap();
    let job = wait_job_terminal(&state.store(), job_id).await;
    super::super::wait_until_unit_inactive(
        &state.store(),
        hot_fid,
        "review_976_missing_duration handoff",
    )
    .await;
    let info = state
        .store()
        .get_media_info_cache_version(&ledger)
        .unwrap()
        .unwrap();
    let attempts = state
        .store()
        .list_season_fingerprint_attempts(media_id, 1, 100)
        .unwrap();
    let outro_attempt = attempts
        .iter()
        .find(|a| a.ledger_id == ledger && a.kind == "outro");
    state.probe.shutdown_workers().await.unwrap();
    assert_eq!(job.kind, "media_probe", "{job:?}");
    assert_eq!(
        (info.format_duration_ms, outro_attempt.is_some()),
        (Some(1_500_000), true),
        "{job:?}, attempts={attempts:?}"
    );
    assert_eq!(outro_attempt.unwrap().window_end_ms, 1_500_000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_976_duration_and_capture_source_controls() {
    for case in ["zero", "negative", "missing_source", "hot"] {
        let dir = tempfile::tempdir().unwrap();
        let fp = ControllableFingerprint::fast();
        let state = test_state(dir.path(), fp.clone());
        let app = api::router(state.clone());
        let tv_root = dir.path().join("tv");
        std::fs::create_dir_all(&tv_root).unwrap();
        let lib = state
            .store()
            .create_library(
                MediaKind::Tv,
                "Controls",
                &[tv_root.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        let media_id = domain::MediaId::new();
        state
            .store()
            .insert_media(&domain::Media {
                id: media_id,
                kind: MediaKind::Tv,
                title: "Duration Controls".into(),
                year: Some(2025),
                original_title: None,
                aliases: Vec::new(),
                tmdb_id: None,
                douban_id: None,
                tvdb_id: None,
                bangumi_id: None,
                anilist_id: None,
            })
            .unwrap();
        let (fid, path) = insert_file_in_root(
            &state.store(),
            &tv_root,
            "Show.S01E01.mkv",
            media_id,
            UnitKey::new(1, 1),
            true,
        );
        let source = api::fingerprint_job::current_source_version(&path);
        let (mut tracks, _) = api::probe_manager::TracksProbe::probe(
            &super::super::StubTracks,
            &path,
            &library::WorkControl::default(),
        )
        .unwrap();
        let duration = match case {
            "zero" => Some(0),
            "negative" => Some(-1),
            "missing_source" => {
                tracks.audio[0].capture_source = None;
                Some(1_500_000)
            }
            "hot" => Some(1_500_000),
            _ => unreachable!(),
        };
        let ledger = fid.to_string();
        state
            .store()
            .put_file_meta_versioned(&ledger, &tracks, Some(&source), duration)
            .unwrap();
        state.probe.try_start_workers();
        let (st, rec) = post_json(
            &app,
            &format!(
                "/api/v1/libraries/{}/items/{media_id}/markers/detect",
                lib.id
            ),
            json!({"season":1,"episode":1,"file_id":ledger,"mode":"recapture"}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "case={case}: {rec}");
        let job_id = rec["job"]["id"].as_str().unwrap();
        let job = wait_job_terminal(&state.store(), job_id).await;
        state.probe.shutdown_workers().await.unwrap();
        let expected_kind = if case == "hot" {
            "fingerprint_probe"
        } else {
            "media_probe"
        };
        assert_eq!(job.kind, expected_kind, "case={case}: {job:?}");
    }
}
