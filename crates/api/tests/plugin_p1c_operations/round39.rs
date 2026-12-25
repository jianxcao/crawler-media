use super::*;

#[path = "snapshot_regressions.rs"]
mod snapshot_regressions;
#[path = "ui_schedule_contract.rs"]
mod ui_schedule_contract;

#[tokio::test]
async fn schedule_set_requires_valid_task_input() {
    let tmp = tempfile::tempdir().unwrap();
    let state = build_state(tmp.path());
    enable_dev_mode(&state).await;
    let pid = "org.example.required-input";
    let grants = ["command:schedule.set", "command:schedule.disable"]
        .into_iter()
        .map(|capability| PluginGrant {
            capability: capability.into(),
            scope: PluginGrantScope::Global,
            sensitive: false,
        })
        .collect();
    let detail = upload_and_install(
        &state,
        plugin_p1c_support::pkg::build_required_task_input_package(pid),
        grants,
    )
    .await;
    enable_plugin_ok(&state, pid, detail.revision, "en-required-schedule").await;
    let binding = || {
        state
            .store()
            .get_plugin_task_binding(pid, "sync")
            .unwrap()
            .unwrap()
    };
    let before = binding();
    assert!(!before.definition.enabled);
    assert_eq!(before.definition.public_config, serde_json::json!({}));
    let schedule = |revision, interval| {
        serde_json::json!({
            "task_id": "sync",
            "enabled": true,
            "interval_secs": interval,
            "expected_revision": revision,
        })
    };
    let settled = command(
        &state,
        pid,
        "r39-invalid-schedule",
        "schedule.set",
        schedule(before.definition_revision, 120),
    )
    .await;
    assert_ne!(settled.state, PluginOperationState::Succeeded);
    let after = binding();
    assert!(!after.definition.enabled);
    assert_eq!(after.definition_revision, before.definition_revision);
    assert_eq!(after.job_def_id, before.job_def_id);

    let saved = update_task_req(
        &state,
        pid,
        serde_json::json!({"action":"sync"}),
        after.definition_revision,
        "r39-valid-config",
    )
    .await
    .unwrap();
    assert_eq!(saved.state, PluginOperationState::Succeeded);
    let configured = binding();
    let scheduled = command(
        &state,
        pid,
        "r39-valid-schedule",
        "schedule.set",
        schedule(configured.definition_revision, 600),
    )
    .await;
    assert_eq!(scheduled.state, PluginOperationState::Succeeded);
    let enabled = binding();
    assert_eq!(enabled.definition.interval_secs, Some(600));
    assert_eq!(enabled.definition.public_config["action"], "sync");

    let package = state.store().get_plugin(pid).unwrap().unwrap().package_hash;
    let version = state
        .store()
        .get_plugin_version(pid, &package)
        .unwrap()
        .unwrap();
    std::fs::remove_file(
        state
            .store()
            .data_dir()
            .join(&version.artifact_path)
            .join("schemas/task.schema.json"),
    )
    .unwrap();

    let refused = command(
        &state,
        pid,
        "r39-missing-schema",
        "schedule.set",
        schedule(enabled.definition_revision, 120),
    )
    .await;
    assert_ne!(refused.state, PluginOperationState::Succeeded);
    assert_eq!(binding().definition_revision, enabled.definition_revision);
    assert_eq!(binding().definition.interval_secs, Some(600));

    let disabled = command(
        &state,
        pid,
        "r39-disable-broken",
        "schedule.disable",
        serde_json::json!({"handle":"sync","revision":enabled.definition_revision}),
    )
    .await;
    assert_eq!(disabled.state, PluginOperationState::Succeeded);
    assert!(!binding().definition.enabled);
}

fn task_binding(state: &api::ApiState, pid: &str) -> store::plugins::PluginTaskBinding {
    state
        .store()
        .get_plugin_task_binding(pid, "sync")
        .unwrap()
        .unwrap()
}

