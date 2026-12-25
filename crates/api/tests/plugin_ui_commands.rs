#[path = "plugin_ui_commands/catalog_contract.rs"]
mod catalog_contract;
#[path = "plugin_ui_commands/download_binding.rs"]
mod download_binding;
#[path = "plugin_http_support/mod.rs"]
mod plugin_http_support;

use std::collections::BTreeMap;

use axum::http::StatusCode;
use plugin_http_support::{HttpEnv, TOKEN, assert_ok, req_json};
use plugin_package::build_deterministic_cmplugin_zip;
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn build_cmd_ui_package(
    plugin_id: &str,
    version: &str,
    remote_name: &str,
    capabilities: &[&str],
) -> Vec<u8> {
    let remote_js = b"export const remote = true;\n";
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
    let caps_json = serde_json::to_string(capabilities).unwrap();
    let manifest = format!(
        r#"manifest_version = 1
id = "{plugin_id}"
name = "Command UI Plugin"
version = "{version}"
api = "1.0.0"
license = "MIT"
authors = ["Test"]
description = "UI query/command test plugin"
config_schema = "schemas/config.schema.json"
state_schema = 1

[ui]
kind = "federation-react"
contract = "1.0.0"
react = "19.3.0"
react_dom = "19.3.0"
remote_name = "{remote_name}"
entry = "ui/assets/remoteEntry.js"
asset_manifest = "ui/asset-manifest.json"
capabilities = {caps_json}

[[ui.surfaces]]
kind = "page"
id = "main"
expose = "./Page"
title = "Query Main"
"#
    );
    let mut entries = BTreeMap::new();
    entries.insert("plugin.toml".into(), manifest.into_bytes());
    entries.insert(
        "schemas/config.schema.json".into(),
        br#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","additionalProperties":false,"properties":{}}"#.to_vec(),
    );
    entries.insert("ui/asset-manifest.json".into(), asset_manifest);
    entries.insert("ui/assets/remoteEntry.js".into(), remote_js.to_vec());
    build_deterministic_cmplugin_zip(&entries).expect("zip")
}

async fn grant_ui_trust(env: &HttpEnv, pid: &str) {
    let (st_p, _, b_p) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/ui-trust/prepare"),
            Some(TOKEN),
            &[],
            Some(json!({})),
        ))
        .await;
    let prep = assert_ok(st_p, &b_p, StatusCode::OK);
    let rev = prep["trust_revision"].as_i64().unwrap_or(0);
    let reauth = env.reauth("plugin-ui-trust").await;
    let (st_g, _, b_g) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/ui-trust/grant"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev}\"")),
                ("idempotency-key", &format!("ug-{}", Uuid::new_v4())),
            ],
            Some(json!({
                "preparation_id": prep["preparation_id"],
                "package_hash": prep["package_hash"],
                "consent_token": prep["consent_token"],
                "reauth_token": reauth,
            })),
        ))
        .await;
    assert_ok(st_g, &b_g, StatusCode::OK);
}

