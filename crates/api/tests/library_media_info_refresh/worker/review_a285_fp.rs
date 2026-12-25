use super::*;

#[test]
fn review_a285_typed_cancel() {
    struct CancelEngine;
    impl marker::FingerprintCaptureEngine for CancelEngine {
        fn capture_window(
            &self,
            _: &marker::CaptureRequest,
        ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
            Err(marker::CaptureFailure {
                kind: marker::CaptureFailureKind::Cancelled,
                message: "arbitrary abort wording".into(),
                metrics: Default::default(),
            })
        }
    }
    let (mut f, intro_key, row) = fixture_with_missing_fingerprints();
    let s = f.state.store();
    clear_scan_obs(&s);
    f.state = f
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            Arc::new(CancelEngine),
            Arc::new(Tracks(AtomicBool::new(false))),
        )
        .unwrap();
    let p = &f.state.probe;
    let clock = Arc::new(FakeClock::new(1_000_000));
    p.set_clock(clock.clone());
    p.resume_background();
    s.defer_auto_fingerprint(&row, 1_000_000).unwrap();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert_eq!(
            api::scan_probe_dispatch::dispatch_once(f.state.clone())
                .await
                .unwrap(),
            1
        );
        let job = s
            .latest_probe_job_for_ledger(&row.file.file_id.to_string())
            .unwrap()
            .unwrap();
        assert!(p.try_start_workers());
        wait_for_job(&s, &job, "cancelled").await;
        assert!(s.get_probe_stage(&intro_key).unwrap().is_none());
        clock.set(2_000_000);
        assert_eq!(p.dispatch_due(2_000_000, 10).unwrap(), 0);
        p.shutdown_workers().await.unwrap();
    });
}

#[test]
fn review_a285_io_error_mentioning_cancelled_stays_failed() {
    struct IoCancelTextEngine;
    impl marker::FingerprintCaptureEngine for IoCancelTextEngine {
        fn capture_window(
            &self,
            _: &marker::CaptureRequest,
        ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
            Err(marker::CaptureFailure {
                kind: marker::CaptureFailureKind::Io,
                message: "upstream stream cancelled by peer".into(),
                metrics: Default::default(),
            })
        }
    }
    let (mut f, intro_key, row) = fixture_with_missing_fingerprints();
    let s = f.state.store();
    clear_scan_obs(&s);
    f.state = f
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            Arc::new(IoCancelTextEngine),
            Arc::new(Tracks(AtomicBool::new(false))),
        )
        .unwrap();
    let p = &f.state.probe;
    let clock = Arc::new(FakeClock::new(1_000_000));
    p.set_clock(clock.clone());
    p.resume_background();
    s.defer_auto_fingerprint(&row, 1_000_000).unwrap();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert_eq!(
            api::scan_probe_dispatch::dispatch_once(f.state.clone())
                .await
                .unwrap(),
            1
        );
        let job = s
            .latest_probe_job_for_ledger(&row.file.file_id.to_string())
            .unwrap()
            .unwrap();
        assert!(p.try_start_workers());
        wait_for_job(&s, &job, "failed").await;
        let st = s.get_probe_stage(&intro_key).unwrap().unwrap();
        assert_eq!(st.status, store::ProbeStageStatus::Failed);
        assert_eq!(st.failure_count, 1);
        p.shutdown_workers().await.unwrap();
    });
}

