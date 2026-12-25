//! Integration tests for the Enterprise WeChat Smart Bot long-connection (`wecom_bot`) driver.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use api::Store;
use api::blocking_budget::BlockingBudget;
use api::notifications::driver::{
    ChannelAccountRuntime, ChannelConfigError, ChannelDriver, DeliveryOutcome, InboundContext,
    InboundMessage, OutboundTarget, PosterImage, RenderedOutbound, SendContext,
};
use api::notifications::drivers::wecom_bot::WecomBotDriver;
use base64::Engine as _;
use domain::{
    CategorySubscription, ChannelBindingMode, NotificationCategory, NotificationChannelId,
    NotificationChannelStatus, NotificationSeverity,
};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

const TEST_BOT_ID: &str = "aibot_test_001";
const TEST_BOT_SECRET: &str = "SUPER_SECRET_WECOM_BOT_TOKEN_XYZ";
const UPLOAD_CHUNK_BYTES: usize = 512 * 1024;

type WsConn = tokio_tungstenite::WebSocketStream<TcpStream>;

fn test_store() -> (tempfile::TempDir, Arc<Store>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::open(dir.path().join("data")).expect("open store");
    (dir, Arc::new(store))
}

fn test_send_ctx() -> SendContext {
    SendContext {
        self_listen: None,
        http_work: Arc::new(BlockingBudget::new(2)),
        on_state_update: Arc::new(|_, _| {}),
    }
}

fn make_account(ws_url: &str) -> ChannelAccountRuntime {
    ChannelAccountRuntime {
        id: NotificationChannelId::new(),
        kind: "wecom_bot".to_string(),
        name: "WeCom Smart Bot".to_string(),
        enabled: true,
        interactive_enabled: true,
        categories: CategorySubscription::default(),
        config: json!({
            "bot_id": TEST_BOT_ID,
            "bot_secret": TEST_BOT_SECRET,
            "ws_url": ws_url,
            "use_default_image": true,
        }),
        state: json!({}),
        status: NotificationChannelStatus::Active,
        revision: 1,
    }
}

fn make_msg(title: &str, body: &str, poster: Option<PosterImage>) -> RenderedOutbound {
    RenderedOutbound {
        event_id: "evt-wecom-bot-1".to_string(),
        category: NotificationCategory::Library,
        event_kind: "library.added".to_string(),
        severity: NotificationSeverity::Info,
        title: title.to_string(),
        body: body.to_string(),
        poster,
        deep_link: None,
        buttons: Vec::new(),
    }
}

fn target(chat_id: &str) -> OutboundTarget {
    OutboundTarget {
        chat_id: chat_id.to_string(),
        thread_id: None,
        platform_user_id: None,
    }
}

async fn send_json(ws: &mut WsConn, value: &Value) {
    ws.send(Message::Text(value.to_string().into()))
        .await
        .expect("send json frame");
}

async fn recv_json(ws: &mut WsConn) -> Option<Value> {
    loop {
        match ws.next().await {
            Some(Ok(Message::Text(text))) => return serde_json::from_str(&text).ok(),
            Some(Ok(Message::Ping(p))) => {
                let _ = ws.send(Message::Pong(p)).await;
            }
            Some(Ok(_)) => continue,
            Some(Err(_)) | None => return None,
        }
    }
}

async fn accept_ws(listener: &TcpListener) -> WsConn {
    let (stream, _) = listener.accept().await.expect("accept tcp");
    tokio_tungstenite::accept_async(stream)
        .await
        .expect("accept ws")
}

async fn start_listener() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr: SocketAddr = listener.local_addr().expect("local_addr");
    (listener, format!("ws://{addr}"))
}

type StatusLog = Arc<Mutex<Vec<(NotificationChannelStatus, Option<String>)>>>;

