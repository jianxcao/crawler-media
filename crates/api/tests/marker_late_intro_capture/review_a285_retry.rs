use super::*;
use crate::support::ProbeScenario;
use api::probe_manager::ProbeManager;
use std::sync::Arc;

async fn reopen_with_late(s: &mut ProbeScenario, engine: &Arc<LateEngine>) {
    s.manager.shutdown_workers().await.unwrap();
    s.manager = Arc::new(
        ProbeManager::with_engines(s.store.clone(), engine.clone(), engine.clone()).unwrap(),
    );
    s.manager.set_clock(s.clock.clone());
    assert!(s.manager.try_start_workers());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_a285_retry_late_intro() {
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

    // 59s is not due yet.
    reopen_with_late(&mut s, &engine).await;
    s.set_time_ms(due - 1_000);
    assert_eq!(s.dispatch_due(), 0, "retry must not dispatch at 59s");

    // Due resumes the exact failed 120..420s window and publishes 330..410s intro.
    engine.requests.lock().unwrap().clear();
    *engine.fault.lock().unwrap() = None;
    s.set_time_ms(due + 1_000);
    let queued = s.dispatch_due();
    let state = s.store.get_probe_stage(&key).unwrap();
    assert!(
        queued > 0,
        "retry disappeared: queued={queued} stage={state:?}"
    );
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let published = s.ledgers.iter().all(|row| {
                s.store
                    .get_file_marker(row.file.file_id, row.units[0])
                    .unwrap()
                    .is_some_and(|m| {
                        m.intro_start_ms == Some(330_000) && m.intro_end_ms == Some(410_000)
                    })
            });
            if published {
                break;
            }
            s.clock.set(s.clock.now_ms() + 2_000);
            s.manager.wake_dispatch();
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("resumed retry must publish 330..410s intro");
    let requests = engine.requests.lock().unwrap().clone();
    assert!(
        requests
            .iter()
            .any(|(_, w)| w.start_ms == 120_000 && w.end_ms == 420_000),
        "expected retry to request 120..420s window, got {requests:?}"
    );
    assert!(
        !requests
            .iter()
            .any(|(_, w)| w.start_ms == 0 && w.end_ms == 180_000),
        "initial 0..180s window must stay valid without recapture, got {requests:?}"
    );
    for row in &s.ledgers {
        let m = s
            .store
            .get_file_marker(row.file.file_id, row.units[0])
            .unwrap()
            .unwrap();
        assert_eq!(m.outro_start_ms, None, "outro must remain untouched");
    }
    s.manager.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_a285_retry_second_failure_enters_300s_tier() {
    use api::probe_manager::clock::ProbeClock;
    let (mut s, engine) = scenario(3, 330_000, 410_000, None).await;
    for row in &s.ledgers {
        s.store
            .delete_fingerprint_cache(&row.file.file_id.to_string())
            .unwrap();
    }
    *engine.fault.lock().unwrap() = Some("second_io");
    let _job = run(&s).await;
    let first_due = s.clock.now_ms() + 60_000;
    let failed = s.store.claim_due_probe_stages(first_due, 1, 20).unwrap();
    let intro = failed
        .iter()
        .find(|st| st.key.stage == store::ProbeStage::Intro)
        .expect("no intro failure");
    let key = intro.key.clone();
    assert_eq!(intro.failure_count, 1);

    // Keep second_io fault active across reopen and due retry.
    reopen_with_late(&mut s, &engine).await;
    let retry_at = first_due + 1_000;
    s.set_time_ms(retry_at);
    assert!(s.dispatch_due() > 0, "first retry must queue");
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if s.store
                .get_probe_stage(&key)
                .unwrap()
                .is_some_and(|st| st.failure_count == 2 && st.active_job_id.is_none())
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("second failure must increment failure_count to 2 on same stage key");
    let st = s.store.get_probe_stage(&key).unwrap().unwrap();
    assert_eq!(st.failure_count, 2);
    let next_retry = st
        .next_retry_at_ms
        .expect("next retry deadline must be set");
    assert!(
        next_retry >= retry_at + 300_000,
        "second failure must enter 300s tier: next_retry={next_retry} retry_at={retry_at}"
    );
    s.manager.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_a285_retry_lease_preemption_rejects_stale_dispatch() {
    use api::probe_manager::clock::ProbeClock;
    let (mut s, engine) = scenario(3, 330_000, 410_000, None).await;
    for row in &s.ledgers {
        s.store
            .delete_fingerprint_cache(&row.file.file_id.to_string())
            .unwrap();
    }
    *engine.fault.lock().unwrap() = Some("second_io");
    let _job = run(&s).await;
    let due = s.clock.now_ms() + 60_000;
    let failed = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
    let intro = failed
        .iter()
        .find(|st| st.key.stage == store::ProbeStage::Intro)
        .expect("no intro failure");
    let key = intro.key.clone();
    reopen_with_late(&mut s, &engine).await;
    // Simulate another dispatcher claiming the due stage with a long lease.
    let preempted = s
        .store
        .claim_due_probe_stages(due + 1_000, 600_000, 20)
        .unwrap();
    assert!(preempted.iter().any(|st| st.key == key));
    s.set_time_ms(due + 2_000);
    assert_eq!(s.dispatch_due(), 0, "preempted lease must not dispatch");
    s.manager.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_d9_cancel_then_manual() {
    let (mut s, engine) = scenario(3, 330_000, 410_000, None).await;
    for row in &s.ledgers {
        s.store
            .delete_fingerprint_cache(&row.file.file_id.to_string())
            .unwrap();
    }
    *engine.fault.lock().unwrap() = Some("second_io");
    let job = run(&s).await;
    s.store
        .cancel_fingerprint_probe_work(&store::FingerprintCancelScope::default(), "manual_cancel")
        .unwrap();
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_d9_source_unknown() {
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

    let row = s
        .ledgers
        .iter()
        .find(|r| r.file.file_id.to_string() == key.ledger_id)
        .unwrap();
    let mut tracks = s.store.get_file_meta(&key.ledger_id).unwrap().unwrap();
    tracks.audio.clear();
    s.store
        .put_file_meta_versioned(
            &key.ledger_id,
            &tracks,
            Some(&row.file.version.source_version),
            Some(2_400_000),
        )
        .unwrap();
    reopen_with_late(&mut s, &engine).await;
    s.set_time_ms(due + 1_000);
    s.dispatch_due();
    let state = s.store.get_probe_stage(&key).unwrap();
    s.manager.shutdown_workers().await.unwrap();
    assert!(
        state.is_some(),
        "pending stage lost during missing track information"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_d9_duration_corrected() {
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
async fn review_d9_attempt_budget() {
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

    let mut jobs = vec![job.id];
    reopen_with_late(&mut s, &engine).await;
    let mut now = due + 1000;
    for gap in [300_000, 900_000, 3_600_000, 3_600_000] {
        s.set_time_ms(now);
        if s.dispatch_due() == 0 {
            break;
        }
        let id = s
            .store
            .latest_probe_job_for_ledger(&key.ledger_id)
            .unwrap()
            .unwrap();
        let wait_res = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while s.store.get_probe_job(&id).unwrap().unwrap().is_active() {
                s.clock.set(s.clock.now_ms() + 2_000);
                s.manager.wake_dispatch();
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        if wait_res.is_err() {
            let job = s.store.get_probe_job(&id).unwrap();
            let units = s.store.probe_job_units(&id).unwrap();
            let stage = s.store.get_probe_stage(&key).unwrap();
            panic!(
                "timeout waiting for retry job {id} (gap={gap}): job={job:?} units={units:?} stage={stage:?}"
            );
        }
        if !jobs.contains(&id) {
            jobs.push(id);
        }
        now += gap + 1_000;
    }
    s.manager.shutdown_workers().await.unwrap();
    let attempts = jobs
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
        attempts <= 4,
        "{attempts} Intro attempts across {} jobs",
        jobs.len()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_284_transient_missing() {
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

    let row = s
        .ledgers
        .iter()
        .find(|r| r.file.file_id.to_string() == key.ledger_id)
        .unwrap();
    let path = row.file.path.clone();
    let moved = path.with_extension("offline");
    std::fs::rename(&path, &moved).unwrap();
    reopen_with_late(&mut s, &engine).await;
    s.set_time_ms(due + 1_000);
    s.dispatch_due();
    std::fs::rename(&moved, &path).unwrap();
    let state = s.store.get_probe_stage(&key).unwrap();
    assert!(
        state.is_some(),
        "pending stage lost during temporary source outage"
    );
    // Recovery after transient outage resumes the exact 120..420s window.
    *engine.fault.lock().unwrap() = None;
    engine.requests.lock().unwrap().clear();
    let queued = s.dispatch_due();
    assert!(queued > 0, "expected recovery retry to queue");
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let job = s
                .store
                .latest_probe_job_for_ledger(&key.ledger_id)
                .unwrap()
                .unwrap();
            if !s.store.get_probe_job(&job).unwrap().unwrap().is_active() {
                break;
            }
            s.clock.set(s.clock.now_ms() + 2_000);
            s.manager.wake_dispatch();
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timeout waiting for recovery job");
    let requests = engine.requests.lock().unwrap().clone();
    assert!(
        requests.iter().any(|(p, w)| p == &path.to_string_lossy()
            && w.start_ms == 120_000
            && w.end_ms == 420_000),
        "expected recovery to capture 120..420s, got {requests:?}"
    );
    s.manager.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_284_shortened_window() {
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
                Some(350_000),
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
async fn review_284_new_tail() {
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
async fn review_284_attempt_budget_auto() {
    use api::probe_manager::clock::ProbeClock;
    let (mut s, engine) = scenario(3, 330_000, 410_000, None).await;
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

    let mut jobs = vec![job.id];
    reopen_with_late(&mut s, &engine).await;
    for round in 1..=3 {
        let stage = s.store.get_probe_stage(&key).unwrap().unwrap();
        assert_eq!(stage.failure_count, round);
        s.set_time_ms(stage.next_retry_at_ms.unwrap() + 1000);
        assert!(s.dispatch_due() > 0);
        let id = s
            .store
            .latest_probe_job_for_ledger(&key.ledger_id)
            .unwrap()
            .unwrap();
        let wait_res = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while s.store.get_probe_job(&id).unwrap().unwrap().is_active() {
                s.clock.set(s.clock.now_ms() + 2_000);
                s.manager.wake_dispatch();
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        if wait_res.is_err() {
            let job = s.store.get_probe_job(&id).unwrap();
            let units = s.store.probe_job_units(&id).unwrap();
            let stage = s.store.get_probe_stage(&key).unwrap();
            panic!(
                "timeout waiting for retry job {id} (round={round}): job={job:?} units={units:?} stage={stage:?}"
            );
        }
        if !jobs.contains(&id) {
            jobs.push(id);
        }
    }
    let row = s
        .ledgers
        .iter()
        .find(|row| row.file.file_id.to_string() == key.ledger_id)
        .unwrap();
    let stage = s.store.get_probe_stage(&key).unwrap();
    let failed = stage.as_ref().unwrap();
    assert_eq!(failed.failure_count, 4);
    s.set_time_ms(failed.next_retry_at_ms.unwrap() + 1000);
    let outcome = s.manager.enqueue_auto_fingerprint_for_file(row).unwrap();
    if outcome == api::probe_manager::AutoFingerprintAdmission::Queued {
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
    s.manager.shutdown_workers().await.unwrap();
    let attempts = jobs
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
        attempts <= 4,
        "{attempts} Intro attempts across {} jobs, outcome {outcome:?}",
        jobs.len()
    );
}