#[test]
fn review_a285_outro_only_typed_cancel_keeps_intro_and_does_not_fail_outro() {
    struct OutroCancelEngine;
    impl marker::FingerprintCaptureEngine for OutroCancelEngine {
        #[allow(clippy::result_large_err)]
        fn capture_window(
            &self,
            request: &marker::CaptureRequest,
        ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
            self.capture_window_after_metadata_controlled(
                request,
                None,
                &marker::WorkControl::default(),
                &mut || Ok(()),
            )
        }
        fn capture_window_after_metadata_controlled(
            &self,
            request: &marker::CaptureRequest,
            source: Option<&marker::CaptureSourceFacts>,
            _control: &marker::WorkControl,
            _before_read: &mut dyn FnMut() -> Result<(), marker::CaptureFailure>,
        ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
            if request.window.start_ms > 0 {
                return Err(marker::CaptureFailure {
                    kind: marker::CaptureFailureKind::Cancelled,
                    message: "outro aborted".into(),
                    metrics: Default::default(),
                });
            }
            Ok(valid_v3_capture(request.window.clone(), source))
        }
    }
    let (mut f, file, _) = setup_source_aware_fixture();
    let s = f.state.store();
    let id = file.file_id.to_string();
    let source =
        api::fingerprint_job::capture_source(&s.get_file_meta(&id).unwrap().unwrap(), None)
            .unwrap();
    let profile = api::fingerprint_job::profile_for_source(Some(&source));
    let key = api::fingerprint_job::fingerprint_cache_key_with_profile(
        &file.version.source_version,
        180,
        Some(2_400_000),
        &profile,
    );
    f.state = f
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            Arc::new(OutroCancelEngine),
            Arc::new(Tracks(AtomicBool::new(false))),
        )
        .unwrap();
    let p = &f.state.probe;
    p.resume_background();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert!(p.try_start_workers());
        let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
        let ProbeRequestResult::Queued { job_id } =
            p.request_probe(&row, ProbeRequestOrigin::Detail).unwrap()
        else {
            panic!()
        };
        wait_for_job(&s, &job_id, "cancelled").await;
        assert!(s.get_fingerprint_cache(&id).unwrap().is_some());
        let intro_stage = s
            .get_probe_stage(&store::ProbeStageKey {
                ledger_id: id.clone(),
                context_key: key.clone(),
                stage: store::ProbeStage::Intro,
            })
            .unwrap()
            .unwrap();
        assert_eq!(intro_stage.status, store::ProbeStageStatus::Succeeded);
        let outro_stage = s
            .get_probe_stage(&store::ProbeStageKey {
                ledger_id: id,
                context_key: key,
                stage: store::ProbeStage::Outro,
            })
            .unwrap()
            .unwrap();
        assert_eq!(outro_stage.status, store::ProbeStageStatus::Cancelled);
        assert_eq!(outro_stage.failure_count, 0);
        p.shutdown_workers().await.unwrap();
    });
}

fn valid_v3_capture(
    window: marker::SampleWindow,
    source: Option<&marker::CaptureSourceFacts>,
) -> marker::CapturedFingerprint {
    let start_ms = window.start_ms;
    marker::CapturedFingerprint {
        pcm_duration_ms: Some(window.duration_ms()),
        window,
        words: (1..=1400).collect(),
        metrics: marker::CaptureMetrics {
            time_mapping_version: 3,
            pcm_frame_ms: 20,
            ffmpeg_exit_code: Some(0),
            audio_stream_index: source.map(|s| s.audio_stream_index),
            source_facts: source.cloned(),
            pcm_timeline: marker::PcmTimeline::Contiguous,
            contiguous_pcm_start_ms: Some(start_ms),
            ..Default::default()
        },
    }
}

struct UnmappedCapture {
    calls: Arc<std::sync::Mutex<Vec<marker::SampleWindow>>>,
    outro_only: bool,
}

impl marker::FingerprintCaptureEngine for UnmappedCapture {
    #[allow(clippy::result_large_err)]
    fn capture_window(
        &self,
        request: &marker::CaptureRequest,
    ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
        self.capture_window_after_metadata_controlled(
            request,
            None,
            &marker::WorkControl::default(),
            &mut || Ok(()),
        )
    }

    fn capture_window_after_metadata_controlled(
        &self,
        request: &marker::CaptureRequest,
        source: Option<&marker::CaptureSourceFacts>,
        _control: &marker::WorkControl,
        _before_read: &mut dyn FnMut() -> Result<(), marker::CaptureFailure>,
    ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
        self.calls.lock().unwrap().push(request.window.clone());
        if self.outro_only && request.window.start_ms == 0 {
            return Ok(valid_v3_capture(request.window.clone(), source));
        }
        Ok(marker::CapturedFingerprint {
            window: request.window.clone(),
            words: (1..=1400).collect(),
            pcm_duration_ms: Some(request.window.duration_ms()),
            metrics: marker::CaptureMetrics {
                time_mapping_version: 3,
                pcm_frame_ms: 20,
                ffmpeg_exit_code: Some(0),
                audio_stream_index: source.map(|s| s.audio_stream_index),
                source_facts: source.cloned(),
                pcm_timeline: marker::PcmTimeline::Contiguous,
                contiguous_pcm_start_ms: None,
                ..Default::default()
            },
        })
    }
}

