//! Public-seam contract tests for standalone intro/outro fingerprint queue control,
//! targeted season/episode detection, in-flight cancellation, diagnostics, and manual CRUD.

#[path = "management/common.rs"]
mod common;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use domain::{Confidence, LedgerId, Media, MediaId, MediaKind, QualitySource, UnitKey};
use downloader::MemoryDownloader;
use parking_lot::Mutex;
use serde_json::{Value, json};
use store::ScannedLedger;
use tower::ServiceExt;

struct StubTracks;

impl api::probe_manager::TracksProbe for StubTracks {
    fn probe(
        &self,
        _path: &Path,
        _control: &library::WorkControl,
    ) -> Result<(library::Tracks, Option<i64>), library::LibraryError> {
        Ok((
            library::Tracks {
                video: Some(library::VideoTrack {
                    codec: Some("h264".into()),
                    width: Some(1920),
                    height: Some(1080),
                    duration_secs: Some(1_500.0),
                    ..Default::default()
                }),
                audio: vec![library::AudioTrack {
                    stream_index: Some(0),
                    codec: Some("aac".into()),
                    channels: Some(2),
                    is_default: true,
                    capture_source: Some(marker::CaptureSourceFacts {
                        audio_stream_index: 0,
                        format_start_time_us: Some(0),
                        stream_start_pts: Some(0),
                        stream_time_base: Some("1/16000".into()),
                        codec_name: Some("aac".into()),
                        native_sample_rate: Some(48_000),
                        audio_channels: Some(2),
                        provenance: "fixture".into(),
                    }),
                    ..Default::default()
                }],
                subtitles: Vec::new(),
            },
            Some(1_500_000),
        ))
    }
}

type CaptureMetricsFn = dyn Fn(usize) -> (Option<u64>, bool) + Send + Sync;

struct ControllableFingerprint {
    block_capture: AtomicBool,
    entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    captured_paths: Mutex<Vec<std::path::PathBuf>>,
    metrics_fn: Option<Arc<CaptureMetricsFn>>,
    capture_seq: std::sync::atomic::AtomicUsize,
}