fn inbound_ctx(store: Arc<Store>) -> (InboundContext, Arc<Mutex<Vec<InboundMessage>>>, StatusLog) {
    let inbound = Arc::new(Mutex::new(Vec::new()));
    let statuses = Arc::new(Mutex::new(Vec::new()));
    let inbound_c = inbound.clone();
    let statuses_c = statuses.clone();
    let ctx = InboundContext {
        store,
        self_listen: None,
        on_inbound: Arc::new(move |msg| {
            let inbound_c = inbound_c.clone();
            Box::pin(async move {
                inbound_c.lock().push(msg);
            })
        }),
        on_state_update: Arc::new(|_, _| {}),
        on_status_change: Arc::new(move |_, status, err| {
            statuses_c.lock().push((status, err));
        }),
    };
    (ctx, inbound, statuses)
}

async fn send_when_ready(
    driver: &WecomBotDriver,
    ctx: &SendContext,
    account: &ChannelAccountRuntime,
    target: &OutboundTarget,
    msg: &RenderedOutbound,
) -> DeliveryOutcome {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let out = driver.send(ctx, account, target, msg).await;
        match &out {
            DeliveryOutcome::Retryable { reason, .. }
                if reason == "wecom_bot connection is not ready"
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            _ => return out,
        }
    }
}

async fn spawn_echo_inbound_server(
    listener: TcpListener,
) -> (
    JoinHandle<()>,
    Arc<Mutex<Vec<Value>>>,
    oneshot::Receiver<()>,
) {
    let captured_sends = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured_c = captured_sends.clone();
    let (ready_tx, ready_rx) = oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        let sub = recv_json(&mut ws).await.expect("subscribe frame");
        assert_eq!(sub["cmd"], "aibot_subscribe");
        assert_eq!(sub["body"]["bot_id"], TEST_BOT_ID);
        assert_eq!(sub["body"]["secret"], TEST_BOT_SECRET);
        let req_id = sub["headers"]["req_id"].as_str().unwrap().to_string();
        send_json(
            &mut ws,
            &json!({"headers": {"req_id": req_id}, "errcode": 0, "errmsg": "ok"}),
        )
        .await;

        for frame in [
            json!({
                "cmd": "aibot_msg_callback",
                "headers": {"req_id": "in-1"},
                "body": {
                    "msgid": "m-private-1",
                    "chattype": "single",
                    "from": {"userid": "u_alice"},
                    "msgtype": "text",
                    "text": {"content": "你好机器人"},
                    "create_time": 1700000001
                }
            }),
            json!({
                "cmd": "aibot_msg_callback",
                "headers": {"req_id": "in-2"},
                "body": {
                    "msgid": "m-group-2",
                    "chattype": "group",
                    "chatid": "g_ops",
                    "from": {"userid": "u_bob"},
                    "msgtype": "text",
                    "text": {"content": "/status"},
                    "create_time": 1700000002
                }
            }),
        ] {
            send_json(&mut ws, &frame).await;
        }
        let _ = ready_tx.send(());

        while let Some(frame) = recv_json(&mut ws).await {
            if frame["cmd"] == "aibot_send_msg" {
                let rid = frame["headers"]["req_id"].as_str().unwrap().to_string();
                captured_c.lock().push(frame);
                send_json(
                    &mut ws,
                    &json!({"headers": {"req_id": rid}, "errcode": 0, "errmsg": "ok"}),
                )
                .await;
            }
        }
    });
    (server, captured_sends, ready_rx)
}

struct UploadServerState {
    init_frame: Arc<Mutex<Option<Value>>>,
    chunk_frames: Arc<Mutex<Vec<Value>>>,
    send_frames: Arc<Mutex<Vec<Value>>>,
    fail_upload: Arc<AtomicBool>,
}

