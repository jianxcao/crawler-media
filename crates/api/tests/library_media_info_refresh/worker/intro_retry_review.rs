use super::*;

#[test]
fn review_a633_cancel_single_intro() {
    let (fixture, key, row) = fixture_with_missing_fingerprints();
    let store = fixture.state.store();
    for ob in store.scan_probe_obligations(10).unwrap() {
        assert!(store.ack_scan_probe_obligation_if_current(&ob).unwrap());
    }
    record_intro_failure(&store, &key, 1_000_000);
    let claimed = store
        .claim_due_probe_stages_for_queues(1_060_000, 600_000, 10, false, true, None)
        .unwrap();
    assert_eq!(claimed.len(), 1);
    let claimed_token = claimed[0].dispatch_claim_token.clone().unwrap();
    let lease_until = 1_060_000 + 600_000;
    assert!(
        store
            .library_write(|db| db.has_leased_due_probe_stage(
                &key,
                lease_until,
                claimed[0].retry_fingerprint,
                &claimed_token
            ))
            .unwrap()
    );
    let summary = store
        .cancel_fingerprint_probe_work(
            &store::FingerprintCancelScope {
                file_id: Some(row.file.file_id.to_string()),
                ..Default::default()
            },
            "manual_cancel",
        )
        .unwrap();
    assert_eq!(summary.cancelled_units, 1);
    assert!(
        !store
            .library_write(|db| db.has_leased_due_probe_stage(
                &key,
                lease_until,
                claimed[0].retry_fingerprint,
                &claimed_token
            ))
            .unwrap()
    );
}

#[test]
fn review_a633_duration_change() {
    let (mut f, _, row) = fixture_with_missing_fingerprints();
    let s = f.state.store();
    clear_scan_obs(&s);
    cache_with_audio(&s, &row.file, Some(2_400_000));
    f.state = f
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            Arc::new(SourceAwareCapture {
                calls: Default::default(),
            }),
            Arc::new(Tracks(AtomicBool::new(false))),
        )
        .unwrap();
    let p = &f.state.probe;
    p.resume_background();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert!(p.try_start_workers());
        let ProbeRequestResult::Queued { job_id } =
            p.request_probe(&row, ProbeRequestOrigin::Detail).unwrap()
        else {
            panic!()
        };
        wait_for_job(&s, &job_id, "succeeded").await;

        let cache = s
            .get_fingerprint_cache(&row.file.file_id.to_string())
            .unwrap()
            .unwrap();
        assert_eq!(cache.outro.unwrap().window.start_ms, 2_220_000);
        assert_eq!(
            p.enqueue_auto_fingerprint_for_file(&row).unwrap(),
            AutoFingerprintAdmission::Covered
        );
        cache_with_audio(&s, &row.file, Some(2_700_000));
        let row = s.file_coverage_by_id(row.file.file_id).unwrap().unwrap();
        let outcome = p.enqueue_auto_fingerprint_for_file(&row).unwrap();
        p.shutdown_workers().await.unwrap();
        assert_eq!(outcome, AutoFingerprintAdmission::Queued);
    });
}

#[test]
fn review_a633_cancel_metadata_handoff() {
    struct CancelOnRetry(Arc<store::Store>, String, AtomicBool);
    impl api::probe_manager::TracksProbe for CancelOnRetry {
        fn probe(
            &self,
            path: &std::path::Path,
            ctrl: &library::WorkControl,
        ) -> Result<(library::Tracks, Option<i64>), library::LibraryError> {
            if self.2.swap(false, Ordering::SeqCst) {
                return Err(library::LibraryError::Probe("offline".into()));
            }
            self.0
                .cancel_fingerprint_probe_work(
                    &store::FingerprintCancelScope {
                        file_id: Some(self.1.clone()),
                        include_running: true,
                        ..Default::default()
                    },
                    "admin",
                )
                .unwrap();
            Tracks(AtomicBool::new(false)).probe(path, ctrl)
        }
    }
    let mut f = Fixture::new();
    let file = f.file(1);
    let id = file.file_id.to_string();
    let s = f.state.store();
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    clear_scan_obs(&s);
    let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    f.state = f
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            Arc::new(RecordingCapture {
                calls: Default::default(),
            }),
            Arc::new(CancelOnRetry(s.clone(), id.clone(), AtomicBool::new(true))),
        )
        .unwrap();
    let p = &f.state.probe;
    let clock = Arc::new(FakeClock::new(1_000_000));
    p.set_clock(clock.clone());
    p.resume_background();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert!(p.try_start_workers());
        let ProbeRequestResult::Queued { job_id } =
            p.request_probe(&row, ProbeRequestOrigin::Detail).unwrap()
        else {
            panic!()
        };
        wait_for_job(&s, &job_id, "failed").await;
        clock.set(1_060_000);
        assert_eq!(p.dispatch_due(1_060_000, 10).unwrap(), 1);
        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            loop {
                let jid = s.latest_probe_job_for_ledger(&id).unwrap().unwrap();
                if jid != job_id {
                    let job = s.get_probe_job(&jid).unwrap().unwrap();
                    if job.kind != "media_probe" || !job.is_active() {
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        p.shutdown_workers().await.unwrap();
        assert!(s.get_file_meta(&id).unwrap().is_some());
        let last = s.latest_probe_job_for_ledger(&id).unwrap().unwrap();
        assert_ne!(last, job_id);
        assert_eq!(s.get_probe_job(&last).unwrap().unwrap().kind, "media_probe");
    });
}

