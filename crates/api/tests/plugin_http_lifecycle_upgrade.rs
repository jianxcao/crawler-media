#[path = "plugin_http_support/mod.rs"]
mod plugin_http_support;
mod round32_defaults {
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

    async fn prepare(
        env: &HttpEnv,
        key: &str,
        upload: &Value,
        target: Value,
    ) -> (StatusCode, Value) {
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
}
mod round32_grants {
    use super::{
        HttpEnv, StatusCode, TOKEN, assert_err, assert_ok, build_task_package_custom, req_json,
    };
    use serde_json::{Value, json};

    const PID: &str = "org.example.scopereview";

    fn package(version: &str) -> Vec<u8> {
        build_task_package_custom(
            PID,
            version,
            1,
            false,
            None,
            false,
            &["read:sites", "read:downloads"],
        )
    }

    fn grant(capability: &str, scope: Value) -> Value {
        json!({ "capability": capability, "scope": scope, "sensitive": false })
    }

    async fn switch(
        env: &HttpEnv,
        key: &str,
        source: Value,
        grants: &[Value],
    ) -> (StatusCode, Value) {
        let revision = format!("\"{}\"", env.get_plugin_rev(PID).await);
        let mut request = source;
        request["state_policy"] = json!("preserve");
        request["target_config"] = json!({ "values": { "mode": "ok" } });
        let (status, _, body) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/plugins/{PID}/upgrades/prepare"),
                Some(TOKEN),
                &[
                    ("if-match", &revision),
                    ("idempotency-key", &format!("prep-{key}")),
                ],
                Some(request.clone()),
            ))
            .await;
        let prep = &assert_ok(status, &body, StatusCode::ACCEPTED)["result"];
        let mut execute = json!({
            "preparation_id": prep["preparation_id"], "consent_token": prep["consent_token"],
            "grants": grants, "state_policy": "preserve",
            "target_config_digest": prep["target_config_digest"],
        });
        let action = if let Some(hash) = request.get("package_hash") {
            execute["package_hash"] = hash.clone();
            "rollback"
        } else {
            "upgrade"
        };
        let (status, _, body) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/plugins/{PID}/{action}"),
                Some(TOKEN),
                &[("if-match", &revision), ("idempotency-key", key)],
                Some(execute),
            ))
            .await;
        (status, body)
    }

    #[tokio::test]
    async fn upgrade_keeps_scope_ceiling_before_draining_the_active_package() {
        let env = HttpEnv::new().await;
        let a = env.insert_site("A");
        let b = env.insert_site("B");
        let c = env.insert_site("C");
        let grants = [
            grant("read:sites", json!({ "Site": a })),
            grant("read:sites", json!({ "Site": b })),
            grant("read:downloads", json!("Global")),
        ];
        let old = env.install_pkg(&package("1.0.0"), json!(grants)).await;
        env.enable_plugin(PID, old["revision"].as_i64().unwrap(), "enable")
            .await;
        let revision = env.get_plugin_rev(PID).await;
        let upload = env.upload_pkg(&package("1.1.0"), "upload").await;
        let source = json!({ "upload_id": upload["upload_id"], "version": "1.1.0" });
        for (key, scope) in [
            ("other-site", json!({ "Site": c })),
            ("global", json!("Global")),
        ] {
            let (status, body) =
                switch(&env, key, source.clone(), &[grant("read:sites", scope)]).await;
            assert_err(status, &body, StatusCode::CONFLICT, "plugin.consent_stale");
            assert_eq!(env.get_plugin_rev(PID).await, revision);
        }

        // A may be deselected; B retains its identity through the equivalent object representation.
        let dl = env.insert_downloader("Selected");
        let selected = [
            grant(
                "read:sites",
                json!({ "Object": { "kind": "site", "id": format!("site:{b}") } }),
            ),
            grant(
                "read:downloads",
                json!({ "Object": { "kind": "downloader", "id": dl } }),
            ),
        ];
        let (status, body) = switch(&env, "selected", source, &selected).await;
        assert_eq!(
            assert_ok(status, &body, StatusCode::ACCEPTED)["state"],
            "succeeded"
        );
        let active = json!(env.state.store().get_plugin_grants(PID).unwrap());
        let active = active.as_array().unwrap();
        assert_eq!(active.len(), selected.len());
        assert!(selected.iter().all(|grant| active.contains(grant)));
    }

    #[tokio::test]
    async fn duplicate_scope_aliases_leave_the_running_package_enabled() {
        let env = HttpEnv::new().await;
        let site = env.insert_site("Selected");
        let current = grant("read:sites", json!({ "Site": site }));
        let old = env.install_pkg(&package("1.0.0"), json!([current])).await;
        env.enable_plugin(PID, old["revision"].as_i64().unwrap(), "enable")
            .await;
        let revision = env.get_plugin_rev(PID).await;
        let upload = env.upload_pkg(&package("1.1.0"), "upload").await;
        let source = json!({ "upload_id": upload["upload_id"], "version": "1.1.0" });
        let alias = grant(
            "read:sites",
            json!({ "Object": { "kind": "site", "id": format!("site:{site}") } }),
        );
        let (status, body) = switch(&env, "duplicates", source, &[current, alias]).await;
        assert_err(
            status,
            &body,
            StatusCode::BAD_REQUEST,
            "plugin.invalid_input",
        );
        let (status, _, body) = env
            .send(req_json(
                "GET",
                &format!("/api/v1/plugins/{PID}"),
                Some(TOKEN),
                &[],
                None,
            ))
            .await;
        let active = assert_ok(status, &body, StatusCode::OK);
        assert_eq!(active["revision"], revision);
        assert_eq!(active["package_hash"], old["package_hash"]);
        assert_eq!(active["enabled"], true);
        assert_eq!(active["lifecycle"], "enabled");
    }

    #[tokio::test]
    async fn distinct_object_kind_and_id_pairs_survive_a_package_switch() {
        let env = HttpEnv::new().await;
        let grants = [
            grant(
                "read:downloads",
                json!({ "Object": { "kind": "device", "id": "group:west" } }),
            ),
            grant(
                "read:downloads",
                json!({ "Object": { "kind": "device:group", "id": "west" } }),
            ),
        ];
        env.install_pkg(&package("1.0.0"), json!(grants)).await;
        let upload = env.upload_pkg(&package("1.1.0"), "upload").await;
        let source = json!({ "upload_id": upload["upload_id"], "version": "1.1.0" });
        let (status, body) = switch(&env, "both", source, &grants).await;
        assert_eq!(
            assert_ok(status, &body, StatusCode::ACCEPTED)["state"],
            "succeeded"
        );
        let saved = json!(env.state.store().get_plugin_grants(PID).unwrap());
        let saved = saved.as_array().unwrap();
        assert_eq!(saved.len(), grants.len());
        assert!(grants.iter().all(|grant| saved.contains(grant)));
    }

    #[tokio::test]
    async fn rollback_uses_current_scopes_not_historical_package_grants() {
        let env = HttpEnv::new().await;
        let old_grant = grant("read:downloads", json!("Global"));
        let old = env.install_pkg(&package("1.0.0"), json!([old_grant])).await;
        let dl = env.insert_downloader("Only");
        let narrowed = grant(
            "read:downloads",
            json!({ "Object": { "kind": "downloader", "id": dl } }),
        );
        let upload = env.upload_pkg(&package("1.1.0"), "upload").await;
        let source = json!({ "upload_id": upload["upload_id"], "version": "1.1.0" });
        let (status, body) = switch(&env, "narrow", source, &[narrowed]).await;
        assert_eq!(
            assert_ok(status, &body, StatusCode::ACCEPTED)["state"],
            "succeeded"
        );

        let revision = env.get_plugin_rev(PID).await;
        let history = json!({ "package_hash": old["package_hash"], "version": "1.0.0" });
        let (status, body) = switch(&env, "historical", history.clone(), &[old_grant]).await;
        assert_err(status, &body, StatusCode::CONFLICT, "plugin.consent_stale");
        assert_eq!(env.get_plugin_rev(PID).await, revision);

        let alias = grant(
            "read:downloads",
            json!({
                "Object": { "kind": "downloader", "id": format!("DOWNLOADER:{dl}").to_uppercase() }
            }),
        );
        let (status, body) = switch(&env, "same-object", history, &[alias]).await;
        assert_eq!(
            assert_ok(status, &body, StatusCode::ACCEPTED)["state"],
            "succeeded"
        );
    }
}
mod round32_tasks {
    use super::{
        HttpEnv, StatusCode, TOKEN, assert_err, assert_ok, build_task_package,
        plugin_http_support::assert_paged, req_json,
    };
    use serde_json::{Value, json};