async fn spawn_upload_server(
    listener: TcpListener,
) -> (JoinHandle<()>, UploadServerState, oneshot::Receiver<()>) {
    let state = UploadServerState {
        init_frame: Arc::new(Mutex::new(None::<Value>)),
        chunk_frames: Arc::new(Mutex::new(Vec::<Value>::new())),
        send_frames: Arc::new(Mutex::new(Vec::<Value>::new())),
        fail_upload: Arc::new(AtomicBool::new(false)),
    };
    let (ready_tx, ready_rx) = oneshot::channel::<()>();
    let init_c = state.init_frame.clone();
    let chunks_c = state.chunk_frames.clone();
    let sends_c = state.send_frames.clone();
    let fail_c = state.fail_upload.clone();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        let sub = recv_json(&mut ws).await.expect("subscribe");
        let rid = sub["headers"]["req_id"].as_str().unwrap().to_string();
        send_json(&mut ws, &json!({"headers": {"req_id": rid}, "errcode": 0})).await;
        let _ = ready_tx.send(());

        while let Some(frame) = recv_json(&mut ws).await {
            let cmd = frame["cmd"].as_str().unwrap_or_default();
            let rid = frame["headers"]["req_id"].as_str().unwrap().to_string();
            match cmd {
                "aibot_upload_media_init" => {
                    if fail_c.load(Ordering::SeqCst) {
                        send_json(
                            &mut ws,
                            &json!({"headers": {"req_id": rid}, "errcode": 50001, "errmsg": "upload down"}),
                        )
                        .await;
                    } else {
                        *init_c.lock() = Some(frame);
                        send_json(
                            &mut ws,
                            &json!({"headers": {"req_id": rid}, "errcode": 0, "body": {"upload_id": "up-123"}}),
                        )
                        .await;
                    }
                }
                "aibot_upload_media_chunk" => {
                    chunks_c.lock().push(frame);
                    send_json(&mut ws, &json!({"headers": {"req_id": rid}, "errcode": 0})).await;
                }
                "aibot_upload_media_finish" => {
                    assert_eq!(frame["body"]["upload_id"], "up-123");
                    send_json(
                        &mut ws,
                        &json!({"headers": {"req_id": rid}, "errcode": 0, "body": {"media_id": "media-xyz"}}),
                    )
                    .await;
                }
                "aibot_send_msg" => {
                    sends_c.lock().push(frame);
                    send_json(&mut ws, &json!({"headers": {"req_id": rid}, "errcode": 0})).await;
                }
                _ => {}
            }
        }
    });
    (server, state, ready_rx)
}

async fn spawn_reconnect_server(
    listener: TcpListener,
) -> (
    JoinHandle<()>,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    mpsc::Receiver<()>,
) {
    let conn_count = Arc::new(AtomicUsize::new(0));
    let timeout_send_count = Arc::new(AtomicUsize::new(0));
    let (conn2_tx, conn2_rx) = mpsc::channel::<()>(2);
    let cc = conn_count.clone();
    let tsc = timeout_send_count.clone();

    let server = tokio::spawn(async move {
        let mut ws1 = accept_ws(&listener).await;
        cc.fetch_add(1, Ordering::SeqCst);
        let sub = recv_json(&mut ws1).await.expect("sub1");
        let rid = sub["headers"]["req_id"].as_str().unwrap().to_string();
        send_json(&mut ws1, &json!({"headers": {"req_id": rid}, "errcode": 0})).await;
        if let Some(frame) = recv_json(&mut ws1).await
            && frame["cmd"] == "aibot_send_msg"
        {
            tsc.fetch_add(1, Ordering::SeqCst);
        }
        tokio::time::sleep(Duration::from_millis(350)).await;
        let _ = ws1.close(None).await;
        drop(ws1);

        let mut ws2 = accept_ws(&listener).await;
        cc.fetch_add(1, Ordering::SeqCst);
        let sub2 = recv_json(&mut ws2).await.expect("sub2");
        let rid2 = sub2["headers"]["req_id"].as_str().unwrap().to_string();
        send_json(
            &mut ws2,
            &json!({"headers": {"req_id": rid2}, "errcode": 0}),
        )
        .await;
        let _ = conn2_tx.send(()).await;

        let mut multi_idx = 0usize;
        while let Some(frame) = recv_json(&mut ws2).await {
            if frame["cmd"] == "aibot_send_msg" {
                let rid = frame["headers"]["req_id"].as_str().unwrap().to_string();
                let content = frame["body"]["markdown"]["content"].as_str().unwrap_or("");
                if content.len() > 2000 {
                    multi_idx += 1;
                    let code = if multi_idx >= 2 { 45009 } else { 0 };
                    send_json(
                        &mut ws2,
                        &json!({"headers": {"req_id": rid}, "errcode": code, "errmsg": "rate"}),
                    )
                    .await;
                } else {
                    send_json(&mut ws2, &json!({"headers": {"req_id": rid}, "errcode": 0})).await;
                }
            }
        }
    });
    (server, conn_count, timeout_send_count, conn2_rx)
}

