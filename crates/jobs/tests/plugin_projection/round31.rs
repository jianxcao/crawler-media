use super::*;

#[test]
fn round31_periodic_due_survives_replay_restart_and_edits() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let path = tmp.path().join("jobs.db");
    let q = Queue::open(&path).unwrap();
    let id = PluginTaskBindingId::new();
    let original = task_spec(id, 1, 3, true, "A");
    let def = q
        .project_plugin_task(&original)
        .unwrap()
        .fence
        .def_id
        .unwrap();
    let first = q
        .get_live_child(def)
        .unwrap()
        .expect("initial projection must schedule");
    let claimed = q.claim(1000, 1).unwrap().remove(0);
    assert_eq!(claimed.id, first.id);
    assert_eq!(claimed.payload, original.payload);
    assert_eq!(
        claimed.periodic_task_claim,
        q.plugin_task_fence(id).unwrap()
    );
    let mut edited = task_spec(id, 1, 4, true, "B");
    q.project_plugin_task(&edited).unwrap();
    assert_eq!(q.get_live_child(def).unwrap().unwrap().id, first.id);
    assert_eq!(claimed.periodic_task_claim.unwrap().definition_revision, 3);
    q.succeed(first.id, 1010).unwrap();
    let next = q.get_live_child(def).unwrap().unwrap();
    assert_eq!(next.run_after, 1610);
    drop(q);
    let q = Queue::open(&path).unwrap();
    assert!(!q.project_plugin_task(&edited).unwrap().applied);
    assert!(!q.project_plugin_task(&original).unwrap().applied);
    edited.definition_revision += 1;
    edited.schedule = Some(Schedule::Interval { secs: 900 });
    edited.payload = task_spec(id, 1, 5, true, "C").payload;
    q.project_plugin_task(&edited).unwrap();
    let saved = q.get_live_child(def).unwrap().unwrap();
    assert_eq!(saved.id, next.id);
    assert_eq!(saved.payload, edited.payload);
    assert_eq!(saved.run_after, 1610);
    assert!(q.claim(1010, 1).unwrap().is_empty());
    let current = q.claim(1610, 1).unwrap().remove(0);
    assert_eq!(current.id, next.id);
    assert_eq!(current.periodic_task_claim.unwrap().definition_revision, 5);
    q.succeed(next.id, 1611).unwrap();
    assert_eq!(q.get_live_child(def).unwrap().unwrap().run_after, 2511);
}

#[test]
fn round31_periodic_backoff_is_not_a_manual_trigger() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let q = Queue::open(tmp.path().join("jobs.db")).unwrap();
    let id = PluginTaskBindingId::new();
    let def = q
        .project_plugin_task(&task_spec(id, 1, 1, true, "A"))
        .unwrap()
        .fence
        .def_id
        .unwrap();
    let first = q.claim(1000, 1).unwrap().remove(0);
    let retry = q.fail(first.id, 1010, "transient").unwrap();
    assert!(retry.run_after > 1010 && retry.attempt > 0);
    q.project_plugin_task(&task_spec(id, 1, 2, true, "B"))
        .unwrap();
    let current = q.get_live_child(def).unwrap().unwrap();
    assert_eq!(
        (current.id, current.run_after, current.attempt),
        (retry.id, retry.run_after, retry.attempt)
    );
    assert!(q.claim(1010, 1).unwrap().is_empty());
    q.project_plugin_task(&task_spec(id, 1, 3, false, "C"))
        .unwrap();
    assert!(q.get_live_child(def).unwrap().is_none());
    assert!(
        !q.project_plugin_task(&task_spec(id, 1, 2, true, "B"))
            .unwrap()
            .applied
    );
    assert!(q.get_live_child(def).unwrap().is_none());
    q.project_plugin_task(&task_spec(id, 1, 4, true, "D"))
        .unwrap();
    assert_ne!(q.get_live_child(def).unwrap().unwrap().id, retry.id);
}

