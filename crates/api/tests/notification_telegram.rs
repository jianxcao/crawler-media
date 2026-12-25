//! Integration tests for the Telegram notification & interactive driver.

mod regressions {
    //! Batch 2 regression tests for Telegram optional secret clearing and redirect blocking.

    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use api::notifications::driver::{ChannelDriver, DeliveryOutcome, OutboundTarget};
    use api::notifications::drivers::telegram::TelegramDriver;
    use axum::Router;
    use axum::http::StatusCode;
    use axum::response::Response;
    use axum::routing::post;
    use domain::NotificationChannelId;
    use serde_json::json;

    use super::{make_account, make_rendered, make_send_ctx};

    #[test]
    fn telegram_clears_custom_proxy_url_on_explicit_null_and_preserves_on_blank() {
        let driver = TelegramDriver::new();
        let created = driver
            .validate_and_normalize_config(
                &json!({
                    "bot_token": "123:TOK",
                    "proxy_mode": "custom",
                    "custom_proxy_url": "socks5://127.0.0.1:7890",
                }),
                None,
            )
            .expect("created");
        assert!(created.get("custom_proxy_url").is_some());

        let preserved = driver
            .validate_and_normalize_config(
                &json!({
                    "bot_token": "",
                    "proxy_mode": "custom",
                    "custom_proxy_url": "   ",
                }),
                Some(&created),
            )
            .expect("preserved");
        assert_eq!(
            preserved["custom_proxy_url"],
            json!("socks5://127.0.0.1:7890")
        );

        let cleared = driver
            .validate_and_normalize_config(
                &json!({
                    "bot_token": "",
                    "proxy_mode": "direct",
                    "custom_proxy_url": serde_json::Value::Null,
                }),
                Some(&created),
            )
            .expect("cleared");
        assert!(
            cleared.get("custom_proxy_url").is_none(),
            "expected custom_proxy_url cleared on null, got {cleared}"
        );
    }

