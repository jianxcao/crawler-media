use super::*;
use serde_json::json;

#[tokio::test]
async fn disable_rejects_rebound_task() {
    let tmp = tempfile::tempdir().unwrap();
    let state = build_state(tmp.path());
    let pid = "org.example.disable-rebound";
    let original = setup_enabled_sync(&state, pid).await;
    let plugin = state.plugins().get_plugin(&state, pid).await.unwrap();
    let queued = submit_command(
        &state,
        pid,
        "disable-rebound",
        "schedule.disable",
        json!({"handle": "sync", "revision": original.definition_revision}),
        plugin.revision,
    )
    .await
    .unwrap();
    assert_eq!(queued.state, PluginOperationState::Queued);

    let replacement = uuid::Uuid::new_v4();
    state
        .store()
        .with_writer(store::Db::App, |conn| {
            conn.execute(
                "UPDATE plugin_task_bindings SET binding_id=?1,job_def_id=NULL WHERE binding_id=?2",
                [replacement.to_string(), original.binding_id.to_string()],
            )?;
            Ok(())
        })
        .unwrap();

    drain_ticks(&state).await;
    let operation = state
        .plugins()
        .get_operation(&state, queued.operation_id)
        .await
        .unwrap();
    let after = task_binding(&state, pid);
    assert_eq!(after.binding_id, replacement);
    assert!(after.definition.enabled);
    assert_eq!(after.definition_revision, original.definition_revision);
    assert_eq!(operation.state, PluginOperationState::Rejected);
    assert_eq!(operation.phase, "binding-conflict");
}

#[tokio::test]
async fn disable_rejects_future_revision_at_accept() {
    let tmp = tempfile::tempdir().unwrap();
    let state = build_state(tmp.path());
    let pid = "org.example.disable-future";
    let original = setup_enabled_sync(&state, pid).await;
    let plugin = state.plugins().get_plugin(&state, pid).await.unwrap();
    for (i, handle) in ["sync".to_owned(), original.binding_id.to_string()]
        .into_iter()
        .enumerate()
    {
        let result = submit_command(
            &state,
            pid,
            &format!("disable-future-{i}"),
            "schedule.disable",
            json!({"handle": handle, "revision": original.definition_revision + 1}),
            plugin.revision,
        )
        .await;
        assert_eq!(result.unwrap_err().status_and_code().0, 409);
    }
    update_task(
        &state,
        pid,
        "disable-update",
        true,
        Some(3600),
        json!({"action":"sync"}),
        original.definition_revision,
    )
    .await
    .unwrap();
    drain_ticks(&state).await;
    let after = task_binding(&state, pid);
    assert_eq!(after.definition.interval_secs, Some(3600));
    assert!(after.definition.enabled);
    assert_eq!(job_def_enabled(&state, &after), Some(true));
}

fn interval_package(pid: &str, interval: serde_json::Value) -> Vec<u8> {
    let manifest = plugin_p1c_support::pkg::task_manifest_with_options(pid, "1.0.0", 1, false, &[]);
    let schema = json!({
        "type":"object","additionalProperties":false,
        "properties":{"label":{"type":"string"},"interval_secs":interval}
    })
    .to_string();
    let task_schema =
        json!({"type":"object","additionalProperties":false,"properties":{}}).to_string();
    plugin_p1c_support::pkg::build_stored_zip(&[
        ("plugin.toml", manifest.as_bytes()),
        ("schemas/config.schema.json", schema.as_bytes()),
        ("schemas/task.schema.json", task_schema.as_bytes()),
        (
            "components/worker.wasm",
            plugin_p1c_support::pkg::task_wasm(),
        ),
    ])
}

fn interval_config_package(pid: &str) -> Vec<u8> {
    interval_package(pid, json!({"type":"integer","minimum":60,"maximum":86400}))
}