    const PID: &str = "org.example.upgradetasks";

    async fn installed() -> HttpEnv {
        let env = HttpEnv::new().await;
        let old = build_task_package(PID, "1.0.0", 1, false);
        let detail = env.install_pkg(&old, json!([])).await;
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
        let upload = env.upload_pkg(&new, "upload").await;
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
}

use axum::http::StatusCode;
use plugin_http_support::{
    HttpEnv, TOKEN, assert_err, assert_ok, etag, location,
    pkg::{build_task_package, build_task_package_custom},
    req_json,
};
use serde_json::json;

#[tokio::test]
async fn lifecycle_enable_idempotency_replay_and_conflict() {
    let env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    let pkg = build_task_package("org.example.life1", "1.0.0", 1, false);
    let detail = env.install_pkg(&pkg, json!([])).await;
    let if_match = format!("\"{}\"", detail["revision"].as_i64().unwrap());

    let (st_e1, h_e1, b_e1) = env
        .send(req_json(
            "POST",
            "/api/v1/plugins/org.example.life1/enable",
            Some(TOKEN),
            &[("if-match", &if_match), ("idempotency-key", "life-en-1")],
            Some(json!({})),
        ))
        .await;
    let op_e1 = assert_ok(st_e1, &b_e1, StatusCode::ACCEPTED);
    assert_eq!(
        location(&h_e1),
        format!(
            "/api/v1/plugin-operations/{}",
            op_e1["operation_id"].as_str().unwrap()
        )
    );
    assert_eq!(etag(&h_e1), format!("\"{}\"", op_e1["revision"]));

    // Replay with original If-Match after revision advanced -> replays original 202.
    let (st_e2, _, b_e2) = env
        .send(req_json(
            "POST",
            "/api/v1/plugins/org.example.life1/enable",
            Some(TOKEN),
            &[("if-match", &if_match), ("idempotency-key", "life-en-1")],
            Some(json!({})),
        ))
        .await;
    assert_eq!(
        assert_ok(st_e2, &b_e2, StatusCode::ACCEPTED)["operation_id"],
        op_e1["operation_id"]
    );

    let (st_ic, _, b_ic) = env
        .send(req_json(
            "POST",
            "/api/v1/plugins/org.example.life1/disable",
            Some(TOKEN),
            &[("if-match", &if_match), ("idempotency-key", "life-en-1")],
            Some(json!({})),
        ))
        .await;
    assert_err(
        st_ic,
        &b_ic,
        StatusCode::CONFLICT,
        "plugin.idempotency_conflict",
    );

    let (st_miss, _, b_miss) = env
        .send(req_json(
            "POST",
            "/api/v1/plugins/org.example.life1/disable",
            Some(TOKEN),
            &[("if-match", &if_match)],
            Some(json!({})),
        ))
        .await;
    assert_err(
        st_miss,
        &b_miss,
        StatusCode::BAD_REQUEST,
        "plugin.invalid_input",
    );

    let long_key = "k".repeat(257);
    let (st_long, _, b_long) = env
        .send(req_json(
            "POST",
            "/api/v1/plugins/org.example.life1/disable",
            Some(TOKEN),
            &[("if-match", &if_match), ("idempotency-key", &long_key)],
            Some(json!({})),
        ))
        .await;
    assert_err(
        st_long,
        &b_long,
        StatusCode::BAD_REQUEST,
        "plugin.invalid_input",
    );
}

#[tokio::test]
async fn lifecycle_disable_and_uninstall_routes() {
    let env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    let pkg = build_task_package("org.example.life2", "1.0.0", 1, false);
    let detail = env.install_pkg(&pkg, json!([])).await;
    env.enable_plugin(
        "org.example.life2",
        detail["revision"].as_i64().unwrap(),
        "en-l2",
    )
    .await;

    let (st_g, _, b_g) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/org.example.life2",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let rev_en = assert_ok(st_g, &b_g, StatusCode::OK)["revision"]
        .as_i64()
        .unwrap();
    env.disable_plugin("org.example.life2", rev_en, "dis-l2")
        .await;

    let (st_g2, _, b_g2) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/org.example.life2",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let rev_dis = assert_ok(st_g2, &b_g2, StatusCode::OK)["revision"]
        .as_i64()
        .unwrap();
    let (st_un, h_un, b_un) = env
        .send(req_json(
            "POST",
            "/api/v1/plugins/org.example.life2/uninstall",
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev_dis}\"")),
                ("idempotency-key", "un-l2"),
            ],
            Some(json!({ "remove_private_data": true })),
        ))
        .await;
    let op_un = assert_ok(st_un, &b_un, StatusCode::ACCEPTED);
    assert!(location(&h_un).starts_with("/api/v1/plugin-operations/"));
    assert_eq!(op_un["state"], "succeeded");
}

