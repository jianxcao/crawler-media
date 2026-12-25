#[path = "review_284_cleanup.rs"]
mod review_284_cleanup;

use super::*;

use domain::{Confidence, Media, MediaId, MediaKind, QualitySource};
use store::plugins::{PluginGrant, PluginGrantScope};
use store::test_support::{FixtureFile, publish_fixture_file};

async fn scoped_query(
    env: &HttpEnv,
    pkg: &[u8],
    grants: serde_json::Value,
    name: &str,
    input: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let pid = "org.example.scopetest";
    let installed = env.install_pkg(pkg, grants).await;
    env.enable_plugin(pid, installed["revision"].as_i64().unwrap(), "en-scope")
        .await;
    grant_ui_trust(env, pid).await;
    let (st, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/ui/query"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &sha256_hex(pkg)),
                ("x-plugin-generation", "1"),
            ],
            Some(json!({"name": name, "input": input})),
        ))
        .await;
    (st, body)
}

fn create_lib(env: &HttpEnv, name: &str) -> (String, std::path::PathBuf) {
    let dir = env._dir.path().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let lib = env
        .state
        .store()
        .create_library(
            MediaKind::Movie,
            name,
            &[dir.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    (lib.id, dir)
}

fn seed_media_in_dirs(env: &HttpEnv, title: &str, dirs: &[&std::path::Path]) -> MediaId {
    let media = Media {
        id: MediaId::new(),
        kind: MediaKind::Movie,
        title: title.into(),
        year: Some(2024),
        original_title: None,
        aliases: Vec::new(),
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    };
    env.state.store().insert_media(&media).unwrap();
    for (idx, dir) in dirs.iter().enumerate() {
        publish_fixture_file(
            &env.state.store(),
            &FixtureFile {
                file_id: Some(domain::LedgerId::new()),
                media_id: media.id,
                path: dir.join(format!("{title}-{idx}.mkv")).display().to_string(),
                quality_source: QualitySource::Probe,
                confidence: Confidence::High,
                ..Default::default()
            },
        )
        .unwrap();
    }
    media.id
}

async fn ui_query_with(
    env: &HttpEnv,
    pid: &str,
    pkg_hash: &str,
    generation: i64,
    name: &str,
    input: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let gen_s = generation.to_string();
    let (st, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/ui/query"),
            Some(TOKEN),
            &[
                ("x-plugin-package", pkg_hash),
                ("x-plugin-generation", &gen_s),
            ],
            Some(json!({ "name": name, "input": input })),
        ))
        .await;
    (st, body)
}

fn build_multi_task_ui_pkg(plugin_id: &str, remote_name: &str, ui_caps: &[&str]) -> Vec<u8> {
    let remote_js = b"export const remote = true;\n";
    let mut entries = BTreeMap::new();
    entries.insert("ui/assets/remoteEntry.js".into(), remote_js.to_vec());
    entries.insert("components/worker.wasm".into(), task_wasm().to_vec());
    entries.insert(
        "schemas/task.schema.json".into(),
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
name = "Multi Task UI Plugin"
version = "1.0.0"
api = "1.0.0"
license = "MIT"
authors = ["Test"]
description = "U1 test fixture"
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

[[components.tasks]]
id = "other"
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
    entries.insert(
        "schemas/config.schema.json".into(),
        br#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","additionalProperties":false,"properties":{}}"#.to_vec(),
    );
    build_deterministic_cmplugin_zip(&entries).unwrap()
}

fn set_grants_live(env: &HttpEnv, pid: &str, pkg_hash: &str, grants: &[PluginGrant]) {
    let pid_s = pid.to_string();
    let hash_s = pkg_hash.to_string();
    let rows: Vec<(String, String, i64)> = grants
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

#[tokio::test]
async fn review_284_task_grant_matrix() {
    let env = HttpEnv::new().await;
    let pid = "org.example.u1tasks";
    let pkg = build_multi_task_ui_pkg(
        pid,
        "u1TasksRemote",
        &["read:history", "task:run:sync", "task:run:other"],
    );
    let pkg_hash = sha256_hex(&pkg);

    // State 1: ungranted
    let installed = env.install_pkg(&pkg, json!([])).await;
    env.enable_plugin(pid, installed["revision"].as_i64().unwrap(), "en-u1")
        .await;
    grant_ui_trust(&env, pid).await;

    let (st_d0, _, b_d0) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/{pid}/ui"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let desc0 = assert_ok(st_d0, &b_d0, StatusCode::OK);
    let caps0 = desc0["capabilities"].as_array().unwrap();
    assert!(!caps0.contains(&json!("task:run:sync")), "{caps0:?}");
    assert!(!caps0.contains(&json!("task:run:other")), "{caps0:?}");
    assert!(!caps0.contains(&json!("read:history")), "{caps0:?}");

    let def_rev0 = env
        .state
        .store()
        .get_plugin_task_binding(pid, "sync")
        .unwrap()
        .map_or(0, |b| b.definition_revision);
    let if_match0 = format!("\"{def_rev0}\"");
    let attr = [
        ("x-plugin-package", pkg_hash.as_str()),
        ("x-plugin-generation", "1"),
    ];
    let (st_u0, _, b_u0) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/tasks/sync/update"),
            Some(TOKEN),
            &[
                attr[0],
                attr[1],
                ("if-match", &if_match0),
                ("idempotency-key", "u1-upd-0"),
            ],
            Some(json!({ "enabled": true, "schedule": { "interval_secs": 300 }, "config": {} })),
        ))
        .await;
    assert_err(
        st_u0,
        &b_u0,
        StatusCode::FORBIDDEN,
        "plugin.capability_denied",
    );

    let (st_r0, _, b_r0) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/tasks/sync/run"),
            Some(TOKEN),
            &[
                attr[0],
                attr[1],
                ("if-match", &if_match0),
                ("idempotency-key", "u1-run-0"),
            ],
            Some(json!({ "input": {} })),
        ))
        .await;
    assert_err(
        st_r0,
        &b_r0,
        StatusCode::FORBIDDEN,
        "plugin.capability_denied",
    );

    let (st_rc0, _, b_rc0) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/{pid}/tasks/sync/receipts"),
            Some(TOKEN),
            &attr,
            None,
        ))
        .await;
    assert_err(
        st_rc0,
        &b_rc0,
        StatusCode::FORBIDDEN,
        "plugin.capability_denied",
    );

    // Native admin update still works without attribution headers.
    let (st_adm, _, b_adm) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/tasks/sync/update"),
            Some(TOKEN),
            &[("if-match", &if_match0), ("idempotency-key", "u1-adm-upd")],
            Some(json!({ "enabled": true, "schedule": { "interval_secs": 300 }, "config": {} })),
        ))
        .await;
    assert_ok(st_adm, &b_adm, StatusCode::ACCEPTED);
    let def_rev1 = def_rev0 + 1;
    let if_match1 = format!("\"{def_rev1}\"");
    assert_eq!(
        env.state
            .store()
            .get_plugin_task_binding(pid, "sync")
            .unwrap()
            .unwrap()
            .definition_revision,
        def_rev1
    );

    // State 2: granted ONLY task:run:other
    let other_grant = PluginGrant {
        capability: "task:run:other".into(),
        scope: PluginGrantScope::Global,
        sensitive: false,
    };
    set_grants_live(&env, pid, &pkg_hash, std::slice::from_ref(&other_grant));
    let (st_u1, _, b_u1) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/tasks/sync/update"),
            Some(TOKEN),
            &[
                attr[0],
                attr[1],
                ("if-match", &if_match1),
                ("idempotency-key", "u1-upd-1"),
            ],
            Some(json!({ "enabled": true, "schedule": { "interval_secs": 600 }, "config": {} })),
        ))
        .await;
    assert_err(
        st_u1,
        &b_u1,
        StatusCode::FORBIDDEN,
        "plugin.capability_denied",
    );
    assert_eq!(
        env.state
            .store()
            .get_plugin_task_binding(pid, "sync")
            .unwrap()
            .unwrap()
            .definition_revision,
        def_rev1
    );

    // State 3: exact grant for task:run:sync
    let sync_grant = PluginGrant {
        capability: "task:run:sync".into(),
        scope: PluginGrantScope::Global,
        sensitive: false,
    };
    set_grants_live(&env, pid, &pkg_hash, std::slice::from_ref(&sync_grant));
    let (st_d2, _, b_d2) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/{pid}/ui"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let desc2 = assert_ok(st_d2, &b_d2, StatusCode::OK);
    let caps2 = desc2["capabilities"].as_array().unwrap();
    assert!(caps2.contains(&json!("task:run:sync")), "{caps2:?}");
    assert!(!caps2.contains(&json!("task:run:other")), "{caps2:?}");

    let (st_u2, _, b_u2) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/tasks/sync/update"),
            Some(TOKEN),
            &[
                attr[0],
                attr[1],
                ("if-match", &if_match1),
                ("idempotency-key", "u1-upd-2"),
            ],
            Some(json!({ "enabled": true, "schedule": { "interval_secs": 600 }, "config": {} })),
        ))
        .await;
    assert_ok(st_u2, &b_u2, StatusCode::ACCEPTED);
    let def_rev2 = def_rev1 + 1;
    let if_match2 = format!("\"{def_rev2}\"");
    let (st_rc2, _, b_rc2) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/{pid}/tasks/sync/receipts"),
            Some(TOKEN),
            &attr,
            None,
        ))
        .await;
    assert_ok(st_rc2, &b_rc2, StatusCode::OK);
    let (st_run2, _, b_run2) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/tasks/sync/run"),
            Some(TOKEN),
            &[
                attr[0],
                attr[1],
                ("if-match", &if_match2),
                ("idempotency-key", "u1-run-2"),
            ],
            Some(json!({ "input": {} })),
        ))
        .await;
    assert_ok(st_run2, &b_run2, StatusCode::ACCEPTED);

    // State 4: revoked grant (also covers revocation after descriptor read)
    set_grants_live(&env, pid, &pkg_hash, &[]);
    let (st_u3, _, b_u3) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/tasks/sync/update"),
            Some(TOKEN),
            &[
                attr[0],
                attr[1],
                ("if-match", &if_match2),
                ("idempotency-key", "u1-upd-3"),
            ],
            Some(json!({ "enabled": true, "schedule": { "interval_secs": 900 }, "config": {} })),
        ))
        .await;
    assert_err(
        st_u3,
        &b_u3,
        StatusCode::FORBIDDEN,
        "plugin.capability_denied",
    );
    assert_eq!(
        env.state
            .store()
            .get_plugin_task_binding(pid, "sync")
            .unwrap()
            .unwrap()
            .definition_revision,
        def_rev2
    );
}

