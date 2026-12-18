#[path = "round39_config.rs"]
mod round39_config;
use std::sync::Arc;

use api::plugins::{PluginTaskInvocation, PluginTaskRunner};
use domain::{JobDefId, JobId, SiteId};
use serde_json::Value;
use store::plugins::PluginTaskBinding;

use super::plugin_http_support::{build_state, plugins_fixture::install_cm_checkin};
use super::{HttpEnv, StatusCode, TOKEN, assert_ok, json, req_json};

const PID: &str = "cm.checkin";
#[derive(Default)]
struct Capture(parking_lot::Mutex<Vec<(JobId, Option<SiteId>)>>);

impl PluginTaskRunner for Capture {
    fn run_task(&self, _: &api::ApiState, inv: &PluginTaskInvocation) -> Result<(), String> {
        self.0
            .lock()
            .push((inv.job_id, inv.site.as_ref().map(|s| s.site().id)));
        Ok(())
    }
}

async fn installed() -> (HttpEnv, Arc<Capture>) {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let capture = Arc::new(Capture::default());
    let state = build_state(dir.path()).with_plugin_task_runner(capture.clone());
    let env = HttpEnv {
        _dir: dir,
        app: api::router(state.clone()),
        state,
        member_token: String::new(),
    };
    install_cm_checkin(&env, false, false, false, false).await;
    update(&env, "r31-first", true).await;
    (env, capture)
}

fn binding(env: &HttpEnv) -> PluginTaskBinding {
    env.state
        .store()
        .get_plugin_task_binding(PID, "check-in")
        .unwrap()
        .unwrap()
}

fn def(env: &HttpEnv) -> JobDefId {
    binding(env).job_def_id.unwrap().parse().unwrap()
}

async fn post(env: &HttpEnv, action: &str, key: &str, body: Value) -> Value {
    let rev = binding(env).definition_revision;
    let (status, _, resp) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{PID}/tasks/check-in/{action}"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev}\"")),
                ("idempotency-key", key),
            ],
            Some(body),
        ))
        .await;
    assert_ok(status, &resp, StatusCode::ACCEPTED)
}

async fn update(env: &HttpEnv, key: &str, enabled: bool) {
    post(
        env,
        "update",
        key,
        json!({
            "enabled": enabled, "schedule": { "interval_secs": 600 }, "config": {}
        }),
    )
    .await;
}

fn wait_for_next_run(env: &HttpEnv) -> jobs::Job {
    let id = def(env);
    let writer = env.state.jobs();
    let q = writer.acquire().unwrap();
    let first = q.claim(1000, 1).unwrap().remove(0);
    assert_eq!(first.def_id, Some(id));
    q.succeed(first.id, 1010).unwrap();
    let next = q.get_live_child(id).unwrap().unwrap();
    assert_eq!(next.run_after, 1610);
    next
}

fn current(env: &HttpEnv) -> jobs::Job {
    let id = def(env);
    env.state
        .jobs()
        .acquire()
        .unwrap()
        .get_live_child(id)
        .unwrap()
        .unwrap()
}

