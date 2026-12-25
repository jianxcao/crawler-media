use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_5ee_outro_after_budget() {
    let (mut s, engine, key, due) = setup_failed_second_window("first_io").await;
    let row = s
        .ledgers
        .iter()
        .find(|r| r.file.file_id.to_string() == key.ledger_id)
        .unwrap()
        .clone();
    reopen_with_late(&mut s, &engine).await;

    // While a due retry_target exists (1 attempt < 4), ordinary auto & Detail defer to dispatcher.
    s.set_time_ms(due + 1_000);
    assert_eq!(
        s.manager.enqueue_auto_fingerprint_for_file(&row).unwrap(),
        AutoFingerprintAdmission::Deferred
    );
    assert!(matches!(
        s.manager
            .request_probe(&row, ProbeRequestOrigin::Detail)
            .unwrap(),
        ProbeRequestResult::Waiting { .. }
    ));

    // Advance through the remaining 3 retry attempts (total = 4).
    let mut jobs = vec![
        s.store
            .latest_probe_job_for_ledger(&key.ledger_id)
            .unwrap()
            .unwrap(),
    ];
    for round in 1..=3 {
        let stage = s.store.get_probe_stage(&key).unwrap().unwrap();
        assert_eq!(stage.failure_count, round);
        s.set_time_ms(stage.next_retry_at_ms.unwrap() + 1_000);
        assert!(s.dispatch_due() > 0);
        let id = s
            .store
            .latest_probe_job_for_ledger(&key.ledger_id)
            .unwrap()
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while s.store.get_probe_job(&id).unwrap().unwrap().is_active() {
                s.clock.set(s.clock.now_ms() + 2_000);
                s.manager.wake_dispatch();
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        if !jobs.contains(&id) {
            jobs.push(id);
        }
    }

    // After attempt 4, Detail may run Outro (still missing) but Intro must never exceed 4 attempts.
    let stage = s.store.get_probe_stage(&key).unwrap().unwrap();
    assert_eq!(stage.failure_count, 4);
    s.set_time_ms(stage.next_retry_at_ms.unwrap() + 1_000);
    let detail_res = s
        .manager
        .request_probe(&row, ProbeRequestOrigin::Detail)
        .unwrap();
    if let ProbeRequestResult::Queued { job_id } = &detail_res {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while s.store.get_probe_job(job_id).unwrap().unwrap().is_active() {
                s.clock.set(s.clock.now_ms() + 2_000);
                s.manager.wake_dispatch();
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        if !jobs.contains(job_id) {
            jobs.push(job_id.clone());
        }
    }
    let intro_attempts = jobs
        .iter()
        .map(|id| {
            s.store
                .list_fingerprint_attempts_for_job(id)
                .unwrap()
                .into_iter()
                .filter(|a| a.ledger_id == key.ledger_id && a.kind == "intro")
                .count()
        })
        .sum::<usize>();
    assert!(
        intro_attempts <= 4,
        "expected <= 4 intro attempts after Detail, got {intro_attempts} (detail={detail_res:?}, jobs={jobs:?})"
    );

    let auto = s.manager.enqueue_auto_fingerprint_for_file(&row).unwrap();
    let requests = engine.requests.lock().unwrap().clone();
    s.manager.shutdown_workers().await.unwrap();
    assert_eq!(intro_attempts, 4);
    let p = row.file.path.to_string_lossy();
    assert!(
        requests
            .iter()
            .any(|(path, w)| path == &p && w.end_ms == 2_400_000)
            || auto == AutoFingerprintAdmission::Queued,
        "missing Outro, detail={detail_res:?}, auto={auto:?}, requests={requests:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_5ee_growing_duration() {
    use api::probe_manager::clock::ProbeClock;
    let (mut s, engine) = scenario(3, 330_000, 410_000, Some(190_000)).await;
    for row in &s.ledgers {
        s.store
            .delete_fingerprint_cache(&row.file.file_id.to_string())
            .unwrap();
    }
    *engine.fault.lock().unwrap() = Some("first_io");
    let job = run(&s).await;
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
                Some(1_800_000),
            )
            .unwrap();
    }
    *engine.fault.lock().unwrap() = None;
    engine.requests.lock().unwrap().clear();
    reopen_with_late(&mut s, &engine).await;
    s.set_time_ms(due + 1000);
    let n = s.dispatch_due();
    assert!(n > 0);
    let wait_res = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let all_done = s.ledgers.iter().all(|row| {
                let id = row.file.file_id.to_string();
                match s.store.latest_probe_job_for_ledger(&id).unwrap() {
                    Some(job) => !s.store.get_probe_job(&job).unwrap().unwrap().is_active(),
                    None => true,
                }
            });
            if all_done {
                break;
            }
            s.clock.set(s.clock.now_ms() + 2_000);
            s.manager.wake_dispatch();
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    if wait_res.is_err() {
        let jid = s
            .store
            .latest_probe_job_for_ledger(&key.ledger_id)
            .unwrap()
            .unwrap();
        let job = s.store.get_probe_job(&jid).unwrap();
        let units = s.store.probe_job_units(&jid).unwrap();
        let stage = s.store.get_probe_stage(&key).unwrap();
        panic!("timeout waiting for job: job={job:?} units={units:?} stage={stage:?}");
    }
    let requests = engine.requests.lock().unwrap().clone();
    assert!(
        requests.iter().all(|(_, w)| w.end_ms <= 1_800_000),
        "reconciled plan must not request windows past corrected 1800s duration: {requests:?}"
    );
    for row in &s.ledgers {
        let p = row.file.path.to_string_lossy();
        assert!(
            requests
                .iter()
                .any(|(req_p, w)| req_p == &p && w.start_ms == 1_620_000 && w.end_ms == 1_800_000),
            "missing corrected outro for {p}: {requests:?}"
        );
    }
    let stage = s.store.get_probe_stage(&key).unwrap();
    s.set_time_ms(due + 700_000);
    let queued = s.dispatch_due();
    s.manager.shutdown_workers().await.unwrap();
    assert_eq!(
        queued,
        0,
        "stale plan dispatched again, failure count={:?}",
        stage.map(|st| st.failure_count)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_5ee_manual_refresh() {
    let (mut s, engine) = scenario(3, 330_000, 410_000, None).await;
    for row in &s.ledgers {
        s.store
            .delete_fingerprint_cache(&row.file.file_id.to_string())
            .unwrap();
    }
    *engine.fault.lock().unwrap() = Some("second_io");
    let job = run(&s).await;
    *engine.fault.lock().unwrap() = None;
    reopen_with_late(&mut s, &engine).await;
    let next = run(&s).await;
    assert_ne!(job.id, next.id);
    for row in &s.ledgers {
        let marker = s
            .store
            .get_file_marker(row.file.file_id, row.units[0])
            .unwrap();
        assert_eq!(
            marker.and_then(|m| m.intro_start_ms),
            Some(330_000),
            "status={}",
            next.status
        );
    }
}

struct CorrectedTracks {
    duration: i64,
}
impl api::probe_manager::TracksProbe for CorrectedTracks {
    fn probe(
        &self,
        _: &std::path::Path,
        _: &library::WorkControl,
    ) -> Result<(library::Tracks, Option<i64>), library::LibraryError> {
        Ok((
            library::Tracks {
                video: Some(library::VideoTrack {
                    codec: Some("h264".into()),
                    width: Some(1920),
                    height: Some(1080),
                    ..Default::default()
                }),
                audio: vec![library::AudioTrack {
                    stream_index: Some(0),
                    is_default: true,
                    capture_source: Some(crate::support::fixture_source()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            (self.duration > 0).then_some(self.duration),
        ))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_5ee_late_metadata() {
    use api::probe_manager::clock::ProbeClock;
    let (mut s, engine) = scenario(3, 330_000, 410_000, None).await;
    for row in &s.ledgers {
        s.store
            .delete_fingerprint_cache(&row.file.file_id.to_string())
            .unwrap();
    }
    *engine.fault.lock().unwrap() = Some("second_io");
    let job = run(&s).await;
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
            .put_file_meta_versioned(&id, &tracks, Some(&row.file.version.source_version), None)
            .unwrap();
    }
    *engine.fault.lock().unwrap() = None;
    engine.requests.lock().unwrap().clear();
    s.manager.shutdown_workers().await.unwrap();
    s.manager = Arc::new(
        ProbeManager::with_engines(s.store.clone(), engine.clone(), engine.clone())
            .unwrap()
            .with_tracks_probe(Arc::new(CorrectedTracks { duration: 350_000 })),
    );
    s.manager.set_clock(s.clock.clone());
    assert!(s.manager.try_start_workers());
    s.set_time_ms(due + 1000);
    let n = s.dispatch_due();
    assert!(n > 0);
    let wait_res = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let all_done = s.ledgers.iter().all(|row| {
                let id = row.file.file_id.to_string();
                match s.store.latest_probe_job_for_ledger(&id).unwrap() {
                    Some(job) => !s.store.get_probe_job(&job).unwrap().unwrap().is_active(),
                    None => true,
                }
            });
            if all_done {
                break;
            }
            s.clock.set(s.clock.now_ms() + 2_000);
            s.manager.wake_dispatch();
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    if wait_res.is_err() {
        let jid = s
            .store
            .latest_probe_job_for_ledger(&key.ledger_id)
            .unwrap()
            .unwrap();
        let job = s.store.get_probe_job(&jid).unwrap();
        let units = s.store.probe_job_units(&jid).unwrap();
        let stage = s.store.get_probe_stage(&key).unwrap();
        panic!("timeout waiting for job: job={job:?} units={units:?} stage={stage:?}");
    }
    let requests = engine.requests.lock().unwrap().clone();
    assert!(
        requests.iter().all(|(_, w)| w.end_ms <= 350_000),
        "reconciled plan must not request windows past corrected 350s duration: {requests:?}"
    );
    assert!(
        requests
            .iter()
            .any(|(_, w)| w.start_ms == 120_000 && w.end_ms == 350_000),
        "expected reconciled 120..350s capture: {requests:?}"
    );
    let stage = s.store.get_probe_stage(&key).unwrap();
    assert_eq!(
        stage.as_ref().map(|st| st.status),
        Some(store::ProbeStageStatus::Succeeded),
        "shortened window must succeed cleanly: {stage:?}"
    );
    assert!(
        stage.as_ref().and_then(|st| st.next_retry_at_ms).is_none(),
        "shortened window must clear next_retry_at_ms: {stage:?}"
    );
    s.set_time_ms(due + 700_000);
    let queued = s.dispatch_due();
    s.manager.shutdown_workers().await.unwrap();
    assert_eq!(
        queued,
        0,
        "stale plan dispatched again, failure count={:?}",
        stage.map(|st| st.failure_count)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_5ee_clip_cache() {
    use api::probe_manager::clock::ProbeClock;
    let (mut s, engine) = scenario(3, 330_000, 410_000, None).await;
    for row in &s.ledgers {
        s.store
            .delete_fingerprint_cache(&row.file.file_id.to_string())
            .unwrap();
    }
    *engine.fault.lock().unwrap() = Some("second_io");
    let job = run(&s).await;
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
                Some(150_000),
            )
            .unwrap();
    }
    *engine.fault.lock().unwrap() = None;
    engine.requests.lock().unwrap().clear();
    reopen_with_late(&mut s, &engine).await;
    s.set_time_ms(due + 1000);
    let n = s.dispatch_due();
    assert!(n > 0);
    let wait_res = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let all_done = s.ledgers.iter().all(|row| {
                let id = row.file.file_id.to_string();
                match s.store.latest_probe_job_for_ledger(&id).unwrap() {
                    Some(job) => !s.store.get_probe_job(&job).unwrap().unwrap().is_active(),
                    None => true,
                }
            });
            if all_done {
                break;
            }
            s.clock.set(s.clock.now_ms() + 2_000);
            s.manager.wake_dispatch();
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    if wait_res.is_err() {
        let jid = s
            .store
            .latest_probe_job_for_ledger(&key.ledger_id)
            .unwrap()
            .unwrap();
        let job = s.store.get_probe_job(&jid).unwrap();
        let units = s.store.probe_job_units(&jid).unwrap();
        let stage = s.store.get_probe_stage(&key).unwrap();
        panic!("timeout waiting for job: job={job:?} units={units:?} stage={stage:?}");
    }
    for row in &s.ledgers {
        let id = s
            .store
            .latest_probe_job_for_ledger(&row.file.file_id.to_string())
            .unwrap()
            .unwrap();
        let job = s.store.get_probe_job(&id).unwrap().unwrap();
        let units = s.store.probe_job_units(&id).unwrap();
        assert_ne!(
            job.status, "failed",
            "status={}, units={units:?}",
            job.status
        );
    }
    s.manager.shutdown_workers().await.unwrap();
}

#[path = "review_697.rs"]
mod review_697;

async fn wait_job_idle(s: &support::ProbeScenario, job_id: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while s.store.get_probe_job(job_id).unwrap().unwrap().is_active() {
            s.clock.set(s.clock.now_ms() + 2_000);
            s.manager.wake_dispatch();
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

async fn exhaust_intro_to_four(
    fault: &'static str,
) -> (
    support::ProbeScenario,
    Arc<LateEngine>,
    store::ProbeStageKey,
    domain::FileCoverage,
    Vec<String>,
) {
    let (mut s, engine) = scenario(1, 330_000, 410_000, None).await;
    for row in &s.ledgers {
        s.store
            .delete_fingerprint_cache(&row.file.file_id.to_string())
            .unwrap();
    }
    *engine.fault.lock().unwrap() = Some(fault);
    let job = run(&s).await;
    let due = s.clock.now_ms() + 60_000;
    let failed = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
    let intro = failed
        .iter()
        .find(|st| st.key.stage == store::ProbeStage::Intro)
        .unwrap_or_else(|| panic!("no intro failure: {failed:?} job={}", job.status));
    let key = intro.key.clone();
    let row = s
        .ledgers
        .iter()
        .find(|r| r.file.file_id.to_string() == key.ledger_id)
        .unwrap()
        .clone();
    reopen_with_late(&mut s, &engine).await;
    let mut jobs = vec![
        s.store
            .latest_probe_job_for_ledger(&key.ledger_id)
            .unwrap()
            .unwrap(),
    ];
    // While a due retry_target exists (1 attempt < 4), ordinary auto & Detail defer to dispatcher.
    let first_stage = s.store.get_probe_stage(&key).unwrap().unwrap();
    assert_eq!(first_stage.failure_count, 1);
    s.set_time_ms(first_stage.next_retry_at_ms.unwrap() + 1_000);
    assert_eq!(
        s.manager.enqueue_auto_fingerprint_for_file(&row).unwrap(),
        AutoFingerprintAdmission::Deferred
    );
    assert!(matches!(
        s.manager
            .request_probe(&row, ProbeRequestOrigin::Detail)
            .unwrap(),
        ProbeRequestResult::Waiting { .. }
    ));
    for round in 1..=3 {
        let stage = s.store.get_probe_stage(&key).unwrap().unwrap();
        assert_eq!(stage.failure_count, round);
        s.set_time_ms(stage.next_retry_at_ms.unwrap() + 1_000);
        assert!(s.dispatch_due() > 0);
        let id = s
            .store
            .latest_probe_job_for_ledger(&key.ledger_id)
            .unwrap()
            .unwrap();
        wait_job_idle(&s, &id).await;
        if !jobs.contains(&id) {
            jobs.push(id);
        }
    }
    (s, engine, key, row, jobs)
}

fn count_intro_attempts(s: &support::ProbeScenario, jobs: &[String], ledger_id: &str) -> usize {
    jobs.iter()
        .map(|id| {
            s.store
                .list_fingerprint_attempts_for_job(id)
                .unwrap()
                .into_iter()
                .filter(|a| a.ledger_id == ledger_id && a.kind == "intro")
                .count()
        })
        .sum()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_9cc_dispatch_after_budget() {
    let (s, engine, key, row, mut jobs) = exhaust_intro_to_four("first_io").await;
    let stage = s.store.get_probe_stage(&key).unwrap().unwrap();
    assert_eq!(stage.failure_count, 4);

    s.set_time_ms(stage.next_retry_at_ms.unwrap() + 1_000);
    let n = s.dispatch_due();
    let jid = s
        .store
        .latest_probe_job_for_ledger(&key.ledger_id)
        .unwrap()
        .unwrap();
    if !jobs.contains(&jid) {
        jobs.push(jid.clone());
    }
    wait_job_idle(&s, &jid).await;
    // Repeated tick must not enqueue intro again or duplicate outro.
    let again = s.dispatch_due();
    let intro_attempts = count_intro_attempts(&s, &jobs, &key.ledger_id);
    let requests = engine.requests.lock().unwrap().clone();
    let final_stage = s.store.get_probe_stage(&key).unwrap();
    s.manager.shutdown_workers().await.unwrap();
    assert_eq!(again, 0, "repeated tick must not re-dispatch");
    assert_eq!(intro_attempts, 4, "intro must never exceed 4 attempts");
    assert!(
        requests.iter().any(|(path, w)| {
            path == &row.file.path.to_string_lossy()
                && w.start_ms == 2_220_000
                && w.end_ms == 2_400_000
        }),
        "n={n}, requests={requests:?}, stage={final_stage:?}"
    );
    let outro_reads = requests
        .iter()
        .filter(|(_, w)| w.start_ms == 2_220_000 && w.end_ms == 2_400_000)
        .count();
    assert_eq!(outro_reads, 1, "outro must be queued once: {requests:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_9cc_dispatch_after_budget_controls() {
    // 1. Sibling Outro already in backoff: exhausted Intro fails in place without keeping lease.
    {
        let (s, engine, key, _row, jobs) = exhaust_intro_to_four("first_io").await;
        let stage = s.store.get_probe_stage(&key).unwrap().unwrap();
        let now = stage.next_retry_at_ms.unwrap() + 1_000;
        let outro_key = store::ProbeStageKey {
            ledger_id: key.ledger_id.clone(),
            context_key: key.context_key.clone(),
            stage: store::ProbeStage::Outro,
        };
        s.store
            .library_write(|db| {
                db.claim_probe_stage(&outro_key, "prev-outro", now)?;
                db.finish_probe_stage(
                    &outro_key,
                    "prev-outro",
                    &store::ProbeStageCompletion::Failed {
                        error_kind: "network".into(),
                        error: "temp".into(),
                    },
                    now,
                )?;
                Ok(())
            })
            .unwrap();
        let outro_before = s.store.get_probe_stage(&outro_key).unwrap().unwrap();
        assert!(outro_before.next_retry_at_ms.unwrap() > now);
        s.set_time_ms(now);
        assert_eq!(s.dispatch_due(), 0);
        let intro_after = s.store.get_probe_stage(&key).unwrap().unwrap();
        assert_eq!(intro_after.failure_count, 5);
        assert!(intro_after.dispatch_claim_token.is_none());
        assert!(intro_after.next_retry_at_ms.is_none());
        assert!(intro_after.retry_target.is_none());
        let db = rusqlite::Connection::open(s.store.data_dir().join("library.db")).unwrap();
        let dispatched_until: Option<i64> = db
            .query_row(
                "SELECT dispatched_until_ms FROM probe_stage_state
                 WHERE file_id = ?1 AND context_key = ?2 AND stage = 'intro'",
                rusqlite::params![&key.ledger_id, &key.context_key],
                |r| r.get(0),
            )
            .unwrap();
        assert!(dispatched_until.is_none());
        assert_eq!(intro_after.error_kind.as_deref(), Some("sampling_limit"));
        assert_eq!(
            s.store
                .get_probe_stage(&outro_key)
                .unwrap()
                .unwrap()
                .next_retry_at_ms,
            outro_before.next_retry_at_ms
        );
        assert_eq!(count_intro_attempts(&s, &jobs, &key.ledger_id), 4);
        s.manager.shutdown_workers().await.unwrap();
        let _ = engine;
    }
    // 2. Write failure rolls back handoff so restart still dispatches Outro once.
    {
        let (mut s, engine, key, row, mut jobs) = exhaust_intro_to_four("first_io").await;
        let stage = s.store.get_probe_stage(&key).unwrap().unwrap();
        let db = rusqlite::Connection::open(s.store.data_dir().join("library.db")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER fail_handoff_plan BEFORE UPDATE OF sampling_plan_json ON probe_job_units
             BEGIN SELECT RAISE(ABORT, 'inject_write_fail'); END;",
        )
        .unwrap();
        s.set_time_ms(stage.next_retry_at_ms.unwrap() + 1_000);
        assert_eq!(s.dispatch_due(), 0, "write failure must not report queued");
        let preserved = s.store.get_probe_stage(&key).unwrap().unwrap();
        assert_eq!(preserved.failure_count, 4);
        assert!(preserved.retry_target.is_some());
        assert!(preserved.dispatch_claim_token.is_none());
        db.execute_batch("DROP TRIGGER fail_handoff_plan;").unwrap();
        drop(db);
        reopen_with_late(&mut s, &engine).await;
        let n = s.dispatch_due();
        assert_eq!(n, 1, "restarted dispatcher must recover pending sibling");
        let jid = s
            .store
            .latest_probe_job_for_ledger(&key.ledger_id)
            .unwrap()
            .unwrap();
        if !jobs.contains(&jid) {
            jobs.push(jid.clone());
        }
        wait_job_idle(&s, &jid).await;
        let reqs = engine.requests.lock().unwrap().clone();
        s.manager.shutdown_workers().await.unwrap();
        assert_eq!(count_intro_attempts(&s, &jobs, &key.ledger_id), 4);
        assert!(reqs.iter().any(|(path, w)| {
            path == &row.file.path.to_string_lossy()
                && w.start_ms == 2_220_000
                && w.end_ms == 2_400_000
        }));
    }
    // 3. Pause skips exhausted stage without terminating; source replace retires cleanly.
    {
        let (mut s, engine, key, row, _jobs) = exhaust_intro_to_four("first_io").await;
        let stage = s.store.get_probe_stage(&key).unwrap().unwrap();
        s.set_time_ms(stage.next_retry_at_ms.unwrap() + 1_000);
        s.manager.pause_fingerprint();
        assert_eq!(s.dispatch_due(), 0);
        let paused_stage = s.store.get_probe_stage(&key).unwrap().unwrap();
        assert_eq!(paused_stage.failure_count, 4);
        assert!(paused_stage.retry_target.is_some());
        reopen_with_late(&mut s, &engine).await;
        std::fs::write(&row.file.path, b"replaced-bytes-after-exhaustion").unwrap();
        assert_eq!(s.dispatch_due(), 0);
        assert!(s.store.get_probe_stage(&key).unwrap().is_none());
        s.manager.shutdown_workers().await.unwrap();
    }
}

#[path = "review_1d_busy_config.rs"]
mod review_1d_busy_config;
