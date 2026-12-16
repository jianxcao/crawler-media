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

async fn switch(env: &HttpEnv, key: &str, source: Value, grants: &[Value]) -> (StatusCode, Value) {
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
    let old = env
        .install_pkg(&package("1.0.0"), None, json!(grants))
        .await;
    env.enable_plugin(PID, old["revision"].as_i64().unwrap(), "enable")
        .await;
    let revision = env.get_plugin_rev(PID).await;
    let upload = env.upload_pkg(&package("1.1.0"), None, "upload").await;
    let source = json!({ "upload_id": upload["upload_id"], "version": "1.1.0" });
    for (key, scope) in [
        ("other-site", json!({ "Site": c })),
        ("global", json!("Global")),
    ] {
        let (status, body) = switch(&env, key, source.clone(), &[grant("read:sites", scope)]).await;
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
    let old = env
        .install_pkg(&package("1.0.0"), None, json!([current]))
        .await;
    env.enable_plugin(PID, old["revision"].as_i64().unwrap(), "enable")
        .await;
    let revision = env.get_plugin_rev(PID).await;
    let upload = env.upload_pkg(&package("1.1.0"), None, "upload").await;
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
    env.install_pkg(&package("1.0.0"), None, json!(grants))
        .await;
    let upload = env.upload_pkg(&package("1.1.0"), None, "upload").await;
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
    let old = env
        .install_pkg(&package("1.0.0"), None, json!([old_grant]))
        .await;
    let dl = env.insert_downloader("Only");
    let narrowed = grant(
        "read:downloads",
        json!({ "Object": { "kind": "downloader", "id": dl } }),
    );
    let upload = env.upload_pkg(&package("1.1.0"), None, "upload").await;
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
