use super::{
    HttpEnv, StatusCode, TOKEN, assert_err, assert_ok, build_task_package,
    plugin_http_support::pkg::{
        build_stored_zip, sample_schema, schema_rev, task_manifest_with_options, task_wasm,
    },
    req_json,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const PID: &str = "org.example.upgradedefaults";

async fn installed_with_custom_config() -> HttpEnv {
    let env = HttpEnv::new().await;
    let old = build_task_package(PID, "1.0.0", 1, false);
    let detail = env.install_pkg(&old, json!([])).await;
    let (status, _, body) = env.send(req_json(
        "PUT",
        &format!("/api/v1/plugins/{PID}/config"),
        Some(TOKEN),
        &[("if-match", &format!("\"{}\"", detail["revision"])), ("idempotency-key", "custom")],
        Some(json!({ "schema_revision": schema_rev(false, None), "expected_tasks": env.config_task_revisions(PID).await, "values": { "mode": "personal" } })),
    )).await;
    assert_ok(status, &body, StatusCode::OK);
    env
}

async fn prepare(env: &HttpEnv, key: &str, upload: &Value, target: Value) -> (StatusCode, Value) {
    let revision = format!("\"{}\"", env.get_plugin_rev(PID).await);
    let (status, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{PID}/upgrades/prepare"),
            Some(TOKEN),
            &[("if-match", &revision), ("idempotency-key", key)],
            Some(json!({
                "upload_id": upload["upload_id"], "version": "1.1.0",
                "state_policy": "preserve", "target_config": target
            })),
        ))
        .await;
    (status, body)
}

fn defaults() -> Value {
    json!({ "use_schema_defaults": true, "values": {} })
}

#[tokio::test]
async fn explicit_target_defaults_resolve_before_digest_and_preserve_compatible_state() {
    let env = installed_with_custom_config().await;
    let manifest = task_manifest_with_options(PID, "1.1.0", 1, false, &[]);
    let mut schema: Value = serde_json::from_str(&sample_schema(false, None)).unwrap();
    let fields = schema["properties"].as_object_mut().unwrap();
    let defaulted = fields.remove("mode").unwrap();
    fields.insert("profile".to_string(), defaulted);
    schema["required"] = json!(["profile"]);
    let schema = serde_json::to_vec(&schema).unwrap();
    let new = build_stored_zip(&[
        ("plugin.toml", manifest.as_bytes()),
        ("schemas/config.schema.json", &schema),
        ("schemas/task.schema.json", br#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","additionalProperties":false,"properties":{}}"#),
        ("components/worker.wasm", task_wasm()),
    ]);
    let upload = env.upload_pkg(&new, "upload").await;
    let (status, body) = prepare(&env, "no-flag", &upload, json!({"values": {}})).await;
    assert_err(
        status,
        &body,
        StatusCode::BAD_REQUEST,
        "plugin.config_invalid",
    );
    let (status, body) = prepare(&env, "defaults", &upload, defaults()).await;
    let prep = &assert_ok(status, &body, StatusCode::ACCEPTED)["result"];
    assert_eq!(prep["config_diff"]["existing_valid"], false);
    assert_eq!(prep["state_diff"]["preserve_allowed"], true);
    let canonical = serde_json::to_vec(&json!({
        "schema_revision": prep["config_diff"]["new_schema_revision"],
        "values": { "profile": "ok" }
    }))
    .unwrap();
    assert_eq!(
        prep["target_config_digest"],
        format!("sha256:{:x}", Sha256::digest(canonical))
    );
    let revision = format!("\"{}\"", env.get_plugin_rev(PID).await);
    let (status, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{PID}/upgrade"),
            Some(TOKEN),
            &[("if-match", &revision), ("idempotency-key", "execute")],
            Some(json!({
                "preparation_id": prep["preparation_id"], "consent_token": prep["consent_token"],
                "target_config_digest": prep["target_config_digest"],
                "state_policy": "preserve", "grants": []
            })),
        ))
        .await;
    assert_eq!(
        assert_ok(status, &body, StatusCode::ACCEPTED)["state"],
        "succeeded"
    );
    let (status, _, body) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/{PID}/config"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_eq!(
        assert_ok(status, &body, StatusCode::OK)["values"],
        json!({"profile": "ok"})
    );
}

#[tokio::test]
async fn explicit_defaults_reject_overrides_missing_required_values_and_state_mismatch() {
    let env = installed_with_custom_config().await;
    let revision = env.get_plugin_rev(PID).await;
    let pkg = build_task_package(PID, "1.1.0", 1, false);
    let upload = env.upload_pkg(&pkg, "upload").await;
    for (field, value, error) in [
        (
            "values",
            json!({"mode": "override"}),
            "plugin.invalid_input",
        ),
        (
            "secrets",
            json!({"api_secret": {"action": "keep"}}),
            "request.invalid",
        ),
    ] {
        let mut mixed = defaults();
        mixed[field] = value;
        let (status, body) = prepare(&env, field, &upload, mixed).await;
        assert_err(status, &body, StatusCode::BAD_REQUEST, error);
    }
    let required = build_task_package(PID, "1.1.0", 1, true);
    let upload = env.upload_pkg(&required, "upload-required").await;
    let (status, body) = prepare(&env, "missing-required-value", &upload, defaults()).await;
    assert_err(
        status,
        &body,
        StatusCode::BAD_REQUEST,
        "plugin.config_invalid",
    );
    let incompatible = build_task_package(PID, "1.1.0", 2, false);
    let upload = env.upload_pkg(&incompatible, "upload-mismatch").await;
    let (status, body) = prepare(&env, "schema", &upload, defaults()).await;
    assert_err(
        status,
        &body,
        StatusCode::CONFLICT,
        "plugin.state_schema_mismatch",
    );
    assert_eq!(env.get_plugin_rev(PID).await, revision);
}
