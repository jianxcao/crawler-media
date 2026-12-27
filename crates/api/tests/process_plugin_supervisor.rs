use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use api::plugins::process::{
    ProcessError, ProcessPluginState, compute_socket_path, current_host_platform, plugin_data_dir,
};
use api::{ApiState, Store, router};
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use downloader::MemoryDownloader;
use indexer::{FetchRequest, Fetcher, IndexerError, RegistrySnapshot};
use plugin_package::build_deterministic_cmplugin_zip;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use uuid::Uuid;

const ADMIN_TOKEN: &str = "proc-sup-admin-secret";
const ADMIN_PASS: &str = "proc-sup-admin-pass-123!";
const PLUGIN_ID: &str = "cm.fixture";

struct OfflineFetcher;
impl Fetcher for OfflineFetcher {
    fn fetch(&self, _: &FetchRequest) -> Result<String, IndexerError> {
        Err(IndexerError::Fetch("offline".into()))
    }
}

#[path = "support/process_fixture.rs"]
mod process_fixture;

fn fixture_binary_path() -> PathBuf {
    process_fixture::fixture_binary_path()
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn build_process_fixture_package() -> (Vec<u8>, String, &'static str) {
    build_process_fixture_package_version("0.1.0")
}

fn build_process_fixture_package_version(version: &str) -> (Vec<u8>, String, &'static str) {
    let platform = current_host_platform().expect("supported test platform");
    let bin_path = fixture_binary_path();
    let bin_bytes = std::fs::read(&bin_path).unwrap_or_else(|e| {
        panic!(
            "build sdk process-fixture first ({}): {e}",
            bin_path.display()
        )
    });
    let bin_sha = sha256_hex(&bin_bytes);
    let bin_entry = format!("bin/process-fixture-{platform}");
    let manifest = format!(
        r#"manifest_version = 1
id = "{PLUGIN_ID}"
name = "Process Fixture"
version = "{version}"
api = "1.0.0"
runtime = "process"
license = "MIT"
authors = ["Test"]
description = "Fixture"
config_schema = "schemas/config.schema.json"
state_schema = 1

[process]
health_path = "/healthz"
startup_timeout_secs = 15
drain_timeout_secs = 5
max_restart_attempts = 5

[process.binaries.{platform}]
path = "{bin_entry}"
sha256 = "{bin_sha}"

[[components]]
id = "main"
entry = "process"
world = "process-plugin"
permissions = [
  "library:read",
  "events:transfer.completed",
  "command:library.replace-with-strm",
  "endpoints",
  "endpoints:public",
  "endpoints:external-redirect",
]

[[components.events]]
id = "transfer.completed"

[[components.endpoints]]
id = "echo"
method = "ANY"
path = "/admin/*"
auth = "user"
input_schema = "{{}}"
capabilities = []

[[components.endpoints]]
id = "play"
method = "GET"
path = "/play/*"
auth = "public"
allow_external_redirect = true
streaming = true
input_schema = "{{}}"
capabilities = []
"#
    );
    let cfg_schema = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","additionalProperties":false,"properties":{}}"#;
    let entries = BTreeMap::from([
        ("plugin.toml".into(), manifest.into_bytes()),
        (
            "schemas/config.schema.json".into(),
            cfg_schema.as_bytes().to_vec(),
        ),
        (bin_entry, bin_bytes),
    ]);
    let zip = build_deterministic_cmplugin_zip(&entries).expect("build zip");
    (zip, bin_sha, platform)
}

struct TestEnv {
    _dir: tempfile::TempDir,
    state: ApiState,
    app: axum::Router,
}

impl TestEnv {
    async fn new() -> Self {
        let dir = tempfile::tempdir_in("/tmp").expect("tempdir");
        let store = Arc::new(Store::open(dir.path().join("data")).expect("store"));
        let dl = Arc::new(MemoryDownloader::new(dir.path().join("dl")));
        let snap = RegistrySnapshot::builtin().expect("snap");
        let state = ApiState::new_arc_with_admin_password(
            store,
            ADMIN_TOKEN.into(),
            Some(ADMIN_PASS.into()),
            snap,
            Arc::new(OfflineFetcher),
            dl,
        )
        .expect("state");
        let app = router(state.clone());
        Self {
            _dir: dir,
            state,
            app,
        }
    }

    async fn send(&self, req: Request<Body>) -> (StatusCode, Value) {
        let resp = self.app.clone().oneshot(req).await.expect("oneshot");
        let st = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.expect("bytes");
        let val = serde_json::from_slice(&bytes)
            .unwrap_or_else(|e| panic!("non-json {st} ({e}): {}", String::from_utf8_lossy(&bytes)));
        (st, val)
    }

    async fn post_json(&self, uri: &str, rev: &str, key: &str, body: Value) -> (StatusCode, Value) {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
            .header("if-match", rev)
            .header("idempotency-key", format!("{key}-{}", Uuid::new_v4()))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("req");
        self.send(req).await
    }

    async fn get_json(&self, uri: &str) -> (StatusCode, Value) {
        let req = Request::builder()
            .method("GET")
            .uri(uri)
            .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
            .body(Body::empty())
            .expect("req");
        self.send(req).await
    }

    async fn reauth(&self, purpose: &str) -> String {
        let (st, val) = self
            .post_json(
                "/api/v1/plugin-reauth",
                "\"0\"",
                "reauth",
                json!({ "password": ADMIN_PASS, "purpose": purpose }),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{val:?}");
        val["data"]["reauth_token"].as_str().expect("token").into()
    }

    async fn install_fixture(&self, pkg: &[u8]) -> Value {
        let uid = Uuid::new_v4().to_string();
        let tok = self.reauth("plugin:upload").await;
        let bd = "----ProcTestBoundary";
        let mut raw = Vec::new();
        for (name, fname, data) in [
            ("upload_id", None, uid.as_bytes()),
            ("file", Some("fixture.cmplugin"), pkg),
            ("reauth_token", None, tok.as_bytes()),
        ] {
            raw.extend_from_slice(format!("--{bd}\r\n").as_bytes());
            let hdr = match fname {
                Some(f) => format!(
                    "Content-Disposition: form-data; name=\"{name}\"; filename=\"{f}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
                ),
                None => format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n"),
            };
            raw.extend_from_slice(hdr.as_bytes());
            raw.extend_from_slice(data);
            raw.extend_from_slice(b"\r\n");
        }
        raw.extend_from_slice(format!("--{bd}--\r\n").as_bytes());
        let up_req = Request::builder()
            .method("POST")
            .uri("/api/v1/plugin-uploads")
            .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
            .header("if-match", "\"0\"")
            .header("idempotency-key", format!("up-{uid}"))
            .header(
                "content-type",
                format!("multipart/form-data; boundary={bd}"),
            )
            .body(Body::from(raw))
            .expect("upload req");
        let (su, bu) = self.send(up_req).await;
        assert_eq!(su, StatusCode::CREATED, "{bu:?}");

        let (sp, bp) = self
            .post_json(
                "/api/v1/plugin-installations/prepare",
                "\"0\"",
                "prep",
                json!({ "upload_id": uid }),
            )
            .await;
        assert_eq!(sp, StatusCode::ACCEPTED, "{bp:?}");
        let p = &bp["data"]["result"];
        let (si, bi) = self
            .post_json(
                "/api/v1/plugin-installations",
                "\"0\"",
                "inst",
                json!({
                    "preparation_id": p["preparation_id"],
                    "consent_token": p["consent_token"],
                    "grants": [],
                }),
            )
            .await;
        assert_eq!(
            (si, &bi["data"]["state"]),
            (StatusCode::ACCEPTED, &json!("succeeded")),
            "{bi:?}"
        );
        let (_, det) = self.get_json(&format!("/api/v1/plugins/{PLUGIN_ID}")).await;
        det["data"].clone()
    }
}

#[tokio::test]
async fn process_plugin_trust_gate_spawn_socket_disable_and_uninstall() {
    let (pkg, _bin_sha, _platform) = build_process_fixture_package();
    let env = TestEnv::new().await;
    let installed = env.install_fixture(&pkg).await;
    let rev = installed["revision"].as_i64().expect("rev");

    // Enabling before trust grant must be rejected with 409 plugin.process_trust_required.
    let (st_blocked, body_blocked) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/enable"),
            &format!("\"{rev}\""),
            "en-untrusted",
            json!({}),
        )
        .await;
    assert_eq!(st_blocked, StatusCode::CONFLICT, "{body_blocked:?}");
    assert_eq!(
        body_blocked["error"]["code"],
        "plugin.process_trust_required"
    );

    // Grant process execution trust via HTTP with reauth + hashes, then enable.
    let pkg_hash = installed["package_hash"]
        .as_str()
        .expect("pkg hash")
        .to_string();
    let no_reauth_resp = env
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/plugins/{PLUGIN_ID}/process-trust/grant"))
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .header("if-match", "\"0\"")
                .header(
                    "idempotency-key",
                    format!("pt-no-reauth-{}", Uuid::new_v4()),
                )
                .header("content-type", "application/json")
                .body(Body::from(json!({ "expected_revision": 0 }).to_string()))
                .expect("req"),
        )
        .await
        .expect("oneshot");
    let st_no_reauth = no_reauth_resp.status();
    assert!(
        matches!(
            st_no_reauth,
            StatusCode::FORBIDDEN | StatusCode::UNPROCESSABLE_ENTITY | StatusCode::BAD_REQUEST
        ),
        "process-trust/grant without reauth_token must be rejected, got {st_no_reauth}"
    );
    let wrong_tok = env.reauth("plugin:upload").await;
    let (st_wrong, _) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/process-trust/grant"),
            "\"0\"",
            "pt-wrong-reauth",
            json!({
                "expected_revision": 0,
                "reauth_token": wrong_tok,
                "package_sha256": pkg_hash,
                "binary_sha256": _bin_sha,
            }),
        )
        .await;
    assert_eq!(
        st_wrong,
        StatusCode::FORBIDDEN,
        "wrong purpose reauth must fail"
    );

    let mismatch_tok = env.reauth("plugin-process-trust").await;
    let (st_mismatch, body_mismatch) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/process-trust/grant"),
            "\"0\"",
            "pt-bad-sha",
            json!({
                "expected_revision": 0,
                "reauth_token": mismatch_tok,
                "package_sha256": pkg_hash,
                "binary_sha256": "f".repeat(64),
            }),
        )
        .await;
    assert_eq!(st_mismatch, StatusCode::CONFLICT, "{body_mismatch:?}");
    assert_eq!(body_mismatch["error"]["code"], "plugin.package_conflict");

    let trust_tok = env.reauth("plugin-process-trust").await;
    let (st_grant, body_grant) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/process-trust/grant"),
            "\"0\"",
            "pt-grant",
            json!({
                "expected_revision": 0,
                "reauth_token": trust_tok,
                "package_sha256": pkg_hash,
                "binary_sha256": _bin_sha,
            }),
        )
        .await;
    assert_eq!(st_grant, StatusCode::OK, "{body_grant:?}");

    let (st_en, body_en) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/enable"),
            &format!("\"{rev}\""),
            "en-trusted",
            json!({}),
        )
        .await;
    assert_eq!(
        (st_en, &body_en["data"]["state"]),
        (StatusCode::ACCEPTED, &json!("succeeded")),
        "{body_en:?}"
    );

    let sup = env.state.plugins().process_supervisor();
    sup.wait_ready(PLUGIN_ID, Duration::from_secs(10))
        .await
        .expect("process fixture ready");
    let status = sup.status(PLUGIN_ID);
    assert_eq!(status.state, ProcessPluginState::Ready);
    assert!(status.pid.is_some());

    let sock_path = compute_socket_path(env.state.store().data_dir(), PLUGIN_ID);
    assert!(
        sock_path.exists(),
        "socket should exist at {}",
        sock_path.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&sock_path)
            .expect("sock meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "socket must be 0600");
    }

    // Create sentinel file in plugin data dir, then disable & uninstall with purge.
    let pdata = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
    let sentinel = pdata.join("state.db");
    std::fs::write(&sentinel, b"data").expect("write sentinel");

    let (_, det2) = env.get_json(&format!("/api/v1/plugins/{PLUGIN_ID}")).await;
    let rev2 = det2["data"]["revision"].as_i64().expect("rev2");
    let (st_dis, body_dis) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/disable"),
            &format!("\"{rev2}\""),
            "dis",
            json!({}),
        )
        .await;
    assert_eq!(
        (st_dis, &body_dis["data"]["state"]),
        (StatusCode::ACCEPTED, &json!("succeeded")),
        "{body_dis:?}"
    );
    assert_eq!(sup.status(PLUGIN_ID).state, ProcessPluginState::Stopped);
    assert!(!sock_path.exists(), "socket must be cleaned up on disable");

    let (_, det3) = env.get_json(&format!("/api/v1/plugins/{PLUGIN_ID}")).await;
    let rev3 = det3["data"]["revision"].as_i64().expect("rev3");
    let (st_un, body_un) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/uninstall"),
            &format!("\"{rev3}\""),
            "uninst",
            json!({ "remove_private_data": true }),
        )
        .await;
    assert_eq!(
        (st_un, &body_un["data"]["state"]),
        (StatusCode::ACCEPTED, &json!("succeeded")),
        "{body_un:?}"
    );
    assert!(
        !pdata.exists(),
        "plugin data dir must be purged on uninstall"
    );
}

