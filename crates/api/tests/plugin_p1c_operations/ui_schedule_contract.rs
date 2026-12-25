use super::*;
use serde_json::json;

fn interval_package(pid: &str, interval: serde_json::Value) -> Vec<u8> {
    let manifest = plugin_p1c_support::pkg::task_manifest_with_options(pid, "1.0.0", 1, false, &[]);
    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "label": { "type": "string" },
            "interval_secs": interval,
        }
    })
    .to_string();
    let task_schema =
        json!({ "type": "object", "additionalProperties": false, "properties": {} }).to_string();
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

fn assert_interval_range_rejected(result: Result<impl std::fmt::Debug, PluginServiceError>) {
    assert!(
        matches!(
            result,
            Err(PluginServiceError::InvalidArgument {
                code: "plugin.config_invalid",
                ref fields,
                ..
            }) if fields.iter().any(|field| field.path == "/values/interval_secs" && field.code == "range")
        ),
        "expected /values/interval_secs range config_invalid, got {result:?}"
    );
}

#[tokio::test]
async fn canonical_schedule_set_handles_success_conflict_replay_and_rebind() {
    let tmp = tempfile::tempdir().unwrap();
    let state = build_state(tmp.path());
    let pid = "org.example.canon-set";
    let orig = setup_enabled_sync(&state, pid).await;
    let plugin = state.plugins().get_plugin(&state, pid).await.unwrap();

    // Stale expected_revision is rejected with 409 conflict.
    let stale_err = submit_command(
        &state,
        pid,
        "canon-set-stale",
        "schedule.set",
        json!({
            "task_id": "sync",
            "interval_secs": 900,
            "enabled": true,
            "expected_revision": orig.definition_revision - 1,
        }),
        plugin.revision,
    )
    .await
    .unwrap_err();
    assert_eq!(stale_err.status_and_code().0, 409);

    // Canonical payload succeeds and sets interval to 900s.
    let set_payload = json!({
        "task_id": "sync",
        "interval_secs": 900,
        "enabled": true,
        "expected_revision": orig.definition_revision,
    });
    let first = submit_command(
        &state,
        pid,
        "canon-set-ok",
        "schedule.set",
        set_payload.clone(),
        plugin.revision,
    )
    .await
    .unwrap();
    let replayed = submit_command(
        &state,
        pid,
        "canon-set-ok",
        "schedule.set",
        set_payload,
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
    assert_eq!(settled.state, PluginOperationState::Succeeded);
    let updated = task_binding(&state, pid);
    assert!(updated.definition.enabled);
    assert_eq!(updated.definition.interval_secs, Some(900));

    // Rebound task with the same name and revision is not modified by an already-queued stale command.
    let queued = submit_command(
        &state,
        pid,
        "canon-set-rebind",
        "schedule.set",
        json!({
            "task_id": "sync",
            "interval_secs": 1200,
            "enabled": true,
            "expected_revision": updated.definition_revision,
        }),
        plugin.revision,
    )
    .await
    .unwrap();
    let replacement = uuid::Uuid::new_v4();
    state
        .store()
        .with_writer(store::Db::App, |conn| {
            conn.execute(
                "UPDATE plugin_task_bindings SET binding_id=?1, job_def_id=NULL WHERE binding_id=?2",
                [replacement.to_string(), updated.binding_id.to_string()],
            )?;
            Ok(())
        })
        .unwrap();

    drain_ticks(&state).await;
    let rebound_op = state
        .plugins()
        .get_operation(&state, queued.operation_id)
        .await
        .unwrap();
    assert_eq!(rebound_op.state, PluginOperationState::Rejected);
    assert_eq!(rebound_op.phase, "binding-conflict");
    let after = task_binding(&state, pid);
    assert_eq!(after.binding_id, replacement);
    assert_eq!(after.definition.interval_secs, Some(900));
    assert_eq!(after.definition_revision, updated.definition_revision);
}

#[tokio::test]
async fn canonical_schedule_disable_handles_success_conflict_replay_and_rebind() {
    let tmp = tempfile::tempdir().unwrap();
    let state = build_state(tmp.path());
    let pid = "org.example.canon-disable";
    let orig = setup_enabled_sync(&state, pid).await;
    let plugin = state.plugins().get_plugin(&state, pid).await.unwrap();

    // Stale revision is rejected with 409 conflict.
    let stale_err = submit_command(
        &state,
        pid,
        "canon-dis-stale",
        "schedule.disable",
        json!({
            "handle": "sync",
            "revision": orig.definition_revision - 1,
        }),
        plugin.revision,
    )
    .await
    .unwrap_err();
    assert_eq!(stale_err.status_and_code().0, 409);

    // Queue disable, then rebind before drain: replacement stays enabled.
    let rebind_queued = submit_command(
        &state,
        pid,
        "canon-dis-rebind",
        "schedule.disable",
        json!({
            "handle": "sync",
            "revision": orig.definition_revision,
        }),
        plugin.revision,
    )
    .await
    .unwrap();
    let replacement = uuid::Uuid::new_v4();
    state
        .store()
        .with_writer(store::Db::App, |conn| {
            conn.execute(
                "UPDATE plugin_task_bindings SET binding_id=?1, job_def_id=NULL WHERE binding_id=?2",
                [replacement.to_string(), orig.binding_id.to_string()],
            )?;
            Ok(())
        })
        .unwrap();
    drain_ticks(&state).await;
    let rebound_op = state
        .plugins()
        .get_operation(&state, rebind_queued.operation_id)
        .await
        .unwrap();
    assert_eq!(rebound_op.state, PluginOperationState::Rejected);
    assert_eq!(rebound_op.phase, "binding-conflict");
    assert!(task_binding(&state, pid).definition.enabled);

    // Canonical disable succeeds and replays idempotently.
    let disable_payload = json!({
        "handle": "sync",
        "revision": orig.definition_revision,
    });
    let first = submit_command(
        &state,
        pid,
        "canon-dis-ok",
        "schedule.disable",
        disable_payload.clone(),
        plugin.revision,
    )
    .await
    .unwrap();
    let replayed = submit_command(
        &state,
        pid,
        "canon-dis-ok",
        "schedule.disable",
        disable_payload,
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
    assert_eq!(settled.state, PluginOperationState::Succeeded);
    let after = task_binding(&state, pid);
    assert_eq!(after.binding_id, replacement);
    assert!(!after.definition.enabled);
}

#[tokio::test]
async fn schema_default_interval_is_validated_for_bound_task() {
    let tmp = tempfile::tempdir().unwrap();
    let state = build_state(tmp.path());
    let pid = "org.example.defaults-reject";
    let wide = json!({ "type": "integer", "minimum": 1, "maximum": 86400, "default": 30 });
    upload_and_install(&state, interval_package(pid, wide), vec![]).await;
    let before = task_binding(&state, pid);
    update_task(
        &state,
        pid,
        "set600",
        false,
        Some(600),
        json!({}),
        before.definition_revision,
    )
    .await
    .unwrap();
    let before_task = task_binding(&state, pid);
    let before_plugin = state.plugins().get_plugin(&state, pid).await.unwrap();
    let view = state.plugins().get_config(&state, pid).await.unwrap();

    let validated = state
        .plugins()
        .validate_config(
            &state,
            pid,
            ValidateConfigInput {
                schema_revision: view.schema_revision.clone(),
                values: json!({ "label": "Test" }),
            },
        )
        .await;
    let updated = try_save_config(
        &state,
        pid,
        "save-default",
        view,
        json!({ "label": "Test" }),
    )
    .await;

    assert_interval_range_rejected(validated);
    assert_interval_range_rejected(updated);
    assert!(state.store().get_plugin_config(pid).unwrap().is_none());
    let after_task = task_binding(&state, pid);
    assert_eq!(after_task.definition.interval_secs, Some(600));
    assert_eq!(
        after_task.definition_revision,
        before_task.definition_revision
    );
    assert_eq!(after_task.job_def_id, before_task.job_def_id);
    assert_eq!(
        state
            .plugins()
            .get_plugin(&state, pid)
            .await
            .unwrap()
            .revision,
        before_plugin.revision
    );
}

#[tokio::test]
async fn default_interval_boundaries() {
    let tmp = tempfile::tempdir().unwrap();
    let state = build_state(tmp.path());

    for (idx, default_secs) in [59_i64, 60, 86_400, 86_401].into_iter().enumerate() {
        let pid = format!("org.example.def-bound-{idx}");
        let interval = json!({
            "type": "integer",
            "minimum": 1,
            "maximum": 100_000,
            "default": default_secs,
        });
        upload_and_install(&state, interval_package(&pid, interval), vec![]).await;
        let initial_task = task_binding(&state, &pid);
        update_task(
            &state,
            &pid,
            &format!("init-600-{idx}"),
            false,
            Some(600),
            json!({}),
            initial_task.definition_revision,
        )
        .await
        .unwrap();
        let before_task = task_binding(&state, &pid);
        let before_plugin = state.plugins().get_plugin(&state, &pid).await.unwrap();
        let view = state.plugins().get_config(&state, &pid).await.unwrap();

        let validated = state
            .plugins()
            .validate_config(
                &state,
                &pid,
                ValidateConfigInput {
                    schema_revision: view.schema_revision.clone(),
                    values: json!({ "label": "LabelOnly" }),
                },
            )
            .await;
        let updated = try_save_config(
            &state,
            &pid,
            &format!("save-bound-{idx}"),
            view,
            json!({ "label": "LabelOnly" }),
        )
        .await;

        let should_accept = (60..=86_400).contains(&default_secs);
        if should_accept {
            let valid = validated.expect("expected valid default interval");
            assert_eq!(valid.values["interval_secs"], default_secs);
            let saved = updated.expect("expected save to accept default interval");
            assert_eq!(saved.values["label"], "LabelOnly");
            assert_eq!(saved.values["interval_secs"], 600);
            assert!(saved.task_revision_change.is_none());
            let stored = state.store().get_plugin_config(&pid).unwrap().unwrap();
            assert_eq!(stored.values["interval_secs"], default_secs);
            let after_task = task_binding(&state, &pid);
            assert_eq!(after_task.definition.interval_secs, Some(600));
            assert_eq!(
                after_task.definition_revision,
                before_task.definition_revision
            );
        } else {
            assert_interval_range_rejected(validated);
            assert_interval_range_rejected(updated);
            assert!(state.store().get_plugin_config(&pid).unwrap().is_none());
            let after_task = task_binding(&state, &pid);
            assert_eq!(after_task.definition.interval_secs, Some(600));
            assert_eq!(
                after_task.definition_revision,
                before_task.definition_revision
            );
            assert_eq!(
                state
                    .plugins()
                    .get_plugin(&state, &pid)
                    .await
                    .unwrap()
                    .revision,
                before_plugin.revision
            );
        }
    }
}

#[tokio::test]
async fn unbound_default_interval_is_config_only() {
    let tmp = tempfile::tempdir().unwrap();
    let state = build_state(tmp.path());
    let pid = "org.example.unbound-default";
    let wide = json!({ "type": "integer", "minimum": 1, "maximum": 86400, "default": 30 });
    upload_and_install(&state, interval_package(pid, wide), vec![]).await;
    let before = task_binding(&state, pid);
    update_task(
        &state,
        pid,
        "make-manual",
        false,
        None,
        json!({}),
        before.definition_revision,
    )
    .await
    .unwrap();

    let view = state.plugins().get_config(&state, pid).await.unwrap();
    let validated = state
        .plugins()
        .validate_config(
            &state,
            pid,
            ValidateConfigInput {
                schema_revision: view.schema_revision.clone(),
                values: json!({ "label": "ManualOnly" }),
            },
        )
        .await
        .unwrap();
    assert_eq!(validated.values["interval_secs"], 30);

    let saved = try_save_config(
        &state,
        pid,
        "save-manual",
        view,
        json!({ "label": "ManualOnly" }),
    )
    .await
    .unwrap();
    assert_eq!(saved.values["label"], "ManualOnly");
    assert_eq!(saved.values["interval_secs"], 30);
    assert_eq!(
        state
            .store()
            .get_plugin_config(pid)
            .unwrap()
            .unwrap()
            .values["interval_secs"],
        30
    );
    assert_eq!(task_binding(&state, pid).definition.interval_secs, None);
}
