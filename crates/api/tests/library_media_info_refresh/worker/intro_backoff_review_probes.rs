use super::*;

#[test]
fn cancel_invalidates_claimed_metadata_lease() {
    let mut f = Fixture::new();
    let file = f.file(1);
    let s = f.state.store();
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    clear_scan_obs(&s);
    let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    let tracks = Arc::new(Tracks(AtomicBool::new(true)));
    let cap = Arc::new(RecordingCapture {
        calls: Arc::new(std::sync::Mutex::new(Vec::new())),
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
        let batch = s
            .claim_due_probe_stages_for_queues(1_060_000, 600_000, 10, true, false, None)
            .unwrap();
        assert_eq!(batch.len(), 1);
        assert!(batch[0].retry_fingerprint);
        let token = batch[0].dispatch_claim_token.clone().unwrap();
        s.defer_auto_fingerprint(&row, 1_060_000).unwrap();
        let summary = s
            .cancel_fingerprint_probe_work(
                &store::FingerprintCancelScope {
                    file_id: Some(file.file_id.to_string()),
                    ..Default::default()
                },
                "admin",
            )
            .unwrap();
        assert_eq!(summary.cancelled_units, 1);
        let key = &batch[0].key;
        let state = s.get_probe_stage(key).unwrap().unwrap();
        assert!(!state.retry_fingerprint);
        assert_eq!(state.status, store::ProbeStageStatus::Failed);
        assert_eq!(state.failure_count, 1);
        assert_eq!(state.next_retry_at_ms, Some(1_060_000));
        let stale = s
            .library_write(|db| db.has_leased_due_probe_stage(key, 1_660_000, true, &token))
            .unwrap();
        p.shutdown_workers().await.unwrap();
        assert!(!stale, "cancelled handoff lease remains valid");
    });
}

#[test]
fn cancel_then_reclaim_same_clock() {
    let mut f = Fixture::new();
    let f1 = f.file(1);
    let f2 = f.file(2);
    let s = f.state.store();
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    clear_scan_obs(&s);
    let r1 = s.file_coverage_by_id(f1.file_id).unwrap().unwrap();
    let r2 = s.file_coverage_by_id(f2.file_id).unwrap().unwrap();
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
    p.pause_fingerprint();
    let app = router(f.state.clone());
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert!(p.try_start_workers());
        let ProbeRequestResult::Queued { job_id: j1 } =
            p.request_probe(&r1, ProbeRequestOrigin::Detail).unwrap()
        else {
            panic!()
        };
        let ProbeRequestResult::Queued { job_id: j2 } =
            p.request_probe(&r2, ProbeRequestOrigin::Detail).unwrap()
        else {
            panic!()
        };
        wait_for_job(&s, &j1, "failed").await;
        wait_for_job(&s, &j2, "failed").await;
        tracks.0.store(false, Ordering::SeqCst);
        clock.set(1_060_000);
        let old_batch = s
            .claim_due_probe_stages_for_queues(1_060_000, 600_000, 10, true, false, None)
            .unwrap();
        assert_eq!(old_batch.len(), 2);
        let old1 = old_batch
            .iter()
            .find(|st| st.key.ledger_id == f1.file_id.to_string())
            .unwrap();
        let old_tok = old1.dispatch_claim_token.clone().unwrap();
        assert!(old1.retry_fingerprint);
        s.defer_auto_fingerprint(&r1, 1_060_000).unwrap();
        s.cancel_fingerprint_probe_work(
            &store::FingerprintCancelScope {
                file_id: Some(f1.file_id.to_string()),
                ..Default::default()
            },
            "admin",
        )
        .unwrap();
        // Reclaim at the EXACT same clock ms: same lease_until_ms = 1_660_000.
        let new_batch = s
            .claim_due_probe_stages_for_queues(1_060_000, 600_000, 10, true, false, None)
            .unwrap();
        assert_eq!(new_batch.len(), 1);
        let new1 = &new_batch[0];
        assert_eq!(new1.key, old1.key);
        assert!(!new1.retry_fingerprint);
        let new_tok = new1.dispatch_claim_token.clone().unwrap();
        assert_ne!(new_tok, old_tok);
        assert!(
            !s.library_write(
                |db| db.has_leased_due_probe_stage(&old1.key, 1_660_000, true, &old_tok)
            )
            .unwrap()
        );
        assert!(
            !s.library_write(
                |db| db.finish_due_probe_stage_claim(&old1.key, 1_660_000, true, &old_tok, false)
            )
            .unwrap(),
            "stale claim must not release newer lease"
        );
        assert!(
            s.library_write(
                |db| db.has_leased_due_probe_stage(&new1.key, 1_660_000, false, &new_tok)
            )
            .unwrap()
        );
        // New metadata claim completes without fingerprint intent.
        assert!(
            s.library_write(
                |db| db.finish_due_probe_stage_claim(&new1.key, 1_660_000, false, &new_tok, false)
            )
            .unwrap()
        );
        assert_eq!(p.dispatch_due(1_060_000, 10).unwrap(), 1);
        let retry1 = s
            .latest_probe_job_for_ledger(&f1.file_id.to_string())
            .unwrap()
            .unwrap();
        wait_for_job(&s, &retry1, "succeeded").await;
        assert!(!s.probe_job_units(&retry1).unwrap()[0].force_fingerprint);
        // Neighbor f2 still keeps retry_fingerprint = true.
        let neighbor = old_batch
            .iter()
            .find(|st| st.key.ledger_id == f2.file_id.to_string())
            .unwrap();
        assert!(
            s.get_probe_stage(&neighbor.key)
                .unwrap()
                .unwrap()
                .retry_fingerprint
        );
        let resp = app
            .oneshot(request(
                "POST",
                "/api/v1/probe/fingerprint/resume",
                Some("management-secret"),
                json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        p.shutdown_workers().await.unwrap();
        assert!(calls.lock().unwrap().is_empty());
    });
}

