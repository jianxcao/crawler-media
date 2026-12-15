//! TDD regressions for adaptive fingerprint cost history, persisted planner phases,
//! and same-origin streaming rate calculation.

use super::*;

fn seed_stable_season(
    store: &Store,
    manager: &ProbeManager,
    media: MediaId,
    root: &std::path::Path,
) -> Vec<FileCoverage> {
    let mut rows = Vec::new();
    for episode in 1..=3 {
        let path = root.join(format!("cost-ep-{episode}.mkv"));
        std::fs::write(&path, b"fixture").unwrap();
        let fixture = publish_coverage(store, media, &path, episode);
        let row = store
            .file_coverage_by_id(fixture.file.file_id)
            .unwrap()
            .unwrap();
        manager
            .enqueue_direct_fingerprint(
                durable_lifecycle::unit(row.clone()),
                Some(1_800_000),
                row.file.version.source_version.clone(),
                180,
            )
            .unwrap();
        rows.push(row);
    }
    rows
}

struct ProdAttemptSpec<'a> {
    attempt_id: &'a str,
    job_id: &'a str,
    ledger_id: &'a str,
    window_start_ms: i64,
    window_end_ms: i64,
    phase: &'a str,
    started_at_ms: i64,
    elapsed_ms: u64,
    capture_process_ms: Option<u64>,
    first_pcm_ms: Option<u64>,
    status: &'a str,
}

fn record_prod_attempt(store: &Store, spec: ProdAttemptSpec<'_>) {
    let metrics = marker::CaptureMetrics {
        elapsed_ms: spec.elapsed_ms,
        capture_process_ms: spec.capture_process_ms,
        time_to_first_pcm_ms: spec.first_pcm_ms,
        input_bytes: None,
        measurement_complete: false,
        ..Default::default()
    };
    let running = store::StoredFingerprintAttempt {
        attempt_id: spec.attempt_id.into(),
        job_id: spec.job_id.into(),
        ledger_id: spec.ledger_id.into(),
        kind: "intro".into(),
        window_start_ms: spec.window_start_ms,
        window_end_ms: spec.window_end_ms,
        phase: spec.phase.into(),
        started_at_ms: spec.started_at_ms,
        finished_at_ms: None,
        status: "running".into(),
        error_kind: None,
        metrics_json: "{}".into(),
    };
    store.begin_fingerprint_attempt(&running).unwrap();
    let done = store::StoredFingerprintAttempt {
        finished_at_ms: Some(spec.started_at_ms + spec.elapsed_ms as i64),
        status: spec.status.into(),
        metrics_json: serde_json::to_string(&metrics).unwrap(),
        ..running
    };
    store.complete_fingerprint_attempt(&done, None).unwrap();
}

async fn run_episode4_intro_attempt(
    store: &Store,
    manager: &ProbeManager,
    clock: &api::probe_manager::clock::FakeClock,
    media: MediaId,
    root: &std::path::Path,
) -> store::StoredFingerprintAttempt {
    let path = root.join("cost-ep-4.mkv");
    std::fs::write(&path, b"fixture").unwrap();
    let fixture = publish_coverage(store, media, &path, 4);
    let row4 = store
        .file_coverage_by_id(fixture.file.file_id)
        .unwrap()
        .unwrap();
    let job4 = manager
        .enqueue_direct_fingerprint(
            durable_lifecycle::unit(row4.clone()),
            Some(1_800_000),
            row4.file.version.source_version.clone(),
            180,
        )
        .unwrap();
    durable_lifecycle::drain(store, manager, clock, std::slice::from_ref(&row4)).await;
    store
        .list_fingerprint_attempts_for_job(&job4)
        .unwrap()
        .into_iter()
        .find(|a| a.kind == "intro")
        .expect("episode 4 intro capture attempt")
}

