use std::time::{Duration, Instant};

use super::fixture::{Fixture, MediaKind, ScanOperation, ScanOperationStatus};

fn wait_until(message: &str, mut condition: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < end, "{message}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn enqueue(fix: &Fixture) -> ScanOperation {
    fix.state
        .store()
        .enqueue_scan(&fix.library_id, &fix.signature(), &[], 1)
        .unwrap()
}

fn wait_terminal(fix: &Fixture, op: &ScanOperation) -> ScanOperation {
    let store = fix.state.store();
    wait_until("scan remained active after recovery", || {
        store
            .scan_operation(&op.id)
            .unwrap()
            .unwrap()
            .status
            .is_terminal()
    });
    store.scan_operation(&op.id).unwrap().unwrap()
}

fn inject(fix: &Fixture, sql: &str) {
    fix.state
        .store()
        .with_writer(store::Db::Library, |db| {
            db.execute_batch(sql)?;
            Ok(())
        })
        .unwrap();
}

#[test]
fn reader_exhaustion_after_scan_claim_recovers_in_the_same_process() {
    let fix = Fixture::new();
    std::fs::write(fix.root.join("Movie1 (2024).mkv"), b"video").unwrap();
    let op = enqueue(&fix);
    let store = fix.state.store();
    let pool = store.reader_pool(store::Db::Library);
    pool.set_capacity(std::num::NonZeroUsize::new(1).unwrap())
        .unwrap();
    let read = pool.try_checkout().unwrap();
    fix.state.scan_coordinator.trigger_next(&fix.state);
    wait_until("scan never attempted admission", || pool.waiting() > 0);
    wait_until("admission never released its wait", || pool.waiting() == 0);
    drop(read);
    let done = wait_terminal(&fix, &op);
    assert_eq!(
        done.status,
        ScanOperationStatus::Completed,
        "{}",
        done.report
    );
    assert_eq!(done.report["inserted"], 1);
    assert_eq!(store.list_file_coverage().unwrap().len(), 1);
}

#[test]
fn claimed_scan_progresses_when_redundant_running_write_is_unavailable() {
    let fix = Fixture::new();
    let op = enqueue(&fix);
    inject(
        &fix,
        "CREATE TEMP TRIGGER block_redundant_claim BEFORE UPDATE OF status ON scan_operations
         WHEN OLD.status = 'running' AND NEW.status = 'running'
         BEGIN SELECT RAISE(ABORT, 'unavailable'); END;",
    );
    fix.state.scan_coordinator.trigger_next(&fix.state);
    let done = wait_terminal(&fix, &op);
    assert_eq!(
        done.status,
        ScanOperationStatus::Completed,
        "{}",
        done.report
    );
}

fn block_completion(fix: &Fixture) -> ScanOperation {
    let file = fix.root.join("Movie1 (2024).mkv");
    std::fs::write(&file, b"video").unwrap();
    let op = enqueue(fix);
    inject(
        fix,
        "CREATE TEMP TRIGGER block_completion BEFORE UPDATE OF status ON scan_operations
         WHEN OLD.status = 'running' AND NEW.status IN ('completed','partial','failed','queued')
         BEGIN SELECT RAISE(ABORT, 'completion unavailable'); END;",
    );
    fix.state.scan_coordinator.trigger_next(&fix.state);
    let store = fix.state.store();
    wait_until("walk did not commit and release its lease", || {
        store.is_scan_seen(&op.id, file.to_str().unwrap()).unwrap()
            && !fix.state.library_work.has_active_work()
    });
    assert_eq!(
        store.scan_operation(&op.id).unwrap().unwrap().status,
        ScanOperationStatus::Running
    );
    op
}

