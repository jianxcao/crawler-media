use super::*;

fn build_site_task_ui_pkg(plugin_id: &str, remote_name: &str, ui_caps: &[&str]) -> Vec<u8> {
    let remote_js = b"export const remote = true;\n";
    let mut entries = std::collections::BTreeMap::new();
    entries.insert("ui/assets/remoteEntry.js".into(), remote_js.to_vec());
    entries.insert("components/worker.wasm".into(), task_wasm().to_vec());
    entries.insert(
        "schemas/task.schema.json".into(),
        br#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","additionalProperties":false,"properties":{"site_id":{"type":"string"}}}"#.to_vec(),
    );
    entries.insert(
        "schemas/config.schema.json".into(),
        br#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","additionalProperties":false,"properties":{}}"#.to_vec(),
    );
    let asset_manifest = serde_json::to_vec(&json!({
        "version": 1,
        "files": [{
            "path": "ui/assets/remoteEntry.js",
            "sha256": sha256_hex(remote_js),
            "size": remote_js.len(),
            "content_type": "application/javascript"
        }]
    }))
    .unwrap();
    let ui_caps_json = serde_json::to_string(ui_caps).unwrap();
    let manifest = format!(
        r#"manifest_version = 1
id = "{plugin_id}"
name = "Receipt Scope Test"
version = "1.0.0"
api = "1.0.0"
license = "MIT"
authors = ["Test"]
description = "C9 receipt scope test"
config_schema = "schemas/config.schema.json"
state_schema = 1

[[components]]
id = "worker"
entry = "components/worker.wasm"
world = "crawler:plugin/task-plugin@1.0.0"
permissions = ["kv", "read:history"]

[[components.tasks]]
id = "sync"
input_schema = "schemas/task.schema.json"
[components.tasks.schedule]
kind = "interval"
seconds = 300

[ui]
kind = "federation-react"
contract = "1.0.0"
react = "19.3.0"
react_dom = "19.3.0"
remote_name = "{remote_name}"
entry = "ui/assets/remoteEntry.js"
asset_manifest = "ui/asset-manifest.json"
capabilities = {ui_caps_json}

[[ui.surfaces]]
id = "main"
kind = "page"
expose = "./Page"
title = "Main"
"#
    );
    entries.insert("plugin.toml".into(), manifest.into_bytes());
    entries.insert("ui/asset-manifest.json".into(), asset_manifest);
    build_deterministic_cmplugin_zip(&entries).unwrap()
}

fn set_grants_live(
    env: &HttpEnv,
    pid: &str,
    pkg_hash: &str,
    grants: &[store::plugins::PluginGrant],
) {
    let pid_s = pid.to_string();
    let hash_s = pkg_hash.to_string();
    let rows: Vec<_> = grants
        .iter()
        .map(|g| {
            (
                g.capability.clone(),
                serde_json::to_string(&g.scope).unwrap(),
                i64::from(g.sensitive),
            )
        })
        .collect();
    env.state
        .store()
        .with_writer(store::Db::App, |c| {
            c.execute(
                "DELETE FROM plugin_grants WHERE plugin_id=?1 AND package_hash=?2",
                rusqlite::params![pid_s, hash_s],
            )?;
            for (cap, scope, sensitive) in rows {
                c.execute(
                    "INSERT INTO plugin_grants (plugin_id, package_hash, capability, object_scope, sensitive, status) VALUES (?1, ?2, ?3, ?4, ?5, 'granted')",
                    rusqlite::params![pid_s, hash_s, cap, scope, sensitive],
                )?;
            }
            Ok(())
        })
        .unwrap();
}

async fn enable_native_task(env: &HttpEnv, pid: &str) -> i64 {
    let rev0 = env
        .state
        .store()
        .get_plugin_task_binding(pid, "sync")
        .unwrap()
        .map_or(0, |b| b.definition_revision);
    let if_match = format!("\"{rev0}\"");
    let idem = format!("r697-enable-{pid}");
    let (st, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/tasks/sync/update"),
            Some(TOKEN),
            &[("if-match", &if_match), ("idempotency-key", &idem)],
            Some(json!({ "enabled": true, "schedule": { "interval_secs": 300 }, "config": {} })),
        ))
        .await;
    assert_ok(st, &body, StatusCode::ACCEPTED);
    env.state
        .store()
        .get_plugin_task_binding(pid, "sync")
        .unwrap()
        .unwrap()
        .definition_revision
}

