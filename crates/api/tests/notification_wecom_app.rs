//! Integration tests for Enterprise WeChat self-built app (`wecom_app`) driver and webhook crypto.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use api::blocking_budget::BlockingBudget;
use api::notifications::driver::{
    ChannelAccountRuntime, ChannelDriver, DeliveryOutcome, OutboundTarget, PosterImage,
    RenderedOutbound, SendContext,
};
use api::notifications::drivers::wecom_app::WecomAppDriver;
use api::notifications::drivers::wecom_crypto::{
    WecomCryptoError, compute_signature, encrypt_payload, verify_and_decrypt_echostr,
    verify_and_decrypt_message,
};
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use domain::{
    CategorySubscription, NotificationCategory, NotificationChannelId, NotificationChannelStatus,
    NotificationSeverity,
};
use parking_lot::Mutex;
use serde_json::{Value, json};

const TEST_AES_KEY: &str = "jWmYm7qr5nMoAUwZRjGtBxmz3KA1tkAj3ykkR6q2B2C";
const TEST_TOKEN: &str = "wecom_cb_token_123";
const TEST_CORP_ID: &str = "ww1234567890abcdef";
const TEST_APP_SECRET: &str = "SUPER_SECRET_WECOM_APP_SECRET";

#[derive(Clone, Debug)]
struct CapturedReq {
    path: String,
    query: String,
    content_type: String,
    body: Vec<u8>,
}

#[derive(Clone, Default)]
struct FakeWecomState {
    requests: Arc<Mutex<Vec<CapturedReq>>>,
    token_seq: Arc<AtomicUsize>,
    token_delay_ms: Arc<AtomicUsize>,
    token_responses: Arc<Mutex<VecDeque<(StatusCode, Value)>>>,
    upload_responses: Arc<Mutex<VecDeque<(StatusCode, Value)>>>,
    send_responses: Arc<Mutex<VecDeque<(StatusCode, Value)>>>,
}

impl FakeWecomState {
    fn requests_for(&self, path: &str) -> Vec<CapturedReq> {
        self.requests
            .lock()
            .iter()
            .filter(|r| r.path == path)
            .cloned()
            .collect()
    }
}

fn capture(state: &FakeWecomState, uri: &axum::http::Uri, headers: &HeaderMap, body: &[u8]) {
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    state.requests.lock().push(CapturedReq {
        path: uri.path().to_string(),
        query: uri.query().unwrap_or_default().to_string(),
        content_type,
        body: body.to_vec(),
    });
}

async fn handle_gettoken(
    State(state): State<FakeWecomState>,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response {
    capture(&state, &uri, &headers, &[]);
    let delay = state.token_delay_ms.load(Ordering::SeqCst);
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay as u64)).await;
    }
    let idx = state.token_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let (code, val) = state.token_responses.lock().pop_front().unwrap_or((
        StatusCode::OK,
        json!({
            "errcode": 0,
            "errmsg": "ok",
            "access_token": format!("tok-{idx}"),
            "expires_in": 7200
        }),
    ));
    (code, axum::Json(val)).into_response()
}

async fn handle_upload(
    State(state): State<FakeWecomState>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    capture(&state, &uri, &headers, &body);
    let (code, val) = state.upload_responses.lock().pop_front().unwrap_or((
        StatusCode::OK,
        json!({
            "errcode": 0,
            "errmsg": "ok",
            "type": "image",
            "media_id": "media-img-001",
            "created_at": 1700000000
        }),
    ));
    (code, axum::Json(val)).into_response()
}

async fn handle_send(
    State(state): State<FakeWecomState>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    capture(&state, &uri, &headers, &body);
    let (code, val) = state.send_responses.lock().pop_front().unwrap_or((
        StatusCode::OK,
        json!({
            "errcode": 0,
            "errmsg": "ok",
            "msgid": "msg-1"
        }),
    ));
    (code, axum::Json(val)).into_response()
}

async fn spawn_fake_wecom(state: FakeWecomState) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route("/cgi-bin/gettoken", get(handle_gettoken))
        .route("/cgi-bin/media/upload", post(handle_upload))
        .route("/cgi-bin/message/send", post(handle_send))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, handle)
}

