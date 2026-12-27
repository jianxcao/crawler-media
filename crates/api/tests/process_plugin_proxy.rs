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
  "command:library.refresh",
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
id = "admin-only"
method = "GET"
path = "/only-admin"
auth = "admin"
input_schema = "{{}}"
capabilities = []

[[components.endpoints]]
id = "debug"
method = "ANY"
path = "/debug/*"
auth = "admin"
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
        self.install_with_refresh_grant(false).await;
    }

    async fn install_with_refresh_grant(&self, refresh: bool) {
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
        let mut grants = json!([
            { "capability": "endpoints", "scope": "Global", "sensitive": false },
            { "capability": "endpoints:public", "scope": "Global", "sensitive": true },
            { "capability": "endpoints:external-redirect", "scope": "Global", "sensitive": true },
            { "capability": "events:transfer.completed", "scope": "Global", "sensitive": false },
            { "capability": "command:library.replace-with-strm", "scope": "Global", "sensitive": true },
            { "capability": "library:read", "scope": "Global", "sensitive": false },
        ]);
        if refresh {
            grants.as_array_mut().unwrap().push(json!({
                "capability": "command:library.refresh", "scope": "Global", "sensitive": false
            }));
        }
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

        let (sr_pt, br_pt) = self
            .post_json(
                "/api/v1/plugin-reauth",
                "\"0\"",
                json!({ "password": ADMIN_PASS, "purpose": "plugin-process-trust" }),
            )
            .await;
        assert_eq!(sr_pt, StatusCode::OK, "{br_pt:?}");
        let pt_tok = br_pt["data"]["reauth_token"].as_str().expect("pt reauth");

        let (st, bt) = self
            .post_json(
                &format!("/api/v1/plugins/{PLUGIN_ID}/process-trust/grant"),
                "\"0\"",
                json!({ "expected_revision": 0, "reauth_token": pt_tok }),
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

    let published = env
        .state
        .store()
        .file_coverage_by_path(&local_file.to_string_lossy())
        .expect("coverage query")
        .expect("published file");
    let ev_json = serde_json::to_vec(&json!({
        "event_kind": "transfer.completed",
        "event_id": "evt-proxy-1",
        "schema_version": 1,
        "occurred_at": 1700000000000i64,
        "library_id": lib_id,
        "file_id": published.file.file_id.to_string(),
        "file_revision": published.file.version.revision,
        "source_version": published.file.version.source_version,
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
    let delivery_out = api::plugins::process::event_delivery::deliver_to_process_plugin_for_test(
        store_bg,
        &plugins_bg,
        PLUGIN_ID,
        &outbox_item,
    )
    .await;
    assert!(matches!(
        delivery_out,
        Some(api::plugins::process::event_delivery::ProcessEventOutcome::Delivered)
    ));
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

#[tokio::test]
async fn slice3_and_4_scoped_roots_events_actions_and_proxy_hardening() {
    let env = ProxyEnv::new().await;
    let lib_a_root = env.dir.path().join("lib-a");
    let lib_b_root = env.dir.path().join("lib-b");
    std::fs::create_dir_all(&lib_a_root).expect("mkdir a");
    std::fs::create_dir_all(&lib_b_root).expect("mkdir b");
    let lib_a_id = env
        .state
        .store()
        .create_library(
            MediaKind::Movie,
            "LibA",
            &[lib_a_root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .expect("lib a")
        .id;
    let lib_b_id = env
        .state
        .store()
        .create_library(
            MediaKind::Movie,
            "LibB",
            &[lib_b_root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .expect("lib b")
        .id;

    // Install WITHOUT WASM `endpoints` grant and with library-scoped grants for LibA ONLY.
    let pkg = build_fixture_pkg();
    let (_, br) = env
        .post_json(
            "/api/v1/plugin-reauth",
            "\"0\"",
            json!({ "password": ADMIN_PASS, "purpose": "plugin:upload" }),
        )
        .await;
    let tok = br["data"]["reauth_token"].as_str().expect("reauth");
    let uid = Uuid::new_v4().to_string();
    let bd = "----ProxyHardeningBoundary";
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
    let (su, _, bu) = env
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

    let (_, bp) = env
        .post_json(
            "/api/v1/plugin-installations/prepare",
            "\"0\"",
            json!({ "upload_id": uid }),
        )
        .await;
    let p = &bp["data"]["result"];
    let grants = json!([
        { "capability": "endpoints:public", "scope": "Global", "sensitive": true },
        { "capability": "endpoints:external-redirect", "scope": "Global", "sensitive": true },
        { "capability": "events:transfer.completed", "scope": "Global", "sensitive": false },
        { "capability": "command:library.replace-with-strm", "scope": { "Object": { "kind": "library", "id": lib_a_id } }, "sensitive": true },
        { "capability": "library:read", "scope": { "Object": { "kind": "library", "id": lib_a_id } }, "sensitive": false },
    ]);
    let (si, bi) = env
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

    let (_, br_pt) = env
        .post_json(
            "/api/v1/plugin-reauth",
            "\"0\"",
            json!({ "password": ADMIN_PASS, "purpose": "plugin-process-trust" }),
        )
        .await;
    let pt_tok = br_pt["data"]["reauth_token"].as_str().expect("pt");
    let (sg, bg) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/process-trust/grant"),
            "\"0\"",
            json!({ "expected_revision": 0, "reauth_token": pt_tok }),
        )
        .await;
    assert_eq!(sg, StatusCode::OK, "{bg:?}");
    let trust_rev = bg["data"]["revision"].as_i64().expect("trust rev");

    let (_, _, det_bytes) = env
        .send_raw(
            Request::builder()
                .method("GET")
                .uri(format!("/api/v1/plugins/{PLUGIN_ID}"))
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .body(Body::empty())
                .expect("det"),
        )
        .await;
    let rev = serde_json::from_slice::<Value>(&det_bytes).expect("json")["data"]["revision"]
        .as_i64()
        .expect("rev");
    let (se, be) = env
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
    env.state
        .plugins()
        .process_supervisor()
        .wait_ready(PLUGIN_ID, Duration::from_secs(10))
        .await
        .expect("ready");

    // 1. Authenticated process endpoint works WITHOUT WASM `endpoints` grant + adds nosniff.
    let (st_echo, hdrs_echo, becho) = env
        .send_raw(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/plugins/{PLUGIN_ID}/endpoints/admin/echo"))
                .header("authorization", format!("Bearer {}", env.member_token))
                .body(Body::from("hi"))
                .expect("echo"),
        )
        .await;
    assert_eq!(
        st_echo,
        StatusCode::OK,
        "process endpoint must not require WASM endpoints grant: {}",
        String::from_utf8_lossy(&becho)
    );
    assert_eq!(
        hdrs_echo
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );

    // 2. Public endpoint must NOT be reachable via /endpoints/*.
    let (st_pub_auth, _, _) = env
        .send_raw(
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/api/v1/plugins/{PLUGIN_ID}/endpoints/play/redirect"
                ))
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .body(Body::empty())
                .expect("pub via auth"),
        )
        .await;
    assert_eq!(st_pub_auth, StatusCode::NOT_FOUND);

    // 3. Dangerous Location redirects (javascript:, data:, /\) must be rejected with 502.
    for bad in ["javascript:alert(1)", "data:text/html,evil", "/\\evil.com"] {
        let encoded = url::form_urlencoded::byte_serialize(bad.as_bytes()).collect::<String>();
        let (st_bad, _, _) = env
            .send_raw(
                Request::builder()
                    .method("GET")
                    .uri(format!(
                        "/api/v1/plugins/{PLUGIN_ID}/endpoints/admin/bad-redirect?to={encoded}"
                    ))
                    .header("authorization", format!("Bearer {}", env.member_token))
                    .body(Body::empty())
                    .expect("bad redirect"),
            )
            .await;
        assert_eq!(
            st_bad,
            StatusCode::BAD_GATEWAY,
            "redirect {bad} must return 502"
        );
    }

    // 4. CM_LIBRARY_ROOTS_JSON must ONLY expose granted LibA, NOT LibB.
    let (st_roots, _, broots) = env
        .send_raw(
            Request::builder()
                .method("GET")
                .uri(format!("/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/roots"))
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .body(Body::empty())
                .expect("roots"),
        )
        .await;
    assert_eq!(st_roots, StatusCode::OK);
    let roots_val: Value = serde_json::from_slice(&broots).expect("roots json");
    let root_ids: Vec<&str> = roots_val
        .as_array()
        .expect("array")
        .iter()
        .filter_map(|v| v["library_id"].as_str())
        .collect();
    assert_eq!(root_ids, vec![lib_a_id.as_str()]);

    // 5. Action consumer must REJECT replace_with_strm targeting ungranted LibB.
    let (_, _, _) = env
        .send_raw(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/enqueue-action"
                ))
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "kind": "replace_with_strm",
                        "action_id": "act-cross-lib",
                        "library_id": lib_b_id,
                        "relative_path": "Other.mkv",
                        "strm_url": "https://example.invalid/video",
                        "delete_local": true
                    })
                    .to_string(),
                ))
                .expect("enqueue"),
        )
        .await;
    let processed =
        api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
            .await
            .expect("drain");
    assert_eq!(processed, 1);
    let receipt = env
        .state
        .store()
        .get_action_receipt(PLUGIN_ID, "act-cross-lib")
        .expect("receipt q")
        .expect("receipt");
    assert_eq!(
        receipt.outcome,
        store::plugins::PluginActionOutcome::Rejected,
        "cross-library action outside grant scope must be rejected"
    );

    // 6. drain_once delivers transfer.completed on current_thread runtime with scoped local_path.
    let media_id = domain::MediaId::new();
    let make_transfer_ev =
        |id: &str, lib: &str, rel: &str, ts: i64| store::plugin_events::EmitOutboxEventInput {
            event_id: id.into(),
            schema_version: 1,
            event_domain: "transfer".into(),
            event_kind: "transfer.completed".into(),
            entity_type: "media".into(),
            entity_id: media_id.to_string(),
            entity_sequence: None,
            entity_revision: 1,
            cause_id: format!("transfer:{id}"),
            subject: "system".into(),
            site_id: None,
            subscribe_id: None,
            library_id: Some(lib.into()),
            handles_json: serde_json::to_string(&[media_id.to_string()]).unwrap(),
            payload_json: json!({
                "media_id": media_id.to_string(),
                "library_id": lib,
                "relative_path": rel,
                "file_count": 1,
                "total_bytes": 100,
                "is_strm": false,
            })
            .to_string(),
            occurred_at: ts,
            created_at: ts,
        };
    let ev_a = make_transfer_ev("evt-scope-a", &lib_a_id, "A.mkv", 1_700_000_000_000);
    let ev_b = make_transfer_ev("evt-scope-b", &lib_b_id, "B.mkv", 1_700_000_000_001);
    env.state
        .store()
        .emit_outbox_event(store::plugin_events::OutboxDb::Library, &ev_a)
        .expect("emit a");
    env.state
        .store()
        .emit_outbox_event(store::plugin_events::OutboxDb::Library, &ev_b)
        .expect("emit b");
    let _ = api::drain_plugin_events_for_test(&env.state, 1_700_000_000_100).await;
    let _ = api::drain_plugin_events_for_test(&env.state, 1_700_000_000_200).await;

    let (_, _, bevents) = env
        .send_raw(
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/events"
                ))
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .body(Body::empty())
                .expect("events"),
        )
        .await;
    let events_val: Value = serde_json::from_slice(&bevents).expect("events json");
    let events_arr = events_val.as_array().expect("events array");
    let delivered_a = events_arr
        .iter()
        .find(|v| v["library_id"] == lib_a_id)
        .expect("event for LibA delivered");
    assert!(
        delivered_a["local_path"].is_string(),
        "LibA event must include local_path: {delivered_a}"
    );
    let delivered_b = events_arr
        .iter()
        .find(|v| v["library_id"] == lib_b_id)
        .expect("event for LibB delivered");
    assert!(
        delivered_b.get("local_path").is_none() || delivered_b["local_path"].is_null(),
        "LibB event must NOT leak local_path: {delivered_b}"
    );

    // 7. Revoking trust directly in store blocks proxy access immediately.
    env.state
        .store()
        .revoke_process_trust(
            PLUGIN_ID,
            &env.state
                .store()
                .get_plugin(PLUGIN_ID)
                .unwrap()
                .unwrap()
                .package_hash,
            trust_rev,
            "2026-12-25T02:00:00Z",
        )
        .expect("revoke");
    let (st_revoked_pub, _, _) = env
        .send_raw(
            Request::builder()
                .method("GET")
                .uri(format!("/api/v1/plugins/{PLUGIN_ID}/public/play/stream"))
                .body(Body::empty())
                .expect("revoked pub"),
        )
        .await;
    assert_eq!(st_revoked_pub, StatusCode::FORBIDDEN);

    let _ = env
        .state
        .plugins()
        .process_supervisor()
        .stop_plugin(PLUGIN_ID)
        .await;
}