fn schema_package(pid: &str, schema: serde_json::Value) -> Vec<u8> {
    let manifest = plugin_p1c_support::pkg::task_manifest_with_options(pid, "1.0.0", 1, false, &[]);
    let schema = schema.to_string();
    let task_schema =
        json!({"type":"object","additionalProperties":false,"properties":{}}).to_string();
    plugin_p1c_support::pkg::build_stored_zip(&[
        ("plugin.toml", manifest.as_bytes()),
        ("schemas/config.schema.json", schema.as_bytes()),
        ("schemas/task.schema.json", task_schema.as_bytes()),
        (
            "components/worker.wasm",
            plugin_p1c_support::pkg::task_wasm(),
        ),
    ])
}

async fn try_save_config(
    state: &api::ApiState,
    pid: &str,
    key: &str,
    view: PluginConfigView,
    values: serde_json::Value,
) -> Result<PluginConfigView, PluginServiceError> {
    let (idempotency_key, request) = req_ctx("PUT", &format!("/plugins/{pid}/config"), key, 5);
    state
        .plugins()
        .update_config(
            state,
            pid,
            UpdateConfigInput {
                expected_tasks: view.tasks,
                actor_user_id: admin_id(),
                schema_revision: view.schema_revision,
                values,
                expected_revision: view.revision,
                idempotency_key,
                request,
            },
        )
        .await
}

async fn save_config(
    state: &api::ApiState,
    pid: &str,
    key: &str,
    view: PluginConfigView,
    values: serde_json::Value,
) -> PluginConfigView {
    try_save_config(state, pid, key, view, values)
        .await
        .unwrap()
}

#[tokio::test]
async fn config_reload_and_unrelated_save_preserve_live_task_interval() {
    let tmp = tempfile::tempdir().unwrap();
    let state = build_state(tmp.path());
    let pid = "org.example.interval-config";
    upload_and_install(&state, interval_config_package(pid), vec![]).await;
    let original = state.plugins().get_config(&state, pid).await.unwrap();
    save_config(
        &state,
        pid,
        "interval-config-initial",
        original,
        json!({"label":"before","interval_secs":600}),
    )
    .await;
    let before = task_binding(&state, pid);
    assert_eq!(before.definition.interval_secs, Some(600));
    update_task(
        &state,
        pid,
        "interval-task-edit",
        false,
        Some(3600),
        json!({}),
        before.definition_revision,
    )
    .await
    .unwrap();
    let changed = task_binding(&state, pid);

    let reloaded = state.plugins().get_config(&state, pid).await.unwrap();
    assert_eq!(reloaded.values["interval_secs"], 3600);
    let mut values = reloaded.values.clone();
    values["label"] = json!("after");
    let saved = save_config(&state, pid, "interval-config-unrelated", reloaded, values).await;
    assert_eq!(saved.values["label"], "after");
    assert!(saved.task_revision_change.is_none());
    let untouched = task_binding(&state, pid);
    assert_eq!(untouched.definition_revision, changed.definition_revision);
    assert_eq!(untouched.definition.interval_secs, Some(3600));

    let mut values = saved.values.clone();
    values["interval_secs"] = json!(900);
    let rescheduled = save_config(&state, pid, "interval-config-edit", saved, values).await;
    assert_eq!(rescheduled.values["interval_secs"], 900);
    assert!(rescheduled.task_revision_change.is_some());
    assert_eq!(
        task_binding(&state, pid).definition.interval_secs,
        Some(900)
    );
}

async fn disable_plugin_req(
    state: &api::ApiState,
    pid: &str,
    expected_revision: i64,
    key: &str,
) -> Result<OperationAdminView, PluginServiceError> {
    let (idempotency_key, request) = req_ctx("POST", &format!("/plugins/{pid}/disable"), key, 6);
    state
        .plugins()
        .disable_plugin(
            state,
            pid,
            DisablePluginInput {
                actor_user_id: admin_id(),
                reason: None,
                expected_revision,
                idempotency_key,
                request,
            },
        )
        .await
}