#[tokio::test]
async fn round32_sensitive_diff_upgrade_keeps_each_existing_scope() {
    let env = HttpEnv::new().await;
    let pid = "org.example.upgradereview";
    let old = build_task_package_custom(
        pid,
        "1.0.0",
        1,
        false,
        None,
        false,
        &["read:sites", "read:downloads"],
    );
    let mut grants = Vec::new();
    for name in ["A", "B"] {
        grants.push(json!({
            "capability": "read:sites", "sensitive": false,
            "scope": { "Site": env.insert_site(name) }
        }));
        grants.push(json!({
            "capability": "read:downloads", "sensitive": false,
            "scope": { "Object": { "kind": "downloader", "id": env.insert_downloader(name) } }
        }));
    }
    let detail = env.install_pkg(&old, json!(grants)).await;
    let revision = detail["revision"].as_i64().unwrap();
    let new = build_task_package_custom(
        pid,
        "1.1.0",
        1,
        false,
        None,
        false,
        &[
            "read:sites",
            "read:downloads",
            "command:downloader.delete-files",
        ],
    );
    let upload = env.upload_pkg(&new, "upgrade-review-upload").await;
    let (status, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/upgrades/prepare"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{revision}\"")),
                ("idempotency-key", "upgrade-review"),
            ],
            Some(json!({
                "version": "1.1.0", "upload_id": upload["upload_id"],
                "target_config": { "values": { "mode": "ok" } }, "state_policy": "preserve"
            })),
        ))
        .await;
    let op = assert_ok(status, &body, StatusCode::ACCEPTED);
    assert_eq!(op["state"], "succeeded");
    assert_eq!(op["result"]["base_revision"], revision);
    assert_eq!(env.get_plugin_rev(pid).await, revision);
    let diff = &op["result"]["grant_diff"];
    let kept = diff["kept"].as_array().unwrap();
    assert_eq!(kept.len(), grants.len());
    for grant in grants {
        assert!(kept.contains(&grant), "missing {grant}");
    }
    let added = diff["added"].as_array().unwrap();
    assert_eq!(added.len(), 1);
    assert_eq!(added[0]["capability"], "command:downloader.delete-files");
    assert_eq!(added[0]["sensitive"], true);
}

