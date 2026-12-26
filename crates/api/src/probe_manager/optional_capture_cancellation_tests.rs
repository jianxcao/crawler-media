use crate::scrape_store::ScrapeStoreExt;
use marker::fingerprint::capture_types::{
    CaptureFailure, CaptureFailureKind, CaptureMetrics, CaptureRequest, CapturedFingerprint,
    FingerprintCaptureEngine,
};

struct OptionalCapture {
    entered: Mutex<Option<tokio::sync::oneshot::Sender<marker::WorkControl>>>,
    released: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    stopped: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

impl FingerprintCaptureEngine for OptionalCapture {
    fn capture_window(
        &self,
        request: &CaptureRequest,
    ) -> Result<CapturedFingerprint, CaptureFailure> {
        self.capture_window_controlled(request, &marker::WorkControl::default())
    }

    fn capture_window_controlled(
        &self,
        request: &CaptureRequest,
        control: &marker::WorkControl,
    ) -> Result<CapturedFingerprint, CaptureFailure> {
        if let Some(entered) = self.entered.lock().take() {
            let _ = entered.send(control.clone());
            let (released, changed) = self.released.as_ref();
            let mut guard = released.lock().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while !*guard && !control.is_cancelled() && std::time::Instant::now() < deadline {
                let result = changed
                    .wait_timeout(guard, std::time::Duration::from_millis(10))
                    .unwrap();
                guard = result.0;
            }
        }
        if control.is_cancelled() {
            if let Some(stopped) = self.stopped.lock().take() {
                let _ = stopped.send(());
            }
            return Err(CaptureFailure {
                kind: CaptureFailureKind::Cancelled,
                message: "optional detection cancelled".into(),
                metrics: CaptureMetrics::default(),
            });
        }
        Ok(CapturedFingerprint {
            window: request.window.clone(),
            words: vec![1, 2, 3, 4],
            pcm_duration_ms: Some(request.window.duration_ms()),
            metrics: CaptureMetrics::default(),
        })
    }

    fn capture_window_after_metadata_controlled(
        &self,
        request: &CaptureRequest,
        source: Option<&marker::CaptureSourceFacts>,
        control: &marker::WorkControl,
        begin: &mut dyn FnMut() -> Result<(), CaptureFailure>,
    ) -> Result<CapturedFingerprint, CaptureFailure> {
        begin()?;
        let mut captured = self.capture_window_controlled(request, control)?;
        captured.metrics = CaptureMetrics {
            time_mapping_version: 3,
            pcm_frame_ms: 20,
            ffmpeg_exit_code: Some(0),
            audio_stream_index: source.map(|s| s.audio_stream_index),
            source_facts: source.cloned(),
            pcm_timeline: marker::PcmTimeline::Contiguous,
            contiguous_pcm_start_ms: Some(request.window.start_ms),
            ..Default::default()
        };
        Ok(captured)
    }
}

impl marker::FingerprintEngine for OptionalCapture {
    fn extract_at(
        &self,
        path: &std::path::Path,
        start_secs: u32,
        duration_secs: u32,
        control: &marker::WorkControl,
    ) -> Result<marker::AudioFingerprint, String> {
        let request = CaptureRequest {
            path: path.to_path_buf(),
            window: marker::SampleWindow::new(
                i64::from(start_secs) * 1_000,
                (i64::from(start_secs) + i64::from(duration_secs)) * 1_000,
            ),
            audio_stream_index: None,
            process_deadline_ms: 0,
        };
        self.capture_window_controlled(&request, control)
            .map(|capture| capture.words)
            .map_err(|error| error.to_string())
    }