#[tokio::test]
async fn process_plugin_refuses_spawn_on_readonly_instance() {
    let (_pkg, bin_sha, platform) = build_process_fixture_package();
    let env = TestEnv::new().await;
    let store = env.state.store();
    let data_dir = store.data_dir();
    let spec = api::plugins::process::ProcessPluginSpec {
        plugin_id: PLUGIN_ID.into(),
        version: "0.1.0".into(),
        generation: 1,
        package_hash: "a".repeat(64),
        binary_path: fixture_binary_path(),
        binary_sha256: bin_sha,
        platform: platform.into(),
        host_data_dir: data_dir.to_path_buf(),
        plugin_data_dir: plugin_data_dir(data_dir, PLUGIN_ID),
        socket_path: compute_socket_path(data_dir, PLUGIN_ID),
        config_json: "{}".into(),
        libraries_json: "[]".into(),
        writable_dirs_json: "{}".into(),
        startup_timeout: Duration::from_secs(5),
        graceful_shutdown_timeout: Duration::from_secs(5),
        health_path: "/healthz".into(),
        max_restart_attempts: 5,
        log_dir: api::plugins::process::plugin_log_dir(data_dir),
        log_level: "info".into(),
    };
    let err = env
        .state
        .plugins()
        .process_supervisor()
        .start_plugin(spec, false, true, std::sync::Arc::new(|| Ok("[]".into())))
        .await
        .expect_err("read-only instance must refuse spawn");
    assert!(matches!(err, ProcessError::ReadOnlyInstance), "got {err:?}");
}

#[tokio::test]
async fn revoke_process_trust_disables_and_blocks_restart_and_untrusted_disable_succeeds() {
    let (pkg, bin_sha, _platform) = build_process_fixture_package();
    let env = TestEnv::new().await;
    let installed = env.install_fixture(&pkg).await;
    let pkg_hash = installed["package_hash"]
        .as_str()
        .expect("pkg hash")
        .to_string();
    let rev = installed["revision"].as_i64().expect("rev");

    let tok = env.reauth("plugin-process-trust").await;
    let (sg, bg) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/process-trust/grant"),
            "\"0\"",
            "grant",
            json!({
                "expected_revision": 0,
                "reauth_token": tok,
                "package_sha256": pkg_hash,
                "binary_sha256": bin_sha,
            }),
        )
        .await;
    assert_eq!(sg, StatusCode::OK, "{bg:?}");
    let trust_rev = bg["data"]["revision"].as_i64().expect("trust rev");

    let (se, be) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/enable"),
            &format!("\"{rev}\""),
            "enable",
            json!({}),
        )
        .await;
    assert_eq!(
        (se, &be["data"]["state"]),
        (StatusCode::ACCEPTED, &json!("succeeded")),
        "{be:?}"
    );
    let sup = env.state.plugins().process_supervisor();
    sup.wait_ready(PLUGIN_ID, Duration::from_secs(10))
        .await
        .expect("ready");

    // 1. Revoking trust directly in store must NOT block disable_plugin (copy-paste bug regression).
    env.state
        .store()
        .revoke_process_trust(PLUGIN_ID, &pkg_hash, trust_rev, "2026-12-25T01:00:00Z")
        .expect("store revoke");
    let (_, det_a) = env.get_json(&format!("/api/v1/plugins/{PLUGIN_ID}")).await;
    let rev_a = det_a["data"]["revision"].as_i64().expect("rev_a");
    let (sd, bd) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/disable"),
            &format!("\"{rev_a}\""),
            "dis-untrusted",
            json!({}),
        )
        .await;
    assert_eq!(
        (sd, &bd["data"]["state"]),
        (StatusCode::ACCEPTED, &json!("succeeded")),
        "disabling plugin after trust revocation must succeed: {bd:?}"
    );

    // 2. Re-grant, re-enable, then revoke via HTTP: must stop process, persist disabled, block restart.
    let tok2 = env.reauth("plugin-process-trust").await;
    let (sg2, bg2) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/process-trust/grant"),
            "\"0\"",
            "grant2",
            json!({
                "expected_revision": trust_rev + 1,
                "reauth_token": tok2,
                "package_sha256": pkg_hash,
                "binary_sha256": bin_sha,
            }),
        )
        .await;
    assert_eq!(sg2, StatusCode::OK, "{bg2:?}");
    let trust_rev2 = bg2["data"]["revision"].as_i64().expect("trust rev2");

    let (_, det_b) = env.get_json(&format!("/api/v1/plugins/{PLUGIN_ID}")).await;
    let rev_b = det_b["data"]["revision"].as_i64().expect("rev_b");
    let (se2, be2) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/enable"),
            &format!("\"{rev_b}\""),
            "enable2",
            json!({}),
        )
        .await;
    assert_eq!(
        (se2, &be2["data"]["state"]),
        (StatusCode::ACCEPTED, &json!("succeeded")),
        "{be2:?}"
    );
    sup.wait_ready(PLUGIN_ID, Duration::from_secs(10))
        .await
        .expect("ready2");

    let (sr, br) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/process-trust/revoke"),
            "\"0\"",
            "revoke-http",
            json!({ "expected_revision": trust_rev2 }),
        )
        .await;
    assert_eq!(sr, StatusCode::OK, "{br:?}");
    assert_eq!(sup.status(PLUGIN_ID).state, ProcessPluginState::Stopped);

    let (_, det_c) = env.get_json(&format!("/api/v1/plugins/{PLUGIN_ID}")).await;
    assert_eq!(
        det_c["data"]["enabled"], false,
        "revoking process trust must durably disable plugin: {det_c:?}"
    );

    let (srs, brs) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/process/restart"),
            "\"0\"",
            "restart-revoked",
            json!({}),
        )
        .await;
    assert!(
        matches!(srs, StatusCode::CONFLICT | StatusCode::FORBIDDEN),
        "restart after trust revocation must be blocked: {srs} {brs:?}"
    );
}

#[tokio::test]
async fn restart_with_active_sse_action_loop_finishes_fast_and_stays_ready() {
    let env = TestEnv::new().await;
    let action_loop = api::plugins::process::action_consumer::spawn_action_loop(env.state.clone());

    enable_for_review(&env).await;
    let sup = env.state.plugins().process_supervisor().clone();
    let pid_before = sup.status(PLUGIN_ID).pid;
    assert!(pid_before.is_some());

    // Give spawn_action_loop time to open SSE /actions/stream over UDS.
    tokio::time::sleep(Duration::from_millis(400)).await;

    let started = std::time::Instant::now();
    let (sr, br) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/process/restart"),
            "\"0\"",
            "restart-with-sse",
            json!({}),
        )
        .await;
    let elapsed = started.elapsed();

    assert_eq!(sr, StatusCode::OK, "{br:?}");
    assert_eq!(sup.status(PLUGIN_ID).state, ProcessPluginState::Ready);
    assert_ne!(sup.status(PLUGIN_ID).pid, pid_before);
    assert!(
        elapsed < Duration::from_secs(3),
        "restart with active SSE watcher took too long ({elapsed:?}); expected immediate SSE disconnect instead of waiting for drain timeout"
    );

    action_loop.abort();
    sup.stop_all().await;
}

async fn enable_for_review(env: &TestEnv) {
    let (pkg, bin_sha, platform) = build_process_fixture_package();
    let installed = env.install_fixture(&pkg).await;
    let pkg_hash = installed["package_hash"]
        .as_str()
        .expect("pkg hash")
        .to_string();

    let tok = env.reauth("plugin-process-trust").await;
    let (sg, bg) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/process-trust/grant"),
            "\"0\"",
            "grant-sse-restart",
            json!({
                "expected_revision": 0,
                "reauth_token": tok,
                "package_sha256": pkg_hash,
                "binary_sha256": bin_sha,
            }),
        )
        .await;
    assert_eq!(sg, StatusCode::OK, "{platform} {bg:?}");

    let (_, det) = env.get_json(&format!("/api/v1/plugins/{PLUGIN_ID}")).await;
    let rev = det["data"]["revision"].as_i64().expect("rev");
    let (se, be) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/enable"),
            &format!("\"{rev}\""),
            "enable-sse-restart",
            json!({}),
        )
        .await;
    assert_eq!(
        (se, &be["data"]["state"]),
        (StatusCode::ACCEPTED, &json!("succeeded")),
        "{be:?}"
    );

    let sup = env.state.plugins().process_supervisor().clone();
    sup.wait_ready(PLUGIN_ID, Duration::from_secs(10))
        .await
        .expect("initial ready");
}

async fn ready_for_review() -> TestEnv {
    let env = TestEnv::new().await;
    enable_for_review(&env).await;
    env
}