fn manual(binding_id: PluginTaskBindingId) -> jobs::NewPluginManualJob {
    jobs::NewPluginManualJob {
        operation_id: PluginOperationId::new(),
        binding_id,
        generation: 1,
        definition_revision: 1,
        input: serde_json::json!({}),
    }
}

#[test]
fn round31_manual_receipt_survives_prune_and_rejects_changed_intent() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let path = tmp.path().join("jobs.db");
    let q = Queue::open(&path).unwrap();
    let mut run = manual(PluginTaskBindingId::new());
    let mut spec = task_spec(run.binding_id, 1, 1, true, "A");
    spec.schedule = None;
    q.project_plugin_task(&spec).unwrap();
    let task = q.enqueue_plugin_manual(&run).unwrap();
    let manual = q.get(task).unwrap().unwrap();
    assert_eq!(manual.def_id, None);
    assert_eq!(manual.timeout_secs, spec.timeout_secs);
    assert_eq!(manual.concurrency_key, spec.concurrency_key);
    let payload: serde_json::Value = serde_json::from_str(&manual.payload).unwrap();
    assert_eq!(payload["input"], serde_json::json!({}));
    assert!(matches!(
        q.set_queued_job_payload(task, &spec.payload),
        Err(JobError::Conflict(_))
    ));
    assert_eq!(q.claim(1000, 1).unwrap()[0].id, task);
    q.succeed(task, 1010).unwrap();
    q.prune_terminal_jobs(2000, 100, false).unwrap();
    assert!(q.get(task).unwrap().is_none());
    drop(q);

    let q = Queue::open(&path).unwrap();
    assert_eq!(q.enqueue_plugin_manual(&run).unwrap(), task);
    assert_eq!(
        q.close_plugin_manual_dispatch(run.operation_id).unwrap(),
        Some((run.binding_id, task))
    );
    let conn = open_reader(&path);
    assert_eq!(
        QueueRead::new(&conn)
            .plugin_manual_dispatch(run.operation_id)
            .unwrap(),
        Some((run.binding_id, task))
    );
    run.input = serde_json::json!({"site_id": "other"});
    assert!(matches!(
        q.enqueue_plugin_manual(&run),
        Err(JobError::Conflict(_))
    ));
    run.input = serde_json::json!({});
    run.definition_revision += 1;
    assert!(matches!(
        q.enqueue_plugin_manual(&run),
        Err(JobError::Conflict(_))
    ));
    assert!(q.claim(3000, 1).unwrap().is_empty());
}

#[test]
fn round31_manual_dispatch_is_atomic_closed_and_not_a_command_revision() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let path = tmp.path().join("jobs.db");
    let q = Queue::open(&path).unwrap();
    let run = manual(PluginTaskBindingId::new());
    let mut spec = task_spec(run.binding_id, 1, 1, true, "A");
    spec.schedule = None;
    q.project_plugin_task(&spec).unwrap();
    q.with_connection(|conn| {
        conn.execute_batch(
            "CREATE TEMP TRIGGER stop_manual_receipt BEFORE INSERT ON plugin_operation_receipts
            BEGIN SELECT RAISE(FAIL, 'fixture: stop dispatch receipt'); END;",
        )
    })
    .unwrap();
    assert!(matches!(
        q.enqueue_plugin_manual(&run),
        Err(JobError::Sqlite(_))
    ));
    assert!(q.claim(0, 1).unwrap().is_empty());
    q.with_connection(|conn| conn.execute_batch("DROP TRIGGER stop_manual_receipt"))
        .unwrap();
    assert_eq!(
        q.close_plugin_manual_dispatch(run.operation_id).unwrap(),
        None
    );
    assert_eq!(
        q.close_plugin_manual_dispatch(run.operation_id).unwrap(),
        None
    );
    assert!(matches!(
        q.enqueue_plugin_manual(&run),
        Err(JobError::PluginTaskDispatchClosed)
    ));
    let cmd = q
        .project_plugin_operation(op_job(
            run.operation_id,
            JobKind::PluginCommand,
            u32::MAX,
            None,
            "cmd",
        ))
        .unwrap();
    let claimed = q.claim(0, 4).unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].id, cmd.receipt.job_id);
}