#[test]
fn receipt_retry_preserves_committed_prefix_and_dirty_events_without_stealing_other_claims() {
    let fix = Fixture::new();
    let store = fix.state.store();
    let other = store
        .create_library(
            MediaKind::Movie,
            "Other",
            &["/media/other"],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let active = store.enqueue_scan(&other.id, "other", &[], 0).unwrap();
    assert_eq!(
        store.claim_next_queued_scan(&[]).unwrap().unwrap().id,
        active.id
    );
    let op = block_completion(&fix);
    std::fs::write(fix.root.join("Movie2 (2024).mkv"), b"video 2").unwrap();
    let merged = enqueue(&fix);
    assert_eq!(merged.id, op.id);
    assert_eq!(merged.dirty_rev, 1);
    inject(&fix, "DROP TRIGGER block_completion");

    let done = wait_terminal(&fix, &op);
    assert_eq!(
        done.status,
        ScanOperationStatus::Completed,
        "{}",
        done.report
    );
    assert_eq!(done.consumed_rev, 1);
    assert_eq!(done.report["inserted"], 2);
    assert_eq!(done.report["scanned"], 2);
    assert_eq!(store.list_file_coverage().unwrap().len(), 2);
    assert_eq!(
        store.scan_operation(&active.id).unwrap().unwrap().status,
        ScanOperationStatus::Running
    );
    assert!(
        !store
            .is_scan_seen(&op.id, fix.root.join("Movie1 (2024).mkv").to_str().unwrap())
            .unwrap()
    );
}

#[test]
fn failed_completion_retries_only_the_receipt() {
    let fix = Fixture::new();
    let op = block_completion(&fix);
    std::fs::write(fix.root.join("Later (2024).mkv"), b"later").unwrap();
    inject(&fix, "DROP TRIGGER block_completion");
    let done = wait_terminal(&fix, &op);
    assert_eq!(done.status, ScanOperationStatus::Completed);
    assert_eq!(done.report["inserted"], 1);
    assert_eq!(done.report["scanned"], 1);
    let files = fix.state.store().list_file_coverage().unwrap();
    assert_eq!(files.len(), 1);
    assert!(files[0].file.path.ends_with("Movie1 (2024).mkv"));
}

#[test]
fn interrupted_receipt_cannot_resume_a_frozen_library() {
    let fix = Fixture::new();
    let op = block_completion(&fix);
    let store = fix.state.store();
    store.begin_library_removal(&fix.library_id).unwrap();
    inject(&fix, "DROP TRIGGER block_completion");
    let done = wait_terminal(&fix, &op);
    assert_eq!(
        done.status,
        ScanOperationStatus::Cancelled,
        "{}",
        done.report
    );
    assert!(store.claim_next_queued_scan(&[]).unwrap().is_none());
}

#[test]
fn late_receipt_does_not_finish_the_next_attempt_or_clear_its_checkpoint() {
    let fix = Fixture::new();
    let first = block_completion(&fix);
    let store = fix.state.store();
    assert!(store.cancel_scan(&first.id, 2).unwrap());
    let next = enqueue(&fix);
    assert_ne!(next.id, first.id);
    let claimed = store.claim_next_queued_scan(&[]).unwrap().unwrap();
    assert_eq!(claimed.id, next.id);
    let seen = fix.root.join("Movie1 (2024).mkv");
    store
        .record_scan_seen(&next.id, std::slice::from_ref(&seen))
        .unwrap();
    inject(&fix, "DROP TRIGGER block_completion");
    let other = store
        .create_library(
            MediaKind::Movie,
            "Other",
            &["/media/another"],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let marker = store.enqueue_scan(&other.id, "old scope", &[], 3).unwrap();
    fix.state.scan_coordinator.trigger_next(&fix.state);
    assert_eq!(
        wait_terminal(&fix, &marker).status,
        ScanOperationStatus::Cancelled
    );
    assert_eq!(
        store.scan_operation(&first.id).unwrap().unwrap().status,
        ScanOperationStatus::Cancelled
    );
    assert!(
        !store
            .is_scan_seen(&first.id, seen.to_str().unwrap())
            .unwrap()
    );
    assert_eq!(
        store.scan_operation(&next.id).unwrap().unwrap().status,
        ScanOperationStatus::Running
    );
    assert!(
        store
            .is_scan_seen(&next.id, seen.to_str().unwrap())
            .unwrap()
    );
}