#[tokio::test]
async fn upgrade_preserve_auto_drains_enabled_plugin() {
    let env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    let pkg1 = build_task_package("org.example.upgp", "1.0.0", 1, false);
    let d1 = env.install_pkg(&pkg1, json!([])).await;
    env.enable_plugin("org.example.upgp", d1["revision"].as_i64().unwrap(), "en-1")
        .await;

    let (st_g, _, b_g) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/org.example.upgp",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let rev_en = assert_ok(st_g, &b_g, StatusCode::OK)["revision"]
        .as_i64()
        .unwrap();
    let (st_sc, _, b_sc) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/org.example.upgp/config-schema",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let srev = assert_ok(st_sc, &b_sc, StatusCode::OK)["schema_revision"]
        .as_str()
        .unwrap()
        .to_string();

    let pkg2 = build_task_package("org.example.upgp", "1.1.0", 1, false);
    let up2 = env.upload_pkg(&pkg2, "up-v2").await;
    let (st_p2, _, b_p2) = env
        .send(req_json("POST", "/api/v1/plugins/org.example.upgp/upgrades/prepare", Some(TOKEN), &[("if-match", &format!("\"{rev_en}\"")), ("idempotency-key", "upg-p-2")], Some(json!({
            "version": "1.1.0", "upload_id": up2["upload_id"],
            "target_config": { "schema_revision": srev, "values": { "mode": "v2" } }, "state_policy": "preserve"
        }))))
        .await;
    let prep = assert_ok(st_p2, &b_p2, StatusCode::ACCEPTED)["result"].clone();
    let (st_u2, h_u2, b_u2) = env
        .send(req_json("POST", "/api/v1/plugins/org.example.upgp/upgrade", Some(TOKEN), &[("if-match", &format!("\"{rev_en}\"")), ("idempotency-key", "upg-e-2")], Some(json!({
            "preparation_id": prep["preparation_id"], "consent_token": prep["consent_token"], "grants": [],
            "state_policy": "preserve", "target_config_digest": prep["config_diff"]["target_config_digest"]
        }))))
        .await;
    let upg_op = assert_ok(st_u2, &b_u2, StatusCode::ACCEPTED);
    assert!(location(&h_u2).starts_with("/api/v1/plugin-operations/"));
    assert_eq!(upg_op["state"], "succeeded");
}

