//! Lifecycle, hub integration, one-shot `test_channel`, and upload error tests for `wecom_bot`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use api::Store;
use api::blocking_budget::BlockingBudget;
use api::media_posters::{MediaPosterSource, PosterBytes, PosterError};
use api::notifications::driver::{
    ChannelAccountRuntime, ChannelDriver, ChannelRegistry, DeliveryOutcome, InboundContext,
    InboundMessage, OutboundTarget, PosterImage, RenderedOutbound, SendContext,
};
use api::notifications::drivers::wecom_bot::WecomBotDriver;
use api::notifications::hub::NotificationHub;
use domain::{
    CategorySubscription, MediaId, NotificationCategory, NotificationChannelId,
    NotificationChannelStatus, NotificationMessage, NotificationOwnerScope, NotificationSeverity,
};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::{Value, json};
use store::NewNotificationChannel;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

const TEST_BOT_ID: &str = "aibot_life_001";
const TEST_BOT_SECRET: &str = "SECRET_LIFE_TOKEN_ABC";

type WsConn = tokio_tungstenite::WebSocketStream<TcpStream>;

struct EmptyPosters;

#[async_trait::async_trait]
impl MediaPosterSource for EmptyPosters {
    async fn cached(&self, _media_id: MediaId) -> Result<Option<PosterBytes>, PosterError> {
        Ok(None)
    }

    async fn get(&self, _media_id: MediaId) -> Result<PosterBytes, PosterError> {
        Err(PosterError::NotFound)
    }
}

fn test_store() -> (tempfile::TempDir, Arc<Store>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::open(dir.path().join("data")).expect("open store");
    (dir, Arc::new(store))
}

async fn send_json(ws: &mut WsConn, value: &Value) {
    ws.send(Message::Text(value.to_string().into()))
        .await
        .expect("send json");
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

async fn start_listener() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    (listener, format!("ws://{addr}"))
}

fn make_hub(store: Arc<Store>, driver: Arc<dyn ChannelDriver>) -> NotificationHub {
    let mut registry = ChannelRegistry::new();
    registry.register(driver);
    NotificationHub::for_test(
        store,
        Arc::new(registry),
        Arc::new(EmptyPosters),
        Arc::new(BlockingBudget::new(2)),
        None,
        Arc::new(AtomicBool::new(true)),
        None,
    )
}

async fn send_when_ready(
    driver: &WecomBotDriver,
    ctx: &SendContext,
    account: &ChannelAccountRuntime,
    target: &OutboundTarget,
    msg: &RenderedOutbound,
) -> DeliveryOutcome {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let out = driver.send(ctx, account, target, msg).await;
        if matches!(&out, DeliveryOutcome::Retryable { reason, .. } if reason == "wecom_bot connection is not ready")
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(15)).await;
            continue;
        }
        return out;
    }
}

async fn spawn_upload_error_server(
    listener: TcpListener,
) -> (
    JoinHandle<()>,
    Arc<AtomicUsize>,
    Arc<AtomicBool>,
    Arc<AtomicUsize>,
    oneshot::Receiver<()>,
) {
    let chunk_attempts = Arc::new(AtomicUsize::new(0));
    let mode_auth_invalid = Arc::new(AtomicBool::new(true));
    let fallback_sends = Arc::new(AtomicUsize::new(0));
    let (ready_tx, ready_rx) = oneshot::channel::<()>();
    let (ca, mode_c, fb_c) = (
        chunk_attempts.clone(),
        mode_auth_invalid.clone(),
        fallback_sends.clone(),
    );
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut ws = tokio_tungstenite::accept_async(stream).await.expect("ws");
        let sub = recv_json(&mut ws).await.expect("sub");
        let rid = sub["headers"]["req_id"].as_str().unwrap().to_string();
        send_json(&mut ws, &json!({"headers": {"req_id": rid}, "errcode": 0})).await;
        let _ = ready_tx.send(());

        while let Some(frame) = recv_json(&mut ws).await {
            let cmd = frame["cmd"].as_str().unwrap_or_default();
            let rid = frame["headers"]["req_id"].as_str().unwrap().to_string();
            match cmd {
                "aibot_upload_media_init" => {
                    send_json(
                        &mut ws,
                        &json!({"headers": {"req_id": rid}, "errcode": 0, "body": {"upload_id": "u1"}}),
                    )
                    .await;
                }
                "aibot_upload_media_chunk" => {
                    ca.fetch_add(1, Ordering::SeqCst);
                    if mode_c.load(Ordering::SeqCst) {
                        send_json(
                            &mut ws,
                            &json!({"headers": {"req_id": rid}, "errcode": 40013, "errmsg": "bad secret"}),
                        )
                        .await;
                    }
                }
                "aibot_send_msg" => {
                    fb_c.fetch_add(1, Ordering::SeqCst);
                    send_json(&mut ws, &json!({"headers": {"req_id": rid}, "errcode": 0})).await;
                }
                _ => {}
            }
        }
    });
    (
        server,
        chunk_attempts,
        mode_auth_invalid,
        fallback_sends,
        ready_rx,
    )
}