    #[tokio::test]
    async fn telegram_does_not_follow_http_redirects() {
        let redirect_hits = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/bot123:TOK/sendMessage",
                post(|| async {
                    Response::builder()
                        .status(StatusCode::FOUND)
                        .header("location", "/redirected")
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/redirected",
                post({
                    let redirect_hits = redirect_hits.clone();
                    move || {
                        let redirect_hits = redirect_hits.clone();
                        async move {
                            redirect_hits.fetch_add(1, Ordering::SeqCst);
                            axum::Json(json!({"ok": true, "result": {"message_id": 1}}))
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let driver = TelegramDriver::new();
        let account = make_account(
            NotificationChannelId::new(),
            json!({
                "bot_token": "123:TOK",
                "chat_id": "100",
                "api_base_url": format!("http://{addr}"),
                "proxy_mode": "direct",
            }),
            json!({}),
        );
        let out = driver
            .send(
                &make_send_ctx(),
                &account,
                &OutboundTarget {
                    chat_id: "100".to_string(),
                    thread_id: None,
                    platform_user_id: None,
                },
                &make_rendered("t", "b", None),
            )
            .await;
        assert_ne!(out, DeliveryOutcome::Delivered);
        assert_eq!(redirect_hits.load(Ordering::SeqCst), 0);
        server.abort();
    }
}

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use api::Store;
use api::blocking_budget::BlockingBudget;
use api::notifications::driver::{
    ChannelAccountRuntime, ChannelDriver, DeliveryOutcome, InboundContext, OutboundButton,
    OutboundTarget, PosterImage, RenderedOutbound, SendContext,
};
use api::notifications::drivers::telegram::TelegramDriver;
use api::notifications::drivers::telegram_text::{
    TELEGRAM_MAX_CAPTION_UTF16, TELEGRAM_MAX_MESSAGE_UTF16, split_message_utf16, utf16_len,
};
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use domain::{
    CategorySubscription, NotificationCategory, NotificationChannelId, NotificationChannelStatus,
    NotificationSeverity,
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
struct CapturedRequest {
    path: String,
    content_type: String,
    body: Vec<u8>,
}

#[derive(Clone, Default)]
struct FakeTelegramState {
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
    photo_responses: Arc<Mutex<VecDeque<(StatusCode, Value)>>>,
    message_responses: Arc<Mutex<VecDeque<(StatusCode, Value)>>>,
    updates_responses: Arc<Mutex<VecDeque<(StatusCode, Value)>>>,
    answer_calls: Arc<AtomicUsize>,
}

impl FakeTelegramState {
    fn requests_for(&self, suffix: &str) -> Vec<CapturedRequest> {
        self.requests
            .lock()
            .iter()
            .filter(|r| r.path.ends_with(suffix))
            .cloned()
            .collect()
    }
}

async fn handle_tg(
    State(state): State<FakeTelegramState>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path().to_string();
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    state.requests.lock().push(CapturedRequest {
        path: path.clone(),
        content_type,
        body: body.to_vec(),
    });

    if path.ends_with("/sendPhoto") {
        let (code, val) = state.photo_responses.lock().pop_front().unwrap_or((
            StatusCode::OK,
            json!({"ok": true, "result": {"message_id": 1}}),
        ));
        return (code, axum::Json(val)).into_response();
    }
    if path.ends_with("/sendMessage") {
        let (code, val) = state.message_responses.lock().pop_front().unwrap_or((
            StatusCode::OK,
            json!({"ok": true, "result": {"message_id": 2}}),
        ));
        return (code, axum::Json(val)).into_response();
    }
    if path.ends_with("/getUpdates") {
        let (code, val) = state
            .updates_responses
            .lock()
            .pop_front()
            .unwrap_or((StatusCode::OK, json!({"ok": true, "result": []})));
        return (code, axum::Json(val)).into_response();
    }
    if path.ends_with("/answerCallbackQuery") {
        state.answer_calls.fetch_add(1, Ordering::SeqCst);
        return (
            StatusCode::OK,
            axum::Json(json!({"ok": true, "result": true})),
        )
            .into_response();
    }
    (
        StatusCode::NOT_FOUND,
        axum::Json(json!({"ok": false, "description": "unknown method"})),
    )
        .into_response()
}

async fn spawn_fake_telegram(
    state: FakeTelegramState,
) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route("/{*rest}", post(handle_tg))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, handle)
}

fn make_account(id: NotificationChannelId, config: Value, state: Value) -> ChannelAccountRuntime {
    ChannelAccountRuntime {
        id,
        kind: "telegram".to_string(),
        name: "TG Test".to_string(),
        enabled: true,
        interactive_enabled: true,
        categories: CategorySubscription::default_subscription(),
        config,
        state,
        status: NotificationChannelStatus::Active,
        revision: 1,
    }
}

fn make_send_ctx() -> SendContext {
    SendContext {
        self_listen: None,
        http_work: Arc::new(BlockingBudget::new(4)),
        on_state_update: Arc::new(|_, _| {}),
    }
}

fn make_rendered(title: &str, body: &str, poster: Option<PosterImage>) -> RenderedOutbound {
    RenderedOutbound {
        event_id: "evt-tg-1".to_string(),
        category: NotificationCategory::Transfer,
        event_kind: "transfer.completed".to_string(),
        severity: NotificationSeverity::Info,
        title: title.to_string(),
        body: body.to_string(),
        poster,
        deep_link: None,
        buttons: Vec::new(),
    }
}

async fn wait_for(timeout: Duration, mut pred: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !pred() {
        assert!(Instant::now() < deadline, "timed out waiting for condition");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[test]
fn telegram_utf16_splitter_preserves_emoji_and_cjk_boundaries() {
    let emoji_block = "🎬".repeat(12); // 24 UTF-16 units, 48 UTF-8 bytes
    let cjk = "测试中文换行段落";
    let text = format!("{emoji_block}\n\n{cjk} {emoji_block}\n{emoji_block}");

    assert_eq!(utf16_len("🎬"), 2);
    assert_eq!(utf16_len("中"), 1);

    let chunks = split_message_utf16(&text, 30);
    assert!(chunks.len() >= 2);
    for chunk in &chunks {
        assert!(
            utf16_len(chunk) <= 30,
            "chunk too long: {}",
            utf16_len(chunk)
        );
        // Valid UTF-8 is guaranteed by Rust String; verify no partial emoji or lost text
        assert!(!chunk.is_empty());
    }
    assert_eq!(
        chunks
            .iter()
            .map(|c| c.matches('🎬').count())
            .sum::<usize>(),
        36
    );
    assert!(chunks.iter().any(|c| c.contains(cjk)));

    // Hard split when there are no separators at all
    let solid = "🔥".repeat(50); // 100 UTF-16 units
    let hard_chunks = split_message_utf16(&solid, 21);
    assert!(hard_chunks.len() >= 5);
    for chunk in &hard_chunks {
        assert!(utf16_len(chunk) <= 21);
        assert_eq!(utf16_len(chunk) % 2, 0);
    }
    assert_eq!(hard_chunks.concat(), solid);
}

#[tokio::test]
async fn telegram_sends_photo_multipart_when_poster_present_and_falls_back_to_text_on_long_caption()
{
    let tg = FakeTelegramState::default();
    let (addr, server) = spawn_fake_telegram(tg.clone()).await;
    let driver = TelegramDriver::new();

    let raw_cfg = json!({
        "bot_token": "998877:SUPER_SECRET_BOT_TOK",
        "chat_id": "-10012345",
        "message_thread_id": "42",
        "api_base_url": format!("http://{addr}"),
        "proxy_mode": "custom",
        "custom_proxy_url": "http://alice:pw123@127.0.0.1:9999",
    });
    let redacted = driver.redact_config(&raw_cfg);
    assert!(redacted.get("bot_token").is_none());
    assert_eq!(redacted.get("has_bot_token"), Some(&Value::Bool(true)));
    assert!(redacted.get("custom_proxy_url").is_none());
    assert_eq!(
        redacted.get("has_custom_proxy_url"),
        Some(&Value::Bool(true))
    );
    assert!(!redacted.to_string().contains("SUPER_SECRET_BOT_TOK"));
    assert!(!redacted.to_string().contains("pw123"));

    let account = make_account(
        NotificationChannelId::new(),
        json!({
            "bot_token": "998877:SUPER_SECRET_BOT_TOK",
            "chat_id": "-10012345",
            "message_thread_id": "42",
            "api_base_url": format!("http://{addr}"),
            "proxy_mode": "direct",
        }),
        json!({}),
    );
    let target = OutboundTarget {
        chat_id: "-10012345".to_string(),
        thread_id: Some("42".to_string()),
        platform_user_id: None,
    };
    let send_ctx = make_send_ctx();
    let jpeg = PosterImage {
        bytes: vec![0xFF, 0xD8, 0xFF, 0xE0, 0x01, 0x02],
        content_type: "image/jpeg".to_string(),
        filename: "poster.jpg".to_string(),
    };

    // 1. Short caption + poster => multipart sendPhoto with inline keyboard
    let mut short_msg = make_rendered("入库完成", "沙丘 2 (2024)", Some(jpeg.clone()));
    short_msg.buttons = vec![vec![OutboundButton {
        label: "添加订阅".to_string(),
        callback_data: "sub:1".to_string(),
    }]];
    let out = driver.send(&send_ctx, &account, &target, &short_msg).await;
    assert_eq!(out, DeliveryOutcome::Delivered);
    let photo_reqs = tg.requests_for("/bot998877:SUPER_SECRET_BOT_TOK/sendPhoto");
    assert_eq!(photo_reqs.len(), 1);
    assert!(
        photo_reqs[0]
            .content_type
            .starts_with("multipart/form-data; boundary=")
    );
    let body_lossy = String::from_utf8_lossy(&photo_reqs[0].body);
    assert!(body_lossy.contains("name=\"chat_id\""));
    assert!(body_lossy.contains("-10012345"));
    assert!(body_lossy.contains("name=\"message_thread_id\""));
    assert!(body_lossy.contains("name=\"photo\""));
    assert!(body_lossy.contains("inline_keyboard"));

    // 2. Caption > 1024 UTF-16 units => bypass sendPhoto, split sendMessage <= 4096 UTF-16
    let long_body = format!("{}\n\n{}", "A".repeat(2500), "🎬".repeat(1200)); // 2500 + 2 + 2400 = 4902 UTF-16
    assert!(utf16_len(&long_body) > TELEGRAM_MAX_CAPTION_UTF16);
    assert!(utf16_len(&long_body) > TELEGRAM_MAX_MESSAGE_UTF16);
    let mut long_msg = make_rendered("长消息", &long_body, Some(jpeg.clone()));
    long_msg.buttons = vec![vec![OutboundButton {
        label: "确定".to_string(),
        callback_data: "ok:1".to_string(),
    }]];
    let out = driver.send(&send_ctx, &account, &target, &long_msg).await;
    assert_eq!(out, DeliveryOutcome::Delivered);
    assert_eq!(tg.requests_for("/sendPhoto").len(), 1);
    let msg_reqs = tg.requests_for("/bot998877:SUPER_SECRET_BOT_TOK/sendMessage");
    assert!(msg_reqs.len() >= 2);
    for (idx, req) in msg_reqs.iter().enumerate() {
        let payload: Value = serde_json::from_slice(&req.body).unwrap();
        let text = payload["text"].as_str().unwrap();
        assert!(utf16_len(text) <= TELEGRAM_MAX_MESSAGE_UTF16);
        assert!(payload.get("parse_mode").is_none());
        if idx + 1 == msg_reqs.len() {
            assert!(payload.get("reply_markup").is_some());
        } else {
            assert!(payload.get("reply_markup").is_none());
        }
    }

    // 3. sendPhoto HTTP 400 => automatic fallback to sendMessage
    tg.photo_responses.lock().push_back((
        StatusCode::BAD_REQUEST,
        json!({"ok": false, "description": "Bad Request: wrong photo"}),
    ));
    let before = tg.requests_for("/sendMessage").len();
    let out = driver.send(&send_ctx, &account, &target, &short_msg).await;
    assert_eq!(out, DeliveryOutcome::Delivered);
    assert_eq!(tg.requests_for("/sendPhoto").len(), 2);
    assert_eq!(tg.requests_for("/sendMessage").len(), before + 1);

    // 4. sendPhoto HTTP 200 ok:false error_code:400 => automatic fallback to sendMessage
    tg.photo_responses.lock().push_back((
        StatusCode::OK,
        json!({"ok": false, "error_code": 400, "description": "Bad Request: bad photo"}),
    ));
    let before_ok_400 = tg.requests_for("/sendMessage").len();
    let out = driver.send(&send_ctx, &account, &target, &short_msg).await;
    assert_eq!(out, DeliveryOutcome::Delivered);
    assert_eq!(tg.requests_for("/sendPhoto").len(), 3);
    assert_eq!(tg.requests_for("/sendMessage").len(), before_ok_400 + 1);

    server.abort();
}

#[tokio::test]
async fn telegram_maps_429_retry_after_and_401_auth_invalid() {
    let tg = FakeTelegramState::default();
    let (addr, server) = spawn_fake_telegram(tg.clone()).await;
    let driver = TelegramDriver::new();
    let secret = "776655:AAG_SECRET_TOKEN_XYZ";
    let account = make_account(
        NotificationChannelId::new(),
        json!({
            "bot_token": secret,
            "chat_id": "12345",
            "api_base_url": format!("http://{addr}"),
            "proxy_mode": "direct",
        }),
        json!({}),
    );
    let target = OutboundTarget {
        chat_id: "12345".to_string(),
        thread_id: None,
        platform_user_id: None,
    };
    let send_ctx = make_send_ctx();
    let msg = make_rendered("测试", "内容", None);

    tg.message_responses.lock().push_back((
        StatusCode::TOO_MANY_REQUESTS,
        json!({
            "ok": false,
            "error_code": 429,
            "description": format!("Too Many Requests for /bot{secret}/sendMessage"),
            "parameters": { "retry_after": 12 }
        }),
    ));
    let out = driver.send(&send_ctx, &account, &target, &msg).await;
    match out {
        DeliveryOutcome::Retryable {
            retry_after_ms,
            reason,
        } => {
            assert_eq!(retry_after_ms, Some(12_000));
            assert!(!reason.contains(secret), "token leaked: {reason}");
        }
        other => panic!("expected Retryable, got {other:?}"),
    }

    tg.message_responses.lock().push_back((
        StatusCode::UNAUTHORIZED,
        json!({
            "ok": false,
            "error_code": 401,
            "description": format!("Unauthorized: {secret}")
        }),
    ));
    let out = driver.send(&send_ctx, &account, &target, &msg).await;
    match out {
        DeliveryOutcome::Permanent {
            auth_invalid,
            reason,
        } => {
            assert!(auth_invalid);
            assert!(!reason.contains(secret), "token leaked: {reason}");
        }
        other => panic!("expected Permanent auth_invalid, got {other:?}"),
    }

    server.abort();
}

fn sample_poll_updates() -> Value {
    json!({
        "ok": true,
        "result": [
            {
                "update_id": 100,
                "message": {
                    "message_id": 11,
                    "from": { "id": 501, "username": "alice" },
                    "chat": { "id": 501, "type": "private" },
                    "date": 1700000001,
                    "text": "/subs"
                }
            },
            {
                "update_id": 101,
                "callback_query": {
                    "id": "cbq-42",
                    "from": { "id": 501, "first_name": "Alice" },
                    "message": {
                        "message_id": 12,
                        "chat": { "id": 501, "type": "private" },
                        "date": 1700000002
                    },
                    "data": "dl:1"
                }
            }
        ]
    })
}

#[tokio::test]
async fn telegram_long_polling_persists_update_offset_and_answers_callback_query() {
    let tg = FakeTelegramState::default();
    let (addr, server) = spawn_fake_telegram(tg.clone()).await;
    let driver = TelegramDriver::with_poll_timeout(1);
    tg.updates_responses
        .lock()
        .push_back((StatusCode::OK, sample_poll_updates()));

    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
    let channel_id = NotificationChannelId::new();
    let received = Arc::new(Mutex::new(Vec::new()));
    let state_updates = Arc::new(Mutex::new(Vec::new()));
    let statuses = Arc::new(Mutex::new(Vec::new()));
    let seen_second = Arc::new(AtomicBool::new(false));

    let received_cb = received.clone();
    let state_updates_cb = state_updates.clone();
    let state_updates_on_save = state_updates.clone();
    let seen_second_cb = seen_second.clone();
    let ctx = InboundContext {
        store,
        self_listen: None,
        on_inbound: Arc::new(move |inbound| {
            let received_cb = received_cb.clone();
            let state_updates_cb = state_updates_cb.clone();
            let seen_second_cb = seen_second_cb.clone();
            Box::pin(async move {
                if inbound.callback.is_some() {
                    // Offset must NOT be persisted until the whole batch completes.
                    assert!(
                        state_updates_cb.lock().is_empty(),
                        "update_offset persisted before batch finished"
                    );
                    seen_second_cb.store(true, Ordering::SeqCst);
                }
                received_cb.lock().push(inbound);
            })
        }),
        on_state_update: Arc::new(move |cid, val| {
            state_updates_on_save.lock().push((cid, val));
        }),
        on_status_change: Arc::new(move |cid, st, err| {
            statuses.lock().push((cid, st, err));
        }),
    };

    let account = make_account(
        channel_id,
        json!({
            "bot_token": "111:POLL_TOK",
            "api_base_url": format!("http://{addr}"),
            "proxy_mode": "direct",
        }),
        json!({ "extra_key": "keep_me" }),
    );
    let cancel = CancellationToken::new();
    let handle = driver.spawn_inbound(ctx, account, cancel.clone()).unwrap();

    wait_for(Duration::from_secs(3), || {
        seen_second.load(Ordering::SeqCst)
            && !state_updates.lock().is_empty()
            && tg.answer_calls.load(Ordering::SeqCst) == 1
    })
    .await;

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(3), handle)
        .await
        .expect("inbound loop did not exit on cancel")
        .unwrap();

    let msgs = received.lock();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0].channel_id, channel_id);
    assert_eq!(msgs[0].platform_user_id, "501");
    assert_eq!(msgs[0].chat_id, "501");
    assert_eq!(msgs[0].text.as_deref(), Some("/subs"));
    assert_eq!(msgs[0].display_name.as_deref(), Some("alice"));
    assert_eq!(msgs[1].text, None);
    assert_eq!(msgs[1].message_id, "cb:cbq-42");
    let cb = msgs[1].callback.as_ref().unwrap();
    assert_eq!(cb.callback_id, "cbq-42");
    assert_eq!(cb.data, "dl:1");

    let updates = state_updates.lock();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].0, channel_id);
    assert_eq!(updates[0].1["update_offset"], json!(102));
    assert_eq!(updates[0].1["extra_key"], json!("keep_me"));

    server.abort();
}

#[test]
fn telegram_config_validation_preserves_secrets_and_rejects_bad_inputs() {
    let driver = TelegramDriver::new();
    let created = driver
        .validate_and_normalize_config(
            &json!({
                "bot_token": "123:INIT_TOK",
                "chat_id": "  -100999 ",
                "message_thread_id": "7",
                "api_base_url": "http://127.0.0.1:8081/",
                "proxy_mode": "custom",
                "custom_proxy_url": "socks5://127.0.0.1:7890",
            }),
            None,
        )
        .unwrap();
    assert_eq!(created["api_base_url"], json!("http://127.0.0.1:8081"));
    assert_eq!(created["chat_id"], json!("-100999"));
    assert_eq!(created["message_thread_id"], json!("7"));
    assert_eq!(created["use_default_image"], json!(true));

    // Edit with blank secrets preserves existing values.
    let updated = driver
        .validate_and_normalize_config(
            &json!({
                "bot_token": "",
                "proxy_mode": "custom",
                "custom_proxy_url": "",
                "use_default_image": false,
            }),
            Some(&created),
        )
        .unwrap();
    assert_eq!(updated["bot_token"], json!("123:INIT_TOK"));
    assert_eq!(
        updated["custom_proxy_url"],
        json!("socks5://127.0.0.1:7890")
    );
    assert_eq!(updated["use_default_image"], json!(false));

    // Invalid proxy_mode, custom without URL, non-integer thread_id are rejected.
    assert!(
        driver
            .validate_and_normalize_config(
                &json!({"bot_token": "1:A", "proxy_mode": "bogus"}),
                None,
            )
            .is_err()
    );
    assert!(
        driver
            .validate_and_normalize_config(
                &json!({"bot_token": "1:A", "proxy_mode": "custom"}),
                None,
            )
            .is_err()
    );
    assert!(
        driver
            .validate_and_normalize_config(
                &json!({"bot_token": "1:A", "message_thread_id": "not-an-int"}),
                None,
            )
            .is_err()
    );
}

#[tokio::test]
async fn telegram_inbound_401_marks_channel_stale_and_exits() {
    let tg = FakeTelegramState::default();
    let (addr, server) = spawn_fake_telegram(tg.clone()).await;
    let driver = TelegramDriver::with_poll_timeout(1);
    let secret = "444:STALE_POLL_SECRET";
    tg.updates_responses.lock().push_back((
        StatusCode::UNAUTHORIZED,
        json!({"ok": false, "error_code": 401, "description": format!("Unauthorized {secret}")}),
    ));

    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
    let channel_id = NotificationChannelId::new();
    let statuses = Arc::new(Mutex::new(Vec::new()));
    let statuses_cb = statuses.clone();
    let ctx = InboundContext {
        store,
        self_listen: None,
        on_inbound: Arc::new(|_| Box::pin(async {})),
        on_state_update: Arc::new(|_, _| {}),
        on_status_change: Arc::new(move |cid, st, err| {
            statuses_cb.lock().push((cid, st, err));
        }),
    };
    let account = make_account(
        channel_id,
        json!({
            "bot_token": secret,
            "api_base_url": format!("http://{addr}"),
            "proxy_mode": "direct",
        }),
        json!({}),
    );
    let cancel = CancellationToken::new();
    let handle = driver.spawn_inbound(ctx, account, cancel).unwrap();
    tokio::time::timeout(Duration::from_secs(3), handle)
        .await
        .expect("inbound loop did not exit on 401")
        .unwrap();

    let recorded = statuses.lock();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, channel_id);
    assert_eq!(recorded[0].1, NotificationChannelStatus::Stale);
    let err = recorded[0].2.as_deref().unwrap_or_default();
    assert!(!err.contains(secret), "token leaked: {err}");

    server.abort();
}

#[tokio::test]
async fn telegram_multichunk_failure_after_first_chunk_returns_unknown_and_keeps_auth_invalid() {
    let tg = FakeTelegramState::default();
    let (addr, server) = spawn_fake_telegram(tg.clone()).await;
    let driver = TelegramDriver::new();
    let account = make_account(
        NotificationChannelId::new(),
        json!({
            "bot_token": "555:CHUNK_TOK",
            "chat_id": "12345",
            "api_base_url": format!("http://{addr}"),
            "proxy_mode": "direct",
        }),
        json!({}),
    );
    let target = OutboundTarget {
        chat_id: "12345".to_string(),
        thread_id: None,
        platform_user_id: None,
    };
    let send_ctx = make_send_ctx();
    let body = format!("{}\n\n{}", "A".repeat(2500), "B".repeat(2500));
    let msg = make_rendered("分段", &body, None);

    // Chunk 1 succeeds, chunk 2 returns 429 => Unknown (no replay of chunk 1).
    tg.message_responses.lock().extend([
        (StatusCode::OK, json!({"ok": true, "result": {"message_id": 1}})),
        (
            StatusCode::TOO_MANY_REQUESTS,
            json!({"ok": false, "error_code": 429, "parameters": {"retry_after": 5}, "description": "slow down"}),
        ),
    ]);
    match driver.send(&send_ctx, &account, &target, &msg).await {
        DeliveryOutcome::Unknown { reason } => {
            assert!(reason.contains("chunk 2/2"), "unexpected reason: {reason}");
        }
        other => panic!("expected Unknown on chunk 2 retryable, got {other:?}"),
    }

    // Chunk 1 succeeds, chunk 2 returns 401 => preserve Permanent { auth_invalid: true }.
    tg.message_responses.lock().extend([
        (
            StatusCode::OK,
            json!({"ok": true, "result": {"message_id": 2}}),
        ),
        (
            StatusCode::UNAUTHORIZED,
            json!({"ok": false, "error_code": 401, "description": "Unauthorized"}),
        ),
    ]);
    assert!(matches!(
        driver.send(&send_ctx, &account, &target, &msg).await,
        DeliveryOutcome::Permanent {
            auth_invalid: true,
            ..
        }
    ));

    server.abort();
}

#[tokio::test]
async fn telegram_invalid_custom_proxy_is_rejected_and_fails_closed() {
    let driver = TelegramDriver::new();
    let bad_proxy = "ftp://alice:SUPER_PW@127.0.0.1:7890";
    let err = driver
        .validate_and_normalize_config(
            &json!({
                "bot_token": "1:A",
                "proxy_mode": "custom",
                "custom_proxy_url": bad_proxy,
            }),
            None,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        api::notifications::driver::ChannelConfigError::Invalid { ref field, .. }
            if field == "custom_proxy_url"
    ));
    assert!(
        !err.to_string().contains("SUPER_PW"),
        "password leaked: {err}"
    );