fn unmapped_fixture(
    outro_only: bool,
) -> (
    Fixture,
    domain::LibraryFile,
    Arc<std::sync::Mutex<Vec<marker::SampleWindow>>>,
) {
    let mut f = Fixture::new();
    let file = f.file(1);
    let s = f.state.store();
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    s.save_raw_scrape_settings(
        r#"{"fingerprint_sampling_mode":"full_window","fingerprint_duration_secs":180}"#,
    )
    .unwrap();
    clear_scan_obs(&s);
    cache_with_audio(&s, &file, Some(2_400_000));
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    f.state = f
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            Arc::new(UnmappedCapture {
                calls: calls.clone(),
                outro_only,
            }),
            Arc::new(Tracks(AtomicBool::new(false))),
        )
        .unwrap();
    (f, file, calls)
}

#[test]
fn review_a285_unmapped_capture() {
    let (f, file, _) = unmapped_fixture(false);
    let s = f.state.store();
    let p = &f.state.probe;
    p.resume_background();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert!(p.try_start_workers());
        let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
        let ProbeRequestResult::Queued { job_id } =
            p.request_probe(&row, ProbeRequestOrigin::Detail).unwrap()
        else {
            panic!()
        };
        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            while s.get_probe_job(&job_id).unwrap().unwrap().is_active() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let status = s.get_probe_job(&job_id).unwrap().unwrap().status;
        let next = p.enqueue_auto_fingerprint_for_file(&row).unwrap();
        p.shutdown_workers().await.unwrap();
        assert_ne!(next, AutoFingerprintAdmission::Queued, "status={status}");
        assert_eq!(status, "failed");
        assert!(
            s.get_fingerprint_cache(&file.file_id.to_string())
                .unwrap()
                .is_none(),
            "invalid intro must not be written to fingerprint_cache"
        );
    });
}

#[test]
fn review_a285_unmapped_outro_preserves_valid_intro_as_partial() {
    let (f, file, _) = unmapped_fixture(true);
    let s = f.state.store();
    let id = file.file_id.to_string();
    let p = &f.state.probe;
    p.resume_background();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert!(p.try_start_workers());
        let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
        let ProbeRequestResult::Queued { job_id } =
            p.request_probe(&row, ProbeRequestOrigin::Detail).unwrap()
        else {
            panic!()
        };
        wait_for_job(&s, &job_id, "partial").await;
        let cached = s
            .get_fingerprint_cache(&id)
            .unwrap()
            .expect("valid intro saved");
        assert!(!cached.intro.words.is_empty());
        assert!(cached.outro.is_none(), "invalid outro must not be saved");
        let next = p.enqueue_auto_fingerprint_for_file(&row).unwrap();
        assert_eq!(next, AutoFingerprintAdmission::Deferred);
        p.shutdown_workers().await.unwrap();
    });
}

#[test]
fn review_a285_metadata_after_corrupt_sample() {
    let (f, file, _) = setup_source_aware_fixture();
    let id = file.file_id.to_string();
    let s = f.state.store();
    let p = &f.state.probe;
    let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    let source =
        api::fingerprint_job::capture_source(&s.get_file_meta(&id).unwrap().unwrap(), None)
            .unwrap();
    let profile = api::fingerprint_job::profile_for_source(Some(&source));

    let cache_key = api::fingerprint_job::fingerprint_cache_key_with_profile(
        &file.version.source_version,
        180,
        Some(2_400_000),
        &profile,
    );

    let intro = valid_v3_capture(marker::SampleWindow::new(0, 180_000), Some(&source));
    let entry = store::FingerprintCacheEntry {
        cache_key,
        algorithm_version: marker::FINGERPRINT_ALGORITHM_VERSION,
        sample_duration_secs: 180,
        media_duration_ms: Some(2_400_000),
        intro,
        outro: None,
    };
    s.put_fingerprint_cache(&id, &entry).unwrap();
    let db = rusqlite::Connection::open(f._tmp.path().join("data/library.db")).unwrap();
    db.execute(
        "UPDATE fingerprint_cache SET intro_json = '{bad-json' WHERE file_id = ?1",
        [&id],
    )
    .unwrap();
    assert_eq!(
        p.enqueue_auto_fingerprint_for_file(&row).unwrap(),
        AutoFingerprintAdmission::Deferred
    );
    drop(db);

    cache_with_audio(&s, &file, None);
    let result = p.request_probe(&row, ProbeRequestOrigin::Detail).unwrap();
    assert!(
        matches!(result, ProbeRequestResult::Queued { .. }),
        "{result:?}"
    );
    let playback = p.request_probe(&row, ProbeRequestOrigin::Playback).unwrap();
    assert!(
        matches!(
            playback,
            ProbeRequestResult::AlreadyRunning | ProbeRequestResult::Queued { .. }
        ),
        "playback must remain isolated from corrupt fingerprint cache: {playback:?}"
    );
}