#[test]
fn playback_overtakes_detail_preserves_capture() {
    let mut f = Fixture::new();
    let file = f.file(1);
    let s = f.state.store();
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    clear_scan_obs(&s);
    let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    let tracks = Arc::new(Tracks(AtomicBool::new(true)));
    let cap = Arc::new(RecordingCapture {
        calls: Arc::new(std::sync::Mutex::new(Vec::new())),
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
        let ProbeRequestResult::Queued { job_id: playback } =
            p.request_probe(&row, ProbeRequestOrigin::Playback).unwrap()
        else {
            panic!("playback not queued")
        };
        wait_for_job(&s, &playback, "succeeded").await;
        assert!(!s.probe_job_units(&playback).unwrap()[0].force_fingerprint);
        clock.set(2_000_000);
        let due = p.dispatch_due(2_000_000, 10).unwrap();
        let scans = api::scan_probe_dispatch::dispatch_once(f.state.clone())
            .await
            .unwrap();
        let last = s
            .latest_probe_job_for_ledger(&file.file_id.to_string())
            .unwrap()
            .unwrap();
        assert_ne!(
            last, playback,
            "missing independent capture, due={due}, scans={scans}"
        );
        // Dispatching again must not create a duplicate capture job.
        let again = api::scan_probe_dispatch::dispatch_once(f.state.clone())
            .await
            .unwrap();
        assert_eq!(again, 0);
        assert_eq!(
            s.latest_probe_job_for_ledger(&file.file_id.to_string())
                .unwrap()
                .as_deref(),
            Some(last.as_str())
        );
        p.shutdown_workers().await.unwrap();
    });
}

#[test]
fn playback_failure_preserves_prior_capture() {
    let mut f = Fixture::new();
    let file = f.file(1);
    let s = f.state.store();
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    clear_scan_obs(&s);
    let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    let tracks = Arc::new(Tracks(AtomicBool::new(true)));
    let cap = Arc::new(RecordingCapture {
        calls: Arc::new(std::sync::Mutex::new(Vec::new())),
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
        let ProbeRequestResult::Queued { job_id: detail } =
            p.request_probe(&row, ProbeRequestOrigin::Detail).unwrap()
        else {
            panic!()
        };
        wait_for_job(&s, &detail, "failed").await;
        let meta_key = store::ProbeStageKey {
            ledger_id: file.file_id.to_string(),
            context_key: row.file.version.source_version.clone(),
            stage: store::ProbeStage::Metadata,
        };
        assert!(
            s.get_probe_stage(&meta_key)
                .unwrap()
                .unwrap()
                .retry_fingerprint
        );
        // Playback fails too at t=1_060_000 -> must preserve retry_fingerprint = true.
        clock.set(1_060_000);
        let ProbeRequestResult::Queued { job_id: playback } =
            p.request_probe(&row, ProbeRequestOrigin::Playback).unwrap()
        else {
            panic!()
        };
        wait_for_job(&s, &playback, "failed").await;
        assert!(!s.probe_job_units(&playback).unwrap()[0].force_fingerprint);
        assert!(
            s.get_probe_stage(&meta_key)
                .unwrap()
                .unwrap()
                .retry_fingerprint,
            "playback failure must preserve prior Detail capture intent"
        );
        p.shutdown_workers().await.unwrap();
    });
}

