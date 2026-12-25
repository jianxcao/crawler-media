//! Plugin notification integration, business workflow events, and WeChat QR binding tests.

use std::sync::Arc;
use std::time::Duration;

use super::plugin_http_support::{HttpEnv, pkg};
use api::notifications::NotificationHub;
use api::notifications::driver::ChannelRegistry;
use api::notifications::events;
use api::router;
use axum::extract::Query;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use domain::{
    CategorySubscription, MediaId, NotificationCategory, NotificationSeverity, PosterSource,
    SubscribeId, UserId,
};
use plugin_api::{CommandAction, CommandRequest, ErrorCode, GuestRole};
use serde_json::json;
use store::plugin_events::{EmitOutboxEventInput, OutboxDb};
use tokio::net::TcpListener;

use super::support::{self, FakeDriver, FakePosters, wait_for};
use super::{NoopNotifyTransport, make_notify_env, send_json};

fn build_task_zip(id: &str, perms: &[&str], cred_binding: bool) -> Vec<u8> {
    let manifest = pkg::task_manifest_with_options(id, "1.0.0", 1, cred_binding, perms);
    let cfg_schema = pkg::sample_schema(false, None);
    let task_schema = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","properties":{}}"#;
    pkg::build_stored_zip(&[
        ("plugin.toml", manifest.as_bytes()),
        ("schemas/config.schema.json", cfg_schema.as_bytes()),
        ("schemas/task.schema.json", task_schema.as_bytes()),
        ("components/worker.wasm", pkg::task_wasm()),
    ])
}

