use jobs::{
    Job, JobIdentity, JobKind, JobScope, JobStatus, NewDef, PayloadUpdate, Queue, Schedule,
};

const ORIGINAL: &str = r#"{"version":1,"retention_days":90,"dry_run":false}"#;
const SAFER: &str = r#"{"version":1,"retention_days":365,"dry_run":true}"#;

fn claim_retention(queue: &Queue) -> Job {
    let def = queue
        .create_def(NewDef {
            kind: JobKind::JobsRetention,
            scope: JobScope::Global,
            name: "retention".into(),
            enabled: true,
            schedule: Some(Schedule::Interval { secs: 600 }),
            payload: ORIGINAL.into(),
            timeout_secs: Some(10),
            concurrency_key: None,
        })
        .unwrap();
    queue.ensure_scheduled_for(1, def.id).unwrap();
    queue.claim(1, 1).unwrap().remove(0)
}

fn update_policy(queue: &Queue, running: &Job) {
    assert_eq!(
        queue
            .set_def_payload_cas(running.def_id.unwrap(), ORIGINAL, SAFER)
            .unwrap(),
        PayloadUpdate::Updated
    );
    assert_eq!(queue.get(running.id).unwrap().unwrap(), *running);
    assert_eq!(running.payload, ORIGINAL);
}

#[test]
fn timed_out_maintenance_after_reopen_claims_the_current_policy() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("jobs.db");
    let running = {
        let queue = Queue::open(&db).unwrap();
        let running = claim_retention(&queue);
        update_policy(&queue, &running);
        running
    };
    let queue = Queue::open(&db).unwrap();
    let recovered = queue.recover(11).unwrap().remove(0);
    assert_eq!(recovered.status, JobStatus::Queued);
    assert!(queue.claim(40, 1).unwrap().is_empty());
    let retry = queue.claim(41, 1).unwrap().remove(0);
    assert_eq!(retry.id, running.id);
    assert_eq!(retry.attempt, 1);
    assert_eq!(retry.payload, SAFER);
    assert_eq!(queue.get(retry.id).unwrap().unwrap(), retry);
    assert!(queue.succeed_claimed(&running, 42).unwrap().is_none());
}

#[test]
fn manually_expedited_retry_refreshes_only_definition_bound_maintenance() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Queue::open(dir.path().join("jobs.db")).unwrap();
    let running = claim_retention(&queue);
    update_policy(&queue, &running);
    queue.fail_claimed(&running, 2, "interrupted").unwrap();
    let def_id = running.def_id.unwrap();
    queue.ensure_scheduled_for(0, def_id).unwrap();
    let adhoc = queue
        .enqueue(JobIdentity::global(JobKind::JobsRetention), ORIGINAL, 1)
        .unwrap();
    let claimed = queue.claim(3, 2).unwrap();
    assert_eq!(claimed[0].id, running.id);
    assert_eq!(claimed[0].payload, SAFER);
    assert_eq!(claimed[1].id, adhoc.id);
    assert_eq!(claimed[1].payload, ORIGINAL);
    queue.set_def_enabled_by_id(def_id, false).unwrap();
    let stopped = queue
        .fail_claimed(&claimed[0], 4, "disabled")
        .unwrap()
        .unwrap();
    assert_eq!(stopped.status, JobStatus::Failed);
    queue.ensure_scheduled_for(0, def_id).unwrap();
    assert!(queue.get_live_child(def_id).unwrap().is_none());
}

#[test]
fn requeued_maintenance_needs_its_own_enabled_definition_at_claim() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Queue::open(dir.path().join("jobs.db")).unwrap();
    let running = claim_retention(&queue);
    queue.requeue_without_attempt(&running).unwrap();
    queue.with_connection(|db| {
        db.execute(
            "DELETE FROM job_defs WHERE id=?1",
            [running.def_id.unwrap().to_string()],
        )
        .unwrap();
    });
    let other = queue
        .enqueue(JobIdentity::global(JobKind::Transfer), "{}", 2)
        .unwrap();
    let claimed = queue.claim(2, 2).unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].id, other.id);
}

#[test]
fn deferred_maintenance_claim_refreshes_even_without_an_attempt_increment() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Queue::open(dir.path().join("jobs.db")).unwrap();
    let running = claim_retention(&queue);
    update_policy(&queue, &running);
    queue.requeue_without_attempt(&running).unwrap();
    let retry = queue.claim(2, 1).unwrap().remove(0);
    assert_eq!(retry.attempt, running.attempt);
    queue.requeue_without_attempt(&running).unwrap();
    assert_eq!(queue.get(running.id).unwrap().unwrap(), retry);
    assert_eq!(retry.payload, SAFER);
}

fn reject_follow_up(queue: &Queue) {
    queue.with_connection(|conn| {
        conn.execute_batch(
            "CREATE TEMP TRIGGER reject_next BEFORE INSERT ON jobs
             BEGIN SELECT RAISE(ABORT, 'follow-up unavailable'); END;",
        )
        .unwrap();
    });
}

fn resume_follow_up(queue: &Queue, running: &Job) {
    assert_eq!(queue.get(running.id).unwrap().unwrap(), *running);
    queue.with_connection(|conn| conn.execute_batch("DROP TRIGGER reject_next").unwrap());
    assert!(queue.ensure_scheduled(1_000).unwrap().is_empty());
}

#[test]
fn successful_attempt_and_follow_up_roll_back_together() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Queue::open(dir.path().join("jobs.db")).unwrap();
    let running = claim_retention(&queue);
    reject_follow_up(&queue);
    assert!(queue.succeed_claimed(&running, 1_000).is_err());
    resume_follow_up(&queue, &running);
    queue.succeed_claimed(&running, 1_000).unwrap().unwrap();
    assert!(queue.claim(1_599, 1).unwrap().is_empty());
    assert_eq!(queue.claim(1_600, 1).unwrap()[0].def_id, running.def_id);
}

#[test]
fn success_by_id_and_follow_up_roll_back_together() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Queue::open(dir.path().join("jobs.db")).unwrap();
    let running = claim_retention(&queue);
    reject_follow_up(&queue);
    assert!(queue.succeed(running.id, 1_000).is_err());
    resume_follow_up(&queue, &running);
    queue.succeed(running.id, 1_000).unwrap();
    assert!(queue.claim(1_599, 1).unwrap().is_empty());
    assert_eq!(queue.claim(1_600, 1).unwrap()[0].def_id, running.def_id);
}

#[test]
fn exhausted_attempt_and_follow_up_roll_back_together() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Queue::open(dir.path().join("jobs.db")).unwrap();
    let mut running = claim_retention(&queue);
    for _ in 0..4 {
        let retry = queue
            .fail(running.id, running.started_at.unwrap(), "failed")
            .unwrap();
        running = queue.claim(retry.run_after, 1).unwrap().remove(0);
    }
    reject_follow_up(&queue);
    assert!(queue.fail_claimed(&running, 1_000, "last failure").is_err());
    resume_follow_up(&queue, &running);
    let failed = queue
        .fail_claimed(&running, 1_000, "last failure")
        .unwrap()
        .unwrap();
    assert_eq!(failed.status, JobStatus::Failed);
    assert!(queue.claim(1_599, 1).unwrap().is_empty());
    assert_eq!(queue.claim(1_600, 1).unwrap()[0].def_id, running.def_id);
}