#[tokio::test]
async fn review_f462_scoped_reset_preserves_private_dir() {
    let env = TestEnv::new().await;
    let (pkg, _, _) = build_process_fixture_package();
    let installed = env.install_fixture(&pkg).await;
    let rev = installed["revision"].as_i64().unwrap();
    let data_dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(&data_dir).unwrap();
    let file = data_dir.join("state.db");
    std::fs::write(&file, b"unrelated private state").unwrap();
    let id = domain::SiteId::new();
    env.state
        .store()
        .insert_site(&domain::Site {
            id,
            name: "Reset Site".into(),
            url: "https://example.invalid/".into(),
            profile_id: "demo".into(),
            cookie: None,
            api_key: None,
            rss_url: None,
            proxy: None,
            rate_limit_per_minute: Some(12),
            cdp_url: None,
            downloader_id: None,
            enabled: true,
            maintenance_via: domain::MaintenanceVia::Http,
            browser_search: false,
            timezone: "UTC".into(),
        })
        .unwrap();
    let scopes = json!([{"site_id":id}]);
    let path = format!("/api/v1/plugins/{PLUGIN_ID}/state/reset");
    let (st, prep) = env
        .post_json(
            &format!("{path}/prepare"),
            "\"0\"",
            "scope-review-prep",
            json!({"security_scopes": scopes}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{prep}");
    assert_eq!(prep["data"]["kv_entries"], 0, "{prep}");
    assert_eq!(prep["data"]["blob_entries"], 0, "{prep}");
    let tok = env.reauth("plugin:state-reset").await;
    let (status, body) = env.post_json(&path, &format!("\"{rev}\""), "scope-review-exec", json!({
        "security_scopes": scopes, "consent_token":prep["data"]["consent_token"],"reauth_token":tok
    })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["state"], "succeeded", "{body}");
    assert_eq!(
        std::fs::read(&file).ok(),
        Some(b"unrelated private state".to_vec()),
        "file still exists={}",
        file.exists()
    );
}

#[tokio::test]
async fn review_f462_concurrent_stop_waits_for_socket_close() {
    let env = ready_for_review().await;
    let owner = env.state.plugins().process_supervisor().clone();
    let socket = compute_socket_path(env.state.store().data_dir(), PLUGIN_ID);
    assert!(socket.exists());
    let (first, second) = tokio::join!(biased;
        owner.stop_plugin(PLUGIN_ID),
        async {
            let result = owner.stop_plugin(PLUGIN_ID).await;
            let still_accepts_connections = std::os::unix::net::UnixStream::connect(&socket).is_ok();
            (result.is_ok(), still_accepts_connections)
        },
    );
    first.unwrap();
    assert!(!socket.exists());
    assert_ne!(
        second,
        (true, true),
        "a successful stop must wait until the previous process exits"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_f462_lease_loss_stops_ready_plugin() {
    let env = ready_for_review().await;
    let store = env.state.store();
    let sup = env.state.plugins().process_supervisor().clone();
    let handle = api::job_loop::spawn_job_loop_with(
        env.state.clone(),
        Duration::from_millis(100),
        api::job_loop::unix_now,
    );
    assert!(!handle.is_read_only());
    let socket = compute_socket_path(store.data_dir(), PLUGIN_ID);
    assert!(socket.exists());
    let now = api::job_loop::unix_now();
    assert_eq!(
        store
            .try_acquire_instance_lock("next", now + 120, 60)
            .unwrap(),
        None
    );
    tokio::time::timeout(Duration::from_secs(30), async {
        while !handle.is_read_only() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while socket.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let after = (
        sup.status(PLUGIN_ID).state,
        std::os::unix::net::UnixStream::connect(&socket).is_ok(),
    );
    sup.stop_all().await;
    handle.shutdown().await.unwrap();
    sup.stop_all().await;
    assert_eq!(after, (ProcessPluginState::Stopped, false));
}

#[tokio::test]
async fn site_reset_leaves_other_scopes_and_config_and_checks_consent() {
    let env = TestEnv::new().await;
    let (pkg, _, _) = build_process_fixture_package();
    let installed = env.install_fixture(&pkg).await;
    let rev = installed["revision"].as_i64().unwrap();
    let data_dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(&data_dir).unwrap();
    let private_file = data_dir.join("private.db");
    std::fs::write(&private_file, b"keep-private").unwrap();

    let mk_site = |name: &str| {
        let id = domain::SiteId::new();
        env.state
            .store()
            .insert_site(&domain::Site {
                id,
                name: name.into(),
                url: "https://example.invalid/".into(),
                profile_id: "demo".into(),
                cookie: None,
                api_key: None,
                rss_url: None,
                proxy: None,
                rate_limit_per_minute: Some(12),
                cdp_url: None,
                downloader_id: None,
                enabled: true,
                maintenance_via: domain::MaintenanceVia::Http,
                browser_search: false,
                timezone: "UTC".into(),
            })
            .unwrap();
        id
    };
    let site_a = mk_site("Site A");
    let site_b = mk_site("Site B");
    let obs_a = env.state.store().observe_site(site_a).unwrap().unwrap();
    let obs_b = env.state.store().observe_site(site_b).unwrap().unwrap();
    let scope_a = store::plugins::PluginSecurityScope::for_site(&obs_a);
    let scope_b = store::plugins::PluginSecurityScope::for_site(&obs_b);
    let key_a = format!(
        r#"{{"Site":{{"id":"{}","epoch":"{}"}}}}"#,
        site_a,
        obs_a.credential_epoch().storage_key()
    );
    let key_b = format!(
        r#"{{"Site":{{"id":"{}","epoch":"{}"}}}}"#,
        site_b,
        obs_b.credential_epoch().storage_key()
    );
    {
        let conn = rusqlite::Connection::open(env.state.store().data_dir().join("app.db")).unwrap();
        conn.execute(
            "INSERT INTO plugin_kv (plugin_id, security_scope, key, revision, value) VALUES (?1, ?2, 'k1', 1, ?3)",
            rusqlite::params![PLUGIN_ID, key_a, b"va".as_slice()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO plugin_kv (plugin_id, security_scope, key, revision, value) VALUES (?1, ?2, 'k1', 1, ?3)",
            rusqlite::params![PLUGIN_ID, key_b, b"vb".as_slice()],
        )
        .unwrap();
    }

    let path = format!("/api/v1/plugins/{PLUGIN_ID}/state/reset");
    // Scoped reset with remove_private_data=true must be rejected at prepare.
    let (bad_st, bad_body) = env
        .post_json(
            &format!("{path}/prepare"),
            "\"0\"",
            "scoped-bad-purge",
            json!({"security_scopes": [{"site_id": site_a}], "remove_private_data": true}),
        )
        .await;
    assert_eq!(bad_st, StatusCode::BAD_REQUEST, "{bad_body}");

    // Prepare without remove_private_data, then try executing with remove_private_data=true -> consent mismatch.
    let (prep_st, prep) = env
        .post_json(
            &format!("{path}/prepare"),
            "\"0\"",
            "full-prep-no-purge",
            json!({"security_scopes": [], "remove_private_data": false}),
        )
        .await;
    assert_eq!(prep_st, StatusCode::OK, "{prep}");
    let tok = env.reauth("plugin:state-reset").await;
    let (esc_st, esc_body) = env
        .post_json(
            &path,
            &format!("\"{rev}\""),
            "full-exec-escalate",
            json!({
                "security_scopes": [],
                "remove_private_data": true,
                "consent_token": prep["data"]["consent_token"],
                "reauth_token": tok,
            }),
        )
        .await;
    assert_eq!(esc_st, StatusCode::CONFLICT, "{esc_body}");
    assert!(private_file.exists());

    // Scoped reset for site A clears only A and preserves B and private dir.
    let (pa_st, pa) = env
        .post_json(
            &format!("{path}/prepare"),
            "\"0\"",
            "site-a-prep",
            json!({"security_scopes": [{"site_id": site_a}]}),
        )
        .await;
    assert_eq!(pa_st, StatusCode::OK, "{pa}");
    assert_eq!(pa["data"]["kv_entries"], 1, "{pa}");
    let tok2 = env.reauth("plugin:state-reset").await;
    let (ea_st, ea) = env
        .post_json(
            &path,
            &format!("\"{rev}\""),
            "site-a-exec",
            json!({
                "security_scopes": [{"site_id": site_a}],
                "consent_token": pa["data"]["consent_token"],
                "reauth_token": tok2,
            }),
        )
        .await;
    assert_eq!(ea_st, StatusCode::ACCEPTED, "{ea}");
    assert_eq!(std::fs::read(&private_file).unwrap(), b"keep-private");
    let after_a = env
        .state
        .store()
        .preview_plugin_state_reset(PLUGIN_ID, Some(&[scope_a]))
        .unwrap();
    let after_b = env
        .state
        .store()
        .preview_plugin_state_reset(PLUGIN_ID, Some(&[scope_b]))
        .unwrap();
    assert_eq!(after_a.kv_entries, 0);
    assert_eq!(after_b.kv_entries, 1);
}

#[tokio::test]
async fn cancelled_stop_waiter_does_not_strand_reaper() {
    let env = ready_for_review().await;
    let owner = env.state.plugins().process_supervisor().clone();
    let socket = compute_socket_path(env.state.store().data_dir(), PLUGIN_ID);
    assert!(socket.exists());

    let owner1 = owner.clone();
    let first = tokio::spawn(async move { owner1.stop_plugin(PLUGIN_ID).await });
    // Cancel the first waiter immediately; the detached reaper must still complete.
    first.abort();
    let _ = first.await;

    owner.stop_plugin(PLUGIN_ID).await.unwrap();
    assert!(!socket.exists());
    assert_eq!(owner.status(PLUGIN_ID).state, ProcessPluginState::Stopped);
}

#[tokio::test]
async fn review_df_uninstall_retry() {
    let env = TestEnv::new().await;
    let (pkg, _, _) = build_process_fixture_package();
    let installed = env.install_fixture(&pkg).await;
    let rev = installed["revision"].as_i64().unwrap();
    let dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
    std::fs::write(&dir, b"purge failure").unwrap();
    let url = format!("/api/v1/plugins/{PLUGIN_ID}/uninstall");
    let version = format!("\"{rev}\"");
    let request = json!({"remove_private_data":true});
    let send = || {
        env.send(
            Request::post(&url)
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .header("if-match", &version)
                .header("idempotency-key", "df-uninstall-repeat")
                .header("content-type", "application/json")
                .body(Body::from(request.to_string()))
                .unwrap(),
        )
    };
    let (first, err) = send().await;
    assert_eq!(first, StatusCode::CONFLICT, "{err}");
    assert_eq!(err["error"]["code"], "plugin.private_purge_failed", "{err}");
    let ops = env
        .state
        .store()
        .list_plugin_operations_admin(Some(PLUGIN_ID), None, None, Some(20))
        .unwrap();
    let uninstall = ops.items.iter().find(|op| op.kind == "uninstall").unwrap();
    let (status, replay) = send().await;
    assert!(dir.exists());
    assert_ne!(
        uninstall.state,
        store::plugins::PluginOperationState::Succeeded,
        "unexpected replay {status} {replay}"
    );
}

#[tokio::test]
async fn review_df_reset_busy_directory() {
    let env = TestEnv::new().await;
    let (pkg, _, _) = build_process_fixture_package();
    let installed = env.install_fixture(&pkg).await;
    let rev = installed["revision"].as_i64().unwrap();
    let dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(&dir).unwrap();
    let sentinel = dir.join("state.db");
    std::fs::write(&sentinel, b"owned").unwrap();
    let lock_path =
        api::plugins::process::plugin_lock_path(env.state.store().data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let owner = std::fs::File::create(&lock_path).unwrap();
    owner.try_lock().unwrap();
    let url = format!("/api/v1/plugins/{PLUGIN_ID}/state/reset");
    let mut request = json!({"security_scopes":[],"remove_private_data":true});
    let (st, prep) = env
        .post_json(
            &format!("{url}/prepare"),
            "\"0\"",
            "df-prepare",
            request.clone(),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{prep}");
    request["reauth_token"] = json!(env.reauth("plugin:state-reset").await);
    request["consent_token"] = prep["data"]["consent_token"].clone();
    let (status, body) = env
        .post_json(&url, &format!("\"{rev}\""), "df-reset", request)
        .await;
    let remains = sentinel.exists();
    drop(owner);
    assert!(remains, "deleted while locked {status} {body}");
}

#[tokio::test]
async fn two_supervisors_cannot_purge_active_directory() {
    let env_a = ready_for_review().await;
    let data_dir = env_a.state.store().data_dir().to_path_buf();
    let pdata = plugin_data_dir(&data_dir, PLUGIN_ID);
    std::fs::create_dir_all(&pdata).unwrap();
    let sentinel = pdata.join("state.db");
    std::fs::write(&sentinel, b"active-owner").unwrap();

    // A second supervisor sharing the same host_data_dir must not purge while env_a holds the lease.
    let env_b_state = env_a.state.clone();
    let sup_b = api::plugins::process::ProcessSupervisor::new();
    assert_eq!(sup_b.status(PLUGIN_ID).state, ProcessPluginState::Stopped);
    let err = tokio::task::spawn_blocking(move || {
        // Simulating a second host instance trying to purge after its own local supervisor reports Stopped.
        let _ = env_b_state;
        let lock_path = api::plugins::process::plugin_lock_path(&data_dir, PLUGIN_ID);
        let f = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path)
            .unwrap();
        f.try_lock()
            .expect_err("active plugin lease must remain locked")
    })
    .await
    .unwrap();
    assert!(matches!(err, std::fs::TryLockError::WouldBlock));
    assert_eq!(std::fs::read(&sentinel).unwrap(), b"active-owner");

    env_a.state.plugins().process_supervisor().stop_all().await;
    // After env_a stops, the stable lock file is acquirable again.
    let lock_path =
        api::plugins::process::plugin_lock_path(env_a.state.store().data_dir(), PLUGIN_ID);
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock_path)
        .unwrap();
    f.try_lock().expect("lease must be released after stop");
}

#[tokio::test]
async fn uninstall_recovers_after_each_purge_boundary() {
    let env = TestEnv::new().await;
    let (pkg, _, _) = build_process_fixture_package();
    let installed = env.install_fixture(&pkg).await;
    let rev = installed["revision"].as_i64().unwrap();
    let dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
    std::fs::write(&dir, b"obstacle").unwrap();

    let url = format!("/api/v1/plugins/{PLUGIN_ID}/uninstall");
    let (first, err) = env
        .send(
            Request::post(&url)
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .header("if-match", format!("\"{rev}\""))
                .header("idempotency-key", "uninstall-recover-1")
                .header("content-type", "application/json")
                .body(Body::from(json!({"remove_private_data": true}).to_string()))
                .unwrap(),
        )
        .await;
    assert_eq!(first, StatusCode::CONFLICT, "{err}");
    assert_eq!(err["error"]["code"], "plugin.private_purge_failed", "{err}");
    assert!(env.state.store().get_plugin(PLUGIN_ID).unwrap().is_some());

    // Replaying while obstacle remains must not report Succeeded/private_data_removed=true.
    let (replay_status, replay_body) = env
        .send(
            Request::post(&url)
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .header("if-match", format!("\"{rev}\""))
                .header("idempotency-key", "uninstall-recover-1")
                .header("content-type", "application/json")
                .body(Body::from(json!({"remove_private_data": true}).to_string()))
                .unwrap(),
        )
        .await;
    assert_ne!(
        replay_body["data"]["state"], "succeeded",
        "{replay_status} {replay_body}"
    );
    assert!(env.state.store().get_plugin(PLUGIN_ID).unwrap().is_some());

    // Replace obstacle with real private dir and run recovery.
    std::fs::remove_file(&dir).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("private.db"), b"to-delete").unwrap();
    api::plugins::recover_startup(&env.state).unwrap();
    assert!(!dir.exists(), "recovery must delete private dir");
    assert!(
        env.state.store().get_plugin(PLUGIN_ID).unwrap().is_none(),
        "recovery must remove plugin row after purge"
    );
    let ops = env
        .state
        .store()
        .list_plugin_operations_admin(Some(PLUGIN_ID), None, None, Some(20))
        .unwrap();
    let op = ops.items.iter().find(|o| o.kind == "uninstall").unwrap();
    assert_eq!(op.state, store::plugins::PluginOperationState::Succeeded);
    let admin = env
        .state
        .store()
        .get_plugin_operation_admin(op.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        admin
            .result_json
            .as_ref()
            .and_then(|v| v.get("private_data_removed")),
        Some(&json!(true))
    );
}

#[tokio::test]
async fn review_df_restart_digest() {
    let env = ready_for_review().await;
    let sup = env.state.plugins().process_supervisor().clone();
    let pid_before = sup.status(PLUGIN_ID).pid.expect("running pid");
    let plugin = env.state.store().get_plugin(PLUGIN_ID).unwrap().unwrap();
    let version = env
        .state
        .store()
        .get_plugin_version(PLUGIN_ID, &plugin.package_hash)
        .unwrap()
        .unwrap();
    let manifest: plugin_package::PluginManifest =
        serde_json::from_str(&version.manifest_json).unwrap();
    let platform = current_host_platform().unwrap();
    let rel_bin = &manifest.process.as_ref().unwrap().binaries[platform].path;
    let bin_path = env
        .state
        .store()
        .data_dir()
        .join(&version.artifact_path)
        .join(rel_bin);
    // Tamper the installed binary after startup.
    let mut bytes = std::fs::read(&bin_path).unwrap();
    bytes.push(0xAA);
    std::fs::write(&bin_path, &bytes).unwrap();

    // Ask the fixture to exit cleanly/abnormally so supervisor attempts restart.
    let socket = compute_socket_path(env.state.store().data_dir(), PLUGIN_ID);
    let _ = req_uds_post(&socket, "/debug/exit").await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let st = sup.status(PLUGIN_ID);
        if st.state == ProcessPluginState::Degraded {
            assert_eq!(st.pid, None);
            assert!(
                st.last_error
                    .as_deref()
                    .is_some_and(|e| e.contains("sha256 mismatch")),
                "unexpected error: {:?}",
                st.last_error
            );
            assert_ne!(st.pid, Some(pid_before));
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "supervisor did not stop on tampered binary restart: {st:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    sup.stop_all().await;
}

async fn req_uds_post(socket: &std::path::Path, path: &str) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut buf)).await;
    let resp = String::from_utf8_lossy(&buf);
    assert!(
        resp.starts_with("HTTP/1.1 202"),
        "expected 202 from {path}, got: {resp:?}"
    );
}

impl TestEnv {
    async fn upload_package(&self, pkg: &[u8]) -> String {
        let uid = Uuid::new_v4().to_string();
        let tok = self.reauth("plugin:upload").await;
        let bd = "----ProcTestBoundaryUp";
        let mut raw = Vec::new();
        for (name, fname, data) in [
            ("upload_id", None, uid.as_bytes()),
            ("file", Some("fixture.cmplugin"), pkg),
            ("reauth_token", None, tok.as_bytes()),
        ] {
            raw.extend_from_slice(format!("--{bd}\r\n").as_bytes());
            let hdr = match fname {
                Some(f) => format!(
                    "Content-Disposition: form-data; name=\"{name}\"; filename=\"{f}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
                ),
                None => format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n"),
            };
            raw.extend_from_slice(hdr.as_bytes());
            raw.extend_from_slice(data);
            raw.extend_from_slice(b"\r\n");
        }
        raw.extend_from_slice(format!("--{bd}--\r\n").as_bytes());
        let up_req = Request::builder()
            .method("POST")
            .uri("/api/v1/plugin-uploads")
            .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
            .header("if-match", "\"0\"")
            .header("idempotency-key", format!("up-{uid}"))
            .header(
                "content-type",
                format!("multipart/form-data; boundary={bd}"),
            )
            .body(Body::from(raw))
            .expect("upload req");
        let (su, bu) = self.send(up_req).await;
        assert_eq!(su, StatusCode::CREATED, "{bu:?}");
        uid
    }
}

#[tokio::test]
async fn upgrade_reset_keeps_op_unsettled_on_purge_failure_and_recovers() {
    let env = TestEnv::new().await;
    let (pkg_v1, _, _) = build_process_fixture_package_version("0.1.0");
    let (pkg_v2, _, _) = build_process_fixture_package_version("0.2.0");
    let installed = env.install_fixture(&pkg_v1).await;
    let rev = installed["revision"].as_i64().unwrap();
    let dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
    std::fs::write(&dir, b"obstacle").unwrap();

    let uid = env.upload_package(&pkg_v2).await;
    let (sp, bp) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
            &format!("\"{rev}\""),
            "upg-reset-prep",
            json!({
                "upload_id": uid,
                "version": "0.2.0",
                "state_policy": "reset",
                "target_config": { "use_schema_defaults": true },
            }),
        )
        .await;
    assert_eq!(sp, StatusCode::ACCEPTED, "{bp}");
    let prep = &bp["data"]["result"];
    let reauth = env.reauth("plugin:upgrade").await;
    let exec_body = json!({
        "preparation_id": prep["preparation_id"],
        "consent_token": prep["consent_token"],
        "grants": [],
        "state_policy": "reset",
        "target_config_digest": prep["target_config_digest"],
        "reauth_token": reauth,
    });
    let url = format!("/api/v1/plugins/{PLUGIN_ID}/upgrade");
    let send = || {
        env.send(
            Request::post(&url)
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .header("if-match", format!("\"{rev}\""))
                .header("idempotency-key", "upg-reset-idem-1")
                .header("content-type", "application/json")
                .body(Body::from(exec_body.to_string()))
                .unwrap(),
        )
    };
    let (first, err) = send().await;
    assert_eq!(first, StatusCode::CONFLICT, "{err}");
    assert_eq!(err["error"]["code"], "plugin.private_purge_failed", "{err}");

    let ops = env
        .state
        .store()
        .list_plugin_operations_admin(Some(PLUGIN_ID), None, None, Some(20))
        .unwrap();
    let upg = ops.items.iter().find(|o| o.kind == "upgrade").unwrap();
    assert_ne!(
        upg.state,
        store::plugins::PluginOperationState::Succeeded,
        "upgrade reset must not settle as Succeeded before private dir purge"
    );
    let plugin = env.state.store().get_plugin(PLUGIN_ID).unwrap().unwrap();
    assert!(
        plugin.active_operation_id.is_some(),
        "plugin must stay fenced by active_operation_id until purge completes"
    );

    let (replay_status, replay_body) = send().await;
    assert_ne!(
        replay_body["data"]["state"], "succeeded",
        "replay must not report succeeded before purge: {replay_status} {replay_body}"
    );

    std::fs::remove_file(&dir).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("private.db"), b"stale").unwrap();
    api::plugins::recover_startup(&env.state).unwrap();
    assert!(!dir.exists(), "recovery must delete private dir");
    let after = env.state.store().get_plugin(PLUGIN_ID).unwrap().unwrap();
    assert!(after.active_operation_id.is_none());
    let ops_after = env
        .state
        .store()
        .list_plugin_operations_admin(Some(PLUGIN_ID), None, None, Some(20))
        .unwrap();
    let upg_after = ops_after
        .items
        .iter()
        .find(|o| o.kind == "upgrade")
        .unwrap();
    assert_eq!(
        upg_after.state,
        store::plugins::PluginOperationState::Succeeded
    );
    assert_eq!(upg_after.phase, "switched");
    let after_ver = env
        .state
        .store()
        .get_plugin_version(PLUGIN_ID, &after.package_hash)
        .unwrap()
        .unwrap();
    assert_eq!(after_ver.version, "0.2.0");
}

#[tokio::test]
async fn upgrade_scoped_reset_does_not_wipe_process_private_dir() {
    let env = TestEnv::new().await;
    let site_id = domain::SiteId::new();
    env.state
        .store()
        .insert_site(&domain::Site {
            id: site_id,
            name: "Scope Site".into(),
            url: "https://scope.example.invalid".into(),
            profile_id: "custom".into(),
            cookie: None,
            api_key: None,
            rss_url: None,
            proxy: None,
            rate_limit_per_minute: None,
            cdp_url: None,
            downloader_id: None,
            enabled: true,
            maintenance_via: domain::MaintenanceVia::Http,
            browser_search: false,
            timezone: "UTC".into(),
        })
        .unwrap();
    let (pkg_v1, _, _) = build_process_fixture_package_version("0.1.0");
    let (pkg_v2, _, _) = build_process_fixture_package_version("0.2.0");
    let installed = env.install_fixture(&pkg_v1).await;
    let rev = installed["revision"].as_i64().unwrap();
    let dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(&dir).unwrap();
    let sentinel = dir.join("state.db");
    std::fs::write(&sentinel, b"keep-for-scoped-reset").unwrap();

    let uid = env.upload_package(&pkg_v2).await;
    let (sp, bp) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
            &format!("\"{rev}\""),
            "upg-scoped-prep",
            json!({
                "upload_id": uid,
                "version": "0.2.0",
                "state_policy": "reset",
                "reset_scopes": [{ "Site": site_id }],
                "target_config": { "use_schema_defaults": true },
            }),
        )
        .await;
    assert_eq!(sp, StatusCode::ACCEPTED, "{bp}");
    let prep = &bp["data"]["result"];
    let reauth = env.reauth("plugin:upgrade").await;
    let (se, be) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrade"),
            &format!("\"{rev}\""),
            "upg-scoped-exec",
            json!({
                "preparation_id": prep["preparation_id"],
                "consent_token": prep["consent_token"],
                "grants": [],
                "state_policy": "reset",
                "target_config_digest": prep["target_config_digest"],
                "reauth_token": reauth,
            }),
        )
        .await;
    assert_eq!(se, StatusCode::ACCEPTED, "{be}");
    assert_eq!(be["data"]["state"], "succeeded", "{be}");
    assert!(
        sentinel.exists(),
        "scoped reset must not wipe global process plugin data dir"
    );
}