#[tokio::test]
async fn upgrade_preserve_rejects_state_schema_mismatch() {
    let env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    let pkg1 = build_task_package("org.example.upgm", "1.0.0", 1, false);
    let d1 = env.install_pkg(&pkg1, json!([])).await;
    let rev1 = d1["revision"].as_i64().unwrap();
    let (st_sc, _, b_sc) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/org.example.upgm/config-schema",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let srev = assert_ok(st_sc, &b_sc, StatusCode::OK)["schema_revision"]
        .as_str()
        .unwrap()
        .to_string();

    let pkg2 = build_task_package("org.example.upgm", "2.0.0", 2, false);
    let up2 = env.upload_pkg(&pkg2, "up-mm").await;
    let (st_bad, _, b_bad) = env
        .send(req_json("POST", "/api/v1/plugins/org.example.upgm/upgrades/prepare", Some(TOKEN), &[("if-match", &format!("\"{rev1}\"")), ("idempotency-key", "upg-p-bad")], Some(json!({
            "version": "2.0.0", "upload_id": up2["upload_id"],
            "target_config": { "schema_revision": srev, "values": { "mode": "v2" } }, "state_policy": "preserve"
        }))))
        .await;
    assert_err(
        st_bad,
        &b_bad,
        StatusCode::CONFLICT,
        "plugin.state_schema_mismatch",
    );
}

