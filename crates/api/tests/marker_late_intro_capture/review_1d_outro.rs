use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_1d_missing_outro() {
    let (s, engine, intro, due) =
        setup_full_window_failure("first_io", &[("seed-intro", "intro", 0, 180_000, 0)]).await;
    s.set_time_ms(due + 1_000);
    let n = s.dispatch_due();
    wait_ledgers_idle(&s, &intro.key).await;
    s.set_time_ms(due + 610_000);
    let again = s.dispatch_due();
    wait_ledgers_idle(&s, &intro.key).await;
    let reqs = engine.requests.lock().unwrap().clone();
    let tail = store::ProbeStageKey {
        stage: store::ProbeStage::Outro,
        ..intro.key.clone()
    };
    let head = s.store.get_probe_stage(&intro.key).unwrap();
    let outro = s.store.get_probe_stage(&tail).unwrap();
    s.manager.shutdown_workers().await.unwrap();
    assert_eq!((n, again), (1, 0), "{reqs:?} head={head:?} tail={outro:?}");
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        (reqs[0].1.start_ms, reqs[0].1.end_ms),
        (2_220_000, 2_400_000)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_1d_adaptive_outro() {
    let (mut s, engine) = scenario(1, 330_000, 410_000, None).await;
    s.store
        .delete_fingerprint_cache(&s.ledgers[0].file.file_id.to_string())
        .unwrap();
    seed_full_window_sample(&s.store, &s.ledgers[0], 0, "seed-intro", "intro", 0, 180000);
    *engine.fault.lock().unwrap() = Some("first_io");
    let _ = run(&s).await;
    let due = s.clock.now_ms() + 61000;
    let stage = s
        .store
        .claim_due_probe_stages(due - 1000, 1, 20)
        .unwrap()
        .remove(0);
    assert_eq!(stage.key.stage, store::ProbeStage::Intro);
    reopen_with_late(&mut s, &engine).await;
    *engine.fault.lock().unwrap() = None;
    engine.requests.lock().unwrap().clear();
    s.set_time_ms(due);
    let n = s.dispatch_due();
    wait_ledgers_idle(&s, &stage.key).await;
    let head = s.store.get_probe_stage(&stage.key).unwrap();
    let reqs = engine.requests.lock().unwrap().clone();
    s.manager.shutdown_workers().await.unwrap();
    assert_eq!(n, 1, "{head:?}");
    // The covered intro stage is retired during handoff and may be recorded as Succeeded
    // once the handed-off adaptive search completes without re-reading window 0..180s.
    assert!(
        head.as_ref().is_none_or(|st| {
            st.status == store::ProbeStageStatus::Succeeded
                && st.failure_count == 0
                && st.retry_target.is_none()
        }),
        "covered intro stage must retire or succeed cleanly: {head:?}"
    );
    assert!(
        !reqs
            .iter()
            .any(|(_, w)| w.start_ms == 0 && w.end_ms == 180_000),
        "adaptive covered intro must not re-read covered first window: {reqs:?}"
    );
    let windows: Vec<_> = reqs.iter().map(|(_, w)| (w.start_ms, w.end_ms)).collect();
    assert_eq!(windows, [(2_220_000, 2_400_000)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_1d_covered_rollback() {
    let (s, engine, intro, due) =
        setup_full_window_failure("first_io", &[("seed-intro", "intro", 0, 180_000, 0)]).await;
    let db = rusqlite::Connection::open(s.store.data_dir().join("library.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_covered_handoff BEFORE INSERT ON probe_job_units
         BEGIN SELECT RAISE(ABORT, 'inject_unit_fail'); END;",
    )
    .unwrap();
    s.set_time_ms(due + 1_000);
    let blocked = s.dispatch_due();
    let preserved = s.store.get_probe_stage(&intro.key).unwrap();
    assert!(
        preserved
            .as_ref()
            .is_some_and(|st| st.dispatch_claim_token.is_none()),
        "rollback must preserve original stage without dangling claim: {preserved:?}"
    );
    db.execute_batch("DROP TRIGGER fail_covered_handoff;")
        .unwrap();
    drop(db);
    let recovered = s.dispatch_due();
    wait_ledgers_idle(&s, &intro.key).await;
    s.set_time_ms(due + 610_000);
    let repeated = s.dispatch_due();
    wait_ledgers_idle(&s, &intro.key).await;
    let reqs = engine.requests.lock().unwrap().clone();
    s.manager.shutdown_workers().await.unwrap();
    assert_eq!((blocked, recovered, repeated), (0, 1, 0), "{reqs:?}");
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    assert_eq!(
        (reqs[0].1.start_ms, reqs[0].1.end_ms),
        (2_220_000, 2_400_000)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_b0_full_cache() {
    let (mut s, engine) = scenario(1, 330_000, 410_000, None).await;
    s.missing_outro(1);
    *engine.fault.lock().unwrap() = Some("first_io");
    let _ = run(&s).await;
    let due = s.clock.now_ms() + 61000;
    let stage = s
        .store
        .claim_due_probe_stages(due - 1000, 1, 20)
        .unwrap()
        .remove(0);
    assert_eq!(stage.key.stage, store::ProbeStage::Intro);
    reopen_with_late(&mut s, &engine).await;
    *engine.fault.lock().unwrap() = None;
    engine.requests.lock().unwrap().clear();
    s.set_time_ms(due);
    let n = s.dispatch_due();
    wait_ledgers_idle(&s, &stage.key).await;
    let head = s.store.get_probe_stage(&stage.key).unwrap();
    let reqs = engine.requests.lock().unwrap().clone();
    s.manager.shutdown_workers().await.unwrap();
    assert_eq!(n, 1, "{head:?}");
    // The covered intro stage is retired during handoff and may be recorded as Succeeded
    // once the handed-off adaptive search completes without re-reading window 0..180s.
    assert!(
        head.as_ref().is_none_or(|st| {
            st.status == store::ProbeStageStatus::Succeeded
                && st.failure_count == 0
                && st.retry_target.is_none()
        }),
        "covered intro stage must retire or succeed cleanly: {head:?}"
    );
    assert!(
        !reqs
            .iter()
            .any(|(_, w)| w.start_ms == 0 && w.end_ms == 180_000),
        "adaptive covered intro must not re-read covered first window: {reqs:?}"
    );
    let windows: Vec<_> = reqs.iter().map(|(_, w)| (w.start_ms, w.end_ms)).collect();
    assert_eq!(windows, [(2_220_000, 2_400_000)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_b0_duration() {
    let (mut s, engine) = scenario(3, -1, 0, Some(2_400_000)).await;
    for row in &s.ledgers {
        s.store
            .delete_fingerprint_cache(&row.file.file_id.to_string())
            .unwrap();
    }
    *engine.fault.lock().unwrap() = Some("third_io");
    let job = run(&s).await;
    let original = engine.requests.lock().unwrap().clone();
    for row in &s.ledgers {
        for (start, end) in [(0, 180_000), (120_000, 420_000), (300_000, 600_000)] {
            assert!(
                original
                    .iter()
                    .any(|(p, w)| std::path::Path::new(p) == row.file.path
                        && w.start_ms == start
                        && w.end_ms == end),
                "{original:?}"
            );
        }
    }
    let due = s.clock.now_ms() + 60_000;
    let failed = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
    let intro = failed
        .iter()
        .find(|st| st.key.stage == store::ProbeStage::Intro)
        .unwrap_or_else(|| panic!("no intro failure: {failed:?} job={}", job.status));
    let key = intro.key.clone();
    assert_eq!(intro.failure_count, 1);

    for row in &s.ledgers {
        let id = row.file.file_id.to_string();
        let tracks = s.store.get_file_meta(&id).unwrap().unwrap();
        s.store
            .put_file_meta_versioned(
                &id,
                &tracks,
                Some(&row.file.version.source_version),
                Some(270_000),
            )
            .unwrap();
    }
    *engine.fault.lock().unwrap() = None;
    engine.requests.lock().unwrap().clear();
    reopen_with_late(&mut s, &engine).await;
    s.set_time_ms(due + 1_000);
    let n = s.dispatch_due();

    wait_ledgers_idle(&s, &key).await;
    let requests = engine.requests.lock().unwrap().clone();
    s.manager.shutdown_workers().await.unwrap();
    assert!(
        n > 0
            && requests
                .iter()
                .any(|(_, w)| w.start_ms == 90_000 && w.end_ms == 270_000),
        "{n} {requests:?}"
    );
    for row in &s.ledgers {
        let own: Vec<_> = requests
            .iter()
            .filter(|(p, _)| std::path::Path::new(p) == row.file.path)
            .map(|(_, w)| (w.start_ms, w.end_ms))
            .collect();
        assert_eq!(own, [(90_000, 270_000)], "file={}", row.file.path.display());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_b0_exhausted() {
    let (s, engine, intro, due) = setup_full_window_failure("first_io", &[]).await;
    *engine.fault.lock().unwrap() = Some("first_io");
    s.set_time_ms(due + 1000);
    for _ in 0..4 {
        assert_eq!(s.dispatch_due(), 1);
        wait_ledgers_idle(&s, &intro.key).await;
        let status = s.store.get_probe_stage(&intro.key).unwrap().unwrap();
        if let Some(next) = status.next_retry_at_ms {
            s.set_time_ms(next + 1000);
        }
    }
    let head = s.store.get_probe_stage(&intro.key).unwrap().unwrap();
    assert_eq!(head.failure_count, 5);
    assert_eq!(head.next_retry_at_ms, None);
    s.set_time_ms(due + 86400000);
    let _ = s.dispatch_due();
    wait_ledgers_idle(&s, &intro.key).await;
    let reads = engine.requests.lock().unwrap().clone();
    s.manager.shutdown_workers().await.unwrap();
    assert_eq!(
        reads.iter().filter(|(_, w)| w.start_ms == 0).count(),
        4,
        "{reads:?}"
    );
    assert_eq!(
        reads
            .iter()
            .filter(|(_, w)| w.start_ms == 2_220_000 && w.end_ms == 2_400_000)
            .count(),
        1,
        "{reads:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_f462_corrected_outro_window() {
    let (mut s, engine) = scenario(1, -1, 0, None).await;
    *engine.fault.lock().unwrap() = Some("outro_io");
    let job = run(&s).await;
    let due = s.clock.now_ms() + 60_000;
    let failures = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
    let tail = failures
        .iter()
        .find(|x| x.key.stage == store::ProbeStage::Outro)
        .unwrap_or_else(|| panic!("initial job={job:?} stages={failures:?}"));
    let target = tail.retry_target.as_ref().unwrap();
    assert_eq!(
        (target.window_start_ms, target.window_end_ms),
        (2_220_000, 2_400_000)
    );
    assert_eq!(target.sampling_mode, "adaptive");
    let row = &s.ledgers[0];
    let id = row.file.file_id.to_string();
    let tracks = s.store.get_file_meta(&id).unwrap().unwrap();
    s.store
        .put_file_meta_versioned(
            &id,
            &tracks,
            Some(&row.file.version.source_version),
            Some(2_500_000),
        )
        .unwrap();
    *engine.fault.lock().unwrap() = None;
    engine.requests.lock().unwrap().clear();
    reopen_with_late(&mut s, &engine).await;
    s.set_time_ms(due + 1_000);
    let n = s.dispatch_due();
    wait_ledgers_idle(&s, &tail.key).await;
    let windows: Vec<_> = engine
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|(_, w)| (w.start_ms, w.end_ms))
        .collect();
    let stage = s.store.get_probe_stage(&tail.key).unwrap();
    s.manager.shutdown_workers().await.unwrap();
    assert_eq!(
        (n, windows),
        (1, vec![(2_320_000, 2_500_000)]),
        "phase={} stage={stage:?}",
        target.phase
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn corrected_tail_existing_capture_avoids_io() {
    let (mut s, engine) = scenario(1, -1, 0, None).await;
    *engine.fault.lock().unwrap() = Some("outro_io");
    let _job = run(&s).await;
    let due = s.clock.now_ms() + 60_000;
    let failures = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
    let tail = failures
        .iter()
        .find(|x| x.key.stage == store::ProbeStage::Outro)
        .unwrap();
    let row = &s.ledgers[0];
    let id = row.file.file_id.to_string();
    let tracks = s.store.get_file_meta(&id).unwrap().unwrap();
    s.store
        .put_file_meta_versioned(
            &id,
            &tracks,
            Some(&row.file.version.source_version),
            Some(2_500_000),
        )
        .unwrap();
    seed_full_window_sample(
        &s.store,
        row,
        0,
        "seed-tail-new",
        "outro",
        2_320_000,
        2_500_000,
    );
    *engine.fault.lock().unwrap() = None;
    engine.requests.lock().unwrap().clear();
    reopen_with_late(&mut s, &engine).await;
    s.set_time_ms(due + 1_000);
    let n = s.dispatch_due();
    wait_ledgers_idle(&s, &tail.key).await;
    let reads = engine.requests.lock().unwrap().clone();
    let stage = s.store.get_probe_stage(&tail.key).unwrap();
    s.manager.shutdown_workers().await.unwrap();
    assert_eq!(
        n, 0,
        "already cached new tail should retire without remote dispatch: {stage:?}"
    );
    assert!(
        reads.is_empty(),
        "expected zero remote reads for cached new tail: {reads:?}"
    );
    assert!(
        stage
            .as_ref()
            .is_none_or(|st| st.status == store::ProbeStageStatus::Succeeded),
        "expected retired/succeeded stage: {stage:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tail_reconcile_reopen_is_idempotent() {
    let (mut s, engine) = scenario(1, -1, 0, None).await;
    *engine.fault.lock().unwrap() = Some("outro_io");
    let _job = run(&s).await;
    let due = s.clock.now_ms() + 60_000;
    let failures = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
    let tail = failures
        .iter()
        .find(|x| x.key.stage == store::ProbeStage::Outro)
        .unwrap();
    let row = &s.ledgers[0];
    let id = row.file.file_id.to_string();
    let tracks = s.store.get_file_meta(&id).unwrap().unwrap();
    s.store
        .put_file_meta_versioned(
            &id,
            &tracks,
            Some(&row.file.version.source_version),
            Some(2_500_000),
        )
        .unwrap();
    *engine.fault.lock().unwrap() = None;
    engine.requests.lock().unwrap().clear();
    reopen_with_late(&mut s, &engine).await;
    s.set_time_ms(due + 1_000);
    let n1 = s.dispatch_due();
    wait_ledgers_idle(&s, &tail.key).await;
    let reads1: Vec<_> = engine
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|(_, w)| (w.start_ms, w.end_ms))
        .collect();
    engine.requests.lock().unwrap().clear();
    reopen_with_late(&mut s, &engine).await;
    s.set_time_ms(due + 600_000);
    let n2 = s.dispatch_due();
    wait_ledgers_idle(&s, &tail.key).await;
    let reads2 = engine.requests.lock().unwrap().clone();
    s.manager.shutdown_workers().await.unwrap();
    assert_eq!((n1, reads1), (1, vec![(2_320_000, 2_500_000)]));
    assert_eq!(
        (n2, reads2.len()),
        (0, 0),
        "second reopen must not re-read tail: {reads2:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn corrected_tail_budget_or_busy() {
    let (mut s, engine) = scenario(1, -1, 0, None).await;
    *engine.fault.lock().unwrap() = Some("outro_io");
    let _job = run(&s).await;
    let due = s.clock.now_ms() + 60_000;
    let failures = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
    let tail = failures
        .iter()
        .find(|x| x.key.stage == store::ProbeStage::Outro)
        .unwrap();
    let row = &s.ledgers[0];
    let id = row.file.file_id.to_string();
    let tracks = s.store.get_file_meta(&id).unwrap().unwrap();
    s.store
        .put_file_meta_versioned(
            &id,
            &tracks,
            Some(&row.file.version.source_version),
            Some(2_500_000),
        )
        .unwrap();
    // Inject a genuine SQLite abort fault on probe_job_units insert so retry keeps stage intact.
    reopen_with_late(&mut s, &engine).await;
    let raw = rusqlite::Connection::open(s.store.data_dir().join("library.db")).unwrap();
    raw.execute_batch(
        "CREATE TRIGGER fail_tail_busy BEFORE INSERT ON probe_job_units
         BEGIN SELECT RAISE(ABORT, 'inject_busy'); END;",
    )
    .unwrap();
    s.set_time_ms(due + 1_000);
    let n_busy = s.dispatch_due();
    assert_eq!(
        n_busy, 0,
        "busy/abort insert must not dispatch or retire stage"
    );
    let still_failed = s.store.get_probe_stage(&tail.key).unwrap().unwrap();
    assert_eq!(still_failed.status, store::ProbeStageStatus::Failed);
    assert!(
        still_failed.dispatch_claim_token.is_none(),
        "claim token must be released after failed insert: {still_failed:?}"
    );
    raw.execute_batch("DROP TRIGGER fail_tail_busy;").unwrap();
    drop(raw);

    *engine.fault.lock().unwrap() = None;
    engine.requests.lock().unwrap().clear();
    let n = s.dispatch_due();
    wait_ledgers_idle(&s, &tail.key).await;
    let reads: Vec<_> = engine
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|(_, w)| (w.start_ms, w.end_ms))
        .collect();
    s.manager.shutdown_workers().await.unwrap();
    assert_eq!((n, reads), (1, vec![(2_320_000, 2_500_000)]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_df_tail_budget() {
    let mut results = Vec::new();
    for duration in [2_500_000, 2_600_000] {
        let (mut s, engine) = scenario(1, -1, 0, None).await;
        *engine.fault.lock().unwrap() = Some("outro_io");
        let _ = run(&s).await;
        let due = s.clock.now_ms() + 60_000;
        let failures = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
        let tail = failures
            .iter()
            .find(|x| x.key.stage == store::ProbeStage::Outro)
            .unwrap();
        let row = &s.ledgers[0];
        let id = row.file.file_id.to_string();
        let source = row.file.version.source_version.clone();
        let tracks = s.store.get_file_meta(&id).unwrap().unwrap();
        s.store
            .put_file_meta_versioned(&id, &tracks, Some(&source), Some(2_450_000))
            .unwrap();
        engine.requests.lock().unwrap().clear();
        reopen_with_late(&mut s, &engine).await;
        s.set_time_ms(due + 1_000);
        let first_n = s.dispatch_due();
        let st_after = s.store.get_probe_stage(&tail.key).unwrap();
        assert_eq!(
            first_n, 1,
            "expected repeat retry dispatch, stage={st_after:?}"
        );
        wait_ledgers_idle(&s, &tail.key).await;
        let reads: Vec<_> = engine
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|(_, w)| (w.start_ms, w.end_ms))
            .collect();
        assert_eq!(reads, vec![(2_270_000, 2_450_000)]);
        let retry = s.store.get_probe_stage(&tail.key).unwrap().unwrap();
        let due2 = retry.next_retry_at_ms.unwrap();
        s.store
            .put_file_meta_versioned(&id, &tracks, Some(&source), Some(duration))
            .unwrap();
        engine.requests.lock().unwrap().clear();
        reopen_with_late(&mut s, &engine).await;
        s.set_time_ms(due2 + 1_000);
        let n = s.dispatch_due();
        wait_ledgers_idle(&s, &tail.key).await;
        let end = s.store.get_probe_stage(&tail.key).unwrap().unwrap();
        s.manager.shutdown_workers().await.unwrap();
        results.push((
            n,
            engine.requests.lock().unwrap().len(),
            end.error_kind,
            end.next_retry_at_ms,
        ));
    }
    assert_eq!(
        results,
        vec![(0, 0, Some("sampling_limit".into()), None); 2]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_df_covered_duration_race() {
    let (mut s, engine) = scenario(1, -1, 0, None).await;
    *engine.fault.lock().unwrap() = Some("outro_io");
    let _ = run(&s).await;
    let due = s.clock.now_ms() + 60_000;
    let failures = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
    let tail = failures
        .iter()
        .find(|x| x.key.stage == store::ProbeStage::Outro)
        .unwrap();
    let row = &s.ledgers[0];
    let id = row.file.file_id.to_string();
    let source = row.file.version.source_version.clone();
    let tracks = s.store.get_file_meta(&id).unwrap().unwrap();
    // Seed a valid outro sample covering the failed target window so retry enters DueStageDecision::Covered.
    seed_full_window_sample(
        &s.store,
        &s.ledgers[0],
        0,
        "seed-outro",
        "outro",
        2_220_000,
        2_400_000,
    );
    // Reopen first so the test hook attaches to the active manager instance.
    reopen_with_late(&mut s, &engine).await;
    // Inject hook right before finish_covered_due_probe_stage_claim to race duration back to 2500s.
    let race_store = s.store.clone();
    let race_id = id.clone();
    let race_tracks = tracks.clone();
    let race_source = source.clone();
    let fired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fired_c = fired.clone();
    s.manager
        .set_before_retire_covered_hook(Some(std::sync::Arc::new(move |_| {
            if !fired_c.swap(true, std::sync::atomic::Ordering::SeqCst) {
                race_store
                    .put_file_meta_versioned(
                        &race_id,
                        &race_tracks,
                        Some(&race_source),
                        Some(2_500_000),
                    )
                    .unwrap();
            }
        })));
    s.set_time_ms(due + 1_000);
    let n = s.dispatch_due();
    assert!(
        fired.load(std::sync::atomic::Ordering::SeqCst),
        "covered race hook must fire"
    );
    assert_eq!(n, 0, "stale covered retirement must be skipped");
    let kept = s.store.get_probe_stage(&tail.key).unwrap();
    assert!(
        kept.is_some(),
        "failed outro stage must survive concurrent duration change"
    );
    let kept = kept.unwrap();
    assert_eq!(kept.status, store::ProbeStageStatus::Failed);
    assert!(
        kept.dispatch_claim_token.is_none(),
        "claim token must be released on mismatch"
    );

    // Without racing, unchanged duration (2400s) with valid outro sample retires the covered stage cleanly.
    s.manager.set_before_retire_covered_hook(None);
    s.store
        .put_file_meta_versioned(&id, &tracks, Some(&source), Some(2_400_000))
        .unwrap();
    s.set_time_ms(due + 2_000);
    let _ = s.dispatch_due();
    assert!(
        s.store.get_probe_stage(&tail.key).unwrap().is_none(),
        "unchanged covered duration should retire stage"
    );
    s.manager.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tail_budget_repeated_window_counts_once() {
    let (mut s, engine) = scenario(1, -1, 0, None).await;
    s.missing_outro(1);
    *engine.fault.lock().unwrap() = Some("outro_io");
    let _ = run(&s).await;
    let due = s.clock.now_ms() + 60_000;
    let failures = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
    let tail = failures
        .iter()
        .find(|x| x.key.stage == store::ProbeStage::Outro)
        .unwrap();
    let row = &s.ledgers[0];
    let id = row.file.file_id.to_string();
    let source = row.file.version.source_version.clone();
    let tracks = s.store.get_file_meta(&id).unwrap().unwrap();
    // Retry with the exact same duration (2_400_000): repeats the same window [2_220_000, 2_400_000].
    engine.requests.lock().unwrap().clear();
    reopen_with_late(&mut s, &engine).await;
    s.set_time_ms(due + 1_000);
    let first_n = s.dispatch_due();
    let st_after = s.store.get_probe_stage(&tail.key).unwrap();
    assert_eq!(
        first_n, 1,
        "expected repeat retry dispatch, stage={st_after:?}"
    );
    wait_ledgers_idle(&s, &tail.key).await;
    let retry = s.store.get_probe_stage(&tail.key).unwrap().unwrap();
    let due2 = retry.next_retry_at_ms.unwrap();
    // Now move duration to 2_500_000: only 1 distinct window was used so far, so 1 new window is allowed.
    s.store
        .put_file_meta_versioned(&id, &tracks, Some(&source), Some(2_500_000))
        .unwrap();
    *engine.fault.lock().unwrap() = None;
    engine.requests.lock().unwrap().clear();
    reopen_with_late(&mut s, &engine).await;
    s.set_time_ms(due2 + 1_000);
    let n = s.dispatch_due();
    wait_ledgers_idle(&s, &tail.key).await;
    let reads: Vec<_> = engine
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|(_, w)| (w.start_ms, w.end_ms))
        .collect();
    s.manager.shutdown_workers().await.unwrap();
    assert_eq!((n, reads), (1, vec![(2_320_000, 2_500_000)]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_976_silent_video() {
    use api::probe_manager::ProbeManager;
    use std::sync::Arc;
    let (mut s, engine) = scenario(1, -1, 0, None).await;
    s.manager.shutdown_workers().await.unwrap();
    let file = &s.ledgers[0].file;
    let id = file.file_id.to_string();
    let mut tracks = s.store.get_file_meta(&id).unwrap().unwrap();
    tracks.audio.clear();
    s.store
        .put_file_meta_versioned(
            &id,
            &tracks,
            Some(&file.version.source_version),
            Some(2_400_000),
        )
        .unwrap();
    s.store.delete_fingerprint_cache(&id).unwrap();
    s.manager = Arc::new(
        ProbeManager::with_engines(s.store.clone(), engine, Arc::new(marker::ChromaprintEngine))
            .unwrap(),
    );
    s.manager.set_clock(s.clock.clone());
    assert!(s.manager.try_start_workers());
    let job = run(&s).await;
    let now = s.clock.now_ms() + 61_000;
    s.set_time_ms(now);
    let n = s.dispatch_due();
    s.drain().await;
    let again = s.dispatch_due();
    s.drain().await;
    let overdue = s.store.claim_due_probe_stages(now, 1, 20).unwrap();
    s.manager.shutdown_workers().await.unwrap();
    assert!(
        overdue.is_empty(),
        "job={:?} dispatch={n}/{again}, still due={:?}",
        job.status,
        overdue
            .iter()
            .map(|s| (&s.key.stage, s.failure_count, s.next_retry_at_ms, &s.error))
            .collect::<Vec<_>>()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_976_temp_unavailable_audio_defers_due_stage() {
    let (s, engine) = scenario(1, -1, 0, None).await;
    *engine.fault.lock().unwrap() = Some("first_io");
    let _ = run(&s).await;
    let file = &s.ledgers[0].file;
    let id = file.file_id.to_string();
    let mut tracks = s.store.get_file_meta(&id).unwrap().unwrap();
    assert!(!tracks.audio.is_empty());
    tracks.audio[0].capture_source = None;
    s.store
        .put_file_meta_versioned(
            &id,
            &tracks,
            Some(&file.version.source_version),
            Some(2_400_000),
        )
        .unwrap();
    let now = s.clock.now_ms() + 61_000;
    s.set_time_ms(now);
    let dispatched = s.dispatch_due();
    s.drain().await;
    let overdue = s.store.claim_due_probe_stages(now, 1, 20).unwrap();
    let later = s.store.claim_due_probe_stages(now + 60_000, 1, 20).unwrap();
    s.manager.shutdown_workers().await.unwrap();
    assert_eq!(dispatched, 0);
    assert!(
        overdue.is_empty(),
        "temporarily unavailable audio must not stay immediately claimable: {overdue:?}"
    );
    let deferred = later
        .iter()
        .find(|st| st.key.ledger_id == id && st.key.stage == store::ProbeStage::Intro)
        .expect("deferred stage must resurface after backoff window");
    assert_eq!(deferred.status, store::ProbeStageStatus::Failed);
    assert_eq!(deferred.failure_count, 1);
    assert!(deferred.retry_target.is_some());
}

async fn silent_review_scenario(mode: &str) -> support::ProbeScenario {
    use api::probe_manager::ProbeManager;
    use std::sync::Arc;
    let (mut s, engine) = scenario(1, -1, 0, None).await;
    s.manager.shutdown_workers().await.unwrap();
    use api::ScrapeStoreExt;
    let mut cfg = s.store.get_scrape_config().unwrap().setting;
    cfg.fingerprint_sampling_mode = Some(mode.to_string());
    s.store.save_scrape_config(&cfg).unwrap();
    let file = &s.ledgers[0].file;
    let id = file.file_id.to_string();
    let mut tracks = s.store.get_file_meta(&id).unwrap().unwrap();
    tracks.audio.clear();
    s.store
        .put_file_meta_versioned(
            &id,
            &tracks,
            Some(&file.version.source_version),
            Some(2_400_000),
        )
        .unwrap();
    s.store.delete_fingerprint_cache(&id).unwrap();
    s.manager = Arc::new(
        ProbeManager::with_engines(s.store.clone(), engine, Arc::new(marker::ChromaprintEngine))
            .unwrap(),
    );
    s.manager.set_clock(s.clock.clone());
    assert!(s.manager.try_start_workers());
    s
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_5ea_silent_outcome() {
    let mut outcomes = Vec::new();
    for mode in ["adaptive", "full_window"] {
        let s = silent_review_scenario(mode).await;
        let job = run(&s).await;
        s.manager.shutdown_workers().await.unwrap();
        let units = s.store.probe_job_units(&job.id).unwrap();
        eprintln!("{mode}: {units:?}");
        outcomes.push(job.status);
    }
    assert_eq!(outcomes, ["succeeded", "succeeded"]);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_5ea_silent_backfill() {
    use api::probe_manager::AutoFingerprintAdmission;
    let s = silent_review_scenario("adaptive").await;
    s.set_intro_settings(true, true);
    let first = s
        .manager
        .enqueue_auto_fingerprint_for_file(&s.ledgers[0])
        .unwrap();
    s.drain().await;
    let again = s
        .manager
        .enqueue_auto_fingerprint_for_file(&s.ledgers[0])
        .unwrap();
    s.drain().await;
    s.manager.shutdown_workers().await.unwrap();
    assert_eq!(
        (first, again),
        (
            AutoFingerprintAdmission::Covered,
            AutoFingerprintAdmission::Covered
        )
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_5ea_silent_mixed_season_and_recovery() {
    use api::probe_manager::{AutoFingerprintAdmission, ProbeManager};
    use std::sync::Arc;

    // 1. Mixed season: ep1 silent, ep2 & ep3 have audio -> job succeeds, ep1 has no_audio_track & no capture, ep2/ep3 analyzed.
    let (mut s, engine) = scenario(3, 30_000, 110_000, None).await;
    s.manager.shutdown_workers().await.unwrap();
    let ep1 = &s.ledgers[0].file;
    let ep1_id = ep1.file_id.to_string();
    let orig_tracks = s.store.get_file_meta(&ep1_id).unwrap().unwrap();
    let mut silent_tracks = orig_tracks.clone();
    silent_tracks.audio.clear();
    s.store
        .put_file_meta_versioned(
            &ep1_id,
            &silent_tracks,
            Some(&ep1.version.source_version),
            Some(2_400_000),
        )
        .unwrap();
    s.store.delete_fingerprint_cache(&ep1_id).unwrap();
    s.manager = Arc::new(
        ProbeManager::with_engines(s.store.clone(), engine.clone(), engine.clone()).unwrap(),
    );
    s.manager.set_clock(s.clock.clone());
    assert!(s.manager.try_start_workers());
    let job = run(&s).await;
    assert_eq!(job.status, "succeeded");
    let units = s.store.probe_job_units(&job.id).unwrap();
    let u1 = units.iter().find(|u| u.ledger_id == ep1_id).unwrap();
    assert_eq!(u1.status, "succeeded");
    assert_eq!(u1.error.as_deref(), Some("no_audio_track"));
    let ep1_reqs = engine
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|(p, _)| p.ends_with(&ep1.path.to_string_lossy().as_ref()))
        .count();
    assert_eq!(ep1_reqs, 0, "silent ep1 must not issue capture requests");
    for row in &s.ledgers[1..] {
        let ep_id = row.file.file_id.to_string();
        let u = units.iter().find(|u| u.ledger_id == ep_id).unwrap();
        assert_eq!(u.status, "succeeded");
        assert_ne!(u.error.as_deref(), Some("no_audio_track"));
    }

    // 2. Backfill recovery: silent ep1 is Covered, then once audio track is restored it becomes Queued.
    s.set_intro_settings(true, true);
    assert_eq!(
        s.manager
            .enqueue_auto_fingerprint_for_file(&s.ledgers[0])
            .unwrap(),
        AutoFingerprintAdmission::Covered
    );
    s.store
        .put_file_meta_versioned(
            &ep1_id,
            &orig_tracks,
            Some(&ep1.version.source_version),
            Some(2_400_000),
        )
        .unwrap();
    let recovered = s
        .manager
        .enqueue_auto_fingerprint_for_file(&s.ledgers[0])
        .unwrap();
    assert!(s.manager.try_start_workers());
    s.drain().await;
    s.manager.shutdown_workers().await.unwrap();
    assert_eq!(
        recovered,
        AutoFingerprintAdmission::Queued,
        "restoring valid audio tracks must allow auto backfill to re-enqueue"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_fcd_silent_recovery() {
    // Seed the pre-fix interrupted state: unit succeeded with no_audio_track, job still running 1/1.
    let mut s = silent_review_scenario("adaptive").await;
    assert_eq!(
        s.manager
            .enqueue_marker_refresh(s.ledgers.iter().map(unit).collect()),
        1
    );
    let job = s
        .store
        .latest_marker_refresh_for_season(&s.media_id.to_string(), 1)
        .unwrap()
        .unwrap();
    let db = rusqlite::Connection::open(s.store.data_dir().join("library.db")).unwrap();
    db.execute(
        "UPDATE probe_job_units
         SET status = 'succeeded', stage = 'fingerprint', error = 'no_audio_track'
         WHERE job_id = ?1",
        [&job.id],
    )
    .unwrap();
    db.execute(
        "UPDATE probe_jobs
         SET status = 'running', completed = 1, succeeded = 1, failed = 0, partial = 0, finished_at_ms = NULL
         WHERE id = ?1",
        [&job.id],
    )
    .unwrap();
    drop(db);
    s.manager.shutdown_workers().await.unwrap();
    s.reopen().await;
    let after = s.store.get_probe_job(&job.id).unwrap().unwrap();
    assert_eq!(after.status, "succeeded");
    let finished_at = after.finished_at_ms;
    // Double recovery is idempotent.
    let recovered_again = s.store.reconcile_terminal_marker_refresh_jobs(64).unwrap();
    assert!(recovered_again.is_empty());
    let after2 = s.store.get_probe_job(&job.id).unwrap().unwrap();
    assert_eq!(after2.finished_at_ms, finished_at);
    let queued = s
        .manager
        .enqueue_marker_refresh(s.ledgers.iter().map(unit).collect());
    s.manager.shutdown_workers().await.unwrap();
    assert_eq!(queued, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_fcd_silent_atomic_write_failure_and_controls() {
    // 1. Live trigger on probe_jobs status update rolls back unit + job atomically.
    let mut s = silent_review_scenario("adaptive").await;
    let db = rusqlite::Connection::open(s.store.data_dir().join("library.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER block_finish BEFORE UPDATE OF status ON probe_jobs
         WHEN NEW.kind='marker_refresh' AND NEW.status='succeeded'
         BEGIN SELECT RAISE(ABORT,'final write unavailable'); END;",
    )
    .unwrap();
    assert_eq!(
        s.manager
            .enqueue_marker_refresh(s.ledgers.iter().map(unit).collect()),
        1
    );
    let job = s
        .store
        .latest_marker_refresh_for_season(&s.media_id.to_string(), 1)
        .unwrap()
        .unwrap();
    assert!(s.manager.try_start_workers());
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        loop {
            let units = s.store.probe_job_units(&job.id).unwrap();
            if units[0].status == "running" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    // Wait briefly for the worker to attempt finishing against the trigger, then stop workers.
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    s.manager.shutdown_workers().await.unwrap();
    let rolled_back_units = s.store.probe_job_units(&job.id).unwrap();
    let rolled_back_job = s.store.get_probe_job(&job.id).unwrap().unwrap();
    assert_ne!(
        rolled_back_units[0].status, "succeeded",
        "atomic rollback must not persist completed silent unit while job update failed"
    );
    assert_eq!(rolled_back_job.completed, 0);
    db.execute_batch("DROP TRIGGER block_finish").unwrap();
    drop(db);
    s.reopen().await;
    assert!(s.manager.try_start_workers());
    s.drain().await;
    s.manager.shutdown_workers().await.unwrap();
    let after = s.store.get_probe_job(&job.id).unwrap().unwrap();
    assert_eq!(after.status, "succeeded");
    assert_eq!(after.completed, 1);

    // 2. Priority controls: failed+cancelled -> failed; zero units -> cancelled; all cancelled -> cancelled.
    let db = rusqlite::Connection::open(s.store.data_dir().join("library.db")).unwrap();
    let media_s = s.media_id.to_string();
    let lid0 = s.ledgers[0].file.file_id.to_string();
    for jid in ["ctl-zero", "ctl-fail-cancel", "ctl-all-cancel"] {
        db.execute(
            "INSERT INTO probe_jobs(id, kind, media_id, season, scope_key, status, total, completed, succeeded, failed, partial, created_at_ms)
             VALUES (?1, 'marker_refresh', ?2, 1, ?3, 'running', 0, 0, 0, 0, 0, 1000)",
            rusqlite::params![jid, media_s, format!("scope:{jid}")],
        )
        .unwrap();
        if jid == "ctl-fail-cancel" {
            db.execute(
                "INSERT INTO probe_job_units(job_id, file_id, kind, stage, status)
                 VALUES (?1, ?2, 'tv', 'fingerprint', 'failed')",
                rusqlite::params![jid, lid0],
            )
            .unwrap();
            db.execute(
                "INSERT INTO probe_job_units(job_id, file_id, kind, stage, status)
                 VALUES (?1, 'other-cancelled', 'tv', 'fingerprint', 'cancelled')",
                rusqlite::params![jid],
            )
            .unwrap();
        } else if jid == "ctl-all-cancel" {
            db.execute(
                "INSERT INTO probe_job_units(job_id, file_id, kind, stage, status)
                 VALUES (?1, ?2, 'tv', 'fingerprint', 'cancelled')",
                rusqlite::params![jid, lid0],
            )
            .unwrap();
        }
    }
    drop(db);
    let _ = s.store.reconcile_terminal_marker_refresh_jobs(64).unwrap();
    assert_eq!(
        s.store.get_probe_job("ctl-zero").unwrap().unwrap().status,
        "cancelled"
    );
    assert_eq!(
        s.store
            .get_probe_job("ctl-fail-cancel")
            .unwrap()
            .unwrap()
            .status,
        "failed"
    );
    assert_eq!(
        s.store
            .get_probe_job("ctl-all-cancel")
            .unwrap()
            .unwrap()
            .status,
        "cancelled"
    );
}
