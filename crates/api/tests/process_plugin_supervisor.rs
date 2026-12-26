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

fn fixture_binary_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../sdk/target/debug/process-fixture")
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn build_process_fixture_package() -> (Vec<u8>, String, &'static str) {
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
version = "0.1.0"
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
        .start_plugin(spec, false, true)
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