async fn assert_interrupted_local_schedule_drains(kind: &str, payload: serde_json::Value) {
    let tmp = tempfile::tempdir().unwrap();
    let state = build_state(tmp.path());
    let pid = "org.example.schedule-drain";
    let orig = setup_enabled_sync(&state, pid).await;
    let plugin = state.plugins().get_plugin(&state, pid).await.unwrap();
    let payload = if kind == "schedule.disable" {
        json!({"handle":"sync","revision":orig.definition_revision})
    } else {
        payload
    };
    let queued = submit_command(&state, pid, "drain-target", kind, payload, plugin.revision)
        .await
        .unwrap();
    let claim = state
        .store()
        .claim_plugin_command(
            queued.operation_id,
            queued.revision,
            queued.generation,
            0,
            10,
        )
        .unwrap();
    let disabled = disable_plugin_req(&state, pid, plugin.revision, "stop")
        .await
        .unwrap();
    assert_eq!(disabled.state, PluginOperationState::Succeeded);
    drop(state);

    let state = build_state(tmp.path());
    recover_startup(&state).unwrap();
    drain_ticks(&state).await;
    recover_startup(&state).unwrap();
    drain_ticks(&state).await;
    let op = state
        .plugins()
        .get_operation(&state, queued.operation_id)
        .await
        .unwrap();
    let plugin = state.plugins().get_plugin(&state, pid).await.unwrap();
    assert!(
        op.state.is_terminal(),
        "kind={kind} op={:?} phase={} lifecycle={:?}",
        op.state,
        op.phase,
        plugin.lifecycle
    );
    assert_eq!(op.state, PluginOperationState::Cancelled);
    assert_eq!(plugin.lifecycle, store::plugins::PluginLifecycle::Disabled);
    let after = task_binding(&state, pid);
    assert!(!after.definition.enabled);
    assert_eq!(after.definition.interval_secs, Some(600));
    let late = state.store().record_plugin_command_outcome(
        &claim,
        &store::plugins::PluginCommandOutcome {
            state: PluginOperationState::Succeeded,
            phase: "late".into(),
            next_run_at: None,
            result: None,
            effect: store::plugins::PluginEffectObservation::Confirmed,
        },
    );
    assert!(
        late.is_err(),
        "stale worker must not overwrite cancelled op"
    );
}

#[tokio::test]
async fn interrupted_local_schedule_does_not_block_disable() {
    assert_interrupted_local_schedule_drains("schedule.disable", json!({})).await;
    assert_interrupted_local_schedule_drains(
        "schedule.set",
        json!({"task_id":"sync","enabled":true,"interval_secs":900}),
    )
    .await;
}

