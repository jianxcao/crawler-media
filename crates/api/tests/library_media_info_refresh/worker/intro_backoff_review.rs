use super::*;

struct RecordingCapture {
    calls: Arc<std::sync::Mutex<Vec<i64>>>,
}
impl marker::FingerprintCaptureEngine for RecordingCapture {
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
        self.calls.lock().unwrap().push(r.window.start_ms);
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

fn clear_scan_obs(s: &store::Store) {
    for ob in s.scan_probe_obligations(100).unwrap() {
        s.ack_scan_probe_obligation_if_current(&ob).unwrap();
    }
}

#[test]
fn playback_metadata_retry_stays_metadata_only() {
    let mut f = Fixture::new();
    let file = f.file(1);
    let s = f.state.store();
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    clear_scan_obs(&s);
    let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    let tracks = Arc::new(Tracks(AtomicBool::new(true)));
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let cap = Arc::new(RecordingCapture {
        calls: calls.clone(),
    });
    f.state = f
        .state
        .with_probe_engines(Arc::new(marker::ChromaprintEngine), cap, tracks.clone())
        .unwrap();
    let p = f.state.probe.clone();
    let clock = Arc::new(FakeClock::new(1_000_000));
    p.set_clock(clock.clone());
    p.resume_background();
    p.pause_fingerprint();
    let app = router(f.state.clone());
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert!(p.try_start_workers());
        let ProbeRequestResult::Queued { job_id } =
            p.request_probe(&row, ProbeRequestOrigin::Playback).unwrap()
        else {
            panic!()
        };
        wait_for_job(&s, &job_id, "failed").await;
        assert!(!s.probe_job_units(&job_id).unwrap()[0].force_fingerprint);
        tracks.0.store(false, Ordering::SeqCst);
        clock.set(1_060_000);
        assert_eq!(p.dispatch_due(1_060_000, 10).unwrap(), 1);
        let retry_job = s
            .latest_probe_job_for_ledger(&file.file_id.to_string())
            .unwrap()
            .unwrap();
        assert_ne!(retry_job, job_id);
        wait_for_job(&s, &retry_job, "succeeded").await;
        let u = s.probe_job_units(&retry_job).unwrap().remove(0);
        assert!(!u.force_fingerprint);
        assert_eq!(u.stage, store::ProbeDispatchStage::Metadata);
        let response = app
            .oneshot(request(
                "POST",
                "/api/v1/probe/fingerprint/resume",
                Some("management-secret"),
                json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        p.shutdown_workers().await.unwrap();
        assert!(
            calls.lock().unwrap().is_empty(),
            "metadata retry must not capture"
        );
    });
}

#[test]
fn metadata_only_retry_after_reopen() {
    let mut f = Fixture::new();
    let data_dir = f._tmp.path().join("data");
    let file = f.file(1);
    let s = f.state.store();
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    clear_scan_obs(&s);
    let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    let tracks = Arc::new(Tracks(AtomicBool::new(true)));
    f.state = f
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            Arc::new(NoCapture),
            tracks,
        )
        .unwrap();
    let p = &f.state.probe;
    p.set_clock(Arc::new(FakeClock::new(1_000_000)));
    p.resume_background();
    p.pause_fingerprint();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert!(p.try_start_workers());
        let ProbeRequestResult::Queued { job_id } =
            p.request_probe(&row, ProbeRequestOrigin::Playback).unwrap()
        else {
            panic!()
        };
        wait_for_job(&s, &job_id, "failed").await;
        p.shutdown_workers().await.unwrap();
    });
    let reopened = Arc::new(store::Store::open(&data_dir).unwrap());
    let mgr = api::probe_manager::ProbeManager::new_paused(reopened.clone()).unwrap();
    mgr.set_clock(Arc::new(FakeClock::new(1_060_000)));
    mgr.resume_background();
    assert_eq!(mgr.dispatch_due(1_060_000, 10).unwrap(), 1);
    let retry_job = reopened
        .latest_probe_job_for_ledger(&file.file_id.to_string())
        .unwrap()
        .unwrap();
    let u = reopened.probe_job_units(&retry_job).unwrap().remove(0);
    assert!(!u.force_fingerprint);
}