fn job_def_enabled(
    state: &api::ApiState,
    binding: &store::plugins::PluginTaskBinding,
) -> Option<bool> {
    let def_id = binding
        .job_def_id
        .as_deref()
        .map(|s| s.parse::<domain::JobDefId>().unwrap())?;
    state
        .jobs()
        .acquire()
        .unwrap()
        .def(def_id)
        .unwrap()
        .map(|d| d.enabled)
}

async fn setup_enabled_sync(state: &api::ApiState, pid: &str) -> store::plugins::PluginTaskBinding {
    enable_dev_mode(state).await;
    let grants = ["command:schedule.set", "command:schedule.disable"]
        .into_iter()
        .map(|capability| PluginGrant {
            capability: capability.into(),
            scope: PluginGrantScope::Global,
            sensitive: false,
        })
        .collect();
    let detail = upload_and_install(
        state,
        plugin_p1c_support::pkg::build_required_task_input_package(pid),
        grants,
    )
    .await;
    enable_plugin_ok(state, pid, detail.revision, "en-r39-sync").await;
    let before = task_binding(state, pid);
    let saved = update_task_req(
        state,
        pid,
        serde_json::json!({"action":"sync"}),
        before.definition_revision,
        "r39-setup-cfg",
    )
    .await
    .unwrap();
    assert_eq!(saved.state, PluginOperationState::Succeeded);
    let configured = task_binding(state, pid);
    let scheduled = command(
        state,
        pid,
        "r39-setup-sched",
        "schedule.set",
        serde_json::json!({
            "task_id": "sync",
            "enabled": true,
            "interval_secs": 600,
            "expected_revision": configured.definition_revision,
        }),
    )
    .await;
    assert_eq!(scheduled.state, PluginOperationState::Succeeded);
    let enabled = task_binding(state, pid);
    assert!(enabled.definition.enabled);
    assert_eq!(enabled.definition.interval_secs, Some(600));
    assert_eq!(enabled.definition.public_config["action"], "sync");
    enabled
}

async fn submit_command(
    state: &api::ApiState,
    pid: &str,
    key: &str,
    kind: &str,
    payload: serde_json::Value,
    expected_revision: i64,
) -> Result<OperationAdminView, PluginServiceError> {
    let (idem, request) = req_ctx("POST", &format!("/plugins/{pid}/commands"), key, 16);
    state
        .plugins()
        .submit_admin_command(
            state,
            pid,
            SubmitAdminCommandInput {
                actor_user_id: admin_id(),
                kind: kind.into(),
                payload,
                targets: vec![],
                evidence_ref: None,
                expected_revision,
                idempotency_key: idem,
                request,
            },
        )
        .await
}

async fn update_task(
    state: &api::ApiState,
    pid: &str,
    key: &str,
    enabled: bool,
    interval_secs: Option<i64>,
    config: serde_json::Value,
    expected_revision: i64,
) -> Result<OperationAdminView, PluginServiceError> {
    let (idem, request) = req_ctx("PUT", &format!("/plugins/{pid}/tasks/sync"), key, 81);
    state
        .plugins()
        .update_task(
            state,
            pid,
            "sync",
            UpdateTaskInput {
                actor_user_id: admin_id(),
                enabled,
                interval_secs,
                config,
                expected_revision,
                idempotency_key: idem,
                request,
            },
        )
        .await
}

#[tokio::test]
async fn queued_schedule_set_cannot_undo_admin_disable() {
    let tmp = tempfile::tempdir().unwrap();
    let state = build_state(tmp.path());
    let pid = "org.example.r39-stale-sched";
    let enabled = setup_enabled_sync(&state, pid).await;
    let plugin = state.plugins().get_plugin(&state, pid).await.unwrap();

    let queued = submit_command(
        &state,
        pid,
        "r39-queued-900",
        "schedule.set",
        serde_json::json!({"task_id":"sync","enabled":true,"interval_secs":900}),
        plugin.revision,
    )
    .await
    .unwrap();
    assert_eq!(queued.state, PluginOperationState::Queued);

    let disabled_op = update_task(
        &state,
        pid,
        "r39-admin-disable",
        false,
        Some(600),
        serde_json::json!({"action":"sync"}),
        enabled.definition_revision,
    )
    .await
    .unwrap();
    assert_eq!(disabled_op.state, PluginOperationState::Succeeded);
    let disabled = task_binding(&state, pid);
    assert!(!disabled.definition.enabled);

    drain_ticks(&state).await;
    let settled = state
        .plugins()
        .get_operation(&state, queued.operation_id)
        .await
        .unwrap();
    assert_ne!(settled.state, PluginOperationState::Succeeded);
    assert_eq!(settled.phase, "binding-conflict");
    let after = task_binding(&state, pid);
    assert!(!after.definition.enabled);
    assert_eq!(after.definition.interval_secs, Some(600));
    assert_eq!(after.definition_revision, disabled.definition_revision);
    assert_ne!(job_def_enabled(&state, &after), Some(true));
}

