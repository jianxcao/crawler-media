use super::*;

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