#[test]
fn wecom_bot_config_validation_and_redaction() {
    let driver = WecomBotDriver::new();
    let desc = driver.descriptor();
    assert_eq!(desc.kind, "wecom_bot");
    assert!(desc.capabilities.outbound && desc.capabilities.inbound && desc.capabilities.photo);
    assert_eq!(
        desc.capabilities.binding_mode,
        ChannelBindingMode::FormWithPairing
    );

    let err = driver
        .validate_and_normalize_config(&json!({"bot_id": TEST_BOT_ID}), None)
        .unwrap_err();
    assert!(matches!(err, ChannelConfigError::MissingField { field } if field == "bot_secret"));

    let normalized = driver
        .validate_and_normalize_config(
            &json!({
                "bot_id": TEST_BOT_ID,
                "bot_secret": TEST_BOT_SECRET,
                "default_chat_id": "group:ops_room"
            }),
            None,
        )
        .expect("valid default config");
    assert_eq!(normalized["ws_url"], "wss://openws.work.weixin.qq.com");
    assert_eq!(normalized["use_default_image"], true);
    assert_eq!(normalized["default_chat_id"], "group:ops_room");

    let edited = driver
        .validate_and_normalize_config(
            &json!({
                "bot_id": TEST_BOT_ID,
                "bot_secret": "   ",
                "ws_url": "ws://127.0.0.1:9001/ws",
                "use_default_image": false
            }),
            Some(&normalized),
        )
        .expect("preserve blank secret on edit");
    assert_eq!(edited["bot_secret"], TEST_BOT_SECRET);
    assert_eq!(edited["use_default_image"], false);

    let redacted = driver.redact_config(&edited);
    assert!(redacted.get("bot_secret").is_none());
    assert_eq!(redacted["has_bot_secret"], true);

    for bad_url in [
        "https://openws.work.weixin.qq.com",
        "http://127.0.0.1:8080",
        "ws://169.254.169.254/latest/meta-data",
        "ws://0.0.0.0:9000/ws",
    ] {
        let err = driver
            .validate_and_normalize_config(
                &json!({
                    "bot_id": TEST_BOT_ID,
                    "bot_secret": TEST_BOT_SECRET,
                    "ws_url": bad_url
                }),
                None,
            )
            .unwrap_err();
        assert!(
            matches!(err, ChannelConfigError::Invalid { ref field, .. } if field == "ws_url"),
            "expected invalid ws_url for {bad_url}, got {err:?}"
        );
    }
}