#[tokio::test]
async fn queued_schedule_set_rejects_recreated_binding_with_same_revision() {
    let tmp = tempfile::tempdir().unwrap();
    let state = build_state(tmp.path());
    let pid = "org.example.r39-recreated";
    let enabled = setup_enabled_sync(&state, pid).await;
    let plugin = state.plugins().get_plugin(&state, pid).await.unwrap();

    let queued = submit_command(
        &state,
        pid,
        "r39-recreated-cmd",
        "schedule.set",
        serde_json::json!({"task_id":"sync","enabled":true,"interval_secs":900}),
        plugin.revision,
    )
    .await
    .unwrap();
    assert_eq!(queued.state, PluginOperationState::Queued);

    let new_binding_id = uuid::Uuid::new_v4();
    state
        .store()
        .with_writer(store::Db::App, |conn| {
            conn.execute(
                "DELETE FROM plugin_task_bindings WHERE binding_id=?1",
                [enabled.binding_id.to_string()],
            )?;
            conn.execute(
                "INSERT INTO plugin_task_bindings VALUES (?1,?2,'sync',?3,?4,0,600,?5,0,NULL,NULL)",
                rusqlite::params![
                    new_binding_id.to_string(),
                    pid,
                    enabled.definition_revision,
                    enabled.generation,
                    serde_json::to_string(&enabled.definition.public_config).unwrap(),
                ],
            )?;
            Ok(())
        })
        .unwrap();

    drain_ticks(&state).await;
    let settled = state
        .plugins()
        .get_operation(&state, queued.operation_id)
        .await
        .unwrap();
    assert_eq!(settled.state, PluginOperationState::Rejected);
    assert_eq!(settled.phase, "binding-conflict");
    let after = task_binding(&state, pid);
    assert_eq!(after.binding_id, new_binding_id);
    assert!(!after.definition.enabled);
    assert_eq!(after.definition.interval_secs, Some(600));
    assert_eq!(after.definition_revision, enabled.definition_revision);
}

#[tokio::test]
async fn queued_schedule_set_rejects_task_created_after_accept() {
    let tmp = tempfile::tempdir().unwrap();
    let state = build_state(tmp.path());
    enable_dev_mode(&state).await;
    let pid = "org.example.r39-absent";
    let grants = ["command:schedule.set", "command:schedule.disable"]
        .into_iter()
        .map(|capability| PluginGrant {
            capability: capability.into(),
            scope: PluginGrantScope::Global,
            sensitive: false,
        })
        .collect();
    let detail = upload_and_install(
        &state,
        plugin_p1c_support::pkg::build_required_task_input_package(pid),
        grants,
    )
    .await;
    enable_plugin_ok(&state, pid, detail.revision, "en-r39-absent").await;
    state
        .store()
        .with_writer(store::Db::App, |conn| {
            conn.execute("DELETE FROM plugin_task_bindings WHERE plugin_id=?1", [pid])?;
            Ok(())
        })
        .unwrap();
    assert!(
        state
            .store()
            .get_plugin_task_binding(pid, "sync")
            .unwrap()
            .is_none()
    );

    let plugin = state.plugins().get_plugin(&state, pid).await.unwrap();
    let conflict = submit_command(
        &state,
        pid,
        "r39-absent-bad-rev",
        "schedule.set",
        serde_json::json!({"task_id":"sync","enabled":true,"interval_secs":900,"expected_revision":1}),
        plugin.revision,
    )
    .await
    .unwrap_err();
    assert_eq!(conflict.status_and_code().0, 409);

    let queued = submit_command(
        &state,
        pid,
        "r39-absent-zero",
        "schedule.set",
        serde_json::json!({"task_id":"sync","enabled":true,"interval_secs":900,"expected_revision":0}),
        plugin.revision,
    )
    .await
    .unwrap();
    assert_eq!(queued.state, PluginOperationState::Queued);

    let created_op = update_task(
        &state,
        pid,
        "r39-create-sync",
        true,
        Some(600),
        serde_json::json!({"action":"sync"}),
        0,
    )
    .await
    .unwrap();
    assert_eq!(created_op.state, PluginOperationState::Succeeded);
    let created = task_binding(&state, pid);

    drain_ticks(&state).await;
    let settled = state
        .plugins()
        .get_operation(&state, queued.operation_id)
        .await
        .unwrap();
    assert_eq!(settled.state, PluginOperationState::Rejected);
    assert_eq!(settled.phase, "binding-conflict");
    let after = task_binding(&state, pid);
    assert_eq!(after.binding_id, created.binding_id);
    assert_eq!(after.definition_revision, created.definition_revision);
    assert_eq!(after.definition.interval_secs, Some(600));
}