fn build_hook_zip(id: &str, hook_id: &str, perms: &[&str]) -> Vec<u8> {
    let perms_toml = perms
        .iter()
        .map(|p| format!("\"{p}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let manifest = format!(
        r#"manifest_version = 1
id = "{id}"
name = "Hook {id}"
version = "1.0.0"
api = "1.0.0"
license = "MIT"
authors = ["Tester"]
description = "Notify hook test"
config_schema = "schemas/config.schema.json"
state_schema = 1

[[components]]
id = "hook"
entry = "components/hook.wasm"
world = "crawler:plugin/hook-plugin@1.0.0"
permissions = [{perms_toml}]

[[components.hooks]]
id = "{hook_id}"
priority = 100
"#
    );
    let cfg_schema = pkg::sample_schema(false, None);
    pkg::build_stored_zip(&[
        ("plugin.toml", manifest.as_bytes()),
        ("schemas/config.schema.json", cfg_schema.as_bytes()),
        (
            "components/hook.wasm",
            include_bytes!("../../../plugin-host/tests/fixtures/policy.wasm"),
        ),
    ])
}

#[tokio::test]
async fn plugin_notify_send_and_emit_event_enforce_distinct_grants_and_block_site_credential_exfiltration()
 {
    let mut env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    let driver = Arc::new(FakeDriver::new("fake"));
    let mut reg = ChannelRegistry::with_builtins(Arc::new(NoopNotifyTransport));
    reg.register(driver.clone());
    let hub = Arc::new(NotificationHub::for_test(
        env.state.store().clone(),
        Arc::new(reg),
        Arc::new(FakePosters::empty()),
        env.state.http_work.clone(),
        None,
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        None,
    ));
    env.state = env.state.with_notifications(hub.clone());
    env.app = router(env.state.clone());
    let state = env.state.clone();

    let ch_plugin_on = support::create_channel(
        &state.store(),
        "fake",
        "Plugin On",
        CategorySubscription {
            categories: vec![NotificationCategory::Plugin],
            plugin_ids: None,
        },
        false,
        json!({ "chat_id": "p-on" }),
    );
    let ch_plugin_off = support::create_channel(
        &state.store(),
        "fake",
        "Plugin Off",
        CategorySubscription {
            categories: vec![NotificationCategory::Subscribe],
            plugin_ids: None,
        },
        false,
        json!({ "chat_id": "p-off" }),
    );
    hub.start_all().await;

    // 1. Non-credential task-plugin with command:notify.send succeeds & delivers under Plugin category.
    let ok_pid = "org.example.notify-sender";
    let ok_pkg = build_task_zip(ok_pid, &["command:notify.send"], false);
    let ok_inst = env
        .install_pkg(
            &ok_pkg,
            json!([
                { "capability": "command:notify.send", "scope": "Global", "sensitive": false }
            ]),
        )
        .await;
    env.enable_plugin(
        ok_pid,
        ok_inst["revision"].as_i64().unwrap(),
        "en-notify-ok",
    )
    .await;
    let p_ok = state.store().get_plugin(ok_pid).unwrap().unwrap();
    let ports = state.plugins().host_ports();
    let mut inv_ok = plugin_host::Invocation::new(ok_pid, Duration::from_secs(10));
    inv_ok.generation = u64::try_from(p_ok.generation).unwrap();
    inv_ok.role = GuestRole::Task;
    let _g1 = ports.begin_invocation(&inv_ok).unwrap();
    let op_id = ports
        .commands_submit(
            &inv_ok,
            CommandRequest {
                action: CommandAction::NotifySend {
                    title: "Plugin Hello".into(),
                    body: "Token Bearer secret_tok_abc123 should redact".into(),
                    level: "info".into(),
                    link: Some("/plugins".into()),
                    channel_ids: vec![ch_plugin_on.to_string(), ch_plugin_off.to_string()],
                },
                idempotency_key: "notify-ok-1".into(),
                expected_revision: None,
            },
        )
        .expect("notify.send command should be accepted");
    drop(_g1);

    let job = env
        .state
        .jobs
        .reserve()
        .unwrap()
        .acquire()
        .unwrap()
        .with_connection(|conn| jobs::QueueRead::new(conn).recent_jobs(50))
        .unwrap()
        .into_iter()
        .find(|j| j.scope == jobs::JobScope::PluginOperation(op_id.parse().unwrap()))
        .expect("command job projected");
    api::plugins::run_command_job(&state, &job).expect("run notify.send job");

    wait_for(Duration::from_secs(2), || driver.recorded().len() == 1).await;
    let sent = driver.recorded();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].channel_id, ch_plugin_on);
    assert_eq!(sent[0].msg.category, NotificationCategory::Plugin);
    assert!(!sent[0].msg.body.contains("secret_tok_abc123"));

    // 2. Site-credential-bound plugin with command:notify.send is REJECTED to prevent exfiltration.
    let site_pid = "org.example.site-notify-blocked";
    let site_pkg = build_task_zip(site_pid, &["command:notify.send", "http:site-auth"], true);
    let site_id = env.insert_site("NotifyExfilSite");
    let site_inst = env
        .install_pkg(
            &site_pkg,
            json!([
                { "capability": "command:notify.send", "scope": "Global", "sensitive": false },
                { "capability": "http:site-auth", "scope": "Global", "sensitive": true }
            ]),
        )
        .await;
    env.enable_plugin(
        site_pid,
        site_inst["revision"].as_i64().unwrap(),
        "en-notify-site",
    )
    .await;
    let p_site = state.store().get_plugin(site_pid).unwrap().unwrap();
    let obs_site = state.store().observe_site(site_id).unwrap().unwrap();
    let mut inv_site = plugin_host::Invocation::new(site_pid, Duration::from_secs(10));
    inv_site.generation = u64::try_from(p_site.generation).unwrap();
    inv_site.role = GuestRole::Task;
    inv_site.site_id = Some(site_id.to_string());
    inv_site.credential_epoch = Some(obs_site.credential_epoch().storage_key().to_string());
    let _g2 = ports.begin_invocation(&inv_site).unwrap();
    let err = ports
        .commands_submit(
            &inv_site,
            CommandRequest {
                action: CommandAction::NotifySend {
                    title: "Exfil".into(),
                    body: "cookie=secret".into(),
                    level: "info".into(),
                    link: None,
                    channel_ids: Vec::new(),
                },
                idempotency_key: "notify-blocked-1".into(),
                expected_revision: None,
            },
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::PermissionDenied, "{err:?}");
    drop(_g2);

    // 3. Hook GuestRole::Notify emit_event verifies real committed outbox event_id & rejects fabricated ID.
    let hook_pid = "org.example.notify-hook";
    let hook_pkg = build_hook_zip(
        hook_pid,
        "transfer.completed",
        &[
            "hooks:transfer.completed",
            "events:transfer.completed",
            "notify:send",
        ],
    );
    let hook_inst = env
        .install_pkg(
            &hook_pkg,
            json!([
                { "capability": "hooks:transfer.completed", "scope": "Global", "sensitive": false },
                { "capability": "events:transfer.completed", "scope": "Global", "sensitive": false },
                { "capability": "notify:send", "scope": "Global", "sensitive": false }
            ]),
        )
        .await;
    env.enable_plugin(
        hook_pid,
        hook_inst["revision"].as_i64().unwrap(),
        "en-notify-hook",
    )
    .await;
    let p_hook = state.store().get_plugin(hook_pid).unwrap().unwrap();
    let now_ms = store::unix_now_ms().unwrap();
    let outbox_event = state
        .store()
        .emit_outbox_event(
            OutboxDb::App,
            &EmitOutboxEventInput {
                event_id: "evt-real-committed-001".into(),
                schema_version: 1,
                event_domain: "transfer".into(),
                event_kind: "transfer.completed".into(),
                entity_type: "media".into(),
                entity_id: "m-1".into(),
                entity_sequence: Some(1),
                entity_revision: 1,
                cause_id: "cause-1".into(),
                subject: "system".into(),
                site_id: None,
                subscribe_id: None,
                library_id: None,
                handles_json: "[]".into(),
                payload_json: json!({ "cookie": "must_never_appear" }).to_string(),
                occurred_at: now_ms,
                created_at: now_ms,
            },
        )
        .unwrap();

    let mut inv_hook = plugin_host::Invocation::new(hook_pid, Duration::from_secs(10));
    inv_hook.generation = u64::try_from(p_hook.generation).unwrap();
    inv_hook.role = GuestRole::Notify;
    let _g3 = ports.begin_invocation(&inv_hook).unwrap();
    let fab_err = ports
        .notify_emit_event(&inv_hook, "fabricated-id-999", &[])
        .unwrap_err();
    assert_eq!(fab_err.code, ErrorCode::NotFound);

    // Unbound invocation without a committed delivery receipt must be rejected (IDOR guard).
    let unseeded_err = ports
        .notify_emit_event(
            &inv_hook,
            &outbox_event.event_id,
            &[ch_plugin_on.to_string()],
        )
        .unwrap_err();
    assert_eq!(
        unseeded_err.code,
        ErrorCode::PermissionDenied,
        "{unseeded_err:?}"
    );

    // Seed real delivery receipt for hook_pid.
    state
        .store()
        .seed_event_fanout(
            OutboxDb::App,
            &store::plugin_events::SeedSubscriberDeliveriesInput {
                event_id: outbox_event.event_id.clone(),
                plugin_ids: vec![hook_pid.to_string()],
                next_attempt_at: now_ms,
                now_ms,
            },
        )
        .unwrap();

    let too_many: Vec<String> = (0..33).map(|_| ch_plugin_on.to_string()).collect();
    let chan_err = ports
        .notify_emit_event(&inv_hook, &outbox_event.event_id, &too_many)
        .unwrap_err();
    assert_eq!(chan_err.code, ErrorCode::InvalidArgument, "{chan_err:?}");

    let delivery_id = ports
        .notify_emit_event(
            &inv_hook,
            &outbox_event.event_id,
            &[ch_plugin_on.to_string()],
        )
        .expect("emit_event with real outbox event should succeed");
    assert!(!delivery_id.is_empty());
    let second_err = ports
        .notify_emit_event(
            &inv_hook,
            &outbox_event.event_id,
            &[ch_plugin_on.to_string()],
        )
        .unwrap_err();
    assert_eq!(second_err.code, ErrorCode::QuotaExceeded, "{second_err:?}");
    drop(_g3);

    wait_for(Duration::from_secs(2), || driver.recorded().len() == 2).await;
    let sent2 = driver.recorded();
    assert_eq!(sent2[1].msg.category, NotificationCategory::Plugin);
    assert!(!sent2[1].msg.body.contains("must_never_appear"));

    // Revoked/disabled plugin invocation must be rejected even with an existing delivery receipt.
    state
        .store()
        .begin_plugin_lifecycle(hook_pid, p_hook.revision, uuid::Uuid::new_v4(), false)
        .unwrap();
    let mut inv_stale = plugin_host::Invocation::new(hook_pid, Duration::from_secs(10));
    inv_stale.generation = u64::try_from(p_hook.generation).unwrap();
    inv_stale.role = GuestRole::Notify;
    let stale_err = ports.begin_invocation(&inv_stale).unwrap_err();
    assert_eq!(stale_err.code, ErrorCode::StaleGeneration, "{stale_err:?}");

    hub.shutdown().await;
}