async fn seed_and_run_with_first_pcm(first_pcm_ms: u64) -> marker::SampleWindow {
    let (_tmp, store, mgr, clock, media, root) = durable_lifecycle::setup();
    let seeds = seed_stable_season(&store, &mgr, media, &root);
    durable_lifecycle::drain(&store, &mgr, &clock, &seeds).await;
    assert!(
        !store
            .list_fingerprint_models(&media.to_string(), 1)
            .unwrap()
            .is_empty()
    );
    for (idx, seed) in seeds.iter().enumerate().take(3) {
        record_prod_attempt(
            &store,
            ProdAttemptSpec {
                attempt_id: &format!("prod-{first_pcm_ms}-{idx}"),
                job_id: &format!("hist-{first_pcm_ms}-{idx}"),
                ledger_id: &seed.file.file_id.to_string(),
                window_start_ms: 0,
                window_end_ms: 60_000,
                phase: "full_window",
                started_at_ms: 100_000 + (idx as i64) * 10_000,
                elapsed_ms: 10_000,
                capture_process_ms: Some(10_000),
                first_pcm_ms: Some(first_pcm_ms),
                status: "succeeded",
            },
        );
    }
    let att = run_episode4_intro_attempt(&store, &mgr, &clock, media, &root).await;
    mgr.shutdown_workers().await.unwrap();
    marker::SampleWindow::new(att.window_start_ms, att.window_end_ms)
}

#[tokio::test]
async fn adaptive_scheduler_uses_production_attempt_timings_with_measurement_complete_false() {
    let high_win = seed_and_run_with_first_pcm(9_990).await;
    assert_eq!(
        high_win.duration_ms(),
        180_000,
        "production high-startup history must choose full 180s window, got {high_win:?}"
    );
    let narrow_win = seed_and_run_with_first_pcm(100).await;
    assert!(
        narrow_win.duration_ms() < 150_000,
        "early first PCM control must choose narrow verify window, got {narrow_win:?}"
    );

    // 3/5 fast_verify fallbacks (measurement_complete=false) must disable fast path.
    let (_tmp3, store3, mgr3, clock3, media3, root3) = durable_lifecycle::setup();
    let seeds3 = seed_stable_season(&store3, &mgr3, media3, &root3);
    durable_lifecycle::drain(&store3, &mgr3, &clock3, &seeds3).await;
    for idx in 0..5 {
        let base_ts = 200_000 + (idx as i64) * 20_000;
        let lid = seeds3[idx % 3].file.file_id.to_string();
        let jid = format!("unstable-job-{idx}");
        record_prod_attempt(
            &store3,
            ProdAttemptSpec {
                attempt_id: &format!("fast-{idx}"),
                job_id: &jid,
                ledger_id: &lid,
                window_start_ms: 0,
                window_end_ms: 100_000,
                phase: "fast_verify",
                started_at_ms: base_ts,
                elapsed_ms: 5_000,
                capture_process_ms: Some(5_000),
                first_pcm_ms: Some(100),
                status: "succeeded",
            },
        );
        if idx < 3 {
            record_prod_attempt(
                &store3,
                ProdAttemptSpec {
                    attempt_id: &format!("fb-{idx}"),
                    job_id: &jid,
                    ledger_id: &lid,
                    window_start_ms: 0,
                    window_end_ms: 180_000,
                    phase: "fallback_full_window",
                    started_at_ms: base_ts + 6_000,
                    elapsed_ms: 9_000,
                    capture_process_ms: Some(9_000),
                    first_pcm_ms: Some(100),
                    status: "succeeded",
                },
            );
        }
    }
    let att3 = run_episode4_intro_attempt(&store3, &mgr3, &clock3, media3, &root3).await;
    assert_eq!(att3.window_end_ms - att3.window_start_ms, 180_000);
    mgr3.shutdown_workers().await.unwrap();
}

#[tokio::test]
async fn planner_phase_persists_long_verify_and_triggers_unstable_protection() {
    let (_tmp, store, mgr, clock, media, root) = durable_lifecycle::setup();
    let seeds = seed_stable_season(&store, &mgr, media, &root);
    durable_lifecycle::drain(&store, &mgr, &clock, &seeds).await;
    let seed_atts = store
        .list_season_fingerprint_attempts(media, 1, 50)
        .unwrap();
    assert!(
        seed_atts
            .iter()
            .filter(|a| a.kind == "intro")
            .all(|a| a.phase == "full_window"),
        "initial seed captures must persist phase=full_window, got: {:?}",
        seed_atts.iter().map(|a| &a.phase).collect::<Vec<_>>()
    );
    for idx in 0..5 {
        let base_ts = 300_000 + (idx as i64) * 30_000;
        let lid = seeds[idx % 3].file.file_id.to_string();
        let jid = format!("long-verify-job-{idx}");
        record_prod_attempt(
            &store,
            ProdAttemptSpec {
                attempt_id: &format!("lv-{idx}"),
                job_id: &jid,
                ledger_id: &lid,
                window_start_ms: 230_000,
                window_end_ms: 400_000,
                phase: "fast_verify",
                started_at_ms: base_ts,
                elapsed_ms: 5_000,
                capture_process_ms: Some(5_000),
                first_pcm_ms: Some(100),
                status: "succeeded",
            },
        );
        if idx < 3 {
            record_prod_attempt(
                &store,
                ProdAttemptSpec {
                    attempt_id: &format!("lv-fb-{idx}"),
                    job_id: &jid,
                    ledger_id: &lid,
                    window_start_ms: 0,
                    window_end_ms: 180_000,
                    phase: "fallback_full_window",
                    started_at_ms: base_ts + 6_000,
                    elapsed_ms: 6_000,
                    capture_process_ms: Some(6_000),
                    first_pcm_ms: Some(100),
                    status: "succeeded",
                },
            );
        }
    }
    let att = run_episode4_intro_attempt(&store, &mgr, &clock, media, &root).await;
    assert_eq!(att.phase, "full_window");
    assert_eq!(att.window_end_ms - att.window_start_ms, 180_000);
    mgr.shutdown_workers().await.unwrap();
}