#[tokio::test]
async fn wecom_bot_hub_sends_outbound_without_inbound_when_interactive_disabled() {
    let (listener, ws_url) = start_listener().await;
    let received_sends = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sends_c = received_sends.clone();
    let (sub_tx, sub_rx) = oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut ws = tokio_tungstenite::accept_async(stream).await.expect("ws");
        let sub = recv_json(&mut ws).await.expect("sub");
        let rid = sub["headers"]["req_id"].as_str().unwrap().to_string();
        send_json(&mut ws, &json!({"headers": {"req_id": rid}, "errcode": 0})).await;
        send_json(
            &mut ws,
            &json!({
                "cmd": "aibot_msg_callback",
                "headers": {"req_id": "in-disabled-1"},
                "body": {
                    "msgid": "m-ignored-1",
                    "chattype": "single",
                    "from": {"userid": "u_stranger"},
                    "msgtype": "text",
                    "text": {"content": "should be ignored"}
                }
            }),
        )
        .await;
        let _ = sub_tx.send(());
        while let Some(frame) = recv_json(&mut ws).await {
            if frame["cmd"] == "aibot_send_msg" {
                let rid = frame["headers"]["req_id"].as_str().unwrap().to_string();
                sends_c.lock().push(frame);
                send_json(&mut ws, &json!({"headers": {"req_id": rid}, "errcode": 0})).await;
            }
        }
    });

    let (_dir, store) = test_store();
    let cfg = json!({
        "bot_id": TEST_BOT_ID,
        "bot_secret": TEST_BOT_SECRET,
        "default_chat_id": "user:u_owner",
        "ws_url": ws_url,
        "use_default_image": false,
    });
    store
        .create_notification_channel(&NewNotificationChannel {
            id: None,
            kind: "wecom_bot".to_string(),
            name: "Outbound Only Bot".to_string(),
            enabled: true,
            interactive_enabled: false,
            categories: CategorySubscription::default_subscription(),
            config_json: cfg.to_string(),
            state_json: None,
            owner_scope: NotificationOwnerScope::Global,
            owner_user_id: None,
        })
        .expect("create channel");

    let driver = Arc::new(WecomBotDriver::with_ack_timeout(Duration::from_secs(2)));
    let hub = make_hub(store, driver);
    let inbound_hits = Arc::new(Mutex::new(Vec::<InboundMessage>::new()));
    let hits_c = inbound_hits.clone();
    hub.set_inbound_handler(Arc::new(move |msg| {
        let hits_c = hits_c.clone();
        Box::pin(async move {
            hits_c.lock().push(msg);
        })
    }));

    hub.start_all().await;
    tokio::time::timeout(Duration::from_secs(3), sub_rx)
        .await
        .expect("gateway subscribed even when interactive_enabled=false")
        .expect("sub signal");

    hub.publish(NotificationMessage {
        event_id: "evt-out-only".to_string(),
        category: NotificationCategory::Transfer,
        event_kind: "transfer.completed".to_string(),
        severity: NotificationSeverity::Info,
        title: "入库通知".to_string(),
        body: "仅出站模式可发送".to_string(),
        poster: None,
        deep_link: None,
        owner_user_id: None,
        source_plugin_id: None,
        dedupe_key: None,
        occurred_at_ms: 1_700_000_000_000,
    });

    tokio::time::timeout(Duration::from_secs(3), async {
        while received_sends.lock().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("outbound message delivered via hub");

    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        inbound_hits.lock().is_empty(),
        "inbound callback must not be dispatched when interactive_enabled=false"
    );

    hub.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn wecom_bot_test_channel_one_shot_when_no_session_exists() {
    let (listener, ws_url) = start_listener().await;
    let saw_subscribe = Arc::new(AtomicBool::new(false));
    let saw_send = Arc::new(AtomicBool::new(false));
    let saw_close = Arc::new(AtomicBool::new(false));
    let (sub_c, send_c, close_c) = (saw_subscribe.clone(), saw_send.clone(), saw_close.clone());

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut ws = tokio_tungstenite::accept_async(stream).await.expect("ws");
        let sub = recv_json(&mut ws).await.expect("sub");
        assert_eq!(sub["cmd"], "aibot_subscribe");
        sub_c.store(true, Ordering::SeqCst);
        let rid = sub["headers"]["req_id"].as_str().unwrap().to_string();
        send_json(&mut ws, &json!({"headers": {"req_id": rid}, "errcode": 0})).await;

        while let Some(msg) = ws.next().await {
            match msg {
                Ok(Message::Text(text)) => {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    if frame["cmd"] == "aibot_send_msg" {
                        send_c.store(true, Ordering::SeqCst);
                        let rid = frame["headers"]["req_id"].as_str().unwrap().to_string();
                        send_json(&mut ws, &json!({"headers": {"req_id": rid}, "errcode": 0}))
                            .await;
                    }
                }
                Ok(Message::Close(_)) => {
                    close_c.store(true, Ordering::SeqCst);
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });

    let (_dir, store) = test_store();
    let driver = Arc::new(WecomBotDriver::with_ack_timeout(Duration::from_secs(2)));
    let hub = make_hub(store, driver);
    let outcome = hub
        .test_channel(
            "wecom_bot",
            &json!({
                "bot_id": TEST_BOT_ID,
                "bot_secret": TEST_BOT_SECRET,
                "default_chat_id": "user:u_test",
                "ws_url": ws_url,
                "use_default_image": false,
            }),
            None,
            None,
        )
        .await
        .expect("test_channel succeeds");
    assert_eq!(outcome, DeliveryOutcome::Delivered);
    let _ = tokio::time::timeout(Duration::from_secs(3), server).await;
    assert!(saw_subscribe.load(Ordering::SeqCst));
    assert!(saw_send.load(Ordering::SeqCst));
    assert!(saw_close.load(Ordering::SeqCst));
}

#[tokio::test]
async fn wecom_bot_upload_auth_invalid_and_timeout_fail_fast_without_retry() {
    let (listener, ws_url) = start_listener().await;
    let (server, chunk_attempts, mode_auth_invalid, fallback_sends, ready_rx) =
        spawn_upload_error_server(listener).await;
    let (_dir, store) = test_store();
    let driver = WecomBotDriver::with_ack_timeout(Duration::from_millis(180));
    let account = ChannelAccountRuntime {
        id: NotificationChannelId::new(),
        kind: "wecom_bot".to_string(),
        name: "bot".to_string(),
        enabled: true,
        interactive_enabled: false,
        categories: CategorySubscription::default_subscription(),
        config: json!({
            "bot_id": TEST_BOT_ID,
            "bot_secret": TEST_BOT_SECRET,
            "ws_url": ws_url,
            "use_default_image": false,
        }),
        state: json!({}),
        status: NotificationChannelStatus::Active,
        revision: 1,
    };
    let cancel = CancellationToken::new();
    let handle = driver
        .spawn_inbound(
            InboundContext {
                store,
                self_listen: None,
                on_inbound: Arc::new(|_| Box::pin(async {})),
                on_state_update: Arc::new(|_, _| {}),
                on_status_change: Arc::new(|_, _, _| {}),
            },
            account.clone(),
            cancel.clone(),
        )
        .expect("gateway");
    ready_rx.await.expect("ready");

    let send_ctx = SendContext {
        self_listen: None,
        http_work: Arc::new(BlockingBudget::new(2)),
        on_state_update: Arc::new(|_, _| {}),
    };
    let msg = RenderedOutbound {
        event_id: "evt-img".to_string(),
        category: NotificationCategory::Library,
        event_kind: "library.added".to_string(),
        severity: NotificationSeverity::Info,
        title: "图".to_string(),
        body: "测试".to_string(),
        poster: Some(PosterImage {
            bytes: vec![0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3],
            content_type: "image/jpeg".to_string(),
            filename: "p.jpg".to_string(),
        }),
        deep_link: None,
        buttons: Vec::new(),
    };
    let target = OutboundTarget {
        chat_id: "user:u1".to_string(),
        thread_id: None,
        platform_user_id: None,
    };

    let auth_out = send_when_ready(&driver, &send_ctx, &account, &target, &msg).await;
    assert!(
        matches!(
            auth_out,
            DeliveryOutcome::Permanent {
                auth_invalid: true,
                ..
            }
        ),
        "expected auth_invalid, got {auth_out:?}"
    );
    assert_eq!(chunk_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(fallback_sends.load(Ordering::SeqCst), 0);

    mode_auth_invalid.store(false, Ordering::SeqCst);
    chunk_attempts.store(0, Ordering::SeqCst);
    let started = Instant::now();
    let timeout_out = driver.send(&send_ctx, &account, &target, &msg).await;
    assert_eq!(timeout_out, DeliveryOutcome::Delivered);
    assert_eq!(chunk_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(fallback_sends.load(Ordering::SeqCst), 1);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "chunk timeout retried instead of failing fast: {:?}",
        started.elapsed()
    );

    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    server.abort();
}

#[tokio::test]
async fn wecom_bot_inbound_reply_via_send_does_not_deadlock() {
    let (listener, ws_url) = start_listener().await;
    let reply_acked = Arc::new(AtomicBool::new(false));
    let reply_acked_c = reply_acked.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut ws = tokio_tungstenite::accept_async(stream).await.expect("ws");
        let sub = recv_json(&mut ws).await.expect("sub");
        let rid = sub["headers"]["req_id"].as_str().unwrap().to_string();
        send_json(&mut ws, &json!({"headers": {"req_id": rid}, "errcode": 0})).await;
        send_json(
            &mut ws,
            &json!({
                "cmd": "aibot_msg_callback",
                "headers": {"req_id": "in-reply-1"},
                "body": {
                    "msgid": "m-reply-1",
                    "chattype": "single",
                    "from": {"userid": "u_alice"},
                    "msgtype": "text",
                    "text": {"content": "/ping"}
                }
            }),
        )
        .await;
        while let Some(frame) = recv_json(&mut ws).await {
            if frame["cmd"] == "aibot_send_msg" {
                let rid = frame["headers"]["req_id"].as_str().unwrap().to_string();
                send_json(&mut ws, &json!({"headers": {"req_id": rid}, "errcode": 0})).await;
                reply_acked_c.store(true, Ordering::SeqCst);
            }
        }
    });

    let (_dir, store) = test_store();
    let driver = Arc::new(WecomBotDriver::with_ack_timeout(Duration::from_millis(800)));
    let account = ChannelAccountRuntime {
        id: NotificationChannelId::new(),
        kind: "wecom_bot".to_string(),
        name: "reply-bot".to_string(),
        enabled: true,
        interactive_enabled: true,
        categories: CategorySubscription::default_subscription(),
        config: json!({
            "bot_id": TEST_BOT_ID,
            "bot_secret": TEST_BOT_SECRET,
            "ws_url": ws_url,
            "use_default_image": false,
        }),
        state: json!({}),
        status: NotificationChannelStatus::Active,
        revision: 1,
    };
    let send_ctx = SendContext {
        self_listen: None,
        http_work: Arc::new(BlockingBudget::new(2)),
        on_state_update: Arc::new(|_, _| {}),
    };
    let (done_tx, done_rx) = oneshot::channel::<DeliveryOutcome>();
    let done_slot = Arc::new(Mutex::new(Some(done_tx)));
    let driver_c = driver.clone();
    let account_c = account.clone();
    let started = Instant::now();
    let cancel = CancellationToken::new();
    let handle = driver
        .spawn_inbound(
            InboundContext {
                store,
                self_listen: None,
                on_inbound: Arc::new(move |msg| {
                    let driver_c = driver_c.clone();
                    let account_c = account_c.clone();
                    let send_ctx = send_ctx.clone();
                    let done_slot = done_slot.clone();
                    Box::pin(async move {
                        let out = driver_c
                            .send(
                                &send_ctx,
                                &account_c,
                                &OutboundTarget {
                                    chat_id: msg.chat_id,
                                    thread_id: None,
                                    platform_user_id: Some(msg.platform_user_id),
                                },
                                &RenderedOutbound {
                                    event_id: "evt-reply".to_string(),
                                    category: NotificationCategory::Other,
                                    event_kind: "reply".to_string(),
                                    severity: NotificationSeverity::Info,
                                    title: "pong".to_string(),
                                    body: "ok".to_string(),
                                    poster: None,
                                    deep_link: None,
                                    buttons: Vec::new(),
                                },
                            )
                            .await;
                        if let Some(tx) = done_slot.lock().take() {
                            let _ = tx.send(out);
                        }
                    })
                }),
                on_state_update: Arc::new(|_, _| {}),
                on_status_change: Arc::new(|_, _, _| {}),
            },
            account,
            cancel.clone(),
        )
        .expect("gateway");

    let outcome = tokio::time::timeout(Duration::from_secs(1), done_rx)
        .await
        .expect("inbound reply deadlocked instead of completing in <1s")
        .expect("oneshot");
    assert_eq!(outcome, DeliveryOutcome::Delivered);
    assert!(reply_acked.load(Ordering::SeqCst));
    assert!(started.elapsed() < Duration::from_secs(1));

    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    server.abort();
}

#[tokio::test]
async fn wecom_bot_forces_reconnect_after_two_missed_ping_acks() {
    let (listener, ws_url) = start_listener().await;
    let conn_count = Arc::new(AtomicUsize::new(0));
    let (reconn_tx, reconn_rx) = oneshot::channel::<()>();
    let cc = conn_count.clone();
    let reconn_tx = Arc::new(Mutex::new(Some(reconn_tx)));
    let server = tokio::spawn(async move {
        let (stream1, _) = listener.accept().await.expect("accept 1");
        cc.fetch_add(1, Ordering::SeqCst);
        let mut ws1 = tokio_tungstenite::accept_async(stream1).await.expect("ws1");
        let sub1 = recv_json(&mut ws1).await.expect("sub1");
        let rid1 = sub1["headers"]["req_id"].as_str().unwrap().to_string();
        send_json(
            &mut ws1,
            &json!({"headers": {"req_id": rid1}, "errcode": 0}),
        )
        .await;
        // Keep conn1 open and silently ignore all pings.
        let keep_open = tokio::spawn(async move { while let Some(Ok(_)) = ws1.next().await {} });

        let (stream2, _) = listener.accept().await.expect("accept 2");
        cc.fetch_add(1, Ordering::SeqCst);
        let mut ws2 = tokio_tungstenite::accept_async(stream2).await.expect("ws2");
        let sub2 = recv_json(&mut ws2).await.expect("sub2");
        let rid2 = sub2["headers"]["req_id"].as_str().unwrap().to_string();
        send_json(
            &mut ws2,
            &json!({"headers": {"req_id": rid2}, "errcode": 0}),
        )
        .await;
        if let Some(tx) = reconn_tx.lock().take() {
            let _ = tx.send(());
        }
        let _ = ws2.close(None).await;
        keep_open.abort();
    });

    let (_dir, store) = test_store();
    let driver = WecomBotDriver::with_heartbeat_interval(Duration::from_millis(60));
    let account = ChannelAccountRuntime {
        id: NotificationChannelId::new(),
        kind: "wecom_bot".to_string(),
        name: "hb-bot".to_string(),
        enabled: true,
        interactive_enabled: false,
        categories: CategorySubscription::default_subscription(),
        config: json!({
            "bot_id": TEST_BOT_ID,
            "bot_secret": TEST_BOT_SECRET,
            "ws_url": ws_url,
            "use_default_image": false,
        }),
        state: json!({}),
        status: NotificationChannelStatus::Active,
        revision: 1,
    };
    let cancel = CancellationToken::new();
    let handle = driver
        .spawn_inbound(
            InboundContext {
                store,
                self_listen: None,
                on_inbound: Arc::new(|_| Box::pin(async {})),
                on_state_update: Arc::new(|_, _| {}),
                on_status_change: Arc::new(|_, _, _| {}),
            },
            account,
            cancel.clone(),
        )
        .expect("gateway");

    tokio::time::timeout(Duration::from_secs(3), reconn_rx)
        .await
        .expect("expected reconnect after 2 missed ping ACKs")
        .expect("reconn signal");
    assert_eq!(conn_count.load(Ordering::SeqCst), 2);

    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    server.abort();
}