fn file_in_season(fixture: &Fixture, season: u32, episode: u32) -> domain::LibraryFile {
    let store = fixture.state.store();
    let library = store.get_library(&fixture.library).unwrap().unwrap();
    let path = library.root_paths[0].join(format!("S{season:02}E{episode:02}.mkv"));
    std::fs::write(&path, b"fixture video").unwrap();
    publish_fixture_file(
        &store,
        &FixtureFile {
            media_id: fixture.media,
            path: path.display().to_string(),
            season: Some(season),
            episode: Some(episode),
            ..Default::default()
        },
    )
    .unwrap()
}

pub(crate) fn cache_with_audio(
    store: &store::Store,
    file: &domain::LibraryFile,
    duration_ms: Option<i64>,
) {
    store
        .put_file_meta_versioned(
            &file.file_id.to_string(),
            &library::Tracks {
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
                    profile: None,
                    channels: Some(2),
                    channel_layout: None,
                    language: Some("eng".into()),
                    title: None,
                    sample_rate: Some("48000".into()),
                    bit_rate: None,
                    bits_per_sample: None,
                    is_default: true,
                    forced: false,
                }],
                subtitles: vec![],
            },
            Some(&file.version.source_version),
            duration_ms,
        )
        .unwrap();
}

struct SourceAwareCapture {
    calls: Arc<std::sync::Mutex<Vec<marker::SampleWindow>>>,
}

impl marker::FingerprintCaptureEngine for SourceAwareCapture {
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
                contiguous_pcm_start_ms: Some(request.window.start_ms),
                ..Default::default()
            },
        })
    }
}

#[test]
fn f1_standalone_retries_respect_stage_scope_and_restart() {
    let (fixture, intro_key, row) = fixture_with_missing_fingerprints();
    let store = fixture.state.store();
    let data_dir = fixture._tmp.path().join("data");
    clear_scan_obs(&store);
    let outro_key = store::ProbeStageKey {
        stage: store::ProbeStage::Outro,
        ..intro_key.clone()
    };
    let s2_file = file_in_season(&fixture, 2, 1);
    let s2_key = store::ProbeStageKey {
        ledger_id: s2_file.file_id.to_string(),
        context_key: intro_key.context_key.clone(),
        stage: store::ProbeStage::Intro,
    };
    // Both intro (due, claimed) and outro (not yet due) fail on season 1 file.
    record_intro_failure(&store, &intro_key, 1_000_000);
    record_intro_failure(&store, &outro_key, 1_000_000);
    // Season 2 standalone failure must stay untouched when cancelling season 1.
    record_intro_failure(&store, &s2_key, 1_000_000);
    let claimed = store
        .claim_due_probe_stages_for_queues(1_060_000, 600_000, 10, false, true, None)
        .unwrap();
    assert_eq!(claimed.len(), 3);
    let old_token = claimed
        .iter()
        .find(|c| c.key == intro_key)
        .unwrap()
        .dispatch_claim_token
        .clone()
        .unwrap();

    let summary = store
        .cancel_fingerprint_probe_work(
            &store::FingerprintCancelScope {
                media_id: Some(fixture.media.to_string()),
                season: Some(1),
                ..Default::default()
            },
            "manual_cancel",
        )
        .unwrap();
    // Both intro and outro retired on the same file -> counted once.
    assert_eq!(summary.cancelled_units, 1);
    assert_eq!(
        store.get_probe_stage(&intro_key).unwrap().unwrap().status,
        store::ProbeStageStatus::Cancelled
    );
    assert_eq!(
        store.get_probe_stage(&outro_key).unwrap().unwrap().status,
        store::ProbeStageStatus::Cancelled
    );
    assert_eq!(
        store.get_probe_stage(&s2_key).unwrap().unwrap().status,
        store::ProbeStageStatus::Failed
    );
    // Reopen Store: cancelled retries stay retired; new failure creates independent lease.
    drop(row);
    let reopened = store::Store::open(&data_dir).unwrap();
    assert!(
        reopened
            .claim_due_probe_stages_for_queues(i64::MAX / 2, 600_000, 10, false, true, None)
            .unwrap()
            .into_iter()
            .all(|c| c.key != intro_key && c.key != outro_key)
    );
    record_intro_failure(&reopened, &intro_key, 2_000_000);
    let newer = reopened
        .claim_due_probe_stages_for_queues(2_300_000, 600_000, 10, false, true, None)
        .unwrap()
        .into_iter()
        .find(|c| c.key == intro_key)
        .unwrap();
    let newer_token = newer.dispatch_claim_token.clone().unwrap();
    assert!(
        !reopened
            .library_write(
                |db| db.has_leased_due_probe_stage(&intro_key, 1_660_000, false, &old_token)
            )
            .unwrap()
    );
    assert!(
        reopened
            .library_write(|db| db.has_leased_due_probe_stage(
                &intro_key,
                2_900_000,
                false,
                &newer_token
            ))
            .unwrap()
    );
}