#[tokio::test]
async fn path_based_library_refresh_matches_longest_root_and_targets_subdir() {
    let env = ProxyEnv::new().await;
    let outer_root = env.dir.path().join("outer");
    let inner_root = outer_root.join("inner");
    let ungranted_root = env.dir.path().join("ungranted");
    let inner_show_dir = inner_root.join("Show");
    let outer_other_dir = outer_root.join("Other");
    std::fs::create_dir_all(&inner_show_dir).expect("mkdir inner show");
    std::fs::create_dir_all(&outer_other_dir).expect("mkdir outer other");
    std::fs::create_dir_all(&ungranted_root).expect("mkdir ungranted");
    let inner_strm = inner_show_dir.join("Show (2025) - S01E01.strm");
    let outer_other_strm = outer_other_dir.join("Other (2025) - S01E01.strm");
    std::fs::write(&inner_strm, "https://example.invalid/inner\n").expect("write inner strm");
    std::fs::write(&outer_other_strm, "https://example.invalid/outer\n").expect("write outer strm");

    let outer_id = env
        .state
        .store()
        .create_library(
            MediaKind::Tv,
            "Outer",
            &[outer_root.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .expect("outer lib")
        .id;
    let inner_id = env
        .state
        .store()
        .create_library(
            MediaKind::Tv,
            "Inner",
            &[inner_root.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .expect("inner lib")
        .id;
    let _ungranted_id = env
        .state
        .store()
        .create_library(
            MediaKind::Movie,
            "Ungranted",
            &[ungranted_root.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .expect("ungranted lib")
        .id;

    let pkg = build_fixture_pkg();
    let (_, br) = env
        .post_json(
            "/api/v1/plugin-reauth",
            "\"0\"",
            json!({ "password": ADMIN_PASS, "purpose": "plugin:upload" }),
        )
        .await;
    let tok = br["data"]["reauth_token"].as_str().expect("reauth");
    let uid = Uuid::new_v4().to_string();
    let bd = "----PathRefreshBoundary";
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
    let (su, _, bu) = env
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

    let (_, bp) = env
        .post_json(
            "/api/v1/plugin-installations/prepare",
            "\"0\"",
            json!({ "upload_id": uid }),
        )
        .await;
    let p = &bp["data"]["result"];
    let grants = json!([
        { "capability": "endpoints", "scope": "Global", "sensitive": true },
        { "capability": "command:library.refresh", "scope": { "Object": { "kind": "library", "id": outer_id } }, "sensitive": false },
        { "capability": "command:library.refresh", "scope": { "Object": { "kind": "library", "id": inner_id } }, "sensitive": false },
    ]);
    let (si, bi) = env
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
    let (_, br_pt) = env
        .post_json(
            "/api/v1/plugin-reauth",
            "\"0\"",
            json!({ "password": ADMIN_PASS, "purpose": "plugin-process-trust" }),
        )
        .await;
    let pt_tok = br_pt["data"]["reauth_token"].as_str().expect("pt");
    let (sg, bg) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/process-trust/grant"),
            "\"0\"",
            json!({ "expected_revision": 0, "reauth_token": pt_tok }),
        )
        .await;
    assert_eq!(sg, StatusCode::OK, "{bg:?}");
    let (_, _, det_bytes) = env
        .send_raw(
            Request::builder()
                .method("GET")
                .uri(format!("/api/v1/plugins/{PLUGIN_ID}"))
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .body(Body::empty())
                .expect("detail"),
        )
        .await;
    let det: Value = serde_json::from_slice(&det_bytes).expect("det json");
    let rev = det["data"]["revision"].as_i64().expect("rev");
    let (se, be) = env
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
    env.state
        .plugins()
        .process_supervisor()
        .wait_ready(PLUGIN_ID, Duration::from_secs(10))
        .await
        .expect("ready");

    let enqueue = |payload: Value| {
        let env_ref = &env;
        async move {
            let (st, _, body) = env_ref
                .send_raw(
                    Request::builder()
                        .method("POST")
                        .uri(format!(
                            "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/enqueue-action"
                        ))
                        .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                        .header("content-type", "application/json")
                        .body(Body::from(payload.to_string()))
                        .expect("enqueue"),
                )
                .await;
            assert!(st.is_success(), "{st}: {}", String::from_utf8_lossy(&body));
        }
    };

    enqueue(json!({
        "kind": "library_refresh",
        "action_id": "act-path-inner",
        "paths": [inner_strm.to_string_lossy()],
    }))
    .await;
    enqueue(json!({
        "kind": "library_refresh",
        "action_id": "act-path-unmatched",
        "paths": ["/tmp/not-a-library/clip.strm"],
    }))
    .await;
    enqueue(json!({
        "kind": "library_refresh",
        "action_id": "act-path-ungranted",
        "paths": [ungranted_root.join("Movie.strm").to_string_lossy()],
    }))
    .await;
    enqueue(json!({
        "kind": "library_refresh",
        "action_id": "act-path-rel",
        "paths": ["relative/clip.strm"],
    }))
    .await;
    enqueue(json!({
        "kind": "library_refresh",
        "action_id": "act-path-traversal",
        "paths": [format!("{}/../escape.strm", outer_root.to_string_lossy())],
    }))
    .await;
    enqueue(json!({
        "kind": "library_refresh",
        "action_id": "act-path-deleted",
        "paths": [inner_show_dir.join("Deleted (2025) - S01E02.strm").to_string_lossy()],
    }))
    .await;

    let processed =
        api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
            .await
            .expect("drain");
    assert_eq!(processed, 6);

    let receipt = |aid: &str| {
        env.state
            .store()
            .get_action_receipt(PLUGIN_ID, aid)
            .expect("receipt q")
            .unwrap_or_else(|| panic!("missing receipt {aid}"))
    };
    assert_eq!(
        receipt("act-path-inner").outcome,
        store::plugins::PluginActionOutcome::Applied
    );
    assert_eq!(
        receipt("act-path-unmatched").outcome,
        store::plugins::PluginActionOutcome::Applied
    );
    assert_eq!(
        receipt("act-path-ungranted").outcome,
        store::plugins::PluginActionOutcome::Rejected
    );
    assert_eq!(
        receipt("act-path-rel").outcome,
        store::plugins::PluginActionOutcome::Rejected
    );
    assert_eq!(
        receipt("act-path-traversal").outcome,
        store::plugins::PluginActionOutcome::Rejected
    );
    assert_eq!(
        receipt("act-path-deleted").outcome,
        store::plugins::PluginActionOutcome::Applied
    );

    let inner_ops = env
        .state
        .store()
        .scan_operations_for_library(&inner_id)
        .expect("inner ops");
    assert!(
        !inner_ops.is_empty(),
        "inner library must have a scan operation"
    );
    assert!(
        !inner_ops[0].is_full_scope(),
        "path-based refresh must enqueue targeted scan, not full scan: {:?}",
        inner_ops[0]
    );
    assert_eq!(
        inner_ops[0].targets,
        vec![inner_show_dir.clone()],
        "scan target must be the .strm parent directory"
    );
    let outer_ops = env
        .state
        .store()
        .scan_operations_for_library(&outer_id)
        .expect("outer ops");
    assert!(
        outer_ops.is_empty(),
        "outer library must not be scanned when inner root is a longer prefix"
    );

    let _ = env
        .state
        .plugins()
        .process_supervisor()
        .stop_plugin(PLUGIN_ID)
        .await;
}

#[tokio::test]
async fn review_f462_receipt_must_commit_before_ack() {
    use api::plugins::process::action_consumer::drain_pending_actions;
    let env = ProxyEnv::new().await;
    env.install_with_refresh_grant(true).await;
    let store = env.state.store();
    let db = rusqlite::Connection::open(store.data_dir().join("app.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_review_receipt BEFORE INSERT ON plugin_action_receipts
        WHEN NEW.action_id='act-review-ack' BEGIN SELECT RAISE(ABORT,'receipt write failed'); END;",
    )
    .unwrap();
    let (st, _, _) = env
        .send_raw(
            Request::post(format!(
                "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/enqueue-action"
            ))
            .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"action_id":"act-review-ack","kind":"library_refresh",
            "paths":["/tmp/not-a-library/clip.strm"]})
                .to_string(),
            ))
            .unwrap(),
        )
        .await;
    assert!(st.is_success());
    let one = drain_pending_actions(&env.state, PLUGIN_ID).await.unwrap();
    assert!(
        store
            .get_action_receipt(PLUGIN_ID, "act-review-ack")
            .unwrap()
            .is_none()
    );
    db.execute_batch("DROP TRIGGER fail_review_receipt")
        .unwrap();
    let two = drain_pending_actions(&env.state, PLUGIN_ID).await.unwrap();
    let persisted = store
        .get_action_receipt(PLUGIN_ID, "act-review-ack")
        .unwrap();
    let three = drain_pending_actions(&env.state, PLUGIN_ID).await.unwrap();
    env.state.plugins().process_supervisor().stop_all().await;
    assert_eq!(
        (one, two, persisted.map(|r| r.outcome), three),
        (1, 1, Some(store::plugins::PluginActionOutcome::Applied), 0)
    );
}

#[tokio::test]
async fn review_f462_known_root_unavailable() {
    use api::plugins::process::action_consumer::drain_pending_actions;
    let env = ProxyEnv::new().await;
    let root = env.dir.path().join("offline");
    let show = root.join("Show");
    std::fs::create_dir_all(&show).unwrap();
    let lib = env
        .state
        .store()
        .create_library(
            MediaKind::Tv,
            "Offline",
            &[root.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap();
    env.install_with_refresh_grant(true).await;
    let other = env.dir.path().join("elsewhere");
    std::fs::rename(&root, &other).unwrap();
    let (st, _, _) = env
        .send_raw(
            Request::post(format!(
                "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/enqueue-action"
            ))
            .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"kind":"library_refresh","action_id":"offline",
            "paths":[show.join("Show.S01E01.strm")]})
                .to_string(),
            ))
            .unwrap(),
        )
        .await;
    assert!(st.is_success());
    assert_eq!(
        drain_pending_actions(&env.state, PLUGIN_ID).await.unwrap(),
        1
    );
    let store = env.state.store();
    let early = store.get_action_receipt(PLUGIN_ID, "offline").unwrap();
    let scans = store.scan_operations_for_library(&lib.id).unwrap();
    std::fs::rename(&other, &root).unwrap();
    let retried = drain_pending_actions(&env.state, PLUGIN_ID).await.unwrap();
    let after = store.scan_operations_for_library(&lib.id).unwrap();
    let receipt = store.get_action_receipt(PLUGIN_ID, "offline").unwrap();
    env.state.plugins().process_supervisor().stop_all().await;
    assert_eq!(
        (early.is_none(), scans.len(), retried, after.len()),
        (true, 0, 1, 1),
        "early={early:?} final={receipt:?}"
    );
    assert_eq!(after[0].targets, vec![show]);
    assert_eq!(
        receipt.unwrap().outcome,
        store::plugins::PluginActionOutcome::Applied
    );
}