#[tokio::test]
async fn review_976_cancel_purge() {
    let env = TestEnv::new().await;
    let (pkg_v1, _, _) = build_process_fixture_package_version("0.1.0");
    let (pkg_v2, _, _) = build_process_fixture_package_version("0.2.0");
    let installed = env.install_fixture(&pkg_v1).await;
    let rev = installed["revision"].as_i64().unwrap();
    let dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
    std::fs::write(&dir, b"obstacle").unwrap();

    let uid = env.upload_package(&pkg_v2).await;
    let (sp, bp) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
            &format!("\"{rev}\""),
            "upg-reset-prep",
            json!({
                "upload_id": uid,
                "version": "0.2.0",
                "state_policy": "reset",
                "target_config": { "use_schema_defaults": true },
            }),
        )
        .await;
    assert_eq!(sp, StatusCode::ACCEPTED, "{bp}");
    let prep = &bp["data"]["result"];
    let reauth = env.reauth("plugin:upgrade").await;
    let exec_body = json!({
        "preparation_id": prep["preparation_id"],
        "consent_token": prep["consent_token"],
        "grants": [],
        "state_policy": "reset",
        "target_config_digest": prep["target_config_digest"],
        "reauth_token": reauth,
    });
    let url = format!("/api/v1/plugins/{PLUGIN_ID}/upgrade");
    let send = || {
        env.send(
            Request::post(&url)
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .header("if-match", format!("\"{rev}\""))
                .header("idempotency-key", "upg-reset-idem-1")
                .header("content-type", "application/json")
                .body(Body::from(exec_body.to_string()))
                .unwrap(),
        )
    };
    let (first, err) = send().await;
    assert_eq!(first, StatusCode::CONFLICT, "{err}");
    assert_eq!(err["error"]["code"], "plugin.private_purge_failed", "{err}");

    let ops = env
        .state
        .store()
        .list_plugin_operations_admin(Some(PLUGIN_ID), None, None, Some(20))
        .unwrap();
    let upg = ops.items.iter().find(|o| o.kind == "upgrade").unwrap();
    assert_ne!(
        upg.state,
        store::plugins::PluginOperationState::Succeeded,
        "upgrade reset must not settle as Succeeded before private dir purge"
    );
    let plugin = env.state.store().get_plugin(PLUGIN_ID).unwrap().unwrap();
    assert!(
        plugin.active_operation_id.is_some(),
        "plugin must stay fenced by active_operation_id until purge completes"
    );

    let (replay_status, replay_body) = send().await;
    assert_ne!(
        replay_body["data"]["state"], "succeeded",
        "replay must not report succeeded before purge: {replay_status} {replay_body}"
    );

    std::fs::remove_file(&dir).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("private.db"), b"stale").unwrap();
    let op_path = format!("/api/v1/plugin-operations/{}", upg.operation_id);
    let (st, view) = env.get_json(&op_path).await;
    assert_eq!(st, StatusCode::OK, "{view}");
    let current_rev = view["data"]["revision"].as_i64().unwrap();
    let (cancel_st, cancel) = env
        .post_json(
            &format!("{op_path}/cancel"),
            &format!("\"{current_rev}\""),
            "cancel-after-switch",
            json!({"reason":"stop"}),
        )
        .await;
    assert_eq!(
        cancel_st,
        StatusCode::CONFLICT,
        "cancel must be blocked while switch purge is pending: {cancel}"
    );
    let (st_mid, view_mid) = env.get_json(&op_path).await;
    assert_eq!(st_mid, StatusCode::OK, "{view_mid}");
    assert_eq!(
        view_mid["data"]["result"]["private_data_removed"],
        json!(false),
        "GET before purge completion must not report private_data_removed=true: {view_mid}"
    );
    let (replay_st2, replay_mid) = send().await;
    assert_eq!(
        replay_mid["data"]["result"]["private_data_removed"],
        json!(false),
        "replay before purge completion must not report private_data_removed=true: {replay_st2} {replay_mid}"
    );
    api::plugins::recover_startup(&env.state).unwrap();
    let after = env.state.store().get_plugin(PLUGIN_ID).unwrap().unwrap();
    assert!(after.active_operation_id.is_none());
    let ops_after = env
        .state
        .store()
        .list_plugin_operations_admin(Some(PLUGIN_ID), None, None, Some(20))
        .unwrap();
    let upg_after = ops_after
        .items
        .iter()
        .find(|o| o.kind == "upgrade")
        .unwrap();
    assert_eq!(
        upg_after.state,
        store::plugins::PluginOperationState::Succeeded
    );
    let (st_final, view_final) = env.get_json(&op_path).await;
    assert_eq!(st_final, StatusCode::OK, "{view_final}");
    assert_eq!(
        view_final["data"]["result"]["private_data_removed"],
        json!(true),
        "GET after recovery purge must report private_data_removed=true: {view_final}"
    );
    assert!(
        !dir.exists(),
        "cancel={cancel_st}, recovered={:?} phase={}, private.db exists={}",
        upg_after.state,
        upg_after.phase,
        dir.join("private.db").exists()
    );
    let after_ver = env
        .state
        .store()
        .get_plugin_version(PLUGIN_ID, &after.package_hash)
        .unwrap()
        .unwrap();
    assert_eq!(after_ver.version, "0.2.0");
}