#[test]
fn f1_preserves_succeeded_exhausted_and_running_stage_rows() {
    let (fixture, intro_key, row) = fixture_with_missing_fingerprints();
    let store = fixture.state.store();
    clear_scan_obs(&store);
    let outro_key = store::ProbeStageKey {
        stage: store::ProbeStage::Outro,
        ..intro_key.clone()
    };
    // Mark intro succeeded.
    assert!(
        store
            .claim_probe_stage(&intro_key, "job-ok", 1_000_000)
            .unwrap()
    );
    assert!(
        store
            .finish_probe_stage(
                &intro_key,
                "job-ok",
                &store::ProbeStageCompletion::Succeeded,
                1_000_000
            )
            .unwrap()
    );
    // Exhaust outro (5 failures).
    for i in 0..5 {
        record_intro_failure(&store, &outro_key, 1_000_000 + i * 4_000_000);
    }
    let summary = store
        .cancel_fingerprint_probe_work(
            &store::FingerprintCancelScope {
                file_id: Some(row.file.file_id.to_string()),
                ..Default::default()
            },
            "manual_cancel",
        )
        .unwrap();
    assert_eq!(summary.cancelled_units, 0);
    assert_eq!(
        store.get_probe_stage(&intro_key).unwrap().unwrap().status,
        store::ProbeStageStatus::Succeeded
    );
    let exhausted = store.get_probe_stage(&outro_key).unwrap().unwrap();
    assert_eq!(exhausted.status, store::ProbeStageStatus::Failed);
    assert_eq!(exhausted.failure_count, 5);

    // Running outro stage row (active_job_id IS NOT NULL) must not be cancelled.
    let f2 = fixture.file(2);
    let running_key = store::ProbeStageKey {
        ledger_id: f2.file_id.to_string(),
        context_key: intro_key.context_key.clone(),
        stage: store::ProbeStage::Outro,
    };
    assert!(
        store
            .claim_probe_stage(&running_key, "active-job", 1_000_000)
            .unwrap()
    );
    let summary2 = store
        .cancel_fingerprint_probe_work(
            &store::FingerprintCancelScope {
                file_id: Some(f2.file_id.to_string()),
                include_running: false,
                ..Default::default()
            },
            "manual_cancel",
        )
        .unwrap();
    assert_eq!(summary2.cancelled_units, 0);
    assert_eq!(
        store.get_probe_stage(&running_key).unwrap().unwrap().status,
        store::ProbeStageStatus::Running
    );
}

