use super::*;
use serde_json::Value;

const PID: &str = "org.example.live-save";
const TASKS: &str = "/api/v1/plugins/org.example.live-save/tasks";
const DISABLE: &str = "/api/v1/plugins/org.example.live-save/disable";

async fn tasks(env: &HttpEnv) -> Vec<Value> {
    let (status, _, body) = env
        .send(req_json("GET", TASKS, Some(TOKEN), &[], None))
        .await;
    assert_paged(status, &body).0
}

fn expected(task: &Value) -> Value {
    json!({
        "task_id": task["id"],
        "binding_id": task["binding_id"],
        "definition_revision": task["definition_revision"],
    })
}

async fn install_enabled() -> (HttpEnv, i64) {
    let env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    let pkg = build_task_package(PID, "1.0.0", 1, false);
    let installed = env.install_pkg(&pkg, json!([])).await;
    env.enable_plugin(PID, installed["revision"].as_i64().unwrap(), "en-live-save")
        .await;
    let rev = env.state.store().get_plugin(PID).unwrap().unwrap().revision;
    (env, rev)
}

#[tokio::test]
async fn round31_live_save_stale_task_snapshot_cannot_disable() {
    let (env, plugin_rev) = install_enabled().await;
    let before = tasks(&env).await.remove(0);
    let expected_rev = format!("\"{}\"", before["definition_revision"]);
    let (status, _, body) = env.send(req_json(
        "POST",
        &format!("{TASKS}/sync/update"),
        Some(TOKEN),
        &[("if-match", &expected_rev), ("idempotency-key", "other-admin-task")],
        Some(json!({ "enabled": false, "schedule": { "interval_secs": 300 }, "config": { "action": "hold" } })),
    )).await;
    assert_ok(status, &body, StatusCode::ACCEPTED);
    let store = env.state.store();
    let concurrent = tasks(&env).await.remove(0);
    assert!(
        concurrent["definition_revision"].as_i64().unwrap()
            > before["definition_revision"].as_i64().unwrap()
    );
    assert_eq!(store.get_plugin(PID).unwrap().unwrap().revision, plugin_rev);
    let expected_plugin = format!("\"{plugin_rev}\"");
    let request = |body: Value| {
        req_json(
            "POST",
            DISABLE,
            Some(TOKEN),
            &[
                ("if-match", &expected_plugin),
                ("idempotency-key", "config-live-save"),
            ],
            Some(body),
        )
    };
    let (status, _, body) = env
        .send(request(json!({
            "reason": "config-live-save", "expected_tasks": [expected(&before)],
        })))
        .await;
    assert_err(
        status,
        &body,
        StatusCode::CONFLICT,
        "plugin.revision_conflict",
    );
    let still_current = store.get_plugin(PID).unwrap().unwrap();
    assert_eq!(
        still_current.lifecycle,
        store::plugins::PluginLifecycle::Enabled
    );
    assert_eq!(still_current.revision, plugin_rev);
    assert_eq!(tasks(&env).await.remove(0), concurrent);
}

#[tokio::test]
async fn round31_live_save_requires_the_complete_binding_set_then_replays() {
    let (env, plugin_rev) = install_enabled().await;
    let plug_if_match = format!("\"{plugin_rev}\"");
    let binding = expected(&tasks(&env).await.remove(0));
    let mut replaced = binding.clone();
    replaced["binding_id"] = json!(Uuid::new_v4());
    for (key, bindings) in [
        ("missing", json!([])),
        ("replaced", json!([replaced])),
        ("duplicate", json!([binding.clone(), binding.clone()])),
    ] {
        let (status, _, body) = env
            .send(req_json(
                "POST",
                DISABLE,
                Some(TOKEN),
                &[("if-match", &plug_if_match), ("idempotency-key", key)],
                Some(json!({ "expected_tasks": bindings })),
            ))
            .await;
        assert_err(
            status,
            &body,
            StatusCode::CONFLICT,
            "plugin.revision_conflict",
        );
    }
    let write = || {
        req_json(
            "POST",
            DISABLE,
            Some(TOKEN),
            &[
                ("if-match", &plug_if_match),
                ("idempotency-key", "complete"),
            ],
            Some(json!({ "reason": "config-live-save", "expected_tasks": [binding.clone()] })),
        )
    };
    let (status, _, first) = env.send(write()).await;
    let accepted = assert_ok(status, &first, StatusCode::ACCEPTED);
    assert_eq!(accepted["state"], "succeeded");
    let disabled = tasks(&env).await.remove(0);
    assert_eq!(disabled["enabled"], false);
    assert_eq!(
        disabled["definition_revision"].as_i64().unwrap(),
        binding["definition_revision"].as_i64().unwrap() + 1
    );
    let (status, _, replay) = env.send(write()).await;
    assert_eq!(
        assert_ok(status, &replay, StatusCode::ACCEPTED)["operation_id"],
        accepted["operation_id"]
    );
    assert_eq!(tasks(&env).await.remove(0), disabled);
}