#[tokio::test]
async fn wecom_bot_subscribes_receives_inbound_and_sends_markdown_with_ack() {
    let (listener, ws_url) = start_listener().await;
    let (server, captured_sends, ready_rx) = spawn_echo_inbound_server(listener).await;
    let (_dir, store) = test_store();
    let (ctx, inbound, _statuses) = inbound_ctx(store);
    let driver = WecomBotDriver::with_ack_timeout(Duration::from_secs(2));
    let account = make_account(&ws_url);
    let cancel = CancellationToken::new();
    let handle = driver
        .spawn_inbound(ctx, account.clone(), cancel.clone())
        .expect("spawns gateway");

    ready_rx.await.expect("server ready");
    tokio::time::timeout(Duration::from_secs(3), async {
        while inbound.lock().len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("received both inbound messages");

    let msgs = inbound.lock().clone();
    assert_eq!(msgs[0].message_id, "m-private-1");
    assert_eq!(msgs[0].platform_user_id, "u_alice");
    assert_eq!(msgs[0].chat_id, "user:u_alice");
    assert_eq!(msgs[0].text.as_deref(), Some("你好机器人"));
    assert_eq!(msgs[1].message_id, "m-group-2");
    assert_eq!(msgs[1].platform_user_id, "u_bob");
    assert_eq!(msgs[1].chat_id, "group:g_ops");
    assert_eq!(msgs[1].text.as_deref(), Some("/status"));

    let send_ctx = test_send_ctx();
    let long_body = "中文段落测试🔥".repeat(400);
    assert!(long_body.len() > 4000);
    assert_eq!(
        send_when_ready(
            &driver,
            &send_ctx,
            &account,
            &target("group:g_ops"),
            &make_msg("长消息标题", &long_body, None),
        )
        .await,
        DeliveryOutcome::Delivered
    );
    assert_eq!(
        driver
            .send(
                &send_ctx,
                &account,
                &target("u_alice"),
                &make_msg("私聊", "收到", None),
            )
            .await,
        DeliveryOutcome::Delivered
    );

    let sends = captured_sends.lock().clone();
    assert!(sends.len() >= 3);
    for frame in &sends[..sends.len() - 1] {
        assert_eq!(frame["body"]["chatid"], "g_ops");
        assert_eq!(frame["body"]["chat_type"], 2);
        assert_eq!(frame["body"]["msgtype"], "markdown");
        let content = frame["body"]["markdown"]["content"].as_str().unwrap();
        assert!(content.len() <= 4000);
    }
    let last = sends.last().unwrap();
    assert_eq!(last["body"]["chatid"], "u_alice");
    assert_eq!(last["body"]["chat_type"], 1);

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("cancel within 5s")
        .expect("join ok");
    server.abort();
}

#[tokio::test]
async fn wecom_bot_uploads_poster_in_512kib_chunks_and_falls_back_on_upload_error() {
    let (listener, ws_url) = start_listener().await;
    let (server, state, ready_rx) = spawn_upload_server(listener).await;
    let (_dir, store) = test_store();
    let (ctx, _inbound, _statuses) = inbound_ctx(store);
    let driver = WecomBotDriver::with_ack_timeout(Duration::from_secs(2));
    let account = make_account(&ws_url);
    let cancel = CancellationToken::new();
    let handle = driver
        .spawn_inbound(ctx, account.clone(), cancel.clone())
        .expect("spawns gateway");
    ready_rx.await.expect("ready");

    let mut poster_bytes = vec![0xFF, 0xD8, 0xFF, 0xE0];
    poster_bytes.resize(UPLOAD_CHUNK_BYTES + 1234, 0xAB);
    let poster = PosterImage {
        bytes: poster_bytes.clone(),
        content_type: "image/jpeg".to_string(),
        filename: "poster.jpg".to_string(),
    };
    let send_ctx = test_send_ctx();
    assert_eq!(
        send_when_ready(
            &driver,
            &send_ctx,
            &account,
            &target("user:u1"),
            &make_msg("新片入库", "沙丘 2 已就绪", Some(poster.clone())),
        )
        .await,
        DeliveryOutcome::Delivered
    );

    let init = state.init_frame.lock().clone().expect("init sent");
    assert_eq!(init["body"]["type"], "image");
    assert_eq!(init["body"]["total_size"], poster_bytes.len());
    assert_eq!(init["body"]["total_chunks"], 2);
    let md5 = init["body"]["md5"].as_str().expect("md5 hex");
    assert_eq!(md5.len(), 32);
    assert!(
        md5.chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );

    let chunks = state.chunk_frames.lock().clone();
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0]["body"]["chunk_index"], 0);
    assert_eq!(chunks[1]["body"]["chunk_index"], 1);
    let mut reassembled = Vec::new();
    for ch in &chunks {
        let b64 = ch["body"]["base64_data"].as_str().unwrap();
        reassembled.extend(
            base64::engine::general_purpose::STANDARD
                .decode(b64)
                .unwrap(),
        );
    }
    assert_eq!(reassembled, poster_bytes);

    let sends = state.send_frames.lock().clone();
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[0]["body"]["msgtype"], "image");
    assert_eq!(sends[0]["body"]["image"]["media_id"], "media-xyz");
    assert_eq!(sends[1]["body"]["msgtype"], "markdown");

    state.send_frames.lock().clear();
    state.fail_upload.store(true, Ordering::SeqCst);
    assert_eq!(
        driver
            .send(
                &send_ctx,
                &account,
                &target("user:u1"),
                &make_msg("回退标题", "应降级为纯文本", Some(poster)),
            )
            .await,
        DeliveryOutcome::Delivered
    );
    let fallback_sends = state.send_frames.lock().clone();
    assert_eq!(fallback_sends.len(), 1);
    assert_eq!(fallback_sends[0]["body"]["msgtype"], "markdown");

    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    server.abort();
}