#[tokio::test]
async fn review_976_empty_reset() {
    let env = TestEnv::new().await;
    let (pkg_v1, _, _) = build_process_fixture_package_version("0.1.0");
    let (pkg_v2, _, _) = build_process_fixture_package_version("0.2.0");
    let installed = env.install_fixture(&pkg_v1).await;
    let rev = installed["revision"].as_i64().unwrap();
    let dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(&dir).unwrap();
    let sentinel = dir.join("state.db");
    std::fs::write(&sentinel, b"keep-for-scoped-reset").unwrap();

    {
        let db = rusqlite::Connection::open(env.state.store().data_dir().join("app.db")).unwrap();
        db.execute(
            "INSERT INTO plugin_kv (plugin_id, security_scope, key, revision, value) VALUES (?1, ?2, 'k1', 1, ?3)",
            rusqlite::params![PLUGIN_ID, r#""Global""#, b"v1".as_slice()],
        ).unwrap();
    }
    let uid = env.upload_package(&pkg_v2).await;
    let (sp, bp) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
            &format!("\"{rev}\""),
            "upg-scoped-prep",
            json!({
                "upload_id": uid,
                "version": "0.2.0",
                "state_policy": "reset",
                "reset_scopes": [],
                "target_config": { "use_schema_defaults": true },
            }),
        )
        .await;
    assert_eq!(
        sp,
        StatusCode::BAD_REQUEST,
        "empty reset_scopes must be rejected with 400: {bp}"
    );
    assert!(sentinel.exists());
    let after_plugin = env.state.store().get_plugin(PLUGIN_ID).unwrap().unwrap();
    assert_eq!(after_plugin.revision, rev);
    let left = env
        .state
        .store()
        .preview_plugin_state_reset(PLUGIN_ID, None)
        .unwrap();
    assert_eq!(left.kv_entries, 1);

    // Full reset preview must declare removes_private_data=true, scoped reset false.
    let (sp_full, bp_full) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
            &format!("\"{rev}\""),
            "upg-full-prep",
            json!({
                "upload_id": uid,
                "version": "0.2.0",
                "state_policy": "reset",
                "target_config": { "use_schema_defaults": true },
            }),
        )
        .await;
    assert_eq!(sp_full, StatusCode::ACCEPTED, "{bp_full}");
    assert_eq!(
        bp_full["data"]["result"]["state_diff"]["reset_preview"]["removes_private_data"],
        json!(true)
    );
    let (sp_scoped, bp_scoped) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
            &format!("\"{rev}\""),
            "upg-global-prep",
            json!({
                "upload_id": uid,
                "version": "0.2.0",
                "state_policy": "reset",
                "reset_scopes": ["global"],
                "target_config": { "use_schema_defaults": true },
            }),
        )
        .await;
    assert_eq!(sp_scoped, StatusCode::ACCEPTED, "{bp_scoped}");
    assert_eq!(
        bp_scoped["data"]["result"]["state_diff"]["reset_preview"]["removes_private_data"],
        json!(false)
    );
}

#[tokio::test]
async fn review_976_switch_purge_generation_mismatch_preserves_new_dir() {
    let env = TestEnv::new().await;
    let (pkg_v1, _, _) = build_process_fixture_package_version("0.1.0");
    let (pkg_v2, _, _) = build_process_fixture_package_version("0.2.0");
    let installed = env.install_fixture(&pkg_v1).await;
    let rev = installed["revision"].as_i64().unwrap();
    let dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
    std::fs::write(&dir, b"obstacle").unwrap();
    let uid = env.upload_package(&pkg_v2).await;
    let (sp, bp) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
            &format!("\"{rev}\""),
            "upg-gen-prep",
            json!({
                "upload_id": uid,
                "version": "0.2.0",
                "state_policy": "reset",
                "target_config": { "use_schema_defaults": true },
            }),
        )
        .await;
    assert_eq!(sp, StatusCode::ACCEPTED, "{bp}");
    let prep = &bp["data"]["result"];
    let reauth = env.reauth("plugin:upgrade").await;
    let (first, err) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrade"),
            &format!("\"{rev}\""),
            "upg-gen-exec",
            json!({
                "preparation_id": prep["preparation_id"],
                "consent_token": prep["consent_token"],
                "grants": [],
                "state_policy": "reset",
                "target_config_digest": prep["target_config_digest"],
                "reauth_token": reauth,
            }),
        )
        .await;
    assert_eq!(first, StatusCode::CONFLICT, "{err}");
    std::fs::remove_file(&dir).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("new-gen.db"), b"keep").unwrap();
    {
        let db = rusqlite::Connection::open(env.state.store().data_dir().join("app.db")).unwrap();
        db.execute(
            "UPDATE plugins SET generation = generation + 1 WHERE plugin_id = ?1",
            [PLUGIN_ID],
        )
        .unwrap();
    }
    api::plugins::recover_startup(&env.state).unwrap();
    assert!(
        dir.join("new-gen.db").exists(),
        "recovery must not delete private dir when plugin generation changed"
    );
    let ops = env
        .state
        .store()
        .list_plugin_operations_admin(Some(PLUGIN_ID), None, None, Some(20))
        .unwrap();
    let upg = ops.items.iter().find(|o| o.kind == "upgrade").unwrap();
    assert_eq!(upg.state, store::plugins::PluginOperationState::Failed);
}