async fn tick(env: &HttpEnv) {
    let (st, _, body) = env
        .send(req_json(
            "POST",
            "/api/v1/jobs/tick?now=1010",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_ok(st, &body, StatusCode::OK);
}

async fn task_state(env: &HttpEnv) -> (Option<String>, Option<String>) {
    let task = env
        .state
        .plugins()
        .list_tasks(&env.state, PID, None, None)
        .await
        .unwrap()
        .items
        .pop()
        .unwrap();
    (task.last_job, task.next_run_after)
}

fn job_id(op: &Value) -> JobId {
    op["job_id"].as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn round31_manual_runs_keep_individual_site_input_and_periodic_deadline() {
    let (env, capture) = installed().await;
    let (site_a, site_b) = (env.insert_site("Site A"), env.insert_site("Site B"));
    let before = wait_for_next_run(&env);
    let (_, due) = task_state(&env).await;
    assert!(due.is_some());
    let a_request = json!({"input": {"site_id": site_a}});
    let a = post(&env, "run", "r31-a", a_request.clone()).await;
    let b = post(&env, "run", "r31-b", json!({"input": {"site_id": site_b}})).await;
    let replay_a = post(&env, "run", "r31-a", a_request).await;
    assert_ne!(job_id(&a), job_id(&b));
    assert_eq!(job_id(&replay_a), job_id(&a));
    assert_eq!(
        task_state(&env).await,
        (Some(job_id(&b).to_string()), due.clone())
    );
    assert_eq!(current(&env), before);
    for (i, op) in [&a, &b].into_iter().enumerate() {
        let j = env
            .state
            .jobs()
            .acquire()
            .unwrap()
            .get(job_id(op))
            .unwrap()
            .unwrap();
        assert_eq!(j.def_id, None);
        assert_eq!(j.concurrency_key, before.concurrency_key);
        assert_eq!(j.timeout_secs, before.timeout_secs);
        tick(&env).await;
        assert_eq!(capture.0.lock().len(), i + 1);
    }
    tick(&env).await;
    let (last, after_due) = task_state(&env).await;
    assert_eq!(after_due, due);
    assert!(
        [job_id(&a), job_id(&b)]
            .iter()
            .any(|id| last.as_ref() == Some(&id.to_string()))
    );
    let seen = capture.0.lock();
    assert_eq!(seen.len(), 2);
    assert!(seen.contains(&(job_id(&a), Some(site_a))));
    assert!(seen.contains(&(job_id(&b), Some(site_b))));
    assert_eq!(current(&env), before);
}

#[tokio::test]
async fn round31_periodic_resave_keeps_due_time() {
    let (env, _) = installed().await;
    let before = wait_for_next_run(&env);
    update(&env, "r31-resave", true).await;
    let after = current(&env);
    assert_eq!(after.id, before.id);
    assert_eq!(after.run_after, before.run_after);
    let writer = env.state.jobs();
    let q = writer.acquire().unwrap();
    assert!(q.claim(1010, 1).unwrap().is_empty());
    assert_eq!(q.claim(1610, 1).unwrap()[0].id, before.id);
}

#[tokio::test]
async fn round31_manual_old_input_not_executed_after_task_reenabled() {
    let (env, capture) = installed().await;
    let old = env.insert_site("Old");
    let before = wait_for_next_run(&env);
    let run = post(
        &env,
        "run",
        "r31-obsolete",
        json!({"input":{"site_id":old}}),
    )
    .await;
    let saved = env
        .state
        .jobs()
        .acquire()
        .unwrap()
        .get(job_id(&run))
        .unwrap()
        .unwrap();
    update(&env, "r31-off", false).await;
    update(&env, "r31-on", true).await;
    assert_ne!(current(&env).id, before.id);
    api::plugins::run_task_job(&env.state, &saved).unwrap();
    assert!(capture.0.lock().is_empty());
    tick(&env).await;
    assert_eq!(capture.0.lock().len(), 1);
    assert!(capture.0.lock().iter().all(|(_, site)| site.is_none()));
}

#[tokio::test]
async fn round31_manual_behind_running_periodic_is_serial_and_never_a_follow_up() {
    let (env, capture) = installed().await;
    let site = env.insert_site("While running");
    let writer = env.state.jobs();
    let running = writer.acquire().unwrap().claim(1000, 1).unwrap().remove(0);
    let manual = post(
        &env,
        "run",
        "r31-queued",
        json!({"input": {"site_id": site}}),
    )
    .await;
    assert_eq!(current(&env).id, running.id);
    assert!(writer.acquire().unwrap().claim(1000, 2).unwrap().is_empty());
    writer.acquire().unwrap().succeed(running.id, 1010).unwrap();
    let next = current(&env);
    assert_eq!(next.run_after, 1610);
    tick(&env).await;
    assert_eq!(*capture.0.lock(), vec![(job_id(&manual), Some(site))]);
    assert_eq!(current(&env), next);
}

fn remove_result_trigger(env: &HttpEnv) {
    env.state
        .store()
        .with_writer(store::Db::App, |c| {
            c.execute_batch("DROP TRIGGER fail_task_ack")?;
            Ok(())
        })
        .unwrap();
}

async fn lose_ack(env: &HttpEnv) -> (uuid::Uuid, JobId) {
    let b = binding(env);
    let store = env.state.store();
    store
        .with_writer(store::Db::App, |c| {
            c.execute_batch(
                "CREATE TEMP TRIGGER fail_task_ack BEFORE UPDATE OF state ON plugin_operations
                         WHEN NEW.kind='task-run' AND NEW.state='succeeded'
                         BEGIN SELECT RAISE(FAIL, 'fixture: task ack lost'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    let (st, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{PID}/tasks/check-in/run"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{}\"", b.definition_revision)),
                ("idempotency-key", "lost-ack"),
            ],
            Some(json!({"input": {}})),
        ))
        .await;
    remove_result_trigger(env);
    assert!(st.is_server_error(), "{st} {body:?}");
    let op = store
        .unresolved_plugin_commands(None, None)
        .unwrap()
        .into_iter()
        .find(|c| c.operation.kind == "task-run")
        .unwrap()
        .operation;
    let jobs = env
        .state
        .jobs()
        .acquire()
        .unwrap()
        .jobs_for_identity(
            jobs::JobIdentity::plugin_task(domain::PluginTaskBindingId::from_uuid(b.binding_id)),
            20,
        )
        .unwrap();
    let manual: Vec<_> = jobs.iter().filter(|j| j.def_id.is_none()).collect();
    assert_eq!(manual.len(), 1);
    (op.operation_id, manual[0].id)
}

#[tokio::test]
async fn round31_manual_replay_recovers_lost_ack_without_duplicate() {
    let (env, capture) = installed().await;
    let before = wait_for_next_run(&env);
    let (op_id, dispatched) = lose_ack(&env).await;
    let replay = post(&env, "run", "lost-ack", json!({"input": {}})).await;
    assert_eq!(replay["operation_id"], op_id.to_string());
    assert_eq!(replay["state"], "succeeded");
    assert_eq!(job_id(&replay), dispatched);
    tick(&env).await;
    tick(&env).await;
    assert_eq!(*capture.0.lock(), vec![(dispatched, None)]);
    assert_eq!(current(&env), before);
}

#[tokio::test]
async fn round31_manual_lost_ack_after_pruning_and_restart_does_not_redeliver() {
    let (env, _) = installed().await;
    let before = wait_for_next_run(&env);
    let (op_id, dispatched) = lose_ack(&env).await;
    {
        let writer = env.state.jobs();
        let q = writer.acquire().unwrap();
        assert_eq!(q.claim(1010, 1).unwrap()[0].id, dispatched);
        q.succeed(dispatched, 1010).unwrap();
        q.prune_terminal_jobs(2000, 100, false).unwrap();
        assert!(q.get(dispatched).unwrap().is_none());
    }
    let HttpEnv {
        _dir, state, app, ..
    } = env;
    drop((state, app));
    let state = build_state(_dir.path());
    api::plugins::recover_startup(&state).unwrap();
    api::plugins::recover_startup(&state).unwrap();
    let op = state.plugins().get_operation(&state, op_id).await.unwrap();
    assert_eq!(op.state, store::plugins::PluginOperationState::Succeeded);
    assert_eq!(op.job_id.unwrap(), dispatched.to_string());
    let writer = state.jobs();
    let q = writer.acquire().unwrap();
    assert!(q.claim(1010, 1).unwrap().is_empty());
    assert_eq!(
        q.get_live_child(before.def_id.unwrap()).unwrap().unwrap(),
        before
    );
}

#[tokio::test]
async fn round31_manual_fresh_binding_never_persists_the_override_or_a_timer() {
    let (env, capture) = installed().await;
    let site = env.insert_site("First request");
    let old = binding(&env);
    env.state
        .jobs()
        .acquire()
        .unwrap()
        .delete_def(jobs::JobIdentity::plugin_task(
            domain::PluginTaskBindingId::from_uuid(old.binding_id),
        ))
        .unwrap();
    env.state
        .store()
        .with_writer(store::Db::App, |c| {
            c.execute(
                "DELETE FROM plugin_task_bindings WHERE binding_id=?1",
                [old.binding_id.to_string()],
            )?;
            Ok(())
        })
        .unwrap();
    let req = || {
        req_json(
            "POST",
            &format!("/api/v1/plugins/{PID}/tasks/check-in/run"),
            Some(TOKEN),
            &[("if-match", "\"0\""), ("idempotency-key", "first-use")],
            Some(json!({"input": {"site_id": site}})),
        )
    };
    let (st, _, body) = env.send(req()).await;
    let op = assert_ok(st, &body, StatusCode::ACCEPTED);
    let (st, _, body) = env.send(req()).await;
    let again = assert_ok(st, &body, StatusCode::ACCEPTED);
    assert_eq!(job_id(&op), job_id(&again));
    let first = binding(&env);
    assert_eq!(first.definition.interval_secs, None);
    assert_eq!(first.definition.public_config, json!({}));
    assert_eq!(
        task_state(&env).await,
        (Some(job_id(&op).to_string()), None)
    );
    tick(&env).await;
    tick(&env).await;
    assert_eq!(*capture.0.lock(), vec![(job_id(&op), Some(site))]);
    assert_eq!(
        task_state(&env).await,
        (Some(job_id(&op).to_string()), None)
    );
    let def_id = def(&env);
    assert!(
        env.state
            .jobs()
            .acquire()
            .unwrap()
            .get_live_child(def_id)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn round31_periodic_resave_replay_after_projection_ack_loss_preserves_retry() {
    let (env, _) = installed().await;
    let retry = {
        let writer = env.state.jobs();
        let q = writer.acquire().unwrap();
        let first = q.claim(1000, 1).unwrap().remove(0);
        q.fail(first.id, 1010, "transient").unwrap()
    };
    let b = binding(&env);
    env.state.store().with_writer(store::Db::App, |c| {
        c.execute_batch("CREATE TEMP TRIGGER fail_projection_ack BEFORE UPDATE OF projection_revision ON plugin_task_bindings
            BEGIN SELECT RAISE(FAIL, 'fixture: projection ack lost'); END;")?;
        Ok(())
    }).unwrap();
    update(&env, "r31-retry", true).await;
    assert!(binding(&env).projection_pending());
    env.state
        .store()
        .with_writer(store::Db::App, |c| {
            c.execute_batch("DROP TRIGGER fail_projection_ack")?;
            Ok(())
        })
        .unwrap();
    api::plugins::recover_startup(&env.state).unwrap();
    let after = binding(&env);
    assert!(!after.projection_pending());
    assert_eq!(after.binding_id, b.binding_id);
    let actual = current(&env);
    assert_eq!(
        (actual.id, actual.run_after, actual.attempt),
        (retry.id, retry.run_after, retry.attempt)
    );
}

#[tokio::test]
async fn round31_manual_reconcile_cancel_after_dispatch_uses_the_committed_job() {
    let (env, _) = installed().await;
    let before = wait_for_next_run(&env);
    let (id, job) = lose_ack(&env).await;
    let store = env.state.store();
    let op = store.plugin_command_status(id).unwrap().unwrap().operation;
    let cancelled = store
        .cancel_plugin_operation_admin(id, op.revision, 1010)
        .unwrap();
    assert_eq!(
        cancelled.state,
        store::plugins::PluginOperationState::Unknown
    );
    api::plugins::reconcile_pending(&env.state, 1010).unwrap();
    let replay = post(&env, "run", "lost-ack", json!({"input": {}})).await;
    assert_eq!(replay["state"], "succeeded");
    assert_eq!(job_id(&replay), job);
    assert_eq!(current(&env), before);
}

#[tokio::test]
async fn round31_manual_rejected_receipt_prevents_late_retry_without_a_job() {
    let (env, capture) = installed().await;
    let before = wait_for_next_run(&env);
    let writer = env.state.jobs();
    writer.acquire().unwrap().with_connection(|c| {
        c.execute_batch(
            "CREATE TEMP TRIGGER deny_manual_receipt BEFORE INSERT ON plugin_operation_receipts
            BEGIN SELECT RAISE(ABORT, 'fixture: no receipt commit'); END;",
        )
        .unwrap();
    });
    let (st, _, _) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{PID}/tasks/check-in/run"),
            Some(TOKEN),
            &[
                (
                    "if-match",
                    &format!("\"{}\"", binding(&env).definition_revision),
                ),
                ("idempotency-key", "denied-receipt"),
            ],
            Some(json!({"input":{}})),
        ))
        .await;
    writer
        .acquire()
        .unwrap()
        .with_connection(|c| c.execute_batch("DROP TRIGGER deny_manual_receipt").unwrap());
    assert!(st.is_server_error());
    api::plugins::reconcile_pending(&env.state, 1010).unwrap();
    let replay = post(&env, "run", "denied-receipt", json!({"input":{}})).await;
    assert_eq!(replay["state"], "failed");
    assert!(replay["job_id"].is_null());
    tick(&env).await;
    assert!(capture.0.lock().is_empty());
    assert_eq!(current(&env), before);
}

#[tokio::test]
async fn round31_periodic_dormant_edits_during_activation_do_not_close_the_new_generation() {
    use store::plugins::{PluginLifecycle, PluginLifecycleObservation};
    for success in [false, true] {
        let (env, _) = installed().await;
        env.disable_plugin(PID, env.get_plugin_rev(PID).await, "stop-for-edit")
            .await;
        let store = env.state.store();
        let enabling = store
            .begin_plugin_enable_checked(PID, env.get_plugin_rev(PID).await, uuid::Uuid::new_v4())
            .unwrap()
            .plugin;
        assert_eq!(enabling.lifecycle, PluginLifecycle::Enabling);
        update(&env, "dormant-edit", false).await;
        let saved = binding(&env);
        assert!(saved.projection_pending());
        assert_eq!(saved.generation, enabling.generation);
        store
            .finalize_plugin_lifecycle_checked(
                &PluginLifecycleObservation {
                    plugin_id: enabling.plugin_id,
                    operation_id: enabling.active_operation_id.unwrap(),
                    revision: enabling.revision,
                    generation: enabling.generation,
                    workers_exited: true,
                    unknown_effects_reconciled: true,
                    validation_succeeded: success,
                },
                None,
            )
            .unwrap();
        api::plugins::reconcile_pending(&env.state, 1000).unwrap();
        assert!(!binding(&env).projection_pending());
        let id = domain::PluginTaskBindingId::from_uuid(saved.binding_id);
        let fence = env
            .state
            .jobs()
            .acquire()
            .unwrap()
            .plugin_task_fence(id)
            .unwrap()
            .unwrap();
        assert_eq!(fence.closed, !success);
        if success {
            update(&env, "after-activation", true).await;
            assert_eq!(current(&env).status, jobs::JobStatus::Queued);
        }
    }
}

#[tokio::test]
async fn round31_periodic_generic_run_cannot_bypass_plugin_dispatch_or_advance_timer() {
    let (env, capture) = installed().await;
    let before = wait_for_next_run(&env);
    let (status, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/jobs/{}/run", def(&env)),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    super::assert_err(status, &body, StatusCode::CONFLICT, "job.use_plugin_tasks");
    assert_eq!(current(&env), before);
    tick(&env).await;
    assert!(capture.0.lock().is_empty());
    assert_eq!(current(&env), before);
}

#[tokio::test]
async fn round31_manual_direct_operation_reconcile_uses_the_same_dispatch_proof() {
    let (env, _) = installed().await;
    let before = wait_for_next_run(&env);
    let (op, dispatched) = lose_ack(&env).await;
    let current_op =
        api::plugins::reconcile_operation(&env.state, domain::PluginOperationId::from_uuid(op))
            .unwrap()
            .unwrap();
    assert_eq!(
        current_op.state,
        store::plugins::PluginOperationState::Succeeded
    );
    let replay = post(&env, "run", "lost-ack", json!({"input": {}})).await;
    assert_eq!(job_id(&replay), dispatched);
    assert_eq!(current(&env), before);
}

#[tokio::test]
async fn round31_manual_only_schedule_can_be_stopped_and_restored_explicitly() {
    let (env, capture) = installed().await;
    let before = binding(&env);
    let (st, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{PID}/tasks/check-in/update"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{}\"", before.definition_revision)),
                ("idempotency-key", "r31-missing-interval"),
            ],
            Some(json!({"enabled":true,"schedule":{},"config":{}})),
        ))
        .await;
    super::assert_err(st, &body, StatusCode::BAD_REQUEST, "request.invalid");
    assert_eq!(
        binding(&env).definition_revision,
        before.definition_revision
    );
    let id = def(&env);
    for (key, enabled) in [("manual", true), ("paused", false), ("restored", true)] {
        post(
            &env,
            "update",
            key,
            json!({
                "enabled": enabled, "schedule": { "interval_secs": null }, "config": {}
            }),
        )
        .await;
        let saved = binding(&env);
        assert_eq!(saved.definition.enabled, enabled);
        assert_eq!(saved.definition.interval_secs, None);
        assert_eq!(task_state(&env).await.1, None);
        assert!(
            env.state
                .jobs()
                .acquire()
                .unwrap()
                .get_live_child(id)
                .unwrap()
                .is_none()
        );
        if !enabled {
            let (st, _, _) = env
                .send(req_json(
                    "POST",
                    &format!("/api/v1/plugins/{PID}/tasks/check-in/run"),
                    Some(TOKEN),
                    &[
                        ("if-match", &format!("\"{}\"", saved.definition_revision)),
                        ("idempotency-key", "r31-paused-run"),
                    ],
                    Some(json!({})),
                ))
                .await;
            assert_eq!(st, StatusCode::CONFLICT);
        }
    }
    let op = post(&env, "run", "r31-restored-run", json!({})).await;
    tick(&env).await;
    tick(&env).await;
    assert_eq!(*capture.0.lock(), vec![(job_id(&op), None)]);
    assert_eq!(task_state(&env).await.1, None);
}

#[tokio::test]
async fn round31_periodic_claim_cannot_start_under_a_new_task_revision() {
    let (env, capture) = installed().await;
    let writer = env.state.jobs();
    let old = writer.acquire().unwrap().claim(1000, 1).unwrap().remove(0);
    assert_eq!(old.def_id, Some(def(&env)));
    update(&env, "r31-old-off", false).await;
    update(&env, "r31-new-on", true).await;
    api::plugins::run_task_job(&env.state, &old).unwrap();
    assert!(capture.0.lock().is_empty(), "old claim ran after re-enable");
    writer.acquire().unwrap().succeed(old.id, 1010).unwrap();
    let next = current(&env);
    assert_eq!(next.run_after, 1610);
    let new = writer.acquire().unwrap().claim(1610, 1).unwrap().remove(0);
    assert_eq!(new.id, next.id);
    api::plugins::run_task_job(&env.state, &new).unwrap();
    assert_eq!(*capture.0.lock(), vec![(next.id, None)]);
}

#[tokio::test]
async fn manual_receipts_keep_their_exact_dispatched_job_after_pruning() {
    let (env, _) = installed().await;
    wait_for_next_run(&env);
    let first = post(&env, "run", "receipt-first", json!({"input": {}})).await;
    let first_job = job_id(&first);
    {
        let writer = env.state.jobs();
        let queue = writer.acquire().unwrap();
        assert_eq!(queue.claim(1010, 1).unwrap()[0].id, first_job);
        queue.succeed(first_job, 1010).unwrap();
        queue.prune_terminal_jobs(2000, 100, false).unwrap();
        assert!(queue.get(first_job).unwrap().is_none());
    }
    let second = post(&env, "run", "receipt-second", json!({"input": {}})).await;
    assert_ne!(first["job_id"], second["job_id"]);
    let path = format!("/api/v1/plugins/{PID}/tasks/check-in/receipts");
    let mut cursor = None;
    let mut receipts = Vec::new();
    loop {
        let url = match &cursor {
            None => format!("{path}?limit=1"),
            Some(cursor) => format!("{path}?limit=1&cursor={cursor}"),
        };
        let (status, _, body) = env
            .send(req_json("GET", &url, Some(TOKEN), &[], None))
            .await;
        let (items, next) = super::assert_paged(status, &body);
        assert_eq!(items.len(), 1, "missing task receipt, response: {body}");
        receipts.extend(items.iter().cloned());
        assert!(receipts.len() <= 3, "receipt paging did not advance");
        cursor = next;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(receipts.len(), 3);
    for operation in [&first, &second] {
        let receipt = receipts
            .iter()
            .find(|r| r["operation_id"] == operation["operation_id"])
            .unwrap();
        assert_eq!(receipt["state"], "succeeded");
        assert_eq!(receipt["phase"], "dispatched");
        assert_eq!(receipt["job_id"], operation["job_id"], "{receipt}");
    }
    let updated = receipts
        .iter()
        .find(|r| r["phase"] == "task-updated")
        .unwrap();
    assert!(updated["job_id"].is_null());
}

#[tokio::test]
async fn round34_generic_cancel_preserves_plugin_due_time() {
    let (env, capture) = installed().await;
    let before = wait_for_next_run(&env);
    let (status, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/jobs/{}/cancel", def(&env)),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    super::assert_err(status, &body, StatusCode::CONFLICT, "job.use_plugin_tasks");
    tick(&env).await;
    assert_eq!(current(&env), before);
    assert!(capture.0.lock().is_empty());
}

#[tokio::test]
async fn round35_keep_manual_check_in_on_config_save_and_replay() {
    let (env, _) = installed().await;
    post(
        &env,
        "update",
        "r35-manual",
        json!({"enabled":true,"schedule":{"interval_secs":null},"config":{}}),
    )
    .await;
    env.disable_plugin(PID, env.get_plugin_rev(PID).await, "r35-disable")
        .await;
    let before = binding(&env);
    assert_eq!(before.definition.interval_secs, None);
    let path = format!("/api/v1/plugins/{PID}/config");
    let (status, _, body) = env
        .send(req_json("GET", &path, Some(TOKEN), &[], None))
        .await;
    let cfg = assert_ok(status, &body, StatusCode::OK);
    let revision = format!("\"{}\"", cfg["revision"]);
    for _ in 0..2 {
        let (status, _, body) = env
            .send(req_json(
                "PUT",
                &path,
                Some(TOKEN),
                &[("if-match", &revision), ("idempotency-key", "r35-config")],
                Some(json!({"schema_revision":cfg["schema_revision"],"values":cfg["values"],"expected_tasks":cfg["tasks"]})),
            ))
            .await;
        let saved = assert_ok(status, &body, StatusCode::OK);
        let after = binding(&env);
        assert_eq!(after.definition.interval_secs, None);
        assert_eq!(after.binding_id, before.binding_id);
        assert_eq!(after.definition_revision, before.definition_revision);
        assert!(saved.get("task_revision_change").is_none());
    }
}
