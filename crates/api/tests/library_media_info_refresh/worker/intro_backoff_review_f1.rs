use super::*;
use api::probe_manager::clock::ProbeClock;

fn fixture_with_audio_fingerprints() -> (Fixture, store::ProbeStageKey, domain::FileCoverage) {
    let fixture = Fixture::new();
    let file = fixture.file(1);
    let src = marker::CaptureSourceFacts {
        audio_stream_index: 0,
        format_start_time_us: Some(0),
        stream_start_pts: Some(0),
        stream_time_base: Some("1/16000".into()),
        codec_name: Some("aac".into()),
        native_sample_rate: Some(48_000),
        audio_channels: Some(2),
        provenance: "fixture".into(),
    };
    let store = fixture.state.store();
    store
        .put_file_meta_versioned(
            &file.file_id.to_string(),
            &library::Tracks {
                video: Some(library::VideoTrack::default()),
                audio: vec![library::AudioTrack {
                    stream_index: Some(0),
                    is_default: true,
                    capture_source: Some(src.clone()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            Some(&file.version.source_version),
            Some(2_400_000),
        )
        .unwrap();
    store
        .set_library_intro_settings(&fixture.library, true, true)
        .unwrap();
    store
        .save_raw_scrape_settings(
            r#"{"fingerprint_sampling_mode":"full_window","fingerprint_duration_secs":180}"#,
        )
        .unwrap();
    let key = store::ProbeStageKey {
        ledger_id: file.file_id.to_string(),
        context_key: api::fingerprint_job::fingerprint_cache_key_with_profile(
            &file.version.source_version,
            180,
            Some(2_400_000),
            &api::fingerprint_job::profile_for_source(Some(&src)),
        ),
        stage: store::ProbeStage::Intro,
    };
    let row = store.file_coverage_by_id(file.file_id).unwrap().unwrap();
    (fixture, key, row)
}

#[test]
fn review_697_full_window_single_exhausted() {
    check_full("control");
}

#[test]
fn review_0d_stale_cache() {
    check_full("stale");
}

#[test]
fn review_0d_only_outro_fails() {
    check_full("fail");
}

#[test]
fn review_0d_reuse_intro() {
    check_full("reuse");
}

#[test]
fn review_0d_reuse_outro_reverse() {
    check_full("reuse_outro");
}

#[test]
fn review_0d_reuse_both_direct_handoff() {
    check_full("reuse_both");
}

#[test]
fn review_0d_usable_intro_outro_fails_partial() {
    check_full("reuse_intro_outro_fail");
}

fn seed_full_window_fixture(store: &store::Store, row: &domain::FileCoverage, mode: &str) {
    let id = row.file.file_id.to_string();
    let src = store.get_file_meta(&id).unwrap().unwrap().audio[0]
        .capture_source
        .clone();
    let profile = api::fingerprint_job::profile_for_source(src.as_ref());
    let profile_key = api::fingerprint_job::capture_profile_key(&profile);
    let make_cap = |start_ms: i64, end_ms: i64| marker::CapturedFingerprint {
        window: marker::SampleWindow::new(start_ms, end_ms),
        words: (1..=1400).collect(),
        pcm_duration_ms: Some(end_ms - start_ms),
        metrics: marker::CaptureMetrics {
            time_mapping_version: 3,
            pcm_frame_ms: 20,
            ffmpeg_exit_code: Some(0),
            audio_stream_index: Some(0),
            source_facts: src.clone(),
            pcm_timeline: marker::PcmTimeline::Contiguous,
            contiguous_pcm_start_ms: Some(start_ms),
            ..Default::default()
        },
    };
    let put_sample = |sample_id: &str, kind: &str, start_ms: i64, end_ms: i64| {
        let cap = make_cap(start_ms, end_ms);
        let att = store::StoredFingerprintAttempt {
            attempt_id: format!("att-{sample_id}"),
            job_id: "previous".into(),
            ledger_id: id.clone(),
            kind: kind.into(),
            window_start_ms: start_ms,
            window_end_ms: end_ms,
            phase: "full_window".into(),
            started_at_ms: 1,
            finished_at_ms: Some(2),
            status: "succeeded".into(),
            error_kind: None,
            metrics_json: "{}".into(),
        };
        store.begin_fingerprint_attempt(&att).unwrap();
        store
            .complete_fingerprint_attempt(
                &att,
                Some(&store::StoredFingerprintSample {
                    sample_id: sample_id.into(),
                    ledger_id: id.clone(),
                    source_version: row.file.version.source_version.clone(),
                    capture_profile_key: profile_key.clone(),
                    kind: kind.into(),
                    window_start_ms: start_ms,
                    window_end_ms: end_ms,
                    pcm_duration_ms: cap.pcm_duration_ms,
                    fingerprint: cap.words,
                    captured_job_id: "previous".into(),
                    captured_at_ms: 2,
                    metrics_json: serde_json::to_string(&cap.metrics).unwrap(),
                }),
            )
            .unwrap();
    };
    match mode {
        "stale" => {
            store
                .put_fingerprint_cache(
                    &id,
                    &store::FingerprintCacheEntry {
                        cache_key: api::fingerprint_job::fingerprint_cache_key_with_profile(
                            &row.file.version.source_version,
                            120,
                            Some(2_400_000),
                            &profile,
                        ),
                        algorithm_version: marker::FINGERPRINT_ALGORITHM_VERSION,
                        sample_duration_secs: 120,
                        media_duration_ms: Some(2_400_000),
                        intro: make_cap(0, 120_000),
                        outro: None,
                    },
                )
                .unwrap();
        }
        "reuse" | "reuse_intro_outro_fail" | "reuse_exhausted" => {
            put_sample("seed-intro", "intro", 0, 180_000);
        }
        "reuse_outro" | "reuse_outro_exhausted" => {
            put_sample("seed-outro", "outro", 2_220_000, 2_400_000);
        }
        "reuse_both" => {
            put_sample("seed-intro", "intro", 0, 180_000);
            put_sample("seed-outro", "outro", 2_220_000, 2_400_000);
        }
        _ => {}
    }
}

fn check_full(mode: &str) {
    let (mut fixture, key, row) = fixture_with_audio_fingerprints();
    let calls = Arc::new(std::sync::Mutex::new(Vec::<(i64, i64)>::new()));
    struct RangeCapture {
        fail: bool,
        calls: Arc<std::sync::Mutex<Vec<(i64, i64)>>>,
    }
    impl marker::FingerprintCaptureEngine for RangeCapture {
        #[allow(clippy::result_large_err)]
        fn capture_window(
            &self,
            r: &marker::CaptureRequest,
        ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
            self.capture_window_after_metadata_controlled(
                r,
                None,
                &marker::WorkControl::default(),
                &mut || Ok(()),
            )
        }
        fn capture_window_after_metadata_controlled(
            &self,
            r: &marker::CaptureRequest,
            source: Option<&marker::CaptureSourceFacts>,
            _control: &marker::WorkControl,
            _begin: &mut dyn FnMut() -> Result<(), marker::CaptureFailure>,
        ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
            self.calls
                .lock()
                .unwrap()
                .push((r.window.start_ms, r.window.end_ms));
            if self.fail {
                return Err(marker::CaptureFailure {
                    kind: marker::CaptureFailureKind::Io,
                    message: "fixture offline".into(),
                    metrics: Default::default(),
                });
            }
            Ok(marker::CapturedFingerprint {
                window: r.window.clone(),
                words: (1..=1400).collect(),
                pcm_duration_ms: Some(r.window.duration_ms()),
                metrics: marker::CaptureMetrics {
                    time_mapping_version: 3,
                    pcm_frame_ms: 20,
                    ffmpeg_exit_code: Some(0),
                    audio_stream_index: source.map(|s| s.audio_stream_index),
                    source_facts: source.cloned(),
                    pcm_timeline: marker::PcmTimeline::Contiguous,
                    contiguous_pcm_start_ms: Some(r.window.start_ms),
                    ..Default::default()
                },
            })
        }
    }
    fixture.state = fixture
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            Arc::new(RangeCapture {
                fail: matches!(mode, "fail" | "reuse_intro_outro_fail"),
                calls: calls.clone(),
            }),
            Arc::new(Tracks(AtomicBool::new(false))),
        )
        .unwrap();
    let store = fixture.state.store();
    clear_scan_obs(&store);
    seed_full_window_fixture(&store, &row, mode);
    let mut now = 1_000_000;
    let seed_exhausted_intro = !matches!(
        mode,
        "reuse" | "reuse_outro" | "reuse_outro_exhausted" | "reuse_both" | "reuse_intro_outro_fail"
    );
    let seed_exhausted_outro = mode == "reuse_outro_exhausted";
    let outro_key = store::ProbeStageKey {
        stage: store::ProbeStage::Outro,
        ..key.clone()
    };
    for delay in [60_000, 300_000, 900_000, 3_600_000, 1_000] {
        if seed_exhausted_intro {
            record_intro_failure(&store, &key, now);
        }
        if seed_exhausted_outro {
            record_intro_failure(&store, &outro_key, now);
        }
        now += delay;
    }
    let clock = Arc::new(FakeClock::new(now));
    let probe = &fixture.state.probe;
    probe.set_clock(clock.clone());
    probe.resume_background();
    let res = if mode == "reuse_both" {
        assert_eq!(
            probe
                .request_probe(&row, ProbeRequestOrigin::Detail)
                .unwrap(),
            ProbeRequestResult::Complete
        );
        return;
    } else {
        probe
            .request_probe(&row, ProbeRequestOrigin::Detail)
            .unwrap()
    };
    let ProbeRequestResult::Queued { job_id } = res else {
        panic!("{res:?}")
    };
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert!(probe.try_start_workers());
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while store.get_probe_job(&job_id).unwrap().unwrap().is_active() {
                clock.set(clock.now_ms() + 5_000);
                probe.wake_dispatch();
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "timeout detail: job={:?} units={:?} intro={:?} outro={:?}",
                store.get_probe_job(&job_id).unwrap(),
                store.probe_job_units(&job_id).unwrap(),
                store.get_probe_stage(&key).unwrap(),
                store
                    .get_probe_stage(&store::ProbeStageKey {
                        stage: store::ProbeStage::Outro,
                        ..key.clone()
                    })
                    .unwrap(),
            )
        });
        probe.shutdown_workers().await.unwrap();
    });
    let outro = store::ProbeStageKey {
        stage: store::ProbeStage::Outro,
        ..key.clone()
    };
    let job = store.get_probe_job(&job_id).unwrap().unwrap();
    let units = store.probe_job_units(&job_id).unwrap();
    if mode == "reuse_exhausted" {
        assert_eq!(*calls.lock().unwrap(), vec![(2_220_000, 2_400_000)]);
        let head = store.get_probe_stage(&key).unwrap();
        assert_eq!(
            head.unwrap().failure_count,
            5,
            "reused intro backoff must remain 5"
        );
        let tail = store.get_probe_stage(&outro).unwrap();
        assert_ne!(units[0].status, "cancelled", "tail={tail:?} {units:?}");
        assert_eq!(tail.unwrap().status, store::ProbeStageStatus::Succeeded);
        assert_ne!(units[0].status, "failed", "{units:?}");
        return;
    }
    if mode == "reuse_outro_exhausted" {
        assert_eq!(*calls.lock().unwrap(), vec![(0, 180_000)]);
        let tail = store.get_probe_stage(&outro).unwrap();
        assert_eq!(
            tail.unwrap().failure_count,
            5,
            "reused outro backoff must remain 5"
        );
        let head = store.get_probe_stage(&key).unwrap();
        assert_ne!(units[0].status, "cancelled", "head={head:?} {units:?}");
        assert_eq!(head.unwrap().status, store::ProbeStageStatus::Succeeded);
        assert_ne!(units[0].status, "failed", "{units:?}");
        return;
    }
    if mode == "fail" {
        assert_eq!(
            store.get_probe_stage(&key).unwrap().unwrap().failure_count,
            5
        );
        assert_eq!(
            store
                .get_probe_stage(&outro)
                .unwrap()
                .unwrap()
                .failure_count,
            1
        );
        assert_eq!(units[0].status, "failed", "{units:?} {job:?}");
        assert_eq!(job.status, "failed");
        return;
    }
    if mode == "reuse_intro_outro_fail" {
        assert_eq!(units[0].status, "partial", "{units:?} {job:?}");
        assert_eq!(*calls.lock().unwrap(), vec![(2_220_000, 2_400_000)]);
        return;
    }
    if mode == "reuse" {
        assert_eq!(*calls.lock().unwrap(), vec![(2_220_000, 2_400_000)]);
        assert_ne!(units[0].status, "failed", "{units:?}");
        return;
    }
    if mode == "reuse_outro" {
        assert_eq!(*calls.lock().unwrap(), vec![(0, 180_000)]);
        assert_ne!(units[0].status, "failed", "{units:?}");
        return;
    }
    // Intro is already exhausted with no reusable Intro sample: Outro runs and succeeds
    // independently, while the job/unit preserve the persisted Intro failure instead of
    // reporting a false full success.
    assert_eq!(units[0].status, "failed", "{units:?} {job:?}");
    let outro_state = store.get_probe_stage(&outro).unwrap();
    assert!(outro_state.is_some(), "missing Outro attempt, job={job:?}");
    assert_eq!(
        outro_state.unwrap().status,
        store::ProbeStageStatus::Succeeded,
        "outro should succeed, job={job:?}"
    );
    assert_eq!(
        store.get_probe_stage(&key).unwrap().unwrap().failure_count,
        5,
        "exhausted Intro failure_count must remain unchanged"
    );
    assert_eq!(
        *calls.lock().unwrap(),
        vec![(2_220_000, 2_400_000)],
        "must capture only Outro 2220..2400s"
    );
    assert_ne!(job.status, "cancelled", "job={job:?}");
    assert_eq!(job.status, "failed", "job={job:?}");
    assert_eq!(
        job.error.as_deref(),
        Some("capture unavailable"),
        "job={job:?}"
    );
    // Repeated Detail and Auto visits must not loop re-enqueueing.
    assert_eq!(
        probe
            .request_probe(&row, ProbeRequestOrigin::Detail)
            .unwrap(),
        ProbeRequestResult::Exhausted
    );
    assert_eq!(
        probe.enqueue_auto_fingerprint_for_file(&row).unwrap(),
        api::probe_manager::AutoFingerprintAdmission::Ineligible
    );
}

