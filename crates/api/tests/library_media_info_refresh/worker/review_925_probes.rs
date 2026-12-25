use super::*;

fn setup_source_aware_fixture() -> (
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
            Arc::new(SourceAwareCapture {
                calls: calls.clone(),
            }),
            Arc::new(Tracks(AtomicBool::new(false))),
        )
        .unwrap();
    (f, file, calls)
}

#[test]
fn review_925_audio_start_changed() {
    let (f, file, _) = setup_source_aware_fixture();
    let id = file.file_id.to_string();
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
        wait_for_job(&s, &job_id, "succeeded").await;
        assert_eq!(
            p.enqueue_auto_fingerprint_for_file(&row).unwrap(),
            AutoFingerprintAdmission::Covered
        );

        let mut tracks = s.get_file_meta(&id).unwrap().unwrap();
        tracks.audio[0]
            .capture_source
            .as_mut()
            .unwrap()
            .stream_start_pts = Some(16_000);
        s.put_file_meta_versioned(
            &id,
            &tracks,
            Some(&file.version.source_version),
            Some(2_400_000),
        )
        .unwrap();
        let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
        let result = p.enqueue_auto_fingerprint_for_file(&row).unwrap();
        assert_eq!(result, AutoFingerprintAdmission::Queued);

        let job2 = s.latest_probe_job_for_ledger(&id).unwrap().unwrap();
        assert_ne!(job2, job_id);
        wait_for_job(&s, &job2, "succeeded").await;
        let cache = s.get_fingerprint_cache(&id).unwrap().unwrap();
        assert_eq!(
            cache
                .intro
                .metrics
                .source_facts
                .as_ref()
                .unwrap()
                .stream_start_pts,
            Some(16_000)
        );
        assert_eq!(
            cache
                .outro
                .as_ref()
                .unwrap()
                .metrics
                .source_facts
                .as_ref()
                .unwrap()
                .stream_start_pts,
            Some(16_000)
        );
        assert_eq!(
            p.enqueue_auto_fingerprint_for_file(&row).unwrap(),
            AutoFingerprintAdmission::Covered
        );
        p.shutdown_workers().await.unwrap();
    });
}

#[test]
fn review_925_source_timing_format_start_time_base_and_outro() {
    let (f, file, calls) = setup_source_aware_fixture();
    let id = file.file_id.to_string();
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
        wait_for_job(&s, &job_id, "succeeded").await;

        // format_start_time_us change invalidates cached captures.
        let mut tracks = s.get_file_meta(&id).unwrap().unwrap();
        tracks.audio[0]
            .capture_source
            .as_mut()
            .unwrap()
            .format_start_time_us = Some(500_000);
        s.put_file_meta_versioned(
            &id,
            &tracks,
            Some(&file.version.source_version),
            Some(2_400_000),
        )
        .unwrap();
        let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
        calls.lock().unwrap().clear();
        assert_eq!(
            p.enqueue_auto_fingerprint_for_file(&row).unwrap(),
            AutoFingerprintAdmission::Queued
        );
        let job2 = s.latest_probe_job_for_ledger(&id).unwrap().unwrap();
        wait_for_job(&s, &job2, "succeeded").await;
        assert_eq!(calls.lock().unwrap().len(), 2);
        assert_eq!(
            p.enqueue_auto_fingerprint_for_file(&row).unwrap(),
            AutoFingerprintAdmission::Covered
        );

        // stream_time_base change invalidates cached captures.
        let mut tracks = s.get_file_meta(&id).unwrap().unwrap();
        tracks.audio[0]
            .capture_source
            .as_mut()
            .unwrap()
            .stream_time_base = Some("1/48000".into());
        s.put_file_meta_versioned(
            &id,
            &tracks,
            Some(&file.version.source_version),
            Some(2_400_000),
        )
        .unwrap();
        let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
        calls.lock().unwrap().clear();
        assert_eq!(
            p.enqueue_auto_fingerprint_for_file(&row).unwrap(),
            AutoFingerprintAdmission::Queued
        );
        let job3 = s.latest_probe_job_for_ledger(&id).unwrap().unwrap();
        wait_for_job(&s, &job3, "succeeded").await;
        assert_eq!(calls.lock().unwrap().len(), 2);
        assert_eq!(
            p.enqueue_auto_fingerprint_for_file(&row).unwrap(),
            AutoFingerprintAdmission::Covered
        );

        // Independent outro invalidation reuses valid intro.
        let mut cache = s.get_fingerprint_cache(&id).unwrap().unwrap();
        cache
            .outro
            .as_mut()
            .unwrap()
            .metrics
            .source_facts
            .as_mut()
            .unwrap()
            .stream_start_pts = Some(999);
        s.put_fingerprint_cache(&id, &cache).unwrap();
        calls.lock().unwrap().clear();
        assert_eq!(
            p.enqueue_auto_fingerprint_for_file(&row).unwrap(),
            AutoFingerprintAdmission::Queued
        );
        let job4 = s.latest_probe_job_for_ledger(&id).unwrap().unwrap();
        wait_for_job(&s, &job4, "succeeded").await;
        assert_eq!(
            calls.lock().unwrap().clone(),
            vec![marker::SampleWindow::new(2_220_000, 2_400_000)]
        );
        assert_eq!(
            p.enqueue_auto_fingerprint_for_file(&row).unwrap(),
            AutoFingerprintAdmission::Covered
        );
        p.shutdown_workers().await.unwrap();
    });
}

