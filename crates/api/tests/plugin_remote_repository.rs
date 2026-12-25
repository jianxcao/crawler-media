#[path = "plugin_http_support/mod.rs"]
mod plugin_http_support;
#[path = "plugin_http_support/remote_repo.rs"]
mod remote_repo;

use std::net::SocketAddr;

use api::{ApiState, router};
use axum::body::to_bytes;
use axum::http::StatusCode;
use net_guard::TargetPolicy;
use plugin_http_support::{
    HttpEnv, TOKEN, assert_err, assert_ok, build_state,
    pkg::{build_task_package, schema_rev},
    req_json,
};
use remote_repo::{StubRepoServer, build_ui_fixture, pkg_route, sha256_hex};
use serde_json::{Value, json};
use tower::ServiceExt;

const OFFICIAL_INDEX_URL: &str =
    "https://raw.githubusercontent.com/jianxcao/crawler-media-plugins/main/registry/index.json";

fn build_env_with_loopback(addr: SocketAddr) -> HttpEnv {
    let dir = tempfile::tempdir_in("/tmp").expect("tempdir");
    let state: ApiState = build_state(dir.path()).with_plugin_http_policy_override(
        TargetPolicy::production().with_test_loopback_socket(addr),
    );
    let app = router(state.clone());
    HttpEnv {
        _dir: dir,
        state,
        app,
        member_token: String::new(),
    }
}

async fn get_json(env: &HttpEnv, path: &str, token: &str) -> (StatusCode, Value) {
    let (st, _, raw) = env
        .send(req_json("GET", path, Some(token), &[], None))
        .await;
    (st, raw)
}

async fn post_prepare_install(env: &HttpEnv, key: &str, body: Value) -> (StatusCode, Value) {
    let (st, _, raw) = env
        .send(req_json(
            "POST",
            "/api/v1/plugin-installations/prepare",
            Some(TOKEN),
            &[("if-match", "\"0\""), ("idempotency-key", key)],
            Some(body),
        ))
        .await;
    (st, raw)
}

async fn post_prepare_upgrade(
    env: &HttpEnv,
    pid: &str,
    rev: i64,
    key: &str,
    body: Value,
) -> (StatusCode, Value) {
    let (st, _, raw) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/upgrades/prepare"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev}\"")),
                ("idempotency-key", key),
            ],
            Some(body),
        ))
        .await;
    (st, raw)
}

async fn setup_local_repo(env: &HttpEnv, addr: SocketAddr) {
    let body = json!({
        "repositories": [{
            "id": "local",
            "name": "Local Stub",
            "index_url": format!("http://{addr}/index.json"),
            "enabled": true
        }]
    });
    let (st, _, raw) = env
        .send(req_json(
            "PUT",
            "/api/v1/plugin-repositories",
            Some(TOKEN),
            &[],
            Some(body),
        ))
        .await;
    assert_ok(st, &raw, StatusCode::OK);
}

#[tokio::test]
async fn plugin_repositories_crud_on_fresh_instance() {
    let env = HttpEnv::new().await;
    let (st_mem, _) = get_json(&env, "/api/v1/plugin-repositories", &env.member_token).await;
    assert_eq!(st_mem, StatusCode::FORBIDDEN);

    let (st0, b0) = get_json(&env, "/api/v1/plugin-repositories", TOKEN).await;
    let repos = assert_ok(st0, &b0, StatusCode::OK)["repositories"]
        .as_array()
        .cloned()
        .unwrap();
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0]["id"], "official");
    assert_eq!(repos[0]["index_url"], OFFICIAL_INDEX_URL);
    assert_eq!(repos[0]["builtin"], true);

    let save = json!({
        "repositories": [{
            "id": "community",
            "name": "Community",
            "index_url": "https://plugins.example.com/index.json",
            "enabled": true
        }]
    });
    let (st_put, _, b_put) = env
        .send(req_json(
            "PUT",
            "/api/v1/plugin-repositories",
            Some(TOKEN),
            &[("idempotency-key", "put-custom-1")],
            Some(save),
        ))
        .await;
    let list = assert_ok(st_put, &b_put, StatusCode::OK)["repositories"]
        .as_array()
        .cloned()
        .unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[1]["id"], "community");
    assert_eq!(list[1]["builtin"], false);
}