#[test]
fn review_697_full_window_auto_both_outro_exhausted_and_waiting() {
    // 1. Auto entry when only Intro is exhausted: runs Outro only, no loop.
    {
        let (mut fixture, key, row) = fixture_with_audio_fingerprints();
        let calls = Arc::new(std::sync::Mutex::new(Vec::<i64>::new()));
        fixture.state = fixture
            .state
            .with_probe_engines(
                Arc::new(marker::ChromaprintEngine),
                Arc::new(RecordingCapture {
                    calls: calls.clone(),
                }),
                Arc::new(Tracks(AtomicBool::new(false))),
            )
            .unwrap();
        let store = fixture.state.store();
        clear_scan_obs(&store);
        let mut now = 1_000_000;
        for delay in [60_000, 300_000, 900_000, 3_600_000, 1_000] {
            record_intro_failure(&store, &key, now);
            now += delay;
        }
        let clock = Arc::new(FakeClock::new(now));
        let probe = &fixture.state.probe;
        probe.set_clock(clock.clone());
        probe.resume_background();
        assert_eq!(
            probe.enqueue_auto_fingerprint_for_file(&row).unwrap(),
            api::probe_manager::AutoFingerprintAdmission::Queued
        );
        let job_id = store
            .latest_probe_job_for_ledger(&key.ledger_id)
            .unwrap()
            .unwrap();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            assert!(probe.try_start_workers());
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while store.get_probe_job(&job_id).unwrap().unwrap().is_active() {
                    clock.set(clock.now_ms() + 5_000);
                    probe.wake_dispatch();
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "timeout auto: job={:?} units={:?} intro={:?} outro={:?}",
                    store.get_probe_job(&job_id).unwrap(),
                    store.probe_job_units(&job_id).unwrap(),
                    store.get_probe_stage(&key).unwrap(),
                    store
                        .get_probe_stage(&store::ProbeStageKey {
                            stage: store::ProbeStage::Outro,
                            ..key.clone()
                        })
                        .unwrap(),
                )
            });
            probe.shutdown_workers().await.unwrap();
        });
        assert_eq!(*calls.lock().unwrap(), vec![2_220_000]);
        assert_eq!(
            store.get_probe_stage(&key).unwrap().unwrap().failure_count,
            5
        );
        assert_eq!(
            probe.enqueue_auto_fingerprint_for_file(&row).unwrap(),
            api::probe_manager::AutoFingerprintAdmission::Ineligible
        );
    }
    // 2. Only Outro exhausted: runs Intro only, preserves Outro failure_count, no loop.
    {
        let (mut fixture, intro_key, row) = fixture_with_audio_fingerprints();
        let outro_key = store::ProbeStageKey {
            stage: store::ProbeStage::Outro,
            ..intro_key.clone()
        };
        let calls = Arc::new(std::sync::Mutex::new(Vec::<i64>::new()));
        fixture.state = fixture
            .state
            .with_probe_engines(
                Arc::new(marker::ChromaprintEngine),
                Arc::new(RecordingCapture {
                    calls: calls.clone(),
                }),
                Arc::new(Tracks(AtomicBool::new(false))),
            )
            .unwrap();
        let store = fixture.state.store();
        clear_scan_obs(&store);
        let mut now = 1_000_000;
        for delay in [60_000, 300_000, 900_000, 3_600_000, 1_000] {
            record_intro_failure(&store, &outro_key, now);
            now += delay;
        }
        let clock = Arc::new(FakeClock::new(now));
        let probe = &fixture.state.probe;
        probe.set_clock(clock.clone());
        probe.resume_background();
        let ProbeRequestResult::Queued { job_id } = probe
            .request_probe(&row, ProbeRequestOrigin::Detail)
            .unwrap()
        else {
            panic!("expected intro-only job to queue");
        };
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            assert!(probe.try_start_workers());
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while store.get_probe_job(&job_id).unwrap().unwrap().is_active() {
                    clock.set(clock.now_ms() + 5_000);
                    probe.wake_dispatch();
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "timeout auto: job={:?} units={:?} intro={:?} outro={:?}",
                    store.get_probe_job(&job_id).unwrap(),
                    store.probe_job_units(&job_id).unwrap(),
                    store.get_probe_stage(&intro_key).unwrap(),
                    store
                        .get_probe_stage(&store::ProbeStageKey {
                            stage: store::ProbeStage::Outro,
                            ..intro_key.clone()
                        })
                        .unwrap(),
                )
            });
            probe.shutdown_workers().await.unwrap();
        });
        assert_eq!(*calls.lock().unwrap(), vec![0]);
        assert_eq!(
            store
                .get_probe_stage(&outro_key)
                .unwrap()
                .unwrap()
                .failure_count,
            5
        );
        assert_eq!(
            probe
                .request_probe(&row, ProbeRequestOrigin::Detail)
                .unwrap(),
            ProbeRequestResult::Exhausted
        );
        assert_eq!(
            probe.enqueue_auto_fingerprint_for_file(&row).unwrap(),
            api::probe_manager::AutoFingerprintAdmission::Ineligible
        );
    }
    // 3. Both exhausted -> Exhausted / Ineligible.
    {
        let (fixture, intro_key, row) = fixture_with_missing_fingerprints();
        let outro_key = store::ProbeStageKey {
            stage: store::ProbeStage::Outro,
            ..intro_key.clone()
        };
        let store = fixture.state.store();
        clear_scan_obs(&store);
        let mut now = 1_000_000;
        for delay in [60_000, 300_000, 900_000, 3_600_000, 1_000] {
            record_intro_failure(&store, &intro_key, now);
            record_intro_failure(&store, &outro_key, now);
            now += delay;
        }
        fixture.state.probe.set_clock(Arc::new(FakeClock::new(now)));
        assert_eq!(
            fixture
                .state
                .probe
                .request_probe(&row, ProbeRequestOrigin::Detail)
                .unwrap(),
            ProbeRequestResult::Exhausted
        );
        assert_eq!(
            fixture
                .state
                .probe
                .enqueue_auto_fingerprint_for_file(&row)
                .unwrap(),
            api::probe_manager::AutoFingerprintAdmission::Ineligible
        );
    }
    // 4. Intro in active backoff (Waiting) while Outro is Runnable -> Waiting / Deferred.
    {
        let (fixture, intro_key, row) = fixture_with_missing_fingerprints();
        let store = fixture.state.store();
        clear_scan_obs(&store);
        record_intro_failure(&store, &intro_key, 1_000_000);
        fixture
            .state
            .probe
            .set_clock(Arc::new(FakeClock::new(1_000_001)));
        assert!(matches!(
            fixture
                .state
                .probe
                .request_probe(&row, ProbeRequestOrigin::Detail)
                .unwrap(),
            ProbeRequestResult::Waiting { .. }
        ));
        assert_eq!(
            fixture
                .state
                .probe
                .enqueue_auto_fingerprint_for_file(&row)
                .unwrap(),
            api::probe_manager::AutoFingerprintAdmission::Deferred
        );
    }
}