#[test]
fn scan_retry_keeps_independent_capture() {
    let mut f = Fixture::new();
    let file = f.file(1);
    let s = f.state.store();
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    clear_scan_obs(&s);
    let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    let tracks = Arc::new(Tracks(AtomicBool::new(true)));
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let cap = Arc::new(RecordingCapture {
        calls: calls.clone(),
    });
    f.state = f
        .state
        .with_probe_engines(Arc::new(marker::ChromaprintEngine), cap, tracks.clone())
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
        assert!(s.probe_job_units(&job_id).unwrap()[0].force_fingerprint);
        tracks.0.store(false, Ordering::SeqCst);
        clock.set(1_060_000);
        assert_eq!(p.dispatch_due(1_060_000, 10).unwrap(), 1);
        let retry_job = s
            .latest_probe_job_for_ledger(&file.file_id.to_string())
            .unwrap()
            .unwrap();
        assert_ne!(retry_job, job_id);
        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            while calls.lock().unwrap().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(s.probe_job_units(&retry_job).unwrap()[0].force_fingerprint);
        p.shutdown_workers().await.unwrap();
    });
}

fn run_publish_outage_case(
    mode: &str,
) -> (
    store::ProbeJobUnit,
    Option<store::FingerprintCacheEntry>,
    usize,
) {
    let mut f = Fixture::new();
    let file = f.file(1);
    let s = f.state.store();
    f.cache(&file, Some(2_400_000));
    probes::intro_retry_review::cache_with_audio(&s, &file, Some(2_400_000));
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    s.save_raw_scrape_settings(
        &json!({"fingerprint_sampling_mode":"full_window","fingerprint_duration_secs":180})
            .to_string(),
    )
    .unwrap();
    clear_scan_obs(&s);
    let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    let dir = file.path.parent().unwrap().to_path_buf();
    let moved = dir.with_extension("offline");
    if mode == "removed" {
        let second_root = f._tmp.path().join("tv-keep");
        std::fs::create_dir_all(&second_root).unwrap();
        s.create_library(
            domain::MediaKind::Tv,
            "Keep TV",
            &[second_root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    }
    struct CaseCapture {
        mode: String,
        path: std::path::PathBuf,
        lib: String,
        store: Arc<store::Store>,
    }
    impl marker::FingerprintCaptureEngine for CaseCapture {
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
            if r.window.start_ms > 0 {
                match self.mode.as_str() {
                    "outage" => std::fs::rename(
                        self.path.parent().unwrap(),
                        self.path.parent().unwrap().with_extension("offline"),
                    )
                    .unwrap(),
                    "replaced" => std::fs::write(&self.path, b"new-content-version-v2").unwrap(),
                    "removed" => {
                        self.store.begin_library_removal(&self.lib).unwrap();
                    }
                    _ => unreachable!(),
                }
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
    let cap = Arc::new(CaseCapture {
        mode: mode.into(),
        path: file.path.clone(),
        lib: f.library.clone(),
        store: s.clone(),
    });
    f.state = f
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            cap,
            Arc::new(Tracks(AtomicBool::new(false))),
        )
        .unwrap();
    let clock = Arc::new(FakeClock::new(1_000_001));
    f.state.probe.set_clock(clock.clone());
    s.defer_auto_fingerprint(&row, 0).unwrap();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert_eq!(
            api::scan_probe_dispatch::dispatch_once(f.state.clone())
                .await
                .unwrap(),
            1
        );
        let job = s
            .latest_probe_job_for_ledger(&file.file_id.to_string())
            .unwrap()
            .unwrap();
        assert!(f.state.probe.try_start_workers());
        wait_for_job(&s, &job, "cancelled").await;
        f.state.probe.shutdown_workers().await.unwrap();
        let u = s.probe_job_units(&job).unwrap().remove(0);
        let cached = s.get_fingerprint_cache(&file.file_id.to_string()).unwrap();
        let obs = s
            .auto_fingerprint_obligations(i64::MAX, None, 10)
            .unwrap()
            .len();
        if mode == "outage" {
            std::fs::rename(&moved, &dir).unwrap();
            assert!(cached.is_none(), "old job must not publish");
            assert_eq!(obs, 1);
            f.state = f
                .state
                .with_probe_engines(
                    Arc::new(marker::ChromaprintEngine),
                    Arc::new(RecordingCapture {
                        calls: Arc::new(std::sync::Mutex::new(Vec::new())),
                    }),
                    Arc::new(Tracks(AtomicBool::new(false))),
                )
                .unwrap();
            f.state.probe.set_clock(clock.clone());
            clock.set(1_005_001);
            assert_eq!(
                api::scan_probe_dispatch::dispatch_once(f.state.clone())
                    .await
                    .unwrap(),
                1
            );
            let job2 = s
                .latest_probe_job_for_ledger(&file.file_id.to_string())
                .unwrap()
                .unwrap();
            assert_ne!(job2, job);
            assert!(f.state.probe.try_start_workers());
            tokio::time::timeout(std::time::Duration::from_secs(4), async {
                while s.get_probe_job(&job2).unwrap().unwrap().is_active()
                    && s.probe_job_units(&job2).unwrap()[0].stage
                        != store::ProbeDispatchStage::Analysis
                {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            f.state.probe.shutdown_workers().await.unwrap();
            let published = s
                .get_fingerprint_cache(&file.file_id.to_string())
                .unwrap()
                .expect("rearmed job must publish fingerprint cache");
            assert_eq!(
                published.intro.metrics.captured_job_id.as_deref(),
                Some(job2.as_str())
            );
        }
        (u, cached, obs)
    })
}

#[test]
fn full_publish_outage_rearms_auto_obligation() {
    let (u, cached, obs) = run_publish_outage_case("outage");
    assert_eq!(u.status, "cancelled");
    assert_eq!(u.error.as_deref(), Some("source_unavailable"));
    assert!(cached.is_none());
    assert_eq!(obs, 1);
}

#[test]
fn full_publish_replaced_source_does_not_rearm() {
    let (u, cached, obs) = run_publish_outage_case("replaced");
    assert_eq!(u.status, "cancelled");
    assert_eq!(u.error.as_deref(), Some("file_deleted"));
    assert!(cached.is_none());
    assert_eq!(obs, 0);
}

#[test]
fn full_publish_removed_library_does_not_rearm() {
    let (u, cached, obs) = run_publish_outage_case("removed");
    assert_eq!(u.status, "cancelled");
    assert_eq!(u.error.as_deref(), Some("file_deleted"));
    assert!(cached.is_none());
    assert_eq!(obs, 0);
}

struct FixedDurationTracks(Option<i64>);
impl api::probe_manager::TracksProbe for FixedDurationTracks {
    fn probe(
        &self,
        _: &std::path::Path,
        _: &library::WorkControl,
    ) -> Result<(library::Tracks, Option<i64>), library::LibraryError> {
        Ok((
            library::Tracks {
                video: Some(library::VideoTrack {
                    codec: Some("hevc".into()),
                    width: Some(1920),
                    height: Some(1080),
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
                ..Default::default()
            },
            self.0,
        ))
    }
}

fn run_adaptive_case(
    duration_ms: Option<i64>,
    seed_outro_backoff: bool,
) -> (
    store::ProbeJobUnit,
    Vec<i64>,
    Option<store::ProbeStageState>,
) {
    let mut f = Fixture::new();
    let file = f.file(1);
    let s = f.state.store();
    f.cache(&file, duration_ms);
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    s.save_raw_scrape_settings(
        &json!({"fingerprint_sampling_mode":"adaptive","fingerprint_duration_secs":180})
            .to_string(),
    )
    .unwrap();
    clear_scan_obs(&s);
    let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let cap = Arc::new(RecordingCapture {
        calls: calls.clone(),
    });
    f.state = f
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            cap,
            Arc::new(FixedDurationTracks(duration_ms)),
        )
        .unwrap();
    let p = &f.state.probe;
    p.set_clock(Arc::new(FakeClock::new(1_000_001)));
    let outro_key = store::ProbeStageKey {
        ledger_id: file.file_id.to_string(),
        context_key: fixture_context_key(&s, &file, 180, duration_ms),
        stage: store::ProbeStage::Outro,
    };
    if seed_outro_backoff {
        record_intro_failure(&s, &outro_key, 1_000_000);
    }
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let j = match p
            .request_probe(&row, ProbeRequestOrigin::ManualRetry)
            .unwrap()
        {
            ProbeRequestResult::Queued { job_id } => job_id,
            other => panic!("unexpected {other:?}"),
        };
        assert!(p.try_start_workers());
        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            while s.get_probe_job(&j).unwrap().unwrap().is_active()
                && s.probe_job_units(&j).unwrap()[0].stage != store::ProbeDispatchStage::Analysis
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        p.shutdown_workers().await.unwrap();
        let u = s.probe_job_units(&j).unwrap().remove(0);
        let stage = s.get_probe_stage(&outro_key).unwrap();
        (u, calls.lock().unwrap().clone(), stage)
    })
}

#[test]
fn adaptive_short_skips_inapplicable_outro() {
    let (u, starts, _) = run_adaptive_case(Some(200_000), true);
    assert!(
        !u.error
            .unwrap_or_default()
            .contains("capture_stage_deferred")
    );
    assert!(
        starts.iter().all(|&ms| ms == 0),
        "unexpected outro start {starts:?}"
    );
}

#[test]
fn adaptive_outro_boundary() {
    for (duration, expect_outro) in [(None, false), (Some(210_999), false), (Some(211_000), true)] {
        let (_, starts, _) = run_adaptive_case(duration, false);
        let has_outro = starts.iter().any(|&ms| ms > 0);
        assert_eq!(
            has_outro, expect_outro,
            "duration={duration:?} starts={starts:?}"
        );
    }
}

#[test]
fn adaptive_claim_deferred_is_not_network_failure() {
    let mut f = Fixture::new();
    let file = f.file(1);
    let s = f.state.store();
    f.cache(&file, Some(2_400_000));
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    s.save_raw_scrape_settings(
        &json!({"fingerprint_sampling_mode":"adaptive","fingerprint_duration_secs":180})
            .to_string(),
    )
    .unwrap();
    clear_scan_obs(&s);
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let cap = Arc::new(RecordingCapture { calls });
    f.state = f
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            cap,
            Arc::new(Tracks(AtomicBool::new(false))),
        )
        .unwrap();
    let p = &f.state.probe;
    p.set_clock(Arc::new(FakeClock::new(1_000_001)));
    let ledger = file.file_id.to_string();
    let outro_key = store::ProbeStageKey {
        ledger_id: ledger.clone(),
        context_key: fixture_context_key(&s, &file, 180, Some(2_400_000)),
        stage: store::ProbeStage::Outro,
    };
    record_intro_failure(&s, &outro_key, 1_000_000);
    let before = s.get_probe_stage(&outro_key).unwrap().unwrap();
    assert!(
        s.library_write(|db| {
            db.create_probe_job_at_stage(
                "race-defer",
                "fingerprint_probe",
                &f.media.to_string(),
                Some(1),
                "race",
                &[store::ProbeJobUnitSpec {
                    ledger_id: &ledger,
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
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert!(p.try_start_workers());
        wait_for_job(&s, "race-defer", "cancelled").await;
        p.shutdown_workers().await.unwrap();
    });
    let u = s.probe_job_units("race-defer").unwrap().remove(0);
    assert_ne!(u.status, "partial");
    assert!(!u.error.unwrap_or_default().starts_with("protected:"));
    let after = s.get_probe_stage(&outro_key).unwrap().unwrap();
    assert_eq!(after.failure_count, before.failure_count);
    assert_eq!(after.next_retry_at_ms, before.next_retry_at_ms);
}

#[path = "intro_backoff_review_f1.rs"]
mod f1;
#[path = "intro_backoff_review_probes.rs"]
mod probes;
