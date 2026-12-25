//! Integration tests for Personal WeChat iLink (`weixin_ilink`) driver and QR binding state machine.

mod guards {
    //! Additional security & edge-case tests for `weixin_ilink` review fixes.

    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use api::notifications::driver::{
        ChannelAccountRuntime, ChannelDriver, DeliveryOutcome, InboundContext, OutboundTarget,
        PosterImage, RenderedOutbound, SendContext,
    };
    use api::notifications::drivers::weixin_ilink::WeixinIlinkDriver;
    use api::notifications::drivers::weixin_ilink_binding::{
        BindingFlowStatus, WeixinBindingManager, WeixinBindingResult,
    };
    use axum::Json;
    use axum::extract::Query;
    use axum::http::StatusCode;
    use axum::response::Response;
    use axum::routing::{get, post};
    use axum::{Router, body::Body};
    use domain::{
        CategorySubscription, NotificationCategory, NotificationChannelId,
        NotificationChannelStatus, NotificationSeverity,
    };
    use parking_lot::Mutex;
    use serde_json::{Value, json};
    use tokio_util::sync::CancellationToken;

    use super::{
        TEST_BOT_ID, TEST_BOT_TOKEN, TEST_OWNER_ID, spawn_fake_server, test_send_ctx, test_store,
        wait_for,
    };

    fn account_without_bound_user(base_url: &str, cdn_base_url: &str) -> ChannelAccountRuntime {
        ChannelAccountRuntime {
            id: NotificationChannelId::new(),
            kind: "weixin_ilink".to_string(),
            name: "Unbound WeChat".to_string(),
            enabled: true,
            interactive_enabled: true,
            categories: CategorySubscription::default(),
            config: json!({
                "base_url": base_url,
                "cdn_base_url": cdn_base_url,
                "bot_token": TEST_BOT_TOKEN,
                "bot_id": TEST_BOT_ID,
                "use_default_image": true,
            }),
            state: json!({}),
            status: NotificationChannelStatus::Active,
            revision: 1,
        }
    }

    fn msg_with_poster(poster: Option<PosterImage>) -> RenderedOutbound {
        RenderedOutbound {
            event_id: "evt-guard-1".to_string(),
            category: NotificationCategory::Transfer,
            event_kind: "transfer.completed".to_string(),
            severity: NotificationSeverity::Info,
            title: "Title".to_string(),
            body: "Body".to_string(),
            poster,
            deep_link: None,
            buttons: Vec::new(),
        }
    }

    #[tokio::test]
    async fn unset_bound_user_id_never_persists_context_token_and_cancel_suppresses_cursor() {
        let (_dir, store) = test_store();
        let poll_idx = Arc::new(AtomicUsize::new(0));
        let router = Router::new().route(
            "/ilink/bot/getupdates",
            post({
                let poll_idx = poll_idx.clone();
                move || {
                    let poll_idx = poll_idx.clone();
                    async move {
                        if poll_idx.fetch_add(1, Ordering::SeqCst) == 0 {
                            Json(json!({
                                "ret": 0,
                                "get_updates_buf": "cursor_after_batch",
                                "msgs": [{
                                    "message_id": "m1",
                                    "message_type": 1,
                                    "from_user_id": "stranger@im.wechat",
                                    "context_token": "STRANGER_SHOULD_NOT_SAVE",
                                    "item_list": [{ "type": 1, "text_item": { "text": "hello" } }]
                                }]
                            }))
                        } else {
                            tokio::time::sleep(Duration::from_millis(120)).await;
                            Json(json!({ "ret": 0, "msgs": [], "get_updates_buf": "" }))
                        }
                    }
                }
            }),
        );
        let (base_url, server) = spawn_fake_server(router).await;
        let driver = WeixinIlinkDriver::with_poll_timeout(Duration::from_millis(300));
        let account = account_without_bound_user(&base_url, &format!("{base_url}/c2c"));
        let saved_state = Arc::new(Mutex::new(json!({})));
        let cancel = CancellationToken::new();
        let ctx = InboundContext {
            store: store.clone(),
            self_listen: None,
            on_inbound: Arc::new(|_| Box::pin(async {})),
            on_state_update: {
                let saved_state = saved_state.clone();
                Arc::new(move |_, val| *saved_state.lock() = val)
            },
            on_status_change: Arc::new(|_, _, _| {}),
        };
        let handle = driver
            .spawn_inbound(ctx, account.clone(), cancel.clone())
            .expect("spawn inbound");
        wait_for("sync_buf saved without context_token", || {
            saved_state.lock().get("sync_buf").and_then(Value::as_str) == Some("cursor_after_batch")
        })
        .await;
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        assert!(
            saved_state.lock().get("context_token").is_none(),
            "context_token must never be saved when bound_user_id is unset"
        );

        // Cancellation during on_inbound dispatch must suppress sync_buf commit.
        poll_idx.store(0, Ordering::SeqCst);
        let cancel2 = CancellationToken::new();
        let state2 = Arc::new(Mutex::new(json!({})));
        let cancel_in_cb = cancel2.clone();
        let ctx2 = InboundContext {
            store,
            self_listen: None,
            on_inbound: Arc::new(move |_| {
                let cancel_in_cb = cancel_in_cb.clone();
                Box::pin(async move {
                    cancel_in_cb.cancel();
                })
            }),
            on_state_update: {
                let state2 = state2.clone();
                Arc::new(move |_, val| *state2.lock() = val)
            },
            on_status_change: Arc::new(|_, _, _| {}),
        };
        let handle2 = driver
            .spawn_inbound(ctx2, account, cancel2)
            .expect("spawn inbound 2");
        tokio::time::timeout(Duration::from_secs(2), handle2)
            .await
            .expect("loop exited after cancel")
            .expect("joined");
        assert!(
            state2.lock().get("sync_buf").is_none(),
            "sync_buf must not commit when cancelled during batch dispatch"
        );
        server.abort();
    }