#[tokio::test]
async fn contract_endpoint_returns_expected_versions() {
    let env = HttpEnv::new().await;
    let (st, _, body) = env
        .send(req_json(
            "GET",
            "/api/v1/plugin-ui-contract",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let c = assert_ok(st, &body, StatusCode::OK);
    assert_eq!(c["contract"], "1.0.0");
    assert_eq!(c["plugin_ui_sdk"], "1.0.0");
    assert_eq!(c["plugin_ui_kit"], "1.0.0");
    assert_eq!(c["react"], "19.3.0");
    assert_eq!(c["react_dom"], "19.3.0");
}

async fn post_ui_query(
    env: &HttpEnv,
    pid: &str,
    token: &str,
    headers: &[(&str, &str)],
    name: &str,
    input: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let (st, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/ui/query"),
            Some(token),
            headers,
            Some(json!({ "name": name, "input": input })),
        ))
        .await;
    (st, body)
}

async fn assert_ui_query_auth_gates(env: &HttpEnv, pid: &str) {
    let rev = env.get_plugin_rev(pid).await;
    let (st_dis, _) = post_ui_query(env, pid, TOKEN, &[], "sites.list", json!({})).await;
    assert!(matches!(
        st_dis,
        StatusCode::FORBIDDEN | StatusCode::CONFLICT
    ));

    env.enable_plugin(pid, rev, "en-uiq").await;
    let (st_untrust, _) = post_ui_query(env, pid, TOKEN, &[], "sites.list", json!({})).await;
    assert_eq!(st_untrust, StatusCode::FORBIDDEN);

    grant_ui_trust(env, pid).await;
    let (st_mem, _) =
        post_ui_query(env, pid, &env.member_token, &[], "sites.list", json!({})).await;
    assert_eq!(st_mem, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn ui_query_closed_set_redaction_capabilities_and_errors() {
    let env = HttpEnv::new().await;
    let site_id = env.insert_site("PT Secret Demo");
    let browser_site_id = env.insert_site("PT Browser Demo");
    let store = env.state.store();
    let mut browser_site = store.get_site(browser_site_id).unwrap().unwrap();
    browser_site.maintenance_via = domain::MaintenanceVia::Browser;
    store
        .save_site(&browser_site, store::ManualCredentialWrite::Unchanged)
        .unwrap();

    let pid = "org.example.uiq";
    let read_caps = [
        "read:sites",
        "read:downloaders",
        "read:libraries",
        "read:catalog",
        "read:downloads",
        "read:history",
        "read:boost",
        "read:subscribes",
    ];
    let pkg = build_cmd_ui_package(pid, "1.0.0", "uiQueryRemote", &read_caps);
    let grants: Vec<_> = read_caps
        .iter()
        .map(|c| json!({"capability": c, "scope": "Global", "sensitive": false}))
        .collect();
    env.install_pkg(&pkg, json!(grants)).await;
    assert_ui_query_auth_gates(&env, pid).await;

    let (st_sites, b_sites) =
        post_ui_query(&env, pid, TOKEN, &[], "sites.list", json!({ "limit": 20 })).await;
    let sites = assert_ok(st_sites, &b_sites, StatusCode::OK);
    assert!(!sites.to_string().contains("site-secret-cookie"));
    let items = sites["items"].as_array().unwrap();
    let http_item = items
        .iter()
        .find(|s| s["id"] == site_id.to_string())
        .unwrap();
    assert_eq!(http_item["maintenance_via"], "http");
    let browser_item = items
        .iter()
        .find(|s| s["id"] == browser_site_id.to_string())
        .unwrap();
    assert_eq!(browser_item["maintenance_via"], "browser");

    for (name, input) in [
        ("downloaders.list", json!({})),
        ("libraries.list", json!({})),
        ("filters.list", json!({})),
        ("subscribes.list", json!({})),
        ("downloads.list", json!({})),
        ("checkin.receipts", json!({ "site_id": site_id })),
        ("boost.snapshot", json!({})),
    ] {
        let (st_q, b_q) = post_ui_query(&env, pid, TOKEN, &[], name, input).await;
        assert_ok(st_q, &b_q, StatusCode::OK);
    }

    assert_ui_query_error_cases(&env, pid).await;
}

async fn assert_ui_query_error_cases(env: &HttpEnv, pid: &str) {
    let (st_ic, b_ic) = post_ui_query(
        env,
        pid,
        TOKEN,
        &[],
        "indexer.cached",
        json!({ "search_operation_id": Uuid::new_v4() }),
    )
    .await;
    assert_eq!(st_ic, StatusCode::NOT_FOUND);
    assert_ne!(b_ic["error"]["code"], "not_found");

    let (st_unk, _) = post_ui_query(env, pid, TOKEN, &[], "users.list_secrets", json!({})).await;
    assert!(matches!(
        st_unk,
        StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN
    ));

    let pid_narrow = "org.example.uinarrow";
    let pkg_narrow = build_cmd_ui_package(pid_narrow, "1.0.0", "uiNarrowRemote", &["read:sites"]);
    env.install_pkg(&pkg_narrow, json!([])).await;
    let rev_n = env.get_plugin_rev(pid_narrow).await;
    env.enable_plugin(pid_narrow, rev_n, "en-narrow").await;
    grant_ui_trust(env, pid_narrow).await;
    let (st_cap, _) = post_ui_query(env, pid_narrow, TOKEN, &[], "boost.snapshot", json!({})).await;
    assert_eq!(st_cap, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn ui_handle_ttl_scoping_and_attribution_headers_on_commands() {
    let env = HttpEnv::new().await;
    let site_id = env.insert_site("Attribution PT");

    let pid = "org.example.uiattr";
    let pkg1 = build_cmd_ui_package(
        pid,
        "1.0.0",
        "uiAttrRemote",
        &["read:sites", "command:indexer.search"],
    );
    let h1 = sha256_hex(&pkg1);
    let grant_cmd = json!([
        { "capability": "read:sites", "scope": "Global", "sensitive": false },
        { "capability": "command:indexer.search", "scope": "Global", "sensitive": false }
    ]);
    env.install_pkg(&pkg1, grant_cmd.clone()).await;
    let rev = env.get_plugin_rev(pid).await;
    env.enable_plugin(pid, rev, "en-ua1").await;
    grant_ui_trust(&env, pid).await;

    // Resolve opaque UiHandle
    let (st_res, _, b_res) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/ui/query"),
            Some(TOKEN),
            &[("x-plugin-package", &h1), ("x-plugin-generation", "1")],
            Some(json!({ "name": "handles.resolve", "input": { "kind": "site", "id": site_id } })),
        ))
        .await;
    let resolved = assert_ok(st_res, &b_res, StatusCode::OK);
    let handle = resolved["handle"].as_str().unwrap().to_string();
    assert!(!handle.contains(&site_id.to_string()));

    // Command succeeds with valid UiHandle & attribution headers (without requiring If-Match)
    let (st_cmd, _, b_cmd) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("idempotency-key", "cmd-ok-attr"),
                ("x-plugin-package", &h1),
                ("x-plugin-generation", "1"),
            ],
            Some(json!({
                "kind": "indexer.search",
                "payload": { "site_handle": handle, "keyword": "Dune" }
            })),
        ))
        .await;
    let cmd_op = assert_ok(st_cmd, &b_cmd, StatusCode::ACCEPTED);
    assert!(cmd_op["operation_id"].as_str().is_some());

    // Raw DB ID passed in site_handle field must fail closed (400/403)
    let (st_raw, _, _) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[("idempotency-key", "cmd-raw-id")],
            Some(json!({
                "kind": "indexer.search",
                "payload": { "site_handle": site_id.to_string(), "keyword": "Dune" }
            })),
        ))
        .await;
    assert!(matches!(
        st_raw,
        StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN
    ));

    assert_cross_plugin_and_forged_headers_rejected(&env, pid, &h1, &handle, grant_cmd).await;
}