#[test]
fn review_38_exhausted_cached_intro() {
    check_full("reuse_exhausted");
}

#[test]
fn review_38_exhausted_cached_outro() {
    check_full("reuse_outro_exhausted");
}

#[test]
fn review_38_invalidated_cache_rejects_reused_handoff() {
    let (fixture, intro_key, row) = fixture_with_audio_fingerprints();
    let store = fixture.state.store();
    clear_scan_obs(&store);
    seed_full_window_fixture(&store, &row, "reuse_exhausted");
    let mut now = 1_000_000;
    for delay in [60_000, 300_000, 900_000, 3_600_000, 1_000] {
        record_intro_failure(&store, &intro_key, now);
        now += delay;
    }
    let outro_key = store::ProbeStageKey {
        stage: store::ProbeStage::Outro,
        ..intro_key.clone()
    };
    assert!(
        store
            .claim_probe_stage(&outro_key, "handoff-job", now)
            .unwrap()
    );
    assert!(
        store
            .finish_probe_stage(
                &outro_key,
                "handoff-job",
                &store::ProbeStageCompletion::Succeeded,
                now
            )
            .unwrap()
    );
    let lid = row.file.file_id.to_string();
    assert!(
        store
            .library_write(|db| {
                db.create_probe_job_at_stage(
                    "handoff-job",
                    "fingerprint_probe",
                    &row.file.media_id.to_string(),
                    Some(1),
                    &format!("ledger:{lid}"),
                    &[store::ProbeJobUnitSpec {
                        ledger_id: &lid,
                        kind: "tv",
                        force_fingerprint: true,
                        reuse_fingerprint_cache: true,
                        overwrite_markers: false,
                        reuse_media_info_cache: true,
                    }],
                    store::ProbeDispatchStage::Fingerprint,
                )
            })
            .unwrap()
    );
    assert!(
        store
            .start_probe_unit("handoff-job", &lid, store::ProbeDispatchStage::Fingerprint)
            .unwrap()
    );
    let req = store::ProbeAnalysisRequest {
        dispatch: store::ProbeDispatchId {
            job_id: "handoff-job".into(),
            ledger_id: lid.clone(),
            stage: store::ProbeDispatchStage::Fingerprint,
        },
        target: row,
        season: 1,
        sampling_mode: "full_window".into(),
        analysis_policy_key: "pol".into(),
        analysis_policy_json: "{}".into(),
        capture_context_key: intro_key.context_key.clone(),
        required_kinds: vec!["intro".into(), "outro".into()],
        selected_audio_index: None,
    };
    let participant = store.prepare_probe_analysis(&req).unwrap();
    let src = store.get_file_meta(&lid).unwrap().unwrap().audio[0]
        .capture_source
        .clone();
    let profile_key = api::fingerprint_job::capture_profile_key(
        &api::fingerprint_job::profile_for_source(src.as_ref()),
    );
    let reused = store::ReusedStageEvidence {
        kind: "intro".into(),
        evidence_id: "sample:seed-intro".into(),
        source_profile_key: profile_key,
        window_start_ms: 0,
        window_end_ms: 180_000,
        expected_audio_stream_index: Some(0),
    };
    // Mutate the cached sample after preparing participant: handoff MUST reject.
    let db = rusqlite::Connection::open(store.data_dir().join("library.db")).unwrap();
    db.execute(
        "DELETE FROM fingerprint_samples WHERE sample_id = 'seed-intro'",
        [],
    )
    .unwrap();
    assert!(
        !store
            .advance_probe_unit_to_analysis_with_handoff(&participant, None, &[reused])
            .unwrap(),
        "invalidated reused evidence must reject handoff"
    );
}