    #[tokio::test]
    async fn ret_zero_with_errcode_minus_14_marks_stale_and_auth_invalid() {
        let (_dir, store) = test_store();
        let router = Router::new()
            .route(
                "/ilink/bot/getupdates",
                post(|| async { Json(json!({ "ret": 0, "errcode": -14, "errmsg": "expired" })) }),
            )
            .route(
                "/ilink/bot/sendmessage",
                post(|| async { Json(json!({ "ret": 0, "errcode": -14, "errmsg": "expired" })) }),
            );
        let (base_url, server) = spawn_fake_server(router).await;
        let driver = WeixinIlinkDriver::with_poll_timeout(Duration::from_millis(300));
        let mut account = account_without_bound_user(&base_url, &format!("{base_url}/c2c"));
        account.state = json!({ "context_token": "CTX" });

        let statuses = Arc::new(Mutex::new(Vec::new()));
        let ctx = InboundContext {
            store,
            self_listen: None,
            on_inbound: Arc::new(|_| Box::pin(async {})),
            on_state_update: Arc::new(|_, _| {}),
            on_status_change: {
                let statuses = statuses.clone();
                Arc::new(move |id, st, _| statuses.lock().push((id, st)))
            },
        };
        let handle = driver
            .spawn_inbound(ctx, account.clone(), CancellationToken::new())
            .expect("spawn inbound");
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("poller stopped on errcode -14")
            .expect("joined");
        assert_eq!(
            statuses.lock().as_slice(),
            &[(account.id, NotificationChannelStatus::Stale)]
        );

        let out = driver
            .send(
                &test_send_ctx(),
                &account,
                &OutboundTarget {
                    chat_id: TEST_OWNER_ID.to_string(),
                    thread_id: None,
                    platform_user_id: Some(TEST_OWNER_ID.to_string()),
                },
                &msg_with_poster(None),
            )
            .await;
        assert!(matches!(
            out,
            DeliveryOutcome::Permanent {
                auth_invalid: true,
                ..
            }
        ));
        server.abort();
    }