#[tokio::test]
async fn short_full_window_failures_keep_fast_verify_and_cache_hit_adds_no_attempt() {
    let (_tmp, store, mgr, clock, media, root) = durable_lifecycle::setup();
    let seeds = seed_stable_season(&store, &mgr, media, &root);
    durable_lifecycle::drain(&store, &mgr, &clock, &seeds).await;
    for idx in 0..5 {
        record_prod_attempt(
            &store,
            ProdAttemptSpec {
                attempt_id: &format!("sf-{idx}"),
                job_id: &format!("short-full-job-{idx}"),
                ledger_id: &seeds[idx % 3].file.file_id.to_string(),
                window_start_ms: 0,
                window_end_ms: 130_000,
                phase: "full_window",
                started_at_ms: 300_000 + (idx as i64) * 30_000,
                elapsed_ms: 4_000,
                capture_process_ms: Some(4_000),
                first_pcm_ms: Some(100),
                status: if idx < 3 { "failed" } else { "succeeded" },
            },
        );
    }
    let att = run_episode4_intro_attempt(&store, &mgr, &clock, media, &root).await;
    assert_eq!(att.phase, "fast_verify");
    assert!(att.window_end_ms - att.window_start_ms < 150_000);

    // Cache hit on ep4 must not create any new physical capture attempt.
    let ep4_row = store
        .file_coverage_by_id(att.ledger_id.parse().unwrap())
        .unwrap()
        .unwrap();
    let mut reuse_unit = durable_lifecycle::unit(ep4_row.clone());
    reuse_unit.reuse_fingerprint_cache = true;
    let job_cache = mgr
        .enqueue_direct_fingerprint(
            reuse_unit,
            Some(1_800_000),
            ep4_row.file.version.source_version.clone(),
            180,
        )
        .unwrap();
    durable_lifecycle::drain(&store, &mgr, &clock, std::slice::from_ref(&ep4_row)).await;
    assert!(
        store
            .list_fingerprint_attempts_for_job(&job_cache)
            .unwrap()
            .is_empty(),
        "cache hit must not add a new physical capture attempt"
    );
    mgr.shutdown_workers().await.unwrap();
}