#[tokio::test]
async fn mixed_roots_wait_for_unavailable_target_and_explicit_never_widens() {
    use api::plugins::process::action_consumer::drain_pending_actions;
    let env = ProxyEnv::new().await;
    let root_a = env.dir.path().join("root-a");
    let root_b = env.dir.path().join("root-b");
    let show_a = root_a.join("ShowA");
    let show_b = root_b.join("ShowB");
    std::fs::create_dir_all(&show_a).unwrap();
    std::fs::create_dir_all(&show_b).unwrap();
    let lib_a = env
        .state
        .store()
        .create_library(
            MediaKind::Tv,
            "LibA",
            &[root_a.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap();
    let lib_b = env
        .state
        .store()
        .create_library(
            MediaKind::Tv,
            "LibB",
            &[root_b.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap();
    env.install_with_refresh_grant(true).await;

    let moved_b = env.dir.path().join("root-b-offline");
    std::fs::rename(&root_b, &moved_b).unwrap();
    let (st1, _, _) = env
        .send_raw(
            Request::post(format!(
                "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/enqueue-action"
            ))
            .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "kind": "library_refresh",
                    "action_id": "mixed-offline",
                    "paths": [
                        show_a.join("A.S01E01.strm"),
                        show_b.join("B.S01E01.strm"),
                        "/tmp/totally-unmatched/clip.strm"
                    ]
                })
                .to_string(),
            ))
            .unwrap(),
        )
        .await;
    assert!(st1.is_success());
    let (st2, _, _) = env
        .send_raw(
            Request::post(format!(
                "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/enqueue-action"
            ))
            .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "kind": "library_refresh",
                    "action_id": "explicit-offline",
                    "library_id": lib_b.id,
                    "relative_paths": ["ShowB/B.S01E01.strm"]
                })
                .to_string(),
            ))
            .unwrap(),
        )
        .await;
    assert!(st2.is_success());

    assert_eq!(
        drain_pending_actions(&env.state, PLUGIN_ID).await.unwrap(),
        2
    );
    let store = env.state.store();
    assert!(
        store
            .get_action_receipt(PLUGIN_ID, "mixed-offline")
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .get_action_receipt(PLUGIN_ID, "explicit-offline")
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .scan_operations_for_library(&lib_b.id)
            .unwrap()
            .is_empty()
    );

    std::fs::rename(&moved_b, &root_b).unwrap();
    assert_eq!(
        drain_pending_actions(&env.state, PLUGIN_ID).await.unwrap(),
        2
    );
    assert_eq!(
        store
            .get_action_receipt(PLUGIN_ID, "mixed-offline")
            .unwrap()
            .unwrap()
            .outcome,
        store::plugins::PluginActionOutcome::Applied
    );
    assert_eq!(
        store
            .get_action_receipt(PLUGIN_ID, "explicit-offline")
            .unwrap()
            .unwrap()
            .outcome,
        store::plugins::PluginActionOutcome::Applied
    );
    assert_eq!(
        store.scan_operations_for_library(&lib_a.id).unwrap().len(),
        1
    );
    let scans_b = store.scan_operations_for_library(&lib_b.id).unwrap();
    assert!(!scans_b.is_empty());
    assert!(scans_b.iter().all(|s| s.targets == vec![show_b.clone()]));
    env.state.plugins().process_supervisor().stop_all().await;
}