    #[tokio::test]
    async fn qr_submit_requires_need_input_rejects_bad_baseurl_and_serializes_begin_flow() {
        let confirmed = Arc::new(Mutex::new(Vec::<WeixinBindingResult>::new()));
        let qr_seq = Arc::new(AtomicUsize::new(0));
        let router = Router::new()
            .route(
                "/ilink/bot/get_bot_qrcode",
                post({
                    let qr_seq = qr_seq.clone();
                    move || {
                        let qr_seq = qr_seq.clone();
                        async move {
                            let idx = qr_seq.fetch_add(1, Ordering::SeqCst) + 1;
                            tokio::time::sleep(Duration::from_millis(40)).await;
                            Json(json!({
                                "qrcode": format!("q_{idx}"),
                                "qrcode_img_content": format!("https://qr.example/{idx}")
                            }))
                        }
                    }
                }),
            )
            .route(
                "/ilink/bot/get_qrcode_status",
                get(|Query(params): Query<HashMap<String, String>>| async move {
                    match params.get("qrcode").map(String::as_str) {
                        Some("q_1" | "q_2") => {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            Json(json!({ "status": "wait" }))
                        }
                        _ => Json(json!({
                            "status": "confirmed",
                            "ilink_bot_id": TEST_BOT_ID,
                            "bot_token": TEST_BOT_TOKEN,
                            "ilink_user_id": TEST_OWNER_ID,
                            "baseurl": "http://169.254.169.254/latest",
                        })),
                    }
                }),
            );
        let (base_url, server) = spawn_fake_server(router).await;
        let mgr = Arc::new(
            WeixinBindingManager::new({
                let confirmed = confirmed.clone();
                Arc::new(move |res| {
                    let confirmed = confirmed.clone();
                    Box::pin(async move {
                        confirmed.lock().push(res);
                        Ok(NotificationChannelId::new())
                    })
                })
            })
            .with_poll_interval(Duration::from_millis(15))
            .with_poll_timeout(Duration::from_secs(1)),
        );

        // Concurrent begin_flow calls must serialize so only one flow remains active.
        let (r1, r2) = tokio::join!(
            mgr.begin_flow(Some(base_url.clone()), vec![], None),
            mgr.begin_flow(Some(base_url.clone()), vec![], None)
        );
        let f1 = r1.expect("flow 1");
        let f2 = r2.expect("flow 2");
        let active_count = [&f1, &f2]
            .iter()
            .filter(|f| {
                mgr.get_flow(&f.flow_id)
                    .is_some_and(|s| !s.status.is_terminal())
            })
            .count();
        assert_eq!(active_count, 1, "only one flow may remain active");

        // submit_input must reject Pending state.
        let active_id = if mgr.get_flow(&f1.flow_id).unwrap().status == BindingFlowStatus::Pending {
            &f1.flow_id
        } else {
            &f2.flow_id
        };
        assert!(mgr.submit_input(active_id, "123456").is_err());

        // Malicious payload.baseurl (169.254.169.254) must NOT be accepted.
        let f3 = mgr
            .begin_flow(Some(base_url.clone()), vec![], None)
            .await
            .expect("flow 3");
        wait_for("flow 3 confirmed", || {
            mgr.get_flow(&f3.flow_id)
                .is_some_and(|s| s.status == BindingFlowStatus::Confirmed)
        })
        .await;
        assert_eq!(confirmed.lock()[0].base_url, base_url);

        mgr.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn cdn_upload_does_not_follow_redirects_and_falls_back_to_text() {
        let redirect_hits = Arc::new(AtomicUsize::new(0));
        let sent_types = Arc::new(Mutex::new(Vec::<i64>::new()));
        let router = Router::new()
            .route(
                "/ilink/bot/getuploadurl",
                post(|| async { Json(json!({ "upload_param": "UP1" })) }),
            )
            .route(
                "/c2c/upload",
                post(|| async {
                    Response::builder()
                        .status(StatusCode::TEMPORARY_REDIRECT)
                        .header("location", "/c2c/redirected")
                        .body(Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/c2c/redirected",
                post({
                    let redirect_hits = redirect_hits.clone();
                    move || {
                        let redirect_hits = redirect_hits.clone();
                        async move {
                            redirect_hits.fetch_add(1, Ordering::SeqCst);
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("x-encrypted-param", "BAD_REDIR")
                                .body(Body::empty())
                                .unwrap()
                        }
                    }
                }),
            )
            .route(
                "/ilink/bot/sendmessage",
                post({
                    let sent_types = sent_types.clone();
                    move |Json(body): Json<Value>| {
                        let sent_types = sent_types.clone();
                        async move {
                            let t = body["msg"]["item_list"][0]["type"].as_i64().unwrap_or(0);
                            sent_types.lock().push(t);
                            Json(json!({ "ret": 0 }))
                        }
                    }
                }),
            );
        let (base_url, server) = spawn_fake_server(router).await;
        let driver = WeixinIlinkDriver::new();
        let mut account = account_without_bound_user(&base_url, &format!("{base_url}/c2c"));
        account.state = json!({ "context_token": "CTX_1" });
        let poster = PosterImage {
            bytes: b"\xff\xd8\xff\xe0\x00\x10JPEG".to_vec(),
            content_type: "image/jpeg".to_string(),
            filename: "p.jpg".to_string(),
        };
        let send_ctx: SendContext = test_send_ctx();
        let out = driver
            .send(
                &send_ctx,
                &account,
                &OutboundTarget {
                    chat_id: TEST_OWNER_ID.to_string(),
                    thread_id: None,
                    platform_user_id: Some(TEST_OWNER_ID.to_string()),
                },
                &msg_with_poster(Some(poster)),
            )
            .await;
        assert_eq!(out, DeliveryOutcome::Delivered);
        assert_eq!(redirect_hits.load(Ordering::SeqCst), 0);
        assert_eq!(sent_types.lock().as_slice(), &[1]);
        server.abort();
    }

    #[tokio::test]
    async fn context_token_persisted_before_inbound_dispatch_while_sync_buf_waits() {
        let (_dir, store) = test_store();
        let poll_idx = Arc::new(AtomicUsize::new(0));
        let router = Router::new().route(
            "/ilink/bot/getupdates",
            post({
                let poll_idx = poll_idx.clone();
                move || {
                    let poll_idx = poll_idx.clone();
                    async move {
                        if poll_idx.fetch_add(1, Ordering::SeqCst) == 0 {
                            Json(json!({
                                "ret": 0,
                                "get_updates_buf": "cursor_after_owner",
                                "msgs": [{
                                    "message_id": "owner-m1",
                                    "message_type": 1,
                                    "from_user_id": TEST_OWNER_ID,
                                    "context_token": "OWNER_EARLY_CTX",
                                    "item_list": [{ "type": 1, "text_item": { "text": "/status" } }]
                                }]
                            }))
                        } else {
                            tokio::time::sleep(Duration::from_millis(120)).await;
                            Json(json!({ "ret": 0, "msgs": [], "get_updates_buf": "" }))
                        }
                    }
                }
            }),
        );
        let (base_url, server) = spawn_fake_server(router).await;
        let driver = WeixinIlinkDriver::with_poll_timeout(Duration::from_millis(300));
        let mut account = account_without_bound_user(&base_url, &format!("{base_url}/c2c"));
        account.config["bound_user_id"] = json!(TEST_OWNER_ID);

        let saved_state = Arc::new(Mutex::new(json!({})));
        let observed_during_inbound = Arc::new(Mutex::new(None::<Value>));
        let cancel = CancellationToken::new();
        let ctx = InboundContext {
            store,
            self_listen: None,
            on_inbound: {
                let saved_state = saved_state.clone();
                let observed = observed_during_inbound.clone();
                Arc::new(move |_| {
                    let saved_state = saved_state.clone();
                    let observed = observed.clone();
                    Box::pin(async move {
                        *observed.lock() = Some(saved_state.lock().clone());
                    })
                })
            },
            on_state_update: {
                let saved_state = saved_state.clone();
                Arc::new(move |_, val| *saved_state.lock() = val)
            },
            on_status_change: Arc::new(|_, _, _| {}),
        };
        let handle = driver
            .spawn_inbound(ctx, account, cancel.clone())
            .expect("spawn inbound");
        wait_for("sync_buf persisted after inbound", || {
            saved_state.lock().get("sync_buf").and_then(Value::as_str) == Some("cursor_after_owner")
        })
        .await;
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;

        let during = observed_during_inbound
            .lock()
            .clone()
            .expect("on_inbound invoked");
        assert_eq!(
            during.get("context_token").and_then(Value::as_str),
            Some("OWNER_EARLY_CTX"),
            "context_token must be persisted before on_inbound runs"
        );
        assert!(
            during.get("sync_buf").is_none(),
            "sync_buf must NOT be committed until after on_inbound finishes"
        );
        server.abort();
    }

    #[tokio::test]
    async fn getupdates_http_401_and_403_mark_channel_stale() {
        for code in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN] {
            let (_dir, store) = test_store();
            let router = Router::new().route(
                "/ilink/bot/getupdates",
                post(move || async move { (code, "auth denied") }),
            );
            let (base_url, server) = spawn_fake_server(router).await;
            let driver = WeixinIlinkDriver::with_poll_timeout(Duration::from_millis(300));
            let account = account_without_bound_user(&base_url, &format!("{base_url}/c2c"));
            let statuses = Arc::new(Mutex::new(Vec::new()));
            let ctx = InboundContext {
                store,
                self_listen: None,
                on_inbound: Arc::new(|_| Box::pin(async {})),
                on_state_update: Arc::new(|_, _| {}),
                on_status_change: {
                    let statuses = statuses.clone();
                    Arc::new(move |id, st, _| statuses.lock().push((id, st)))
                },
            };
            let handle = driver
                .spawn_inbound(ctx, account.clone(), CancellationToken::new())
                .expect("spawn inbound");
            tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("poller exited on 401/403")
                .expect("joined");
            assert_eq!(
                statuses.lock().as_slice(),
                &[(account.id, NotificationChannelStatus::Stale)],
                "expected Stale for HTTP {code}"
            );
            server.abort();
        }
    }

    #[tokio::test]
    async fn qr_poll_5xx_backs_off_instead_of_hammering() {
        let hits = Arc::new(AtomicUsize::new(0));
        let router = Router::new()
            .route(
                "/ilink/bot/get_bot_qrcode",
                post(|| async {
                    Json(json!({
                        "qrcode": "qr-5xx",
                        "qrcode_img_content": "https://qr.example/5xx"
                    }))
                }),
            )
            .route(
                "/ilink/bot/get_qrcode_status",
                get({
                    let hits = hits.clone();
                    move || {
                        let hits = hits.clone();
                        async move {
                            hits.fetch_add(1, Ordering::SeqCst);
                            (StatusCode::INTERNAL_SERVER_ERROR, "server error")
                        }
                    }
                }),
            );
        let (base_url, server) = spawn_fake_server(router).await;
        let mgr = WeixinBindingManager::new(Arc::new(|_| Box::pin(async { Err("unused".into()) })))
            .with_poll_interval(Duration::from_millis(15))
            .with_poll_timeout(Duration::from_secs(1));
        let _flow = mgr
            .begin_flow(Some(base_url), vec![], None)
            .await
            .expect("begin flow");
        tokio::time::sleep(Duration::from_millis(250)).await;
        let count = hits.load(Ordering::SeqCst);
        assert_eq!(
            count, 1,
            "HTTP 5xx in QR poll must back off (>= 1s), got {count} calls in 250ms"
        );
        mgr.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn weixin_binding_manager_rejects_begin_flow_after_shutdown() {
        let router = Router::new().route(
            "/ilink/bot/get_bot_qrcode",
            post(|| async {
                Json(json!({
                    "qrcode": "qr-after-shutdown",
                    "qrcode_img_content": "https://qr.example/after"
                }))
            }),
        );
        let (base_url, server) = spawn_fake_server(router).await;
        let mgr = WeixinBindingManager::new(Arc::new(|_| Box::pin(async { Err("unused".into()) })));
        mgr.shutdown().await;
        let err = mgr
            .begin_flow(Some(base_url), vec![], None)
            .await
            .expect_err("begin_flow must fail after shutdown");
        assert!(
            err.to_string().to_lowercase().contains("shut"),
            "unexpected error: {err}"
        );
        server.abort();
    }
}

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use aes::Aes128;
use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, KeyInit};
use api::Store;
use api::blocking_budget::BlockingBudget;
use api::notifications::driver::{
    ChannelAccountRuntime, ChannelConfigError, ChannelDriver, DeliveryOutcome, InboundContext,
    InboundMessage, OutboundTarget, PosterImage, RenderedOutbound, SendContext,
};
use api::notifications::drivers::weixin_ilink::WeixinIlinkDriver;
use api::notifications::drivers::weixin_ilink_binding::{
    BindingFlowStatus, WeixinBindingManager, WeixinBindingResult,
};
use axum::body::Bytes;
use axum::extract::Query;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use domain::{
    CategorySubscription, ChannelBindingMode, NotificationCategory, NotificationChannelId,
    NotificationChannelStatus, NotificationSeverity,
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const TEST_BOT_TOKEN: &str = "ilink_bot_tok_secret_12345";
const TEST_BOT_ID: &str = "bot_ilink_001@im.bot";
const TEST_OWNER_ID: &str = "wx_owner_001@im.wechat";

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

fn make_account(base_url: &str, cdn_base_url: &str, state: Value) -> ChannelAccountRuntime {
    ChannelAccountRuntime {
        id: NotificationChannelId::new(),
        kind: "weixin_ilink".to_string(),
        name: "Personal WeChat".to_string(),
        enabled: true,
        interactive_enabled: true,
        categories: CategorySubscription::default(),
        config: json!({
            "base_url": base_url,
            "cdn_base_url": cdn_base_url,
            "bot_token": TEST_BOT_TOKEN,
            "bot_id": TEST_BOT_ID,
            "bound_user_id": TEST_OWNER_ID,
            "use_default_image": true,
        }),
        state,
        status: NotificationChannelStatus::Active,
        revision: 1,
    }
}

fn make_msg(title: &str, body: &str, poster: Option<PosterImage>) -> RenderedOutbound {
    RenderedOutbound {
        event_id: "evt-ilink-1".to_string(),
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

fn owner_target() -> OutboundTarget {
    OutboundTarget {
        chat_id: TEST_OWNER_ID.to_string(),
        thread_id: None,
        platform_user_id: Some(TEST_OWNER_ID.to_string()),
    }
}

fn decrypt_aes128_ecb_pkcs7(ciphertext: &[u8], key: &[u8; 16]) -> Vec<u8> {
    assert!(!ciphertext.is_empty() && ciphertext.len().is_multiple_of(16));
    let cipher = Aes128::new(GenericArray::from_slice(key));
    let mut buf = ciphertext.to_vec();
    for block in buf.as_chunks_mut::<16>().0 {
        cipher.decrypt_block(GenericArray::from_mut_slice(block));
    }
    let pad = *buf.last().expect("pad byte") as usize;
    assert!((1..=16).contains(&pad) && pad <= buf.len());
    assert!(buf[buf.len() - pad..].iter().all(|&b| b as usize == pad));
    buf.truncate(buf.len() - pad);
    buf
}

fn hex_decode_16(hex: &str) -> [u8; 16] {
    assert_eq!(hex.len(), 32, "expected 32-char hex AES key");
    let mut out = [0u8; 16];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).expect("valid hex");
    }
    out
}

async fn spawn_fake_server(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://{addr}"), handle)
}

async fn wait_for<F>(desc: &str, mut cond: F)
where
    F: FnMut() -> bool,
{
    for _ in 0..100 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for: {desc}");
}

#[test]
fn weixin_ilink_config_validation_and_redaction() {
    let driver = WeixinIlinkDriver::new();
    let desc = driver.descriptor();
    assert_eq!(desc.kind, "weixin_ilink");
    assert!(desc.capabilities.outbound);
    assert!(desc.capabilities.inbound);
    assert!(desc.capabilities.photo);
    assert!(!desc.capabilities.interactive_buttons);
    assert_eq!(desc.capabilities.binding_mode, ChannelBindingMode::QrFlow);

    // Missing bot_token fails on create.
    assert!(matches!(
        driver.validate_and_normalize_config(&json!({}), None),
        Err(ChannelConfigError::MissingField { field }) if field == "bot_token"
    ));

    // Normal creation fills defaults.
    let created = driver
        .validate_and_normalize_config(&json!({ "bot_token": "  tok_abc  " }), None)
        .expect("valid config");
    assert_eq!(created["bot_token"], "tok_abc");
    assert_eq!(created["base_url"], "https://ilinkai.weixin.qq.com");
    assert_eq!(
        created["cdn_base_url"],
        "https://novac2c.cdn.weixin.qq.com/c2c"
    );
    assert_eq!(created["use_default_image"], true);

    // Editing with blank bot_token preserves existing value.
    let updated = driver
        .validate_and_normalize_config(
            &json!({
                "bot_token": "   ",
                "bound_user_id": TEST_OWNER_ID,
                "use_default_image": false,
            }),
            Some(&created),
        )
        .expect("update config");
    assert_eq!(updated["bot_token"], "tok_abc");
    assert_eq!(updated["bound_user_id"], TEST_OWNER_ID);
    assert_eq!(updated["use_default_image"], false);

    // Rejects invalid schemes and link-local addresses.
    assert!(
        driver
            .validate_and_normalize_config(
                &json!({ "bot_token": "tok", "base_url": "ws://127.0.0.1:9999" }),
                None
            )
            .is_err()
    );
    assert!(
        driver
            .validate_and_normalize_config(
                &json!({ "bot_token": "tok", "cdn_base_url": "http://169.254.169.254/latest" }),
                None
            )
            .is_err()
    );

    // Redaction hides bot_token and reports has_bot_token.
    let redacted = driver.redact_config(&updated);
    assert!(redacted.get("bot_token").is_none());
    assert_eq!(redacted["has_bot_token"], true);
    let redacted_empty = driver.redact_config(&json!({ "bot_token": "" }));
    assert_eq!(redacted_empty["has_bot_token"], false);
}

#[derive(Default)]
struct FakeQrState {
    qr_seq: AtomicUsize,
    poll_step: AtomicUsize,
    seen_verify_codes: Mutex<Vec<String>>,
    seen_local_tokens: Mutex<Vec<Vec<String>>>,
    next_confirm_token: Mutex<String>,
    callback_started: AtomicBool,
    callback_allow_finish: Notify,
}

fn build_fake_qr_router(state: Arc<FakeQrState>) -> Router {
    Router::new()
        .route(
            "/ilink/bot/get_bot_qrcode",
            post({
                let state = state.clone();
                move |Json(body): Json<Value>| {
                    let state = state.clone();
                    async move {
                        let idx = state.qr_seq.fetch_add(1, Ordering::SeqCst) + 1;
                        let tokens = body
                            .get("local_token_list")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_string)
                                    .collect()
                            })
                            .unwrap_or_default();
                        state.seen_local_tokens.lock().push(tokens);
                        Json(json!({
                            "qrcode": format!("qr_{idx}"),
                            "qrcode_img_content": format!("https://qr.example/code/{idx}"),
                        }))
                    }
                }
            }),
        )
        .route(
            "/ilink/bot/get_qrcode_status",
            get({
                let state = state.clone();
                move |Query(params): Query<HashMap<String, String>>| {
                    let state = state.clone();
                    async move {
                        let qr = params.get("qrcode").cloned().unwrap_or_default();
                        if qr == "qr_1" {
                            tokio::time::sleep(Duration::from_millis(80)).await;
                            return Json(json!({ "status": "wait" }));
                        }
                        if qr == "qr_3" {
                            return Json(json!({
                                "status": "confirmed",
                                "ilink_bot_id": "dup_bot",
                                "bot_token": "existing_tok_1",
                                "ilink_user_id": TEST_OWNER_ID,
                            }));
                        }
                        if let Some(code) = params.get("verify_code") {
                            state.seen_verify_codes.lock().push(code.clone());
                            if code == "654321" {
                                let token = state.next_confirm_token.lock().clone();
                                return Json(json!({
                                    "status": "confirmed",
                                    "ilink_bot_id": TEST_BOT_ID,
                                    "bot_token": token,
                                    "ilink_user_id": TEST_OWNER_ID,
                                }));
                            }
                        }
                        let step = state.poll_step.fetch_add(1, Ordering::SeqCst);
                        match step {
                            0 => Json(json!({ "status": "scaned" })),
                            _ => Json(json!({ "status": "need_verify_code" })),
                        }
                    }
                }
            }),
        )
}

#[tokio::test]
async fn weixin_ilink_qr_flow_handles_scan_verify_code_and_cancels_prior_flow() {
    let qr_state = Arc::new(FakeQrState {
        next_confirm_token: Mutex::new(TEST_BOT_TOKEN.to_string()),
        ..Default::default()
    });
    let (base_url, server) = spawn_fake_server(build_fake_qr_router(qr_state.clone())).await;

    let confirmed_id = NotificationChannelId::new();
    let confirmed_results: Arc<Mutex<Vec<WeixinBindingResult>>> = Arc::new(Mutex::new(Vec::new()));
    let cb_state = qr_state.clone();
    let cb_results = confirmed_results.clone();
    let mgr = WeixinBindingManager::new(Arc::new(move |res| {
        let cb_state = cb_state.clone();
        let cb_results = cb_results.clone();
        Box::pin(async move {
            cb_state.callback_started.store(true, Ordering::SeqCst);
            cb_state.callback_allow_finish.notified().await;
            cb_results.lock().push(res);
            Ok(confirmed_id)
        })
    }))
    .with_poll_interval(Duration::from_millis(15))
    .with_poll_timeout(Duration::from_secs(2));

    let initiator = domain::UserId::new();
    let flow_a = mgr
        .begin_flow(
            Some(base_url.clone()),
            vec!["existing_tok_1".to_string()],
            Some(initiator),
        )
        .await
        .expect("begin flow A");
    assert_eq!(flow_a.status, BindingFlowStatus::Pending);
    assert_eq!(
        flow_a.qr_content.as_deref(),
        Some("https://qr.example/code/1")
    );

    // Starting flow B cancels and marks flow A expired/replaced.
    let flow_b = mgr
        .begin_flow(
            Some(base_url.clone()),
            vec!["existing_tok_1".to_string()],
            Some(initiator),
        )
        .await
        .expect("begin flow B");
    let snap_a = mgr.get_flow(&flow_a.flow_id).expect("flow A snapshot");
    assert_eq!(snap_a.status, BindingFlowStatus::Expired);
    assert!(snap_a.message.contains("已发起新的绑定"));

    wait_for("flow B need_input", || {
        mgr.get_flow(&flow_b.flow_id)
            .is_some_and(|s| s.status == BindingFlowStatus::NeedInput)
    })
    .await;
    let need_snap = mgr.get_flow(&flow_b.flow_id).expect("need_input snapshot");
    assert!(need_snap.input_label.is_some());

    // Submit verification code and verify Confirmed waits until on_confirmed returns.
    let submitted = mgr
        .submit_input(&flow_b.flow_id, "654321")
        .expect("submit verify code");
    assert_eq!(submitted.status, BindingFlowStatus::Scanned);

    wait_for("on_confirmed callback invoked", || {
        qr_state.callback_started.load(Ordering::SeqCst)
    })
    .await;
    let pre_confirm = mgr.get_flow(&flow_b.flow_id).expect("pre-confirm snapshot");
    assert_ne!(
        pre_confirm.status,
        BindingFlowStatus::Confirmed,
        "status must not flip to Confirmed before on_confirmed finishes"
    );

    qr_state.callback_allow_finish.notify_waiters();
    wait_for("flow B confirmed", || {
        mgr.get_flow(&flow_b.flow_id)
            .is_some_and(|s| s.status == BindingFlowStatus::Confirmed)
    })
    .await;
    let done = mgr.get_flow(&flow_b.flow_id).expect("confirmed snapshot");
    assert_eq!(done.channel_id, Some(confirmed_id));
    assert_eq!(
        qr_state.seen_verify_codes.lock().as_slice(),
        &["654321".to_string()]
    );
    assert_eq!(confirmed_results.lock()[0].bot_token, TEST_BOT_TOKEN);
    assert_eq!(confirmed_results.lock()[0].user_id, TEST_OWNER_ID);
    assert_eq!(confirmed_results.lock()[0].initiator, Some(initiator));

    // Token matching existing_tokens transitions to AlreadyBound.
    let flow_c = mgr
        .begin_flow(Some(base_url), vec!["existing_tok_1".to_string()], None)
        .await
        .expect("begin flow C");
    wait_for("flow C already_bound", || {
        mgr.get_flow(&flow_c.flow_id)
            .is_some_and(|s| s.status == BindingFlowStatus::AlreadyBound)
    })
    .await;

    mgr.shutdown().await;
    server.abort();
}

#[derive(Default)]
struct FakeIlinkState {
    poll_count: AtomicUsize,
    seen_cursors: Mutex<Vec<String>>,
    seen_headers: Mutex<Vec<(String, String, String, String)>>,
    seen_base_info: Mutex<Vec<Value>>,
    sent_messages: Mutex<Vec<Value>>,
    last_upload_req: Mutex<Option<Value>>,
    last_cdn_ciphertext: Mutex<Option<Vec<u8>>>,
    fail_cdn: AtomicBool,
}

fn sample_getupdates_batch() -> Value {
    json!({
        "ret": 0,
        "get_updates_buf": "cursor_v2",
        "msgs": [
            { "message_id": "self-1", "message_type": 2, "from_user_id": TEST_BOT_ID,
              "context_token": "SELF_CTX", "item_list": [{ "type": 1, "text_item": { "text": "bot echo" } }] },
            { "message_id": "stranger-1", "message_type": 1, "from_user_id": "stranger@im.wechat",
              "context_token": "POISON_CTX", "item_list": [{ "type": 1, "text_item": { "text": "hi" } }] },
            { "message_id": "owner-voice-1", "message_type": 1, "from_user_id": TEST_OWNER_ID,
              "context_token": "OWNER_CTX_GOOD", "item_list": [{ "type": 3, "voice_item": { "text": "voice transcript" } }] }
        ]
    })
}

fn build_fake_ilink_router(state: Arc<FakeIlinkState>) -> Router {
    let s1 = state.clone();
    let s2 = state.clone();
    let s3 = state.clone();
    let s4 = state;
    Router::new()
        .route(
            "/ilink/bot/getupdates",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let s = s1.clone();
                async move {
                    let cursor = body
                        .get("get_updates_buf")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    s.seen_cursors.lock().push(cursor);
                    capture_headers(&s, &headers, &body);
                    if s.poll_count.fetch_add(1, Ordering::SeqCst) == 0 {
                        Json(sample_getupdates_batch())
                    } else {
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        Json(json!({ "ret": 0, "msgs": [], "get_updates_buf": "" }))
                    }
                }
            }),
        )
        .route(
            "/ilink/bot/getuploadurl",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let s = s2.clone();
                async move {
                    capture_headers(&s, &headers, &body);
                    *s.last_upload_req.lock() = Some(body);
                    Json(json!({ "upload_param": "UP_PARAM_1" }))
                }
            }),
        )
        .route(
            "/c2c/upload",
            post(move |body: Bytes| {
                let s = s3.clone();
                async move {
                    if s.fail_cdn.load(Ordering::SeqCst) {
                        return (StatusCode::INTERNAL_SERVER_ERROR, "cdn down").into_response();
                    }
                    *s.last_cdn_ciphertext.lock() = Some(body.to_vec());
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("x-encrypted-param", "DL_PARAM_1")
                        .body(axum::body::Body::empty())
                        .unwrap()
                }
            }),
        )
        .route(
            "/ilink/bot/sendmessage",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let s = s4.clone();
                async move {
                    capture_headers(&s, &headers, &body);
                    s.sent_messages.lock().push(body);
                    Json(json!({ "ret": 0 }))
                }
            }),
        )
}