impl ControllableFingerprint {
    fn fast() -> Arc<Self> {
        Arc::new(Self {
            block_capture: AtomicBool::new(false),
            entered: Mutex::new(None),
            captured_paths: Mutex::new(Vec::new()),
            metrics_fn: None,
            capture_seq: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn with_metrics(f: impl Fn(usize) -> (Option<u64>, bool) + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            block_capture: AtomicBool::new(false),
            entered: Mutex::new(None),
            captured_paths: Mutex::new(Vec::new()),
            metrics_fn: Some(Arc::new(f)),
            capture_seq: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn blocking() -> (Arc<Self>, std::sync::mpsc::Receiver<()>) {
        let (tx, rx) = std::sync::mpsc::channel();
        (
            Arc::new(Self {
                block_capture: AtomicBool::new(true),
                entered: Mutex::new(Some(tx)),
                captured_paths: Mutex::new(Vec::new()),
                metrics_fn: None,
                capture_seq: std::sync::atomic::AtomicUsize::new(0),
            }),
            rx,
        )
    }

    fn blocking_with_metrics(
        f: impl Fn(usize) -> (Option<u64>, bool) + Send + Sync + 'static,
    ) -> (Arc<Self>, std::sync::mpsc::Receiver<()>) {
        let (tx, rx) = std::sync::mpsc::channel();
        (
            Arc::new(Self {
                block_capture: AtomicBool::new(true),
                entered: Mutex::new(Some(tx)),
                captured_paths: Mutex::new(Vec::new()),
                metrics_fn: Some(Arc::new(f)),
                capture_seq: std::sync::atomic::AtomicUsize::new(0),
            }),
            rx,
        )
    }

    fn reset_entered(&self) -> std::sync::mpsc::Receiver<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        *self.entered.lock() = Some(tx);
        rx
    }
}

impl marker::FingerprintEngine for ControllableFingerprint {
    fn extract_at(
        &self,
        _path: &Path,
        _start_secs: u32,
        _duration_secs: u32,
        _control: &marker::WorkControl,
    ) -> Result<marker::AudioFingerprint, String> {
        Ok((0..400).map(|i| (i as u32) + 10).collect())
    }

    fn find_common_segment(
        &self,
        _first: &[u32],
        _second: &[u32],
        _min_duration_secs: f32,
        _max_duration_secs: f32,
    ) -> Option<marker::CommonSegment> {
        Some(marker::CommonSegment {
            start1_sec: 15.0,
            end1_sec: 45.0,
            start2_sec: 15.0,
            end2_sec: 45.0,
            duration_sec: 30.0,
            score: 1.0,
        })
    }
}

impl marker::FingerprintCaptureEngine for ControllableFingerprint {
    fn capture_window_controlled(
        &self,
        request: &marker::CaptureRequest,
        control: &marker::WorkControl,
    ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
        if self.block_capture.load(Ordering::Acquire) {
            if let Some(tx) = self.entered.lock().take() {
                let _ = tx.send(());
            }
            let started = Instant::now();
            while self.block_capture.load(Ordering::Acquire)
                && !control.is_cancelled()
                && started.elapsed() < Duration::from_secs(10)
            {
                std::thread::sleep(Duration::from_millis(15));
            }
            if control.is_cancelled() {
                return Err(marker::CaptureFailure {
                    kind: marker::CaptureFailureKind::Cancelled,
                    message: "Library work cancelled".into(),
                    metrics: marker::CaptureMetrics::default(),
                });
            }
        }
        let dur_ms = request.window.duration_ms();
        self.captured_paths.lock().push(request.path.clone());
        let seq = self.capture_seq.fetch_add(1, Ordering::SeqCst);
        let (input_bytes, measurement_complete) =
            self.metrics_fn.as_ref().map_or((None, false), |f| f(seq));
        let num_words = (dur_ms / 120).max(32) as usize;
        Ok(marker::CapturedFingerprint {
            window: request.window.clone(),
            words: (0..num_words).map(|i| (i as u32) + 100).collect(),
            pcm_duration_ms: Some(dur_ms),
            metrics: marker::CaptureMetrics {
                time_mapping_version: 3,
                pcm_frame_ms: 20,
                audio_stream_index: Some(0),
                source_facts: Some(marker::CaptureSourceFacts {
                    audio_stream_index: 0,
                    format_start_time_us: Some(0),
                    stream_start_pts: Some(0),
                    stream_time_base: Some("1/16000".into()),
                    codec_name: Some("aac".into()),
                    native_sample_rate: Some(48_000),
                    audio_channels: Some(2),
                    provenance: "fixture".into(),
                }),
                pcm_timeline: marker::PcmTimeline::Contiguous,
                contiguous_pcm_start_ms: Some(request.window.start_ms),
                elapsed_ms: 2,
                pcm_bytes: (num_words * 4) as u64,
                input_bytes,
                measurement_complete,
                ..Default::default()
            },
        })
    }

    fn capture_window_from_source_controlled(
        &self,
        request: &marker::CaptureRequest,
        _source: &marker::CaptureSourceFacts,
        control: &marker::WorkControl,
    ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
        self.capture_window_controlled(request, control)
    }

    fn capture_window(
        &self,
        request: &marker::CaptureRequest,
    ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
        self.capture_window_controlled(request, &marker::WorkControl::default())
    }
}

fn test_state(root: &Path, fp: Arc<ControllableFingerprint>) -> api::ApiState {
    let root_buf = root.to_path_buf();
    let base = std::thread::spawn(move || {
        common::state(
            &root_buf,
            Arc::new(common::Fixtures {
                requests: Mutex::new(Vec::new()),
                bodies: HashMap::new(),
            }),
            Arc::new(MemoryDownloader::new(root_buf.join("dl"))),
        )
    })
    .join()
    .unwrap();
    base.with_probe_engines(fp.clone(), fp, Arc::new(StubTracks))
        .unwrap()
}

fn seed_tv_library_and_episodes(
    store: &api::Store,
    root: &Path,
    episodes: &[u32],
    with_multi_unit: bool,
) -> (String, MediaId, Vec<LedgerId>, Option<LedgerId>) {
    let tv_root = root.join("tv");
    std::fs::create_dir_all(&tv_root).unwrap();
    let lib = store
        .create_library(
            MediaKind::Tv,
            "TV",
            &[tv_root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    store
        .set_library_intro_settings(&lib.id, true, true)
        .unwrap();
    let media_id = MediaId::new();
    store
        .insert_media(&Media {
            id: media_id,
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            original_title: None,
            aliases: Vec::new(),
            tmdb_id: Some("95396".into()),
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();
    let mut ids = Vec::new();
    for (idx, &ep) in episodes.iter().enumerate() {
        let path = tv_root.join(format!("Severance.S01E{ep:02}.mkv"));
        std::fs::write(&path, format!("ep-{ep}")).unwrap();
        let fid = LedgerId::new();
        let sv = api::fingerprint_job::current_source_version(&path);
        store
            .insert_scanned_files(
                &[ScannedLedger {
                    file_id: fid,
                    media_id,
                    path: path.to_string_lossy().into_owned(),
                    units: vec![UnitKey::new(1, ep as i32)],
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
                idx as i64 + 1,
            )
            .unwrap();
        ids.push(fid);
    }
    let multi = if with_multi_unit {
        let path = tv_root.join("Severance.S01E11E12.mkv");
        std::fs::write(&path, b"ep-11-12").unwrap();
        let sv = api::fingerprint_job::current_source_version(&path);
        let fid = LedgerId::new();
        store
            .insert_scanned_files(
                &[ScannedLedger {
                    file_id: fid,
                    media_id,
                    path: path.to_string_lossy().into_owned(),
                    units: vec![UnitKey::new(1, 11), UnitKey::new(1, 12)],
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
                episodes.len() as i64 + 1,
            )
            .unwrap();
        Some(fid)
    } else {
        None
    };
    (lib.id, media_id, ids, multi)
}

async fn wait_until_fingerprint_queued(store: &api::Store, fid: LedgerId) {
    let fid_str = fid.to_string();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let meta = store.get_media_info_cache_version(&fid_str).unwrap();
        let active = store.active_probe_unit_for_ledger(&fid_str).unwrap();
        let fp_queued = active.is_some_and(|u| {
            u.stage == store::ProbeDispatchStage::Fingerprint && u.status == "queued"
        });
        if meta.is_some() && fp_queued {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "metadata probe or fingerprint stage handoff did not settle while fingerprint paused"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_until_unit_inactive(store: &api::Store, fid: LedgerId, msg: &str) {
    let fid_str = fid.to_string();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if store
            .active_probe_unit_for_ledger(&fid_str)
            .unwrap()
            .is_none()
        {
            return;
        }
        assert!(Instant::now() < deadline, "{msg}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fingerprint_settings_and_pause_decouple_from_metadata_probe() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    state.probe.try_start_workers();
    let app = api::router(state.clone());

    let res = app
        .clone()
        .oneshot(common::request(
            "GET",
            "/api/v1/settings/probe/fingerprint",
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        common::json_data(res).await,
        json!({ "workers": 1, "paused": false })
    );

    let bad = app
        .clone()
        .oneshot(common::request(
            "PUT",
            "/api/v1/settings/probe/fingerprint",
            Some("management-secret"),
            json!({ "workers": 0, "paused": false }),
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

    let paused_res = app
        .clone()
        .oneshot(common::request(
            "POST",
            "/api/v1/probe/fingerprint/pause",
            Some("management-secret"),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(paused_res.status(), StatusCode::OK);
    assert_eq!(common::json_data(paused_res).await["paused"], true);

    let (_lib_id, _media_id, ep_ids, _) =
        seed_tv_library_and_episodes(&state.store(), dir.path(), &[1], false);
    let cov = state
        .store()
        .file_coverage_by_id(ep_ids[0])
        .unwrap()
        .unwrap();
    state
        .probe
        .request_probe(&cov, api::probe_manager::policy::ProbeRequestOrigin::Detail)
        .unwrap();

    wait_until_fingerprint_queued(&state.store(), ep_ids[0]).await;
    let fp_status = app
        .clone()
        .oneshot(common::request(
            "GET",
            "/api/v1/probe/fingerprint/status",
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    let fp_data = common::json_data(fp_status).await;
    assert_eq!(fp_data["paused"], true);
    assert_eq!(fp_data["queued_fingerprint"], 1);
    assert_eq!(fp_data["running_fingerprint"], 0);

    let resumed = app
        .clone()
        .oneshot(common::request(
            "POST",
            "/api/v1/probe/fingerprint/resume",
            Some("management-secret"),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(resumed.status(), StatusCode::OK);
    wait_until_unit_inactive(
        &state.store(),
        ep_ids[0],
        "fingerprint did not drain after resume",
    )
    .await;
    state.probe.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_fingerprint_aborts_in_flight_capture() {
    let dir = tempfile::tempdir().unwrap();
    let (fp, entered_rx) = ControllableFingerprint::blocking();
    let state = test_state(dir.path(), fp);
    state.probe.try_start_workers();
    let app = api::router(state.clone());

    let (_lib_id, media_id, ep_ids, _) =
        seed_tv_library_and_episodes(&state.store(), dir.path(), &[1], false);
    let cov = state
        .store()
        .file_coverage_by_id(ep_ids[0])
        .unwrap()
        .unwrap();
    state
        .probe
        .request_probe(&cov, api::probe_manager::policy::ProbeRequestOrigin::Detail)
        .unwrap();

    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("capture did not start");

    let cancel_started = Instant::now();
    let res = app
        .clone()
        .oneshot(common::request(
            "POST",
            "/api/v1/probe/fingerprint/cancel",
            Some("management-secret"),
            json!({ "media_id": media_id.to_string(), "season": 1, "include_running": true }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let receipt = common::json_data(res).await;
    assert!(receipt["aborted_running"].as_u64().unwrap_or(0) >= 1);

    wait_until_unit_inactive(
        &state.store(),
        ep_ids[0],
        "in-flight fingerprint unit did not terminate after cancel",
    )
    .await;
    assert!(cancel_started.elapsed() < Duration::from_secs(5));
    state.probe.shutdown_workers().await.unwrap();
}

async fn wait_season_markers_done(
    app: &axum::Router,
    lib_id: &str,
    media_id: domain::MediaId,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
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
        assert_eq!(res.status(), StatusCode::OK);
        let data = common::json_data(res).await;
        if data["active"] == false && data["job"]["status"] == "succeeded" {
            return data;
        }
        assert!(
            Instant::now() < deadline,
            "season detect did not finish: {data}"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_season_detect_diagnostics_and_manual_marker_crud() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    state.probe.try_start_workers();
    let app = api::router(state.clone());

    let _ = app
        .clone()
        .oneshot(common::request(
            "POST",
            "/api/v1/probe/fingerprint/pause",
            Some("management-secret"),
            json!({}),
        ))
        .await
        .unwrap();

    let (lib_id, media_id, ep_ids, multi_id) =
        seed_tv_library_and_episodes(&state.store(), dir.path(), &[1, 2, 3], true);
    let multi_id = multi_id.unwrap();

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
    let detect_data = common::json_data(detect).await;
    assert_eq!(detect_data["queued"], true);
    assert_eq!(detect_data["skipped_multi_unit"], 1);

    let diag = wait_season_markers_done(&app, &lib_id, media_id).await;

    let episodes = diag["episodes"].as_array().unwrap();
    assert!(
        episodes
            .iter()
            .any(|e| e["file_id"] == multi_id.to_string() && e["multi_unit"] == true)
    );
    for &ep_id in &ep_ids {
        let row = episodes
            .iter()
            .find(|e| e["file_id"] == ep_id.to_string())
            .expect("episode row");
        assert_eq!(row["marker"]["intro_start_ms"], 15_000);
        assert_eq!(row["marker"]["intro_end_ms"], 45_000);
        assert_eq!(row["marker"]["source"], "fingerprint");
    }

    let fv0 = {
        let ver = state
            .store()
            .file_coverage_by_id(ep_ids[0])
            .unwrap()
            .unwrap()
            .file
            .version;
        format!("{}:{}", ver.revision, ver.source_version)
    };
    let put = app
        .clone()
        .oneshot(common::request(
            "PUT",
            &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers"),
            Some("management-secret"),
            json!({
                "file_id": ep_ids[0].to_string(),
                "file_version": fv0,
                "season": 1,
                "episode": 1,
                "intro_start_ms": 8_000,
                "intro_end_ms": 38_000,
                "outro_start_ms": 1_410_000,
                "outro_end_ms": 1_490_000,
                "locked": true
            }),
        ))
        .await
        .unwrap();
    assert_eq!(put.status(), StatusCode::OK);
    let saved = common::json_data(put).await;
    assert_eq!(saved["locked"], true);
    assert_eq!(saved["source"], "manual");
    assert_eq!(saved["intro_start_ms"], 8_000);

    let enc_fv0 = url::form_urlencoded::byte_serialize(fv0.as_bytes()).collect::<String>();
    let del = app
        .clone()
        .oneshot(common::request(
            "DELETE",
            &format!(
                "/api/v1/libraries/{lib_id}/items/{media_id}/markers?file_id={}&season=1&episode=1&file_version={enc_fv0}",
                ep_ids[0]
            ),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(del.status(), StatusCode::OK);
    assert!(
        state
            .store()
            .get_file_marker(ep_ids[0], UnitKey::new(1, 1))
            .unwrap()
            .is_none()
    );
    state.probe.shutdown_workers().await.unwrap();
}

#[path = "marker_standalone_control/review_fixes.rs"]
mod review_fixes;

#[path = "marker_standalone_control/review_round2.rs"]
mod review_round2;

#[path = "marker_standalone_control/manual_async_obs.rs"]
mod manual_async_obs;

#[path = "marker_standalone_control/followup_round3.rs"]
mod followup_round3;

mod round9_diag {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn seed_finished_job(
        store: &api::Store,
        id: &str,
        kind: &str,
        media_id: MediaId,
        ledger_id: &str,
        force_fp: bool,
        overwrite: bool,
        status: &str,
    ) {
        store
            .create_probe_job(
                id,
                kind,
                &media_id.to_string(),
                Some(1),
                &format!("scope:{id}"),
                &[store::ProbeJobUnitSpec {
                    ledger_id,
                    kind,
                    force_fingerprint: force_fp,
                    reuse_fingerprint_cache: !overwrite,
                    overwrite_markers: overwrite,
                    reuse_media_info_cache: false,
                }],
            )
            .unwrap();
        store
            .finish_probe_unit_with_status(
                id,
                ledger_id,
                status,
                None,
                (status == "failed").then_some("older failure"),
            )
            .unwrap();
    }

    #[tokio::test]
    async fn season_diagnostics_retains_succeeded_and_partial_explicit_single_episode_media_probe_jobs()
     {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let state = test_state(dir.path(), ControllableFingerprint::fast());
        let app = api::router(state.clone());
        let (lib1_id, media_id, ep_ids, _) =
            seed_tv_library_and_episodes(&state.store(), dir.path(), &[1, 2], false);

        // Seed a second library containing a file for the same media_id/season.
        let lib2_root = dir.path().join("tv-other");
        std::fs::create_dir_all(&lib2_root).unwrap();
        let lib2 = state
            .store()
            .create_library(
                MediaKind::Tv,
                "TV-Other",
                &[lib2_root.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        let p_other = lib2_root.join("Severance.S01E01.mkv");
        std::fs::write(&p_other, b"other").unwrap();
        let lib2_file = LedgerId::new();
        state
            .store()
            .insert_scanned_files(
                &[ScannedLedger {
                    file_id: lib2_file,
                    media_id,
                    path: p_other.to_string_lossy().into_owned(),
                    units: vec![UnitKey::new(1, 1)],
                    resolution: Some("1080p".into()),
                    codec: None,
                    hdr: None,
                    quality_source: QualitySource::Release,
                    confidence: Confidence::High,
                    filter_score: None,
                    source_version: api::fingerprint_job::current_source_version(&p_other),
                    source_digest: None,
                    size_bytes: None,
                    created_ns: None,
                    modified_ns: None,
                    artwork: Default::default(),
                    observations: Vec::new(),
                }],
                99,
            )
            .unwrap();
        assert_ne!(lib2.id, lib1_id);

        // Seed an earlier failed marker_refresh job so fallback-to-old-failure is caught.
        let ep0 = ep_ids[0].to_string();
        let ep1 = ep_ids[1].to_string();
        seed_finished_job(
            &state.store(),
            "job-old-failed-r9",
            "marker_refresh",
            media_id,
            &ep0,
            true,
            true,
            "failed",
        );

        // Trigger explicit single-episode detection on uncached ep0 -> creates media_probe job.
        let resp = app
            .clone()
            .oneshot(common::request(
                "POST",
                &format!("/api/v1/libraries/{lib1_id}/items/{media_id}/markers/detect"),
                Some("management-secret"),
                json!({ "season": 1, "episode": 1, "mode": "recapture" }),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let queued = common::json_data(resp).await;
        let explicit_job_id = queued["job"]["id"].as_str().unwrap().to_string();
        assert_eq!(
            state
                .store()
                .get_probe_job(&explicit_job_id)
                .unwrap()
                .unwrap()
                .kind,
            "media_probe"
        );

        // Drive the explicit single-episode media_probe job to terminal succeeded.
        state
            .store()
            .finish_probe_unit_with_status(&explicit_job_id, &ep0, "succeeded", None, None)
            .unwrap();

        let get_diag = || async {
            let r = app
                .clone()
                .oneshot(common::request(
                    "GET",
                    &format!("/api/v1/libraries/{lib1_id}/items/{media_id}/markers?season=1"),
                    Some("management-secret"),
                    Value::Null,
                ))
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
            common::json_data(r).await
        };

        let diag = get_diag().await;
        assert_eq!(
            diag["job"]["id"].as_str(),
            Some(explicit_job_id.as_str()),
            "succeeded explicit media_probe must not fall back to older failed job: {diag}"
        );
        assert_eq!(diag["job"]["status"].as_str(), Some("succeeded"));

        // Ordinary background media_probe & another library's explicit job must NOT override lib1's job.
        seed_finished_job(
            &state.store(),
            "job-bg-meta-r9",
            "media_probe",
            media_id,
            &ep1,
            false,
            false,
            "succeeded",
        );
        seed_finished_job(
            &state.store(),
            "job-other-lib-r9",
            "media_probe",
            media_id,
            &lib2_file.to_string(),
            true,
            true,
            "succeeded",
        );
        let diag_after_noise = get_diag().await;
        assert_eq!(
            diag_after_noise["job"]["id"].as_str(),
            Some(explicit_job_id.as_str()),
            "background media_probe or other-library explicit job must not override lib1: {diag_after_noise}"
        );

        // A partial explicit media_probe job in lib1 must also be surfaced as latest marker job.
        seed_finished_job(
            &state.store(),
            "job-explicit-partial-r9",
            "media_probe",
            media_id,
            &ep0,
            true,
            true,
            "partial",
        );
        let diag_partial = get_diag().await;
        assert_eq!(
            diag_partial["job"]["id"].as_str(),
            Some("job-explicit-partial-r9"),
            "partial explicit media_probe must be surfaced: {diag_partial}"
        );
        assert_eq!(diag_partial["job"]["status"].as_str(), Some("partial"));
    }
}

#[path = "marker_standalone_control/round12_version_diagnostics.rs"]
mod round12_version_diagnostics;

mod round14_diagnostics {
    //! Round 14 diagnostics TDD regressions:
    //! - Item 3: per-file detection ordering is independent of when sibling episodes finish in parent jobs.
    //! - Item 4: queued analysis unit must not mask a running fingerprint capture as `analyzing`.
    //! - Item 6: job `queue_wait_ms` is computed from persisted `started_at_ms - created_at_ms`.

    use axum::http::StatusCode;
    use domain::{Confidence, LedgerId, QualitySource, UnitKey};
    use serde_json::{Value, json};
    use store::{ProbeDispatchStage, ProbeJobUnitSpec, ScannedLedger};
    use tower::ServiceExt;

    use super::{ControllableFingerprint, common, seed_tv_library_and_episodes, test_state};

    async fn get_markers_data(app: &axum::Router, url: &str) -> Value {
        let resp = app
            .clone()
            .oneshot(common::request(
                "GET",
                url,
                Some("management-secret"),
                Value::Null,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        common::json_data(resp).await
    }

    fn find_row_by_file(diag: &Value, file_id: LedgerId) -> &Value {
        let target = file_id.to_string();
        diag["episodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["file_id"].as_str() == Some(target.as_str()))
            .expect("file row must exist")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn per_file_diagnostics_order_is_independent_of_sibling_finish_time() {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), ControllableFingerprint::fast());
        let app = api::router(state.clone());

        let (lib_id, media_id, ep_ids, _) =
            seed_tv_library_and_episodes(&state.store(), dir.path(), &[1, 2], false);
        let (ep1, ep2) = (ep_ids[0], ep_ids[1]);
        let (ep1_s, ep2_s) = (ep1.to_string(), ep2.to_string());
        let media_s = media_id.to_string();
        let url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1");

        // Seed a second file for E01 to verify multi-file same-episode isolation too.
        let ep1_row = state.store().file_coverage_by_id(ep1).unwrap().unwrap();
        let ep1_alt_path = ep1_row.file.path.with_file_name("Severance.S01E01.alt.mkv");
        std::fs::write(&ep1_alt_path, b"alt1").unwrap();
        let ep1_alt = LedgerId::new();
        let alt_sv = api::fingerprint_job::current_source_version(&ep1_alt_path);
        state
            .store()
            .insert_scanned_files(
                &[ScannedLedger {
                    file_id: ep1_alt,
                    media_id,
                    path: ep1_alt_path.to_string_lossy().into_owned(),
                    units: vec![UnitKey::new(1, 1)],
                    resolution: Some("2160p".into()),
                    codec: None,
                    hdr: None,
                    quality_source: QualitySource::Release,
                    confidence: Confidence::High,
                    filter_score: None,
                    source_version: alt_sv,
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
        let ep1_alt_s = ep1_alt.to_string();

        // 1. Batch job A covers E01, E01-alt, and E02.
        let job_a = format!("job-a-{}", uuid::Uuid::new_v4());
        assert!(
            state
                .store()
                .create_probe_job(
                    &job_a,
                    "marker_refresh",
                    &media_s,
                    Some(1),
                    &format!("scope:{job_a}"),
                    &[
                        ProbeJobUnitSpec {
                            ledger_id: &ep1_s,
                            kind: "fingerprint",
                            force_fingerprint: true,
                            reuse_fingerprint_cache: false,
                            overwrite_markers: true,
                            reuse_media_info_cache: true,
                        },
                        ProbeJobUnitSpec {
                            ledger_id: &ep1_alt_s,
                            kind: "fingerprint",
                            force_fingerprint: true,
                            reuse_fingerprint_cache: false,
                            overwrite_markers: true,
                            reuse_media_info_cache: true,
                        },
                        ProbeJobUnitSpec {
                            ledger_id: &ep2_s,
                            kind: "fingerprint",
                            force_fingerprint: true,
                            reuse_fingerprint_cache: false,
                            overwrite_markers: true,
                            reuse_media_info_cache: true,
                        },
                    ],
                )
                .unwrap()
        );
        // E01 fails early in A; E01-alt succeeds in A; E02 keeps running in A.
        state
            .store()
            .finish_probe_unit(&job_a, &ep1_s, false, Some("batch-a-e1-failed"))
            .unwrap();
        state
            .store()
            .finish_probe_unit(&job_a, &ep1_alt_s, true, None)
            .unwrap();
        state
            .store()
            .start_probe_unit(&job_a, &ep2_s, ProbeDispatchStage::Metadata)
            .unwrap();

        // 2. Retry job B runs for E01 alone and finishes BEFORE job A finishes.
        let job_b = format!("job-b-{}", uuid::Uuid::new_v4());
        assert!(
            state
                .store()
                .create_probe_job(
                    &job_b,
                    "media_probe",
                    &media_s,
                    Some(1),
                    &format!("scope:{job_b}"),
                    &[ProbeJobUnitSpec {
                        ledger_id: &ep1_s,
                        kind: "media_probe",
                        force_fingerprint: true,
                        reuse_fingerprint_cache: false,
                        overwrite_markers: true,
                        reuse_media_info_cache: false,
                    }],
                )
                .unwrap()
        );
        state
            .store()
            .finish_probe_unit_with_status(
                &job_b,
                &ep1_s,
                "failed",
                None,
                Some("retry-b-e1-failed"),
            )
            .unwrap();
        state
            .store()
            .finish_probe_job(&job_b, false, Some("retry-b-e1-failed"))
            .unwrap();

        // Before A finishes: E01 -> B, E01-alt -> A, E02 -> A (running).
        let diag_before = get_markers_data(&app, &url).await;
        assert_eq!(
            find_row_by_file(&diag_before, ep1)["detection"]["job_id"],
            job_b
        );
        assert_eq!(
            find_row_by_file(&diag_before, ep1)["detection"]["error"],
            "retry-b-e1-failed"
        );
        assert_eq!(
            find_row_by_file(&diag_before, ep1_alt)["detection"]["job_id"],
            job_a
        );
        assert_eq!(
            find_row_by_file(&diag_before, ep2)["detection"]["job_id"],
            job_a
        );

        // 3. Sleep briefly so job A's finished_at_ms is strictly LATER than job B's, then finish E02 in A.
        std::thread::sleep(std::time::Duration::from_millis(15));
        let ep2_ver = state
            .store()
            .file_coverage_by_id(ep2)
            .unwrap()
            .unwrap()
            .file
            .version;
        let ep2_outcome = json!({
            "status": "verified",
            "source_revision": ep2_ver.revision,
            "source_version": ep2_ver.source_version,
            "kinds": {
                "intro": { "status": "verified", "decision": "verified", "reason": Value::Null },
                "outro": { "status": "no_match", "decision": "no_match", "reason": Value::Null }
            }
        })
        .to_string();
        state
            .store()
            .put_probe_detection_outcome(&job_a, &ep2_s, &ep2_outcome)
            .unwrap();
        state
            .store()
            .finish_probe_unit(&job_a, &ep2_s, true, None)
            .unwrap();
        state
            .store()
            .finish_probe_job(&job_a, false, Some("batch-a-e1-failed"))
            .unwrap();

        // After A finishes: E01 MUST STILL report retry B (not regress to A!), E01-alt & E02 report A!
        let diag_after = get_markers_data(&app, &url).await;
        let row_e1 = find_row_by_file(&diag_after, ep1);
        assert_eq!(
            row_e1["detection"]["job_id"], job_b,
            "E01 must keep retry B after sibling E02 finishes A later: {diag_after}"
        );
        assert_eq!(row_e1["detection"]["error"], "retry-b-e1-failed");
        assert_eq!(
            find_row_by_file(&diag_after, ep1_alt)["detection"]["job_id"],
            job_a
        );
        assert_eq!(
            find_row_by_file(&diag_after, ep2)["detection"]["job_id"],
            job_a
        );
        assert_eq!(
            find_row_by_file(&diag_after, ep2)["detection"]["intro"]["decision"],
            "verified"
        );

        state.probe.shutdown_workers().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_analysis_unit_does_not_mask_running_capture_as_analyzing() {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), ControllableFingerprint::fast());
        let app = api::router(state.clone());

        let (lib_id, media_id, ep_ids, _) =
            seed_tv_library_and_episodes(&state.store(), dir.path(), &[1, 2], false);
        let (ep1, ep2) = (ep_ids[0], ep_ids[1]);
        let (ep1_s, ep2_s) = (ep1.to_string(), ep2.to_string());
        let media_s = media_id.to_string();
        let url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1");

        let job_id = format!("job-phase-{}", uuid::Uuid::new_v4());
        assert!(
            state
                .store()
                .create_probe_job(
                    &job_id,
                    "marker_refresh",
                    &media_s,
                    Some(1),
                    &format!("scope:{job_id}"),
                    &[
                        ProbeJobUnitSpec {
                            ledger_id: &ep1_s,
                            kind: "fingerprint",
                            force_fingerprint: true,
                            reuse_fingerprint_cache: false,
                            overwrite_markers: true,
                            reuse_media_info_cache: true,
                        },
                        ProbeJobUnitSpec {
                            ledger_id: &ep2_s,
                            kind: "fingerprint",
                            force_fingerprint: true,
                            reuse_fingerprint_cache: false,
                            overwrite_markers: true,
                            reuse_media_info_cache: true,
                        },
                    ],
                )
                .unwrap()
        );

        // 1. Only queued units -> `queued`.
        assert_eq!(get_markers_data(&app, &url).await["job"]["phase"], "queued");

        // 2. E01 running metadata -> `probing_metadata`.
        assert!(
            state
                .store()
                .start_probe_unit(&job_id, &ep1_s, ProbeDispatchStage::Metadata)
                .unwrap()
        );
        assert_eq!(
            get_markers_data(&app, &url).await["job"]["phase"],
            "probing_metadata"
        );

        // 3. E01 advances to `analysis/queued`, E02 runs `fingerprint/running` -> MUST be `capturing`!
        assert!(
            state
                .store()
                .advance_probe_unit_to_fingerprint(&job_id, &ep1_s)
                .unwrap()
        );
        assert!(
            state
                .store()
                .start_probe_unit(&job_id, &ep1_s, ProbeDispatchStage::Fingerprint)
                .unwrap()
        );
        let ep1_cov = state.store().file_coverage_by_id(ep1).unwrap().unwrap();
        state
            .store()
            .put_fingerprint_cache(
                &ep1_s,
                &store::FingerprintCacheEntry {
                    cache_key: "ctx-phase".into(),
                    algorithm_version: 1,
                    sample_duration_secs: 180,
                    media_duration_ms: Some(1_500_000),
                    intro: marker::CapturedFingerprint {
                        window: marker::SampleWindow::new(0, 180_000),
                        words: vec![1, 2, 3],
                        pcm_duration_ms: Some(180_000),
                        metrics: Default::default(),
                    },
                    outro: None,
                },
            )
            .unwrap();
        let participant = state
            .store()
            .prepare_probe_analysis(&store::ProbeAnalysisRequest {
                dispatch: store::ProbeDispatchId {
                    job_id: job_id.clone(),
                    ledger_id: ep1_s.clone(),
                    stage: ProbeDispatchStage::Fingerprint,
                },
                target: ep1_cov,
                season: 1,
                sampling_mode: "full_window".into(),
                analysis_policy_key: "p1".into(),
                analysis_policy_json: "{}".into(),
                capture_context_key: "ctx-phase".into(),
                required_kinds: vec![],
                selected_audio_index: None,
            })
            .unwrap();
        assert!(
            state
                .store()
                .advance_probe_unit_to_analysis(&participant)
                .unwrap()
        );
        assert!(
            state
                .store()
                .advance_probe_unit_to_fingerprint(&job_id, &ep2_s)
                .unwrap()
        );
        assert!(
            state
                .store()
                .start_probe_unit(&job_id, &ep2_s, ProbeDispatchStage::Fingerprint)
                .unwrap()
        );
        let diag_mixed = get_markers_data(&app, &url).await;
        assert_eq!(
            diag_mixed["job"]["phase"], "capturing",
            "queued analysis unit must NOT mask running fingerprint capture: {diag_mixed}"
        );

        // 4. Claim E01 analysis (`analysis/running`) -> `analyzing`.
        let claim = state
            .store()
            .claim_probe_analysis("claim-phase-1", &[participant])
            .unwrap()
            .expect("analysis claim should succeed");
        assert_eq!(
            get_markers_data(&app, &url).await["job"]["phase"],
            "analyzing"
        );
        drop(claim);

        // 5. E01 finishes analysis (`analysis/succeeded`) while E02 is still capturing -> `capturing`.
        state
            .store()
            .finish_probe_unit(&job_id, &ep1_s, true, None)
            .unwrap();
        let diag_post_e1 = get_markers_data(&app, &url).await;
        assert_eq!(
            diag_post_e1["job"]["phase"], "capturing",
            "terminal analysis unit must NOT mask running fingerprint capture: {diag_post_e1}"
        );

        // 6. E02 finishes -> job terminal (`succeeded`).
        state
            .store()
            .finish_probe_unit(&job_id, &ep2_s, true, None)
            .unwrap();
        state.store().finish_probe_job(&job_id, true, None).unwrap();
        assert_eq!(
            get_markers_data(&app, &url).await["job"]["phase"],
            "succeeded"
        );

        state.probe.shutdown_workers().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn job_queue_wait_ms_computed_from_persisted_timestamps_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), ControllableFingerprint::fast());
        let app = api::router(state.clone());

        let (lib_id, media_id, ep_ids, _) =
            seed_tv_library_and_episodes(&state.store(), dir.path(), &[1], false);
        let ep1_s = ep_ids[0].to_string();
        let media_s = media_id.to_string();
        let url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1");

        // 1. Queued job (not yet started): queue_wait_ms must be null.
        let job_id = format!("job-qwait-{}", uuid::Uuid::new_v4());
        assert!(
            state
                .store()
                .create_probe_job(
                    &job_id,
                    "marker_refresh",
                    &media_s,
                    Some(1),
                    &format!("scope:{job_id}"),
                    &[ProbeJobUnitSpec {
                        ledger_id: &ep1_s,
                        kind: "fingerprint",
                        force_fingerprint: true,
                        reuse_fingerprint_cache: false,
                        overwrite_markers: true,
                        reuse_media_info_cache: true,
                    }],
                )
                .unwrap()
        );
        let diag_queued = get_markers_data(&app, &url).await;
        assert!(
            diag_queued["job"]["queue_wait_ms"].is_null(),
            "unstarted job must report null queue_wait_ms: {diag_queued}"
        );
        assert!(diag_queued["job"]["priority_wait_ms"].is_null());

        // 2. Zero queue wait (`started_at_ms == created_at_ms`): queue_wait_ms == 0.
        assert!(
            state
                .store()
                .start_probe_unit(&job_id, &ep1_s, ProbeDispatchStage::Metadata)
                .unwrap()
        );
        state
            .store()
            .with_writer(store::Db::Library, |conn| {
                conn.execute(
                    "UPDATE probe_jobs SET started_at_ms = created_at_ms WHERE id = ?1",
                    [&job_id],
                )?;
                Ok(())
            })
            .unwrap();
        let diag_zero = get_markers_data(&app, &url).await;
        assert_eq!(
            diag_zero["job"]["queue_wait_ms"], 0,
            "started_at_ms == created_at_ms must report 0: {diag_zero}"
        );

        // 3. Positive queue wait (`started_at_ms = created_at_ms + 125`): queue_wait_ms == 125.
        state
            .store()
            .with_writer(store::Db::Library, |conn| {
                conn.execute(
                    "UPDATE probe_jobs SET started_at_ms = created_at_ms + 125 WHERE id = ?1",
                    [&job_id],
                )?;
                Ok(())
            })
            .unwrap();
        let diag_pos = get_markers_data(&app, &url).await;
        assert_eq!(
            diag_pos["job"]["queue_wait_ms"], 125,
            "started_at_ms = created_at_ms + 125 must report 125: {diag_pos}"
        );
        assert!(diag_pos["job"]["priority_wait_ms"].is_null());

        // 4. Terminal job survives Store reopen with identical queue_wait_ms == 125.
        state
            .store()
            .finish_probe_unit(&job_id, &ep1_s, true, None)
            .unwrap();
        state.store().finish_probe_job(&job_id, true, None).unwrap();
        state.probe.shutdown_workers().await.unwrap();
        drop(app);
        drop(state);

        let reopened = test_state(dir.path(), ControllableFingerprint::fast());
        let reopened_app = api::router(reopened.clone());
        let diag_reopened = get_markers_data(&reopened_app, &url).await;
        assert_eq!(diag_reopened["job"]["id"], job_id);
        assert_eq!(diag_reopened["job"]["status"], "succeeded");
        assert_eq!(
            diag_reopened["job"]["queue_wait_ms"], 125,
            "reopened Store must preserve persisted queue_wait_ms: {diag_reopened}"
        );
        assert!(diag_reopened["job"]["priority_wait_ms"].is_null());
        reopened.probe.shutdown_workers().await.unwrap();
    }
}

mod round15_version {
    use std::path::{Path, PathBuf};

    use axum::http::StatusCode;
    use domain::{
        Confidence, FileVersion, LedgerId, Media, MediaId, MediaKind, QualitySource, UnitKey,
    };
    use serde_json::Value;
    use store::{ProbeJobUnitSpec, ScannedLedger};
    use tower::ServiceExt;

    use super::{ControllableFingerprint, common, test_state};

    fn seed_tv_library(
        store: &api::Store,
        root: &Path,
        title: &str,
        files: &[(&str, &[u8], UnitKey)],
    ) -> (String, MediaId, Vec<(LedgerId, PathBuf)>) {
        let lib_root = root.join(format!("tv_{title}"));
        std::fs::create_dir_all(&lib_root).unwrap();
        let lib = store
            .create_library(
                MediaKind::Tv,
                title,
                &[lib_root.to_str().unwrap()],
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
                title: title.into(),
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
        let mut out = Vec::with_capacity(files.len());
        let mut scanned = Vec::with_capacity(files.len());
        for (filename, bytes, unit) in files {
            let path = lib_root.join(filename);
            std::fs::write(&path, bytes).unwrap();
            let fid = LedgerId::new();
            let sv = api::fingerprint_job::current_source_version(&path);
            scanned.push(ScannedLedger {
                file_id: fid,
                media_id,
                path: path.to_string_lossy().into_owned(),
                units: vec![*unit],
                resolution: Some("1080p".into()),
                codec: None,
                hdr: None,
                quality_source: QualitySource::Release,
                confidence: Confidence::High,
                filter_score: None,
                source_version: sv,
                source_digest: None,
                size_bytes: Some(bytes.len() as i64),
                created_ns: None,
                modified_ns: None,
                artwork: Default::default(),
                observations: Vec::new(),
            });
            out.push((fid, path));
        }
        store.insert_scanned_files(&scanned, 1).unwrap();
        (lib.id, media_id, out)
    }

    fn create_explicit_metadata_job(
        store: &api::Store,
        media_id: MediaId,
        fid: LedgerId,
        season: u32,
    ) -> String {
        let job_id = format!("job-{}", uuid::Uuid::new_v4());
        let fid_s = fid.to_string();
        let media_s = media_id.to_string();
        assert!(
            store
                .create_probe_job(
                    &job_id,
                    "media_probe",
                    &media_s,
                    Some(season),
                    &format!("scope:{job_id}"),
                    &[ProbeJobUnitSpec {
                        ledger_id: &fid_s,
                        kind: "tv",
                        force_fingerprint: true,
                        reuse_fingerprint_cache: false,
                        overwrite_markers: true,
                        reuse_media_info_cache: false,
                    }],
                )
                .unwrap()
        );
        job_id
    }

    fn replace_source_with_version(
        store: &api::Store,
        lib_id: &str,
        fid: LedgerId,
        source_version: String,
        size_bytes: u64,
    ) -> FileVersion {
        let prev = store
            .file_coverage_by_id(fid)
            .unwrap()
            .unwrap()
            .file
            .version;
        let scope = store::library_write::WriteScope {
            library_id: lib_id.parse().unwrap(),
            config_revision: 0,
        };
        store
            .replace_file_source(
                &scope,
                fid,
                &prev,
                &library::SourceObservation {
                    source_version,
                    content_digest: None,
                    size_bytes: Some(size_bytes),
                    created_ns: None,
                    modified_ns: None,
                },
                1_700_000_000_000,
            )
            .unwrap()
    }

    async fn get_markers(app: &axum::Router, url: &str) -> Value {
        let resp = app
            .clone()
            .oneshot(common::request(
                "GET",
                url,
                Some("management-secret"),
                Value::Null,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        common::json_data(resp).await
    }

    fn episode_row_for_file(payload: &Value, fid: LedgerId) -> Value {
        let fid_s = fid.to_string();
        payload["episodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["file_id"] == fid_s)
            .cloned()
            .expect("episode row for file_id must exist")
    }

    async fn assert_revision_source_and_multifile_controls(dir: &Path) {
        let state = test_state(dir, ControllableFingerprint::fast());
        let app = api::router(state.clone());
        let (lib_id, media_id, files) = seed_tv_library(
            &state.store(),
            dir,
            "R15Controls",
            &[
                ("Show.S01E01.A.strm", b"v1-a", UnitKey::new(1, 1)),
                ("Show.S01E01.B.strm", b"v1-b", UnitKey::new(1, 1)),
            ],
        );
        let (fid_a, _) = &files[0];
        let (fid_b, _) = &files[1];
        let url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1");

        // Both files fail in metadata stage on V1.
        let job_a = create_explicit_metadata_job(&state.store(), media_id, *fid_a, 1);
        state
            .store()
            .finish_probe_unit(&job_a, &fid_a.to_string(), false, Some("decode-a-v1"))
            .unwrap();
        let job_b = create_explicit_metadata_job(&state.store(), media_id, *fid_b, 1);
        state
            .store()
            .finish_probe_unit(&job_b, &fid_b.to_string(), false, Some("decode-b-v1"))
            .unwrap();

        // Revision-only change on file A (same source_version, bumped revision).
        let ver_a1 = state
            .store()
            .file_coverage_by_id(*fid_a)
            .unwrap()
            .unwrap()
            .file
            .version;
        let ver_a2 = replace_source_with_version(
            &state.store(),
            &lib_id,
            *fid_a,
            ver_a1.source_version.clone(),
            4,
        );
        assert_ne!(ver_a2.revision, ver_a1.revision);
        assert_eq!(ver_a2.source_version, ver_a1.source_version);

        let after_rev = get_markers(&app, &url).await;
        assert!(
            episode_row_for_file(&after_rev, *fid_a)["detection"].is_null(),
            "revision-only change must not inherit previous failure: {after_rev}"
        );
        assert_eq!(
            episode_row_for_file(&after_rev, *fid_b)["detection"]["error"],
            "decode-b-v1",
            "sibling file on same episode must keep its own V1 failure"
        );

        // Source-version-only mismatch check (same revision, different source_version).
        let ver_b = state
            .store()
            .file_coverage_by_id(*fid_b)
            .unwrap()
            .unwrap()
            .file
            .version;
        let changed_sv = FileVersion {
            revision: ver_b.revision,
            source_version: format!("{}-other", ver_b.source_version),
        };
        assert!(
            state
                .store()
                .latest_probe_unit_for_ledger_version(&fid_b.to_string(), &changed_sv)
                .unwrap()
                .is_none(),
            "source_version-only change must not match previous unit"
        );

        // Plain metadata-only refresh on file A (V2) must stay filtered out.
        let meta_only_job = format!("job-{}", uuid::Uuid::new_v4());
        assert!(
            state
                .store()
                .create_probe_job(
                    &meta_only_job,
                    "media_probe",
                    &media_id.to_string(),
                    Some(1),
                    &format!("scope:{meta_only_job}"),
                    &[ProbeJobUnitSpec {
                        ledger_id: &fid_a.to_string(),
                        kind: "tv",
                        force_fingerprint: false,
                        reuse_fingerprint_cache: false,
                        overwrite_markers: false,
                        reuse_media_info_cache: false,
                    }],
                )
                .unwrap()
        );
        state
            .store()
            .finish_probe_unit(&meta_only_job, &fid_a.to_string(), false, Some("meta-only"))
            .unwrap();
        let after_meta = get_markers(&app, &url).await;
        assert!(episode_row_for_file(&after_meta, *fid_a)["detection"].is_null());

        // Cancelled same-version explicit recapture on file A (V2) must remain visible.
        let cancel_job = create_explicit_metadata_job(&state.store(), media_id, *fid_a, 1);
        let summary = state
            .store()
            .cancel_fingerprint_probe_work(
                &store::FingerprintCancelScope {
                    file_id: Some(fid_a.to_string()),
                    include_running: true,
                    ..Default::default()
                },
                "cancelled-v2",
            )
            .unwrap();
        assert_eq!(summary.cancelled_units, 1);
        let after_cancel = get_markers(&app, &url).await;
        let row_a = episode_row_for_file(&after_cancel, *fid_a);
        assert_eq!(row_a["detection"]["job_id"], cancel_job);
        assert_eq!(row_a["detection"]["status"], "cancelled");
        assert_eq!(row_a["detection"]["error"], "cancelled-v2");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replacement_does_not_inherit_unversioned_failure() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let state = test_state(dir.path(), ControllableFingerprint::fast());
        let app = api::router(state.clone());

        let (lib_id, media_id, files) = seed_tv_library(
            &state.store(),
            dir.path(),
            "R15FailVer",
            &[("R15FailVer.S01E01.strm", b"v1-payload", UnitKey::new(1, 1))],
        );
        let (fid, path) = &files[0];
        let fid_s = fid.to_string();
        let url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1");

        // 1. V1 explicit recapture fails in metadata stage (detection_outcome_json is NULL).
        let job_v1 = create_explicit_metadata_job(&state.store(), media_id, *fid, 1);
        state
            .store()
            .finish_probe_unit(&job_v1, &fid_s, false, Some("decode-v1"))
            .unwrap();

        let diag_v1 = get_markers(&app, &url).await;
        let old_row = episode_row_for_file(&diag_v1, *fid);
        assert_eq!(old_row["detection"]["job_id"], job_v1);
        assert_eq!(old_row["detection"]["status"], "failed");
        assert_eq!(old_row["detection"]["error"], "decode-v1");

        // 2. Replace file source to V2 -> new file_version, detection MUST be null.
        std::fs::write(path, b"v2-payload-longer").unwrap();
        let sv2 = api::fingerprint_job::current_source_version(path);
        let _ver_v2 = replace_source_with_version(&state.store(), &lib_id, *fid, sv2, 17);

        let diag_v2 = get_markers(&app, &url).await;
        let new_row = episode_row_for_file(&diag_v2, *fid);
        assert_eq!(old_row["detection"]["error"], "decode-v1");
        assert_ne!(new_row["file_version"], old_row["file_version"]);
        assert!(
            new_row["detection"].is_null(),
            "V2 must not inherit V1 metadata failure: {new_row}"
        );

        // 3. Reopen Store on same directory -> V2 detection is still null.
        drop(app);
        drop(state);
        let reopened = test_state(dir.path(), ControllableFingerprint::fast());
        let reopened_app = api::router(reopened.clone());
        let diag_reopen = get_markers(&reopened_app, &url).await;
        let reopen_row = episode_row_for_file(&diag_reopen, *fid);
        assert_eq!(reopen_row["file_version"], new_row["file_version"]);
        assert!(
            reopen_row["detection"].is_null(),
            "V2 must remain clean after Store reopen: {reopen_row}"
        );

        // 4. Start V2 detection -> active V2 job is visible; then V2 fails -> V2's own error is visible.
        let job_v2 = create_explicit_metadata_job(&reopened.store(), media_id, *fid, 1);
        let diag_active = get_markers(&reopened_app, &url).await;
        let active_row = episode_row_for_file(&diag_active, *fid);
        assert_eq!(active_row["detection"]["job_id"], job_v2);
        assert_eq!(active_row["detection"]["status"], "queued");

        reopened
            .store()
            .finish_probe_unit(&job_v2, &fid_s, false, Some("decode-v2"))
            .unwrap();
        let diag_v2_fail = get_markers(&reopened_app, &url).await;
        let failed_v2_row = episode_row_for_file(&diag_v2_fail, *fid);
        assert_eq!(failed_v2_row["detection"]["job_id"], job_v2);
        assert_eq!(failed_v2_row["detection"]["status"], "failed");
        assert_eq!(failed_v2_row["detection"]["error"], "decode-v2");

        // 5. Controls: revision-only, source_version-only, metadata-only, cancel, multi-file.
        let ctrl_dir = tempfile::tempdir_in("/tmp").unwrap();
        assert_revision_source_and_multifile_controls(ctrl_dir.path()).await;
    }
}

mod round18_local_detect_reads {
    use std::num::NonZeroUsize;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::http::StatusCode;
    use serde_json::json;
    use tower::ServiceExt;

    use super::{ControllableFingerprint, common, seed_tv_library_and_episodes, test_state};

    static MARKER_READS: AtomicUsize = AtomicUsize::new(0);
    static DURATION_READS: AtomicUsize = AtomicUsize::new(0);

    fn observe_library_sql(event: rusqlite::trace::TraceEvent<'_>) {
        if let rusqlite::trace::TraceEvent::Stmt(_, sql) = event {
            if sql.contains("FROM file_markers") {
                MARKER_READS.fetch_add(1, Ordering::SeqCst);
            }
            if sql.contains("FROM file_details") {
                DURATION_READS.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    #[tokio::test]
    async fn local_season_detect_skips_cloud_marker_and_duration_queries() {
        let episodes: Vec<u32> = (1..=12).collect();
        for mode in ["recapture", "reuse_valid"] {
            let dir = tempfile::tempdir_in("/tmp").unwrap();
            let fp = ControllableFingerprint::fast();
            let state = test_state(dir.path(), fp)
                .with_library_read_pool_size(NonZeroUsize::new(1).unwrap())
                .unwrap();
            let (lib_id, media_id, ep_ids, _) =
                seed_tv_library_and_episodes(&state.store(), dir.path(), &episodes, false);
            assert_eq!(ep_ids.len(), 12);

            MARKER_READS.store(0, Ordering::SeqCst);
            DURATION_READS.store(0, Ordering::SeqCst);
            state
                .store()
                .with_read(store::Db::Library, |conn| {
                    conn.trace_v2(
                        rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT,
                        Some(observe_library_sql),
                    );
                    Ok(())
                })
                .unwrap();

            let app = api::router(state.clone());
            let resp = app
                .oneshot(common::request(
                    "POST",
                    &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect"),
                    Some("management-secret"),
                    json!({ "season": 1, "mode": mode }),
                ))
                .await
                .unwrap();
            let status = resp.status();
            let data = common::json_data(resp).await;

            state
                .store()
                .with_read(store::Db::Library, |conn| {
                    conn.trace_v2(rusqlite::trace::TraceEventCodes::empty(), None);
                    Ok(())
                })
                .unwrap();

            assert_eq!(status, StatusCode::OK, "mode={mode} body={data}");
            assert_eq!(data["queued"], true, "mode={mode} body={data}");
            assert_eq!(data["job"]["total"], 12, "mode={mode} body={data}");
            assert_eq!(
                (
                    MARKER_READS.load(Ordering::SeqCst),
                    DURATION_READS.load(Ordering::SeqCst),
                ),
                (0, 0),
                "mode={mode}: local season detect must not run cloud marker/duration preparation queries"
            );
        }
    }
}

#[path = "marker_standalone_control/diagnostics_scale.rs"]
mod diagnostics_scale;

mod round22_metrics_and_sampling {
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
}