#[test]
fn review_925_failed_cache_read_is_deferred_and_adaptive_valid_sample_preserved() {
    let (f, file, _) = setup_source_aware_fixture();
    let id = file.file_id.to_string();
    let s = f.state.store();
    let p = &f.state.probe;
    let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    let source =
        api::fingerprint_job::capture_source(&s.get_file_meta(&id).unwrap().unwrap(), None)
            .unwrap();
    let profile = api::fingerprint_job::profile_for_source(Some(&source));
    let profile_key = api::fingerprint_job::capture_profile_key(&profile);
    let cache_key = api::fingerprint_job::fingerprint_cache_key_with_profile(
        &file.version.source_version,
        180,
        Some(2_400_000),
        &profile,
    );

    // Corrupt fingerprint_cache row JSON to trigger a read error.
    let intro = marker::CapturedFingerprint {
        window: marker::SampleWindow::new(0, 180_000),
        words: (1..=100).collect(),
        pcm_duration_ms: Some(180_000),
        metrics: marker::CaptureMetrics {
            time_mapping_version: 3,
            pcm_frame_ms: 20,
            ffmpeg_exit_code: Some(0),
            audio_stream_index: Some(0),
            source_facts: Some(source.clone()),
            pcm_timeline: marker::PcmTimeline::Contiguous,
            contiguous_pcm_start_ms: Some(0),
            ..Default::default()
        },
    };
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

    // Restore valid full-window cache, switch to adaptive, seed valid adaptive samples.
    s.put_fingerprint_cache(&id, &entry).unwrap();
    s.save_raw_scrape_settings(
        r#"{"fingerprint_sampling_mode":"adaptive","fingerprint_duration_secs":180}"#,
    )
    .unwrap();
    for (kind, start_ms, end_ms) in [("intro", 0, 180_000), ("outro", 2_220_000, 2_400_000)] {
        let metrics = marker::CaptureMetrics {
            time_mapping_version: 3,
            pcm_frame_ms: 20,
            ffmpeg_exit_code: Some(0),
            audio_stream_index: Some(0),
            source_facts: Some(source.clone()),
            pcm_timeline: marker::PcmTimeline::Contiguous,
            contiguous_pcm_start_ms: Some(start_ms),
            ..Default::default()
        };
        let attempt = store::StoredFingerprintAttempt {
            attempt_id: format!("attempt-{kind}"),
            job_id: "job-seed".into(),
            ledger_id: id.clone(),
            kind: kind.into(),
            window_start_ms: start_ms,
            window_end_ms: end_ms,
            phase: "initial".into(),
            started_at_ms: 1,
            finished_at_ms: Some(2),
            status: "succeeded".into(),
            error_kind: None,
            metrics_json: serde_json::to_string(&metrics).unwrap(),
        };
        let sample = store::StoredFingerprintSample {
            sample_id: format!("sample-{kind}"),
            ledger_id: id.clone(),
            source_version: file.version.source_version.clone(),
            capture_profile_key: profile_key.clone(),
            kind: kind.into(),
            window_start_ms: start_ms,
            window_end_ms: end_ms,
            pcm_duration_ms: Some(end_ms - start_ms),
            fingerprint: (1..=1400).collect(),
            metrics_json: serde_json::to_string(&metrics).unwrap(),
            captured_job_id: "job-seed".into(),
            captured_at_ms: 1,
        };
        s.begin_fingerprint_attempt(&attempt).unwrap();
        s.complete_fingerprint_attempt(&attempt, Some(&sample))
            .unwrap();
    }
    assert_eq!(
        p.enqueue_auto_fingerprint_for_file(&row).unwrap(),
        AutoFingerprintAdmission::Covered
    );
}

