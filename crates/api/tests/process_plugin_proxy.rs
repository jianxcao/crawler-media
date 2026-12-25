use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use api::plugins::process::current_host_platform;
use api::{ApiState, Store, router};
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use domain::MediaKind;
use downloader::MemoryDownloader;
use indexer::{FetchRequest, Fetcher, IndexerError, RegistrySnapshot};
use plugin_package::build_deterministic_cmplugin_zip;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use store::test_support::{FixtureFile, publish_fixture_file};
use tower::ServiceExt;
use uuid::Uuid;

const ADMIN_TOKEN: &str = "proc-proxy-admin-secret";
const ADMIN_PASS: &str = "proc-proxy-admin-pass-123!";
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

fn build_fixture_pkg() -> Vec<u8> {
    let platform = current_host_platform().expect("supported platform");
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
name = "Process Proxy Fixture"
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
    build_deterministic_cmplugin_zip(&entries).expect("build zip")
}

struct ProxyEnv {
    dir: tempfile::TempDir,
    state: ApiState,
    app: axum::Router,
    member_token: String,
}

impl ProxyEnv {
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

        let _ = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/users")
                    .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "login": "member1", "password": "member-password-123", "role": "member" })
                            .to_string(),
                    ))
                    .expect("user req"),
            )
            .await
            .expect("create member");
        let login_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/login")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "username": "member1", "password": "member-password-123" })
                            .to_string(),
                    ))
                    .expect("login req"),
            )
            .await
            .expect("login");
        let login_bytes = to_bytes(login_resp.into_body(), usize::MAX)
            .await
            .expect("b");
        let member_token =
            serde_json::from_slice::<Value>(&login_bytes).expect("json")["data"]["token"]
                .as_str()
                .expect("tok")
                .to_string();

        Self {
            dir,
            state,
            app,
            member_token,
        }
    }

    async fn send_raw(&self, req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let resp = self.app.clone().oneshot(req).await.expect("oneshot");
        let st = resp.status();
        let hdrs = resp.headers().clone();
        let bytes = to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("bytes")
            .to_vec();
        (st, hdrs, bytes)
    }

    async fn post_json(&self, uri: &str, rev: &str, body: Value) -> (StatusCode, Value) {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
            .header("if-match", rev)
            .header("idempotency-key", Uuid::new_v4().to_string())
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("req");
        let (st, _, bytes) = self.send_raw(req).await;
        let val = serde_json::from_slice(&bytes)
            .unwrap_or_else(|e| panic!("non-json {st} ({e}): {}", String::from_utf8_lossy(&bytes)));
        (st, val)
    }

    async fn install_grant_and_enable(&self) {
        let pkg = build_fixture_pkg();
        let (sr, br) = self
            .post_json(
                "/api/v1/plugin-reauth",
                "\"0\"",
                json!({ "password": ADMIN_PASS, "purpose": "plugin:upload" }),
            )
            .await;
        assert_eq!(sr, StatusCode::OK, "{br:?}");
        let tok = br["data"]["reauth_token"].as_str().expect("reauth");

        let uid = Uuid::new_v4().to_string();
        let bd = "----ProxyBoundary";
        let mut raw = Vec::new();
        for (name, fname, data) in [
            ("upload_id", None, uid.as_bytes()),
            ("file", Some("fixture.cmplugin"), pkg.as_slice()),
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
        let (su, _, bu) = self
            .send_raw(
                Request::builder()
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
                    .expect("upload"),
            )
            .await;
        assert_eq!(su, StatusCode::CREATED, "{}", String::from_utf8_lossy(&bu));

        let (sp, bp) = self
            .post_json(
                "/api/v1/plugin-installations/prepare",
                "\"0\"",
                json!({ "upload_id": uid }),
            )
            .await;
        assert_eq!(sp, StatusCode::ACCEPTED, "{bp:?}");
        let p = &bp["data"]["result"];
        let grants = json!([
            { "capability": "endpoints", "scope": "Global", "sensitive": false },
            { "capability": "endpoints:public", "scope": "Global", "sensitive": true },
            { "capability": "endpoints:external-redirect", "scope": "Global", "sensitive": true },
            { "capability": "events:transfer.completed", "scope": "Global", "sensitive": false },
            { "capability": "command:library.replace-with-strm", "scope": "Global", "sensitive": true },
            { "capability": "library:read", "scope": "Global", "sensitive": false },
        ]);
        let (si, bi) = self
            .post_json(
                "/api/v1/plugin-installations",
                "\"0\"",
                json!({
                    "preparation_id": p["preparation_id"],
                    "consent_token": p["consent_token"],
                    "grants": grants,
                }),
            )
            .await;
        assert_eq!(
            (si, &bi["data"]["state"]),
            (StatusCode::ACCEPTED, &json!("succeeded")),
            "{bi:?}"
        );

        let (st, bt) = self
            .post_json(
                &format!("/api/v1/plugins/{PLUGIN_ID}/process-trust/grant"),
                "\"0\"",
                json!({ "expected_revision": 0 }),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{bt:?}");

        let (_, _, det_bytes) = self
            .send_raw(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/plugins/{PLUGIN_ID}"))
                    .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                    .body(Body::empty())
                    .expect("det"),
            )
            .await;
        let rev =
            serde_json::from_slice::<Value>(&det_bytes).expect("det json")["data"]["revision"]
                .as_i64()
                .expect("rev");

        let (se, be) = self
            .post_json(
                &format!("/api/v1/plugins/{PLUGIN_ID}/enable"),
                &format!("\"{rev}\""),
                json!({}),
            )
            .await;
        assert_eq!(
            (se, &be["data"]["state"]),
            (StatusCode::ACCEPTED, &json!("succeeded")),
            "{be:?}"
        );
        self.state
            .plugins()
            .process_supervisor()
            .wait_ready(PLUGIN_ID, Duration::from_secs(10))
            .await
            .expect("fixture ready");
    }
}

#[tokio::test]
async fn process_plugin_proxy_security_public_redirect_range_and_action_strm() {
    let env = ProxyEnv::new().await;
    env.install_grant_and_enable().await;

    // 1. Admin status & logs endpoints
    let (st_s, _, bs) = env
        .send_raw(
            Request::builder()
                .method("GET")
                .uri(format!("/api/v1/plugins/{PLUGIN_ID}/process/status"))
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .body(Body::empty())
                .expect("status"),
        )
        .await;
    assert_eq!(st_s, StatusCode::OK);
    let status_json: Value = serde_json::from_slice(&bs).expect("status json");
    assert_eq!(status_json["data"]["status"]["state"], "ready");
    assert_eq!(status_json["data"]["trust"]["trusted"], true);

    // 2. Member can call `auth = "user"` endpoint; Cookie/Authorization stripped.
    let (st_e, _, be) = env
        .send_raw(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/plugins/{PLUGIN_ID}/endpoints/admin/echo"))
                .header("authorization", format!("Bearer {}", env.member_token))
                .header(header::COOKIE, "session=secret-cookie")
                .body(Body::from("hello"))
                .expect("echo"),
        )
        .await;
    assert_eq!(st_e, StatusCode::OK, "{}", String::from_utf8_lossy(&be));
    let echo: Value = serde_json::from_slice(&be).expect("echo json");
    assert_eq!(echo["role"], "member");
    assert_eq!(echo["cookie_leaked"], false);
    assert_eq!(echo["auth_leaked"], false);
    assert_eq!(echo["body_len"], 5);

    // 3. Upstream Set-Cookie is blocked with 502.
    let (st_sc, hdrs_sc, _) = env
        .send_raw(
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/api/v1/plugins/{PLUGIN_ID}/endpoints/admin/set-cookie"
                ))
                .header("authorization", format!("Bearer {}", env.member_token))
                .body(Body::empty())
                .expect("set-cookie"),
        )
        .await;
    assert_eq!(st_sc, StatusCode::BAD_GATEWAY);
    assert!(!hdrs_sc.contains_key(header::SET_COOKIE));

    // 4. Public endpoint works without auth, forwards User-Agent, allows external 302.
    let (st_p, hdrs_p, _) = env
        .send_raw(
            Request::builder()
                .method("GET")
                .uri(format!("/api/v1/plugins/{PLUGIN_ID}/public/play/redirect"))
                .header(header::USER_AGENT, "Infuse/8.0")
                .body(Body::empty())
                .expect("pub redirect"),
        )
        .await;
    assert_eq!(st_p, StatusCode::FOUND);
    assert_eq!(
        hdrs_p.get(header::LOCATION).and_then(|v| v.to_str().ok()),
        Some("https://cdn.example.invalid/video?ua=Infuse/8.0")
    );

    // 5. Streaming Range/206 pass-through on public endpoint.
    let (st_r, hdrs_r, br) = env
        .send_raw(
            Request::builder()
                .method("GET")
                .uri(format!("/api/v1/plugins/{PLUGIN_ID}/public/play/stream"))
                .header(header::RANGE, "bytes=2-5")
                .body(Body::empty())
                .expect("range"),
        )
        .await;
    assert_eq!(st_r, StatusCode::PARTIAL_CONTENT);
    assert_eq!(br, b"2345");
    assert_eq!(
        hdrs_r
            .get(header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok()),
        Some("bytes 2-5/36")
    );

    // 6. Event -> Action -> in-place replace_with_strm & idempotent receipt.
    let lib_root = env.dir.path().join("movies");
    std::fs::create_dir_all(&lib_root).expect("mkdir");
    let local_file = lib_root.join("Demo.mkv");
    std::fs::write(&local_file, b"video-bytes").expect("write video");
    let lib_root_str = lib_root.to_string_lossy().into_owned();
    let lib_id = env
        .state
        .store()
        .create_library(
            MediaKind::Movie,
            "Movies",
            &[lib_root_str.as_str()],
            "everyone",
            true,
            &[],
        )
        .expect("create lib")
        .id;
    let media = domain::Media {
        id: domain::MediaId::new(),
        kind: MediaKind::Movie,
        title: "Demo".into(),
        year: Some(2024),
        original_title: None,
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
        aliases: Vec::new(),
    };
    env.state
        .store()
        .insert_media(&media)
        .expect("insert media");
    let file_id = domain::LedgerId::new();
    publish_fixture_file(
        &env.state.store(),
        &FixtureFile {
            file_id: Some(file_id),
            media_id: media.id,
            path: local_file.to_string_lossy().into_owned(),
            season: None,
            episode: None,
            resolution: Some("1080p".into()),
            codec: Some("h264".into()),
            hdr: None,
            quality_source: domain::QualitySource::Probe,
            confidence: domain::Confidence::High,
            filter_score: Some(80),
            source_path: None,
            transfer_mode: Some("copy".into()),
        },
    )
    .expect("publish");

    let ev_json = serde_json::to_vec(&json!({
        "event_kind": "transfer.completed",
        "event_id": "evt-proxy-1",
        "schema_version": 1,
        "occurred_at": 1700000000000i64,
        "library_id": lib_id,
        "media_id": media.id.to_string(),
        "relative_path": "Demo.mkv",
        "file_count": 1,
        "total_bytes": 11,
        "is_strm": false,
    }))
    .expect("ev json");
    let outbox_item = store::plugin_events::ClaimedOutboxDelivery {
        delivery: store::plugin_events::OutboxDeliveryRecord {
            event_id: "evt-proxy-1".into(),
            plugin_id: PLUGIN_ID.into(),
            entity_type: "media".into(),
            entity_id: media.id.to_string(),
            entity_sequence: 1,
            status: store::plugin_events::OutboxDeliveryStatus::Delivering,
            attempt_count: 1,
            next_attempt_at: 0,
            claimed_at: Some(0),
            lease_until: Some(i64::MAX),
            claim_nonce: Some("nonce-1".into()),
            last_error: None,
            component_state_json: "{}".into(),
            delivered_at: None,
            dead_lettered_at: None,
            revision: 1,
            created_at: 0,
            updated_at: 0,
        },
        event: store::plugin_events::OutboxEventRecord {
            event_id: "evt-proxy-1".into(),
            schema_version: 1,
            event_domain: "transfer".into(),
            event_kind: "transfer.completed".into(),
            entity_type: "media".into(),
            entity_id: media.id.to_string(),
            entity_sequence: 1,
            entity_revision: 1,
            cause_id: "transfer:demo".into(),
            subject: "system".into(),
            site_id: None,
            subscribe_id: None,
            library_id: Some(lib_id.clone()),
            handles_json: "[]".into(),
            payload_json: String::from_utf8(ev_json).expect("utf8"),
            fanout_state: store::plugin_events::OutboxFanoutState::Seeded,
            occurred_at: 1700000000000i64,
            created_at: 1700000000000i64,
        },
        claim_nonce: "nonce-1".into(),
    };
    let store_bg = env.state.store();
    let plugins_bg = env.state.plugins().clone();
    let _ = tokio::task::spawn_blocking(move || {
        api::plugins::process::event_delivery::try_deliver_to_process_plugin(
            &store_bg,
            &plugins_bg,
            PLUGIN_ID,
            &outbox_item,
        )
    })
    .await
    .expect("spawn_blocking event delivery");
    let processed =
        api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
            .await
            .expect("drain actions");
    assert_eq!(processed, 1);

    let strm_path = lib_root.join("Demo.strm");
    assert!(strm_path.exists(), ".strm file should be created");
    assert!(!local_file.exists(), "local file should be removed");
    let receipt = env
        .state
        .store()
        .get_action_receipt(PLUGIN_ID, "act-evt-proxy-1")
        .expect("receipt query")
        .expect("receipt row");
    assert_eq!(
        receipt.outcome,
        store::plugins::PluginActionOutcome::Applied
    );

    // Clean stop so fixture doesn't linger.
    let _ = env
        .state
        .plugins()
        .process_supervisor()
        .stop_plugin(PLUGIN_ID)
        .await;
}
