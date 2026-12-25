//! Item 8 regressions: manual marker PUT/DELETE must observe source files off the Tokio
//! async worker thread (via `state.fs_work`), honor `fs_work` backpressure, and reject
//! concurrent source changes with 409 without persisting stale markers.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use domain::{Confidence, LedgerId, Media, MediaId, MediaKind, QualitySource, UnitKey};
use serde_json::{Value, json};
use store::ScannedLedger;
use tower::ServiceExt;

use super::{ControllableFingerprint, common, test_state};

const STRM_URL: &[u8] = b"https://fixture.invalid/episode-1.mkv\n";

fn seed_strm_episode(store: &api::Store, root: &Path) -> (String, MediaId, LedgerId, PathBuf) {
    let tv_root = root.join("tv_strm");
    std::fs::create_dir_all(&tv_root).unwrap();
    let lib = store
        .create_library(
            MediaKind::Tv,
            "STRM Manual",
            &[tv_root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let media_id = MediaId::new();
    store
        .insert_media(&Media {
            id: media_id,
            kind: MediaKind::Tv,
            title: "STRM Manual Test".into(),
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
    let path = tv_root.join("Show.S01E01.strm");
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
                source_version: sv.clone(),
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
    store
        .put_file_meta_versioned(
            &fid.to_string(),
            &library::Tracks {
                video: Some(Default::default()),
                ..Default::default()
            },
            Some(&sv),
            Some(1_500_000),
        )
        .unwrap();
    (lib.id, media_id, fid, path)
}

#[cfg(unix)]
fn replace_with_fifo(path: &Path) {
    std::fs::remove_file(path).unwrap();
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("mkfifo must succeed");
    assert!(status.success(), "mkfifo exited non-zero");
}

#[cfg(unix)]
async fn assert_request_does_not_block_health(
    app: &axum::Router,
    fifo_path: &Path,
    request: axum::http::Request<axum::body::Body>,
    bytes_to_write: &'static [u8],
    expected_status: StatusCode,
) -> Value {
    use std::os::unix::fs::OpenOptionsExt;

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let watchdog_fired = Arc::new(AtomicBool::new(false));
    let stop_waiter = Arc::new(AtomicBool::new(false));

    let writer_path = fifo_path.to_path_buf();
    let wf = watchdog_fired.clone();
    let sw = stop_waiter.clone();
    let writer_handle = std::thread::spawn(move || {
        let mut writer = loop {
            if sw.load(Ordering::Acquire) {
                return;
            }
            match std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&writer_path)
            {
                Ok(file) => break file,
                Err(e) if e.raw_os_error() == Some(libc::ENXIO) => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("unexpected fifo writer open error: {e}"),
            }
        };
        let _ = entered_tx.send(());
        if release_rx.recv_timeout(Duration::from_secs(2)).is_err() {
            wf.store(true, Ordering::Release);
        }
        let _ = writer.write_all(bytes_to_write);
        drop(writer);
    });

    let app_req = app.clone();
    let req_task = tokio::spawn(async move { app_req.oneshot(request).await.unwrap() });

    entered_rx
        .await
        .expect("observe_source must open the .strm FIFO");
    assert!(
        !watchdog_fired.load(Ordering::Acquire),
        "single-threaded Tokio executor was blocked by observe_source until watchdog fired"
    );

    let health = app
        .clone()
        .oneshot(common::request("GET", "/api/v1/health", None, Value::Null))
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    assert!(
        !watchdog_fired.load(Ordering::Acquire),
        "/api/v1/health must finish before observe_source is released"
    );
    assert!(
        !req_task.is_finished(),
        "manual marker request must still be waiting on FIFO while health returned"
    );

    let _ = release_tx.send(());
    let response = req_task.await.unwrap();
    stop_waiter.store(true, Ordering::Release);
    writer_handle.join().unwrap();

    assert_eq!(response.status(), expected_status);
    common::json_data(response).await
}

fn fv_token(store: &api::Store, fid: LedgerId) -> String {
    let ver = store
        .file_coverage_by_id(fid)
        .unwrap()
        .unwrap()
        .file
        .version;
    format!("{}:{}", ver.revision, ver.source_version)
}

fn fv_query(store: &api::Store, fid: LedgerId) -> String {
    let raw = fv_token(store, fid);
    url::form_urlencoded::byte_serialize(raw.as_bytes()).collect()
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn manual_put_and_delete_observe_source_do_not_block_single_threaded_tokio_executor() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let app = api::router(state.clone());
    let (lib_id, media_id, fid, strm_path) = seed_strm_episode(&state.store(), dir.path());
    let fv = fv_token(&state.store(), fid);
    let fvq = fv_query(&state.store(), fid);
    replace_with_fifo(&strm_path);

    let put_req = common::request(
        "PUT",
        &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers"),
        Some("management-secret"),
        json!({
            "file_id": fid.to_string(),
            "file_version": fv,
            "season": 1,
            "episode": 1,
            "intro_start_ms": 10_000,
            "intro_end_ms": 40_000,
            "locked": true
        }),
    );
    let saved =
        assert_request_does_not_block_health(&app, &strm_path, put_req, STRM_URL, StatusCode::OK)
            .await;
    assert_eq!(saved["intro_start_ms"], 10_000);
    assert_eq!(saved["locked"], true);

    let del_req = common::request(
        "DELETE",
        &format!(
            "/api/v1/libraries/{lib_id}/items/{media_id}/markers?file_id={fid}&season=1&episode=1&file_version={fvq}"
        ),
        Some("management-secret"),
        Value::Null,
    );
    let deleted =
        assert_request_does_not_block_health(&app, &strm_path, del_req, STRM_URL, StatusCode::OK)
            .await;
    assert_eq!(deleted["deleted"], true);
    assert!(
        state
            .store()
            .get_file_marker(fid, UnitKey::new(1, 1))
            .unwrap()
            .is_none()
    );
    state.probe.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_put_and_delete_honor_fs_work_busy_and_reject_concurrent_source_change() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let app = api::router(state.clone());
    let (lib_id, media_id, fid, strm_path) = seed_strm_episode(&state.store(), dir.path());
    let fv = fv_token(&state.store(), fid);
    let fvq = fv_query(&state.store(), fid);

    // Exhaust fs_work budget -> both PUT and DELETE must return 503 runtime.busy.
    let mut held = Vec::new();
    while let Ok(res) = state.fs_work.try_reserve() {
        held.push(res);
    }
    assert!(!held.is_empty(), "fs_work must have at least one permit");

    let put_busy = app
        .clone()
        .oneshot(common::request(
            "PUT",
            &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers"),
            Some("management-secret"),
            json!({
                "file_id": fid.to_string(),
                "file_version": fv,
                "season": 1,
                "episode": 1,
                "intro_start_ms": 5_000,
                "intro_end_ms": 35_000,
                "locked": true
            }),
        ))
        .await
        .unwrap();
    assert_eq!(put_busy.status(), StatusCode::SERVICE_UNAVAILABLE);

    let del_busy = app
        .clone()
        .oneshot(common::request(
            "DELETE",
            &format!(
                "/api/v1/libraries/{lib_id}/items/{media_id}/markers?file_id={fid}&season=1&episode=1&file_version={fvq}"
            ),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(del_busy.status(), StatusCode::SERVICE_UNAVAILABLE);
    drop(held);

    // Concurrent source file replacement -> 409 Conflict without persisting stale marker.
    std::fs::write(
        &strm_path,
        b"https://fixture.invalid/episode-1-replaced.mkv\n",
    )
    .unwrap();
    let conflict = app
        .clone()
        .oneshot(common::request(
            "PUT",
            &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers"),
            Some("management-secret"),
            json!({
                "file_id": fid.to_string(),
                "file_version": fv,
                "season": 1,
                "episode": 1,
                "intro_start_ms": 5_000,
                "intro_end_ms": 35_000,
                "locked": true
            }),
        ))
        .await
        .unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    assert!(
        state
            .store()
            .get_file_marker(fid, UnitKey::new(1, 1))
            .unwrap()
            .is_none()
    );
    state.probe.shutdown_workers().await.unwrap();
}

async fn put_manual_marker_resp(
    app: &axum::Router,
    lib_id: &str,
    media_id: MediaId,
    body: Value,
) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(common::request(
            "PUT",
            &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers"),
            Some("management-secret"),
            body,
        ))
        .await
        .unwrap();
    let status = resp.status();
    (status, common::json_body(resp).await)
}

#[cfg(unix)]
async fn assert_manual_put_duration_controls(
    state: &api::ApiState,
    app: &axum::Router,
    lib_id: &str,
    media_id: MediaId,
    fid: LedgerId,
    strm_path: &Path,
    sv: &str,
) {
    std::fs::remove_file(strm_path).unwrap();
    std::fs::write(strm_path, STRM_URL).unwrap();
    let fv = fv_token(&state.store(), fid);
    let (eq_st, eq_body) = put_manual_marker_resp(
        app,
        lib_id,
        media_id,
        json!({
            "file_id": fid.to_string(),
            "file_version": fv,
            "season": 1,
            "episode": 1,
            "intro_start_ms": 10_000,
            "intro_end_ms": 60_000,
            "locked": true
        }),
    )
    .await;
    assert_eq!(
        eq_st,
        StatusCode::OK,
        "end == duration must be allowed: {eq_body}"
    );

    state
        .store()
        .put_file_meta_versioned(
            &fid.to_string(),
            &library::Tracks {
                video: Some(Default::default()),
                ..Default::default()
            },
            Some(sv),
            Some(150_000),
        )
        .unwrap();
    let (grow_st, grow_body) = put_manual_marker_resp(
        app,
        lib_id,
        media_id,
        json!({
            "file_id": fid.to_string(),
            "file_version": fv,
            "season": 1,
            "episode": 1,
            "intro_start_ms": 10_000,
            "intro_end_ms": 90_000,
            "locked": true
        }),
    )
    .await;
    assert_eq!(
        grow_st,
        StatusCode::OK,
        "increased duration must accept 90s: {grow_body}"
    );

    let unknown_path = strm_path.parent().unwrap().join("Show.S01E02.strm");
    std::fs::write(&unknown_path, STRM_URL).unwrap();
    let unknown_fid = LedgerId::new();
    let unknown_sv = api::fingerprint_job::current_source_version(&unknown_path);
    state
        .store()
        .insert_scanned_files(
            &[ScannedLedger {
                file_id: unknown_fid,
                media_id,
                path: unknown_path.to_string_lossy().into_owned(),
                units: vec![UnitKey::new(1, 2)],
                resolution: Some("1080p".into()),
                codec: None,
                hdr: None,
                quality_source: QualitySource::Release,
                confidence: Confidence::High,
                filter_score: None,
                source_version: unknown_sv,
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
    let unk_fv = fv_token(&state.store(), unknown_fid);
    let (unk_st, unk_body) = put_manual_marker_resp(
        app,
        lib_id,
        media_id,
        json!({
            "file_id": unknown_fid.to_string(),
            "file_version": unk_fv,
            "season": 1,
            "episode": 2,
            "intro_start_ms": 10_000,
            "intro_end_ms": 90_000,
            "locked": true
        }),
    )
    .await;
    assert_eq!(
        unk_st,
        StatusCode::OK,
        "unknown duration must be accepted: {unk_body}"
    );
}

#[cfg(unix)]
fn spawn_fifo_writer_once(
    fifo_path: PathBuf,
    payload: &'static [u8],
) -> (
    tokio::sync::oneshot::Receiver<()>,
    std::sync::mpsc::Sender<()>,
    std::thread::JoinHandle<()>,
) {
    use std::os::unix::fs::OpenOptionsExt;

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let handle = std::thread::spawn(move || {
        let mut writer = loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&fifo_path)
            {
                Ok(file) => break file,
                Err(e) if e.raw_os_error() == Some(libc::ENXIO) => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("unexpected fifo writer open error: {e}"),
            }
        };
        let _ = entered_tx.send(());
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
        let _ = writer.write_all(payload);
    });
    (entered_rx, release_tx, handle)
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_put_revalidates_duration_at_commit() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let app = api::router(state.clone());
    let (lib_id, media_id, fid, strm_path) = seed_strm_episode(&state.store(), dir.path());
    let sv = api::fingerprint_job::current_source_version(&strm_path);

    state
        .store()
        .put_file_meta_versioned(
            &fid.to_string(),
            &library::Tracks {
                video: Some(Default::default()),
                ..Default::default()
            },
            Some(&sv),
            Some(120_000),
        )
        .unwrap();
    let fv = fv_token(&state.store(), fid);
    let (init_st, init_body) = put_manual_marker_resp(
        &app,
        &lib_id,
        media_id,
        json!({
            "file_id": fid.to_string(),
            "file_version": fv,
            "season": 1,
            "episode": 1,
            "intro_start_ms": 5_000,
            "intro_end_ms": 30_000,
            "locked": true
        }),
    )
    .await;
    assert_eq!(init_st, StatusCode::OK, "{init_body}");

    replace_with_fifo(&strm_path);
    let (fifo_entered_rx, fifo_release_tx, fifo_writer) =
        spawn_fifo_writer_once(strm_path.clone(), STRM_URL);

    let app_put = app.clone();
    let lib_c = lib_id.clone();
    let fv_c = fv.clone();
    let put_task = tokio::spawn(async move {
        put_manual_marker_resp(
            &app_put,
            &lib_c,
            media_id,
            json!({
                "file_id": fid.to_string(),
                "file_version": fv_c,
                "season": 1,
                "episode": 1,
                "intro_start_ms": 10_000,
                "intro_end_ms": 90_000,
                "locked": true
            }),
        )
        .await
    });
    fifo_entered_rx
        .await
        .expect("observe_source must open FIFO");

    let store_writer = state.store();
    let sv_c = sv.clone();
    let (writer_held_tx, writer_held_rx) = std::sync::mpsc::sync_channel(1);
    let (shrink_tx, shrink_rx) = std::sync::mpsc::sync_channel(1);
    let writer_thread = std::thread::spawn(move || {
        store_writer
            .library_write(|db| {
                let _ = writer_held_tx.send(());
                let _ = shrink_rx.recv_timeout(Duration::from_secs(5));
                db.put_file_meta_versioned(
                    &fid.to_string(),
                    &library::Tracks {
                        video: Some(Default::default()),
                        ..Default::default()
                    },
                    Some(&sv_c),
                    Some(60_000),
                )
            })
            .unwrap();
    });
    writer_held_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    fifo_release_tx.send(()).unwrap();
    fifo_writer.join().unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    shrink_tx.send(()).unwrap();
    writer_thread.join().unwrap();

    let (put_status, put_body) = put_task.await.unwrap();
    assert_eq!(put_status, StatusCode::BAD_REQUEST, "{put_body}");
    assert_eq!(put_body["error"]["code"], "markers.invalid", "{put_body}");

    let diag_res = app
        .clone()
        .oneshot(common::request(
            "GET",
            &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1"),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(diag_res.status(), StatusCode::OK);
    let diag = common::json_data(diag_res).await;
    assert_eq!(diag["episodes"][0]["marker"]["intro_start_ms"], 5_000);
    assert_eq!(diag["episodes"][0]["marker"]["intro_end_ms"], 30_000);

    assert_manual_put_duration_controls(&state, &app, &lib_id, media_id, fid, &strm_path, &sv)
        .await;
    state.probe.shutdown_workers().await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_delete_preserves_reidentified_file_marker() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let app = api::router(state.clone());
    let (lib_id, media_a, fid, strm_path) = seed_strm_episode(&state.store(), dir.path());

    let media_b = MediaId::new();
    state
        .store()
        .insert_media(&Media {
            id: media_b,
            kind: MediaKind::Tv,
            title: "Reidentified Target B".into(),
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

    // Hang HTTP DELETE targeting Media A inside observe_source via FIFO.
    let fvq_a = fv_query(&state.store(), fid);
    replace_with_fifo(&strm_path);
    let (entered_rx, release_tx, fifo_writer) = spawn_fifo_writer_once(strm_path.clone(), STRM_URL);
    let app_del = app.clone();
    let lib_c = lib_id.clone();
    let del_task = tokio::spawn(async move {
        let resp = app_del
            .oneshot(common::request(
                "DELETE",
                &format!(
                    "/api/v1/libraries/{lib_c}/items/{media_a}/markers?file_id={fid}&season=1&episode=1&file_version={fvq_a}"
                ),
                Some("management-secret"),
                Value::Null,
            ))
            .await
            .unwrap();
        let status = resp.status();
        (status, common::json_body(resp).await)
    });
    entered_rx
        .await
        .expect("DELETE observe_source must open FIFO");

    // Reassign file from Media A to Media B while preserving FileVersion & S01E01.
    let cov = state.store().file_coverage_by_id(fid).unwrap().unwrap();
    let rev_a = state.store().media_revision(media_a).unwrap().unwrap();
    let moved = state
        .store()
        .reassign_files(
            &store::library_write::ReassignFiles {
                files: vec![(fid, cov.file.version.clone())],
                from: media_a,
                to: media_b,
                expected_media_revision: rev_a,
            },
            1_700_000_000_000,
        )
        .unwrap();
    assert_eq!(moved, 1);

    // Replace FIFO path with regular .strm having identical content, then PUT B's locked marker.
    std::fs::remove_file(&strm_path).unwrap();
    std::fs::write(&strm_path, STRM_URL).unwrap();
    let fv_b = fv_token(&state.store(), fid);
    let (put_st, put_body) = put_manual_marker_resp(
        &app,
        &lib_id,
        media_b,
        json!({
            "file_id": fid.to_string(),
            "file_version": fv_b,
            "season": 1,
            "episode": 1,
            "intro_start_ms": 20_000,
            "intro_end_ms": 50_000,
            "locked": true
        }),
    )
    .await;
    assert_eq!(put_st, StatusCode::OK, "{put_body}");

    // Release stale DELETE for Media A -> must fail with 409 chapters.source_changed and keep B's marker.
    release_tx.send(()).unwrap();
    fifo_writer.join().unwrap();
    let (status, body) = del_task.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "chapters.source_changed", "{body}");
    let kept = state
        .store()
        .get_file_marker(fid, UnitKey::new(1, 1))
        .unwrap()
        .expect("Media B marker must remain intact");
    assert_eq!(
        (kept.intro_start_ms, kept.intro_end_ms, kept.locked),
        (Some(20_000), Some(50_000), true)
    );
    state.probe.shutdown_workers().await.unwrap();
}

#[path = "manual_async_obs/episode_removal.rs"]
mod episode_removal;
#[path = "manual_async_obs/version_binding.rs"]
mod version_binding;