fn make_account(addr: SocketAddr) -> ChannelAccountRuntime {
    ChannelAccountRuntime {
        id: NotificationChannelId::new(),
        kind: "wecom_app".to_string(),
        name: "WeCom Test".to_string(),
        enabled: true,
        interactive_enabled: true,
        categories: CategorySubscription::default_subscription(),
        config: json!({
            "corp_id": TEST_CORP_ID,
            "agent_id": "1000002",
            "app_secret": TEST_APP_SECRET,
            "to_user": "@all",
            "api_base_url": format!("http://{addr}"),
            "proxy_mode": "direct",
        }),
        state: json!({}),
        status: NotificationChannelStatus::Active,
        revision: 1,
    }
}

fn make_send_ctx() -> SendContext {
    SendContext {
        self_listen: None,
        http_work: Arc::new(BlockingBudget::new(8)),
        on_state_update: Arc::new(|_, _| {}),
    }
}

fn make_target(to_user: &str) -> OutboundTarget {
    OutboundTarget {
        chat_id: to_user.to_string(),
        thread_id: None,
        platform_user_id: None,
    }
}

fn make_msg(title: &str, body: &str, poster: Option<PosterImage>) -> RenderedOutbound {
    RenderedOutbound {
        event_id: "evt-wecom-1".to_string(),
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

#[tokio::test]
async fn wecom_app_caches_token_and_refreshes_once_on_42001() {
    let wecom = FakeWecomState::default();
    wecom.token_delay_ms.store(40, Ordering::SeqCst);
    let (addr, server) = spawn_fake_wecom(wecom.clone()).await;
    let driver = Arc::new(WecomAppDriver::new());
    let account = Arc::new(make_account(addr));
    let ctx = make_send_ctx();
    let target = make_target("alice|bob");
    let msg = make_msg("入库完成", "沙丘 2", None);

    // Concurrent cold sends share a single-flight gettoken request.
    let d1 = driver.clone();
    let d2 = driver.clone();
    let a1 = account.clone();
    let a2 = account.clone();
    let c1 = ctx.clone();
    let c2 = ctx.clone();
    let t1 = target.clone();
    let t2 = target.clone();
    let m1 = msg.clone();
    let m2 = msg.clone();
    let (r1, r2) = tokio::join!(
        async move { d1.send(&c1, &a1, &t1, &m1).await },
        async move { d2.send(&c2, &a2, &t2, &m2).await },
    );
    assert_eq!(r1, DeliveryOutcome::Delivered);
    assert_eq!(r2, DeliveryOutcome::Delivered);
    assert_eq!(wecom.requests_for("/cgi-bin/gettoken").len(), 1);

    // Next send reuses cached token.
    wecom.token_delay_ms.store(0, Ordering::SeqCst);
    assert_eq!(
        driver.send(&ctx, &account, &target, &msg).await,
        DeliveryOutcome::Delivered
    );
    assert_eq!(wecom.requests_for("/cgi-bin/gettoken").len(), 1);

    // Expired token (42001) clears cache, refreshes once, retries send with tok-2.
    wecom.send_responses.lock().push_back((
        StatusCode::OK,
        json!({"errcode": 42001, "errmsg": "access_token expired"}),
    ));
    assert_eq!(
        driver.send(&ctx, &account, &target, &msg).await,
        DeliveryOutcome::Delivered
    );
    assert_eq!(wecom.requests_for("/cgi-bin/gettoken").len(), 2);
    let sends = wecom.requests_for("/cgi-bin/message/send");
    let last_send = sends.last().unwrap();
    assert!(last_send.query.contains("access_token=tok-2"));

    // Verify no inbound polling/menu task when interactive mode is disabled.
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(api::Store::open(tmp.path().join("data")).unwrap());
    let inbound_ctx = api::notifications::driver::InboundContext {
        store,
        self_listen: None,
        on_inbound: Arc::new(|_| Box::pin(async {})),
        on_state_update: Arc::new(|_, _| {}),
        on_status_change: Arc::new(|_, _, _| {}),
    };
    let mut non_interactive = (*account).clone();
    non_interactive.interactive_enabled = false;
    assert!(
        driver
            .spawn_inbound(
                inbound_ctx,
                non_interactive,
                tokio_util::sync::CancellationToken::new(),
            )
            .is_none()
    );

    server.abort();
}

#[tokio::test]
async fn wecom_app_uploads_poster_and_sends_mpnews_with_text_fallback() {
    let wecom = FakeWecomState::default();
    let (addr, server) = spawn_fake_wecom(wecom.clone()).await;
    let driver = WecomAppDriver::new();
    let account = make_account(addr);
    let ctx = make_send_ctx();
    let target = make_target("@all");
    let png = PosterImage {
        bytes: vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x01, 0x02],
        content_type: "image/png".to_string(),
        filename: "poster.png".to_string(),
    };

    // 1. With PNG poster => upload media + send mpnews with thumb_media_id
    let mpnews_msg = make_msg("入库完成 <HD>", "第一行\n第二行 & 字幕", Some(png.clone()));
    assert_eq!(
        driver.send(&ctx, &account, &target, &mpnews_msg).await,
        DeliveryOutcome::Delivered
    );
    let uploads = wecom.requests_for("/cgi-bin/media/upload");
    assert_eq!(uploads.len(), 1);
    assert!(uploads[0].query.contains("type=image"));
    assert!(
        uploads[0]
            .content_type
            .starts_with("multipart/form-data; boundary=")
    );
    let sends = wecom.requests_for("/cgi-bin/message/send");
    let mp_payload: Value = serde_json::from_slice(&sends[0].body).unwrap();
    assert_eq!(mp_payload["msgtype"], json!("mpnews"));
    assert_eq!(mp_payload["agentid"], json!(1000002));
    assert_eq!(
        mp_payload["mpnews"]["articles"][0]["thumb_media_id"],
        json!("media-img-001")
    );
    let content = mp_payload["mpnews"]["articles"][0]["content"]
        .as_str()
        .unwrap();
    assert!(content.contains("<br/>") && content.contains("&amp;"));

    // 2. Upload fails => automatic fallback to text
    wecom.upload_responses.lock().push_back((
        StatusCode::OK,
        json!({"errcode": 40005, "errmsg": "invalid media type"}),
    ));
    let before_send = wecom.requests_for("/cgi-bin/message/send").len();
    assert_eq!(
        driver.send(&ctx, &account, &target, &mpnews_msg).await,
        DeliveryOutcome::Delivered
    );
    let sends = wecom.requests_for("/cgi-bin/message/send");
    assert_eq!(sends.len(), before_send + 1);
    let fb_payload: Value = serde_json::from_slice(&sends[before_send].body).unwrap();
    assert_eq!(fb_payload["msgtype"], json!("text"));

    // 3. No poster with long Chinese UTF-8 text => split into <= 2048-byte chunks
    let long_body = "中".repeat(1200); // 3600 UTF-8 bytes
    let long_msg = make_msg("长消息", &long_body, None);
    let before_long = wecom.requests_for("/cgi-bin/message/send").len();
    assert_eq!(
        driver.send(&ctx, &account, &target, &long_msg).await,
        DeliveryOutcome::Delivered
    );
    let sends = wecom.requests_for("/cgi-bin/message/send");
    let chunk_reqs = &sends[before_long..];
    assert!(chunk_reqs.len() >= 2);
    let mut joined = String::new();
    for req in chunk_reqs {
        let payload: Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(payload["msgtype"], json!("text"));
        let chunk = payload["text"]["content"].as_str().unwrap();
        assert!(chunk.len() <= 2048, "chunk byte len {} > 2048", chunk.len());
        joined.push_str(chunk);
    }
    assert_eq!(joined.matches('中').count(), 1200);

    server.abort();
}

#[test]
fn wecom_app_config_validation_and_redaction() {
    let driver = WecomAppDriver::new();

    let raw_cfg = json!({
        "corp_id": TEST_CORP_ID,
        "agent_id": "1000002",
        "app_secret": TEST_APP_SECRET,
        "proxy_mode": "custom",
        "custom_proxy_url": "http://u:PW_SECRET@127.0.0.1:7890",
        "callback_token": TEST_TOKEN,
        "encoding_aes_key": TEST_AES_KEY,
    });
    let redacted = driver.redact_config(&raw_cfg);
    assert_eq!(redacted["has_app_secret"], json!(true));
    assert_eq!(redacted["has_custom_proxy_url"], json!(true));
    assert_eq!(redacted["has_callback_token"], json!(true));
    assert_eq!(redacted["has_encoding_aes_key"], json!(true));
    let redacted_str = redacted.to_string();
    assert!(!redacted_str.contains(TEST_APP_SECRET));
    assert!(!redacted_str.contains("PW_SECRET"));
    assert!(!redacted_str.contains(TEST_TOKEN));
    assert!(!redacted_str.contains(TEST_AES_KEY));

    let normalized = driver
        .validate_and_normalize_config(&raw_cfg, None)
        .unwrap();
    let edited = driver
        .validate_and_normalize_config(
            &json!({
                "corp_id": TEST_CORP_ID,
                "agent_id": "1000002",
                "app_secret": "",
                "proxy_mode": "custom",
                "custom_proxy_url": "",
                "callback_token": "",
                "encoding_aes_key": "",
            }),
            Some(&normalized),
        )
        .unwrap();
    assert_eq!(edited["app_secret"], json!(TEST_APP_SECRET));
    assert_eq!(edited["callback_token"], json!(TEST_TOKEN));
    assert_eq!(edited["encoding_aes_key"], json!(TEST_AES_KEY));
    assert!(
        driver
            .validate_and_normalize_config(
                &json!({"corp_id": TEST_CORP_ID, "agent_id": "abc", "app_secret": "s"}),
                None
            )
            .is_err()
    );
    assert!(
        driver
            .validate_and_normalize_config(
                &json!({"corp_id": TEST_CORP_ID, "agent_id": "1", "app_secret": "s", "encoding_aes_key": "short"}),
                None
            )
            .is_err()
    );
}

#[tokio::test]
async fn wecom_app_classifies_invaliduser_permanent_and_45009_retryable() {
    let wecom = FakeWecomState::default();
    let (addr, server) = spawn_fake_wecom(wecom.clone()).await;
    let driver = WecomAppDriver::new();
    let account = make_account(addr);
    let ctx = make_send_ctx();
    let target = make_target("bad");
    let msg = make_msg("测试", "内容", None);

    // errcode: 0 + invaliduser => Permanent { auth_invalid: false }
    wecom.send_responses.lock().push_back((
        StatusCode::OK,
        json!({"errcode": 0, "errmsg": "ok", "invaliduser": "bad"}),
    ));
    assert!(matches!(
        driver.send(&ctx, &account, &target, &msg).await,
        DeliveryOutcome::Permanent {
            auth_invalid: false,
            ..
        }
    ));

    // errcode: 45009 => Retryable
    wecom.send_responses.lock().push_back((
        StatusCode::OK,
        json!({"errcode": 45009, "errmsg": "api freq out of limit"}),
    ));
    assert!(matches!(
        driver.send(&ctx, &account, &target, &msg).await,
        DeliveryOutcome::Retryable { .. }
    ));

    // errcode: 40013 => Permanent { auth_invalid: true }
    wecom.send_responses.lock().push_back((
        StatusCode::OK,
        json!({"errcode": 40013, "errmsg": format!("invalid corpid {TEST_APP_SECRET}")}),
    ));
    match driver.send(&ctx, &account, &target, &msg).await {
        DeliveryOutcome::Permanent {
            auth_invalid: true,
            reason,
        } => {
            assert!(!reason.contains(TEST_APP_SECRET));
        }
        other => panic!("expected Permanent auth_invalid, got {other:?}"),
    }

    // Multi-chunk failure after chunk 0 succeeds => Unknown (no replay)
    let long_msg = make_msg("长", &"汉".repeat(1200), None);
    wecom.send_responses.lock().extend([
        (StatusCode::OK, json!({"errcode": 0, "errmsg": "ok"})),
        (
            StatusCode::OK,
            json!({"errcode": 45009, "errmsg": "rate limited"}),
        ),
    ]);
    assert!(matches!(
        driver.send(&ctx, &account, &target, &long_msg).await,
        DeliveryOutcome::Unknown { .. }
    ));

    server.abort();
}

#[test]
fn wecom_crypto_verifies_signature_decrypts_xml_and_rejects_tampered_requests() {
    let ts = "1700000100";
    let nonce = "nonce42";

    // 1. echostr roundtrip
    let echostr_plain = "hello_wecom_echostr_987654";
    let echostr_enc = encrypt_payload(TEST_AES_KEY, TEST_CORP_ID, echostr_plain).unwrap();
    let echo_sig = compute_signature(TEST_TOKEN, ts, nonce, &echostr_enc);
    let decrypted_echo = verify_and_decrypt_echostr(
        TEST_TOKEN,
        TEST_AES_KEY,
        TEST_CORP_ID,
        &echo_sig,
        ts,
        nonce,
        &echostr_enc,
    )
    .unwrap();
    assert_eq!(decrypted_echo, echostr_plain);

    // 2. Message XML roundtrip
    let inner_xml = format!(
        "<xml>\
         <ToUserName><![CDATA[{TEST_CORP_ID}]]></ToUserName>\
         <FromUserName><![CDATA[zhangsan]]></FromUserName>\
         <CreateTime>1700000100</CreateTime>\
         <MsgType><![CDATA[text]]></MsgType>\
         <Content><![CDATA[/subs 沙丘]]></Content>\
         <MsgId>1234567890123456</MsgId>\
         <AgentID>1000002</AgentID>\
         </xml>"
    );
    let enc = encrypt_payload(TEST_AES_KEY, TEST_CORP_ID, &inner_xml).unwrap();
    let sig = compute_signature(TEST_TOKEN, ts, nonce, &enc);
    let outer_xml = format!(
        "<xml><ToUserName><![CDATA[{TEST_CORP_ID}]]></ToUserName>\
         <Encrypt><![CDATA[{enc}]]></Encrypt>\
         <AgentID>1000002</AgentID></xml>"
    );

    let parsed = verify_and_decrypt_message(
        TEST_TOKEN,
        TEST_AES_KEY,
        TEST_CORP_ID,
        &sig,
        ts,
        nonce,
        &outer_xml,
    )
    .unwrap();
    assert_eq!(parsed.to_user_name, TEST_CORP_ID);
    assert_eq!(parsed.from_user_name, "zhangsan");
    assert_eq!(parsed.msg_type, "text");
    assert_eq!(parsed.content.as_deref(), Some("/subs 沙丘"));
    assert_eq!(parsed.msg_id.as_deref(), Some("1234567890123456"));
    assert_eq!(parsed.create_time, Some(1700000100));
    assert_eq!(parsed.agent_id, Some(1000002));

    // 3. Tampered signature => InvalidSignature
    let bad_sig = "0".repeat(40);
    assert_eq!(
        verify_and_decrypt_message(
            TEST_TOKEN,
            TEST_AES_KEY,
            TEST_CORP_ID,
            &bad_sig,
            ts,
            nonce,
            &outer_xml,
        )
        .unwrap_err(),
        WecomCryptoError::InvalidSignature
    );

    // 4. Wrong corp_id => CorpIdMismatch
    assert_eq!(
        verify_and_decrypt_message(
            TEST_TOKEN,
            TEST_AES_KEY,
            "ww_wrong_corp_id",
            &sig,
            ts,
            nonce,
            &outer_xml,
        )
        .unwrap_err(),
        WecomCryptoError::CorpIdMismatch
    );

    // 5. Invalid AES key and tampered ciphertext
    assert!(matches!(
        verify_and_decrypt_echostr(
            TEST_TOKEN,
            "short",
            TEST_CORP_ID,
            &echo_sig,
            ts,
            nonce,
            &echostr_enc
        ),
        Err(WecomCryptoError::InvalidSignature | WecomCryptoError::InvalidAesKey(_))
    ));
    assert!(matches!(
        api::notifications::drivers::wecom_crypto::decrypt_payload(
            TEST_AES_KEY,
            TEST_CORP_ID,
            "AAAA"
        ),
        Err(WecomCryptoError::DecryptFailed)
    ));
}

#[tokio::test]
async fn wecom_app_gettoken_timeout_retries_and_empty_body_mpnews_sets_content() {
    // 1. Pre-dispatch gettoken read timeout must classify as Retryable (never Unknown).
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let slow_server = tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(20)).await;
        drop(sock);
    });
    let driver = WecomAppDriver::new();
    let account = make_account(addr);
    let ctx = make_send_ctx();
    let target = make_target("@all");
    let msg = make_msg("仅标题测试", "", None);
    let outcome = driver.send(&ctx, &account, &target, &msg).await;
    slow_server.abort();
    assert!(
        matches!(outcome, DeliveryOutcome::Retryable { .. }),
        "expected Retryable on pre-dispatch gettoken timeout, got {outcome:?}"
    );

    // 2. Title-only mpnews poster message must still send non-empty content.
    let wecom = FakeWecomState::default();
    let (ok_addr, ok_server) = spawn_fake_wecom(wecom.clone()).await;
    let ok_account = make_account(ok_addr);
    let png = PosterImage {
        bytes: vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x01, 0x02],
        content_type: "image/png".to_string(),
        filename: "poster.png".to_string(),
    };
    let title_only = make_msg("仅标题测试", "", Some(png));
    assert_eq!(
        driver.send(&ctx, &ok_account, &target, &title_only).await,
        DeliveryOutcome::Delivered
    );
    let sends = wecom.requests_for("/cgi-bin/message/send");
    let payload: Value = serde_json::from_slice(&sends[0].body).unwrap();
    assert_eq!(payload["msgtype"], "mpnews");
    assert_eq!(payload["mpnews"]["articles"][0]["content"], "仅标题测试");
    ok_server.abort();
}