async fn assert_cross_plugin_and_forged_headers_rejected(
    env: &HttpEnv,
    pid: &str,
    h1: &str,
    handle: &str,
    grant_cmd: serde_json::Value,
) {
    // Cross-plugin handle rejection & tampered handle rejection
    let pid2 = "org.example.uiattr2";
    let pkg2 = build_cmd_ui_package(
        pid2,
        "1.0.0",
        "uiAttrRemote2",
        &["read:sites", "command:indexer.search"],
    );
    env.install_pkg(&pkg2, grant_cmd).await;
    let rev2 = env.get_plugin_rev(pid2).await;
    env.enable_plugin(pid2, rev2, "en-ua2").await;
    grant_ui_trust(env, pid2).await;
    let (st_cross, _, _) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid2}/commands"),
            Some(TOKEN),
            &[("idempotency-key", "cmd-cross-plugin")],
            Some(json!({
                "kind": "indexer.search",
                "payload": { "site_handle": handle, "keyword": "Dune" }
            })),
        ))
        .await;
    assert!(matches!(
        st_cross,
        StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN | StatusCode::CONFLICT
    ));

    // Forged X-Plugin-Generation -> 409; mismatched X-Plugin-Package -> 409
    let (st_bad_gen, _, _) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("idempotency-key", "cmd-bad-gen"),
                ("x-plugin-package", h1),
                ("x-plugin-generation", "999"),
            ],
            Some(json!({
                "kind": "indexer.search",
                "payload": { "site_handle": handle, "keyword": "Dune" }
            })),
        ))
        .await;
    assert_eq!(st_bad_gen, StatusCode::CONFLICT);

    let (st_bad_pkg, _, _) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/ui/query"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &"0".repeat(64)),
                ("x-plugin-generation", "1"),
            ],
            Some(json!({ "name": "sites.list", "input": {} })),
        ))
        .await;
    assert!(matches!(
        st_bad_pkg,
        StatusCode::FORBIDDEN | StatusCode::CONFLICT
    ));
}