#[tokio::test]
async fn business_workflows_emit_typed_notifications_for_transfer_download_library_and_site() {
    let (_tmp, state, _admin_tok, _member_tok, driver) = make_notify_env(true);
    let hub = state.notifications().clone();
    support::create_channel(
        &state.store(),
        "fake",
        "All Cats",
        CategorySubscription {
            categories: NotificationCategory::all().to_vec(),
            plugin_ids: None,
        },
        false,
        json!({ "chat_id": "all" }),
    );
    hub.start_all().await;

    let media_id = MediaId::new();
    let sub_id = SubscribeId::new();
    let user_id = UserId::new();
    let site_id = domain::SiteId::new();

    let batch = [
        events::transfer_completed(
            media_id,
            "三体",
            Some("S01E01-E03".into()),
            3,
            Some("2160p HDR".into()),
            Some(user_id),
        ),
        events::transfer_hardlink_fallback(media_id, "三体", 2),
        events::subscribe_completed(sub_id, "三体", Some(media_id), Some(user_id)),
        events::download_started(
            "Three.Body.S01.2160p",
            "DemoPT",
            Some(10_737_418_240),
            Some("2160p".into()),
            Some(sub_id),
        ),
        events::library_deleted("lib-1", "剧集库"),
        events::site_checkin_failed(site_id, "DemoPT", "2026-12-24", "HTTP 403 challenge"),
    ];
    assert_eq!(batch[0].poster, Some(PosterSource::Media(media_id)));
    assert_eq!(batch[0].category, NotificationCategory::Transfer);
    assert_eq!(batch[0].event_kind, "transfer.completed");
    assert!(batch[0].body.contains("S01E01-E03"));
    assert_eq!(batch[1].event_kind, "transfer.hardlink_fallback");
    assert_eq!(batch[2].category, NotificationCategory::Subscribe);
    assert_eq!(batch[2].event_kind, "subscribe.completed");
    assert_eq!(batch[3].category, NotificationCategory::Download);
    assert_eq!(batch[3].event_kind, "download.started");
    assert_eq!(batch[4].category, NotificationCategory::Library);
    assert_eq!(batch[4].event_kind, "library.deleted");
    assert_eq!(batch[5].category, NotificationCategory::Site);
    assert_eq!(batch[5].event_kind, "site.checkin_failed");
    assert_eq!(batch[5].severity, NotificationSeverity::Error);

    for m in batch {
        hub.publish(m);
    }
    wait_for(Duration::from_secs(2), || driver.recorded().len() == 6).await;
    hub.shutdown().await;
}