    let tg = FakeTelegramState::default();
    let (addr, server) = spawn_fake_telegram(tg.clone()).await;
    let account = make_account(
        NotificationChannelId::new(),
        json!({
            "bot_token": "1:A",
            "chat_id": "123",
            "api_base_url": format!("http://{addr}"),
            "proxy_mode": "custom",
            "custom_proxy_url": bad_proxy,
        }),
        json!({}),
    );
    let target = OutboundTarget {
        chat_id: "123".to_string(),
        thread_id: None,
        platform_user_id: None,
    };
    let out = driver
        .send(
            &make_send_ctx(),
            &account,
            &target,
            &make_rendered("t", "b", None),
        )
        .await;
    match out {
        DeliveryOutcome::Permanent {
            auth_invalid: false,
            reason,
        } => {
            assert!(!reason.contains("SUPER_PW"), "password leaked: {reason}");
        }
        other => panic!("expected Permanent fail-closed error, got {other:?}"),
    }
    assert!(
        tg.requests_for("/sendMessage").is_empty(),
        "must not fall back to direct connect"
    );

    server.abort();
}

#[tokio::test]
async fn telegram_spawn_inbound_syncs_commands_and_polls_even_when_sync_fails() {
    let tg = FakeTelegramState::default();
    let (addr, server) = spawn_fake_telegram(tg.clone()).await;
    let driver = TelegramDriver::with_poll_timeout(1);
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_cb = seen.clone();
    let statuses = Arc::new(Mutex::new(Vec::<NotificationChannelStatus>::new()));
    let statuses_cb = statuses.clone();
    let ctx = InboundContext {
        store,
        self_listen: None,
        on_inbound: Arc::new(move |msg| {
            let seen_cb = seen_cb.clone();
            Box::pin(async move {
                if let Some(t) = msg.text {
                    seen_cb.lock().push(t);
                }
            })
        }),
        on_state_update: Arc::new(|_, _| {}),
        on_status_change: Arc::new(move |_, status, _| {
            statuses_cb.lock().push(status);
        }),
    };
    tg.updates_responses.lock().push_back((
        StatusCode::OK,
        json!({
            "ok": true,
            "result": [{
                "update_id": 77,
                "message": {
                    "message_id": 10,
                    "from": {"id": 42, "first_name": "Alice"},
                    "chat": {"id": 42},
                    "text": "/help"
                }
            }]
        }),
    ));
    let account = make_account(
        NotificationChannelId::new(),
        json!({
            "bot_token": "123:ABC",
            "chat_id": "42",
            "api_base_url": format!("http://{addr}"),
            "proxy_mode": "direct",
        }),
        json!({}),
    );
    let cancel = CancellationToken::new();
    let handle = driver
        .spawn_inbound(ctx, account, cancel.clone())
        .expect("spawn_inbound");

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !tg.requests_for("/setMyCommands").is_empty() && !seen.lock().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    cancel.cancel();
    let _ = handle.await;

    let cmd_reqs = tg.requests_for("/setMyCommands");
    assert_eq!(
        cmd_reqs.len(),
        1,
        "expected setMyCommands to be called once"
    );
    let body: Value = serde_json::from_slice(&cmd_reqs[0].body).unwrap();
    let cmds: Vec<&str> = body["commands"]
        .as_array()
        .expect("commands array")
        .iter()
        .filter_map(|c| c["command"].as_str())
        .collect();
    assert_eq!(cmds, vec!["subs", "jobs", "checkin", "search", "help"]);
    assert_eq!(*seen.lock(), vec!["/help".to_string()]);
    assert!(
        statuses.lock().is_empty(),
        "sync failure must not mark stale"
    );
    server.abort();
}