#[tokio::test]
async fn ui_handle_site_maintenance_owned_download_and_browser_availability() {
    let env = HttpEnv::new().await;
    let site_id = env.insert_site("PT Maint Handle");
    let pid = "org.example.maintui";
    let pkg = build_cmd_ui_package(
        pid,
        "1.0.0",
        "maintUiRemote",
        &[
            "read:sites",
            "read:boost",
            "command:site.maintenance",
            "command:downloader.delete-task",
        ],
    );
    let grants = json!([
        { "capability": "read:sites", "scope": "Global", "sensitive": false },
        { "capability": "read:boost", "scope": "Global", "sensitive": false },
        { "capability": "command:site.maintenance", "scope": "Global", "sensitive": false },
        { "capability": "command:downloader.delete-task", "scope": "Global", "sensitive": false },
    ]);
    env.install_pkg(&pkg, grants).await;
    let rev = env.get_plugin_rev(pid).await;
    env.enable_plugin(pid, rev, "en-mu").await;
    grant_ui_trust(&env, pid).await;

    let (st_res, _, b_res) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/ui/query"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &sha256_hex(&pkg)),
                ("x-plugin-generation", "1"),
            ],
            Some(json!({ "name": "handles.resolve", "input": { "kind": "site", "id": site_id } })),
        ))
        .await;
    let site_handle = assert_ok(st_res, &b_res, StatusCode::OK)["handle"]
        .as_str()
        .unwrap()
        .to_string();

    // Valid site_handle resolves site_id cleanly for site.maintenance
    let (st_ok, _, b_ok) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("idempotency-key", "maint-handle-ok"),
                ("x-plugin-package", &sha256_hex(&pkg)),
                ("x-plugin-generation", "1"),
            ],
            Some(json!({
                "kind": "site.maintenance",
                "payload": { "site_handle": site_handle, "action": "check-in" }
            })),
        ))
        .await;
    assert_eq!(st_ok, StatusCode::ACCEPTED, "got {b_ok}");

    // Raw UUID passed as site_handle must fail closed
    let (st_raw, _, _) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[("idempotency-key", "maint-handle-raw")],
            Some(json!({
                "kind": "site.maintenance",
                "payload": { "site_handle": site_id.to_string(), "action": "check-in" }
            })),
        ))
        .await;
    assert!(matches!(
        st_raw,
        StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN
    ));

    assert_owned_download_and_browser_availability(&env, pid, &sha256_hex(&pkg), site_id).await;
}