#[test]
fn f2_queued_auto_media_probe_suppresses_handoff_and_preserves_ordinary_probe() {
    let f = Fixture::new();
    let auto_file = f.file(1);
    let plain_file = f.file(2);
    let s = f.state.store();
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    clear_scan_obs(&s);
    let auto_id = auto_file.file_id.to_string();
    let plain_id = plain_file.file_id.to_string();
    s.library_write(|db| {
        db.create_probe_job_at_stage(
            "auto-queued",
            "media_probe",
            &f.media.to_string(),
            Some(1),
            "auto-queued",
            &[store::ProbeJobUnitSpec {
                ledger_id: &auto_id,
                kind: "tv",
                force_fingerprint: true,
                reuse_fingerprint_cache: true,
                overwrite_markers: false,
                reuse_media_info_cache: true,
            }],
            store::ProbeDispatchStage::Metadata,
        )?;
        db.create_probe_job_at_stage(
            "plain-queued",
            "media_probe",
            &f.media.to_string(),
            Some(1),
            "plain-queued",
            &[store::ProbeJobUnitSpec {
                ledger_id: &plain_id,
                kind: "tv",
                force_fingerprint: false,
                reuse_fingerprint_cache: true,
                overwrite_markers: false,
                reuse_media_info_cache: true,
            }],
            store::ProbeDispatchStage::Metadata,
        )
    })
    .unwrap();

    let first = s
        .cancel_fingerprint_probe_work(
            &store::FingerprintCancelScope {
                media_id: Some(f.media.to_string()),
                ..Default::default()
            },
            "admin",
        )
        .unwrap();
    assert_eq!(first.cancelled_units, 1);
    let auto_unit = s.probe_job_units("auto-queued").unwrap().remove(0);
    assert_eq!(auto_unit.status, "queued");
    assert!(auto_unit.has_cancelled_fingerprint_handoff());
    let plain_unit = s.probe_job_units("plain-queued").unwrap().remove(0);
    assert_eq!(plain_unit.status, "queued");
    assert!(!plain_unit.has_cancelled_fingerprint_handoff());
    assert_eq!(plain_unit.error, None);

    // Repeating cancel is idempotent.
    let second = s
        .cancel_fingerprint_probe_work(
            &store::FingerprintCancelScope {
                media_id: Some(f.media.to_string()),
                ..Default::default()
            },
            "admin",
        )
        .unwrap();
    assert_eq!(second.cancelled_units, 0);

    // Completing auto_queued must succeed without creating a fingerprint_probe child.
    s.library_write(|db| {
        db.start_probe_unit("auto-queued", &auto_id, store::ProbeDispatchStage::Metadata)
    })
    .unwrap();
    let enqueued = s
        .library_write(|db| {
            db.complete_media_probe_and_enqueue_fingerprint("auto-queued", &auto_id, "fp-child")
        })
        .unwrap();
    assert!(!enqueued);
    assert_eq!(
        s.get_probe_job("auto-queued").unwrap().unwrap().status,
        "succeeded"
    );
    assert!(s.get_probe_job("fp-child").unwrap().is_none());
}

#[test]
fn f3_duration_change_recaptures_outro_reuses_intro_and_handles_adaptive() {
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

        // Extended duration (2400s -> 2700s): valid intro reused, only new outro [2520s, 2700s] captured.
        cache_with_audio(&s, &file, Some(2_700_000));
        let row_2700 = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
        calls.lock().unwrap().clear();
        let ProbeRequestResult::Queued { job_id: job2 } = p
            .request_probe(&row_2700, ProbeRequestOrigin::Detail)
            .unwrap()
        else {
            panic!()
        };
        wait_for_job(&s, &job2, "succeeded").await;
        let recorded = calls.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![marker::SampleWindow::new(2_520_000, 2_700_000)]
        );
        let cache = s.get_fingerprint_cache(&id).unwrap().unwrap();
        assert_eq!(
            cache.outro.unwrap().window,
            marker::SampleWindow::new(2_520_000, 2_700_000)
        );
        assert_eq!(
            p.enqueue_auto_fingerprint_for_file(&row_2700).unwrap(),
            AutoFingerprintAdmission::Covered
        );

        // Shortened duration (2700s -> 2100s) also requires outro recapture.
        cache_with_audio(&s, &file, Some(2_100_000));
        let row_2100 = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
        calls.lock().unwrap().clear();
        let ProbeRequestResult::Queued { job_id: job3 } = p
            .request_probe(&row_2100, ProbeRequestOrigin::Detail)
            .unwrap()
        else {
            panic!()
        };
        wait_for_job(&s, &job3, "succeeded").await;
        assert_eq!(
            calls.lock().unwrap().clone(),
            vec![marker::SampleWindow::new(1_920_000, 2_100_000)]
        );

        // Threshold crossing: shortening to 210s makes outro not expected -> Covered.
        cache_with_audio(&s, &file, Some(210_000));
        let row_210 = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
        assert_eq!(
            p.enqueue_auto_fingerprint_for_file(&row_210).unwrap(),
            AutoFingerprintAdmission::Covered
        );
        // Crossing back above threshold (210s -> 2400s) requires outro again.
        p.pause_fingerprint();
        cache_with_audio(&s, &file, Some(2_400_000));
        let row_2400 = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
        assert_eq!(
            p.enqueue_auto_fingerprint_for_file(&row_2400).unwrap(),
            AutoFingerprintAdmission::Queued
        );
        // Adaptive mode must not treat old 2100s full-window outro as 2400s evidence.
        s.cancel_fingerprint_probe_work(
            &store::FingerprintCancelScope {
                file_id: Some(id.clone()),
                include_running: true,
                ..Default::default()
            },
            "reset",
        )
        .unwrap();
        s.save_raw_scrape_settings(
            r#"{"fingerprint_sampling_mode":"adaptive","fingerprint_duration_secs":180}"#,
        )
        .unwrap();
        assert_eq!(
            p.enqueue_auto_fingerprint_for_file(&row_2400).unwrap(),
            AutoFingerprintAdmission::Queued
        );
        p.shutdown_workers().await.unwrap();
    });
}

#[path = "review_925_probes.rs"]
mod review_925_probes;

#[path = "review_925_handoff.rs"]
mod review_925_handoff;
