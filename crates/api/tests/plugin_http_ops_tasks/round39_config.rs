use super::*;

#[tokio::test]
async fn live_config_rejects_concurrent_interval_change() {
    let (env, _) = installed().await;
    env.disable_plugin(PID, env.get_plugin_rev(PID).await, "r39-disable")
        .await;
    let path = format!("/api/v1/plugins/{PID}/config");
    let (status, _, body) = env
        .send(req_json("GET", &path, Some(TOKEN), &[], None))
        .await;
    let cfg = assert_ok(status, &body, StatusCode::OK);
    let stored_config = || {
        env.state
            .store()
            .get_plugin_config(PID)
            .unwrap()
            .map(|config| config.values)
    };
    let saved_before = stored_config();
    let old = binding(&env);
    post(
        &env,
        "update",
        "r39-other-admin",
        json!({"enabled":false,"schedule":{"interval_secs":3600},"config":{}}),
    )
    .await;
    let before = binding(&env);
    assert_eq!(before.definition.interval_secs, Some(3600));

    let revision = format!("\"{}\"", cfg["revision"]);
    let tasks = &cfg["tasks"];
    assert_eq!(
        tasks,
        &json!([{
            "task_id": old.task_id,
            "binding_id": old.binding_id,
            "definition_revision": old.definition_revision,
        }])
    );
    let write = json!({
        "schema_revision": cfg["schema_revision"],
        "values": {"interval_secs":7200,"sites":[]},
        "expected_tasks": tasks,
    });
    let (status, _, body) = env
        .send(req_json(
            "PUT",
            &path,
            Some(TOKEN),
            &[
                ("if-match", &revision),
                ("idempotency-key", "r39-stale-config"),
            ],
            Some(write),
        ))
        .await;
    let after = binding(&env);
    assert_eq!(after.definition.interval_secs, Some(3600));
    assert_eq!(after.definition_revision, before.definition_revision);
    super::super::assert_err(
        status,
        &body,
        StatusCode::CONFLICT,
        "plugin.revision_conflict",
    );
    let (status, _, body) = env
        .send(req_json("GET", &path, Some(TOKEN), &[], None))
        .await;
    let after = assert_ok(status, &body, StatusCode::OK);
    assert_eq!(after["config_revision"], cfg["config_revision"]);
    let mut expected_values = cfg["values"].clone();
    expected_values["interval_secs"] = json!(3600);
    assert_eq!(after["values"], expected_values);
    assert_eq!(stored_config(), saved_before);
}