#[tokio::test]
async fn upgrade_reset_and_rollback_with_reauth_succeed() {
    let env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    let pkg1 = build_task_package("org.example.rb", "1.0.0", 1, false);
    let d1 = env.install_pkg(&pkg1, json!([])).await;
    let hash1 = d1["package_hash"].as_str().unwrap().to_string();
    let rev1 = d1["revision"].as_i64().unwrap();
    let (st_sc, _, b_sc) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/org.example.rb/config-schema",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let srev = assert_ok(st_sc, &b_sc, StatusCode::OK)["schema_revision"]
        .as_str()
        .unwrap()
        .to_string();

    let pkg2 = build_task_package("org.example.rb", "2.0.0", 2, false);
    let up2 = env.upload_pkg(&pkg2, "up-rb-2").await;
    let (st_p2, _, b_p2) = env
        .send(req_json("POST", "/api/v1/plugins/org.example.rb/upgrades/prepare", Some(TOKEN), &[("if-match", &format!("\"{rev1}\"")), ("idempotency-key", "rb-up-p")], Some(json!({
            "version": "2.0.0", "upload_id": up2["upload_id"], "target_config": { "schema_revision": srev, "values": { "mode": "v2" } }, "state_policy": "reset"
        }))))
        .await;
    let prep2 = assert_ok(st_p2, &b_p2, StatusCode::ACCEPTED)["result"].clone();
    let reauth_up = env.reauth("plugin:upgrade").await;
    let (st_u2, _, b_u2) = env
        .send(req_json("POST", "/api/v1/plugins/org.example.rb/upgrade", Some(TOKEN), &[("if-match", &format!("\"{rev1}\"")), ("idempotency-key", "rb-up-e")], Some(json!({
            "preparation_id": prep2["preparation_id"], "consent_token": prep2["consent_token"], "grants": [],
            "state_policy": "reset", "target_config_digest": prep2["config_diff"]["target_config_digest"], "reauth_token": reauth_up
        }))))
        .await;
    assert_eq!(
        assert_ok(st_u2, &b_u2, StatusCode::ACCEPTED)["state"],
        "succeeded"
    );

    let (st_g, _, b_g) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/org.example.rb",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let rev2 = assert_ok(st_g, &b_g, StatusCode::OK)["revision"]
        .as_i64()
        .unwrap();
    let (st_prb, _, b_prb) = env
        .send(req_json("POST", "/api/v1/plugins/org.example.rb/upgrades/prepare", Some(TOKEN), &[("if-match", &format!("\"{rev2}\"")), ("idempotency-key", "rb-prep")], Some(json!({
            "version": "1.0.0", "package_hash": hash1, "target_config": { "schema_revision": srev, "values": { "mode": "ok" } }, "state_policy": "reset"
        }))))
        .await;
    let prep_rb = assert_ok(st_prb, &b_prb, StatusCode::ACCEPTED)["result"].clone();
    let reauth_rb = env.reauth("plugin:rollback").await;
    let (st_rb, h_rb, b_rb) = env
        .send(req_json("POST", "/api/v1/plugins/org.example.rb/rollback", Some(TOKEN), &[("if-match", &format!("\"{rev2}\"")), ("idempotency-key", "rb-exec")], Some(json!({
            "package_hash": hash1, "preparation_id": prep_rb["preparation_id"], "consent_token": prep_rb["consent_token"], "grants": [],
            "state_policy": "reset", "target_config_digest": prep_rb["config_diff"]["target_config_digest"], "reauth_token": reauth_rb
        }))))
        .await;
    assert_eq!(
        assert_ok(st_rb, &b_rb, StatusCode::ACCEPTED)["state"],
        "succeeded"
    );
    assert!(location(&h_rb).starts_with("/api/v1/plugin-operations/"));
}

#[tokio::test]
async fn state_reset_prepare_and_execute_with_http_security_scopes() {
    let env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    let site_id = env.insert_site("Reset Scope Site");
    let pkg = build_task_package("org.example.srhttp", "1.0.0", 1, false);
    let d = env.install_pkg(&pkg, json!([])).await;
    let rev = d["revision"].as_i64().unwrap();

    let (st_bad, _, b_bad) = env
        .send(req_json(
            "POST",
            "/api/v1/plugins/org.example.srhttp/state/reset/prepare",
            Some(TOKEN),
            &[],
            Some(json!({ "security_scopes": [{ "site_id": uuid::Uuid::new_v4() }] })),
        ))
        .await;
    assert_err(
        st_bad,
        &b_bad,
        StatusCode::BAD_REQUEST,
        "plugin.scope_invalid",
    );

    let scopes = json!(["global", { "site_id": site_id }]);
    let (st_pr, _, b_pr) = env
        .send(req_json(
            "POST",
            "/api/v1/plugins/org.example.srhttp/state/reset/prepare",
            Some(TOKEN),
            &[],
            Some(json!({ "security_scopes": scopes })),
        ))
        .await;
    let prep = assert_ok(st_pr, &b_pr, StatusCode::OK);
    let reauth = env.reauth("plugin:state-reset").await;
    let (st_ex, h_ex, b_ex) = env
        .send(req_json("POST", "/api/v1/plugins/org.example.srhttp/state/reset", Some(TOKEN), &[("if-match", &format!("\"{rev}\"")), ("idempotency-key", "sr-exec-1")], Some(json!({
            "security_scopes": scopes, "consent_token": prep["consent_token"], "reauth_token": reauth
        }))))
        .await;
    assert_eq!(
        assert_ok(st_ex, &b_ex, StatusCode::ACCEPTED)["state"],
        "succeeded"
    );
    assert!(location(&h_ex).starts_with("/api/v1/plugin-operations/"));
}

