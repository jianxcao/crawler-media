//! Round 27 Markers Task 1: explicit episode marker detection must revalidate
//! library work acceptance and file coverage inside the Library write transaction.

use std::path::Path;
use std::time::Duration;

use axum::http::StatusCode;
use domain::{Confidence, LedgerId, MediaId, MediaKind, QualitySource, UnitKey};
use serde_json::{Value, json};
use store::ScannedLedger;
use tower::ServiceExt;

use super::{
    ControllableFingerprint, STRM_URL, common, replace_with_fifo, seed_strm_episode,
    spawn_fifo_writer_once, test_state,
};

async fn post_detect_resp(
    app: &axum::Router,
    lib_id: &str,
    media_id: MediaId,
    body: Value,
) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(common::request(
            "POST",
            &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect"),
            Some("management-secret"),
            body,
        ))
        .await
        .unwrap();
    (resp.status(), common::json_body(resp).await)
}

fn rebind_file_to_episode(data_dir: &Path, fid: LedgerId, episode: i32) {
    let conn = rusqlite::Connection::open(data_dir.join("data/library.db")).unwrap();
    conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
    conn.execute(
        "DELETE FROM library_units WHERE preferred_file_id = ?1",
        rusqlite::params![fid.to_string()],
    )
    .unwrap();
    conn.execute(
        "UPDATE library_file_units SET episode = ?2 WHERE file_id = ?1",
        rusqlite::params![fid.to_string(), episode],
    )
    .unwrap();
    conn.execute_batch("COMMIT;").unwrap();
}

fn clear_media_info_cache(data_dir: &Path, fid: LedgerId) {
    let conn = rusqlite::Connection::open(data_dir.join("data/library.db")).unwrap();
    conn.execute(
        "DELETE FROM file_details WHERE file_id = ?1",
        rusqlite::params![fid.to_string()],
    )
    .unwrap();
}