#[test]
fn cancel_before_playback_publish_skips_capture() {
    let mut f = Fixture::new();
    let file = f.file(1);
    let s = f.state.store();
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    clear_scan_obs(&s);
    let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    let tracks = Arc::new(Tracks(AtomicBool::new(true)));
    let cap = Arc::new(RecordingCapture {
        calls: Arc::new(std::sync::Mutex::new(Vec::new())),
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
        let ProbeRequestResult::Queued { job_id: detail } =
            p.request_probe(&row, ProbeRequestOrigin::Detail).unwrap()
        else {
            panic!()
        };
        wait_for_job(&s, &detail, "failed").await;
        s.cancel_fingerprint_probe_work(
            &store::FingerprintCancelScope {
                file_id: Some(file.file_id.to_string()),
                ..Default::default()
            },
            "admin",
        )
        .unwrap();
        tracks.0.store(false, Ordering::SeqCst);
        clock.set(1_060_000);
        let ProbeRequestResult::Queued { job_id: playback } =
            p.request_probe(&row, ProbeRequestOrigin::Playback).unwrap()
        else {
            panic!()
        };
        wait_for_job(&s, &playback, "succeeded").await;
        clock.set(2_000_000);
        assert_eq!(p.dispatch_due(2_000_000, 10).unwrap(), 0);
        assert_eq!(
            api::scan_probe_dispatch::dispatch_once(f.state.clone())
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            s.latest_probe_job_for_ledger(&file.file_id.to_string())
                .unwrap()
                .as_deref(),
            Some(playback.as_str())
        );
        p.shutdown_workers().await.unwrap();
    });
}

#[test]
fn pure_playback_creates_no_fingerprint_after_restart() {
    let mut f = Fixture::new();
    let file = f.file(1);
    let data = f._tmp.path().join("data");
    let s = f.state.store();
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    clear_scan_obs(&s);
    let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    let tracks = Arc::new(Tracks(AtomicBool::new(false)));
    let cap = Arc::new(RecordingCapture {
        calls: Arc::new(std::sync::Mutex::new(Vec::new())),
    });
    f.state = f
        .state
        .with_probe_engines(Arc::new(marker::ChromaprintEngine), cap, tracks)
        .unwrap();
    let p = &f.state.probe;
    p.set_clock(Arc::new(FakeClock::new(1_000_000)));
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert!(p.try_start_workers());
        let ProbeRequestResult::Queued { job_id: playback } =
            p.request_probe(&row, ProbeRequestOrigin::Playback).unwrap()
        else {
            panic!()
        };
        wait_for_job(&s, &playback, "succeeded").await;
        p.shutdown_workers().await.unwrap();
        let reopened = store::Store::open(&data).unwrap();
        assert_eq!(
            reopened
                .latest_probe_job_for_ledger(&file.file_id.to_string())
                .unwrap()
                .as_deref(),
            Some(playback.as_str())
        );
        assert_eq!(
            reopened.fingerprint_queue_counts().unwrap().total_pending,
            0
        );
    });
}

#[test]
fn manual_episode_recapture_hot_and_cold_and_backoff() {
    for (warm_cache, failures) in [(true, 1usize), (true, 5), (false, 5)] {
        run_manual_episode_case(warm_cache, failures);
    }
}