fn seed_task_receipt(
    env: &HttpEnv,
    pid: &str,
    pkg_hash: &str,
    task_id: &str,
    site_id: domain::SiteId,
    key: &str,
    created_at: i64,
) {
    let op_id = uuid::Uuid::new_v4().to_string();
    let subject = serde_json::to_string(&store::plugins::PluginSubject::Task {
        plugin_id: pid.into(),
        task_id: task_id.into(),
    })
    .unwrap();
    let plugin_scope = serde_json::to_string(&Some(pid)).unwrap();
    let targets =
        serde_json::to_string(&[store::plugins::PluginGrantScope::Site(site_id)]).unwrap();
    let digest = [0u8; 32];
    env.state
        .store()
        .with_writer(store::Db::App, |c| {
            c.execute(
                "INSERT INTO plugin_operations (
                    operation_id, plugin_id, plugin_scope, subject, idempotency_key, kind,
                    canonical_method, canonical_path, body_digest, revision, generation,
                    state, phase, next_run_at, created_at, updated_at
                ) VALUES (?1,?2,?3,?4,?5,'site.check-in','POST','/task',?6,1,1,'succeeded','completed',NULL,?7,?7)",
                rusqlite::params![op_id, pid, plugin_scope, subject, key, digest.as_slice(), created_at],
            )?;
            c.execute(
                "INSERT INTO plugin_commands (
                    operation_id, command_class, package_hash, expected_revision, security_scope,
                    authority_generation, target_scopes, cause_id, cause_depth, cause_visited,
                    revision, attempt, claim_nonce, effect
                ) VALUES (?1,'runtime',?2,1,'{\"kind\":\"plugin\"}',1,?3,'task-seed',0,'[]',1,1,NULL,'confirmed')",
                rusqlite::params![op_id, pkg_hash, targets],
            )?;
            Ok(())
        })
        .unwrap();
}

fn visible_sites(
    all_receipts: &[store::plugins::PluginTaskReceiptSummary],
    body: &serde_json::Value,
) -> Vec<String> {
    let items = body["data"].as_array().unwrap();
    let ids: std::collections::HashSet<uuid::Uuid> = items
        .iter()
        .map(|r| r["operation_id"].as_str().unwrap().parse().unwrap())
        .collect();
    all_receipts
        .iter()
        .filter(|r| ids.contains(&r.operation_id))
        .flat_map(|r| &r.targets)
        .filter_map(|t| match t {
            store::plugins::PluginGrantScope::Site(s) => Some(s.to_string()),
            _ => None,
        })
        .collect()
}

async fn fetch_receipts(
    env: &HttpEnv,
    pid: &str,
    pkg_hash: &str,
    query: &str,
) -> (StatusCode, serde_json::Value) {
    let path = format!("/api/v1/plugins/{pid}/tasks/sync/receipts{query}");
    let req = req_json(
        "GET",
        &path,
        Some(TOKEN),
        &[("x-plugin-package", pkg_hash), ("x-plugin-generation", "1")],
        None,
    );
    let resp = tower::ServiceExt::oneshot(env.app.clone(), req)
        .await
        .unwrap();
    let st = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
    (st, body)
}