fn seed_second_tv_library(store: &api::Store, root: &Path) -> (String, MediaId, LedgerId) {
    let other_root = root.join("tv_survivor");
    std::fs::create_dir_all(&other_root).unwrap();
    let survivor = store
        .create_library(
            MediaKind::Tv,
            "STRM Survivor",
            &[other_root.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap();
    let media_id = MediaId::new();
    store
        .insert_media(&domain::Media {
            id: media_id,
            kind: MediaKind::Tv,
            title: "Survivor Show".into(),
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
    let path = other_root.join("Survivor.S01E01.strm");
    std::fs::write(&path, STRM_URL).unwrap();
    let fid = LedgerId::new();
    let sv = api::fingerprint_job::current_source_version(&path);
    store
        .insert_scanned_files(
            &[ScannedLedger {
                file_id: fid,
                media_id,
                path: path.to_string_lossy().into_owned(),
                units: vec![UnitKey::new(1, 1)],
                resolution: Some("1080p".into()),
                codec: None,
                hdr: None,
                quality_source: QualitySource::Release,
                confidence: Confidence::High,
                filter_score: None,
                source_version: sv,
                source_digest: None,
                size_bytes: None,
                created_ns: None,
                modified_ns: None,
                artwork: Default::default(),
                observations: Vec::new(),
            }],
            1,
        )
        .unwrap();
    (survivor.id, media_id, fid)
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round27_episode_detect_after_freeze() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let app = api::router(state.clone());
    let (lib_id, media_id, fid, strm_path) = seed_strm_episode(&state.store(), dir.path());
    let (survivor_lib, survivor_media, survivor_fid) =
        seed_second_tv_library(&state.store(), dir.path());
    clear_media_info_cache(dir.path(), fid);

    replace_with_fifo(&strm_path);
    let (entered_rx, release_tx, fifo_writer) = spawn_fifo_writer_once(strm_path.clone(), STRM_URL);

    let app_req = app.clone();
    let lib_c = lib_id.clone();
    let req_task = tokio::spawn(async move {
        post_detect_resp(
            &app_req,
            &lib_c,
            media_id,
            json!({
                "season": 1,
                "episode": 1,
                "file_id": fid.to_string(),
                "mode": "recapture",
            }),
        )
        .await
    });

    tokio::time::timeout(Duration::from_secs(5), entered_rx)
        .await
        .expect("current_source_version must open STRM FIFO")
        .unwrap();

    // Freeze library removal and cancel its queued probe work before releasing the FIFO read.
    state.store().begin_library_removal(&lib_id).unwrap();
    let _ = state
        .store()
        .cancel_queued_probe_work(Some(&lib_id), "library_removed");
    release_tx.send(()).unwrap();
    fifo_writer.join().unwrap();

    let (status, body) = req_task.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "markers.conflict", "{body}");
    assert!(
        state
            .store()
            .active_probe_job_for_scope(&format!("ledger:{fid}"))
            .unwrap()
            .is_none(),
        "frozen library must not accept a late media_probe job"
    );

    // Control: surviving TV library still accepts explicit episode detect.
    let (surv_st, surv_body) = post_detect_resp(
        &app,
        &survivor_lib,
        survivor_media,
        json!({
            "season": 1,
            "episode": 1,
            "file_id": survivor_fid.to_string(),
            "mode": "recapture",
        }),
    )
    .await;
    assert_eq!(surv_st, StatusCode::OK, "{surv_body}");
    assert_eq!(surv_body["data"]["queued"], true, "{surv_body}");
    assert!(
        state
            .store()
            .active_probe_job_for_scope(&format!("ledger:{survivor_fid}"))
            .unwrap()
            .is_some()
    );
    state.probe.shutdown_workers().await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round27_episode_detect_controls_removed_rebound_mixed_and_paused() {
    // 1) Rebound to another episode during STRM read -> 409 markers.conflict, no job created.
    {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let state = test_state(dir.path(), ControllableFingerprint::fast());
        let app = api::router(state.clone());
        let (lib_id, media_id, fid, strm_path) = seed_strm_episode(&state.store(), dir.path());
        clear_media_info_cache(dir.path(), fid);

        replace_with_fifo(&strm_path);
        let (entered_rx, release_tx, fifo_writer) =
            spawn_fifo_writer_once(strm_path.clone(), STRM_URL);
        let app_req = app.clone();
        let lib_c = lib_id.clone();
        let req_task = tokio::spawn(async move {
            post_detect_resp(
                &app_req,
                &lib_c,
                media_id,
                json!({
                    "season": 1,
                    "episode": 1,
                    "file_id": fid.to_string(),
                    "mode": "recapture",
                }),
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(5), entered_rx)
            .await
            .unwrap()
            .unwrap();
        rebind_file_to_episode(dir.path(), fid, 2);
        release_tx.send(()).unwrap();
        fifo_writer.join().unwrap();

        let (st, body) = req_task.await.unwrap();
        assert_eq!(st, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "markers.conflict", "{body}");
        assert!(
            state
                .store()
                .active_probe_job_for_scope(&format!("ledger:{fid}"))
                .unwrap()
                .is_none()
        );
        state.probe.shutdown_workers().await.unwrap();
    }

    // 2) Multi-version episode batch: version B rebound mid-read -> whole batch rolls back,
    //    version A neither gets a new job nor has its dormant job wrongly cancelled.
    {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let state = test_state(dir.path(), ControllableFingerprint::fast());
        let app = api::router(state.clone());
        let pause_res = app
            .clone()
            .oneshot(common::request(
                "POST",
                "/api/v1/probe/pause",
                Some("management-secret"),
                json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(pause_res.status(), StatusCode::OK);
        let (lib_id, media_id, fid_a, path_a) = seed_strm_episode(&state.store(), dir.path());
        let path_b = path_a.parent().unwrap().join("Show.S01E01.2160p.strm");
        std::fs::write(&path_b, STRM_URL).unwrap();
        let fid_b = LedgerId::new();
        let sv_b = api::fingerprint_job::current_source_version(&path_b);
        state
            .store()
            .insert_scanned_files(
                &[ScannedLedger {
                    file_id: fid_b,
                    media_id,
                    path: path_b.to_string_lossy().into_owned(),
                    units: vec![UnitKey::new(1, 1)],
                    resolution: Some("2160p".into()),
                    codec: None,
                    hdr: None,
                    quality_source: QualitySource::Release,
                    confidence: Confidence::High,
                    filter_score: None,
                    source_version: sv_b,
                    source_digest: None,
                    size_bytes: None,
                    created_ns: None,
                    modified_ns: None,
                    artwork: Default::default(),
                    observations: Vec::new(),
                }],
                1,
            )
            .unwrap();
        let (first_fid, second_fid, second_path) = if fid_a.to_string() < fid_b.to_string() {
            (fid_a, fid_b, path_b.clone())
        } else {
            (fid_b, fid_a, path_a.clone())
        };
        let dormant_id = "dormant-ep-job";
        assert!(
            state
                .store()
                .create_probe_job(
                    dormant_id,
                    "media_probe",
                    &media_id.to_string(),
                    Some(1),
                    &format!("ledger:{first_fid}"),
                    &[store::ProbeJobUnitSpec {
                        ledger_id: &first_fid.to_string(),
                        kind: "tv",
                        force_fingerprint: false,
                        reuse_fingerprint_cache: true,
                        overwrite_markers: false,
                        reuse_media_info_cache: true,
                    }],
                )
                .unwrap()
        );

        replace_with_fifo(&second_path);
        let (entered_rx, release_tx, fifo_writer) =
            spawn_fifo_writer_once(second_path.clone(), STRM_URL);
        let app_req = app.clone();
        let lib_c = lib_id.clone();
        let req_task = tokio::spawn(async move {
            post_detect_resp(
                &app_req,
                &lib_c,
                media_id,
                json!({
                    "season": 1,
                    "episode": 1,
                    "mode": "recapture",
                }),
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(5), entered_rx)
            .await
            .unwrap()
            .unwrap();
        rebind_file_to_episode(dir.path(), second_fid, 2);
        release_tx.send(()).unwrap();
        fifo_writer.join().unwrap();

        let (st, body) = req_task.await.unwrap();
        assert_eq!(st, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "markers.conflict", "{body}");
        let kept = state
            .store()
            .active_probe_job_for_scope(&format!("ledger:{first_fid}"))
            .unwrap()
            .expect("dormant job on sibling must survive rolled-back batch");
        assert_eq!(kept.id, dormant_id);
        assert!(
            state
                .store()
                .active_probe_job_for_scope(&format!("ledger:{second_fid}"))
                .unwrap()
                .is_none()
        );
        state.probe.shutdown_workers().await.unwrap();
    }

    // 3) Valid library + background paused: both cache-hit and cache-miss explicit detect succeed.
    {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let state = test_state(dir.path(), ControllableFingerprint::fast());
        let app = api::router(state.clone());
        let pause_res = app
            .clone()
            .oneshot(common::request(
                "POST",
                "/api/v1/probe/pause",
                Some("management-secret"),
                json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(pause_res.status(), StatusCode::OK);
        let (lib_id, media_id, fid_hit, path_hit) = seed_strm_episode(&state.store(), dir.path());
        let path_miss = path_hit.parent().unwrap().join("Show.S01E02.strm");
        std::fs::write(&path_miss, STRM_URL).unwrap();
        let fid_miss = LedgerId::new();
        let sv_miss = api::fingerprint_job::current_source_version(&path_miss);
        state
            .store()
            .insert_scanned_files(
                &[ScannedLedger {
                    file_id: fid_miss,
                    media_id,
                    path: path_miss.to_string_lossy().into_owned(),
                    units: vec![UnitKey::new(1, 2)],
                    resolution: Some("1080p".into()),
                    codec: None,
                    hdr: None,
                    quality_source: QualitySource::Release,
                    confidence: Confidence::High,
                    filter_score: None,
                    source_version: sv_miss,
                    source_digest: None,
                    size_bytes: None,
                    created_ns: None,
                    modified_ns: None,
                    artwork: Default::default(),
                    observations: Vec::new(),
                }],
                1,
            )
            .unwrap();

        let (st_hit, b_hit) = post_detect_resp(
            &app,
            &lib_id,
            media_id,
            json!({
                "season": 1,
                "episode": 1,
                "file_id": fid_hit.to_string(),
                "mode": "recapture",
            }),
        )
        .await;
        assert_eq!(st_hit, StatusCode::OK, "{b_hit}");
        assert_eq!(b_hit["data"]["queued"], true, "{b_hit}");
        let job_hit = state
            .store()
            .active_probe_job_for_scope(&format!("ledger:{fid_hit}"))
            .unwrap()
            .unwrap();
        assert_eq!(job_hit.kind, "fingerprint_probe");

        let (st_miss, b_miss) = post_detect_resp(
            &app,
            &lib_id,
            media_id,
            json!({
                "season": 1,
                "episode": 2,
                "file_id": fid_miss.to_string(),
                "mode": "recapture",
            }),
        )
        .await;
        assert_eq!(st_miss, StatusCode::OK, "{b_miss}");
        assert_eq!(b_miss["data"]["queued"], true, "{b_miss}");
        let job_miss = state
            .store()
            .active_probe_job_for_scope(&format!("ledger:{fid_miss}"))
            .unwrap()
            .unwrap();
        assert_eq!(job_miss.kind, "media_probe");
        state.probe.shutdown_workers().await.unwrap();
    }
}