#[test]
fn review_925_failed_intro_retry() {
    struct Offline;
    impl marker::FingerprintCaptureEngine for Offline {
        fn capture_window(
            &self,
            _: &marker::CaptureRequest,
        ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
            Err(marker::CaptureFailure {
                kind: marker::CaptureFailureKind::Io,
                message: "source offline".into(),
                metrics: Default::default(),
            })
        }
    }
    let (mut f, _, row) = fixture_with_missing_fingerprints();
    let s = f.state.store();
    clear_scan_obs(&s);
    f.state = f
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            Arc::new(Offline),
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
        // 59,999ms must not retry yet.
        clock.set(1_059_999);
        assert_eq!(p.dispatch_due(1_059_999, 10).unwrap(), 0);
        // 60,000ms must retry once.
        clock.set(1_060_000);
        let due = p.dispatch_due(1_060_000, 10).unwrap();
        p.shutdown_workers().await.unwrap();
        assert_eq!(due, 1);
    });
}

struct ToggleOffline {
    offline: AtomicBool,
    auto_recover: bool,
}

impl marker::FingerprintCaptureEngine for ToggleOffline {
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
        control: &marker::WorkControl,
        before_read: &mut dyn FnMut() -> Result<(), marker::CaptureFailure>,
    ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
        let fail = if self.auto_recover {
            self.offline.swap(false, Ordering::SeqCst)
        } else {
            self.offline.load(Ordering::SeqCst)
        };
        if fail {
            return Err(marker::CaptureFailure {
                kind: marker::CaptureFailureKind::Io,
                message: "source offline".into(),
                metrics: Default::default(),
            });
        }
        SourceAwareCapture {
            calls: Default::default(),
        }
        .capture_window_after_metadata_controlled(request, source, control, before_read)
    }
}

#[test]
fn review_925_failed_intro_backoff_tiers_restart_and_cancel() {
    let (mut f, intro_key, row) = fixture_with_missing_fingerprints();
    let id = row.file.file_id.to_string();
    let s = f.state.store();
    clear_scan_obs(&s);
    let engine = Arc::new(ToggleOffline {
        offline: AtomicBool::new(true),
        auto_recover: false,
    });
    f.state = f
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            engine.clone(),
            Arc::new(Tracks(AtomicBool::new(false))),
        )
        .unwrap();
    let p = &f.state.probe;
    let clock = Arc::new(FakeClock::new(1_000_000));
    p.set_clock(clock.clone());
    p.resume_background();
    s.defer_auto_fingerprint(&row, 1_000_000).unwrap();
    let delays = [60_000_i64, 300_000, 900_000, 3_600_000];
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert_eq!(
            api::scan_probe_dispatch::dispatch_once(f.state.clone())
                .await
                .unwrap(),
            1
        );
        assert!(p.try_start_workers());
        let mut now = 1_000_000_i64;
        for (idx, delay) in delays.iter().enumerate() {
            let job = s.latest_probe_job_for_ledger(&id).unwrap().unwrap();
            wait_for_job(&s, &job, "failed").await;
            let st = s.get_probe_stage(&intro_key).unwrap().unwrap();
            assert_eq!(st.failure_count, (idx + 1) as u32);
            assert_eq!(st.next_retry_at_ms, Some(now + delay));
            // Outro stage must stay untouched.
            let outro_key = store::ProbeStageKey {
                stage: store::ProbeStage::Outro,
                ..intro_key.clone()
            };
            assert!(s.get_probe_stage(&outro_key).unwrap().is_none());

            clock.set(now + delay - 1);
            assert_eq!(p.dispatch_due(now + delay - 1, 10).unwrap(), 0);
            now += delay;
            clock.set(now);
            assert_eq!(p.dispatch_due(now, 10).unwrap(), 1);
        }
        // 5th failure exhausts Intro automatic retries and immediately attempts Outro
        // independently; while offline, Outro records its own 1st failure/backoff.
        let job5 = s.latest_probe_job_for_ledger(&id).unwrap().unwrap();
        wait_for_job(&s, &job5, "failed").await;
        let st = s.get_probe_stage(&intro_key).unwrap().unwrap();
        assert_eq!(st.failure_count, 5);
        assert_eq!(st.next_retry_at_ms, None);
        let outro_key = store::ProbeStageKey {
            stage: store::ProbeStage::Outro,
            ..intro_key.clone()
        };
        let outro = s.get_probe_stage(&outro_key).unwrap().unwrap();
        assert_eq!(outro.failure_count, 1);
        assert_eq!(outro.next_retry_at_ms, Some(now + 60_000));
        // Only the independent Outro retry is dispatched; Intro stays exhausted.
        let later = now + 86_400_000;
        clock.set(later);
        assert_eq!(p.dispatch_due(later, 10).unwrap(), 1);
        let job6 = s.latest_probe_job_for_ledger(&id).unwrap().unwrap();
        wait_for_job(&s, &job6, "failed").await;
        let st_after = s.get_probe_stage(&intro_key).unwrap().unwrap();
        assert_eq!(st_after.failure_count, 5);
        assert_eq!(st_after.next_retry_at_ms, None);
        let outro_after = s.get_probe_stage(&outro_key).unwrap().unwrap();
        assert_eq!(outro_after.failure_count, 2);
        p.shutdown_workers().await.unwrap();
    });
}