fn capture_headers(state: &FakeIlinkState, headers: &HeaderMap, body: &Value) {
    let hdr = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string()
    };
    state.seen_headers.lock().push((
        hdr("ilink-app-id"),
        hdr("ilink-app-clientversion"),
        hdr("x-wechat-uin"),
        hdr("authorizationtype"),
    ));
    if let Some(info) = body.get("base_info") {
        state.seen_base_info.lock().push(info.clone());
    }
}

#[tokio::test]
async fn weixin_ilink_getupdates_filters_context_token_and_resumes_sync_buf() {
    let (_dir, store) = test_store();
    let fake_state = Arc::new(FakeIlinkState::default());
    let (base_url, server) = spawn_fake_server(build_fake_ilink_router(fake_state.clone())).await;
    let cdn_base = format!("{base_url}/c2c");
    let driver = WeixinIlinkDriver::with_poll_timeout(Duration::from_millis(400));
    let empty_account = make_account(&base_url, &cdn_base, json!({}));

    let unactivated = driver
        .send(
            &test_send_ctx(),
            &empty_account,
            &owner_target(),
            &make_msg("入库", "测试", None),
        )
        .await;
    match unactivated {
        DeliveryOutcome::Permanent {
            auth_invalid: false,
            reason,
        } => assert!(
            reason.contains("请先在手机微信向机器人发送任意一条消息激活会话"),
            "unexpected prompt: {reason}"
        ),
        other => panic!("expected activation prompt, got {other:?}"),
    }

    let inbound_msgs: Arc<Mutex<Vec<InboundMessage>>> = Arc::new(Mutex::new(Vec::new()));
    let saved_state: Arc<Mutex<Value>> = Arc::new(Mutex::new(json!({})));
    let cancel = CancellationToken::new();
    let ctx = InboundContext {
        store,
        self_listen: None,
        on_inbound: {
            let inbound_msgs = inbound_msgs.clone();
            Arc::new(move |msg| {
                let inbound_msgs = inbound_msgs.clone();
                Box::pin(async move { inbound_msgs.lock().push(msg) })
            })
        },
        on_state_update: {
            let saved_state = saved_state.clone();
            Arc::new(move |_, val| *saved_state.lock() = val)
        },
        on_status_change: Arc::new(|_, _, _| {}),
    };
    let handle = driver
        .spawn_inbound(ctx.clone(), empty_account, cancel.clone())
        .expect("spawn");
    wait_for("state updated with cursor_v2", || {
        saved_state.lock().get("sync_buf").and_then(Value::as_str) == Some("cursor_v2")
    })
    .await;
    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;

    let state_val = saved_state.lock().clone();
    assert_eq!(state_val["context_token"], "OWNER_CTX_GOOD");
    let got_msgs = inbound_msgs.lock().clone();
    assert_eq!(got_msgs.len(), 2, "bot self-message must be skipped");
    assert_eq!(got_msgs[1].text.as_deref(), Some("voice transcript"));

    let cancel2 = CancellationToken::new();
    let restart_account = make_account(&base_url, &cdn_base, state_val);
    let handle2 = driver
        .spawn_inbound(ctx, restart_account, cancel2.clone())
        .expect("restart");
    wait_for("restart sent cursor_v2", || {
        fake_state
            .seen_cursors
            .lock()
            .iter()
            .skip(1)
            .any(|c| c == "cursor_v2")
    })
    .await;
    cancel2.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), handle2).await;

    let (app_id, client_ver, uin, auth_type) = fake_state.seen_headers.lock()[0].clone();
    assert_eq!(app_id, "bot");
    assert_eq!(client_ver, ((1u32 << 16) | 2).to_string());
    assert!(!uin.is_empty());
    assert_eq!(auth_type, "ilink_bot_token");
    assert_eq!(
        fake_state.seen_base_info.lock()[0],
        json!({ "channel_version": "1.0.2", "bot_agent": "crawler-media/1.0.2" })
    );
    server.abort();
}

