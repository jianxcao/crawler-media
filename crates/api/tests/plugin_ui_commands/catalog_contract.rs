use super::*;
use domain::{Filter, FilterId, MediaKind};
use store::{
    ClaimSiteMaintenanceReceipt, FinalizeSiteMaintenanceReceipt, SiteMaintenanceAction,
    SiteMaintenanceClaimResult, SiteMaintenanceState,
};

fn build_config_ui_package(plugin_id: &str, remote_name: &str, capabilities: &[&str]) -> Vec<u8> {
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
name = "Catalog UI Plugin"
version = "1.0.0"
api = "1.0.0"
license = "MIT"
authors = ["Test"]
description = "Catalog paging test plugin"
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
kind = "config"
id = "config"
expose = "./Config"
title = "Config"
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

async fn collect_all_pages(
    env: &HttpEnv,
    pid: &str,
    query_name: &str,
    kind: Option<&str>,
    limit: usize,
) -> (Vec<String>, Option<serde_json::Value>) {
    let mut ids = Vec::new();
    let mut cursor = serde_json::Value::Null;
    let mut first_total = None;
    for _ in 0..20 {
        let mut input = json!({ "limit": limit, "cursor": cursor });
        if let Some(k) = kind {
            input["kind"] = json!(k);
        }
        let (st, body) = post_ui_query(env, pid, TOKEN, &[], query_name, input).await;
        let data = assert_ok(st, &body, StatusCode::OK);
        if first_total.is_none() {
            first_total = data.get("total").cloned();
        }
        let items = data["items"].as_array().unwrap();
        for item in items {
            ids.push(item["id"].as_str().unwrap().to_owned());
        }
        cursor = data["next_cursor"].clone();
        if cursor.is_null() {
            break;
        }
    }
    assert!(
        cursor.is_null(),
        "cursor did not terminate for {query_name}"
    );
    (ids, first_total)
}

fn insert_receipt(
    env: &HttpEnv,
    site_id: domain::SiteId,
    action: SiteMaintenanceAction,
    window_key: &str,
    now: i64,
    plugin_id: &str,
    state: SiteMaintenanceState,
) -> String {
    let s = env.state.store();
    let start = now - now.rem_euclid(86400);
    let obs = s.observe_site(site_id).unwrap().unwrap();
    let claim = s
        .claim_site_maintenance_receipt(&ClaimSiteMaintenanceReceipt {
            site_id,
            action,
            window_key: window_key.into(),
            timezone: "UTC".into(),
            window_start_utc: start,
            window_end_utc: start + 86400,
            now_utc: now,
            plugin_id: plugin_id.into(),
            provider_id: "builtin".into(),
            generation: 1,
            credential_epoch: obs.credential_epoch().storage_key().to_string(),
        })
        .unwrap();
    let SiteMaintenanceClaimResult::Claimed(receipt) = claim else {
        panic!("expected claimed receipt");
    };
    s.finalize_site_maintenance_receipt(&FinalizeSiteMaintenanceReceipt {
        receipt_id: receipt.receipt_id.clone(),
        expected_revision: receipt.revision,
        state,
        outcome: Some(if state == SiteMaintenanceState::Failed {
            "failed".into()
        } else {
            "ok".into()
        }),
        evidence: None,
        now_utc: now,
    })
    .unwrap();
    receipt.receipt_id
}

#[tokio::test]
async fn catalog_paging_empty_exact_duplicate_names_and_multipage() {
    let env = HttpEnv::new().await;
    let pid = "org.example.catpage";
    let pkg = build_cmd_ui_package(
        pid,
        "1.0.0",
        "catPageRemote",
        &[
            "read:sites",
            "read:downloaders",
            "read:libraries",
            "read:subscribes",
        ],
    );
    env.install_pkg(
        &pkg,
        json!([
            { "capability": "read:sites", "scope": "Global", "sensitive": false },
            { "capability": "read:downloaders", "scope": "Global", "sensitive": false },
            { "capability": "read:libraries", "scope": "Global", "sensitive": false },
            { "capability": "read:subscribes", "scope": "Global", "sensitive": false }
        ]),
    )
    .await;
    let rev = env.get_plugin_rev(pid).await;
    env.enable_plugin(pid, rev, "en-cat").await;
    grant_ui_trust(&env, pid).await;

    // Empty page for catalogs that start empty in HttpEnv
    for name in ["sites.list", "downloaders.list"] {
        let (ids, total) = collect_all_pages(&env, pid, name, None, 1).await;
        assert!(ids.is_empty(), "{name} should start empty");
        assert_eq!(total, Some(json!(0)));
    }

    // Seed 3 sites (two with identical names), 2 downloaders, 2 libraries, 2 filters
    let s1 = env.insert_site("Same Site").to_string();
    let s2 = env.insert_site("Same Site").to_string();
    let s3 = env.insert_site("Other Site").to_string();
    let d1 = env.insert_downloader("Same DL").to_string();
    let d2 = env.insert_downloader("Same DL").to_string();
    let store = env.state.store();
    let mut expected_libs: Vec<String> = store
        .list_libraries()
        .unwrap()
        .into_iter()
        .map(|l| l.id)
        .collect();
    let mut expected_filters: Vec<String> = store
        .list_filters()
        .unwrap()
        .into_iter()
        .map(|f| f.id.to_string())
        .collect();
    let lib_dir_1 = tempfile::tempdir_in("/tmp").unwrap();
    let lib_dir_2 = tempfile::tempdir_in("/tmp").unwrap();
    let l1 = store
        .create_library(
            MediaKind::Movie,
            "Same Lib",
            &[lib_dir_1.path().to_str().unwrap()],
            "all",
            true,
            &[],
        )
        .unwrap()
        .id;
    let l2 = store
        .create_library(
            MediaKind::Movie,
            "Same Lib",
            &[lib_dir_2.path().to_str().unwrap()],
            "all",
            true,
            &[],
        )
        .unwrap()
        .id;
    expected_libs.push(l1);
    expected_libs.push(l2);
    let f1 = FilterId::new();
    let f2 = FilterId::new();
    store
        .insert_filter(&Filter::new(f1, "Same Filter", vec![]))
        .unwrap();
    store
        .insert_filter(&Filter::new(f2, "Same Filter", vec![]))
        .unwrap();
    expected_filters.push(f1.to_string());
    expected_filters.push(f2.to_string());

    // Exact page size (limit == count) returns next_cursor: null
    let (st, body) = post_ui_query(
        &env,
        pid,
        TOKEN,
        &[],
        "downloaders.list",
        json!({ "limit": 2 }),
    )
    .await;
    let exact = assert_ok(st, &body, StatusCode::OK);
    assert_eq!(exact["items"].as_array().unwrap().len(), 2);
    assert_eq!(exact["total"], 2);
    assert!(exact["next_cursor"].is_null());

    // Multi-page limit=1 collects all IDs without loss or duplication
    let cases = [
        ("sites.list", vec![s1, s2, s3]),
        ("downloaders.list", vec![d1, d2]),
        ("libraries.list", expected_libs),
        ("filters.list", expected_filters),
    ];
    for (name, mut expected) in cases {
        expected.sort();
        let (ids, total) = collect_all_pages(&env, pid, name, None, 1).await;
        assert_eq!(total, Some(json!(expected.len())), "{name} total");
        assert_eq!(ids, expected, "{name} ordered unique ids");
    }
}

#[tokio::test]
async fn config_options_paging_when_disabled_and_invalid_cursors() {
    let env = HttpEnv::new().await;
    let pid = "org.example.cfgpage";
    let pkg = build_config_ui_package(
        pid,
        "cfgPageRemote",
        &[
            "read:sites",
            "read:downloaders",
            "read:libraries",
            "read:subscribes",
        ],
    );
    env.install_pkg(&pkg, json!([])).await;
    grant_ui_trust(&env, pid).await;

    let mut expected_sites = vec![
        env.insert_site("Alpha").to_string(),
        env.insert_site("Beta").to_string(),
    ];
    expected_sites.sort();
    let (ids, _) = collect_all_pages(&env, pid, "config.options", Some("sites"), 1).await;
    assert_eq!(ids, expected_sites);

    // Get a real cursor from config.options sites page 1, then feed it into other kinds and malformed
    let (st, body) = post_ui_query(
        &env,
        pid,
        TOKEN,
        &[],
        "config.options",
        json!({ "kind": "sites", "limit": 1 }),
    )
    .await;
    let first = assert_ok(st, &body, StatusCode::OK);
    let site_cursor = first["next_cursor"].as_str().unwrap().to_owned();

    let (st_cross, body_cross) = post_ui_query(
        &env,
        pid,
        TOKEN,
        &[],
        "config.options",
        json!({ "kind": "downloaders", "limit": 1, "cursor": site_cursor }),
    )
    .await;
    assert_eq!(st_cross, StatusCode::BAD_REQUEST, "{body_cross}");
    assert_eq!(body_cross["error"]["code"], "plugin.invalid_input");

    let (st_bad, body_bad) = post_ui_query(
        &env,
        pid,
        TOKEN,
        &[],
        "config.options",
        json!({ "kind": "sites", "limit": 1, "cursor": "not-a-valid-cursor" }),
    )
    .await;
    assert_eq!(st_bad, StatusCode::BAD_REQUEST, "{body_bad}");
    assert_eq!(body_bad["error"]["code"], "plugin.invalid_input");

    // Cross-endpoint cursor rejection (config.options sites cursor passed to sites.list)
    let p_cur = env.state.store().get_plugin(pid).unwrap().unwrap();
    let updated = env
        .state
        .store()
        .replace_plugin_grants(
            pid,
            &p_cur.package_hash,
            p_cur.revision,
            &[store::plugins::PluginGrant {
                capability: "read:sites".into(),
                scope: store::plugins::PluginGrantScope::Global,
                sensitive: false,
            }],
        )
        .unwrap();
    env.enable_plugin(pid, updated.revision, "en-cfgpage").await;
    let (st_kind, body_kind) = post_ui_query(
        &env,
        pid,
        TOKEN,
        &[],
        "sites.list",
        json!({ "limit": 1, "cursor": site_cursor }),
    )
    .await;
    assert_eq!(st_kind, StatusCode::BAD_REQUEST, "{body_kind}");
    assert_eq!(body_kind["error"]["code"], "plugin.invalid_input");
}

#[tokio::test]
async fn verify_session_receipt_is_not_returned_by_checkin_receipts() {
    let env = HttpEnv::new().await;
    let site_id = env.insert_site("Verify Only Site");
    let pid = "org.example.ciq";
    let pkg = build_cmd_ui_package(pid, "1.0.0", "ciqRemote", &["read:sites", "read:history"]);
    env.install_pkg(
        &pkg,
        json!([
            { "capability": "read:sites", "scope": "Global", "sensitive": false },
            { "capability": "read:history", "scope": "Global", "sensitive": false }
        ]),
    )
    .await;
    let rev = env.get_plugin_rev(pid).await;
    env.enable_plugin(pid, rev, "en-ciq").await;
    grant_ui_trust(&env, pid).await;

    let now = api::job_loop::unix_now();
    insert_receipt(
        &env,
        site_id,
        SiteMaintenanceAction::VerifySession,
        "verify-only-1",
        now,
        pid,
        SiteMaintenanceState::Completed,
    );

    let (st, body) = post_ui_query(
        &env,
        pid,
        TOKEN,
        &[],
        "checkin.receipts",
        json!({ "site_id": site_id }),
    )
    .await;
    let page = assert_ok(st, &body, StatusCode::OK);
    assert_eq!(page["items"], json!([]));
}

#[tokio::test]
async fn newer_verify_does_not_hide_failed_checkin() {
    let env = HttpEnv::new().await;
    let site_a = env.insert_site("Site A");
    let site_b = env.insert_site("Site B");
    let pid = "org.example.ciq2";
    let pkg = build_cmd_ui_package(pid, "1.0.0", "ciq2Remote", &["read:sites", "read:history"]);
    env.install_pkg(
        &pkg,
        json!([
            { "capability": "read:sites", "scope": "Global", "sensitive": false },
            { "capability": "read:history", "scope": "Global", "sensitive": false }
        ]),
    )
    .await;
    let rev = env.get_plugin_rev(pid).await;
    env.enable_plugin(pid, rev, "en-ciq2").await;
    grant_ui_trust(&env, pid).await;

    let now = api::job_loop::unix_now();
    let older_ci = insert_receipt(
        &env,
        site_a,
        SiteMaintenanceAction::CheckIn,
        "ci-day-1",
        now - 86400 - 120,
        pid,
        SiteMaintenanceState::Completed,
    );
    let failed_ci = insert_receipt(
        &env,
        site_a,
        SiteMaintenanceAction::CheckIn,
        "ci-day-2",
        now - 60,
        pid,
        SiteMaintenanceState::Failed,
    );
    insert_receipt(
        &env,
        site_a,
        SiteMaintenanceAction::VerifySession,
        "verify-day-2",
        now,
        pid,
        SiteMaintenanceState::Completed,
    );
    insert_receipt(
        &env,
        site_b,
        SiteMaintenanceAction::CheckIn,
        "ci-site-b",
        now,
        pid,
        SiteMaintenanceState::Completed,
    );

    let (st1, b1) = post_ui_query(
        &env,
        pid,
        TOKEN,
        &[],
        "checkin.receipts",
        json!({ "site_id": site_a, "limit": 1 }),
    )
    .await;
    let page1 = assert_ok(st1, &b1, StatusCode::OK);
    assert_eq!(page1["items"].as_array().unwrap().len(), 1);
    assert_eq!(page1["items"][0]["receipt_id"], failed_ci.to_string());
    assert_eq!(page1["items"][0]["state"], "failed");
    assert_eq!(page1["items"][0]["action"], "check-in");
    let cursor = page1["next_cursor"].as_str().unwrap().to_owned();

    let (st2, b2) = post_ui_query(
        &env,
        pid,
        TOKEN,
        &[],
        "checkin.receipts",
        json!({ "site_id": site_a, "limit": 1, "cursor": cursor }),
    )
    .await;
    let page2 = assert_ok(st2, &b2, StatusCode::OK);
    assert_eq!(page2["items"].as_array().unwrap().len(), 1);
    assert_eq!(page2["items"][0]["receipt_id"], older_ci.to_string());
    assert!(page2["next_cursor"].is_null());
}

#[tokio::test]
async fn supports_tracks_effective_capabilities() {
    let env = HttpEnv::new().await;
    let pid = "org.example.uicaps";
    let pkg = build_cmd_ui_package(
        pid,
        "1.0.0",
        "uiCapsRemote",
        &[
            "read:sites",
            "command:site.check-in",
            "command:downloader.add",
            "command:indexer.search",
            "command:notify.send",
            "command:indexer.rss",
        ],
    );
    let pkg_hash = sha256_hex(&pkg);
    let grants = json!([
        { "capability": "read:sites", "scope": "Global", "sensitive": false },
        { "capability": "command:site.check-in", "scope": "Global", "sensitive": false },
        { "capability": "command:downloader.add", "scope": "Global", "sensitive": false },
        { "capability": "command:indexer.search", "scope": "Global", "sensitive": false },
        { "capability": "command:notify.send", "scope": "Global", "sensitive": false },
        { "capability": "command:indexer.rss", "scope": "Global", "sensitive": false }
    ]);
    env.install_pkg(&pkg, grants).await;
    let rev = env.get_plugin_rev(pid).await;
    env.state
        .store()
        .revoke_plugin_permissions(
            pid,
            &pkg_hash,
            rev,
            &[store::plugins::PluginGrant {
                capability: "command:indexer.search".into(),
                scope: store::plugins::PluginGrantScope::Global,
                sensitive: false,
            }],
            None,
        )
        .unwrap();
    let rev_after_revoke = env.get_plugin_rev(pid).await;
    env.enable_plugin(pid, rev_after_revoke, "en-uicaps").await;
    grant_ui_trust(&env, pid).await;

    let (st, _, body) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/{pid}/ui"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let desc = assert_ok(st, &body, StatusCode::OK);
    let caps = desc["capabilities"].as_array().unwrap();
    assert!(caps.contains(&json!("read:sites")), "{caps:?}");
    assert!(caps.contains(&json!("command:site.check-in")), "{caps:?}");
    assert!(!caps.contains(&json!("command:downloader.add")), "{caps:?}");
    assert!(!caps.contains(&json!("command:indexer.search")), "{caps:?}");
    assert!(caps.contains(&json!("command:notify.send")), "{caps:?}");
    assert!(!caps.contains(&json!("command:indexer.rss")), "{caps:?}");

    // UI-attributed downloader.add remains rejected with 403 plugin.capability_denied
    let generation = desc["generation"].as_i64().unwrap().to_string();
    let (st_add, _, b_add) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &pkg_hash),
                ("x-plugin-generation", &generation),
                ("idempotency-key", "ui-add-blocked"),
            ],
            Some(json!({ "kind": "downloader.add", "payload": {} })),
        ))
        .await;
    assert_eq!(st_add, StatusCode::FORBIDDEN, "{b_add}");
    assert_eq!(b_add["error"]["code"], "plugin.capability_denied");

    // Direct submit preserves server-side 403 for revoked, 202 for supported notify.send, and 422 for unsupported
    let site_id = env.insert_site("Caps Site");
    let rev_now = env.get_plugin_rev(pid).await;
    let (st_revoked, _, b_revoked) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev_now}\"")),
                ("idempotency-key", "revoked-search"),
            ],
            Some(json!({ "kind": "indexer.search", "payload": { "site_id": site_id, "keyword": "Dune" } })),
        ))
        .await;
    assert_eq!(st_revoked, StatusCode::FORBIDDEN, "{b_revoked}");

    let (st_notify, _, b_notify) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev_now}\"")),
                ("idempotency-key", "notify-test"),
            ],
            Some(json!({
                "kind": "notify.send",
                "payload": { "title": "Test", "body": "Test", "level": "info", "channel_ids": [] }
            })),
        ))
        .await;
    assert_eq!(st_notify, StatusCode::ACCEPTED, "{b_notify}");

    let (st_unsup, _, b_unsup) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev_now}\"")),
                ("idempotency-key", "rss-unsup"),
            ],
            Some(json!({ "kind": "indexer.rss", "payload": {} })),
        ))
        .await;
    assert_eq!(st_unsup, StatusCode::UNPROCESSABLE_ENTITY, "{b_unsup}");
    assert_eq!(b_unsup["error"]["code"], "plugin.unsupported_command");
}