#[tokio::test]
async fn plugin_repositories_catalog_install_and_upgrade_flow() {
    let pkg1 = build_task_package("org.example.remote", "1.0.0", 1, false);
    let pkg2 = build_task_package("org.example.remote", "1.1.0", 1, false);
    let srv = StubRepoServer::start(vec![
        pkg_route("/v1.cmplugin", &pkg1),
        pkg_route("/v2.cmplugin", &pkg2),
    ]);
    let a = srv.addr;
    srv.set_index(json!([srv.entry(
        "org.example.remote",
        "Remote",
        "1.0.0",
        "/v1.cmplugin",
        sha256_hex(&pkg1)
    )]));

    let env = build_env_with_loopback(a);
    setup_local_repo(&env, a).await;

    let (st_p1, b_p1) = post_prepare_install(
        &env,
        "it-p1",
        json!({ "repo_id": "local", "plugin_id": "org.example.remote" }),
    )
    .await;
    let prep1 = &assert_ok(st_p1, &b_p1, StatusCode::ACCEPTED)["result"];
    let (st_e1, _, b_e1) = env
        .send(req_json(
            "POST",
            "/api/v1/plugin-installations",
            Some(TOKEN),
            &[("if-match", "\"0\""), ("idempotency-key", "it-e1")],
            Some(json!({ "preparation_id": prep1["preparation_id"], "consent_token": prep1["consent_token"], "grants": [] })),
        ))
        .await;
    assert_eq!(
        assert_ok(st_e1, &b_e1, StatusCode::ACCEPTED)["state"],
        "succeeded"
    );

    let rev1 = env.get_plugin_rev("org.example.remote").await;
    env.enable_plugin("org.example.remote", rev1, "it-en").await;
    let rev2 = env.get_plugin_rev("org.example.remote").await;

    srv.set_index(json!([srv.entry(
        "org.example.remote",
        "Remote",
        "1.1.0",
        "/v2.cmplugin",
        sha256_hex(&pkg2)
    )]));

    let (st_cat, b_cat) = get_json(&env, "/api/v1/plugin-repositories/local/catalog", TOKEN).await;
    let cat = assert_ok(st_cat, &b_cat, StatusCode::OK);
    assert_eq!(cat["plugins"][0]["installed_version"], "1.0.0");
    assert_eq!(cat["plugins"][0]["lifecycle"], "enabled");
    assert_eq!(cat["plugins"][0]["update_available"], true);

    let srev = schema_rev(false, None);
    let (st_up, b_up) = post_prepare_upgrade(
        &env,
        "org.example.remote",
        rev2,
        "it-up",
        json!({
            "repo_id": "local",
            "state_policy": "preserve",
            "target_config": { "schema_revision": srev, "values": { "mode": "v2" } },
        }),
    )
    .await;
    let up_prep = &assert_ok(st_up, &b_up, StatusCode::ACCEPTED)["result"];
    assert_eq!(up_prep["version"], "1.1.0");
    let record = env
        .state
        .store()
        .get_plugin("org.example.remote")
        .unwrap()
        .unwrap();
    let installed = env
        .state
        .store()
        .get_plugin_version(&record.plugin_id, &record.package_hash)
        .unwrap()
        .unwrap();
    assert_eq!(installed.package_source, "repository");
}

