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
    let detail = env.install_pkg(&old, None, json!([])).await;
    let (status, _, body) = env.send(req_json(
        "PUT",
        &format!("/api/v1/plugins/{PID}/config"),
        Some(TOKEN),
        &[("if-match", &format!("\"{}\"", detail["revision"])), ("idempotency-key", "custom")],
        Some(json!({ "schema_revision": schema_rev(false, None), "values": { "mode": "personal" } })),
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
    json!({ "use_schema_defaults": true, "values": {}, "secrets": {} })
}

#[tokio::test]
async fn explicit_target_defaults_resolve_before_digest_and_preserve_compatible_state() {
    let env = installed_with_custom_config().await;
    let manifest = task_manifest_with_options(PID, "1.1.0", 1, false, &[]);
    let schema = sample_schema(false, None).replace("\"mode\"", "\"profile\"");
    let new = build_stored_zip(&[
        ("plugin.toml", manifest.as_bytes()),
        ("schemas/config.schema.json", schema.as_bytes()),
        ("schemas/task.schema.json", br#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","additionalProperties":false,"properties":{}}"#),
        ("components/worker.wasm", task_wasm()),
    ]);
    let upload = env.upload_pkg(&new, None, "upload").await;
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
        "values": { "profile": "ok" }, "secrets": {}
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
async fn explicit_defaults_reject_overrides_missing_secrets_and_state_mismatch() {
    let env = installed_with_custom_config().await;
    let revision = env.get_plugin_rev(PID).await;
    let pkg = build_task_package(PID, "1.1.0", 1, false);
    let upload = env.upload_pkg(&pkg, None, "upload").await;
    for (field, value) in [
        ("values", json!({"mode": "override"})),
        ("secrets", json!({"api_secret": {"action": "keep"}})),
    ] {
        let mut mixed = defaults();
        mixed[field] = value;
        let (status, body) = prepare(&env, field, &upload, mixed).await;
        assert_err(
            status,
            &body,
            StatusCode::BAD_REQUEST,
            "plugin.invalid_input",
        );
    }
    let secret = build_task_package(PID, "1.1.0", 1, true);
    let upload = env.upload_pkg(&secret, None, "upload-secret").await;
    let (status, body) = prepare(&env, "required-secret", &upload, defaults()).await;
    assert_err(
        status,
        &body,
        StatusCode::BAD_REQUEST,
        "plugin.config_invalid",
    );
    let incompatible = build_task_package(PID, "1.1.0", 2, false);
    let upload = env.upload_pkg(&incompatible, None, "upload-mismatch").await;
    let (status, body) = prepare(&env, "schema", &upload, defaults()).await;
    assert_err(
        status,
        &body,
        StatusCode::CONFLICT,
        "plugin.state_schema_mismatch",
    );
    assert_eq!(env.get_plugin_rev(PID).await, revision);
}

fn nested_secret_pkg(version: &str, schema: &Value) -> Vec<u8> {
    let manifest = task_manifest_with_options(PID, version, 1, false, &[]);
    build_stored_zip(&[
        ("plugin.toml", manifest.as_bytes()),
        ("schemas/config.schema.json", &serde_json::to_vec(schema).unwrap()),
        ("schemas/task.schema.json", br#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","additionalProperties":false,"properties":{}}"#),
        ("components/worker.wasm", task_wasm()),
    ])
}

#[tokio::test]
async fn explicit_defaults_fill_public_siblings_of_a_kept_nested_secret() {
    let env = HttpEnv::new().await;
    let schema = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object", "additionalProperties": false,
        "properties": {
            "auth": {
                "type": "object", "additionalProperties": false, "required": ["label", "token"],
                "properties": {
                    "label": { "type": "string", "default": "standard" },
                    "token": { "type": "string", "x-ui": { "widget": "password" } }
                }
            }
        }
    });
    let detail = env
        .install_pkg(&nested_secret_pkg("1.0.0", &schema), None, json!([]))
        .await;
    let schema_revision = plugin_package::validate_config_schema(&schema)
        .unwrap()
        .schema_revision()
        .to_string();
    let (status, _, body) = env
        .send(req_json(
            "PUT",
            &format!("/api/v1/plugins/{PID}/config"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{}\"", detail["revision"])),
                ("idempotency-key", "nested"),
            ],
            Some(json!({
                "schema_revision": schema_revision,
                "values": { "auth": { "label": "custom" } },
                "secrets": { "auth.token": { "action":"replace", "value":"fixture-token" } }
            })),
        ))
        .await;
    assert_eq!(
        assert_ok(status, &body, StatusCode::OK)["secrets"]["auth.token"]["configured"],
        true
    );

    let upload = env
        .upload_pkg(&nested_secret_pkg("1.1.0", &schema), None, "upload-nested")
        .await;
    let (status, body) = prepare(&env, "ordinary", &upload, json!({"values": {}})).await;
    assert_err(
        status,
        &body,
        StatusCode::BAD_REQUEST,
        "plugin.config_invalid",
    );
    let (status, body) = prepare(&env, "defaults-nested", &upload, defaults()).await;
    let prep = &assert_ok(status, &body, StatusCode::ACCEPTED)["result"];
    let expected = json!({"auth":{"label":"standard"}});
    let canonical = serde_json::to_vec(&json!({
        "schema_revision": schema_revision, "values": expected, "secrets": {}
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
            &[
                ("if-match", &revision),
                ("idempotency-key", "execute-nested"),
            ],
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
    let cfg = assert_ok(status, &body, StatusCode::OK);
    assert_eq!(cfg["values"], expected);
    assert_eq!(cfg["secrets"]["auth.token"]["configured"], true);
}