#[tokio::test]
async fn review_a633_download_binding() {
    check_binding(false).await;
    check_binding(true).await;
}

async fn check_binding(second_downloader: bool) {
    use plugin_http_support::plugins_fixture::seed_cm_boost_task;
    let env = HttpEnv::new().await;
    let pid = "cm.boost";
    let a = env.insert_downloader("A");
    let b = env.insert_downloader("B");
    let site = env.insert_site("Review");
    let pkg = build_cmd_ui_package(
        pid,
        "1.0.0",
        "reviewDownload",
        &["read:boost", "command:downloader.delete-task"],
    );
    env.install_pkg(&pkg, json!([
        {"capability":"read:boost","scope":"Global","sensitive":false},
        {"capability":"command:downloader.delete-task","scope":{"Object":{"kind":"downloader","id":a}},"sensitive":false}
    ])).await;
    env.enable_plugin(pid, env.get_plugin_rev(pid).await, "en-binding")
        .await;
    grant_ui_trust(&env, pid).await;
    let s = env.state.store();
    let hash = "1212121212121212121212121212121212121212";
    let seed = |dl, tag| {
        seed_cm_boost_task(
            &s,
            dl,
            site,
            tag,
            hash,
            store::BoostTaskState::Seeding,
            7,
            0,
            Some(false),
            None,
        )
    };
    seed(a, "z");
    let (st, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/ui/query"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &sha256_hex(&pkg)),
                ("x-plugin-generation", "1"),
            ],
            Some(json!({"name":"handles.resolve","input":{"kind":"owned_download","id":hash}})),
        ))
        .await;
    let task = assert_ok(st, &body, StatusCode::OK);
    assert_eq!(task["revision"], 1);
    if second_downloader {
        seed(b, "a");
    }
    let (st, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &sha256_hex(&pkg)),
                ("x-plugin-generation", "1"),
                ("idempotency-key", "review-binding"),
            ],
            Some(json!({"kind":"downloader.delete-task","payload":{"owned_task_handle":task["handle"],"revision":1}})),
        ))
        .await;
    assert_eq!(
        st,
        StatusCode::ACCEPTED,
        "second_downloader={second_downloader}: {body}"
    );
}

#[tokio::test]
async fn review_a633_add_capability() {
    let env = HttpEnv::new().await;
    let pid = "org.example.capreview";
    let pkg = build_cmd_ui_package(pid, "1.0.0", "reviewCaps", &["command:downloader.add"]);
    env.install_pkg(
        &pkg,
        json!([
            {"capability":"command:downloader.add","scope":"Global","sensitive":false}
        ]),
    )
    .await;
    env.enable_plugin(pid, env.get_plugin_rev(pid).await, "en-add")
        .await;
    grant_ui_trust(&env, pid).await;
    let (st, _, body) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/{pid}/ui"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let desc = assert_ok(st, &body, StatusCode::OK);
    let caps = desc["capabilities"].as_array().unwrap();
    let (st, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &sha256_hex(&pkg)),
                ("x-plugin-generation", "1"),
                ("idempotency-key", "review-add"),
            ],
            Some(json!({"kind":"downloader.add","payload":{}})),
        ))
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "plugin.capability_denied");
    assert!(!caps.contains(&json!("command:downloader.add")), "{caps:?}");
}