struct StopCapture {
    seen_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

impl marker::FingerprintCaptureEngine for StopCapture {
    fn capture_window(
        &self,
        _request: &marker::CaptureRequest,
    ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
        if let Some(tx) = self.seen_tx.lock().take() {
            let _ = tx.send(());
        }
        Err(marker::CaptureFailure {
            kind: marker::CaptureFailureKind::Cancelled,
            message: marker::media_read::READ_WAIT_STOPPED.into(),
            metrics: Default::default(),
        })
    }
}

#[tokio::test]
async fn persisted_pending_phase_survives_process_restart_and_resumes_capture() {
    let (temp, store, mgr, clock, media, root) = durable_lifecycle::setup();
    let seeds = seed_stable_season(&store, &mgr, media, &root);
    durable_lifecycle::drain(&store, &mgr, &clock, &seeds).await;
    mgr.shutdown_workers().await.unwrap();
    drop(mgr);

    let path4 = root.join("restart-ep-4.mkv");
    std::fs::write(&path4, b"fixture").unwrap();
    let fixture4 = publish_coverage(&store, media, &path4, 4);
    let row4 = store
        .file_coverage_by_id(fixture4.file.file_id)
        .unwrap()
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let mgr2 = Arc::new(
        ProbeManager::with_engines(
            store.clone(),
            Arc::new(SharedMatchEngine),
            Arc::new(StopCapture {
                seen_tx: Mutex::new(Some(tx)),
            }),
        )
        .unwrap(),
    );
    mgr2.set_clock(clock.clone());
    let job4 = mgr2
        .enqueue_direct_fingerprint(
            durable_lifecycle::unit(row4.clone()),
            Some(1_800_000),
            row4.file.version.source_version.clone(),
            180,
        )
        .unwrap();
    mgr2.try_start_workers();
    tokio::task::spawn_blocking(move || rx.recv_timeout(std::time::Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("capture must initialize plan before simulated stop");
    mgr2.shutdown_workers().await.unwrap();
    drop(mgr2);
    drop(store);

    // Reopen Store & ProbeManager to simulate process restart with persisted pending_phase.
    let store2 = Arc::new(Store::open(temp.path()).unwrap());
    let plan_json = store2
        .probe_job_units(&job4)
        .unwrap()
        .into_iter()
        .next()
        .and_then(|u| u.sampling_plan_json)
        .expect("persisted sampling plan");
    assert!(
        plan_json.contains("\"pending_phase\":\"fast_verify\""),
        "plan must persist fast_verify pending_phase across restart: {plan_json}"
    );
    let mgr3 = Arc::new(
        ProbeManager::with_engines(
            store2.clone(),
            Arc::new(SharedMatchEngine),
            Arc::new(SharedMatchEngine),
        )
        .unwrap(),
    );
    mgr3.set_clock(clock.clone());
    mgr3.try_start_workers();
    durable_lifecycle::drain(&store2, &mgr3, &clock, std::slice::from_ref(&row4)).await;
    let resumed_intro = store2
        .list_fingerprint_attempts_for_job(&job4)
        .unwrap()
        .into_iter()
        .rfind(|a| a.kind == "intro" && a.status == "succeeded")
        .expect("resumed intro attempt");
    assert_eq!(resumed_intro.phase, "fast_verify");
    mgr3.shutdown_workers().await.unwrap();
}

struct RecordingCapture {
    windows: Arc<Mutex<Vec<marker::SampleWindow>>>,
}

impl marker::FingerprintCaptureEngine for RecordingCapture {
    fn capture_window(
        &self,
        request: &marker::CaptureRequest,
    ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
        self.windows.lock().push(request.window.clone());
        SharedMatchEngine.capture_window(request)
    }
}

#[tokio::test]
async fn cold_start_window_matches_effective_sampling_mode_and_duration_setting() {
    for (mode, expected_window_ms) in [(None, 180_000_i64), (Some("full_window"), 90_000_i64)] {
        let (_tmp, store, mgr_unused, clock, media, root) = durable_lifecycle::setup();
        mgr_unused.shutdown_workers().await.unwrap();
        let raw = serde_json::json!({
            "fingerprint_sampling_mode": mode,
            "fingerprint_duration_secs": 90,
        });
        store.save_raw_scrape_settings(&raw.to_string()).unwrap();

        let windows = Arc::new(Mutex::new(Vec::new()));
        let mgr = Arc::new(
            ProbeManager::with_engines(
                store.clone(),
                Arc::new(SharedMatchEngine),
                Arc::new(RecordingCapture {
                    windows: windows.clone(),
                }),
            )
            .unwrap(),
        );
        mgr.set_clock(clock.clone());
        mgr.try_start_workers();

        let path = root.join(format!("cold-start-{}.mkv", mode.unwrap_or("default")));
        std::fs::write(&path, b"fixture").unwrap();
        let fixture = publish_coverage(&store, media, &path, 1);
        let row = store
            .file_coverage_by_id(fixture.file.file_id)
            .unwrap()
            .unwrap();
        let _job = mgr
            .enqueue_direct_fingerprint(
                durable_lifecycle::unit(row.clone()),
                Some(1_800_000),
                row.file.version.source_version.clone(),
                90,
            )
            .unwrap();
        durable_lifecycle::drain(&store, &mgr, &clock, std::slice::from_ref(&row)).await;
        let captured = windows.lock().clone();
        let intro = captured
            .iter()
            .find(|w| w.start_ms == 0)
            .expect("cold start intro capture window");
        assert_eq!(
            intro.duration_ms(),
            expected_window_ms,
            "mode={mode:?} must capture {expected_window_ms}ms intro window (captured={captured:?})"
        );
        mgr.shutdown_workers().await.unwrap();
    }
}