#[tokio::test]
async fn review_284_filters_capabilities() {
    let env = HttpEnv::new().await;
    env.insert_site("FilterTestSite");

    // 1. read:sites only -> filters.list 403, sites.list 200
    let pid_sites = "org.example.u4sites";
    let pkg_sites = build_ui_pkg(pid_sites, "u4SitesRemote", &["read:sites"], None, None);
    let h_sites = sha256_hex(&pkg_sites);
    let g_sites = json!([{ "capability": "read:sites", "scope": "Global", "sensitive": false }]);
    let inst = env.install_pkg(&pkg_sites, g_sites).await;
    env.enable_plugin(pid_sites, inst["revision"].as_i64().unwrap(), "en-u4s")
        .await;
    grant_ui_trust(&env, pid_sites).await;

    let (st_f, b_f) = ui_query_with(&env, pid_sites, &h_sites, 1, "filters.list", json!({})).await;
    assert_err(
        st_f,
        &b_f,
        StatusCode::FORBIDDEN,
        "plugin.capability_denied",
    );
    let (st_s, b_s) = ui_query_with(&env, pid_sites, &h_sites, 1, "sites.list", json!({})).await;
    assert_ok(st_s, &b_s, StatusCode::OK);

    // 2. read:catalog only -> runtime filters.list 403, config.options filters 200 with slim fields
    let pid_cat = "org.example.u4cat";
    let pkg_cat = build_ui_pkg(pid_cat, "u4CatRemote", &["read:catalog"], None, None);
    let h_cat = sha256_hex(&pkg_cat);
    let g_cat = json!([{ "capability": "read:catalog", "scope": "Global", "sensitive": false }]);
    let inst_c = env.install_pkg(&pkg_cat, g_cat).await;
    env.enable_plugin(pid_cat, inst_c["revision"].as_i64().unwrap(), "en-u4c")
        .await;
    grant_ui_trust(&env, pid_cat).await;

    let (st_cf, b_cf) = ui_query_with(&env, pid_cat, &h_cat, 1, "filters.list", json!({})).await;
    assert_err(
        st_cf,
        &b_cf,
        StatusCode::FORBIDDEN,
        "plugin.capability_denied",
    );
    let (st_opt, b_opt) = ui_query_with(
        &env,
        pid_cat,
        &h_cat,
        1,
        "config.options",
        json!({ "kind": "filters" }),
    )
    .await;
    let opt = assert_ok(st_opt, &b_opt, StatusCode::OK);
    assert!(opt["items"].is_array());

    // 3. read:subscribes -> runtime filters.list 200
    let pid_sub = "org.example.u4sub";
    let pkg_sub = build_ui_pkg(pid_sub, "u4SubRemote", &["read:subscribes"], None, None);
    let h_sub = sha256_hex(&pkg_sub);
    let g_sub = json!([{ "capability": "read:subscribes", "scope": "Global", "sensitive": false }]);
    let inst_sub = env.install_pkg(&pkg_sub, g_sub).await;
    env.enable_plugin(pid_sub, inst_sub["revision"].as_i64().unwrap(), "en-u4sub")
        .await;
    grant_ui_trust(&env, pid_sub).await;

    let (st_sf, b_sf) = ui_query_with(&env, pid_sub, &h_sub, 1, "filters.list", json!({})).await;
    assert_ok(st_sf, &b_sf, StatusCode::OK);
}