async fn assert_owned_download_and_browser_availability(
    env: &HttpEnv,
    pid: &str,
    pkg_hash: &str,
    site_id: domain::SiteId,
) {
    // owned_download handle resolves cleanly once task is owned by plugin
    let dl_id = domain::DownloaderId::new();
    env.state
        .store()
        .accept_download_operation(&store::download_operations::AcceptDownloadOperationInput {
            operation_id: "op-task-123".into(),
            idempotency_key: "ik-task-123".into(),
            source_kind: "boost".into(),
            subscribe_id: None,
            plugin_id: Some(pid.into()),
            subject: pid.into(),
            cause_id: "seed".into(),
            site_id: Some(site_id),
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            enclosure: "https://pt.example/task-123.torrent".into(),
            ownership_tag: "task-123".into(),
            info_hash: Some("0123456789abcdef0123456789abcdef01234567".into()),
            bytes_digest: Some("dig-123".into()),
            verified_bytes: Some(100),
            request_digest: "req-123".into(),
            now_utc: 1_700_000_000,
        })
        .unwrap();
    env.state
        .store()
        .record_download_ownership(&store::download_operations::RecordDownloadOwnershipInput {
            downloader_id: dl_id,
            ownership_tag: "task-123".into(),
            info_hash: Some("0123456789abcdef0123456789abcdef01234567".into()),
            operation_id: "op-task-123".into(),
            subscribe_id: None,
            plugin_id: Some(pid.into()),
            subject: pid.into(),
            site_id: Some(site_id),
            enclosure: "https://pt.example/task-123.torrent".into(),
            ownership_state: store::download_operations::DownloadOwnershipState::Owned,
            provenance_kind: store::download_operations::DownloadProvenanceKind::CreatedFresh,
            verified_bytes: Some(100),
            bytes_digest: Some("dig-123".into()),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            fresh_creation_proof: None,
            now_utc: 1_700_000_000,
        })
        .unwrap();
    let (st_dl, _, b_dl) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/ui/query"),
            Some(TOKEN),
            &[("x-plugin-package", pkg_hash), ("x-plugin-generation", "1")],
            Some(json!({ "name": "handles.resolve", "input": { "kind": "owned_download", "id": "task-123" } })),
        ))
        .await;
    let dl_handle = assert_ok(st_dl, &b_dl, StatusCode::OK);
    assert!(dl_handle["handle"].as_str().unwrap().starts_with("uh1."));

    let (st_av, _, b_av) = env
        .send(req_json(
            "GET",
            &format!(
                "/api/v1/plugins/{pid}/browser-availability?site_id={site_id}&purpose=maintenance"
            ),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let av = assert_ok(st_av, &b_av, StatusCode::OK);
    assert!(av["status"].is_string(), "missing status: {av}");
    assert!(
        av["missing_requirements"].is_array(),
        "missing missing_requirements: {av}"
    );
}

#[tokio::test]
async fn enabled_config_not_editable_put_409_and_checkin_invalid_config_400() {
    let env = HttpEnv::new().await;
    plugin_http_support::plugins_fixture::install_cm_checkin(&env, true, false, false, true).await;

    let (st_ui, _, b_ui) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/cm.checkin/ui",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let ui = assert_ok(st_ui, &b_ui, StatusCode::OK);
    let cfg_surf = ui["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["kind"] == "config")
        .unwrap();
    assert_eq!(
        cfg_surf["editable"], false,
        "enabled config must be read-only"
    );

    let (st_cfg, _, b_cfg) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/cm.checkin/config",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let cfg = assert_ok(st_cfg, &b_cfg, StatusCode::OK);
    let rev = cfg["revision"].as_i64().unwrap();
    let schema_rev = cfg["schema_revision"].as_str().unwrap();

    let (st_locked, _, b_locked) = env
        .send(req_json(
            "PUT",
            "/api/v1/plugins/cm.checkin/config",
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev}\"")),
                ("idempotency-key", "chk-put-enabled"),
            ],
            Some(json!({
                "schema_revision": schema_rev,
                "expected_tasks": cfg["tasks"], "values": { "interval_secs": 7200 }
            })),
        ))
        .await;
    assert_eq!(st_locked, StatusCode::CONFLICT, "got {b_locked}");

    env.disable_plugin("cm.checkin", rev, "chk-dis").await;
    let rev_dis = env.get_plugin_rev("cm.checkin").await;
    let (st_ui_dis, _, b_ui_dis) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/cm.checkin/ui",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let ui_dis = assert_ok(st_ui_dis, &b_ui_dis, StatusCode::OK);
    let cfg_surf_dis = ui_dis["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["kind"] == "config")
        .unwrap();
    assert_eq!(cfg_surf_dis["editable"], true);

    let (st_bad, _, b_bad) = env
        .send(req_json(
            "PUT",
            "/api/v1/plugins/cm.checkin/config",
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev_dis}\"")),
                ("idempotency-key", "chk-put-bad"),
            ],
            Some(json!({
                "schema_revision": schema_rev,
                "expected_tasks": env.config_task_revisions("cm.checkin").await,
                "values": { "interval_secs": 10, "transport": "ftp", "sites": [] }
            })),
        ))
        .await;
    plugin_http_support::assert_err(
        st_bad,
        &b_bad,
        StatusCode::BAD_REQUEST,
        "plugin.config_invalid",
    );
}