#[test]
fn round31_manual_checks_fence_and_cancels_stale_queued_runs() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let q = Queue::open(tmp.path().join("jobs.db")).unwrap();
    let id = PluginTaskBindingId::new();
    let mut run = manual(id);
    let mut spec = task_spec(id, 1, 1, true, "A");
    spec.schedule = None;
    assert!(matches!(
        q.enqueue_plugin_manual(&run),
        Err(JobError::Conflict(_))
    ));
    q.project_plugin_task(&spec).unwrap();
    let original = q.enqueue_plugin_manual(&run).unwrap();
    spec.generation = 2;
    q.project_plugin_task(&spec).unwrap();
    assert_eq!(
        q.get(original).unwrap().unwrap().status,
        JobStatus::Cancelled
    );
    assert_eq!(q.enqueue_plugin_manual(&run).unwrap(), original);
    run.operation_id = PluginOperationId::new();
    assert!(matches!(
        q.enqueue_plugin_manual(&run),
        Err(JobError::Conflict(_))
    ));
    run.generation = 2;
    let second = q.enqueue_plugin_manual(&run).unwrap();
    spec.enabled = false;
    spec.definition_revision = 2;
    q.project_plugin_task(&spec).unwrap();
    assert_eq!(q.get(second).unwrap().unwrap().status, JobStatus::Cancelled);
    run.operation_id = PluginOperationId::new();
    run.definition_revision = 2;
    assert!(matches!(
        q.enqueue_plugin_manual(&run),
        Err(JobError::Conflict(_))
    ));
    spec.enabled = true;
    spec.definition_revision = 3;
    q.project_plugin_task(&spec).unwrap();
    assert!(matches!(
        q.enqueue_plugin_manual(&run),
        Err(JobError::Conflict(_))
    ));
    run.definition_revision = 3;
    let third = q.enqueue_plugin_manual(&run).unwrap();
    q.close_plugin_task(id, 2, 3).unwrap();
    assert_eq!(q.get(third).unwrap().unwrap().status, JobStatus::Cancelled);
    run.operation_id = PluginOperationId::new();
    assert!(matches!(
        q.enqueue_plugin_manual(&run),
        Err(JobError::Conflict(_))
    ));
}

#[test]
fn round31_periodic_publish_rolls_back_on_seed_failure_and_recreates_only_missing_children() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let q = Queue::open(tmp.path().join("jobs.db")).unwrap();
    let id = PluginTaskBindingId::new();
    let spec = task_spec(id, 1, 2, true, "scheduled");
    q.with_connection(|c| {
        c.execute_batch(
            "CREATE TEMP TRIGGER deny_seed BEFORE INSERT ON jobs
        BEGIN SELECT RAISE(ABORT, 'fixture: seed rejected'); END;",
        )
    })
    .unwrap();
    assert!(matches!(
        q.project_plugin_task(&spec),
        Err(JobError::Sqlite(_))
    ));
    assert!(q.plugin_task_fence(id).unwrap().is_none());
    assert!(
        q.def_for_identity(JobIdentity::plugin_task(id))
            .unwrap()
            .is_none()
    );
    q.with_connection(|c| c.execute_batch("DROP TRIGGER deny_seed"))
        .unwrap();
    let def = q.project_plugin_task(&spec).unwrap().fence.def_id.unwrap();
    let first = q.get_live_child(def).unwrap().unwrap();
    assert_eq!(q.cancel_def_children(def).unwrap(), 1);
    let mut stale = spec.clone();
    stale.definition_revision = 1;
    assert!(!q.project_plugin_task(&stale).unwrap().applied);
    assert!(q.get_live_child(def).unwrap().is_none());
    assert!(!q.project_plugin_task(&spec).unwrap().applied);
    let replacement = q.get_live_child(def).unwrap().unwrap();
    assert_ne!(first.id, replacement.id);
    assert_eq!(q.claim(1000, 4).unwrap()[0].id, replacement.id);
}