#[tokio::test]
async fn weixin_ilink_encrypts_cdn_images_and_falls_back_on_upload_error() {
    let fake_state = Arc::new(FakeIlinkState::default());
    let (base_url, server) = spawn_fake_server(build_fake_ilink_router(fake_state.clone())).await;
    let driver = WeixinIlinkDriver::new();
    let send_ctx = test_send_ctx();
    let account = make_account(
        &base_url,
        &format!("{base_url}/c2c"),
        json!({ "context_token": "OWNER_CTX_GOOD" }),
    );

    let jpeg_bytes = b"\xff\xd8\xff\xe0\x00\x10JFIF_SAMPLE_POSTER_PAYLOAD_1234567890".to_vec();
    let poster = PosterImage {
        bytes: jpeg_bytes.clone(),
        content_type: "image/jpeg".to_string(),
        filename: "poster.jpg".to_string(),
    };
    let out = driver
        .send(
            &send_ctx,
            &account,
            &owner_target(),
            &make_msg("电影入库", "测试海报", Some(poster.clone())),
        )
        .await;
    assert_eq!(out, DeliveryOutcome::Delivered);

    let upload_req = fake_state
        .last_upload_req
        .lock()
        .clone()
        .expect("getuploadurl");
    let aes_key_hex = upload_req["aeskey"].as_str().expect("aeskey hex");
    let key = hex_decode_16(aes_key_hex);
    let cipher = fake_state
        .last_cdn_ciphertext
        .lock()
        .clone()
        .expect("cdn body");
    assert_eq!(upload_req["rawsize"], jpeg_bytes.len());
    assert_eq!(upload_req["filesize"], cipher.len());
    assert_eq!(upload_req["media_type"], 1);
    assert_eq!(upload_req["no_need_thumb"], true);
    assert_eq!(decrypt_aes128_ecb_pkcs7(&cipher, &key), jpeg_bytes);

    let sent = fake_state.sent_messages.lock().clone();
    assert_eq!(sent.len(), 2, "expected image message + caption text");
    let img_item = &sent[0]["msg"]["item_list"][0];
    assert_eq!(img_item["type"], 2);
    assert_eq!(
        img_item["image_item"]["media"]["encrypt_query_param"],
        "DL_PARAM_1"
    );
    assert_eq!(
        img_item["image_item"]["media"]["aes_key"],
        BASE64_STD.encode(aes_key_hex.as_bytes())
    );
    assert_eq!(img_item["image_item"]["media"]["encrypt_type"], 1);
    assert_eq!(img_item["image_item"]["mid_size"], cipher.len());
    assert_eq!(sent[1]["msg"]["item_list"][0]["type"], 1);

    fake_state.fail_cdn.store(true, Ordering::SeqCst);
    fake_state.sent_messages.lock().clear();
    let fallback_out = driver
        .send(
            &send_ctx,
            &account,
            &owner_target(),
            &make_msg("回退", "纯文本", Some(poster)),
        )
        .await;
    assert_eq!(fallback_out, DeliveryOutcome::Delivered);
    let fallback_sent = fake_state.sent_messages.lock().clone();
    assert_eq!(fallback_sent.len(), 1);
    assert_eq!(fallback_sent[0]["msg"]["item_list"][0]["type"], 1);
    server.abort();
}