#[test]
fn review_a285_dual_track_selection_consistency() {
    let f = Fixture::new();
    let file = f.file(1);
    let id = file.file_id.to_string();
    let s = f.state.store();
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    s.save_raw_scrape_settings(
        r#"{"fingerprint_sampling_mode":"full_window","fingerprint_duration_secs":180}"#,
    )
    .unwrap();
    clear_scan_obs(&s);
    let src0 = marker::CaptureSourceFacts {
        audio_stream_index: 0,
        format_start_time_us: Some(0),
        stream_start_pts: Some(0),
        stream_time_base: Some("1/16000".into()),
        codec_name: Some("aac".into()),
        native_sample_rate: Some(48_000),
        audio_channels: Some(2),
        provenance: "fixture".into(),
    };
    let src1 = marker::CaptureSourceFacts {
        audio_stream_index: 1,
        format_start_time_us: Some(0),
        stream_start_pts: Some(0),
        stream_time_base: Some("1/16000".into()),
        codec_name: Some("ac3".into()),
        native_sample_rate: Some(48_000),
        audio_channels: Some(6),
        provenance: "fixture".into(),
    };
    let tracks = library::Tracks {
        video: Some(library::VideoTrack {
            codec: Some("h264".into()),
            width: Some(1920),
            height: Some(1080),
            duration_secs: Some(2400.0),
            ..Default::default()
        }),
        audio: vec![
            library::AudioTrack {
                stream_index: Some(0),
                is_default: true,
                capture_source: Some(src0.clone()),
                ..Default::default()
            },
            library::AudioTrack {
                stream_index: Some(1),
                is_default: false,
                capture_source: Some(src1.clone()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    s.put_file_meta_versioned(
        &id,
        &tracks,
        Some(&file.version.source_version),
        Some(2_400_000),
    )
    .unwrap();
    let prof0 = api::fingerprint_job::profile_for_source(Some(&src0));
    let key0 = api::fingerprint_job::fingerprint_cache_key_with_profile(
        &file.version.source_version,
        180,
        Some(2_400_000),
        &prof0,
    );
    let entry0 = store::FingerprintCacheEntry {
        cache_key: key0,
        algorithm_version: marker::FINGERPRINT_ALGORITHM_VERSION,
        sample_duration_secs: 180,
        media_duration_ms: Some(2_400_000),
        intro: valid_v3_capture(marker::SampleWindow::new(0, 180_000), Some(&src0)),
        outro: Some(valid_v3_capture(
            marker::SampleWindow::new(2_220_000, 2_400_000),
            Some(&src0),
        )),
    };
    s.put_fingerprint_cache(&id, &entry0).unwrap();

    let p = &f.state.probe;
    let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    assert_eq!(
        p.enqueue_auto_fingerprint_for_file(&row).unwrap(),
        AutoFingerprintAdmission::Covered
    );

    // Selecting track 1 must NOT be covered by default track 0's cache.
    p.select_capture_audio(file.path.clone(), 1);
    assert_eq!(
        p.enqueue_auto_fingerprint_for_file(&row).unwrap(),
        AutoFingerprintAdmission::Queued
    );
}

#[test]
fn review_a285_dual_track_failure_retry_is_not_superseded() {
    let f = Fixture::new();
    let file = f.file(1);
    let id = file.file_id.to_string();
    let s = f.state.store();
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    s.save_raw_scrape_settings(
        r#"{"fingerprint_sampling_mode":"full_window","fingerprint_duration_secs":180}"#,
    )
    .unwrap();
    clear_scan_obs(&s);
    let src0 = marker::CaptureSourceFacts {
        audio_stream_index: 0,
        format_start_time_us: Some(0),
        stream_start_pts: Some(0),
        stream_time_base: Some("1/16000".into()),
        codec_name: Some("aac".into()),
        native_sample_rate: Some(48_000),
        audio_channels: Some(2),
        provenance: "fixture".into(),
    };
    let src1 = marker::CaptureSourceFacts {
        audio_stream_index: 1,
        format_start_time_us: Some(0),
        stream_start_pts: Some(0),
        stream_time_base: Some("1/16000".into()),
        codec_name: Some("ac3".into()),
        native_sample_rate: Some(48_000),
        audio_channels: Some(6),
        provenance: "fixture".into(),
    };
    let tracks = library::Tracks {
        video: Some(library::VideoTrack {
            codec: Some("h264".into()),
            width: Some(1920),
            height: Some(1080),
            duration_secs: Some(2400.0),
            ..Default::default()
        }),
        audio: vec![
            library::AudioTrack {
                stream_index: Some(0),
                is_default: true,
                capture_source: Some(src0),
                ..Default::default()
            },
            library::AudioTrack {
                stream_index: Some(1),
                is_default: false,
                capture_source: Some(src1.clone()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    s.put_file_meta_versioned(
        &id,
        &tracks,
        Some(&file.version.source_version),
        Some(2_400_000),
    )
    .unwrap();
    let prof1 = api::fingerprint_job::profile_for_source(Some(&src1));
    let key1 = api::fingerprint_job::fingerprint_cache_key_with_profile(
        &file.version.source_version,
        180,
        Some(2_400_000),
        &prof1,
    );
    let stage_key = store::ProbeStageKey {
        ledger_id: id,
        context_key: key1,
        stage: store::ProbeStage::Intro,
    };
    assert!(
        s.claim_probe_stage(&stage_key, "prev-job", 1_000_000)
            .unwrap()
    );
    assert!(
        s.finish_probe_stage(
            &stage_key,
            "prev-job",
            &store::ProbeStageCompletion::Failed {
                error_kind: "network".into(),
                error: "timeout".into(),
            },
            1_000_000,
        )
        .unwrap()
    );
    let p = &f.state.probe;
    p.select_capture_audio(file.path.clone(), 1);
    p.resume_background();
    assert_eq!(p.dispatch_due(1_061_000, 10).unwrap(), 1);
    assert!(s.get_probe_stage(&stage_key).unwrap().is_some());
}

#[test]
fn review_d9_cancel_retry() {
    struct CancelEngine;
    impl marker::FingerprintCaptureEngine for CancelEngine {
        fn capture_window(
            &self,
            _: &marker::CaptureRequest,
        ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
            Err(marker::CaptureFailure {
                kind: marker::CaptureFailureKind::Cancelled,
                message: "arbitrary abort wording".into(),
                metrics: Default::default(),
            })
        }
    }
    let (mut f, intro_key, row) = fixture_with_missing_fingerprints();
    let s = f.state.store();
    clear_scan_obs(&s);
    f.state = f
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            Arc::new(CancelEngine),
            Arc::new(Tracks(AtomicBool::new(false))),
        )
        .unwrap();
    let p = &f.state.probe;
    let clock = Arc::new(FakeClock::new(1_000_000));
    p.set_clock(clock.clone());
    p.resume_background();
    assert!(
        s.claim_probe_stage(&intro_key, "prev-job", 1_000_000)
            .unwrap()
    );
    assert!(
        s.finish_probe_stage(
            &intro_key,
            "prev-job",
            &store::ProbeStageCompletion::Failed {
                error_kind: "network".into(),
                error: "timeout".into(),
            },
            1_000_000,
        )
        .unwrap()
    );
    clock.set(1_061_000);
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert_eq!(p.dispatch_due(1_061_000, 10).unwrap(), 1);
        let job = s
            .latest_probe_job_for_ledger(&row.file.file_id.to_string())
            .unwrap()
            .unwrap();
        assert!(p.try_start_workers());
        wait_for_job(&s, &job, "cancelled").await;

        clock.set(2_000_000);
        assert_eq!(p.dispatch_due(2_000_000, 10).unwrap(), 0);
        let stage = s.get_probe_stage(&intro_key).unwrap().unwrap();
        assert_eq!(stage.status, store::ProbeStageStatus::Cancelled);
        assert_eq!(stage.failure_count, 1);
        assert_eq!(stage.next_retry_at_ms, None);
        assert_eq!(stage.dispatch_claim_token, None);
        assert_eq!(stage.retry_target, None);
        p.shutdown_workers().await.unwrap();
    });
}