async fn execute_repository_install(
    env: &HttpEnv,
    body: Value,
    key_prefix: &str,
) -> (Value, Value) {
    let (st_p, b_p) = post_prepare_install(env, &format!("{key_prefix}-p"), body).await;
    let prep = assert_ok(st_p, &b_p, StatusCode::ACCEPTED)["result"].clone();
    let (st_e, _, b_e) = env
        .send(req_json(
            "POST",
            "/api/v1/plugin-installations",
            Some(TOKEN),
            &[
                ("if-match", "\"0\""),
                ("idempotency-key", &format!("{key_prefix}-e")),
            ],
            Some(json!({
                "preparation_id": prep["preparation_id"],
                "consent_token": prep["consent_token"],
                "grants": [],
            })),
        ))
        .await;
    (prep, assert_ok(st_e, &b_e, StatusCode::ACCEPTED))
}

async fn get_ui_descriptor(env: &HttpEnv, plugin_id: &str) -> Value {
    let (st, body) = get_json(env, &format!("/api/v1/plugins/{plugin_id}/ui"), TOKEN).await;
    assert_ok(st, &body, StatusCode::OK)
}

async fn execute_repository_upgrade(
    env: &HttpEnv,
    plugin_id: &str,
    repo_id: &str,
    rev: i64,
    key_prefix: &str,
) -> (Value, Value) {
    let (st_up, b_up) = post_prepare_upgrade(
        env,
        plugin_id,
        rev,
        &format!("{key_prefix}-p"),
        json!({ "repo_id": repo_id, "state_policy": "preserve" }),
    )
    .await;
    let prep = assert_ok(st_up, &b_up, StatusCode::ACCEPTED)["result"].clone();
    let (st_ue, _, b_ue) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{plugin_id}/upgrade"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev}\"")),
                ("idempotency-key", &format!("{key_prefix}-e")),
            ],
            Some(json!({
                "preparation_id": prep["preparation_id"],
                "consent_token": prep["consent_token"],
                "grants": [],
                "state_policy": "preserve",
                "target_config_digest": prep["target_config_digest"],
            })),
        ))
        .await;
    (prep, assert_ok(st_ue, &b_ue, StatusCode::ACCEPTED))
}