#[tokio::test]
async fn weixin_ilink_marks_channel_stale_and_stops_on_errcode_minus_14() {
    let (_dir, store) = test_store();
    let poll_calls = Arc::new(AtomicUsize::new(0));
    let router = Router::new()
        .route(
            "/ilink/bot/getupdates",
            post({
                let poll_calls = poll_calls.clone();
                move || {
                    let poll_calls = poll_calls.clone();
                    async move {
                        poll_calls.fetch_add(1, Ordering::SeqCst);
                        Json(json!({ "ret": -14, "errmsg": "session expired" }))
                    }
                }
            }),
        )
        .route(
            "/ilink/bot/sendmessage",
            post(|| async { Json(json!({ "errcode": -14, "errmsg": "token expired" })) }),
        );
    let (base_url, server) = spawn_fake_server(router).await;
    let driver = WeixinIlinkDriver::with_poll_timeout(Duration::from_millis(500));
    let account = make_account(
        &base_url,
        &format!("{base_url}/c2c"),
        json!({ "context_token": "CTX_1" }),
    );

    let statuses: Arc<Mutex<Vec<(NotificationChannelId, NotificationChannelStatus)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let cancel = CancellationToken::new();
    let ctx = InboundContext {
        store,
        self_listen: None,
        on_inbound: Arc::new(|_| Box::pin(async {})),
        on_state_update: Arc::new(|_, _| {}),
        on_status_change: {
            let statuses = statuses.clone();
            Arc::new(move |id, st, _| statuses.lock().push((id, st)))
        },
    };
    let handle = driver
        .spawn_inbound(ctx, account.clone(), cancel)
        .expect("spawn inbound");
    tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("polling loop must stop immediately on -14")
        .expect("task joined cleanly");

    assert_eq!(poll_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        statuses.lock().as_slice(),
        &[(account.id, NotificationChannelStatus::Stale)]
    );

    // Outbound sendmessage returning errcode -14 classifies as Permanent auth_invalid.
    let send_out = driver
        .send(
            &test_send_ctx(),
            &account,
            &owner_target(),
            &make_msg("测试", "过期", None),
        )
        .await;
    match send_out {
        DeliveryOutcome::Permanent {
            auth_invalid: true, ..
        } => {}
        other => panic!("expected Permanent auth_invalid, got {other:?}"),
    }

    server.abort();
}