#[test]
fn review_925_failed_intro_restart_and_metadata_recovery() {
    struct AudioTracks;
    impl api::probe_manager::TracksProbe for AudioTracks {
        fn probe(
            &self,
            _: &std::path::Path,
            _: &library::WorkControl,
        ) -> Result<(library::Tracks, Option<i64>), library::LibraryError> {
            Ok((
                library::Tracks {
                    video: Some(library::VideoTrack::default()),
                    audio: vec![library::AudioTrack {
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
                        stream_index: Some(0),
                        codec: Some("aac".into()),
                        channels: Some(2),
                        is_default: true,
                        ..Default::default()
                    }],
                    subtitles: vec![],
                },
                Some(2_400_000),
            ))
        }
    }
    let mut f = Fixture::new();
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
    f.state = f
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            Arc::new(ToggleOffline {
                offline: AtomicBool::new(true),
                auto_recover: true,
            }),
            Arc::new(AudioTracks),
        )
        .unwrap();
    let p = &f.state.probe;
    let clock = Arc::new(FakeClock::new(1_000_000));
    p.set_clock(clock.clone());
    p.resume_background();
    let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert!(p.try_start_workers());
        let ProbeRequestResult::Queued { job_id } =
            p.request_probe(&row, ProbeRequestOrigin::Detail).unwrap()
        else {
            panic!()
        };
        wait_for_job(&s, &job_id, "succeeded").await;
        let fp_job = tokio::time::timeout(std::time::Duration::from_secs(4), async {
            loop {
                let latest = s.latest_probe_job_for_ledger(&id).unwrap().unwrap();
                if latest != job_id {
                    let j = s.get_probe_job(&latest).unwrap().unwrap();
                    if j.kind == "fingerprint_probe" && j.status == "failed" {
                        break latest;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        clock.set(1_059_999);
        assert_eq!(p.dispatch_due(1_059_999, 10).unwrap(), 0);
        clock.set(1_060_000);
        assert_eq!(p.dispatch_due(1_060_000, 10).unwrap(), 1);
        let job2 = s.latest_probe_job_for_ledger(&id).unwrap().unwrap();
        assert_ne!(job2, fp_job);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let units = s.probe_job_units(&job2).unwrap();
                if units
                    .iter()
                    .any(|u| u.stage == store::ProbeDispatchStage::Analysis)
                {
                    // Advance fake clock past season analysis debounce window.
                    clock.set(1_065_000);
                }
                let j = s.get_probe_job(&job2).unwrap().unwrap();
                if !j.is_active() {
                    assert_eq!(j.status, "succeeded", "job2={j:?}");
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(s.get_fingerprint_cache(&id).unwrap().is_some());
        p.shutdown_workers().await.unwrap();
    });
}

#[test]
fn review_925_user_cancel_does_not_increment_intro_failure_count() {
    struct CancelEngine;
    impl marker::FingerprintCaptureEngine for CancelEngine {
        fn capture_window(
            &self,
            _: &marker::CaptureRequest,
        ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
            Err(marker::CaptureFailure {
                kind: marker::CaptureFailureKind::Cancelled,
                message: "Library work cancelled".into(),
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

#[path = "review_a285_fp.rs"]
mod review_a285_fp;
