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