#[tokio::test]
async fn wecom_bot_returns_unknown_on_ack_timeout_and_reconnects_after_drop() {
    let (listener, ws_url) = start_listener().await;
    let (server, conn_count, timeout_send_count, mut conn2_rx) =
        spawn_reconnect_server(listener).await;
    let (_dir, store) = test_store();
    let (ctx, _inbound, _statuses) = inbound_ctx(store);
    let driver = WecomBotDriver::with_ack_timeout(Duration::from_millis(200));
    let account = make_account(&ws_url);
    let cancel = CancellationToken::new();
    let handle = driver
        .spawn_inbound(ctx, account.clone(), cancel.clone())
        .expect("spawns gateway");

    let send_ctx = test_send_ctx();
    let timed_out = send_when_ready(
        &driver,
        &send_ctx,
        &account,
        &target("u1"),
        &make_msg("t", "ack?", None),
    )
    .await;
    assert!(
        matches!(timed_out, DeliveryOutcome::Unknown { .. }),
        "got {timed_out:?}"
    );
    assert_eq!(timeout_send_count.load(Ordering::SeqCst), 1);

    tokio::time::timeout(Duration::from_secs(5), conn2_rx.recv())
        .await
        .expect("reconnected within 5s")
        .expect("conn2 signal");
    assert_eq!(conn_count.load(Ordering::SeqCst), 2);

    assert_eq!(
        send_when_ready(
            &driver,
            &send_ctx,
            &account,
            &target("u1"),
            &make_msg("ok", "after reconnect", None),
        )
        .await,
        DeliveryOutcome::Delivered
    );

    let long = "块".repeat(2200);
    let partial = driver
        .send(
            &send_ctx,
            &account,
            &target("u1"),
            &make_msg("多块", &long, None),
        )
        .await;
    assert!(
        matches!(partial, DeliveryOutcome::Unknown { .. }),
        "expected Unknown on chunk>0 failure, got {partial:?}"
    );

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("cancel within 5s")
        .expect("join ok");
    server.abort();
}

#[tokio::test]
async fn wecom_bot_marks_stale_and_stops_on_auth_invalid_subscribe() {
    let (listener, ws_url) = start_listener().await;
    let conn_count = Arc::new(AtomicUsize::new(0));
    let cc = conn_count.clone();
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        cc.fetch_add(1, Ordering::SeqCst);
        let sub = recv_json(&mut ws).await.expect("sub");
        let rid = sub["headers"]["req_id"].as_str().unwrap().to_string();
        send_json(
            &mut ws,
            &json!({
                "headers": {"req_id": rid},
                "errcode": 40013,
                "errmsg": format!("invalid secret {TEST_BOT_SECRET}")
            }),
        )
        .await;
        let _ = ws.close(None).await;
    });

    let (_dir, store) = test_store();
    let (ctx, _inbound, statuses) = inbound_ctx(store);
    let driver = WecomBotDriver::with_ack_timeout(Duration::from_secs(1));
    let account = make_account(&ws_url);
    let cancel = CancellationToken::new();
    let handle = driver
        .spawn_inbound(ctx, account, cancel.clone())
        .expect("spawns gateway");

    tokio::time::timeout(Duration::from_secs(3), handle)
        .await
        .expect("exits promptly on auth failure")
        .expect("join ok");
    let recorded = statuses.lock().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, NotificationChannelStatus::Stale);
    let reason = recorded[0].1.as_deref().unwrap_or("");
    assert!(!reason.contains(TEST_BOT_SECRET), "secret leaked: {reason}");
    assert_eq!(conn_count.load(Ordering::SeqCst), 1);
    server.abort();
}