#[tokio::test]
async fn review_5ea_cancel_reset() {
    let env = TestEnv::new().await;
    let (pkg, _, _) = build_process_fixture_package();
    let installed = env.install_fixture(&pkg).await;
    let rev = installed["revision"].as_i64().unwrap();
    let dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(&dir).unwrap();
    let sentinel = dir.join("state.db");
    std::fs::write(&sentinel, b"owned").unwrap();
    {
        let db = rusqlite::Connection::open(env.state.store().data_dir().join("app.db")).unwrap();
        db.execute(
            "INSERT INTO plugin_kv (plugin_id, security_scope, key, revision, value) VALUES (?1, ?2, 'k1', 1, ?3)",
            rusqlite::params![PLUGIN_ID, r#""Global""#, b"v1".as_slice()],
        ).unwrap();
    }
    assert_eq!(
        env.state
            .store()
            .preview_plugin_state_reset(PLUGIN_ID, None)
            .unwrap()
            .kv_entries,
        1
    );
    let lock_path =
        api::plugins::process::plugin_lock_path(env.state.store().data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let owner = std::fs::File::create(&lock_path).unwrap();
    owner.try_lock().unwrap();
    let url = format!("/api/v1/plugins/{PLUGIN_ID}/state/reset");
    let mut request = json!({"security_scopes":[],"remove_private_data":true});
    let (st, prep) = env
        .post_json(
            &format!("{url}/prepare"),
            "\"0\"",
            "df-prepare",
            request.clone(),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{prep}");
    request["reauth_token"] = json!(env.reauth("plugin:state-reset").await);
    request["consent_token"] = prep["data"]["consent_token"].clone();
    let (status, body) = env
        .post_json(&url, &format!("\"{rev}\""), "df-reset", request)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(sentinel.exists());
    assert_eq!(
        env.state
            .store()
            .preview_plugin_state_reset(PLUGIN_ID, None)
            .unwrap()
            .kv_entries,
        0
    );
    let store = env.state.store();
    let id = store
        .get_plugin(PLUGIN_ID)
        .unwrap()
        .unwrap()
        .active_operation_id
        .unwrap();
    let op_path = format!("/api/v1/plugin-operations/{id}");
    let (st, view) = env.get_json(&op_path).await;
    assert_eq!(st, StatusCode::OK, "{view}");
    let current_rev = view["data"]["revision"].as_i64().unwrap();
    let (cancel_st, cancel) = env
        .post_json(
            &format!("{op_path}/cancel"),
            &format!("\"{current_rev}\""),
            "cancel-after-reset",
            json!({"reason":"stop"}),
        )
        .await;
    drop(owner);
    api::plugins::recover_startup(&env.state).unwrap();
    let (_, after) = env.get_json(&op_path).await;
    assert_eq!(
        (
            cancel_st,
            sentinel.exists(),
            after["data"]["state"].as_str()
        ),
        (StatusCode::CONFLICT, false, Some("succeeded")),
        "cancel={cancel}, after={after}"
    );
}

#[tokio::test]
async fn review_5ea_registry_failure() {
    let mut env = TestEnv::new().await;
    let overlay_dir = env._dir.path().join("overlay");
    std::fs::create_dir_all(&overlay_dir).unwrap();
    std::fs::write(
        overlay_dir.join("overlay-startup.yaml"),
        "id: overlay-startup\nframework: nexusphp\nrender: false\nsearch:\n  path: /torrents.php\n  query_param: search\nlist:\n  item: tr.torrent\nfields:\n  title:\n    selector: a.name\n  enclosure:\n    selector: a.download\n    attr: href\n  detail:\n    selector: a.name\n    attr: href\n  size:\n    selector: td.size\n  seeders:\n    selector: td.seeders\n  leechers:\n    selector: td.leechers\n  snatched:\n    selector: td.snatched\n  upload_time:\n    selector: td.time\n  category:\n    selector: td.cat\n  free:\n    selector: img.free\n  hr:\n    selector: img.hr\n",
    )
    .unwrap();
    env.state = env.state.clone().with_indexer_overlay_dir(&overlay_dir);
    env.app = router(env.state.clone());
    let (pkg_v1, _, _) = build_process_fixture_package_version("0.1.0");
    let (pkg_v2, _, _) = build_process_fixture_package_version("0.2.0");
    let installed = env.install_fixture(&pkg_v1).await;
    let rev = installed["revision"].as_i64().unwrap();
    let dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let sentinel = dir.join("state.db");
    std::fs::write(&sentinel, b"old").unwrap();

    let uid = env.upload_package(&pkg_v2).await;
    let (sp, bp) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
            &format!("\"{rev}\""),
            "upg-reset-prep",
            json!({
                "upload_id": uid,
                "version": "0.2.0",
                "state_policy": "reset",
                "target_config": { "use_schema_defaults": true },
            }),
        )
        .await;
    assert_eq!(sp, StatusCode::ACCEPTED, "{bp}");
    let prep = &bp["data"]["result"];
    let reauth = env.reauth("plugin:upgrade").await;
    let exec_body = json!({
        "preparation_id": prep["preparation_id"],
        "consent_token": prep["consent_token"],
        "grants": [],
        "state_policy": "reset",
        "target_config_digest": prep["target_config_digest"],
        "reauth_token": reauth,
    });
    let url = format!("/api/v1/plugins/{PLUGIN_ID}/upgrade");
    let send = || {
        env.send(
            Request::post(&url)
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .header("if-match", format!("\"{rev}\""))
                .header("idempotency-key", "upg-reset-idem-1")
                .header("content-type", "application/json")
                .body(Body::from(exec_body.to_string()))
                .unwrap(),
        )
    };
    let extra = overlay_dir.join("duplicate.yaml");
    std::fs::copy(overlay_dir.join("overlay-startup.yaml"), &extra).unwrap();
    let (first, err) = send().await;
    let store = env.state.store();
    let before = store.get_plugin(PLUGIN_ID).unwrap().unwrap();
    let ops = store
        .list_plugin_operations_admin(Some(PLUGIN_ID), None, None, Some(20))
        .unwrap();
    let op = ops.items.iter().find(|o| o.kind == "upgrade").unwrap();
    let ver = store
        .get_plugin_version(PLUGIN_ID, &before.package_hash)
        .unwrap()
        .unwrap();
    eprintln!(
        "http={first}, api_code={}, version={}, state={:?}, phase={}, active={:?}",
        err["error"]["code"], ver.version, op.state, op.phase, before.active_operation_id
    );
    std::fs::remove_file(extra).unwrap();
    api::plugins::recover_startup(&env.state).unwrap();
    let plugin = store.get_plugin(PLUGIN_ID).unwrap().unwrap();
    let version = store
        .get_plugin_version(PLUGIN_ID, &plugin.package_hash)
        .unwrap()
        .unwrap();
    if version.version == "0.2.0" {
        assert!(
            !sentinel.exists(),
            "package switched but old private data survived recovery"
        );
    } else {
        assert_eq!(version.version, "0.1.0");
        assert!(sentinel.exists());
    }
}

#[tokio::test]
async fn review_5ea_reset_recovery_controls() {
    // 1. State-reset recovery when dir_purged=true (already deleted before completion tx) completes idempotently.
    let env = TestEnv::new().await;
    let (pkg, _, _) = build_process_fixture_package();
    let installed = env.install_fixture(&pkg).await;
    let rev = installed["revision"].as_i64().unwrap();
    let dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("state.db"), b"owned").unwrap();
    let lock_path =
        api::plugins::process::plugin_lock_path(env.state.store().data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let owner = std::fs::File::create(&lock_path).unwrap();
    owner.try_lock().unwrap();
    let url = format!("/api/v1/plugins/{PLUGIN_ID}/state/reset");
    let mut request = json!({"security_scopes":[],"remove_private_data":true});
    let (st, prep) = env
        .post_json(
            &format!("{url}/prepare"),
            "\"0\"",
            "ctrl-prep-1",
            request.clone(),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{prep}");
    request["reauth_token"] = json!(env.reauth("plugin:state-reset").await);
    request["consent_token"] = prep["data"]["consent_token"].clone();
    let (status, body) = env
        .post_json(&url, &format!("\"{rev}\""), "ctrl-reset-1", request)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let op_id = env
        .state
        .store()
        .get_plugin(PLUGIN_ID)
        .unwrap()
        .unwrap()
        .active_operation_id
        .unwrap();
    drop(owner);
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("post-purge.db"), b"keep-if-purged").unwrap();
    {
        let db = rusqlite::Connection::open(env.state.store().data_dir().join("app.db")).unwrap();
        db.execute(
            "UPDATE plugin_pending_private_purges SET dir_purged = 1 WHERE operation_id = ?1",
            [op_id.to_string()],
        )
        .unwrap();
    }
    api::plugins::recover_startup(&env.state).unwrap();
    let (_, after) = env
        .get_json(&format!("/api/v1/plugin-operations/{op_id}"))
        .await;
    assert_eq!(
        after["data"]["state"].as_str(),
        Some("succeeded"),
        "{after}"
    );
    assert!(
        dir.join("post-purge.db").exists(),
        "idempotent recovery with dir_purged=1 must not re-wipe directory"
    );

    // 2. Generation mismatch during state-reset recovery aborts and preserves new dir.
    let env2 = TestEnv::new().await;
    let installed2 = env2.install_fixture(&pkg).await;
    let rev2 = installed2["revision"].as_i64().unwrap();
    let dir2 = plugin_data_dir(env2.state.store().data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(&dir2).unwrap();
    std::fs::write(dir2.join("new-gen.db"), b"preserve").unwrap();
    let lock_path2 =
        api::plugins::process::plugin_lock_path(env2.state.store().data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(lock_path2.parent().unwrap()).unwrap();
    let owner2 = std::fs::File::create(&lock_path2).unwrap();
    owner2.try_lock().unwrap();
    let mut req2 = json!({"security_scopes":[],"remove_private_data":true});
    let (st2, prep2) = env2
        .post_json(
            &format!("{url}/prepare"),
            "\"0\"",
            "ctrl-prep-2",
            req2.clone(),
        )
        .await;
    assert_eq!(st2, StatusCode::OK, "{prep2}");
    req2["reauth_token"] = json!(env2.reauth("plugin:state-reset").await);
    req2["consent_token"] = prep2["data"]["consent_token"].clone();
    let (status2, body2) = env2
        .post_json(&url, &format!("\"{rev2}\""), "ctrl-reset-2", req2)
        .await;
    assert_eq!(status2, StatusCode::CONFLICT, "{body2}");
    let op_id2 = env2
        .state
        .store()
        .get_plugin(PLUGIN_ID)
        .unwrap()
        .unwrap()
        .active_operation_id
        .unwrap();
    {
        let db = rusqlite::Connection::open(env2.state.store().data_dir().join("app.db")).unwrap();
        db.execute(
            "UPDATE plugins SET generation = generation + 1 WHERE plugin_id = ?1",
            [PLUGIN_ID],
        )
        .unwrap();
    }
    drop(owner2);
    api::plugins::recover_startup(&env2.state).unwrap();
    let (_, after2) = env2
        .get_json(&format!("/api/v1/plugin-operations/{op_id2}"))
        .await;
    assert_eq!(after2["data"]["state"].as_str(), Some("failed"), "{after2}");
    assert_eq!(
        after2["data"]["phase"].as_str(),
        Some("recovery-aborted"),
        "{after2}"
    );
    assert!(
        dir2.join("new-gen.db").exists(),
        "generation mismatch must preserve private dir"
    );
}

#[tokio::test]
async fn review_5ea_registry_failure_controls() {
    let mut env = TestEnv::new().await;
    let overlay_dir = env._dir.path().join("overlay");
    std::fs::create_dir_all(&overlay_dir).unwrap();
    let base_yaml = overlay_dir.join("overlay-startup.yaml");
    std::fs::write(
        &base_yaml,
        "id: overlay-startup\nframework: nexusphp\nrender: false\nsearch:\n  path: /torrents.php\n  query_param: search\nlist:\n  item: tr.torrent\nfields:\n  title:\n    selector: a.name\n  enclosure:\n    selector: a.download\n    attr: href\n  detail:\n    selector: a.name\n    attr: href\n  size:\n    selector: td.size\n  seeders:\n    selector: td.seeders\n  leechers:\n    selector: td.leechers\n  snatched:\n    selector: td.snatched\n  upload_time:\n    selector: td.time\n  category:\n    selector: td.cat\n  free:\n    selector: img.free\n  hr:\n    selector: img.hr\n",
    )
    .unwrap();
    env.state = env.state.clone().with_indexer_overlay_dir(&overlay_dir);
    env.app = router(env.state.clone());
    let (pkg_v1, _, _) = build_process_fixture_package_version("0.1.0");
    let (pkg_v2, _, _) = build_process_fixture_package_version("0.2.0");
    let installed = env.install_fixture(&pkg_v1).await;
    let rev = installed["revision"].as_i64().unwrap();
    let dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(&dir).unwrap();
    let old_sentinel = dir.join("old.db");
    std::fs::write(&old_sentinel, b"old").unwrap();

    let uid = env.upload_package(&pkg_v2).await;
    let (sp, bp) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
            &format!("\"{rev}\""),
            "upg-twice-prep",
            json!({
                "upload_id": uid,
                "version": "0.2.0",
                "state_policy": "reset",
                "target_config": { "use_schema_defaults": true },
            }),
        )
        .await;
    assert_eq!(sp, StatusCode::ACCEPTED, "{bp}");
    let prep = &bp["data"]["result"];
    let reauth = env.reauth("plugin:upgrade").await;
    let extra = overlay_dir.join("duplicate.yaml");
    std::fs::copy(&base_yaml, &extra).unwrap();
    let (first, _) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrade"),
            &format!("\"{rev}\""),
            "upg-twice-exec",
            json!({
                "preparation_id": prep["preparation_id"],
                "consent_token": prep["consent_token"],
                "grants": [],
                "state_policy": "reset",
                "target_config_digest": prep["target_config_digest"],
                "reauth_token": reauth,
            }),
        )
        .await;
    assert_eq!(first, StatusCode::CONFLICT);
    let plugin = env.state.store().get_plugin(PLUGIN_ID).unwrap().unwrap();
    let version = env
        .state
        .store()
        .get_plugin_version(PLUGIN_ID, &plugin.package_hash)
        .unwrap()
        .unwrap();
    if version.version == "0.2.0" {
        assert!(
            !old_sentinel.exists(),
            "old dir should be purged before registry sync"
        );
        let new_sentinel = dir.join("new-after-purge.db");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&new_sentinel, b"keep-me").unwrap();
        // Fail recovery twice while duplicate YAML remains.
        assert!(api::plugins::recover_startup(&env.state).is_err());
        assert!(api::plugins::recover_startup(&env.state).is_err());
        let mid = env.state.store().get_plugin(PLUGIN_ID).unwrap().unwrap();
        assert!(
            mid.active_operation_id.is_some(),
            "must remain unsettled while registry sync fails"
        );
        assert!(
            new_sentinel.exists(),
            "must not re-wipe dir once dir_purged=1"
        );
        std::fs::remove_file(&extra).unwrap();
        api::plugins::recover_startup(&env.state).unwrap();
        let done = env.state.store().get_plugin(PLUGIN_ID).unwrap().unwrap();
        assert!(done.active_operation_id.is_none());
        assert!(new_sentinel.exists());
    } else {
        assert_eq!(version.version, "0.1.0");
        assert!(old_sentinel.exists());
    }

    // Control: preserve upgrade keeps private directory intact.
    let (pkg_v3, _, _) = build_process_fixture_package_version("0.3.0");
    let cur = env.state.store().get_plugin(PLUGIN_ID).unwrap().unwrap();
    let preserve_sentinel = dir.join("preserve.db");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(&preserve_sentinel, b"keep-preserve").unwrap();
    let uid3 = env.upload_package(&pkg_v3).await;
    let (sp3, bp3) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
            &format!("\"{}\"", cur.revision),
            "upg-pres-prep",
            json!({
                "upload_id": uid3,
                "version": "0.3.0",
                "state_policy": "preserve",
                "target_config": { "use_schema_defaults": true },
            }),
        )
        .await;
    assert_eq!(sp3, StatusCode::ACCEPTED, "{bp3}");
    let prep3 = &bp3["data"]["result"];
    let reauth3 = env.reauth("plugin:upgrade").await;
    let (se3, be3) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrade"),
            &format!("\"{}\"", cur.revision),
            "upg-pres-exec",
            json!({
                "preparation_id": prep3["preparation_id"],
                "consent_token": prep3["consent_token"],
                "grants": [],
                "state_policy": "preserve",
                "target_config_digest": prep3["target_config_digest"],
                "reauth_token": reauth3,
            }),
        )
        .await;
    assert_eq!(se3, StatusCode::ACCEPTED, "{be3}");
    assert!(
        preserve_sentinel.exists(),
        "preserve upgrade must keep private dir"
    );
}

