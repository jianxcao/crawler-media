use super::{
    HttpEnv, StatusCode, TOKEN, assert_err, assert_ok, build_task_package,
    plugin_http_support::assert_paged, req_json,
};
use serde_json::{Value, json};

const PID: &str = "org.example.upgradetasks";

async fn installed() -> HttpEnv {
    let env = HttpEnv::new().await;
    let old = build_task_package(PID, "1.0.0", 1, false);
    let detail = env.install_pkg(&old, None, json!([])).await;
    env.enable_plugin(PID, detail["revision"].as_i64().unwrap(), "enable")
        .await;
    env
}

async fn task(env: &HttpEnv) -> Value {
    let (status, _, body) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/{PID}/tasks"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let (mut bindings, _) = assert_paged(status, &body);
    assert_eq!(bindings.len(), 1);
    bindings.remove(0)
}

fn snapshot(binding: &Value) -> Value {
    json!({
        "task_id": binding["id"], "binding_id": binding["binding_id"],
        "definition_revision": binding["definition_revision"]
    })
}

async fn update(env: &HttpEnv, key: &str, enabled: bool, interval: Option<i64>) -> Value {
    let before = task(env).await;
    let revision = format!("\"{}\"", before["definition_revision"]);
    let (status, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{PID}/tasks/sync/update"),
            Some(TOKEN),
            &[("if-match", &revision), ("idempotency-key", key)],
            Some(json!({
                "enabled": enabled, "schedule": { "interval_secs": interval },
                "config": { "action": "pull" }
            })),
        ))
        .await;
    assert_eq!(
        assert_ok(status, &body, StatusCode::ACCEPTED)["state"],
        "succeeded"
    );
    let current = task(env).await;
    assert_eq!(current["binding_id"], before["binding_id"]);
    assert_eq!(
        current["definition_revision"],
        before["definition_revision"].as_i64().unwrap() + 1
    );
    assert_eq!(current["enabled"], enabled);
    current
}

#[tokio::test]
async fn upgrade_checks_even_disabled_bindings_before_internal_drain() {
    let env = installed().await;
    let before = update(&env, "disable-task", false, Some(120)).await;
    let original = env.state.store().get_plugin(PID).unwrap().unwrap();
    let revision = format!("\"{}\"", original.revision);
    let new = build_task_package(PID, "1.1.0", 1, false);
    let upload = env.upload_pkg(&new, None, "upload").await;
    let (status, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{PID}/upgrades/prepare"),
            Some(TOKEN),
            &[("if-match", &revision), ("idempotency-key", "prepare")],
            Some(json!({
                "upload_id": upload["upload_id"], "version": "1.1.0",
                "state_policy": "preserve", "target_config": { "values": { "mode": "ok" } }
            })),
        ))
        .await;
    let prep = &assert_ok(status, &body, StatusCode::ACCEPTED)["result"];
    let execute = |key: &str, expected: Value| {
        req_json(
            "POST",
            &format!("/api/v1/plugins/{PID}/upgrade"),
            Some(TOKEN),
            &[("if-match", &revision), ("idempotency-key", key)],
            Some(json!({
                "preparation_id": prep["preparation_id"], "consent_token": prep["consent_token"],
                "target_config_digest": prep["target_config_digest"], "state_policy": "preserve",
                "grants": [], "expected_tasks": expected
            })),
        )
    };
    // Another administrator edits the dormant task without advancing the plugin revision.
    let latest = update(&env, "other-admin", false, Some(300)).await;
    assert_eq!(env.get_plugin_rev(PID).await, original.revision);
    for (key, expected) in [
        ("stale", json!([snapshot(&before)])),
        ("missing", json!([])),
        ("duplicate", json!([snapshot(&latest), snapshot(&latest)])),
    ] {
        let (status, _, body) = env.send(execute(key, expected)).await;
        assert_err(
            status,
            &body,
            StatusCode::CONFLICT,
            "plugin.revision_conflict",
        );
        let current = env.state.store().get_plugin(PID).unwrap().unwrap();
        assert_eq!(current.lifecycle, store::plugins::PluginLifecycle::Enabled);
        assert_eq!(current.revision, original.revision);
        assert_eq!(current.generation, original.generation);
        assert_eq!(current.package_hash, original.package_hash);
        assert_eq!(task(&env).await, latest);
    }

    // The failed comparison neither consumes consent nor creates a disable operation.
    let valid = || execute("current", json!([snapshot(&latest)]));
    let (status, _, body) = env.send(valid()).await;
    let accepted = assert_ok(status, &body, StatusCode::ACCEPTED);
    assert_eq!(accepted["state"], "succeeded");
    let (status, _, replay) = env.send(valid()).await;
    assert_eq!(
        assert_ok(status, &replay, StatusCode::ACCEPTED)["operation_id"],
        accepted["operation_id"]
    );
}

#[tokio::test]
async fn task_list_reports_durable_projection_even_without_a_schedule() {
    let env = installed().await;
    let manual = update(&env, "manual-only", true, None).await;
    assert!(manual["schedule"]["interval_secs"].is_null());
    assert_eq!(manual["projection_pending"], false);
    let store = env.state.store();
    let plugin = store.get_plugin(PID).unwrap().unwrap();
    for enabled in [false, true] {
        // The App write has committed, but Jobs has not processed this definition yet.
        let current = store.get_plugin_task_binding(PID, "sync").unwrap().unwrap();
        let mut definition = current.definition;
        definition.enabled = enabled;
        let pending = store
            .save_plugin_task_binding(&plugin, "sync", current.definition_revision, &definition)
            .unwrap();
        let read = task(&env).await;
        assert_eq!(read["definition_revision"], pending.definition_revision);
        assert_eq!(read["enabled"], enabled);
        assert_eq!(read["projection_pending"], true);
        api::plugins::reconcile_pending(&env.state, 1010).unwrap();
        let projected = task(&env).await;
        assert_eq!(snapshot(&projected), snapshot(&read));
        assert_eq!(projected["projection_pending"], false);
    }
}