#[tokio::test]
async fn checkin_config_update_syncs_interval_secs_to_task_binding() {
    let env = HttpEnv::new().await;
    plugin_http_support::plugins_fixture::install_cm_checkin(&env, false, false, false, false)
        .await;
    let p_rev = env.get_plugin_rev("cm.checkin").await;
    let (st_d, _, b_d) = env
        .send(req_json(
            "POST",
            "/api/v1/plugins/cm.checkin/disable",
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{p_rev}\"")),
                ("idempotency-key", "chk-dis-int"),
            ],
            Some(json!({})),
        ))
        .await;
    assert_ok(st_d, &b_d, StatusCode::ACCEPTED);
    let (st_c, _, b_c) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/cm.checkin/config",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let cfg = assert_ok(st_c, &b_c, StatusCode::OK);
    let (rev, srev) = (
        cfg["revision"].as_i64().unwrap(),
        cfg["schema_revision"].as_str().unwrap(),
    );
    let put_body = json!({ "schema_revision": srev, "expected_tasks": cfg["tasks"], "values": { "interval_secs": 7200, "sites": [] } });
    let (st_ok, _, b_ok) = env
        .send(req_json(
            "PUT",
            "/api/v1/plugins/cm.checkin/config",
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev}\"")),
                ("idempotency-key", "chk-put-int"),
            ],
            Some(put_body),
        ))
        .await;
    assert_ok(st_ok, &b_ok, StatusCode::OK);
    let binding = env
        .state
        .store()
        .get_plugin_task_binding("cm.checkin", "check-in")
        .unwrap()
        .unwrap();
    assert_eq!(binding.definition.interval_secs, Some(7200));
    let (st_t, _, b_t) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/cm.checkin/tasks",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let items = assert_ok(st_t, &b_t, StatusCode::OK);
    let chk = items
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "check-in")
        .unwrap();
    assert_eq!(chk["schedule"]["interval_secs"], 7200);

    // interval_secs > 86_400 must be rejected before persisting config or updating task binding.
    let rev_after = env.get_plugin_rev("cm.checkin").await;
    let over_body = json!({
        "schema_revision": srev,
        "expected_tasks": env.config_task_revisions("cm.checkin").await,
        "values": { "interval_secs": 172_800, "sites": [] }
    });
    let (st_over, _, b_over) = env
        .send(req_json(
            "PUT",
            "/api/v1/plugins/cm.checkin/config",
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev_after}\"")),
                ("idempotency-key", "chk-put-int-over"),
            ],
            Some(over_body),
        ))
        .await;
    assert_eq!(st_over, StatusCode::BAD_REQUEST, "{b_over}");
    assert_eq!(b_over["error"]["code"], "plugin.config_invalid");
    assert_eq!(
        b_over["error"]["fields"][0]["path"],
        "/values/interval_secs"
    );
    let binding_after = env
        .state
        .store()
        .get_plugin_task_binding("cm.checkin", "check-in")
        .unwrap()
        .unwrap();
    assert_eq!(binding_after.definition.interval_secs, Some(7200));
}