    fn find_common_segment(
        &self,
        _: &[u32],
        _: &[u32],
        _: f32,
        _: f32,
    ) -> Option<marker::CommonSegment> {
        None
    }
}

struct ReleaseOptionalCapture(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);
impl Drop for ReleaseOptionalCapture {
    fn drop(&mut self) {
        let (released, changed) = self.0.as_ref();
        *released.lock().unwrap() = true;
        changed.notify_all();
    }
}

struct OfflineOptionalFetcher;
impl indexer::Fetcher for OfflineOptionalFetcher {
    fn fetch(&self, _: &indexer::FetchRequest) -> Result<String, indexer::IndexerError> {
        Err(indexer::IndexerError::Fetch(
            "offline capture fixture".into(),
        ))
    }
}

fn optional_capture_state(
    harness: &RefreshHarness,
    capture: Arc<OptionalCapture>,
    sampling_mode: &str,
) -> crate::ApiState {
    let mut state = crate::ApiState::new_arc(
        harness.store.clone(),
        "management-secret".into(),
        indexer::RegistrySnapshot::builtin().unwrap(),
        Arc::new(OfflineOptionalFetcher),
        Arc::new(downloader::MemoryDownloader::new(
            harness._tmp.path().join("stage"),
        )),
    )
    .unwrap();
    let manager = Arc::new(ProbeManager::with_engines(
        harness.store.clone(),
        capture.clone(),
        capture,
    ).unwrap());
    manager.set_library_registry(state.library_work.clone());
    state.probe = manager;
    {
        let store = harness.store.as_ref();
        store
            .set_library_intro_settings(&harness.library_id, true, true)
            .unwrap();
        store
            .save_scrape_config(&crate::scrape_config::ScrapeConfigSetting {
                fingerprint_sampling_mode: Some(sampling_mode.into()),
                ..Default::default()
            })
            .unwrap();
    }
    state
}

async fn patch_optional_capture(state: &crate::ApiState, library: &str, field: &str) {
    use tower::ServiceExt;
    let response = crate::router(state.clone())
        .oneshot(
            axum::http::Request::patch(format!("/api/v1/libraries/{library}"))
                .header("Authorization", "Bearer management-secret")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::json!({field: false}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
}

fn optional_switch_stops_running_capture(field: &str, sampling_mode: &str) {
    // ApiState is built before the runtime so fixture construction does not start workers.
    let harness = RefreshHarness::new();
    let (entered, captured) = tokio::sync::oneshot::channel();
    let (stopped, stopped_capture) = tokio::sync::oneshot::channel();
    let released = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let capture = Arc::new(OptionalCapture {
        entered: Mutex::new(Some(entered)),
        released: released.clone(),
        stopped: Mutex::new(Some(stopped)),
    });
    let state = optional_capture_state(&harness, capture, sampling_mode);
    let ordinary = state.acquire_library_work(&harness.library_id).unwrap();
    let release = ReleaseOptionalCapture(released);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut unit = harness.make_units().remove(0);
        unit.marker_refresh_id = None;
        let job = state
            .probe
            .enqueue_direct_fingerprint(
                unit.clone(),
                Some(1_200_000),
                unit.row.file.version.source_version.clone(),
                180,
            )
            .unwrap();
        assert!(state.probe.try_start_workers());
        let control = tokio::time::timeout(std::time::Duration::from_secs(2), captured)
            .await
            .unwrap()
            .unwrap();
        patch_optional_capture(&state, &harness.library_id, field).await;
        let was_cancelled = control.is_cancelled();
        let ordinary_survived = !ordinary.control().is_cancelled();
        let stopped_without_release =
            tokio::time::timeout(std::time::Duration::from_millis(200), stopped_capture)
                .await
                .is_ok();
        drop(release); // Always release the finite fake before assertions/runtime teardown.
        let terminal = wait_for_terminal(&harness.store, &job).await;
        state.probe.shutdown_workers().await.unwrap();
        assert!(
            was_cancelled,
            "PATCH must reach the actual running capture control"
        );
        assert!(
            stopped_without_release,
            "capture must stop without a source release"
        );
        assert!(
            ordinary_survived,
            "mandatory metadata/scan lease must survive"
        );
        assert_eq!(terminal.status, "cancelled");
        harness.assert_old_markers_intact();
        assert!(
            harness
                .store.as_ref()
                .get_fingerprint_cache(&unit.row.file.file_id.to_string())
                .unwrap()
                .is_none()
        );
        assert!(state.acquire_library_work(&harness.library_id).is_ok());
    });
}

#[test]
fn paused_fingerprint_recovers_the_same_explicit_episode_job_without_releasing_background_work_on_explicit_retry()
 {
    renew_paused_episode_after_reopen(false);
}

#[test]
fn pausing_again_revokes_a_renewed_explicit_episode() {
    renew_paused_episode_after_reopen(true);
}

fn renew_paused_episode_after_reopen(pause_again: bool) {
    let harness = RefreshHarness::new();
    let store = harness.store.as_ref();
    store
        .put_setting(
            crate::settings_keys::PROBE_FINGERPRINT,
            r#"{"workers":1,"paused":true}"#,
        )
        .unwrap();
    let manual = &harness.rows[0].file;
    let auto = harness.rows[1].file.file_id.to_string();
    assert!(
        store
            .create_probe_job(
                "automatic-after-restart",
                "fingerprint_probe",
                &harness.media_id.to_string(),
                Some(1),
                &format!("ledger:{auto}"),
                &[store::ProbeJobUnitSpec {
                    ledger_id: &auto,
                    kind: "tv",
                    force_fingerprint: true,
                    reuse_fingerprint_cache: true,
                    overwrite_markers: false,
                    reuse_media_info_cache: true,
                }],
            )
            .unwrap()
    );
    let job_id = {
        let first = ProbeManager::new(harness.store.clone()).unwrap();
        let result =
            first.enqueue_episode_marker_batch(vec![harness.make_units().remove(0)], false);
        let MarkerDetectEnqueue::Queued { job_id, .. } = result else {
            panic!("the explicit episode should queue before restart");
        };
        let job = store.get_probe_job(&job_id).unwrap().unwrap();
        assert_eq!(job.kind, "media_probe");
        assert_eq!(job.status, "queued");
        job_id
    };

    let reopened = Arc::new(Store::open(harness._tmp.path()).unwrap());
    reopened
        .put_file_meta_versioned(
            &manual.file_id.to_string(),
            &library::Tracks {
                video: Some(Default::default()),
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
                ..Default::default()
            },
            Some(&manual.version.source_version),
            Some(1_200_000),
        )
        .unwrap();
    let (entered, captured) = tokio::sync::oneshot::channel();
    let released = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let capture = Arc::new(OptionalCapture {
        entered: Mutex::new(Some(entered)),
        released: released.clone(),
        stopped: Mutex::new(None),
    });
    let restart = Arc::new(
        ProbeManager::with_engines_paused(reopened.clone(), capture.clone(), capture, true)
            .unwrap()
            .with_tracks_probe(Arc::new(PresenceRaceTracks)),
    );
    restart.set_library_registry(Arc::new(
        crate::library_lifecycle::LibraryWorkRegistry::default(),
    ));
    assert!(restart.background_is_paused());
    // Resume unrelated metadata, then explicitly request this episode again.
    restart.resume_background();
    assert!(restart.fingerprint_is_paused());
    assert!(!restart.has_paused_exempt_work());
    let retry = restart.enqueue_episode_marker_batch(vec![harness.make_units().remove(0)], false);
    let MarkerDetectEnqueue::AlreadyRunning { job_id: reused } = retry else {
        panic!("retry should reuse the same queued metadata step");
    };
    assert_eq!(reused, job_id);
    if pause_again {
        // Pausing the fingerprint queue again revokes the previously renewed fingerprint exemption.
        restart.publish_fingerprint_settings(crate::probe_settings::FingerprintProbeSettings {
            workers: 1,
            paused: false,
        });
        restart.publish_fingerprint_settings(crate::probe_settings::FingerprintProbeSettings {
            workers: 1,
            paused: true,
        });
        assert!(!restart.has_paused_exempt_work());
    }

    let release = ReleaseOptionalCapture(released);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            assert!(restart.try_start_workers());
            if pause_again {
                let captured =
                    tokio::time::timeout(std::time::Duration::from_millis(500), captured).await;
                drop(release);
                restart.shutdown_workers().await.unwrap();
                assert!(captured.is_err(), "a later pause must revoke the renewed request");
                assert_eq!(
                    reopened.get_probe_job(&job_id).unwrap().unwrap().status,
                    "queued",
                    "pausing the fingerprint queue again must keep the unstarted marker job queued"
                );
            } else {
                let metadata = wait_for_terminal(&reopened, &job_id).await;
                let captured =
                    tokio::time::timeout(std::time::Duration::from_secs(2), captured).await;
                drop(release);
                restart.shutdown_workers().await.unwrap();
                assert_eq!(metadata.status, "succeeded");
                assert!(
                    matches!(captured, Ok(Ok(_))),
                    "the renewed explicit episode still stalled after its metadata-to-fingerprint handoff"
                );
            }
            assert_eq!(
                reopened
                    .get_probe_job("automatic-after-restart")
                    .unwrap()
                    .unwrap()
                    .status,
                "queued",
                "the renewed explicit intent must not resume automatic fingerprint work"
            );
        });
}