fn run_manual_episode_case(warm_cache: bool, failures: usize) {
    let (mut f, key, row) = fixture_with_missing_fingerprints();
    let data = f._tmp.path().join("data");
    let s = f.state.store();
    clear_scan_obs(&s);
    if warm_cache {
        f.cache(&row.file, Some(2_400_000));
    }
    s.save_raw_scrape_settings(
        &json!({"fingerprint_sampling_mode": "adaptive", "fingerprint_duration_secs": 180})
            .to_string(),
    )
    .unwrap();
    for t in [1_000_000, 1_060_000, 1_360_000, 2_260_000, 5_860_000]
        .into_iter()
        .take(failures)
    {
        record_intro_failure(&s, &key, t);
    }
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let cap = Arc::new(RecordingCapture {
        calls: calls.clone(),
    });
    f.state = f
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            cap,
            Arc::new(FixedDurationTracks(Some(2_400_000))),
        )
        .unwrap();
    let p = &f.state.probe;
    let now = if failures >= 5 { 7_000_000 } else { 1_000_001 };
    p.set_clock(Arc::new(FakeClock::new(now)));
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let url = format!(
            "/api/v1/libraries/{}/items/{}/markers/detect",
            f.library, f.media
        );
        let resp = router(f.state.clone())
            .oneshot(request(
                "POST",
                &url,
                Some("management-secret"),
                json!({"season":1,"episode":1,"file_id":key.ledger_id,"mode":"recapture"}),
            ))
            .await
            .unwrap();
        let body = json_body(resp).await;
        assert_eq!(
            body["data"]["queued"], true,
            "warm={warm_cache} f={failures} {body}"
        );
        let id = body["data"]["job"]["id"].as_str().unwrap().to_owned();
        if !warm_cache {
            // Reopen before worker starts to prove explicit_fingerprint_retry persists.
            drop(s);
            let reopened = store::Store::open(&data).unwrap();
            assert!(reopened.get_probe_job(&id).unwrap().is_some());
        }
        let s = f.state.store();
        p.try_start_workers();
        let final_id = tokio::time::timeout(std::time::Duration::from_secs(4), async {
            loop {
                let latest = s
                    .latest_probe_job_for_ledger(&key.ledger_id)
                    .unwrap()
                    .unwrap();
                let u = s.probe_job_units(&latest).unwrap().remove(0);
                if u.stage == store::ProbeDispatchStage::Analysis
                    || u.status == "cancelled"
                    || u.status == "failed"
                    || u.status == "succeeded"
                {
                    break latest;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        p.shutdown_workers().await.unwrap();
        let u = s.probe_job_units(&final_id).unwrap().remove(0);
        assert_ne!(
            u.status, "cancelled",
            "warm={warm_cache} failures={failures} {:?}",
            u.error
        );
        assert!(
            !calls.lock().unwrap().is_empty(),
            "warm={warm_cache} failures={failures} must actually capture"
        );
    });
}

#[test]
fn full_window_outro_threshold() {
    for (duration_ms, expect_outro) in [(200_000, false), (210_999, false), (211_000, true)] {
        run_full_window_threshold_case(duration_ms, expect_outro);
    }
}

fn run_full_window_threshold_case(duration_ms: i64, expect_outro: bool) {
    let (mut f, mut key, row) = fixture_with_missing_fingerprints();
    let s = f.state.store();
    clear_scan_obs(&s);
    intro_retry_review::cache_with_audio(&s, &row.file, Some(duration_ms));
    let source = api::fingerprint_job::capture_source(
        &s.get_file_meta(&row.file.file_id.to_string())
            .unwrap()
            .unwrap(),
        None,
    )
    .unwrap();
    key.context_key = api::fingerprint_job::fingerprint_cache_key_with_profile(
        &row.file.version.source_version,
        180,
        Some(duration_ms),
        &api::fingerprint_job::profile_for_source(Some(&source)),
    );
    key.stage = store::ProbeStage::Outro;
    record_intro_failure(&s, &key, 1_000_000);
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let cap = Arc::new(RecordingCapture {
        calls: calls.clone(),
    });
    f.state = f
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            cap,
            Arc::new(FixedDurationTracks(Some(duration_ms))),
        )
        .unwrap();
    let p = &f.state.probe;
    p.set_clock(Arc::new(FakeClock::new(1_000_001)));
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        if expect_outro {
            assert!(
                s.library_write(|db| {
                    db.create_probe_job_at_stage(
                        "long-deferred",
                        "fingerprint_probe",
                        &f.media.to_string(),
                        Some(1),
                        "long-deferred",
                        &[store::ProbeJobUnitSpec {
                            ledger_id: &key.ledger_id,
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
            p.try_start_workers();
            wait_for_job(&s, "long-deferred", "cancelled").await;
            p.shutdown_workers().await.unwrap();
            assert!(
                calls.lock().unwrap().is_empty(),
                "deferred long video must skip disallowed capture IO at {duration_ms}ms"
            );
        } else {
            p.enqueue_auto_fingerprint_for_file(&row).unwrap();
            let id = s
                .latest_probe_job_for_ledger(&key.ledger_id)
                .unwrap()
                .unwrap();
            p.try_start_workers();
            tokio::time::timeout(std::time::Duration::from_secs(4), async {
                while s.get_probe_job(&id).unwrap().unwrap().is_active()
                    && s.probe_job_units(&id).unwrap()[0].stage
                        != store::ProbeDispatchStage::Analysis
                {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            p.shutdown_workers().await.unwrap();
            let u = s.probe_job_units(&id).unwrap().remove(0);
            assert_ne!(
                u.status,
                "cancelled",
                "duration={duration_ms} {:?} starts={:?}",
                u.error,
                calls.lock().unwrap()
            );
            assert_eq!(u.stage, store::ProbeDispatchStage::Analysis);
        }
    });
}

#[path = "intro_retry_review.rs"]
pub(super) mod intro_retry_review;