#[tokio::test]
async fn schedule_command_atomic_commit_fault_rollback_and_commit_wins() {
    let tmp = tempfile::tempdir().unwrap();
    let state = build_state(tmp.path());
    let pid = "org.example.schedule-atomic";
    let orig = setup_enabled_sync(&state, pid).await;
    let plugin = state.plugins().get_plugin(&state, pid).await.unwrap();
    let queued = submit_command(
        &state,
        pid,
        "atomic-fault",
        "schedule.set",
        json!({"task_id":"sync","enabled":true,"interval_secs":1200}),
        plugin.revision,
    )
    .await
    .unwrap();
    let claim = state
        .store()
        .claim_plugin_command(
            queued.operation_id,
            queued.revision,
            queued.generation,
            0,
            10,
        )
        .unwrap();
    state
        .store()
        .with_writer(store::Db::App, |conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_receipt BEFORE INSERT ON plugin_operation_results
                 BEGIN SELECT RAISE(ABORT, 'injected receipt fault'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    let plugin_rec = state.store().get_plugin(pid).unwrap().unwrap();
    let mut def = orig.definition.clone();
    def.interval_secs = Some(1200);
    assert!(
        state
            .store()
            .commit_schedule_command(&claim, &plugin_rec, "sync", &def)
            .is_err()
    );
    let after_fault = task_binding(&state, pid);
    assert_eq!(
        after_fault.definition.interval_secs,
        orig.definition.interval_secs
    );
    assert_eq!(after_fault.definition_revision, orig.definition_revision);
    let status = state
        .store()
        .plugin_command_status(queued.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(status.operation.state, PluginOperationState::Running);

    state
        .store()
        .with_writer(store::Db::App, |conn| {
            conn.execute_batch("DROP TRIGGER fail_receipt;")?;
            Ok(())
        })
        .unwrap();
    let (committed, saved) = state
        .store()
        .commit_schedule_command(&claim, &plugin_rec, "sync", &def)
        .unwrap();
    assert_eq!(committed.state, PluginOperationState::Succeeded);
    assert_eq!(saved.definition.interval_secs, Some(1200));
    assert!(
        !state
            .store()
            .pending_plugin_task_sync(None, Some(10))
            .unwrap()
            .is_empty()
    );

    // Commit-wins: subsequent disable and recovery must preserve Succeeded.
    let disabled = disable_plugin_req(&state, pid, plugin.revision, "stop-after-commit")
        .await
        .unwrap();
    assert_eq!(disabled.state, PluginOperationState::Succeeded);
    recover_startup(&state).unwrap();
    drain_ticks(&state).await;
    let op = state
        .plugins()
        .get_operation(&state, queued.operation_id)
        .await
        .unwrap();
    assert_eq!(op.state, PluginOperationState::Succeeded);
    let after = task_binding(&state, pid);
    assert!(!after.definition.enabled);
    assert_eq!(after.definition.interval_secs, Some(1200));
}

#[tokio::test]
async fn schedule_command_rebound_commit_rejected_and_jobs_busy_defers_sync() {
    let tmp = tempfile::tempdir().unwrap();
    let state = build_state(tmp.path());
    let pid = "org.example.schedule-rebound-busy";
    let orig = setup_enabled_sync(&state, pid).await;
    let plugin = state.plugins().get_plugin(&state, pid).await.unwrap();

    // 1. Rebound binding between claim and commit is rejected without modifying replacement.
    let queued = submit_command(
        &state,
        pid,
        "rebound-commit",
        "schedule.set",
        json!({"task_id":"sync","enabled":true,"interval_secs":1500}),
        plugin.revision,
    )
    .await
    .unwrap();
    let claim = state
        .store()
        .claim_plugin_command(
            queued.operation_id,
            queued.revision,
            queued.generation,
            0,
            10,
        )
        .unwrap();
    let replacement = uuid::Uuid::new_v4();
    state
        .store()
        .with_writer(store::Db::App, |conn| {
            conn.execute(
                "UPDATE plugin_task_bindings SET binding_id=?1,job_def_id=NULL WHERE binding_id=?2",
                [replacement.to_string(), orig.binding_id.to_string()],
            )?;
            Ok(())
        })
        .unwrap();
    let plugin_rec = state.store().get_plugin(pid).unwrap().unwrap();
    let mut def = orig.definition.clone();
    def.interval_secs = Some(1500);
    assert!(matches!(
        state
            .store()
            .commit_schedule_command(&claim, &plugin_rec, "sync", &def),
        Err(store::StoreError::Plugin(
            store::plugins::PluginError::Conflict
        ))
    ));
    let rebound = task_binding(&state, pid);
    assert_eq!(rebound.binding_id, replacement);
    assert_eq!(rebound.definition.interval_secs, Some(600));
    state
        .store()
        .record_plugin_command_outcome(
            &claim,
            &store::plugins::PluginCommandOutcome {
                state: PluginOperationState::Rejected,
                phase: "binding-conflict".into(),
                next_run_at: None,
                result: None,
                effect: store::plugins::PluginEffectObservation::NoEffect,
            },
        )
        .unwrap();

    // 2. Jobs busy during run_command_job still commits App atomically and leaves pending sync.
    let busy_op = submit_command(
        &state,
        pid,
        "jobs-busy-sync",
        "schedule.set",
        json!({"task_id":"sync","enabled":true,"interval_secs":1800}),
        plugin.revision,
    )
    .await
    .unwrap();
    let jobs = state.jobs();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _guard = jobs.acquire().unwrap();
        held_tx.send(()).unwrap();
        release_rx.recv().unwrap();
    });
    held_rx.recv().unwrap();
    let fake_job = jobs::Job {
        id: domain::JobId::new(),
        def_id: None,
        periodic_task_claim: None,
        kind: jobs::JobKind::PluginCommand,
        scope: jobs::JobScope::PluginOperation(domain::PluginOperationId::from_uuid(
            busy_op.operation_id,
        )),
        payload: "{}".into(),
        status: jobs::JobStatus::Running,
        attempt: 1,
        run_after: 0,
        started_at: Some(20),
        finished_at: None,
        error: None,
        progress: None,
        concurrency_key: None,
        timeout_secs: Some(60),
    };
    api::plugins::run_command_job(&state, &fake_job).unwrap();
    release_tx.send(()).unwrap();
    holder.join().unwrap();
    let committed = state
        .plugins()
        .get_operation(&state, busy_op.operation_id)
        .await
        .unwrap();
    assert_eq!(committed.state, PluginOperationState::Succeeded);
    let after = task_binding(&state, pid);
    assert_eq!(after.definition.interval_secs, Some(1800));
    assert!(after.projection_pending());
    drain_ticks(&state).await;
    assert!(!task_binding(&state, pid).projection_pending());
}

#[tokio::test]
async fn default_is_not_an_interval_edit() {
    let tmp = tempfile::tempdir().unwrap();
    let state = build_state(tmp.path());
    let pid = "org.example.narrow";
    let narrow = json!({"type":"integer","minimum":3600,"default":86400,"maximum":86400});
    upload_and_install(&state, interval_package(pid, narrow), vec![]).await;
    let before = task_binding(&state, pid);
    update_task(
        &state,
        pid,
        "manual-600",
        false,
        Some(600),
        json!({}),
        before.definition_revision,
    )
    .await
    .unwrap();
    let before = task_binding(&state, pid);
    let current = state.plugins().get_config(&state, pid).await.unwrap();
    assert_eq!(current.values["interval_secs"], 86400);
    let saved = save_config(
        &state,
        pid,
        "change-label",
        current,
        json!({"label":"Test"}),
    )
    .await;
    let after = task_binding(&state, pid);
    assert_eq!(after.definition.interval_secs, Some(600));
    assert_eq!(after.definition_revision, before.definition_revision);
    assert!(saved.task_revision_change.is_none());

    // Explicit submission of the materialized editor default also does not bump revision.
    let saved_same = save_config(
        &state,
        pid,
        "submit-default",
        saved,
        json!({"label":"Test2","interval_secs":86400}),
    )
    .await;
    let after_same = task_binding(&state, pid);
    assert_eq!(after_same.definition.interval_secs, Some(600));
    assert_eq!(after_same.definition_revision, before.definition_revision);
    assert!(saved_same.task_revision_change.is_none());

    // Explicit edit to a different valid value bumps exactly one revision.
    let saved_edit = save_config(
        &state,
        pid,
        "submit-7200",
        saved_same,
        json!({"label":"Test3","interval_secs":7200}),
    )
    .await;
    let after_edit = task_binding(&state, pid);
    assert_eq!(after_edit.definition.interval_secs, Some(7200));
    assert_eq!(
        after_edit.definition_revision,
        before.definition_revision + 1
    );
    assert!(saved_edit.task_revision_change.is_some());
}

#[tokio::test]
async fn default_materialized_with_missing_required_and_ref_default() {
    let tmp = tempfile::tempdir().unwrap();
    let state = build_state(tmp.path());
    let pid = "org.example.narrow-ref";
    let schema = json!({
        "$defs": {
            "Interval": {"type":"integer","minimum":3600,"default":86400,"maximum":86400}
        },
        "type":"object",
        "additionalProperties":false,
        "required":["token"],
        "properties":{
            "token":{"type":"string"},
            "interval_secs":{"$ref":"#/$defs/Interval"}
        }
    });
    upload_and_install(&state, schema_package(pid, schema), vec![]).await;
    let before = task_binding(&state, pid);
    update_task(
        &state,
        pid,
        "manual-600-ref",
        false,
        Some(600),
        json!({}),
        before.definition_revision,
    )
    .await
    .unwrap();
    let before = task_binding(&state, pid);
    let current = state.plugins().get_config(&state, pid).await.unwrap();
    assert_eq!(current.values["interval_secs"], 86400);
    let saved = save_config(
        &state,
        pid,
        "fill-required",
        current,
        json!({"token":"abc"}),
    )
    .await;
    let after = task_binding(&state, pid);
    assert_eq!(after.definition.interval_secs, Some(600));
    assert_eq!(after.definition_revision, before.definition_revision);
    assert!(saved.task_revision_change.is_none());
}

fn assert_interval_rejected(result: Result<impl std::fmt::Debug, PluginServiceError>) {
    assert!(
        matches!(
            result,
            Err(PluginServiceError::InvalidArgument {
                code: "plugin.config_invalid",
                ref fields,
                ..
            }) if fields.iter().any(|field| field.path == "/values/interval_secs")
        ),
        "expected /values/interval_secs config_invalid, got {result:?}"
    );
}

#[tokio::test]
async fn bound_interval_must_fit_host_range() {
    let tmp = tempfile::tempdir().unwrap();
    let state = build_state(tmp.path());
    let pid = "org.example.wide";
    let wide = json!({"type":"integer","minimum":1,"maximum":100000});
    upload_and_install(&state, interval_package(pid, wide), vec![]).await;
    let before = task_binding(&state, pid);
    update_task(
        &state,
        pid,
        "manual-600-wide",
        false,
        Some(600),
        json!({}),
        before.definition_revision,
    )
    .await
    .unwrap();
    let before_task = task_binding(&state, pid);
    let before_plugin = state.plugins().get_plugin(&state, pid).await.unwrap();

    for bad in [30_i64, 59, 86_401] {
        let current = state.plugins().get_config(&state, pid).await.unwrap();
        let validated = state
            .plugins()
            .validate_config(
                &state,
                pid,
                ValidateConfigInput {
                    schema_revision: current.schema_revision.clone(),
                    values: json!({"interval_secs": bad}),
                },
            )
            .await;
        assert_interval_rejected(validated);
        let updated = try_save_config(
            &state,
            pid,
            &format!("bad-{bad}"),
            current,
            json!({"interval_secs": bad}),
        )
        .await;
        assert_interval_rejected(updated);
        assert_eq!(
            task_binding(&state, pid).definition.interval_secs,
            Some(600)
        );
        assert_eq!(
            task_binding(&state, pid).definition_revision,
            before_task.definition_revision
        );
        assert_eq!(
            state
                .plugins()
                .get_plugin(&state, pid)
                .await
                .unwrap()
                .revision,
            before_plugin.revision
        );
        assert!(state.store().get_plugin_config(pid).unwrap().is_none());
    }

    for good in [60_i64, 86_400] {
        let current = state.plugins().get_config(&state, pid).await.unwrap();
        let saved = save_config(
            &state,
            pid,
            &format!("good-{good}"),
            current,
            json!({"interval_secs": good}),
        )
        .await;
        let reloaded = state.plugins().get_config(&state, pid).await.unwrap();
        let stored = state.store().get_plugin_config(pid).unwrap().unwrap();
        let task = task_binding(&state, pid);
        assert_eq!(saved.values["interval_secs"], good);
        assert_eq!(reloaded.values["interval_secs"], good);
        assert_eq!(stored.values["interval_secs"], good);
        assert_eq!(task.definition.interval_secs, Some(good));
    }

    // Without a periodic binding, interval_secs is just a normal config field.
    let manual_pid = "org.example.manual-only";
    let schema = json!({
        "type":"object","additionalProperties":false,
        "properties":{"interval_secs":{"type":"integer","minimum":1,"maximum":100000}}
    });
    upload_and_install(&state, schema_package(manual_pid, schema), vec![]).await;
    let manual_before = task_binding(&state, manual_pid);
    update_task(
        &state,
        manual_pid,
        "make-manual",
        false,
        None,
        json!({}),
        manual_before.definition_revision,
    )
    .await
    .unwrap();
    let current = state
        .plugins()
        .get_config(&state, manual_pid)
        .await
        .unwrap();
    let saved = save_config(
        &state,
        manual_pid,
        "manual-30",
        current,
        json!({"interval_secs": 30}),
    )
    .await;
    assert_eq!(saved.values["interval_secs"], 30);
    assert_eq!(
        state
            .store()
            .get_plugin_config(manual_pid)
            .unwrap()
            .unwrap()
            .values["interval_secs"],
        30
    );
}