#[tokio::test]
async fn review_fcd_uninstall_after_purge() {
    let env = TestEnv::new().await;
    let (pkg, _, _) = build_process_fixture_package();
    let installed = env.install_fixture(&pkg).await;
    let rev = installed["revision"].as_i64().unwrap();
    let dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let sentinel = dir.join("private.db");
    std::fs::write(&sentinel, b"old").unwrap();
    let store = env.state.store();
    let db = rusqlite::Connection::open(store.data_dir().join("app.db")).unwrap();
    db.execute_batch("CREATE TRIGGER fail_uninstall BEFORE DELETE ON plugins BEGIN SELECT RAISE(ABORT,'temporary failure'); END;").unwrap();

    let url = format!("/api/v1/plugins/{PLUGIN_ID}/uninstall");
    let (first, err) = env
        .send(
            Request::post(&url)
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .header("if-match", format!("\"{rev}\""))
                .header("idempotency-key", "uninstall-recover-1")
                .header("content-type", "application/json")
                .body(Body::from(json!({"remove_private_data": true}).to_string()))
                .unwrap(),
        )
        .await;
    assert!(!first.is_success(), "{err}");
    assert!(!sentinel.exists());
    assert!(store.get_plugin(PLUGIN_ID).unwrap().is_some());
    db.execute_batch("DROP TRIGGER fail_uninstall").unwrap();
    api::plugins::recover_startup(&env.state).unwrap();
    let ops = store
        .list_plugin_operations_admin(Some(PLUGIN_ID), None, None, Some(20))
        .unwrap();
    let op = ops.items.iter().find(|op| op.kind == "uninstall").unwrap();
    assert_eq!(
        (store.get_plugin(PLUGIN_ID).unwrap().is_none(), op.state),
        (true, store::plugins::PluginOperationState::Succeeded),
        "initial={first}, phase={}",
        op.phase
    );
}
#[tokio::test]
async fn review_fcd_same_hash_reset() {
    use store::plugins::{
        AcceptStagedPluginOperation, CanonicalPluginRequest, PluginCommandCause,
        PluginOperationState, PluginSubject, StagedPluginIntent, StagedPluginOpKind,
    };
    let env = TestEnv::new().await;
    let (pkg, _, _) = build_process_fixture_package_version("0.1.0");
    env.install_fixture(&pkg).await;
    let store = env.state.store();
    let cur = store.get_plugin(PLUGIN_ID).unwrap().unwrap();
    let dir = plugin_data_dir(store.data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(&dir).unwrap();
    let sentinel = dir.join("private.db");
    std::fs::write(&sentinel, b"old").unwrap();
    let uid = env.upload_package(&pkg).await;
    let (status,body)=env.post_json(&format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
    &format!("\"{}\"",cur.revision),"same-prepare",json!({
        "upload_id":uid,"version":"0.1.0","state_policy":"reset","target_config":{"use_schema_defaults":true}
    })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let result = &body["data"]["result"];
    assert_eq!(result["package_hash"], cur.package_hash);
    let acc = store
        .begin_staged_plugin_operation(&AcceptStagedPluginOperation {
            subject: PluginSubject::User(domain::UserId::default()),
            idempotency_key: "same-claim".into(),
            request: CanonicalPluginRequest {
                method: "POST".into(),
                path: format!("/plugins/{PLUGIN_ID}/upgrade"),
                body_digest: [8; 32],
            },
            op_kind: StagedPluginOpKind::Upgrade,
            expected_revision: cur.revision,
            intent: StagedPluginIntent {
                target_plugin_id: PLUGIN_ID.into(),
                package_hash: Some(cur.package_hash.clone()),
                version: Some("0.1.0".into()),
                artifact_path: Some(format!("plugins/uploads/{uid}/package.cmplugin")),
                state_policy: Some("reset".into()),
                target_config_digest: Some(result["target_config_digest"].as_str().unwrap().into()),
                grants: vec![],
            },
            cause: PluginCommandCause::root("same-claim".to_owned()),
        })
        .unwrap();
    let id = acc.operation.operation_id;
    store
        .claim_staged_plugin_operation(id, acc.operation.revision, 0, 1_700_000_000)
        .unwrap();
    api::plugins::recover_startup(&env.state).unwrap();
    let after = store.get_plugin(PLUGIN_ID).unwrap().unwrap();
    let op = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert!(
        !(op.state == PluginOperationState::Succeeded
            && sentinel.exists()
            && after.generation == cur.generation),
        "state={:?}, phase={}, generation={}, unchanged private file",
        op.state,
        op.phase,
        after.generation
    );
}

#[tokio::test]
async fn review_fcd_uninstall_after_purge_controls() {
    use store::plugins::{
        AcceptStagedPluginOperation, CanonicalPluginRequest, PluginCommandCause,
        PluginOperationState, PluginSubject, StagedPluginIntent, StagedPluginOpKind,
    };

    // 1a. Cancel requested before pending purge registration keeps private dir and plugin intact.
    let env = TestEnv::new().await;
    let (pkg, _, _) = build_process_fixture_package();
    env.install_fixture(&pkg).await;
    let store = env.state.store();
    let cur = store.get_plugin(PLUGIN_ID).unwrap().unwrap();
    let dir = plugin_data_dir(store.data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(&dir).unwrap();
    let sentinel = dir.join("keep.db");
    std::fs::write(&sentinel, b"keep").unwrap();
    let acc = store
        .begin_staged_plugin_operation(&AcceptStagedPluginOperation {
            subject: PluginSubject::User(domain::UserId::default()),
            idempotency_key: "uninst-pre-reg-cancel".into(),
            request: CanonicalPluginRequest {
                method: "POST".into(),
                path: format!("/plugins/{PLUGIN_ID}/uninstall"),
                body_digest: [1; 32],
            },
            op_kind: StagedPluginOpKind::Uninstall,
            expected_revision: cur.revision,
            intent: StagedPluginIntent {
                target_plugin_id: PLUGIN_ID.into(),
                package_hash: None,
                version: None,
                artifact_path: None,
                state_policy: Some("remove".into()),
                target_config_digest: None,
                grants: vec![],
            },
            cause: PluginCommandCause::root("uninst-pre-reg-cancel"),
        })
        .unwrap();
    let op_id = acc.operation.operation_id;
    let _claim = store
        .claim_staged_plugin_operation(op_id, acc.operation.revision, 0, 1_700_000_000)
        .unwrap();
    let db_c = rusqlite::Connection::open(store.data_dir().join("app.db")).unwrap();
    db_c.execute(
        "UPDATE plugin_operations SET state='unknown', phase='cancel-requested' WHERE operation_id=?1",
        [op_id.to_string()],
    )
    .unwrap();
    drop(db_c);
    api::plugins::recover_startup(&env.state).unwrap();
    assert!(sentinel.exists(), "cancel before purge must keep dir");
    assert!(store.get_plugin(PLUGIN_ID).unwrap().is_some());
    assert!(store.get_pending_private_purge(op_id).unwrap().is_none());

    // 1b. Un-cancelled crash before pending purge registration registers purge on recovery,
    //     removes private dir + plugin once, and double recovery is idempotent.
    let env_pre = TestEnv::new().await;
    env_pre.install_fixture(&pkg).await;
    let store_pre = env_pre.state.store();
    let cur_pre = store_pre.get_plugin(PLUGIN_ID).unwrap().unwrap();
    let dir_pre = plugin_data_dir(store_pre.data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(&dir_pre).unwrap();
    let sentinel_pre = dir_pre.join("gone.db");
    std::fs::write(&sentinel_pre, b"old").unwrap();
    let acc_pre = store_pre
        .begin_staged_plugin_operation(&AcceptStagedPluginOperation {
            subject: PluginSubject::User(domain::UserId::default()),
            idempotency_key: "uninst-pre-reg-crash".into(),
            request: CanonicalPluginRequest {
                method: "POST".into(),
                path: format!("/plugins/{PLUGIN_ID}/uninstall"),
                body_digest: [3; 32],
            },
            op_kind: StagedPluginOpKind::Uninstall,
            expected_revision: cur_pre.revision,
            intent: StagedPluginIntent {
                target_plugin_id: PLUGIN_ID.into(),
                package_hash: None,
                version: None,
                artifact_path: None,
                state_policy: Some("remove".into()),
                target_config_digest: None,
                grants: vec![],
            },
            cause: PluginCommandCause::root("uninst-pre-reg-crash"),
        })
        .unwrap();
    let op_pre = acc_pre.operation.operation_id;
    let _claim_pre = store_pre
        .claim_staged_plugin_operation(op_pre, acc_pre.operation.revision, 0, 1_700_000_000)
        .unwrap();
    api::plugins::recover_startup(&env_pre.state).unwrap();
    api::plugins::recover_startup(&env_pre.state).unwrap();
    assert!(!sentinel_pre.exists(), "crash before reg must purge dir");
    assert!(store_pre.get_plugin(PLUGIN_ID).unwrap().is_none());
    assert_eq!(
        store_pre
            .get_plugin_operation_admin(op_pre)
            .unwrap()
            .unwrap()
            .operation
            .state,
        PluginOperationState::Succeeded
    );
    assert!(
        store_pre
            .get_pending_private_purge(op_pre)
            .unwrap()
            .is_none()
    );

    // 2. Cancel after pending private purge is registered returns Conflict.
    //    Also test generation mismatch preserves new dir.
    let env = TestEnv::new().await;
    env.install_fixture(&pkg).await;
    let store = env.state.store();
    let dir = plugin_data_dir(store.data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(&dir).unwrap();
    let sentinel = dir.join("keep.db");
    std::fs::write(&sentinel, b"keep").unwrap();
    let cur2 = store.get_plugin(PLUGIN_ID).unwrap().unwrap();
    let acc2 = store
        .begin_staged_plugin_operation(&AcceptStagedPluginOperation {
            subject: PluginSubject::User(domain::UserId::default()),
            idempotency_key: "uninst-cancel-blocked".into(),
            request: CanonicalPluginRequest {
                method: "POST".into(),
                path: format!("/plugins/{PLUGIN_ID}/uninstall"),
                body_digest: [2; 32],
            },
            op_kind: StagedPluginOpKind::Uninstall,
            expected_revision: cur2.revision,
            intent: StagedPluginIntent {
                target_plugin_id: PLUGIN_ID.into(),
                package_hash: None,
                version: None,
                artifact_path: None,
                state_policy: Some("remove".into()),
                target_config_digest: None,
                grants: vec![],
            },
            cause: PluginCommandCause::root("uninst-cancel-blocked"),
        })
        .unwrap();
    let op2 = acc2.operation.operation_id;
    let _claim2 = store
        .claim_staged_plugin_operation(op2, acc2.operation.revision, 0, 1_700_000_001)
        .unwrap();
    let app_db = rusqlite::Connection::open(store.data_dir().join("app.db")).unwrap();
    app_db
        .execute(
            "INSERT INTO plugin_pending_private_purges
               (operation_id, plugin_id, op_kind, generation, package_hash, dir_purged, needs_registry_sync)
             VALUES (?1, ?2, 'uninstall', ?3, ?4, 0, 1)",
            rusqlite::params![
                op2.to_string(),
                PLUGIN_ID,
                cur2.generation + 99,
                cur2.package_hash,
            ],
        )
        .unwrap();
    drop(app_db);
    let op2_rev = store
        .get_plugin_operation_admin(op2)
        .unwrap()
        .unwrap()
        .operation
        .revision;
    assert!(
        store
            .cancel_plugin_operation_admin(op2, op2_rev, 1_700_000_003)
            .is_err()
    );
    api::plugins::recover_startup(&env.state).unwrap();
    assert!(sentinel.exists(), "generation mismatch must preserve dir");
    assert!(store.get_plugin(PLUGIN_ID).unwrap().is_some());
    assert!(store.get_pending_private_purge(op2).unwrap().is_none());

    // 3. remove_private_data = false keeps private dir; double recover_startup is idempotent.
    let cur3 = store.get_plugin(PLUGIN_ID).unwrap().unwrap();
    let (st3, body3) = env
        .send(
            Request::post(format!("/api/v1/plugins/{PLUGIN_ID}/uninstall"))
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .header("if-match", format!("\"{}\"", cur3.revision))
                .header("idempotency-key", "uninst-keep-data")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"remove_private_data": false}).to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert!(st3.is_success(), "{body3}");
    assert!(sentinel.exists(), "remove_private_data=false must keep dir");
    assert!(store.get_plugin(PLUGIN_ID).unwrap().is_none());
    api::plugins::recover_startup(&env.state).unwrap();
    api::plugins::recover_startup(&env.state).unwrap();
}

#[tokio::test]
async fn review_fcd_same_hash_reset_controls() {
    use store::plugins::{
        AcceptStagedPluginOperation, CanonicalPluginRequest, PluginCommandCause,
        PluginOperationState, PluginSubject, StagedPluginIntent, StagedPluginOpKind,
    };

    // 1. Committed same-hash reset interrupted before purge completes purge once;
    //    double recovery does not bump generation again or delete a recreated file.
    let env = TestEnv::new().await;
    let (pkg, _, _) = build_process_fixture_package_version("0.1.0");
    env.install_fixture(&pkg).await;
    let store = env.state.store();
    let cur = store.get_plugin(PLUGIN_ID).unwrap().unwrap();
    let dir = plugin_data_dir(store.data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(&dir).unwrap();
    let sentinel = dir.join("private.db");
    std::fs::write(&sentinel, b"old").unwrap();
    let uid = env.upload_package(&pkg).await;
    let acc = store
        .begin_staged_plugin_operation(&AcceptStagedPluginOperation {
            subject: PluginSubject::User(domain::UserId::default()),
            idempotency_key: "reset-committed-purge".into(),
            request: CanonicalPluginRequest {
                method: "POST".into(),
                path: format!("/plugins/{PLUGIN_ID}/upgrade"),
                body_digest: [9; 32],
            },
            op_kind: StagedPluginOpKind::Upgrade,
            expected_revision: cur.revision,
            intent: StagedPluginIntent {
                target_plugin_id: PLUGIN_ID.into(),
                package_hash: Some(cur.package_hash.clone()),
                version: Some("0.1.0".into()),
                artifact_path: Some(format!("plugins/uploads/{uid}/package.cmplugin")),
                state_policy: Some("reset".into()),
                target_config_digest: None,
                grants: vec![],
            },
            cause: PluginCommandCause::root("reset-committed-purge"),
        })
        .unwrap();
    let op_id = acc.operation.operation_id;
    store
        .claim_staged_plugin_operation(op_id, acc.operation.revision, 0, 1_700_000_000)
        .unwrap();
    let app_db = rusqlite::Connection::open(store.data_dir().join("app.db")).unwrap();
    app_db
        .execute(
            "INSERT INTO plugin_pending_private_purges
               (operation_id, plugin_id, op_kind, generation, package_hash, dir_purged, needs_registry_sync)
             VALUES (?1, ?2, 'upgrade', ?3, ?4, 0, 0)",
            rusqlite::params![op_id.to_string(), PLUGIN_ID, cur.generation, cur.package_hash],
        )
        .unwrap();
    drop(app_db);
    let op_after = store.get_plugin(PLUGIN_ID).unwrap().unwrap();
    assert_eq!(op_after.active_operation_id, Some(op_id));
    api::plugins::recover_startup(&env.state).unwrap();
    assert!(
        !sentinel.exists(),
        "committed reset recovery must purge dir"
    );
    assert_eq!(
        store
            .get_plugin_operation_admin(op_id)
            .unwrap()
            .unwrap()
            .operation
            .state,
        PluginOperationState::Succeeded
    );
    let gen_after = store.get_plugin(PLUGIN_ID).unwrap().unwrap().generation;
    std::fs::create_dir_all(&dir).unwrap();
    let recreated = dir.join("private.db");
    std::fs::write(&recreated, b"new").unwrap();
    api::plugins::recover_startup(&env.state).unwrap();
    assert!(recreated.exists(), "second recovery must not wipe new dir");
    assert_eq!(
        store.get_plugin(PLUGIN_ID).unwrap().unwrap().generation,
        gen_after
    );
}

#[tokio::test]
async fn review_70_preserve_revocation() {
    check_same_package_preserve("recover").await;
}

#[tokio::test]
async fn review_70_preserve_cancel() {
    check_same_package_preserve("cancel").await;
}

#[tokio::test]
async fn review_70_preserve_normal() {
    check_same_package_preserve("normal").await;
}

async fn check_same_package_preserve(path: &str) {
    use store::plugins::{
        AcceptStagedPluginOperation, CanonicalPluginRequest, PluginCommandCause,
        PluginOperationState, PluginSubject, StagedPluginIntent, StagedPluginOpKind,
    };
    let env = TestEnv::new().await;
    let (pkg, _, _) = build_process_fixture_package_version("0.1.0");
    env.install_fixture(&pkg).await;
    let store = env.state.store();
    let initial = store.get_plugin(PLUGIN_ID).unwrap().unwrap();
    let upload = env.upload_package(&pkg).await;
    let (st, prepared) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
            &format!("\"{}\"", initial.revision),
            "baseline-prepare",
            json!({"upload_id":upload, "version":"0.1.0", "state_policy":"preserve",
            "target_config":{"use_schema_defaults":true}}),
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{prepared}");
    let prep = &prepared["data"]["result"];
    let auth = env.reauth("plugin:upgrade").await;
    let (st, response) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrade"),
            &format!("\"{}\"", initial.revision),
            "baseline-grant",
            json!({"preparation_id":prep["preparation_id"], "consent_token":prep["consent_token"],
            "state_policy":"preserve", "reauth_token":auth,
            "grants":[{"capability":"library:read", "scope":"Global", "sensitive":false}],
            "target_config_digest":prep["target_config_digest"]}),
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{response}");
    assert_eq!(response["data"]["state"], "succeeded", "{response}");
    assert_eq!(store.get_plugin_grants(PLUGIN_ID).unwrap().len(), 1);
    let cur = store.get_plugin(PLUGIN_ID).unwrap().unwrap();
    let dir = plugin_data_dir(store.data_dir(), PLUGIN_ID);
    std::fs::create_dir_all(&dir).unwrap();
    let sentinel = dir.join("private.db");
    std::fs::write(&sentinel, b"old").unwrap();
    let uid = env.upload_package(&pkg).await;
    let (status,body)=env.post_json(&format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
    &format!("\"{}\"",cur.revision),"same-prepare",json!({
        "upload_id":uid,"version":"0.1.0","state_policy":"preserve","target_config":{"use_schema_defaults":true}
    })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let result = &body["data"]["result"];
    assert_eq!(result["package_hash"], cur.package_hash);
    if path == "normal" {
        let auth = env.reauth("plugin:upgrade").await;
        let (st, response) = env.post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrade"),
            &format!("\"{}\"", cur.revision), "ordinary-revoke",
            json!({"preparation_id":result["preparation_id"], "consent_token":result["consent_token"],
                "state_policy":"preserve", "reauth_token":auth, "grants":[],
                "target_config_digest":result["target_config_digest"]}),
        ).await;
        assert_eq!(st, StatusCode::ACCEPTED, "{response}");
        assert_eq!(response["data"]["state"], "succeeded", "{response}");
        assert!(store.get_plugin_grants(PLUGIN_ID).unwrap().is_empty());
        assert_eq!(
            store.get_plugin(PLUGIN_ID).unwrap().unwrap().generation,
            cur.generation + 1
        );
        return;
    }
    let acc = store
        .begin_staged_plugin_operation(&AcceptStagedPluginOperation {
            subject: PluginSubject::User(domain::UserId::default()),
            idempotency_key: "same-claim".into(),
            request: CanonicalPluginRequest {
                method: "POST".into(),
                path: format!("/plugins/{PLUGIN_ID}/upgrade"),
                body_digest: [8; 32],
            },
            op_kind: StagedPluginOpKind::Upgrade,
            expected_revision: cur.revision,
            intent: StagedPluginIntent {
                target_plugin_id: PLUGIN_ID.into(),
                package_hash: Some(cur.package_hash.clone()),
                version: Some("0.1.0".into()),
                artifact_path: Some(format!("plugins/uploads/{uid}/package.cmplugin")),
                state_policy: Some("preserve".into()),
                target_config_digest: Some(result["target_config_digest"].as_str().unwrap().into()),
                grants: vec![],
            },
            cause: PluginCommandCause::root("same-claim".to_owned()),
        })
        .unwrap();
    let id = acc.operation.operation_id;
    store
        .claim_staged_plugin_operation(id, acc.operation.revision, 0, 1_700_000_000)
        .unwrap();
    if path == "cancel" {
        let rev = store
            .get_plugin_operation_admin(id)
            .unwrap()
            .unwrap()
            .operation
            .revision;
        store
            .cancel_plugin_operation_admin(id, rev, 1_700_000_001)
            .unwrap();
        let pending = store
            .get_plugin_operation_admin(id)
            .unwrap()
            .unwrap()
            .operation;
        assert_eq!(pending.phase, "cancel-requested");
    }
    api::plugins::recover_startup(&env.state).unwrap();
    let after = store.get_plugin(PLUGIN_ID).unwrap().unwrap();
    let op = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    let remaining = store.get_plugin_grants(PLUGIN_ID).unwrap();
    assert!(sentinel.is_file());
    if path == "recover" {
        assert_eq!(
            op.state,
            PluginOperationState::Succeeded,
            "phase={}",
            op.phase
        );
        assert!(remaining.is_empty(), "{remaining:?}");
        assert_eq!(after.generation, cur.generation + 1);
        // Second recovery must be idempotent and keep generation & private file intact.
        api::plugins::recover_startup(&env.state).unwrap();
        assert_eq!(
            store.get_plugin(PLUGIN_ID).unwrap().unwrap().generation,
            after.generation
        );
        assert!(sentinel.is_file());
    } else if path == "cancel" {
        assert_eq!(
            op.state,
            PluginOperationState::Cancelled,
            "phase={}",
            op.phase
        );
        assert_eq!(after.generation, cur.generation);
        assert_eq!(remaining.len(), 1, "{remaining:?}");
        // Repeated recovery keeps Cancelled state and original grant.
        api::plugins::recover_startup(&env.state).unwrap();
        let op2 = store
            .get_plugin_operation_admin(id)
            .unwrap()
            .unwrap()
            .operation;
        assert_eq!(op2.state, PluginOperationState::Cancelled);
        assert_eq!(store.get_plugin_grants(PLUGIN_ID).unwrap().len(), 1);
    }
}

#[tokio::test]
async fn review_70_preserve_controls() {
    use store::plugins::{
        AcceptStagedPluginOperation, CanonicalPluginRequest, PluginCommandCause, PluginGrant,
        PluginGrantScope, PluginOperationState, PluginSubject, StagedPluginIntent,
        StagedPluginOpKind,
    };
    let env = TestEnv::new().await;
    let (pkg, _, _) = build_process_fixture_package_version("0.1.0");
    env.install_fixture(&pkg).await;
    let store = env.state.store();
    let initial = store.get_plugin(PLUGIN_ID).unwrap().unwrap();
    let upload = env.upload_package(&pkg).await;
    let (st, prepared) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
            &format!("\"{}\"", initial.revision),
            "ctl-base-prep",
            json!({"upload_id":upload,"version":"0.1.0","state_policy":"preserve",
                "target_config":{"use_schema_defaults":true}}),
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{prepared}");
    let prep = &prepared["data"]["result"];
    let auth = env.reauth("plugin:upgrade").await;
    let (st, resp) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrade"),
            &format!("\"{}\"", initial.revision),
            "ctl-base-grant",
            json!({"preparation_id":prep["preparation_id"],"consent_token":prep["consent_token"],
                "state_policy":"preserve","reauth_token":auth,
                "grants":[{"capability":"library:read","scope":"Global","sensitive":false}],
                "target_config_digest":prep["target_config_digest"]}),
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{resp}");
    let cur = store.get_plugin(PLUGIN_ID).unwrap().unwrap();
    let uid = env.upload_package(&pkg).await;
    let target_grant = PluginGrant {
        capability: "library:refresh".into(),
        scope: PluginGrantScope::Global,
        sensitive: false,
    };

    // 1. Stale config digest aborts recovery and keeps old grant & generation.
    let stale_acc = store
        .begin_staged_plugin_operation(&AcceptStagedPluginOperation {
            subject: PluginSubject::User(domain::UserId::default()),
            idempotency_key: "ctl-stale-digest".into(),
            request: CanonicalPluginRequest {
                method: "POST".into(),
                path: format!("/plugins/{PLUGIN_ID}/upgrade"),
                body_digest: [1; 32],
            },
            op_kind: StagedPluginOpKind::Upgrade,
            expected_revision: cur.revision,
            intent: StagedPluginIntent {
                target_plugin_id: PLUGIN_ID.into(),
                package_hash: Some(cur.package_hash.clone()),
                version: Some("0.1.0".into()),
                artifact_path: Some(format!("plugins/uploads/{uid}/package.cmplugin")),
                state_policy: Some("preserve".into()),
                target_config_digest: Some("00".repeat(32)),
                grants: vec![target_grant.clone()],
            },
            cause: PluginCommandCause::root("ctl-stale-digest"),
        })
        .unwrap();
    let stale_id = stale_acc.operation.operation_id;
    let _c1 = store
        .claim_staged_plugin_operation(stale_id, stale_acc.operation.revision, 0, 1_700_000_000)
        .unwrap();
    api::plugins::recover_startup(&env.state).unwrap();
    let stale_op = store
        .get_plugin_operation_admin(stale_id)
        .unwrap()
        .unwrap()
        .operation;
    assert_eq!(stale_op.state, PluginOperationState::Failed);
    assert_eq!(stale_op.phase, "recovery-aborted");
    assert_eq!(
        store.get_plugin(PLUGIN_ID).unwrap().unwrap().generation,
        cur.generation
    );
    assert_eq!(
        store.get_plugin_grants(PLUGIN_ID).unwrap()[0].capability,
        "library:read"
    );

    // 2. Replacing grant set on valid same-hash preserve recovery applies exact target grants.
    let (status, body) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
            &format!("\"{}\"", cur.revision),
            "ctl-narrow-prep",
            json!({"upload_id":uid,"version":"0.1.0","state_policy":"preserve",
                "target_config":{"use_schema_defaults":true}}),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let digest = body["data"]["result"]["target_config_digest"]
        .as_str()
        .unwrap()
        .to_string();
    let acc2 = store
        .begin_staged_plugin_operation(&AcceptStagedPluginOperation {
            subject: PluginSubject::User(domain::UserId::default()),
            idempotency_key: "ctl-replace-grant".into(),
            request: CanonicalPluginRequest {
                method: "POST".into(),
                path: format!("/plugins/{PLUGIN_ID}/upgrade"),
                body_digest: [2; 32],
            },
            op_kind: StagedPluginOpKind::Upgrade,
            expected_revision: cur.revision,
            intent: StagedPluginIntent {
                target_plugin_id: PLUGIN_ID.into(),
                package_hash: Some(cur.package_hash.clone()),
                version: Some("0.1.0".into()),
                artifact_path: Some(format!("plugins/uploads/{uid}/package.cmplugin")),
                state_policy: Some("preserve".into()),
                target_config_digest: Some(digest),
                grants: vec![target_grant.clone()],
            },
            cause: PluginCommandCause::root("ctl-replace-grant"),
        })
        .unwrap();
    let id2 = acc2.operation.operation_id;
    let _c2 = store
        .claim_staged_plugin_operation(id2, acc2.operation.revision, 0, 1_700_000_001)
        .unwrap();
    api::plugins::recover_startup(&env.state).unwrap();
    let op2 = store
        .get_plugin_operation_admin(id2)
        .unwrap()
        .unwrap()
        .operation;
    assert_eq!(op2.state, PluginOperationState::Succeeded);
    assert_eq!(
        store.get_plugin_grants(PLUGIN_ID).unwrap(),
        vec![target_grant]
    );
    let gen2 = store.get_plugin(PLUGIN_ID).unwrap().unwrap().generation;
    assert_eq!(gen2, cur.generation + 1);
    // Cancel after commit must be rejected and preserve Succeeded.
    assert!(
        store
            .cancel_plugin_operation_admin(id2, op2.revision, 1_700_000_002)
            .is_err()
    );
    api::plugins::recover_startup(&env.state).unwrap();
    assert_eq!(
        store.get_plugin(PLUGIN_ID).unwrap().unwrap().generation,
        gen2
    );
}

#[path = "process_plugin_supervisor/review_efae.rs"]
mod review_efae;