#[tokio::test]
async fn receipt_busy_and_ack_loss_replay_saved_outcome() {
    use api::plugins::process::action_consumer::drain_pending_actions;
    let env = ProxyEnv::new().await;
    env.install_with_refresh_grant(true).await;
    let store = env.state.store();

    let (st, _, _) = env
        .send_raw(
            Request::post(format!(
                "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/enqueue-action"
            ))
            .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "action_id": "act-replay-1",
                    "kind": "library_refresh",
                    "paths": ["/tmp/unmatched-replay/clip.strm"]
                })
                .to_string(),
            ))
            .unwrap(),
        )
        .await;
    assert!(st.is_success());

    // Simulate App writer held while action runs so receipt write returns Busy.
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let blocker = store.clone();
    let t = std::thread::spawn(move || {
        blocker.app_write(|_| {
            held_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
            Ok(())
        })
    });
    held_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let one = drain_pending_actions(&env.state, PLUGIN_ID).await.unwrap();
    release_tx.send(()).unwrap();
    t.join().unwrap().unwrap();
    assert_eq!(one, 1);
    assert!(
        store
            .get_action_receipt(PLUGIN_ID, "act-replay-1")
            .unwrap()
            .is_none()
    );

    // Now App writer is free: action must be replayed, persisted, and acked.
    let two = drain_pending_actions(&env.state, PLUGIN_ID).await.unwrap();
    assert_eq!(two, 1);
    assert_eq!(
        store
            .get_action_receipt(PLUGIN_ID, "act-replay-1")
            .unwrap()
            .unwrap()
            .outcome,
        store::plugins::PluginActionOutcome::Applied
    );
    let three = drain_pending_actions(&env.state, PLUGIN_ID).await.unwrap();
    assert_eq!(three, 0);
    env.state.plugins().process_supervisor().stop_all().await;
}