#[tokio::test]
async fn queued_schedule_set_restart_recovery_preserves_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let pid = "org.example.r39-restart";
    let (queued_id, disabled_rev) = {
        let state = build_state(tmp.path());
        let enabled = setup_enabled_sync(&state, pid).await;
        let plugin = state.plugins().get_plugin(&state, pid).await.unwrap();
        let queued = submit_command(
            &state,
            pid,
            "r39-restart-cmd",
            "schedule.set",
            serde_json::json!({"task_id":"sync","enabled":true,"interval_secs":900}),
            plugin.revision,
        )
        .await
        .unwrap();
        assert_eq!(queued.state, PluginOperationState::Queued);
        update_task(
            &state,
            pid,
            "r39-restart-disable",
            false,
            Some(600),
            serde_json::json!({"action":"sync"}),
            enabled.definition_revision,
        )
        .await
        .unwrap();
        (
            queued.operation_id,
            task_binding(&state, pid).definition_revision,
        )
    };

    let restarted = build_state(tmp.path());
    drain_ticks(&restarted).await;
    let settled = restarted
        .plugins()
        .get_operation(&restarted, queued_id)
        .await
        .unwrap();
    assert_eq!(settled.state, PluginOperationState::Rejected);
    assert_eq!(settled.phase, "binding-conflict");
    let after = task_binding(&restarted, pid);
    assert!(!after.definition.enabled);
    assert_eq!(after.definition.interval_secs, Some(600));
    assert_eq!(after.definition_revision, disabled_rev);
}

#[tokio::test]
async fn schedule_set_replay_and_normal_update() {
    let tmp = tempfile::tempdir().unwrap();
    let state = build_state(tmp.path());
    let pid = "org.example.r39-replay";
    let enabled = setup_enabled_sync(&state, pid).await;
    let plugin = state.plugins().get_plugin(&state, pid).await.unwrap();
    let payload = serde_json::json!({"task_id":"sync","enabled":true,"interval_secs":900});

    let first = submit_command(
        &state,
        pid,
        "r39-replay-key",
        "schedule.set",
        payload.clone(),
        plugin.revision,
    )
    .await
    .unwrap();
    assert_eq!(first.state, PluginOperationState::Queued);

    update_task(
        &state,
        pid,
        "r39-replay-disable",
        false,
        Some(600),
        serde_json::json!({"action":"sync"}),
        enabled.definition_revision,
    )
    .await
    .unwrap();
    let replayed = submit_command(
        &state,
        pid,
        "r39-replay-key",
        "schedule.set",
        payload,
        plugin.revision,
    )
    .await
    .unwrap();
    assert_eq!(replayed.operation_id, first.operation_id);

    drain_ticks(&state).await;
    let settled = state
        .plugins()
        .get_operation(&state, first.operation_id)
        .await
        .unwrap();
    assert_eq!(settled.state, PluginOperationState::Rejected);
    assert_eq!(settled.phase, "binding-conflict");
    assert!(!task_binding(&state, pid).definition.enabled);

    let updated = command(
        &state,
        pid,
        "r39-normal-900",
        "schedule.set",
        serde_json::json!({"task_id":"sync","enabled":true,"interval_secs":900}),
    )
    .await;
    assert_eq!(updated.state, PluginOperationState::Succeeded);
    let after = task_binding(&state, pid);
    assert!(after.definition.enabled);
    assert_eq!(after.definition.interval_secs, Some(900));
}