#[tokio::test]
async fn wecom_app_supports_pairing_uses_ephemeral_test_slot_and_clears_optional_secrets_on_null() {
    let driver = WecomAppDriver::new();
    assert_eq!(
        driver.descriptor().capabilities.binding_mode,
        domain::ChannelBindingMode::FormWithPairing
    );

    // Optional secrets preserve on blank string and clear on explicit JSON null.
    let created = driver
        .validate_and_normalize_config(
            &json!({
                "corp_id": TEST_CORP_ID,
                "agent_id": "1000002",
                "app_secret": TEST_APP_SECRET,
                "proxy_mode": "custom",
                "custom_proxy_url": "http://127.0.0.1:7890",
                "callback_token": TEST_TOKEN,
                "encoding_aes_key": TEST_AES_KEY,
            }),
            None,
        )
        .expect("create");
    let cleared = driver
        .validate_and_normalize_config(
            &json!({
                "corp_id": TEST_CORP_ID,
                "agent_id": "1000002",
                "app_secret": "",
                "proxy_mode": "direct",
                "custom_proxy_url": Value::Null,
                "callback_token": Value::Null,
                "encoding_aes_key": Value::Null,
            }),
            Some(&created),
        )
        .expect("clear on null");
    assert_eq!(cleared["app_secret"], json!(TEST_APP_SECRET));
    assert!(cleared.get("custom_proxy_url").is_none());
    assert!(cleared.get("callback_token").is_none());
    assert!(cleared.get("encoding_aes_key").is_none());

    // test_connection must use an ephemeral token slot so live cached token is untouched.
    let wecom = FakeWecomState::default();
    let (addr, server) = spawn_fake_wecom(wecom.clone()).await;
    let account = make_account(addr);
    let ctx = make_send_ctx();
    let target = make_target("@all");
    let msg = make_msg("live", "body", None);

    assert_eq!(
        driver.send(&ctx, &account, &target, &msg).await,
        DeliveryOutcome::Delivered
    );
    assert_eq!(wecom.requests_for("/cgi-bin/gettoken").len(), 1);

    let mut draft = account.clone();
    draft.config["app_secret"] = json!("DRAFT_OTHER_SECRET");
    assert_eq!(
        driver.test_connection(&ctx, &draft, &target, None).await,
        DeliveryOutcome::Delivered
    );
    assert_eq!(wecom.requests_for("/cgi-bin/gettoken").len(), 2);

    // Subsequent live send must still reuse tok-1 without re-fetching gettoken.
    assert_eq!(
        driver.send(&ctx, &account, &target, &msg).await,
        DeliveryOutcome::Delivered
    );
    assert_eq!(wecom.requests_for("/cgi-bin/gettoken").len(), 2);
    let sends = wecom.requests_for("/cgi-bin/message/send");
    assert!(sends.last().unwrap().query.contains("access_token=tok-1"));
    server.abort();
}