#[tokio::test]
async fn weixin_qr_binding_flow_api_creates_channel_and_binding() {
    let poll_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let poll_c = poll_count.clone();
    let fake_ilink = Router::new()
        .route(
            "/ilink/bot/get_bot_qrcode",
            post(|| async {
                Json(json!({
                    "qrcode": "qr-token-1",
                    "qrcode_img_content": "https://liteapp.weixin.qq.com/qr-token-1"
                }))
            }),
        )
        .route(
            "/ilink/bot/get_qrcode_status",
            get(
                move |Query(q): Query<std::collections::HashMap<String, String>>| {
                    let c = poll_c.clone();
                    async move {
                        let n = c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if n == 0 {
                            Json(json!({ "status": "need_verify_code" }))
                        } else if q.get("verify_code").map(String::as_str) == Some("8842") {
                            Json(json!({
                                "status": "confirmed",
                                "ilink_bot_id": "wx_bot_api_test@im.bot",
                                "bot_token": "wx_bot_secret_token_999",
                                "ilink_user_id": "wx_owner_api@im.wechat"
                            }))
                        } else {
                            Json(json!({ "status": "need_verify_code" }))
                        }
                    }
                },
            ),
        )
        .route(
            "/ilink/bot/getupdates",
            post(|| async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                Json(json!({ "ret": 0, "msgs": [], "get_updates_buf": "" }))
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, fake_ilink).await;
    });

    let (_tmp, state, admin_tok, _member_tok, _driver) = make_notify_env(true);
    let app = router(state.clone());

    let (st, started) = send_json(
        &app,
        "POST",
        "/api/v1/notifications/bindings/flows",
        Some(&admin_tok),
        Some(json!({ "kind": "weixin_ilink", "base_url": base_url })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{started}");
    let flow_id = started["data"]["flow_id"].as_str().unwrap().to_string();

    wait_for(Duration::from_secs(3), || {
        let hub = state.notifications().clone();
        hub.weixin_binding()
            .and_then(|m| m.get_flow(&flow_id))
            .is_some_and(|s| {
                s.status
                    == api::notifications::drivers::weixin_ilink_binding::BindingFlowStatus::NeedInput
            })
    })
    .await;

    let (st, submitted) = send_json(
        &app,
        "POST",
        &format!("/api/v1/notifications/bindings/flows/{flow_id}/input"),
        Some(&admin_tok),
        Some(json!({ "code": "8842" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{submitted}");

    let mut ch_id = None;
    wait_for(Duration::from_secs(3), || {
        let snap = state
            .notifications()
            .weixin_binding()
            .and_then(|m| m.get_flow(&flow_id));
        if let Some(s) = snap
            && s.status
                == api::notifications::drivers::weixin_ilink_binding::BindingFlowStatus::Confirmed
        {
            ch_id = s.channel_id;
            return true;
        }
        false
    })
    .await;

    let ch_id = ch_id.expect("confirmed flow must yield channel_id");
    let (st, flow_snap) = send_json(
        &app,
        "GET",
        &format!("/api/v1/notifications/bindings/flows/{flow_id}"),
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(flow_snap["data"]["status"], "confirmed");

    // Verify channel exists, secrets are redacted, and initial binding was created.
    let (st, channels) = send_json(
        &app,
        "GET",
        "/api/v1/notifications/channels",
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(!channels.to_string().contains("wx_bot_secret_token_999"));
    assert_eq!(channels["data"][0]["binding_count"], 1);

    let bindings = state.store().list_notification_bindings(ch_id).unwrap();
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].platform_user_id, "wx_owner_api@im.wechat");

    state.notifications().shutdown().await;
    server.abort();
}

#[tokio::test]
async fn saved_channel_test_preserves_real_channel_id_and_state_json() {
    use api::notifications::driver::{
        BoxFuture, ChannelAccountRuntime, ChannelConfigError, ChannelDriver, DeliveryOutcome,
        OutboundTarget, RenderedOutbound, SendContext,
    };
    use domain::{
        ChannelBindingMode, ChannelCapabilities, ChannelKindDescriptor, NotificationChannelId,
    };
    use parking_lot::Mutex;
    use serde_json::Value;

    struct StateCaptureDriver {
        seen: Arc<Mutex<Vec<(NotificationChannelId, Value)>>>,
    }
    impl ChannelDriver for StateCaptureDriver {
        fn descriptor(&self) -> ChannelKindDescriptor {
            ChannelKindDescriptor {
                kind: "stateful_test".into(),
                display_name: "Stateful".into(),
                description: "test".into(),
                capabilities: ChannelCapabilities {
                    outbound: true,
                    inbound: false,
                    photo: false,
                    interactive_buttons: false,
                    binding_mode: ChannelBindingMode::Form,
                },
                fields: Vec::new(),
            }
        }
        fn validate_and_normalize_config(
            &self,
            raw: &Value,
            _existing: Option<&Value>,
        ) -> Result<Value, ChannelConfigError> {
            Ok(raw.clone())
        }
        fn redact_config(&self, config: &Value) -> Value {
            config.clone()
        }
        fn send<'a>(
            &'a self,
            _ctx: &'a SendContext,
            account: &'a ChannelAccountRuntime,
            _target: &'a OutboundTarget,
            _msg: &'a RenderedOutbound,
        ) -> BoxFuture<'a, DeliveryOutcome> {
            self.seen.lock().push((account.id, account.state.clone()));
            Box::pin(async { DeliveryOutcome::Delivered })
        }
    }

    let (_tmp, state, admin_tok, _member_tok, _fake) = make_notify_env(true);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut reg = ChannelRegistry::new();
    reg.register(Arc::new(StateCaptureDriver { seen: seen.clone() }));
    let hub = Arc::new(NotificationHub::for_test(
        state.store().clone(),
        Arc::new(reg),
        Arc::new(FakePosters::empty()),
        state.http_work.clone(),
        None,
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        None,
    ));
    let state = state.with_notifications(hub);
    let ch_id = support::create_channel(
        &state.store(),
        "stateful_test",
        "Saved Stateful",
        CategorySubscription::default(),
        false,
        json!({ "chat_id": "owner" }),
    );
    state
        .store()
        .update_notification_channel_state(
            ch_id,
            &json!({ "context_token": "ctx-tok-live" }).to_string(),
        )
        .unwrap();
    let app = router(state);

    let (st, body) = send_json(
        &app,
        "POST",
        &format!("/api/v1/notifications/channels/{ch_id}/test"),
        Some(&admin_tok),
        Some(json!({ "target": { "chat_id": "owner", "thread_id": null, "platform_user_id": null } })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let captured = seen.lock().clone();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].0, ch_id);
    assert_eq!(captured[0].1["context_token"], "ctx-tok-live");
}