#[tokio::test]
async fn upgrade_prepare_artifact_missing_sanitizes_filesystem_path() {
    let env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    let pkg1 = build_task_package("org.example.missart", "1.0.0", 1, false);
    let d1 = env.install_pkg(&pkg1, json!([])).await;
    let hash1 = d1["package_hash"].as_str().unwrap().to_string();
    let rev1 = d1["revision"].as_i64().unwrap();
    let pkg2 = build_task_package("org.example.missart", "1.1.0", 1, false);
    let up2 = env.upload_pkg(&pkg2, "up-miss-2").await;
    let srev = plugin_http_support::pkg::schema_rev(false, None);
    let (st_p, _, b_p) = env
        .send(req_json("POST", "/api/v1/plugins/org.example.missart/upgrades/prepare", Some(TOKEN), &[("if-match", &format!("\"{rev1}\"")), ("idempotency-key", "miss-up-p")], Some(json!({
            "version": "1.1.0", "upload_id": up2["upload_id"], "target_config": { "schema_revision": srev, "values": { "mode": "ok" } }, "state_policy": "preserve"
        }))))
        .await;
    let prep = assert_ok(st_p, &b_p, StatusCode::ACCEPTED)["result"].clone();
    let (st_u, _, b_u) = env
        .send(req_json("POST", "/api/v1/plugins/org.example.missart/upgrade", Some(TOKEN), &[("if-match", &format!("\"{rev1}\"")), ("idempotency-key", "miss-up-e")], Some(json!({
            "preparation_id": prep["preparation_id"], "consent_token": prep["consent_token"], "grants": [],
            "state_policy": "preserve", "target_config_digest": prep["config_diff"]["target_config_digest"]
        }))))
        .await;
    assert_eq!(
        assert_ok(st_u, &b_u, StatusCode::ACCEPTED)["state"],
        "succeeded"
    );

    let data_dir = env.state.store().data_dir().to_path_buf();
    let pkg_dir = data_dir.join("plugins").join("packages").join(&hash1);
    std::fs::remove_dir_all(&pkg_dir).unwrap();
    let rev2 = env.get_plugin_rev("org.example.missart").await;
    let (st_404, _, b_404) = env
        .send(req_json("POST", "/api/v1/plugins/org.example.missart/upgrades/prepare", Some(TOKEN), &[("if-match", &format!("\"{rev2}\"")), ("idempotency-key", "miss-rb-p")], Some(json!({
            "version": "1.0.0", "package_hash": hash1, "target_config": { "schema_revision": srev, "values": { "mode": "ok" } }, "state_policy": "preserve"
        }))))
        .await;
    let err_obj = assert_err(
        st_404,
        &b_404,
        StatusCode::NOT_FOUND,
        "plugin.artifact_missing",
    );
    let msg = err_obj["message"].as_str().unwrap();
    assert!(
        !msg.contains(&data_dir.display().to_string()) && !msg.contains("/plugins/packages/"),
        "404 leaked internal path: {msg}"
    );
}

#[tokio::test]
async fn idempotency_canonical_json_replays_reordered_keys_and_rejects_changes() {
    let env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    let pkg1 = build_task_package("org.example.canon", "1.0.0", 1, false);
    let d1 = env.install_pkg(&pkg1, json!([])).await;
    let rev1 = d1["revision"].as_i64().unwrap();
    let srev = plugin_http_support::pkg::schema_rev(false, None);
    let pkg2 = build_task_package("org.example.canon", "1.1.0", 1, false);
    let up2 = env.upload_pkg(&pkg2, "canon-up").await;
    let (st_p, _, b_p) = env
        .send(req_json("POST", "/api/v1/plugins/org.example.canon/upgrades/prepare", Some(TOKEN), &[("if-match", &format!("\"{rev1}\"")), ("idempotency-key", "canon-prep")], Some(json!({
            "version": "1.1.0", "upload_id": up2["upload_id"], "target_config": { "schema_revision": srev, "values": { "mode": "ok" } }, "state_policy": "preserve"
        }))))
        .await;
    let prep = assert_ok(st_p, &b_p, StatusCode::ACCEPTED)["result"].clone();
    let prep_id = prep["preparation_id"].as_str().unwrap();
    let consent = prep["consent_token"].as_str().unwrap();
    let digest = prep["config_diff"]["target_config_digest"]
        .as_str()
        .unwrap();

    let raw1 = format!(
        r#"{{"preparation_id":"{prep_id}","consent_token":"{consent}","grants":[],"state_policy":"preserve","target_config_digest":"{digest}"}}"#
    );
    let raw2 = format!(
        r#"{{  "target_config_digest": "{digest}", "grants": [], "state_policy": "preserve", "consent_token": "{consent}", "preparation_id": "{prep_id}"  }}"#
    );
    let raw_diff = format!(
        r#"{{"preparation_id":"{prep_id}","consent_token":"{consent}","grants":[],"state_policy":"reset","target_config_digest":"{digest}"}}"#
    );
    let make_raw_req = |raw: String| {
        axum::http::Request::builder()
            .method("POST")
            .uri("/api/v1/plugins/org.example.canon/upgrade")
            .header("authorization", format!("Bearer {TOKEN}"))
            .header("content-type", "application/json")
            .header("if-match", format!("\"{rev1}\""))
            .header("idempotency-key", "canon-upg-exec")
            .body(axum::body::Body::from(raw))
            .unwrap()
    };

    let (st1, _, b1) = env.send(make_raw_req(raw1)).await;
    let op1 = assert_ok(st1, &b1, StatusCode::ACCEPTED);
    let (st2, _, b2) = env.send(make_raw_req(raw2)).await;
    let op2 = assert_ok(st2, &b2, StatusCode::ACCEPTED);
    assert_eq!(op1["operation_id"], op2["operation_id"]);

    let (st3, _, b3) = env.send(make_raw_req(raw_diff)).await;
    assert_err(
        st3,
        &b3,
        StatusCode::CONFLICT,
        "plugin.idempotency_conflict",
    );
}