#[tokio::test]
async fn round31_live_save_config_receipt_proves_exact_task_revision_and_replays() {
    const CHECKIN: &str = "cm.checkin";
    const CONFIG: &str = "/api/v1/plugins/cm.checkin/config";
    let env = HttpEnv::new().await;
    plugin_http_support::plugins_fixture::install_cm_checkin(&env, false, false, false, false)
        .await;
    env.disable_plugin(
        CHECKIN,
        env.get_plugin_rev(CHECKIN).await,
        "disable-checkin-live-save",
    )
    .await;
    let store = env.state.store();
    let closed = store
        .get_plugin_task_binding(CHECKIN, "check-in")
        .unwrap()
        .unwrap();
    let (status, _, body) = env
        .send(req_json("GET", CONFIG, Some(TOKEN), &[], None))
        .await;
    let cfg = assert_ok(status, &body, StatusCode::OK);
    assert!(cfg.get("task_revision_change").is_none());
    let put_body = json!({
        "schema_revision": cfg["schema_revision"],
        "expected_tasks": cfg["tasks"],
        "values": { "interval_secs": 7200, "sites": [] }
    });
    let write = |revision: &Value, key: &str, tasks: &Value| {
        let mut body = put_body.clone();
        body["expected_tasks"] = tasks.clone();
        req_json(
            "PUT",
            CONFIG,
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{revision}\"")),
                ("idempotency-key", key),
            ],
            Some(body),
        )
    };
    let (status, _, body) = env
        .send(write(&cfg["revision"], "live-save-interval", &cfg["tasks"]))
        .await;
    let saved = assert_ok(status, &body, StatusCode::OK);
    let after = store
        .get_plugin_task_binding(CHECKIN, "check-in")
        .unwrap()
        .unwrap();
    assert_eq!(
        saved["task_revision_change"],
        json!({
            "task_id": "check-in",
            "binding_id": after.binding_id,
            "previous_definition_revision": closed.definition_revision,
            "definition_revision": after.definition_revision,
        })
    );
    assert_eq!(after.definition_revision, closed.definition_revision + 1);
    assert_eq!(after.definition.interval_secs, Some(7200));
    let (status, _, body) = env
        .send(write(
            &saved["revision"],
            "live-save-identical-interval",
            &saved["tasks"],
        ))
        .await;
    assert!(
        assert_ok(status, &body, StatusCode::OK)
            .get("task_revision_change")
            .is_none()
    );
    let (status, _, replay) = env
        .send(write(&cfg["revision"], "live-save-interval", &cfg["tasks"]))
        .await;
    assert_eq!(assert_ok(status, &replay, StatusCode::OK), saved);
    assert_eq!(
        store
            .get_plugin_task_binding(CHECKIN, "check-in")
            .unwrap()
            .unwrap()
            .definition_revision,
        after.definition_revision
    );
}

#[tokio::test]
async fn round31_live_save_restore_must_match_binding_and_plugin_generation() {
    let (env, _) = install_enabled().await;
    let before = tasks(&env).await.remove(0);
    let generation = env
        .state
        .store()
        .get_plugin(PID)
        .unwrap()
        .unwrap()
        .generation;
    let expected_rev = format!("\"{}\"", before["definition_revision"]);
    let write = |key: &str, binding_id: Value, expected_generation: i64| {
        req_json(
            "POST",
            &format!("{TASKS}/sync/update"),
            Some(TOKEN),
            &[("if-match", &expected_rev), ("idempotency-key", key)],
            Some(json!({
                "enabled": true, "schedule": { "interval_secs": 300 }, "config": { "action": "restore" },
                "restore_precondition": { "binding_id": binding_id, "generation": expected_generation },
            })),
        )
    };
    // Matching task ID and definition revision do not identify a recreated binding,
    // and even the same binding is not authority to mutate another activation.
    for (key, id, desired_generation) in [
        ("old-binding", json!(Uuid::new_v4()), generation),
        (
            "old-generation",
            before["binding_id"].clone(),
            generation - 1,
        ),
    ] {
        let (status, _, body) = env.send(write(key, id, desired_generation)).await;
        assert_err(
            status,
            &body,
            StatusCode::CONFLICT,
            "plugin.revision_conflict",
        );
        assert_eq!(tasks(&env).await.remove(0), before);
    }
    let restore = || write("restore", before["binding_id"].clone(), generation);
    let (status, _, body) = env.send(restore()).await;
    let accepted = assert_ok(status, &body, StatusCode::ACCEPTED);
    let after = tasks(&env).await.remove(0);
    assert_eq!(after["binding_id"], before["binding_id"]);
    assert_eq!(after["enabled"], true);
    assert_eq!(after["config"]["action"], "restore");
    assert_eq!(
        after["definition_revision"].as_i64().unwrap(),
        before["definition_revision"].as_i64().unwrap() + 1
    );
    let (status, _, body) = env.send(restore()).await;
    assert_eq!(
        assert_ok(status, &body, StatusCode::ACCEPTED)["operation_id"],
        accepted["operation_id"]
    );
    assert_eq!(tasks(&env).await.remove(0), after);
}