#[tokio::test]
async fn review_697_receipt_scope() {
    let env = HttpEnv::new().await;
    let site_a = env.insert_site("ScopeA");
    let site_b = env.insert_site("ScopeB");

    // 1. UI omits read:history; component grants read:history(site_b). Must NOT leak site_b.
    let pid1 = "org.example.r697taskonly";
    let pkg1 = build_site_task_ui_pkg(pid1, "r697TaskOnlyRemote", &["task:run:sync"]);
    let hash1 = sha256_hex(&pkg1);
    let grants1 = json!([
        { "capability": "task:run:sync", "scope": { "Site": site_a }, "sensitive": false },
        { "capability": "read:history", "scope": { "Site": site_b }, "sensitive": false },
    ]);
    let installed1 = env.install_pkg(&pkg1, grants1).await;
    env.enable_plugin(pid1, installed1["revision"].as_i64().unwrap(), "en-r697-1")
        .await;
    grant_ui_trust(&env, pid1).await;
    let _rev1 = enable_native_task(&env, pid1).await;
    seed_task_receipt(
        &env,
        pid1,
        &hash1,
        "sync",
        site_a,
        "r697-1-a",
        1_700_000_010,
    );
    seed_task_receipt(
        &env,
        pid1,
        &hash1,
        "sync",
        site_b,
        "r697-1-b",
        1_700_000_020,
    );
    let all1 = env
        .state
        .store()
        .list_plugin_task_receipts(pid1, "sync", None, Some(50))
        .unwrap()
        .items;
    assert_eq!(all1.len(), 3); // 1 unscoped update + 2 site-scoped runs
    let (st1, b1) = fetch_receipts(&env, pid1, &hash1, "").await;
    assert_eq!(st1, StatusCode::OK, "{b1}");
    assert_eq!(b1["data"].as_array().unwrap().len(), 1, "{b1}");
    assert_eq!(
        visible_sites(&all1, &b1),
        vec![site_a.to_string()],
        "component-only read:history must NOT leak site B or unscoped update: {b1}"
    );
    // Only component-side read:history -> 403 for UI.
    set_grants_live(
        &env,
        pid1,
        &hash1,
        &[store::plugins::PluginGrant {
            capability: "read:history".into(),
            scope: store::plugins::PluginGrantScope::Site(site_a),
            sensitive: false,
        }],
    );
    let (st1b, b1b) = fetch_receipts(&env, pid1, &hash1, "").await;
    assert_eq!(st1b, StatusCode::FORBIDDEN, "{b1b}");

    // 2. UI declares both task:run:sync and read:history.
    let pid2 = "org.example.r697both";
    let pkg2 = build_site_task_ui_pkg(pid2, "r697BothRemote", &["task:run:sync", "read:history"]);
    let hash2 = sha256_hex(&pkg2);
    let grants2 = json!([
        { "capability": "read:history", "scope": { "Site": site_a }, "sensitive": false },
    ]);
    let installed2 = env.install_pkg(&pkg2, grants2).await;
    env.enable_plugin(pid2, installed2["revision"].as_i64().unwrap(), "en-r697-2")
        .await;
    grant_ui_trust(&env, pid2).await;
    let _rev2 = enable_native_task(&env, pid2).await;
    // Order: site_b is NEWER (appears on raw page 1!), site_a is OLDER (hidden behind site_b).
    // Pre-pagination filtering must skip site_b and return site_a with next_cursor=null.
    seed_task_receipt(
        &env,
        pid2,
        &hash2,
        "sync",
        site_a,
        "r697-2-a1",
        1_700_000_010,
    );
    seed_task_receipt(
        &env,
        pid2,
        &hash2,
        "sync",
        site_b,
        "r697-2-b1",
        1_700_000_030,
    );
    let all2 = env
        .state
        .store()
        .list_plugin_task_receipts(pid2, "sync", None, Some(50))
        .unwrap()
        .items;
    assert_eq!(all2.len(), 3); // 1 unscoped update + 2 site-scoped runs

    // Only scoped read:history(site_a): filters out unscoped update & site_b BEFORE pagination.
    let (st2, b2) = fetch_receipts(&env, pid2, &hash2, "?limit=1").await;
    assert_eq!(st2, StatusCode::OK, "{b2}");
    assert_eq!(b2["data"].as_array().unwrap().len(), 1, "{b2}");
    assert_eq!(visible_sites(&all2, &b2), vec![site_a.to_string()]);
    assert!(b2["next_cursor"].is_null(), "{b2}");

    // Both task:run:sync(site_a) and read:history(site_b) -> both visible.
    set_grants_live(
        &env,
        pid2,
        &hash2,
        &[
            store::plugins::PluginGrant {
                capability: "task:run:sync".into(),
                scope: store::plugins::PluginGrantScope::Site(site_a),
                sensitive: false,
            },
            store::plugins::PluginGrant {
                capability: "read:history".into(),
                scope: store::plugins::PluginGrantScope::Site(site_b),
                sensitive: false,
            },
        ],
    );
    let (st3, b3) = fetch_receipts(&env, pid2, &hash2, "").await;
    assert_eq!(st3, StatusCode::OK, "{b3}");
    assert_eq!(visible_sites(&all2, &b3).len(), 2, "{b3}");

    // Revoke all grants -> 403.
    set_grants_live(&env, pid2, &hash2, &[]);
    let (st4, b4) = fetch_receipts(&env, pid2, &hash2, "").await;
    assert_eq!(st4, StatusCode::FORBIDDEN, "{b4}");
}