#[tokio::test]
async fn wecom_app_spawn_inbound_syncs_menu_and_retries_on_token_expired() {
    let wecom = FakeWecomState::default();
    let menu_calls = Arc::new(AtomicUsize::new(0));
    let menu_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let menu_queries = Arc::new(Mutex::new(Vec::<String>::new()));

    let app = Router::new()
        .route("/cgi-bin/gettoken", get(handle_gettoken))
        .route("/cgi-bin/media/upload", post(handle_upload))
        .route("/cgi-bin/message/send", post(handle_send))
        .route(
            "/cgi-bin/menu/create",
            post({
                let menu_calls = menu_calls.clone();
                let menu_bodies = menu_bodies.clone();
                let menu_queries = menu_queries.clone();
                move |uri: axum::http::Uri, body: Bytes| {
                    let menu_calls = menu_calls.clone();
                    let menu_bodies = menu_bodies.clone();
                    let menu_queries = menu_queries.clone();
                    async move {
                        let n = menu_calls.fetch_add(1, Ordering::SeqCst);
                        menu_queries
                            .lock()
                            .push(uri.query().unwrap_or_default().to_string());
                        if let Ok(val) = serde_json::from_slice::<Value>(&body) {
                            menu_bodies.lock().push(val);
                        }
                        if n == 0 {
                            (
                                StatusCode::OK,
                                axum::Json(
                                    json!({"errcode": 40014, "errmsg": "invalid access_token"}),
                                ),
                            )
                        } else {
                            (
                                StatusCode::OK,
                                axum::Json(json!({"errcode": 0, "errmsg": "ok"})),
                            )
                        }
                    }
                }
            }),
        )
        .with_state(wecom.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let driver = WecomAppDriver::new();
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(api::Store::open(tmp.path().join("data")).unwrap());
    let ctx = api::notifications::driver::InboundContext {
        store,
        self_listen: None,
        on_inbound: Arc::new(|_| Box::pin(async {})),
        on_state_update: Arc::new(|_, _| {}),
        on_status_change: Arc::new(|_, _, _| {}),
    };
    let cancel = tokio_util::sync::CancellationToken::new();

    // Non-interactive channel must not sync menu.
    let mut non_interactive = make_account(addr);
    non_interactive.interactive_enabled = false;
    assert!(
        driver
            .spawn_inbound(ctx.clone(), non_interactive, cancel.clone())
            .is_none()
    );

    // Interactive channel syncs menu, retries once on 40014 with fresh token.
    let account = make_account(addr);
    let handle = driver
        .spawn_inbound(ctx, account, cancel.clone())
        .expect("interactive wecom_app spawns menu sync task");
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("menu sync should finish promptly")
        .unwrap();

    assert_eq!(menu_calls.load(Ordering::SeqCst), 2);
    assert_eq!(wecom.requests_for("/cgi-bin/gettoken").len(), 2);
    let queries = menu_queries.lock().clone();
    assert!(queries[0].contains("access_token=tok-1"));
    assert!(queries[0].contains("agentid=1000002"));
    assert!(queries[1].contains("access_token=tok-2"));
    let body = menu_bodies.lock()[1].clone();
    let buttons = body["button"].as_array().expect("button array");
    assert_eq!(buttons.len(), 3);
    assert_eq!(buttons[0]["key"], json!("cmd:/subs"));
    assert_eq!(buttons[1]["key"], json!("cmd:/jobs"));
    let subs = buttons[2]["sub_button"].as_array().expect("sub_button");
    assert_eq!(subs[0]["key"], json!("cmd:/checkin"));
    assert_eq!(subs[1]["key"], json!("cmd:/help"));

    cancel.cancel();
    server.abort();
}

#[test]
fn wecom_crypto_parses_menu_click_event_xml() {
    let inner = format!(
        "<xml>\
           <ToUserName><![CDATA[{TEST_CORP_ID}]]></ToUserName>\
           <FromUserName><![CDATA[alice]]></FromUserName>\
           <CreateTime>1700000001</CreateTime>\
           <MsgType><![CDATA[event]]></MsgType>\
           <Event><![CDATA[click]]></Event>\
           <EventKey><![CDATA[cmd:/subs]]></EventKey>\
           <AgentID>1000002</AgentID>\
         </xml>"
    );
    let encrypted = encrypt_payload(TEST_AES_KEY, TEST_CORP_ID, &inner).unwrap();
    let ts = "1700000001";
    let nonce = "n-click";
    let sig = compute_signature(TEST_TOKEN, ts, nonce, &encrypted);
    let outer = format!("<xml><Encrypt><![CDATA[{encrypted}]]></Encrypt></xml>");
    let msg = verify_and_decrypt_message(
        TEST_TOKEN,
        TEST_AES_KEY,
        TEST_CORP_ID,
        &sig,
        ts,
        nonce,
        &outer,
    )
    .unwrap();
    assert_eq!(msg.msg_type, "event");
    assert_eq!(msg.event.as_deref(), Some("click"));
    assert_eq!(msg.event_key.as_deref(), Some("cmd:/subs"));
}