#[tokio::test]
async fn admin_can_disable_unchanged_task_with_missing_schema() {
    let tmp = tempfile::tempdir().unwrap();
    let state = build_state(tmp.path());
    let pid = "org.example.r39-disable-noschema";
    let enabled = setup_enabled_sync(&state, pid).await;
    let package = state.store().get_plugin(pid).unwrap().unwrap().package_hash;
    let version = state
        .store()
        .get_plugin_version(pid, &package)
        .unwrap()
        .unwrap();
    std::fs::remove_file(
        state
            .store()
            .data_dir()
            .join(&version.artifact_path)
            .join("schemas/task.schema.json"),
    )
    .unwrap();

    for (key, interval, cfg, rev) in [
        (
            "r39-bad-cfg",
            Some(600),
            serde_json::json!({"action":"other"}),
            enabled.definition_revision,
        ),
        (
            "r39-bad-interval",
            Some(900),
            serde_json::json!({"action":"sync"}),
            enabled.definition_revision,
        ),
        (
            "r39-bad-rev",
            Some(600),
            serde_json::json!({"action":"sync"}),
            enabled.definition_revision - 1,
        ),
    ] {
        let err = update_task(&state, pid, key, false, interval, cfg, rev)
            .await
            .unwrap_err();
        assert_eq!(err.status_and_code().0, 400);
        assert_eq!(
            task_binding(&state, pid).definition_revision,
            enabled.definition_revision
        );
        assert!(task_binding(&state, pid).definition.enabled);
    }

    let result = update_task(
        &state,
        pid,
        "r39-pure-disable",
        false,
        Some(600),
        serde_json::json!({"action":"sync"}),
        enabled.definition_revision,
    )
    .await;
    assert_eq!(result.unwrap().state, PluginOperationState::Succeeded);
    let disabled = task_binding(&state, pid);
    assert!(!disabled.definition.enabled);
    assert_eq!(
        disabled.definition_revision,
        enabled.definition_revision + 1
    );
    assert_eq!(disabled.definition.interval_secs, Some(600));
    assert_eq!(
        disabled.definition.public_config,
        enabled.definition.public_config
    );
    assert_ne!(job_def_enabled(&state, &disabled), Some(true));

    let reenable_err = update_task(
        &state,
        pid,
        "r39-reenable-noschema",
        true,
        Some(600),
        serde_json::json!({"action":"sync"}),
        disabled.definition_revision,
    )
    .await
    .unwrap_err();
    assert_eq!(reenable_err.status_and_code().0, 400);
    assert_eq!(
        task_binding(&state, pid).definition_revision,
        disabled.definition_revision
    );
    assert!(!task_binding(&state, pid).definition.enabled);
}

async fn command(
    state: &api::ApiState,
    pid: &str,
    key: &str,
    kind: &str,
    payload: serde_json::Value,
) -> OperationAdminView {
    let plugin = state.plugins().get_plugin(state, pid).await.unwrap();
    let (idem, request) = req_ctx("POST", &format!("/plugins/{pid}/commands"), key, 16);
    let accepted = state
        .plugins()
        .submit_admin_command(
            state,
            pid,
            SubmitAdminCommandInput {
                actor_user_id: admin_id(),
                kind: kind.into(),
                payload,
                targets: vec![],
                evidence_ref: None,
                expected_revision: plugin.revision,
                idempotency_key: idem,
                request,
            },
        )
        .await
        .unwrap();
    drain_ticks(state).await;
    state
        .plugins()
        .get_operation(state, accepted.operation_id)
        .await
        .unwrap()
}