async fn df_emit(env: &ProxyEnv, action: Value) {
    let (st, _, _) = env
        .send_raw(
            Request::post(format!(
                "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/enqueue-action"
            ))
            .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
            .header("content-type", "application/json")
            .body(Body::from(action.to_string()))
            .unwrap(),
        )
        .await;
    assert!(st.is_success());
    assert_eq!(
        api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn review_df_refresh_replay() {
    let env = ProxyEnv::new().await;
    let root = env.dir.path().join("library");
    let show = root.join("Series");
    std::fs::create_dir_all(&show).unwrap();
    let store = env.state.store();
    let lib = store
        .create_library(
            MediaKind::Tv,
            "Test",
            &[root.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap();
    env.install_with_refresh_grant(true).await;
    let db = rusqlite::Connection::open(store.data_dir().join("app.db")).unwrap();
    db.execute_batch("CREATE TRIGGER fail_df BEFORE INSERT ON plugin_action_receipts WHEN NEW.action_id='df-replay' BEGIN SELECT RAISE(ABORT,'injected IO failure'); END;").unwrap();
    df_emit(
        &env,
        json!({"action_id":"df-replay","kind":"library_refresh","paths":[show.join("Movie.strm")]}),
    )
    .await;
    assert!(
        store
            .get_action_receipt(PLUGIN_ID, "df-replay")
            .unwrap()
            .is_none()
    );
    let initial = store.scan_operations_for_library(&lib.id).unwrap();
    assert_eq!(initial.len(), 1);
    db.execute_batch("DROP TRIGGER fail_df").unwrap();
    assert_eq!(
        api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
            .await
            .unwrap(),
        1
    );
    let after = store.scan_operations_for_library(&lib.id).unwrap();
    let receipt = store
        .get_action_receipt(PLUGIN_ID, "df-replay")
        .unwrap()
        .unwrap();
    env.state.plugins().process_supervisor().stop_all().await;
    assert_eq!(
        receipt.outcome,
        store::plugins::PluginActionOutcome::Applied
    );
    assert_eq!((after.len(), after[0].dirty_rev), (1, initial[0].dirty_rev));
}

#[tokio::test]
async fn review_df_refresh_selected_root() {
    let env = ProxyEnv::new().await;
    let a = env.dir.path().join("root-a");
    let b = env.dir.path().join("root-b");
    for root in [&a, &b] {
        std::fs::create_dir_all(root).unwrap();
    }
    let store = env.state.store();
    let lib = store
        .create_library(
            MediaKind::Tv,
            "Test",
            &[a.to_str().unwrap(), b.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap();
    let b_id = store
        .list_library_roots()
        .unwrap()
        .into_iter()
        .find(|r| r.path == b)
        .unwrap()
        .id;
    env.install_with_refresh_grant(true).await;
    df_emit(
        &env,
        json!({"action_id":"df-root","kind":"library_refresh","library_id":lib.id,"root_id":b_id}),
    )
    .await;
    let scans = store.scan_operations_for_library(&lib.id).unwrap();
    let receipt = store
        .get_action_receipt(PLUGIN_ID, "df-root")
        .unwrap()
        .unwrap();
    env.state.plugins().process_supervisor().stop_all().await;
    assert_eq!(
        receipt.outcome,
        store::plugins::PluginActionOutcome::Applied
    );
    assert_eq!(
        (scans[0].is_full_scope(), scans[0].targets.clone()),
        (false, vec![b])
    );
}

#[tokio::test]
async fn review_df_two_roots_event() {
    let env = ProxyEnv::new().await;
    let a = env.dir.path().join("root-a");
    let b = env.dir.path().join("root-b");
    for root in [&a, &b] {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(root.join("Demo.mkv"), root.to_str().unwrap()).unwrap();
    }
    let store = env.state.store();
    let lib = store
        .create_library(
            MediaKind::Movie,
            "Test",
            &[a.to_str().unwrap(), b.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap();
    let b_id = store
        .list_library_roots()
        .unwrap()
        .into_iter()
        .find(|r| r.path == b)
        .unwrap()
        .id;
    env.install_with_refresh_grant(true).await;
    let media_id = domain::MediaId::new();
    let make_transfer_ev =
        |id: &str, lib: &str, rel: &str, ts: i64| store::plugin_events::EmitOutboxEventInput {
            event_id: id.into(),
            schema_version: 1,
            event_domain: "transfer".into(),
            event_kind: "transfer.completed".into(),
            entity_type: "media".into(),
            entity_id: media_id.to_string(),
            entity_sequence: None,
            entity_revision: 1,
            cause_id: format!("transfer:{id}"),
            subject: "system".into(),
            site_id: None,
            subscribe_id: None,
            library_id: Some(lib.into()),
            handles_json: serde_json::to_string(&[media_id.to_string()]).unwrap(),
            payload_json: json!({
                "media_id": media_id.to_string(),
                "library_id": lib,
                "relative_path": rel, "root_id": b_id,
                "file_count": 1,
                "total_bytes": 100,
                "is_strm": false,
            })
            .to_string(),
            occurred_at: ts,
            created_at: ts,
        };
    let ev_a = make_transfer_ev("evt-df", &lib.id, "Demo.mkv", 1_700_000_000_000);
    store
        .emit_outbox_event(store::plugin_events::OutboxDb::Library, &ev_a)
        .unwrap();
    let _ = api::drain_plugin_events_for_test(&env.state, 1_700_000_000_100).await;
    let _ = api::drain_plugin_events_for_test(&env.state, 1_700_000_000_200).await;

    let (_, _, bevents) = env
        .send_raw(
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/events"
                ))
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .body(Body::empty())
                .expect("events"),
        )
        .await;
    let events_val: Value = serde_json::from_slice(&bevents).expect("events json");
    let events_arr = events_val.as_array().expect("events array");
    env.state.plugins().process_supervisor().stop_all().await;
    let event = events_arr
        .iter()
        .find(|v| v["event_id"] == "evt-df")
        .unwrap();
    assert_eq!(event["local_path"], json!(b.join("Demo.mkv")));
    assert_eq!(event["root_id"], b_id);
}

#[tokio::test]
async fn root_refresh_matrix_and_replay_isolation() {
    let env = ProxyEnv::new().await;
    let a = env.dir.path().join("root-a");
    let b = env.dir.path().join("root-b");
    let show_b = b.join("ShowB");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&show_b).unwrap();
    let store = env.state.store();
    let lib = store
        .create_library(
            MediaKind::Tv,
            "Matrix",
            &[a.to_str().unwrap(), b.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap();
    let b_id = store
        .list_library_roots()
        .unwrap()
        .into_iter()
        .find(|r| r.path == b)
        .unwrap()
        .id;
    env.install_with_refresh_grant(true).await;

    // 1. Contradictory combinations must be rejected.
    df_emit(
        &env,
        json!({
            "action_id": "bad-both",
            "kind": "library_refresh",
            "library_id": lib.id,
            "paths": [show_b.join("Ep.strm")]
        }),
    )
    .await;
    df_emit(
        &env,
        json!({
            "action_id": "bad-root-only",
            "kind": "library_refresh",
            "root_id": b_id
        }),
    )
    .await;
    assert_eq!(
        store
            .get_action_receipt(PLUGIN_ID, "bad-both")
            .unwrap()
            .unwrap()
            .outcome,
        store::plugins::PluginActionOutcome::Rejected
    );
    assert_eq!(
        store
            .get_action_receipt(PLUGIN_ID, "bad-root-only")
            .unwrap()
            .unwrap()
            .outcome,
        store::plugins::PluginActionOutcome::Rejected
    );

    // 2. Replaying same action_id while an active scan exists preserves dirty_rev.
    df_emit(
        &env,
        json!({
            "action_id": "replay-active",
            "kind": "library_refresh",
            "library_id": lib.id,
            "root_id": b_id
        }),
    )
    .await;
    let first = store.scan_operations_for_library(&lib.id).unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].targets, vec![b.clone()]);
    let replay_res = env
        .state
        .scan_coordinator
        .enqueue_plugin_refresh_once(
            &env.state,
            PLUGIN_ID,
            "replay-active",
            &lib.id,
            vec![b.clone()],
        )
        .unwrap();
    assert!(matches!(
        replay_res,
        store::PluginScanAcceptanceResult::Replayed(_)
    ));
    let after_replay = store.scan_operations_for_library(&lib.id).unwrap();
    assert_eq!(after_replay.len(), 1);
    assert_eq!(after_replay[0].dirty_rev, first[0].dirty_rev);

    // 3. Same action_id with different target digest returns Conflict.
    let conflict_res = env
        .state
        .scan_coordinator
        .enqueue_plugin_refresh_once(
            &env.state,
            PLUGIN_ID,
            "replay-active",
            &lib.id,
            vec![a.clone()],
        )
        .unwrap();
    assert!(matches!(
        conflict_res,
        store::PluginScanAcceptanceResult::Conflict
    ));

    // 4. Offline selected root_id must remain unacked instead of widening to full scan.
    let moved_b = env.dir.path().join("root-b-moved");
    std::fs::rename(&b, &moved_b).unwrap();
    df_emit(
        &env,
        json!({
            "action_id": "offline-root-only",
            "kind": "library_refresh",
            "library_id": lib.id,
            "root_id": b_id
        }),
    )
    .await;
    assert!(
        store
            .get_action_receipt(PLUGIN_ID, "offline-root-only")
            .unwrap()
            .is_none()
    );
    std::fs::rename(&moved_b, &b).unwrap();
    env.state.plugins().process_supervisor().stop_all().await;
}

#[tokio::test]
async fn rescanned_upload_action_missing_identity_rejected() {
    let env = ProxyEnv::new().await;
    let root = env.dir.path().join("movies");
    std::fs::create_dir_all(&root).unwrap();
    let lib = env
        .state
        .store()
        .create_library(
            MediaKind::Movie,
            "Movies",
            &[root.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap();
    env.install_with_refresh_grant(true).await;
    // Note: proxy fixture install grants replace-with-strm? Only grant check or missing-identity check matters.
    df_emit(
        &env,
        json!({
            "action_id": "missing-ident",
            "kind": "replace_with_strm",
            "library_id": lib.id,
            "relative_path": "Movie.mkv",
            "strm_url": "https://example.invalid/play",
            "delete_local": true
        }),
    )
    .await;
    assert_eq!(
        env.state
            .store()
            .get_action_receipt(PLUGIN_ID, "missing-ident")
            .unwrap()
            .unwrap()
            .outcome,
        store::plugins::PluginActionOutcome::Rejected
    );
    env.state.plugins().process_supervisor().stop_all().await;
}

#[tokio::test]
async fn process_proxy_write_gate_body_limit_and_missing_status() {
    let env = ProxyEnv::new().await;

    // Missing plugin status must return 404 plugin.missing instead of 200 OK.
    let (st_missing, _, body_missing) = env
        .send_raw(
            Request::builder()
                .method("GET")
                .uri("/api/v1/plugins/nonexistent.plugin/process/status")
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(
        st_missing,
        StatusCode::NOT_FOUND,
        "{}",
        String::from_utf8_lossy(&body_missing)
    );
    let miss_json: Value = serde_json::from_slice(&body_missing).unwrap();
    assert_eq!(miss_json["error"]["code"], "plugin.missing");

    env.install_grant_and_enable().await;

    // Oversized Content-Length (> 64 MiB) must be rejected with 413 before reaching UDS.
    let (st_big, _, body_big) = env
        .send_raw(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/plugins/{PLUGIN_ID}/endpoints/admin/echo"))
                .header("authorization", format!("Bearer {}", env.member_token))
                .header(header::CONTENT_LENGTH, (64 * 1024 * 1024 + 1).to_string())
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(
        st_big,
        StatusCode::PAYLOAD_TOO_LARGE,
        "{}",
        String::from_utf8_lossy(&body_big)
    );

    // Closed maintenance write gate returns 503 for mutating POST while GET stays allowed.
    let write_gate = env.state.write_gate();
    let _gate = write_gate.close();
    let (st_post, _, body_post) = env
        .send_raw(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/plugins/{PLUGIN_ID}/endpoints/admin/echo"))
                .header("authorization", format!("Bearer {}", env.member_token))
                .body(Body::from("x"))
                .unwrap(),
        )
        .await;
    assert_eq!(
        st_post,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        String::from_utf8_lossy(&body_post)
    );
    let (st_get, _, _) = env
        .send_raw(
            Request::builder()
                .method("GET")
                .uri(format!("/api/v1/plugins/{PLUGIN_ID}/endpoints/admin/echo"))
                .header("authorization", format!("Bearer {}", env.member_token))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(st_get, StatusCode::OK);
    drop(_gate);

    env.state.plugins().process_supervisor().stop_all().await;
}

#[tokio::test]
async fn process_proxy_enforces_endpoint_capabilities() {
    let env = ProxyEnv::new().await;
    let platform = current_host_platform().expect("supported platform");
    let bin_bytes = std::fs::read(fixture_binary_path()).unwrap();
    let bin_sha = sha256_hex(&bin_bytes);
    let bin_entry = format!("bin/process-fixture-{platform}");
    let manifest = format!(
        r#"manifest_version = 1
id = "{PLUGIN_ID}"
name = "Process Proxy Cap Fixture"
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
permissions = ["read:library", "endpoints"]

[[components.endpoints]]
id = "echo"
method = "GET"
path = "/admin/*"
auth = "user"
input_schema = "{{}}"
capabilities = ["read:library"]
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
    let pkg = build_deterministic_cmplugin_zip(&entries).unwrap();
    let (sr, br) = env
        .post_json(
            "/api/v1/plugin-reauth",
            "\"0\"",
            json!({ "password": ADMIN_PASS, "purpose": "plugin:upload" }),
        )
        .await;
    assert_eq!(sr, StatusCode::OK, "{br:?}");
    let tok = br["data"]["reauth_token"].as_str().unwrap();
    let uid = Uuid::new_v4().to_string();
    let bd = "----CapBoundary";
    let mut raw = Vec::new();
    for (name, fname, data) in [
        ("upload_id", None, uid.as_bytes()),
        ("file", Some("cap.cmplugin"), pkg.as_slice()),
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
    let (su, _, bu) = env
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
                .unwrap(),
        )
        .await;
    assert_eq!(su, StatusCode::CREATED, "{}", String::from_utf8_lossy(&bu));
    let (_, bp) = env
        .post_json(
            "/api/v1/plugin-installations/prepare",
            "\"0\"",
            json!({ "upload_id": uid }),
        )
        .await;
    let p = &bp["data"]["result"];
    // Deliberately omit `read:library` grant (not granting it).
    let (si, bi) = env
        .post_json(
            "/api/v1/plugin-installations",
            "\"0\"",
            json!({
                "preparation_id": p["preparation_id"],
                "consent_token": p["consent_token"],
                "grants": [{ "capability": "endpoints", "scope": "Global", "sensitive": false }],
            }),
        )
        .await;
    assert_eq!(si, StatusCode::ACCEPTED, "{bi:?}");
    let (_, _, det_bytes) = env
        .send_raw(
            Request::builder()
                .method("GET")
                .uri(format!("/api/v1/plugins/{PLUGIN_ID}"))
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    let det: Value = serde_json::from_slice(&det_bytes).unwrap();
    let rev = det["data"]["revision"].as_i64().unwrap();
    let pkg_hash = det["data"]["package_hash"].as_str().unwrap();
    let rtok = env
        .post_json(
            "/api/v1/plugin-reauth",
            "\"0\"",
            json!({ "password": ADMIN_PASS, "purpose": "plugin-process-trust" }),
        )
        .await
        .1["data"]["reauth_token"]
        .as_str()
        .unwrap()
        .to_string();
    let (sg, bg) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/process-trust/grant"),
            "\"0\"",
            json!({
                "expected_revision": 0,
                "reauth_token": rtok,
                "package_sha256": pkg_hash,
                "binary_sha256": bin_sha,
            }),
        )
        .await;
    assert_eq!(sg, StatusCode::OK, "{bg:?}");
    let (se, be) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/enable"),
            &format!("\"{rev}\""),
            json!({}),
        )
        .await;
    assert_eq!(se, StatusCode::ACCEPTED, "{be:?}");
    let (st_ep, _, body_ep) = env
        .send_raw(
            Request::builder()
                .method("GET")
                .uri(format!("/api/v1/plugins/{PLUGIN_ID}/endpoints/admin/echo"))
                .header("authorization", format!("Bearer {}", env.member_token))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(
        st_ep,
        StatusCode::FORBIDDEN,
        "{}",
        String::from_utf8_lossy(&body_ep)
    );
    let ej: Value = serde_json::from_slice(&body_ep).unwrap();
    assert_eq!(ej["error"]["code"], "plugin.permission_denied");
    env.state.plugins().process_supervisor().stop_all().await;
}

#[tokio::test]
async fn review_976_replay_after_delete() {
    let env = ProxyEnv::new().await;
    let root = env.dir.path().join("library");
    let show = root.join("Series");
    std::fs::create_dir_all(&show).unwrap();
    let store = env.state.store();
    let lib = store
        .create_library(
            MediaKind::Tv,
            "Test",
            &[root.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap();
    env.install_with_refresh_grant(true).await;
    let db = rusqlite::Connection::open(store.data_dir().join("app.db")).unwrap();
    db.execute_batch("CREATE TRIGGER fail_df BEFORE INSERT ON plugin_action_receipts WHEN NEW.action_id='df-replay' BEGIN SELECT RAISE(ABORT,'injected IO failure'); END;").unwrap();
    df_emit(
        &env,
        json!({"action_id":"df-replay","kind":"library_refresh","paths":[show.join("Movie.strm")]}),
    )
    .await;
    assert!(
        store
            .get_action_receipt(PLUGIN_ID, "df-replay")
            .unwrap()
            .is_none()
    );
    let initial = store.scan_operations_for_library(&lib.id).unwrap();
    assert_eq!(initial.len(), 1);
    std::fs::remove_dir(&show).unwrap();
    db.execute_batch("DROP TRIGGER fail_df").unwrap();
    assert_eq!(
        api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
            .await
            .unwrap(),
        1
    );
    let after = store.scan_operations_for_library(&lib.id).unwrap();
    let receipt = store
        .get_action_receipt(PLUGIN_ID, "df-replay")
        .unwrap()
        .unwrap();
    env.state.plugins().process_supervisor().stop_all().await;
    assert_eq!(
        receipt.outcome,
        store::plugins::PluginActionOutcome::Applied,
        "{:?}",
        receipt.detail
    );
    assert_eq!((after.len(), after[0].dirty_rev), (1, initial[0].dirty_rev));
}

#[tokio::test]
async fn review_976_offline_queue() {
    use api::plugins::process::action_consumer::drain_pending_actions;
    let env = ProxyEnv::new().await;
    let offline = env.dir.path().join("offline");
    let online = env.dir.path().join("online");
    std::fs::create_dir_all(&offline).unwrap();
    std::fs::create_dir_all(&online).unwrap();
    let store = env.state.store();
    let lib = store
        .create_library(
            MediaKind::Tv,
            "Mixed",
            &[offline.to_str().unwrap(), online.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap();
    env.install_with_refresh_grant(true).await;
    std::fs::remove_dir(&offline).unwrap();
    for n in 0..=50 {
        let path = if n == 50 { &online } else { &offline };
        let action = json!({"kind":"library_refresh", "action_id":format!("queued-{n}"),
            "paths":[path.join(format!("show-{n}.strm"))]});
        let (st, _, _) = env
            .send_raw(
                Request::post(format!(
                    "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/enqueue-action"
                ))
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .header("content-type", "application/json")
                .body(Body::from(action.to_string()))
                .unwrap(),
            )
            .await;
        assert!(st.is_success());
    }
    for _ in 0..3 {
        drain_pending_actions(&env.state, PLUGIN_ID).await.unwrap();
    }
    let ready = store.get_action_receipt(PLUGIN_ID, "queued-50").unwrap();
    let blocked = store.get_action_receipt(PLUGIN_ID, "queued-0").unwrap();
    let scans = store.scan_operations_for_library(&lib.id).unwrap();
    env.state.plugins().process_supervisor().stop_all().await;
    assert!(blocked.is_none());
    assert_eq!(
        (ready.map(|r| r.outcome), scans.len()),
        (Some(store::plugins::PluginActionOutcome::Applied), 1)
    );
}

#[tokio::test]
async fn review_976_refresh_conflict_and_multi_lib_rollback_controls() {
    let env = ProxyEnv::new().await;
    let root_a = env.dir.path().join("lib-a");
    let root_b = env.dir.path().join("lib-b");
    std::fs::create_dir_all(&root_a).unwrap();
    std::fs::create_dir_all(&root_b).unwrap();
    let store = env.state.store();
    let lib_a = store
        .create_library(
            MediaKind::Tv,
            "A",
            &[root_a.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap();
    let lib_b = store
        .create_library(
            MediaKind::Tv,
            "B",
            &[root_b.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap();
    env.install_with_refresh_grant(true).await;

    // Different original path for same action_id must conflict even if resolved dir matches.
    df_emit(
        &env,
        json!({"action_id":"df-diff-path","kind":"library_refresh","paths":[root_a.join("one.strm")]}),
    )
    .await;
    let r1 = store
        .get_action_receipt(PLUGIN_ID, "df-diff-path")
        .unwrap()
        .unwrap();
    assert_eq!(r1.outcome, store::plugins::PluginActionOutcome::Applied);
    let conflict = env
        .state
        .scan_coordinator
        .enqueue_plugin_refresh_action(
            &env.state,
            PLUGIN_ID,
            "df-diff-path",
            "0000000000000000000000000000000000000000000000000000000000000000",
            vec![api::scan_operations::PluginRefreshLibraryTarget {
                library_id: lib_a.id.clone(),
                root_id: None,
                targets: vec![root_a.clone()],
            }],
        )
        .unwrap();
    assert!(matches!(
        conflict,
        store::PluginRefreshActionOutcome::Conflict
    ));

    // Multi-library atomic rollback when second library is deleting.
    let before_a = store.scan_operations_for_library(&lib_a.id).unwrap().len();
    store.begin_library_removal(&lib_b.id).unwrap();
    let multi = env.state.scan_coordinator.enqueue_plugin_refresh_action(
        &env.state,
        PLUGIN_ID,
        "df-multi-rollback",
        "1111111111111111111111111111111111111111111111111111111111111111",
        vec![
            api::scan_operations::PluginRefreshLibraryTarget {
                library_id: lib_a.id.clone(),
                root_id: None,
                targets: vec![root_a.clone()],
            },
            api::scan_operations::PluginRefreshLibraryTarget {
                library_id: lib_b.id.clone(),
                root_id: None,
                targets: vec![root_b.clone()],
            },
        ],
    );
    assert!(multi.is_err());
    assert_eq!(
        store.scan_operations_for_library(&lib_a.id).unwrap().len(),
        before_a
    );
    assert!(
        store
            .get_plugin_refresh_action(PLUGIN_ID, "df-multi-rollback")
            .unwrap()
            .is_none()
    );
    env.state.plugins().process_supervisor().stop_all().await;
}

#[tokio::test]
async fn review_5ea_ack_id() {
    let env = ProxyEnv::new().await;
    env.install_with_refresh_grant(true).await;
    let id = "batch 2";
    df_emit(
        &env,
        json!({"action_id":id,"kind":"library_refresh","paths":["/unmatched/series-a"]}),
    )
    .await;
    let receipt = env
        .state
        .store()
        .get_action_receipt(PLUGIN_ID, id)
        .unwrap()
        .unwrap();
    assert_eq!(
        receipt.outcome,
        store::plugins::PluginActionOutcome::Applied
    );
    let pending =
        api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
            .await
            .unwrap();
    env.state.plugins().process_supervisor().stop_all().await;
    assert_eq!(pending, 0, "accepted action still pending after Ack");
}

#[tokio::test]
async fn review_5ea_refresh_write_retry() {
    let env = ProxyEnv::new().await;
    let root = env.dir.path().join("library");
    let show = root.join("Series");
    std::fs::create_dir_all(&show).unwrap();
    let store = env.state.store();
    let lib = store
        .create_library(
            MediaKind::Tv,
            "Test",
            &[root.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap();
    env.install_with_refresh_grant(true).await;
    let db = rusqlite::Connection::open(store.data_dir().join("library.db")).unwrap();
    db.execute_batch("CREATE TRIGGER fail_df BEFORE INSERT ON plugin_refresh_actions WHEN NEW.action_id='df-replay' BEGIN SELECT RAISE(ABORT,'injected IO failure'); END;").unwrap();
    df_emit(
        &env,
        json!({"action_id":"df-replay","kind":"library_refresh","paths":[show.join("Movie.strm")]}),
    )
    .await;
    let initial = store.get_action_receipt(PLUGIN_ID, "df-replay").unwrap();
    assert!(
        store
            .scan_operations_for_library(&lib.id)
            .unwrap()
            .is_empty()
    );
    db.execute_batch("DROP TRIGGER fail_df").unwrap();
    let _ = api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
        .await
        .unwrap();
    let receipt = store.get_action_receipt(PLUGIN_ID, "df-replay").unwrap();
    let scans = store.scan_operations_for_library(&lib.id).unwrap();
    env.state.plugins().process_supervisor().stop_all().await;
    assert_eq!(
        (initial.is_none(), receipt.map(|r| r.outcome), scans.len()),
        (true, Some(store::plugins::PluginActionOutcome::Applied), 1),
        "initial={initial:?}"
    );
}

#[tokio::test]
async fn review_5ea_ack_id_controls() {
    let env = ProxyEnv::new().await;
    env.install_with_refresh_grant(true).await;

    // Invalid IDs are rejected before entering the pending queue.
    for bad in ["", "..", "bad\nid"] {
        let (st, _, _) = env
            .send_raw(
                Request::post(format!(
                    "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/enqueue-action"
                ))
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"action_id":bad,"kind":"library_refresh","paths":["/unmatched/x"]})
                        .to_string(),
                ))
                .unwrap(),
            )
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "bad id={bad:?}");
    }

    // Valid tricky IDs including non-ASCII, `%`, `"a%20b"` alongside `"a b"`, and `/`.
    let ids = ["批次 2", "100%", "a%20b", "a b", "dir/leaf"];
    for id in ids {
        let (st, _, _) = env
            .send_raw(
                Request::post(format!(
                    "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/enqueue-action"
                ))
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"action_id":id,"kind":"library_refresh","paths":["/unmatched/s"]})
                        .to_string(),
                ))
                .unwrap(),
            )
            .await;
        assert!(st.is_success(), "id={id:?} status={st}");
    }
    let drained =
        api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
            .await
            .unwrap();
    assert_eq!(drained, ids.len());
    for id in ids {
        let receipt = env
            .state
            .store()
            .get_action_receipt(PLUGIN_ID, id)
            .unwrap()
            .unwrap();
        assert_eq!(
            receipt.outcome,
            store::plugins::PluginActionOutcome::Applied,
            "id={id:?}"
        );
    }
    let second =
        api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
            .await
            .unwrap();
    env.state.plugins().process_supervisor().stop_all().await;
    assert_eq!(second, 0, "all tricky IDs must be acked on first drain");
}

#[tokio::test]
async fn review_5ea_refresh_write_retry_controls() {
    let env = ProxyEnv::new().await;
    let root_a = env.dir.path().join("lib-a");
    let root_b = env.dir.path().join("lib-b");
    std::fs::create_dir_all(&root_a).unwrap();
    std::fs::create_dir_all(&root_b).unwrap();
    let store = env.state.store();
    let lib_a = store
        .create_library(
            MediaKind::Tv,
            "A",
            &[root_a.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap();
    let lib_b = store
        .create_library(
            MediaKind::Tv,
            "B",
            &[root_b.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap();
    env.install_with_refresh_grant(true).await;

    let db = rusqlite::Connection::open(store.data_dir().join("library.db")).unwrap();
    // 1. Explicit-library refresh fails on plugin_refresh_actions insert, then retries cleanly.
    db.execute_batch("CREATE TRIGGER fail_exp BEFORE INSERT ON plugin_refresh_actions WHEN NEW.action_id='df-exp-retry' BEGIN SELECT RAISE(ABORT,'injected explicit failure'); END;").unwrap();
    df_emit(
        &env,
        json!({"action_id":"df-exp-retry","kind":"library_refresh","library_id":lib_a.id.to_string()}),
    )
    .await;
    assert!(
        store
            .get_action_receipt(PLUGIN_ID, "df-exp-retry")
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .scan_operations_for_library(&lib_a.id)
            .unwrap()
            .is_empty()
    );
    db.execute_batch("DROP TRIGGER fail_exp").unwrap();
    api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
        .await
        .unwrap();
    assert_eq!(
        store
            .get_action_receipt(PLUGIN_ID, "df-exp-retry")
            .unwrap()
            .map(|r| r.outcome),
        Some(store::plugins::PluginActionOutcome::Applied)
    );
    assert_eq!(
        store.scan_operations_for_library(&lib_a.id).unwrap().len(),
        1
    );

    // 2. Multi-library refresh fails on second library scan insert: both roll back and retry once.
    let lib_b_id = lib_b.id.to_string();
    db.execute_batch(&format!(
        "CREATE TRIGGER fail_second_lib BEFORE INSERT ON scan_operations WHEN NEW.library_id='{lib_b_id}' BEGIN SELECT RAISE(ABORT,'injected second lib failure'); END;"
    ))
    .unwrap();
    df_emit(
        &env,
        json!({"action_id":"df-multi-retry","kind":"library_refresh","paths":[root_a.join("ep1.strm"), root_b.join("ep2.strm")]}),
    )
    .await;
    assert!(
        store
            .get_action_receipt(PLUGIN_ID, "df-multi-retry")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store.scan_operations_for_library(&lib_a.id).unwrap().len(),
        1
    );
    assert!(
        store
            .scan_operations_for_library(&lib_b.id)
            .unwrap()
            .is_empty()
    );
    db.execute_batch("DROP TRIGGER fail_second_lib").unwrap();
    api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
        .await
        .unwrap();
    assert_eq!(
        store
            .get_action_receipt(PLUGIN_ID, "df-multi-retry")
            .unwrap()
            .map(|r| r.outcome),
        Some(store::plugins::PluginActionOutcome::Applied)
    );
    assert_eq!(
        store.scan_operations_for_library(&lib_a.id).unwrap().len(),
        2
    );
    assert_eq!(
        store.scan_operations_for_library(&lib_b.id).unwrap().len(),
        1
    );
    env.state.plugins().process_supervisor().stop_all().await;
}

#[tokio::test]
async fn review_fcd_proxy_conflicting_action_id_interleave() {
    let env = ProxyEnv::new().await;
    let store = env.state.store();
    let root_a = env.dir.path().join("lib-a");
    let root_b = env.dir.path().join("lib-b");
    std::fs::create_dir_all(&root_a).unwrap();
    std::fs::create_dir_all(&root_b).unwrap();
    let lib_a = store
        .create_library(
            MediaKind::Tv,
            "A",
            &[root_a.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap();
    let lib_b = store
        .create_library(
            MediaKind::Tv,
            "B",
            &[root_b.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap();
    env.install_with_refresh_grant(true).await;
    let post = |payload: Value| {
        let req = Request::post(format!(
            "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/enqueue-action"
        ))
        .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
        .header("content-type", "application/json")
        .body(Body::from(payload.to_string()))
        .unwrap();
        env.send_raw(req)
    };
    let a_payload = json!({
        "action_id": "conflict-id-1", "kind": "library_refresh", "paths": [root_a.join("ep1.strm")]
    });
    let b_payload = json!({
        "action_id": "conflict-id-1", "kind": "library_refresh", "paths": [root_b.join("ep2.strm")]
    });
    let (s1, _, _) = post(a_payload.clone()).await;
    assert!(s1.is_success(), "first enqueue status={s1}");
    let (s2, _, _) = post(b_payload).await;
    assert_eq!(s2, StatusCode::CONFLICT, "conflict enqueue status={s2}");
    let drained =
        api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
            .await
            .unwrap();
    assert_eq!(drained, 1);
    assert_eq!(
        store.scan_operations_for_library(&lib_a.id).unwrap().len(),
        1
    );
    assert!(
        store
            .scan_operations_for_library(&lib_b.id)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .get_action_receipt(PLUGIN_ID, "conflict-id-1")
            .unwrap()
            .map(|r| r.outcome),
        Some(store::plugins::PluginActionOutcome::Applied)
    );
    // Replaying the exact same payload after ack must not create a second scan on lib_a.
    let (s3, _, _) = post(a_payload).await;
    assert!(s3.is_success(), "replay enqueue status={s3}");
    api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
        .await
        .unwrap();
    assert_eq!(
        store.scan_operations_for_library(&lib_a.id).unwrap().len(),
        1
    );
    env.state.plugins().process_supervisor().stop_all().await;
}

#[path = "process_plugin_proxy/f7_replay.rs"]
mod f7_replay;

#[path = "process_plugin_proxy/review_efae.rs"]
mod review_efae;