#[tokio::test]
async fn prepare_upgrade_resolves_semver_rollback_without_package_hash() {
    let env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    let pid = "org.example.rbver";
    let pkg1 = build_task_package(pid, "1.0.0", 1, false);
    let d1 = env.install_pkg(&pkg1, json!([])).await;
    let rev1 = d1["revision"].as_i64().unwrap();
    let srev = plugin_http_support::pkg::schema_rev(false, None);

    let pkg2 = build_task_package(pid, "2.0.0", 1, false);
    let up2 = env.upload_pkg(&pkg2, "rbver-up").await;
    let (st_p2, _, b_p2) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/upgrades/prepare"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev1}\"")),
                ("idempotency-key", "rbv-p2"),
            ],
            Some(json!({
                "version": "2.0.0",
                "upload_id": up2["upload_id"],
                "target_config": { "schema_revision": srev, "values": { "mode": "v2" } },
                "state_policy": "preserve"
            })),
        ))
        .await;
    let prep2 = assert_ok(st_p2, &b_p2, StatusCode::ACCEPTED)["result"].clone();
    let reauth = env.reauth("plugin:upgrade").await;
    let (st_u2, _, b_u2) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/upgrade"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev1}\"")),
                ("idempotency-key", "rbv-u2"),
            ],
            Some(json!({
                "preparation_id": prep2["preparation_id"],
                "consent_token": prep2["consent_token"],
                "grants": [],
                "state_policy": "preserve",
                "target_config_digest": prep2["config_diff"]["target_config_digest"],
                "reauth_token": reauth
            })),
        ))
        .await;
    assert_eq!(
        assert_ok(st_u2, &b_u2, StatusCode::ACCEPTED)["state"],
        "succeeded"
    );

    let (_, _, b_g) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/{pid}"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let rev2 = b_g["data"]["revision"].as_i64().unwrap();
    let (st_rb, _, b_rb) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/upgrades/prepare"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev2}\"")),
                ("idempotency-key", "rbv-rb"),
            ],
            Some(json!({
                "version": "1.0.0",
                "state_policy": "preserve",
                "target_config": { "schema_revision": srev, "values": { "mode": "ok" } }
            })),
        ))
        .await;
    let rb_prep = assert_ok(st_rb, &b_rb, StatusCode::ACCEPTED)["result"].clone();
    assert_eq!(rb_prep["version"], "1.0.0");

    let (st_bad, _, b_bad) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/upgrades/prepare"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev2}\"")),
                ("idempotency-key", "rbv-bad"),
            ],
            Some(json!({
                "version": "1.0.0",
                "upload_id": up2["upload_id"],
                "package_hash": d1["package_hash"],
                "state_policy": "preserve",
                "target_config": {}
            })),
        ))
        .await;
    assert_err(
        st_bad,
        &b_bad,
        StatusCode::BAD_REQUEST,
        "plugin.invalid_input",
    );
}