async fn fetch_ui_asset_with_admin_cookie(env: &HttpEnv, entry_url: &str) -> (StatusCode, Vec<u8>) {
    let login = json!({ "username": "admin", "password": plugin_http_support::ADMIN_PASS });
    let (st_login, hdrs, _) = env
        .send(req_json(
            "POST",
            "/api/v1/auth/login",
            None,
            &[],
            Some(login),
        ))
        .await;
    assert_eq!(st_login, StatusCode::OK);
    let cookie = hdrs
        .get(axum::http::header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let resp = env
        .app
        .clone()
        .oneshot(req_json(
            "GET",
            entry_url,
            None,
            &[("cookie", cookie)],
            None,
        ))
        .await
        .unwrap();
    let st = resp.status();
    let raw = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (st, raw.to_vec())
}

async fn setup_community_repo(env: &HttpEnv, addr: SocketAddr) {
    let body = json!({
        "repositories": [{
            "id": "community", "name": "Community Repo",
            "index_url": format!("http://{addr}/index.json"),
            "enabled": true, "builtin": false
        }]
    });
    let (st, _, raw) = env
        .send(req_json(
            "PUT",
            "/api/v1/plugin-repositories",
            Some(TOKEN),
            &[("idempotency-key", "comm-repo")],
            Some(body),
        ))
        .await;
    assert_ok(st, &raw, StatusCode::OK);
}

#[tokio::test]
async fn repository_rejects_bad_hash_and_does_not_automatically_trust_ui() {
    let pkg_notrust = build_ui_fixture("org.example.commno", "1.0.0", "cm_commno_v1");
    let srv = StubRepoServer::start(vec![pkg_route("/no.cmplugin", &pkg_notrust)]);
    let a = srv.addr;
    srv.set_index(json!([
        srv.entry(
            "org.example.commno",
            "不信任UI",
            "1.0.0",
            "/no.cmplugin",
            sha256_hex(&pkg_notrust)
        ),
        srv.entry(
            "org.example.badsha",
            "篡改包",
            "1.0.0",
            "/no.cmplugin",
            "0".repeat(64)
        ),
    ]));

    let env = build_env_with_loopback(a);
    setup_community_repo(&env, a).await;

    for (pid, key, st_exp, code_exp) in [(
        "org.example.badsha",
        "comm-bad",
        StatusCode::BAD_REQUEST,
        "plugin.invalid_package",
    )] {
        let (st, b) = post_prepare_install(
            &env,
            key,
            json!({ "repo_id": "community", "plugin_id": pid }),
        )
        .await;
        assert_err(st, &b, st_exp, code_exp);
    }

    let (_prep_no, op_no) = execute_repository_install(
        &env,
        json!({ "repo_id": "community", "plugin_id": "org.example.commno" }),
        "comm-no",
    )
    .await;
    assert_eq!(op_no["state"], "succeeded");
    assert_eq!(
        get_ui_descriptor(&env, "org.example.commno").await["ui_trusted"],
        false
    );
}

#[tokio::test]
async fn repository_catalog_rejects_legacy_signature_url() {
    let pkg = build_task_package("org.example.legacy-entry", "1.0.0", 1, false);
    let srv = StubRepoServer::start(vec![pkg_route("/legacy.cmplugin", &pkg)]);
    let mut entry = srv.entry(
        "org.example.legacy-entry",
        "Legacy Entry",
        "1.0.0",
        "/legacy.cmplugin",
        sha256_hex(&pkg),
    );
    entry["signature_url"] = json!(format!("http://{}/obsolete", srv.addr));
    srv.set_index(json!([entry]));

    let env = build_env_with_loopback(srv.addr);
    setup_local_repo(&env, srv.addr).await;
    let (status, body) = post_prepare_install(
        &env,
        "legacy-entry",
        json!({"repo_id":"local", "plugin_id":"org.example.legacy-entry"}),
    )
    .await;
    assert_err(
        status,
        &body,
        StatusCode::UNPROCESSABLE_ENTITY,
        "plugin.invalid_catalog",
    );
}

#[tokio::test]
async fn repository_install_upgrade_rollback_and_manifest_tamper() {
    let pkg1 = build_ui_fixture("org.example.commui", "1.0.0", "cm_commui_v1");
    let pkg2 = build_ui_fixture("org.example.commui", "1.1.0", "cm_commui_v2");
    let srv = StubRepoServer::start(vec![
        pkg_route("/v1.cmplugin", &pkg1),
        pkg_route("/v2.cmplugin", &pkg2),
    ]);
    let a = srv.addr;
    srv.set_index(json!([srv.entry(
        "org.example.commui",
        "社区插件",
        "1.0.0",
        "/v1.cmplugin",
        sha256_hex(&pkg1)
    )]));

    let env = build_env_with_loopback(a);
    setup_community_repo(&env, a).await;

    let (_prep1, op1) = execute_repository_install(
        &env,
        json!({ "repo_id": "community", "plugin_id": "org.example.commui" }),
        "comm-i1",
    )
    .await;
    assert_eq!(op1["state"], "succeeded");
    assert_eq!(
        get_ui_descriptor(&env, "org.example.commui").await["ui_trusted"],
        false
    );
    plugin_http_support::plugins_fixture::grant_ui_trust(&env, "org.example.commui").await;
    assert_eq!(
        get_ui_descriptor(&env, "org.example.commui").await["ui_trusted"],
        true
    );
    let rev1 = env.get_plugin_rev("org.example.commui").await;
    env.enable_plugin("org.example.commui", rev1, "comm-en1")
        .await;

    let rev2 = env.get_plugin_rev("org.example.commui").await;
    srv.set_index(json!([srv.entry(
        "org.example.commui",
        "社区插件",
        "1.1.0",
        "/v2.cmplugin",
        "f".repeat(64)
    )]));
    let (st_ut, b_ut) = post_prepare_upgrade(
        &env,
        "org.example.commui",
        rev2,
        "comm-ut",
        json!({ "repo_id": "community", "state_policy": "preserve" }),
    )
    .await;
    assert_err(
        st_ut,
        &b_ut,
        StatusCode::BAD_REQUEST,
        "plugin.invalid_package",
    );

    srv.set_index(json!([srv.entry(
        "org.example.commui",
        "社区插件",
        "1.1.0",
        "/v2.cmplugin",
        sha256_hex(&pkg2)
    )]));
    let (_up_prep, op2) =
        execute_repository_upgrade(&env, "org.example.commui", "community", rev2, "comm-u").await;
    assert_eq!(op2["state"], "succeeded");
    let rev3 = env.get_plugin_rev("org.example.commui").await;
    env.enable_plugin("org.example.commui", rev3, "comm-en2")
        .await;
    let ui2_before = get_ui_descriptor(&env, "org.example.commui").await;
    assert_eq!(
        (&ui2_before["version"], &ui2_before["ui_trusted"]),
        (&json!("1.1.0"), &json!(false))
    );
    plugin_http_support::plugins_fixture::grant_ui_trust(&env, "org.example.commui").await;
    let ui2 = get_ui_descriptor(&env, "org.example.commui").await;
    assert_eq!(
        (&ui2["version"], &ui2["ui_trusted"]),
        (&json!("1.1.0"), &json!(true))
    );
    let (st_ok, raw_ok) =
        fetch_ui_asset_with_admin_cookie(&env, ui2["entry_url"].as_str().unwrap()).await;
    assert_eq!(
        st_ok,
        StatusCode::OK,
        "asset: {}",
        String::from_utf8_lossy(&raw_ok)
    );

    assert_repo_rollback_and_manifest_tamper(&env, "org.example.commui", &sha256_hex(&pkg1)).await;
}

async fn assert_repo_rollback_and_manifest_tamper(env: &HttpEnv, pid: &str, v1_hash: &str) {
    let rev = env.get_plugin_rev(pid).await;
    let (st_p, b_p) = post_prepare_upgrade(
        env,
        pid,
        rev,
        "comm-rb-p",
        json!({ "version": "1.0.0", "package_hash": v1_hash, "state_policy": "preserve" }),
    )
    .await;
    let prep = assert_ok(st_p, &b_p, StatusCode::ACCEPTED)["result"].clone();
    let (st_rb, _, b_rb) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/rollback"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev}\"")),
                ("idempotency-key", "comm-rb-e"),
            ],
            Some(json!({
                "package_hash": v1_hash,
                "preparation_id": prep["preparation_id"],
                "consent_token": prep["consent_token"],
                "grants": [],
                "state_policy": "preserve",
                "target_config_digest": prep["config_diff"]["target_config_digest"]
            })),
        ))
        .await;
    assert_eq!(
        assert_ok(st_rb, &b_rb, StatusCode::ACCEPTED)["state"],
        "succeeded"
    );
    let rev_rb = env.get_plugin_rev(pid).await;
    env.enable_plugin(pid, rev_rb, "comm-en-rb").await;
    let ui_rb = get_ui_descriptor(env, pid).await;
    assert_eq!(
        (&ui_rb["version"], &ui_rb["ui_trusted"]),
        (&json!("1.0.0"), &json!(true))
    );

    let manifest_path = env
        .state
        .store()
        .data_dir()
        .join("plugins/packages")
        .join(v1_hash)
        .join("ui/asset-manifest.json");
    std::fs::write(&manifest_path, b"{\"version\":1,\"files\":[]}").unwrap();
    let (st_corrupt, raw_corrupt) =
        fetch_ui_asset_with_admin_cookie(env, ui_rb["entry_url"].as_str().unwrap()).await;
    let err_json: Value = serde_json::from_slice(&raw_corrupt).unwrap();
    assert_err(
        st_corrupt,
        &err_json,
        StatusCode::FORBIDDEN,
        "plugin.ui_asset_corrupted",
    );
}