#[tokio::test]
async fn review_284_hidden_library() {
    let env = HttpEnv::new().await;
    let (hidden_lib, hidden_dir) = create_lib(&env, "Hidden");
    let (visible_lib, visible_dir) = create_lib(&env, "Visible");
    let only_hidden_mid = seed_media_in_dirs(&env, "HiddenMovie", &[&hidden_dir]);
    let shared_mid = seed_media_in_dirs(&env, "SharedMovie", &[&hidden_dir, &visible_dir]);

    let pid = "org.example.scopetest";
    let pkg = build_ui_pkg(
        pid,
        "scopeRemote",
        &["read:library", "read:libraries", "read:catalog"],
        None,
        None,
    );
    let h = sha256_hex(&pkg);
    let grants = json!([
        {"capability":"read:library","scope":{"Object":{"kind":"library","id":hidden_lib}},"sensitive":false},
        {"capability":"read:libraries","scope":"Global","sensitive":false},
        {"capability":"read:catalog","scope":"Global","sensitive":false},
    ]);
    env.state
        .store()
        .begin_library_removal(&hidden_lib)
        .unwrap();
    let (st_shared, body_shared) =
        scoped_query(&env, &pkg, grants, "media.get", json!({"id": shared_mid})).await;
    let shared_view = assert_ok(st_shared, &body_shared, StatusCode::OK);
    assert_ne!(
        shared_view["library_id"].as_str(),
        Some(hidden_lib.as_str()),
        "must not leak hidden library_id: {shared_view}"
    );

    // Narrow to only hidden_lib (no global catalog)
    set_grants_live(
        &env,
        pid,
        &h,
        &[PluginGrant {
            capability: "read:library".into(),
            scope: PluginGrantScope::Object {
                kind: "library".into(),
                id: hidden_lib.clone(),
            },
            sensitive: false,
        }],
    );
    let (st_mg, _) = ui_query_with(
        &env,
        pid,
        &h,
        1,
        "media.get",
        json!({"id": only_hidden_mid}),
    )
    .await;
    assert!(
        matches!(st_mg, StatusCode::NOT_FOUND | StatusCode::FORBIDDEN),
        "status={st_mg}"
    );

    let (st_hl, _) = ui_query_with(
        &env,
        pid,
        &h,
        1,
        "handles.resolve",
        json!({"kind": "library", "id": hidden_lib}),
    )
    .await;
    assert!(
        matches!(st_hl, StatusCode::NOT_FOUND | StatusCode::FORBIDDEN),
        "status={st_hl}"
    );

    let (st_hm, _) = ui_query_with(
        &env,
        pid,
        &h,
        1,
        "handles.resolve",
        json!({"kind": "media", "id": only_hidden_mid}),
    )
    .await;
    assert!(
        matches!(st_hm, StatusCode::NOT_FOUND | StatusCode::FORBIDDEN),
        "status={st_hm}"
    );

    // Global read:libraries + config.options libraries omit hidden_lib before pagination
    set_grants_live(
        &env,
        pid,
        &h,
        &[PluginGrant {
            capability: "read:libraries".into(),
            scope: PluginGrantScope::Global,
            sensitive: false,
        }],
    );
    let mut ll_ids = Vec::new();
    let mut ll_cursor: Option<String> = None;
    loop {
        let mut input = json!({"limit": 1});
        if let Some(c) = &ll_cursor {
            input["cursor"] = json!(c);
        }
        let (st_ll, b_ll) = ui_query_with(&env, pid, &h, 1, "libraries.list", input).await;
        let ll = assert_ok(st_ll, &b_ll, StatusCode::OK);
        for item in ll["items"].as_array().unwrap() {
            ll_ids.push(item["id"].as_str().unwrap().to_string());
        }
        match ll["next_cursor"].as_str() {
            Some(c) => ll_cursor = Some(c.to_string()),
            None => break,
        }
    }
    assert!(ll_ids.contains(&visible_lib), "{ll_ids:?}");
    assert!(!ll_ids.contains(&hidden_lib), "{ll_ids:?}");

    let mut co_ids = Vec::new();
    let mut co_cursor: Option<String> = None;
    loop {
        let mut input = json!({"kind": "libraries", "limit": 1});
        if let Some(c) = &co_cursor {
            input["cursor"] = json!(c);
        }
        let (st_co, b_co) = ui_query_with(&env, pid, &h, 1, "config.options", input).await;
        let co = assert_ok(st_co, &b_co, StatusCode::OK);
        for item in co["items"].as_array().unwrap() {
            co_ids.push(item["id"].as_str().unwrap().to_string());
        }
        match co["next_cursor"].as_str() {
            Some(c) => co_cursor = Some(c.to_string()),
            None => break,
        }
    }
    assert!(co_ids.contains(&visible_lib), "{co_ids:?}");
    assert!(!co_ids.contains(&hidden_lib), "{co_ids:?}");
}
