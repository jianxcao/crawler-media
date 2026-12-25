use super::*;
use crate::support::ProbeScenario;
use api::probe_manager::{
    AutoFingerprintAdmission, ProbeManager,
    clock::ProbeClock,
    policy::{ProbeRequestOrigin, ProbeRequestResult},
};
use std::sync::Arc;

async fn reopen_with_late(s: &mut ProbeScenario, engine: &Arc<LateEngine>) {
    s.manager.shutdown_workers().await.unwrap();
    s.manager = Arc::new(
        ProbeManager::with_engines(s.store.clone(), engine.clone(), engine.clone()).unwrap(),
    );
    s.manager.set_clock(s.clock.clone());
    assert!(s.manager.try_start_workers());
}

async fn setup_failed_second_window(
    fault: &'static str,
) -> (ProbeScenario, Arc<LateEngine>, store::ProbeStageKey, i64) {
    let (s, engine) = scenario(3, 330_000, 410_000, None).await;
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
    (s, engine, intro.key.clone(), due)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn f1_repeated_outage_skips_and_strm_rewrite_retires() {
    let (mut s, engine, key, due) = setup_failed_second_window("second_io").await;
    let row = s
        .ledgers
        .iter()
        .find(|r| r.file.file_id.to_string() == key.ledger_id)
        .unwrap()
        .clone();
    let path = row.file.path.clone();
    let moved = path.with_extension("offline");
    engine.requests.lock().unwrap().clear();
    std::fs::rename(&path, &moved).unwrap();
    reopen_with_late(&mut s, &engine).await;
    for step in 1..=2 {
        s.set_time_ms(due + step * 1_000);
        let _ = s.dispatch_due();
        assert!(
            s.store
                .active_probe_unit_for_ledger(&key.ledger_id)
                .unwrap()
                .is_none(),
            "unreadable source must skip dispatch on tick {step}"
        );
        assert!(
            s.store.get_probe_stage(&key).unwrap().is_some(),
            "stage must survive repeated outage tick {step}"
        );
    }
    assert!(
        engine
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|(p, _)| p != &path.to_string_lossy()),
        "unreadable source must not trigger physical capture"
    );

    // Real STRM content rewrite retires the old stage instead of reusing the old plan.
    std::fs::rename(&moved, &path).unwrap();
    std::fs::write(&path, "https://example.invalid/replaced-stream.mkv\n").unwrap();
    s.set_time_ms(due + 3_000);
    s.dispatch_due();
    s.manager.shutdown_workers().await.unwrap();
    assert!(
        s.store.get_probe_stage(&key).unwrap().is_none(),
        "real STRM rewrite must retire stale stage"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn f2_duration_shorter_than_window_start_terminates_finitely() {
    let (mut s, engine, key, due) = setup_failed_second_window("second_io").await;
    for row in &s.ledgers {
        let id = row.file.file_id.to_string();
        let tracks = s.store.get_file_meta(&id).unwrap().unwrap();
        s.store
            .put_file_meta_versioned(
                &id,
                &tracks,
                Some(&row.file.version.source_version),
                Some(100_000),
            )
            .unwrap();
    }
    *engine.fault.lock().unwrap() = None;
    engine.requests.lock().unwrap().clear();
    reopen_with_late(&mut s, &engine).await;
    s.set_time_ms(due + 1_000);
    let _ = s.dispatch_due();
    let stage = s.store.get_probe_stage(&key).unwrap().unwrap();
    assert_eq!(stage.failure_count, 5);
    assert_eq!(stage.error_kind.as_deref(), Some("window_outside_duration"));
    assert!(stage.next_retry_at_ms.is_none());
    assert!(stage.retry_target.is_none());
    assert!(
        engine
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|(_, w)| w.end_ms > w.start_ms && w.end_ms <= 100_000),
        "must never request an empty or out-of-duration window"
    );
    s.set_time_ms(due + 700_000);
    assert_eq!(s.dispatch_due(), 0);
    s.manager.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn f2_stale_claim_token_cannot_replace_retry_target() {
    let (s, _engine, key, due) = setup_failed_second_window("second_io").await;
    let lease_ms = 600_000;
    let claimed = s
        .store
        .claim_due_probe_stages(due + 1_000, lease_ms, 20)
        .unwrap();
    let st = claimed.iter().find(|r| r.key == key).unwrap();
    let original = st.retry_target.clone().unwrap();
    let token = st.dispatch_claim_token.clone().unwrap();
    let lease_until = due + 1_000 + lease_ms;
    let mut updated = original.clone();
    updated.window_end_ms = 350_000;

    let stale = s
        .store
        .library_write(|db| {
            db.replace_leased_retry_target(
                &key,
                lease_until,
                st.retry_fingerprint,
                "stale-token",
                &updated,
            )
        })
        .unwrap();
    assert!(!stale);
    assert_eq!(
        s.store.get_probe_stage(&key).unwrap().unwrap().retry_target,
        Some(original)
    );

    let ok = s
        .store
        .library_write(|db| {
            db.replace_leased_retry_target(
                &key,
                lease_until,
                st.retry_fingerprint,
                &token,
                &updated,
            )
        })
        .unwrap();
    assert!(ok);
    assert_eq!(
        s.store.get_probe_stage(&key).unwrap().unwrap().retry_target,
        Some(updated)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn f4_due_target_defers_auto_and_detail_until_exhausted_then_manual_allows_fresh_search() {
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
    let mut jobs = Vec::new();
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

    // Explicit manual restart is still allowed and starts a new search.
    *engine.fault.lock().unwrap() = None;
    let manual = s
        .manager
        .request_probe(&row, ProbeRequestOrigin::ManualRetry)
        .unwrap();
    assert!(
        matches!(manual, ProbeRequestResult::Queued { .. }),
        "expected manual retry to queue fresh search, got {manual:?}"
    );
    s.manager.shutdown_workers().await.unwrap();
}

#[path = "review_5ee.rs"]
mod review_5ee;