#[test]
fn disabling_intro_detection_stops_running_capture_before_publication() {
    optional_switch_stops_running_capture("detect_intros", "adaptive");
}

#[test]
fn disabling_fingerprint_stops_running_capture_before_publication() {
    optional_switch_stops_running_capture("enable_fingerprint", "adaptive");
}

#[test]
fn disabling_intro_detection_stops_running_full_window_capture_before_publication() {
    optional_switch_stops_running_capture("detect_intros", "full_window");
}

#[test]
fn disabling_fingerprint_stops_running_full_window_capture_before_publication() {
    optional_switch_stops_running_capture("enable_fingerprint", "full_window");
}

fn mixed_owner_optional_cancellation(target_completed: bool) {
    let harness = RefreshHarness::new();
    let sibling_root = harness._tmp.path().join("mixed-sibling");
    std::fs::create_dir_all(&sibling_root).unwrap();
    let mut sibling_row = super::super::test_support::coverage(
        harness.media_id,
        &sibling_root.join("Pantheon.S01E03.mkv").to_string_lossy(),
        Some(1),
        Some(3),
    );
    std::fs::write(&sibling_row.file.path, b"finite sibling source").unwrap();
    let sibling_id = {
        let store = harness.store.as_ref();
        let library = store
            .create_library(
                MediaKind::Tv,
                "Sibling",
                &[sibling_root.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        store
            .set_library_intro_settings(&library.id, true, true)
            .unwrap();
        super::super::test_support::publish_into(&store, &mut sibling_row);
        library.id
    };
    let capture = Arc::new(OptionalCapture {
        entered: Mutex::new(None),
        released: Arc::new((std::sync::Mutex::new(true), std::sync::Condvar::new())),
        stopped: Mutex::new(None),
    });
    let state = optional_capture_state(&harness, capture, "full_window");
    let mut units = vec![harness.make_units().remove(0)];
    let mut sibling = units[0].clone();
    sibling.row = sibling_row;
    units.push(sibling);
    assert_eq!(state.probe.enqueue_marker_refresh(units), 2);
    let first = state.probe.take_queued_for_test().unwrap();
    let second = state.probe.take_queued_for_test().unwrap();
    let sibling = if first.row.file.library_id.to_string() == sibling_id {
        first
    } else {
        second
    };
    let job_id = sibling.job_id.clone().unwrap();
    if target_completed {
        let target = harness.rows[0].file.file_id.to_string();
        harness
            .store.as_ref()
            .finish_probe_unit(&job_id, &target, true, None)
            .unwrap();
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(patch_optional_capture(
        &state,
        &harness.library_id,
        "detect_intros",
    ));
    assert_eq!(
        state
            .probe
            .store.as_ref()
            .get_probe_job(&job_id)
            .unwrap()
            .unwrap()
            .status,
        if target_completed {
            "running"
        } else {
            "queued"
        },
        "the sibling's accepted work remains pending"
    );
    let pending = harness.store.as_ref().probe_job_units(&job_id).unwrap();
    assert!(pending.iter().any(|unit| {
        unit.ledger_id == sibling.row.file.file_id.to_string() && unit.status == "queued"
    }));
    state.probe.finish(&sibling, true);
    let job = state
        .probe
        .store.as_ref()
        .get_probe_job(&job_id)
        .unwrap()
        .unwrap();
    assert_eq!(job.status, "running");
    assert_eq!(job.completed, 2);
    assert_eq!(job.succeeded, 1);
    harness.assert_old_markers_intact();
}

#[test]
fn disabled_owner_does_not_strand_or_publish_mixed_owner_manual_refresh() {
    mixed_owner_optional_cancellation(false);
}

#[test]
fn completed_target_is_cancelled_while_sibling_refresh_remains_pending() {
    mixed_owner_optional_cancellation(true);
}

#[test]
fn disabling_detection_cancels_capture_handed_off_to_durable_analysis() {
    let harness = RefreshHarness::new();
    let capture = Arc::new(OptionalCapture {
        entered: Mutex::new(None),
        released: Arc::new((std::sync::Mutex::new(true), std::sync::Condvar::new())),
        stopped: Mutex::new(None),
    });
    let state = optional_capture_state(&harness, capture, "full_window");
    tokio::runtime::Runtime::new().unwrap().block_on(async {
    for row in &harness.rows {
        harness
            .store
            .put_file_meta_versioned(
                &row.file.file_id.to_string(),
                &library::Tracks {
                    video: Some(Default::default()),
                    audio: vec![library::AudioTrack {
                        stream_index: Some(0),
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
                    ..Default::default()
                },
                Some(&row.file.version.source_version),
                Some(1_100_000),
            )
            .unwrap();
    }
    let clock=Arc::new(super::super::clock::FakeClock::new(0));
    state.probe.set_clock(clock.clone());
    assert_eq!(state.probe.enqueue_marker_refresh(harness.make_units()),2);
    let job_id=harness.store.active_probe_unit_for_ledger(&harness.rows[0].file.file_id.to_string()).unwrap().unwrap().job_id;
    assert!(state.probe.try_start_workers());
    tokio::time::timeout(std::time::Duration::from_secs(2),async {
        loop {
            if harness.store.probe_job_units(&job_id).unwrap().iter()
                .all(|unit|unit.stage==store::ProbeDispatchStage::Analysis) {break;}
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await.expect("capture must hand off without completing the refresh");
    assert_eq!(harness.store.get_probe_job(&job_id).unwrap().unwrap().completed,0);
    patch_optional_capture(&state,&harness.library_id,"detect_intros").await;
    clock.set(2_000);
    state.probe.wake_dispatch();
    assert_eq!(harness.store.get_probe_job(&job_id).unwrap().unwrap().status,"cancelled");
    harness.assert_old_markers_intact();
    state.probe.shutdown_workers().await.unwrap();
    });
}

struct PauseOptionalComparison {
    entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    released: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl marker::FingerprintEngine for PauseOptionalComparison {
    fn extract_at(
        &self,
        _: &std::path::Path,
        _: u32,
        _: u32,
        _: &marker::WorkControl,
    ) -> Result<marker::AudioFingerprint, String> {
        Ok(vec![1, 2, 3, 4])
    }

    fn find_common_segment(
        &self,
        first: &[u32],
        second: &[u32],
        _: f32,
        _: f32,
    ) -> Option<marker::CommonSegment> {
        if first.is_empty() || second.is_empty() {
            return None;
        }
        if let Some(entered) = self.entered.lock().take() {
            let _ = entered.send(());
            let (released, changed) = self.released.as_ref();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            let mut ready = released.lock().unwrap();
            while !*ready && std::time::Instant::now() < deadline {
                ready = changed
                    .wait_timeout(ready, std::time::Duration::from_millis(10))
                    .unwrap()
                    .0;
            }
        }
        Some(marker::CommonSegment {
            start1_sec: 10.0,
            end1_sec: 90.0,
            start2_sec: 10.0,
            end2_sec: 90.0,
            duration_sec: 80.0,
            score: 0.95,
        })
    }
}

#[test]
fn disabling_detection_during_comparison_prevents_season_model_publication() {
    let harness = RefreshHarness::new();
    let capture = Arc::new(OptionalCapture {
        entered: Mutex::new(None),
        released: Arc::new((std::sync::Mutex::new(true), std::sync::Condvar::new())),
        stopped: Mutex::new(None),
    });
    let mut state = optional_capture_state(&harness, capture.clone(), "adaptive");
    let (entered, comparing) = tokio::sync::oneshot::channel();
    let release = ReleaseOptionalCapture(Arc::new((
        std::sync::Mutex::new(false),
        std::sync::Condvar::new(),
    )));
    let matcher = Arc::new(PauseOptionalComparison {
        entered: Mutex::new(Some(entered)),
        released: release.0.clone(),
    });
    let manager = Arc::new(ProbeManager::with_engines(
        harness.store.clone(),
        matcher,
        capture,
    ).unwrap());
    manager.set_library_registry(state.library_work.clone());
    state.probe = manager.clone();
    assert_eq!(manager.enqueue_marker_refresh(harness.make_units()), 2);
    let units = vec![
        manager.take_queued_for_test().unwrap(),
        manager.take_queued_for_test().unwrap(),
    ];
    // Taking metadata messages in the fixture does not execute the worker's
    // MetadataStageGuard. Complete that handoff before entering its fingerprint
    // pipeline, otherwise MetadataPriorityGate correctly waits forever for us.
    for _ in &units {
        manager.metadata_stage_finished();
    }
    let job_id = units[0].job_id.clone().unwrap();
    let media_id = harness.media_id;
    let worker = std::thread::spawn(move || {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
            .block_on(super::super::season::run_adaptive_season_pipeline(
                &manager, &job_id, media_id, 1, &units,
            ))
    });
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(2), comparing)
            .await
            .unwrap()
            .unwrap();
        patch_optional_capture(&state, &harness.library_id, "detect_intros").await;
    });
    drop(release);
    assert!(
        worker.join().unwrap().is_err(),
        "cancelled season run must not succeed"
    );
    let models = harness
        .store.as_ref()
        .list_fingerprint_models(&harness.media_id.to_string(), 1)
        .unwrap();
    assert!(
        models.is_empty(),
        "a cancelled comparison must not leave a new durable season model"
    );
    harness.assert_old_markers_intact();
}
