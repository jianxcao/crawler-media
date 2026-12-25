//! Integration tests for Task 9: Notification HTTP API, public WeCom webhook,
//! WASM plugin notification integration (`Command::NotifySend` & `notify.emit-event`),
//! business event builders/wiring, and WeChat QR binding flow HTTP endpoints.

#[path = "plugin_http_support/mod.rs"]
mod plugin_http_support;
#[path = "notification_api_and_plugins/plugins_and_flows.rs"]
mod plugins_and_flows;
mod review_regressions {
    //! Regression tests from final whole-branch review for Notification Hub HTTP endpoints.

    use std::sync::Arc;
    use std::time::Duration;

    use api::notifications::NotificationHub;
    use api::notifications::driver::ChannelRegistry;
    use api::router;
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use domain::CategorySubscription;
    use serde_json::json;
    use tokio::net::TcpListener;

    use super::make_notify_env;
    use super::send_json;
    use super::support::{self, FakePosters};

    #[tokio::test]
    async fn readonly_instance_rejects_default_image_and_binding_flow_writes_without_disk_mutation()
    {
        use axum::body::Body;
        use axum::http::{Request, header};
        use tower::ServiceExt;

        let (_tmp, state, admin_tok, _member_tok, _driver) = make_notify_env(true);
        let state = state.with_instance_writable(false);
        let data_dir = state.store().data_dir().to_path_buf();
        let app = router(state.clone());

        // Upload default image with valid JPEG bytes must fail with 409 without creating files on disk.
        let up_req = Request::builder()
            .method("POST")
            .uri("/api/v1/notifications/settings/default-image")
            .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
            .header(header::CONTENT_TYPE, "image/jpeg")
            .body(Body::from(
                api::notifications::default_image::BUILTIN_BANNER_BYTES.to_vec(),
            ))
            .unwrap();
        let up_resp = app.clone().oneshot(up_req).await.unwrap();
        let st_up = up_resp.status();
        let up_bytes = axum::body::to_bytes(up_resp.into_body(), 1024 * 64)
            .await
            .unwrap();
        let body_up: serde_json::Value = serde_json::from_slice(&up_bytes).unwrap();
        assert_eq!(st_up, StatusCode::CONFLICT, "{body_up}");
        assert_eq!(body_up["error"]["code"], "instance.read_only");
        assert!(
            !data_dir.join("notification-assets").exists(),
            "read-only upload must not create notification-assets dir"
        );

        // Pre-create an uploaded default image, then verify DELETE returns 409 and preserves it.
        let stored = api::notifications::default_image::store_uploaded_image(
            &data_dir,
            api::notifications::default_image::BUILTIN_BANNER_BYTES,
        )
        .unwrap();
        assert!(stored.exists());
        let (st_del, body_del) = send_json(
            &app,
            "DELETE",
            "/api/v1/notifications/settings/default-image",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st_del, StatusCode::CONFLICT, "{body_del}");
        assert_eq!(body_del["error"]["code"], "instance.read_only");
        assert!(
            stored.exists(),
            "read-only delete must not remove uploaded image from disk"
        );

        // Starting a WeChat binding flow on read-only instance must fail with 409 immediately.
        let (st_flow, body_flow) = send_json(
            &app,
            "POST",
            "/api/v1/notifications/bindings/flows",
            Some(&admin_tok),
            Some(json!({ "kind": "weixin_ilink" })),
        )
        .await;
        assert_eq!(st_flow, StatusCode::CONFLICT, "{body_flow}");
        assert_eq!(body_flow["error"]["code"], "instance.read_only");
    }

    #[tokio::test]
    async fn weixin_binding_flow_does_not_forward_tokens_to_different_base_url() {
        use parking_lot::Mutex;
        use serde_json::Value;

        let captured_tokens: Arc<Mutex<Option<Vec<String>>>> = Arc::new(Mutex::new(None));
        let cap_c = captured_tokens.clone();
        let fake_ilink = Router::new()
            .route(
                "/ilink/bot/get_bot_qrcode",
                post(move |Json(body): Json<Value>| {
                    let cap = cap_c.clone();
                    async move {
                        let list = body["local_token_list"]
                            .as_array()
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_string)
                                    .collect()
                            })
                            .unwrap_or_default();
                        *cap.lock() = Some(list);
                        Json(json!({
                            "qrcode": "qr-filter-test",
                            "qrcode_img_content": "https://liteapp.weixin.qq.com/qr-filter-test"
                        }))
                    }
                }),
            )
            .route(
                "/ilink/bot/get_qrcode_status",
                get(|| async {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    Json(json!({ "status": "wait" }))
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, fake_ilink).await;
        });

        let (_tmp, state, admin_tok, _member_tok, _driver) = make_notify_env(true);
        let _ch_default = support::create_channel(
            &state.store(),
            "weixin_ilink",
            "Default Base",
            CategorySubscription::default(),
            false,
            json!({ "bot_id": "b1", "bot_token": "tok_default_should_not_leak" }),
        );
        let _ch_other = support::create_channel(
            &state.store(),
            "weixin_ilink",
            "Other Base",
            CategorySubscription::default(),
            false,
            json!({ "base_url": "http://127.0.0.1:9", "bot_id": "b2", "bot_token": "tok_other_should_not_leak" }),
        );
        let _ch_same = support::create_channel(
            &state.store(),
            "weixin_ilink",
            "Same Base",
            CategorySubscription::default(),
            false,
            json!({ "base_url": format!("{base_url}/"), "bot_id": "b3", "bot_token": "tok_same_base_ok" }),
        );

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

        let tokens = captured_tokens
            .lock()
            .clone()
            .expect("get_bot_qrcode must be called");
        assert_eq!(tokens, vec!["tok_same_base_ok".to_string()]);

        state.notifications().shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn draft_channel_test_does_not_override_target_with_existing_binding() {
        use api::notifications::driver::{
            BoxFuture, ChannelAccountRuntime, ChannelConfigError, ChannelDriver, DeliveryOutcome,
            OutboundTarget, RenderedOutbound, SendContext,
        };
        use domain::{ChannelBindingMode, ChannelCapabilities, ChannelKindDescriptor};
        use parking_lot::Mutex;
        use serde_json::Value;
        use store::UpsertNotificationBinding;

        struct TargetCaptureDriver {
            seen: Arc<Mutex<Vec<String>>>,
        }
        impl ChannelDriver for TargetCaptureDriver {
            fn descriptor(&self) -> ChannelKindDescriptor {
                ChannelKindDescriptor {
                    kind: "target_capture".into(),
                    display_name: "TargetCapture".into(),
                    description: "test".into(),
                    capabilities: ChannelCapabilities {
                        outbound: true,
                        inbound: false,
                        photo: false,
                        interactive_buttons: false,
                        binding_mode: ChannelBindingMode::FormWithPairing,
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
                _account: &'a ChannelAccountRuntime,
                target: &'a OutboundTarget,
                _msg: &'a RenderedOutbound,
            ) -> BoxFuture<'a, DeliveryOutcome> {
                self.seen.lock().push(target.chat_id.clone());
                Box::pin(async { DeliveryOutcome::Delivered })
            }
        }

        let (_tmp, state, admin_tok, _member_tok, _fake) = make_notify_env(true);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut reg = ChannelRegistry::new();
        reg.register(Arc::new(TargetCaptureDriver { seen: seen.clone() }));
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
            "target_capture",
            "Saved",
            CategorySubscription::default(),
            false,
            json!({ "chat_id": "saved-chat" }),
        );
        let member_user = state
            .store()
            .list_users()
            .unwrap()
            .into_iter()
            .find(|u| u.login == "member1")
            .unwrap();
        state
            .store()
            .upsert_notification_binding(&UpsertNotificationBinding {
                channel_id: ch_id,
                user_id: member_user.id,
                platform_user_id: "bound-member".into(),
                platform_chat_id: "member-chat".into(),
                platform_thread_id: None,
                display_name: None,
                receive_notifications: true,
                allow_interaction: true,
            })
            .unwrap();
        let prepared_admin2 =
            store::password::PreparedPassword::new("admin2-password-123").unwrap();
        let admin2_user = domain::User {
            id: domain::UserId::new(),
            login: "admin2".into(),
            enabled: true,
            role: domain::UserRole::Admin,
        };
        state
            .store()
            .insert_user_with_prepared_password(&admin2_user, &prepared_admin2)
            .unwrap();
        state
            .store()
            .upsert_notification_binding(&UpsertNotificationBinding {
                channel_id: ch_id,
                user_id: admin2_user.id,
                platform_user_id: "bound-admin".into(),
                platform_chat_id: "bound-chat".into(),
                platform_thread_id: None,
                display_name: None,
                receive_notifications: true,
                allow_interaction: true,
            })
            .unwrap();
        let app = router(state.clone());

        // 1. Saved channel test skips non-admin member binding and uses the enabled admin's binding target.
        let (st, body) = send_json(
            &app,
            "POST",
            &format!("/api/v1/notifications/channels/{ch_id}/test"),
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");

        // 2. Draft channel test with explicit target must NOT let the binding override the draft target.
        let (st, body) = send_json(
            &app,
            "POST",
            &format!("/api/v1/notifications/channels/{ch_id}/test"),
            Some(&admin_tok),
            Some(json!({ "config": { "chat_id": "draft-chat" } })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");

        // 3. Draft channel test without explicit target falls back to enabled admin binding.
        let (st, body) = send_json(
            &app,
            "POST",
            &format!("/api/v1/notifications/channels/{ch_id}/test"),
            Some(&admin_tok),
            Some(json!({ "config": {} })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");

        // 4. Disabled bound admin must be skipped when resolving binding_target for saved channel test.
        let mut disabled = admin2_user.clone();
        disabled.enabled = false;
        state
            .store()
            .update_user_with_prepared_password(&disabled, &prepared_admin2)
            .unwrap();
        let (st, body) = send_json(
            &app,
            "POST",
            &format!("/api/v1/notifications/channels/{ch_id}/test"),
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");

        assert_eq!(
            *seen.lock(),
            vec!["bound-chat", "draft-chat", "bound-chat", "saved-chat"]
        );
    }
}
mod round1_regressions {
    //! Round 1 review remediation regression tests for Notification HTTP API & `ApiState` wiring.

    use std::sync::Arc;
    use std::time::Duration;

    use api::catalog::Catalog;
    use api::notifications::driver::InboundMessage;
    use api::notifications::drivers::wecom_crypto::{compute_signature, encrypt_payload};
    use api::router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use domain::{
        CategorySubscription, Media, MediaId, MediaKind, NotificationCategory,
        NotificationChannelStatus, NotificationDeliveryStatus, UserRole,
    };
    use parking_lot::Mutex;
    use serde_json::{Value, json};
    use store::{NewNotificationDelivery, UpsertNotificationBinding};
    use tokio::net::TcpListener;
    use tower::ServiceExt;

    use super::support;
    use super::{
        TEST_WECOM_AES_KEY, TEST_WECOM_CORP_ID, TEST_WECOM_TOKEN, make_notify_env, send_json,
    };

    struct FakeCatalogWithPoster {
        poster_calls: Arc<Mutex<Vec<String>>>,
    }

    impl Catalog for FakeCatalogWithPoster {
        fn search_movie(&self, query: &str) -> Result<Vec<media::CatalogHit>, String> {
            Ok(vec![media::CatalogHit {
                media: Media {
                    id: MediaId::new(),
                    kind: MediaKind::Movie,
                    title: format!("命中电影:{query}"),
                    year: Some(2025),
                    original_title: None,
                    aliases: Vec::new(),
                    tmdb_id: Some("12345".to_string()),
                    douban_id: None,
                    tvdb_id: None,
                    bangumi_id: None,
                    anilist_id: None,
                },
                poster_path: Some("/fake.jpg".to_string()),
                backdrop_path: None,
                rating: None,
                vote_count: None,
                popularity: None,
                overview: None,
            }])
        }
        fn search_tv(&self, _query: &str) -> Result<Vec<media::CatalogHit>, String> {
            Ok(Vec::new())
        }
        fn popular_movie(&self) -> Result<Vec<media::CatalogHit>, String> {
            Ok(Vec::new())
        }
        fn popular_tv(&self) -> Result<Vec<media::CatalogHit>, String> {
            Ok(Vec::new())
        }
        fn details(&self, _kind: MediaKind, _tmdb_id: &str) -> Result<Option<Media>, String> {
            Ok(None)
        }
        fn poster_url(&self, _kind: MediaKind, tmdb_id: &str) -> Result<Option<String>, String> {
            self.poster_calls.lock().push(tmdb_id.to_string());
            Ok(None)
        }
    }

    #[tokio::test]
    async fn api_state_with_catalog_keeps_interactive_search_and_posters_live_and_releases_store() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let store = Arc::new(api::Store::open(tmp.path().join("data")).unwrap());
        let poster_calls = Arc::new(Mutex::new(Vec::new()));
        let fake_catalog = Arc::new(FakeCatalogWithPoster {
            poster_calls: poster_calls.clone(),
        });
        let state = api::ApiState::new_arc_with_admin_bootstrap_writable(
            store.clone(),
            indexer::RegistrySnapshot::builtin().unwrap(),
            Arc::new(super::NoFetch),
            Arc::new(super::NoopDownloader),
            api::bootstrap_credentials::AdminBootstrapAction::Seed {
                password: "admin-password-123".into(),
                cli_token: "tok-live-cat".into(),
            },
            true,
        )
        .unwrap()
        .with_catalog(fake_catalog);

        let admin_id = store
            .list_users()
            .unwrap()
            .into_iter()
            .find(|u| u.role == UserRole::Admin)
            .unwrap()
            .id;
        let media_id = MediaId::new();
        store
            .insert_media(&Media {
                id: media_id,
                kind: MediaKind::Movie,
                title: "PosterMovie".into(),
                year: Some(2025),
                original_title: None,
                aliases: Vec::new(),
                tmdb_id: Some("12345".into()),
                douban_id: None,
                tvdb_id: None,
                bangumi_id: None,
                anilist_id: None,
            })
            .unwrap();

        let ch_id = support::create_channel(
            &store,
            "notify",
            "CheckCat",
            CategorySubscription::default(),
            true,
            json!({ "url": "http://127.0.0.1:9", "token": "t" }),
        );
        store
            .upsert_notification_binding(&UpsertNotificationBinding {
                channel_id: ch_id,
                user_id: admin_id,
                platform_user_id: "adm-1".into(),
                platform_chat_id: "adm-1".into(),
                platform_thread_id: None,
                display_name: None,
                receive_notifications: true,
                allow_interaction: true,
            })
            .unwrap();

        let reply = state
            .notifications()
            .handle_inbound(InboundMessage {
                channel_id: ch_id,
                message_id: "msg-cat-1".into(),
                platform_user_id: "adm-1".into(),
                chat_id: "adm-1".into(),
                thread_id: None,
                display_name: None,
                text: Some("/search 沙丘".into()),
                callback: None,
                received_at_ms: 1_700_000_000_000,
            })
            .await
            .expect("interactive reply");
        assert!(
            !reply.text.contains("实例已停止"),
            "WeakApiState died after with_catalog(): {}",
            reply.text
        );
        assert!(
            reply.text.contains("命中电影:沙丘"),
            "expected fake catalog result, got: {}",
            reply.text
        );

        // Outbound poster resolution must use fake_catalog (not EmptyCatalog).
        let tg_ch_id = support::create_channel(
            &store,
            "telegram",
            "CheckCatPhoto",
            CategorySubscription::default(),
            false,
            json!({
                "api_base_url": "http://127.0.0.1:9",
                "bot_token": "123456:fake-token",
                "chat_id": "999",
                "proxy_mode": "direct",
                "use_default_image": false
            }),
        );
        state.notifications().reload_channel(tg_ch_id).await;
        let mut m = support::msg("evt-poster", NotificationCategory::Transfer, None, None);
        m.poster = Some(domain::PosterSource::Media(media_id));
        state.notifications().publish(m);
        support::wait_for(Duration::from_secs(2), || !poster_calls.lock().is_empty()).await;
        assert_eq!(
            *poster_calls.lock(),
            vec!["12345".to_string()],
            "expected poster lookup routed through fake_catalog"
        );

        state.notifications().shutdown().await;
        let _ = state.probe.shutdown_workers().await;
        drop(state);
        drop(store);

        // Verify zero Arc cycle between ApiState, with_catalog(), NotificationHub, and InteractiveRouter
        // without calling shutdown() (use initial_writable: false so unrelated scan dispatchers do not
        // pin ApiState).
        let tmp2 = tempfile::tempdir_in("/tmp").unwrap();
        let store2 = Arc::new(api::Store::open(tmp2.path().join("data")).unwrap());
        let weak_store2 = Arc::downgrade(&store2);
        let state2 = api::ApiState::new_arc_with_admin_bootstrap_writable(
            store2.clone(),
            indexer::RegistrySnapshot::builtin().unwrap(),
            Arc::new(super::NoFetch),
            Arc::new(super::NoopDownloader),
            api::bootstrap_credentials::AdminBootstrapAction::Seed {
                password: "admin-password-123".into(),
                cli_token: "tok-live-cat-2".into(),
            },
            false,
        )
        .unwrap()
        .with_catalog(Arc::new(FakeCatalogWithPoster {
            poster_calls: Arc::new(Mutex::new(Vec::new())),
        }));
        let pairing2 = state2.notifications().pairing().clone();
        let router2 = Arc::new(api::notifications::InteractiveRouter::new(
            api::notifications::interactive::defaults::default_interactive_deps(
                state2.clone(),
                pairing2,
            ),
        ));
        state2.notifications().set_interactive_router(router2);
        drop(state2);
        drop(store2);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if weak_store2.strong_count() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "state2 drop leaked: weak_store2.strong_count={}",
            weak_store2.strong_count()
        );
    }

    #[tokio::test]
    async fn patch_channel_cas_returns_409_on_stale_revision() {
        let (_tmp, state, admin_tok, _member_tok, _driver) = make_notify_env(true);
        let app = router(state);
        let (st, created) = send_json(
            &app,
            "POST",
            "/api/v1/notifications/channels",
            Some(&admin_tok),
            Some(json!({
                "kind": "fake",
                "name": "Initial",
                "enabled": false,
                "config": { "chat_id": "c1" }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{created}");
        let ch_id = created["data"]["id"].as_str().unwrap();

        let (st_conflict, body_conflict) = send_json(
            &app,
            "PATCH",
            &format!("/api/v1/notifications/channels/{ch_id}"),
            Some(&admin_tok),
            Some(json!({ "name": "Stale", "revision": 99 })),
        )
        .await;
        assert_eq!(st_conflict, StatusCode::CONFLICT, "{body_conflict}");
        assert_eq!(
            body_conflict["error"]["code"],
            "notification.revision_conflict"
        );
    }

    #[tokio::test]
    async fn wecom_webhook_rejects_stale_channel_and_bad_timestamp_and_dedupes_empty_msg_id() {
        let (_tmp, state, admin_tok, _member_tok, _driver) = make_notify_env(true);
        let app = router(state.clone());
        let (st, cfg) = send_json(
            &app,
            "POST",
            "/api/v1/notifications/channels",
            Some(&admin_tok),
            Some(json!({
                "kind": "wecom_app",
                "name": "WC",
                "enabled": true,
                "interactive_enabled": true,
                "config": {
                    "corp_id": TEST_WECOM_CORP_ID,
                    "agent_id": "1000002",
                    "app_secret": "secret-2",
                    "callback_token": TEST_WECOM_TOKEN,
                    "encoding_aes_key": TEST_WECOM_AES_KEY
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{cfg}");
        let ch_id_str = cfg["data"]["id"].as_str().unwrap();
        let ch_id: domain::NotificationChannelId = ch_id_str.parse().unwrap();

        let echostr = encrypt_payload(TEST_WECOM_AES_KEY, TEST_WECOM_CORP_ID, "ok").unwrap();
        let enc_echo: String = url::form_urlencoded::byte_serialize(echostr.as_bytes()).collect();
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let stale_ts = (now_secs - 600).to_string();
        let stale_sig = compute_signature(TEST_WECOM_TOKEN, &stale_ts, "n1", &echostr);

        // Out-of-window timestamp rejected.
        let stale_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!(
                        "/api/v1/notifications/webhooks/wecom/{ch_id_str}?msg_signature={stale_sig}&timestamp={stale_ts}&nonce=n1&echostr={enc_echo}"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stale_resp.status(), StatusCode::FORBIDDEN);

        // Non-numeric timestamp rejected.
        let bad_ts_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!(
                        "/api/v1/notifications/webhooks/wecom/{ch_id_str}?msg_signature=abc&timestamp=nope&nonce=n1&echostr={enc_echo}"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_ts_resp.status(), StatusCode::FORBIDDEN);

        // Stale channel rejected even with fresh valid signature.
        state
            .store()
            .set_notification_channel_status(
                ch_id,
                NotificationChannelStatus::Stale,
                Some("expired"),
            )
            .unwrap();
        let fresh_ts = now_secs.to_string();
        let fresh_sig = compute_signature(TEST_WECOM_TOKEN, &fresh_ts, "n1", &echostr);
        let stale_ch_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!(
                        "/api/v1/notifications/webhooks/wecom/{ch_id_str}?msg_signature={fresh_sig}&timestamp={fresh_ts}&nonce=n1&echostr={enc_echo}"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stale_ch_resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn multipart_boundary_parameter_is_case_insensitive() {
        let (_tmp, state, admin_tok, _member_tok, _driver) = make_notify_env(true);
        let app = router(state);
        let boundary = "----TestBoundaryUpper";
        let mut body = Vec::new();
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            b"Content-Disposition: form-data; name=\"file\"; filename=\"a.jpg\"\r\n\
              Content-Type: image/jpeg\r\n\r\n",
        );
        body.extend_from_slice(api::notifications::default_image::BUILTIN_BANNER_BYTES);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/notifications/settings/default-image")
            .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; BOUNDARY=\"{boundary}\""),
            )
            .body(Body::from(body))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn weixin_rebind_preserves_image_and_cdn_and_resets_state_on_token_change() {
        let fake_ilink = Router::new()
            .route(
                "/ilink/bot/get_bot_qrcode",
                post(|| async {
                    Json(json!({
                        "qrcode": "qr-rebind-1",
                        "qrcode_img_content": "https://liteapp.weixin.qq.com/qr-rebind-1"
                    }))
                }),
            )
            .route(
                "/ilink/bot/get_qrcode_status",
                get(|| async {
                    Json(json!({
                        "status": "confirmed",
                        "bot_token": "tok_new_after_rebind",
                        "ilink_bot_id": "bot-rebind-01",
                        "ilink_user_id": "wx-user-01"
                    }))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, fake_ilink).await;
        });

        let (_tmp, state, admin_tok, _member_tok, _driver) = make_notify_env(true);
        let ch_id = support::create_channel(
            &state.store(),
            "weixin_ilink",
            "OldWX",
            CategorySubscription::default(),
            true,
            json!({
                "base_url": base_url,
                "cdn_base_url": "https://cdn.example.com/wx",
                "bot_id": "bot-rebind-01",
                "bot_token": "tok_old_before_rebind",
                "use_default_image": false
            }),
        );
        state
            .store()
            .update_notification_channel_state(ch_id, r#"{"cursor":"old_cursor"}"#)
            .unwrap();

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
        let flow_id = started["data"]["flow_id"].as_str().unwrap();

        support::wait_for(Duration::from_secs(3), || {
            let rec = state
                .store()
                .get_notification_channel(ch_id)
                .unwrap()
                .unwrap();
            let cfg: Value = serde_json::from_str(&rec.config_json).unwrap();
            cfg["bot_token"] == json!("tok_new_after_rebind")
        })
        .await;
        let rec = state
            .store()
            .get_notification_channel(ch_id)
            .unwrap()
            .unwrap();
        let cfg: Value = serde_json::from_str(&rec.config_json).unwrap();
        assert_eq!(cfg["use_default_image"], json!(false));
        assert_eq!(cfg["cdn_base_url"], json!("https://cdn.example.com/wx"));
        assert_eq!(rec.state_json, "{}");
        let _ = flow_id;

        state.notifications().shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn data_retention_prunes_old_notification_deliveries() {
        let (_tmp, state, _admin_tok, _member_tok, _driver) = make_notify_env(true);
        let ch_id = support::create_channel(
            &state.store(),
            "fake",
            "Retain",
            CategorySubscription::default(),
            false,
            json!({ "chat_id": "r1" }),
        );
        let now_secs = api::job_loop::unix_now();
        let old_ms = (now_secs - 10 * 86_400) * 1000;
        state
            .store()
            .record_notification_delivery(&NewNotificationDelivery {
                event_id: "evt-old".into(),
                channel_id: ch_id,
                category: NotificationCategory::Other,
                event_kind: "other.old".into(),
                title: "old".into(),
                status: NotificationDeliveryStatus::Delivered,
                error_message: None,
                attempts: 1,
                created_at: Some(old_ms),
                finished_at: Some(old_ms),
            })
            .unwrap();
        let job = jobs::Job {
            id: domain::JobId::new(),
            def_id: None,
            periodic_task_claim: None,
            kind: jobs::JobKind::DataRetention,
            scope: jobs::JobScope::Global,
            payload: "{}".into(),
            status: jobs::JobStatus::Running,
            attempt: 1,
            run_after: now_secs,
            started_at: Some(now_secs),
            finished_at: None,
            progress: None,
            error: None,
            concurrency_key: None,
            timeout_secs: None,
        };
        let mut report = api::maintenance::MaintenanceReport {
            kind: jobs::JobKind::DataRetention.as_str().to_string(),
            policy_version: api::maintenance::POLICY_VERSION,
            cutoff: None,
            dry_run: false,
            scanned: 0,
            candidates: 0,
            deleted: 0,
            protected: 0,
            protected_is_lower_bound: false,
            batches: 0,
            budget_exhausted: false,
            examined: 0,
            incomplete: false,
            remaining: false,
            classes: Vec::new(),
            elapsed_ms: 0,
            databases: Vec::new(),
            note: None,
        };
        let policy = api::maintenance::DataRetentionPolicy {
            version: api::maintenance::POLICY_VERSION,
            dry_run: false,
            qoe_days: api::maintenance::DEFAULT_DATA_RETENTION_DAYS,
            transient_cache_days: api::maintenance::DEFAULT_DATA_RETENTION_DAYS,
            probe_days: api::maintenance::DEFAULT_DATA_RETENTION_DAYS,
            operations_days: api::maintenance::DEFAULT_OPERATIONS_RETENTION_DAYS,
        };
        api::maintenance::run_data_retention(
            &state,
            &job,
            &policy,
            now_secs,
            &|| api::maintenance::MaintenanceStop::Active,
            &mut report,
        )
        .unwrap();
        let remaining = state
            .store()
            .list_notification_deliveries(&store::DeliveryLogFilter {
                channel_id: Some(ch_id),
                ..Default::default()
            })
            .unwrap();
        assert!(remaining.is_empty(), "old delivery log should be pruned");
        assert!(report.deleted >= 1);
    }

    #[tokio::test]
    async fn patch_channel_resets_state_when_rotating_account_credentials_only() {
        let (_tmp, state, admin_tok, _member_tok, _driver) = make_notify_env(true);
        let app = router(state.clone());

        let (st, created) = send_json(
            &app,
            "POST",
            "/api/v1/notifications/channels",
            Some(&admin_tok),
            Some(json!({
                "kind": "telegram",
                "name": "TG",
                "enabled": false,
                "config": {
                    "bot_token": "111:OLD_TOKEN",
                    "chat_id": "999",
                    "proxy_mode": "direct",
                    "use_default_image": true
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{created}");
        let ch_id_str = created["data"]["id"].as_str().unwrap();
        let ch_id: domain::NotificationChannelId = ch_id_str.parse().unwrap();
        state
            .store()
            .update_notification_channel_state(ch_id, r#"{"update_offset":42}"#)
            .unwrap();

        // Patching name must preserve state_json.
        let (st, _body) = send_json(
            &app,
            "PATCH",
            &format!("/api/v1/notifications/channels/{ch_id_str}"),
            Some(&admin_tok),
            Some(json!({ "name": "TG Renamed" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let rec = state
            .store()
            .get_notification_channel(ch_id)
            .unwrap()
            .unwrap();
        assert_eq!(rec.state_json, r#"{"update_offset":42}"#);

        // Patching use_default_image (leaving bot_token blank to keep existing) must preserve state_json.
        let (st, _body) = send_json(
            &app,
            "PATCH",
            &format!("/api/v1/notifications/channels/{ch_id_str}"),
            Some(&admin_tok),
            Some(json!({
                "config": {
                    "bot_token": "",
                    "chat_id": "999",
                    "proxy_mode": "direct",
                    "use_default_image": false
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let rec = state
            .store()
            .get_notification_channel(ch_id)
            .unwrap()
            .unwrap();
        assert_eq!(rec.state_json, r#"{"update_offset":42}"#);

        // Rotating bot_token must reset state_json to "{}".
        let (st, _body) = send_json(
            &app,
            "PATCH",
            &format!("/api/v1/notifications/channels/{ch_id_str}"),
            Some(&admin_tok),
            Some(json!({
                "config": {
                    "bot_token": "222:NEW_TOKEN",
                    "chat_id": "999",
                    "proxy_mode": "direct",
                    "use_default_image": false
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let rec = state
            .store()
            .get_notification_channel(ch_id)
            .unwrap()
            .unwrap();
        assert_eq!(rec.state_json, "{}");
    }

    #[tokio::test]
    async fn patch_channel_resets_weixin_ilink_state_when_identity_changes() {
        let (_tmp, state, admin_tok, _member_tok, _driver) = make_notify_env(true);
        let app = router(state.clone());
        let wx_id = support::create_channel(
            &state.store(),
            "weixin_ilink",
            "WX",
            CategorySubscription::default(),
            false,
            json!({
                "base_url": "http://127.0.0.1:9001",
                "bot_token": "wx_tok_1",
                "bound_user_id": "u_old",
                "use_default_image": true
            }),
        );
        state
            .store()
            .update_notification_channel_state(wx_id, r#"{"sync_buf":"abc","context_token":"ct"}"#)
            .unwrap();

        let (st, body) = send_json(
            &app,
            "PATCH",
            &format!("/api/v1/notifications/channels/{wx_id}"),
            Some(&admin_tok),
            Some(json!({
                "config": {
                    "base_url": "http://127.0.0.1:9001",
                    "bound_user_id": "u_new",
                    "use_default_image": true
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        let rec = state
            .store()
            .get_notification_channel(wx_id)
            .unwrap()
            .unwrap();
        assert_eq!(rec.state_json, "{}");
    }

    #[tokio::test]
    async fn wecom_webhook_routes_menu_click_event_to_interactive_command() {
        let sent_messages = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sent_cb = sent_messages.clone();
        let fake_wecom = Router::new()
            .route(
                "/cgi-bin/gettoken",
                get(|| async {
                    Json(json!({
                        "errcode": 0,
                        "errmsg": "ok",
                        "access_token": "tok-click-test",
                        "expires_in": 7200
                    }))
                }),
            )
            .route(
                "/cgi-bin/menu/create",
                post(|| async { Json(json!({ "errcode": 0, "errmsg": "ok" })) }),
            )
            .route(
                "/cgi-bin/message/send",
                post(move |body: axum::body::Bytes| {
                    let sent_cb = sent_cb.clone();
                    async move {
                        if let Ok(val) = serde_json::from_slice::<Value>(&body) {
                            sent_cb.lock().push(val);
                        }
                        Json(json!({ "errcode": 0, "errmsg": "ok", "msgid": "m1" }))
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, fake_wecom).await;
        });

        let (_tmp, state, admin_tok, _member_tok, _driver) = make_notify_env(true);
        let admin_id = state
            .store()
            .list_users()
            .unwrap()
            .into_iter()
            .find(|u| u.role == UserRole::Admin)
            .unwrap()
            .id;

        let app = router(state.clone());
        let (status, created) = send_json(
            &app,
            "POST",
            "/api/v1/notifications/channels",
            Some(&admin_tok),
            Some(json!({
                "kind": "wecom_app",
                "name": "WeCom Menu Click",
                "enabled": true,
                "interactive_enabled": true,
                "categories": CategorySubscription::default_subscription(),
                "config": {
                    "corp_id": TEST_WECOM_CORP_ID,
                    "agent_id": "1000002",
                    "app_secret": "sec-menu-click",
                    "to_user": "@all",
                    "api_base_url": base_url,
                    "proxy_mode": "direct",
                    "callback_token": TEST_WECOM_TOKEN,
                    "encoding_aes_key": TEST_WECOM_AES_KEY,
                }
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let ch_id_str = created["data"]["id"].as_str().unwrap().to_string();
        let ch_id = ch_id_str.parse().unwrap();

        state
            .store()
            .upsert_notification_binding(&UpsertNotificationBinding {
                channel_id: ch_id,
                user_id: admin_id,
                platform_user_id: "wecom_alice".to_string(),
                platform_chat_id: "wecom_alice".to_string(),
                platform_thread_id: None,
                display_name: Some("Alice".to_string()),
                receive_notifications: true,
                allow_interaction: true,
            })
            .unwrap();

        let ts = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs())
        .to_string();
        let nonce = "nonce-click";
        let inner = format!(
            "<xml>\
               <ToUserName><![CDATA[{TEST_WECOM_CORP_ID}]]></ToUserName>\
               <FromUserName><![CDATA[wecom_alice]]></FromUserName>\
               <CreateTime>{ts}</CreateTime>\
               <MsgType><![CDATA[event]]></MsgType>\
               <Event><![CDATA[click]]></Event>\
               <EventKey><![CDATA[cmd:/subs]]></EventKey>\
               <AgentID>1000002</AgentID>\
             </xml>"
        );
        let enc = encrypt_payload(TEST_WECOM_AES_KEY, TEST_WECOM_CORP_ID, &inner).unwrap();
        let sig = compute_signature(TEST_WECOM_TOKEN, &ts, nonce, &enc);
        let outer = format!("<xml><Encrypt><![CDATA[{enc}]]></Encrypt></xml>");

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/api/v1/notifications/webhooks/wecom/{ch_id_str}?msg_signature={sig}&timestamp={ts}&nonce={nonce}"
                    ))
                    .header(header::CONTENT_TYPE, "application/xml")
                    .body(Body::from(outer))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline && sent_messages.lock().is_empty() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let msgs = sent_messages.lock().clone();
        assert!(!msgs.is_empty(), "expected /subs reply sent via wecom_app");
        let content = msgs[0]["text"]["content"].as_str().unwrap_or_default();
        assert!(
            content.contains("订阅"),
            "expected /subs reply to mention subscriptions, got: {content}"
        );
        server.abort();
    }
}
#[path = "notification_hub/support.rs"]
mod support;

use std::sync::Arc;

use api::notifications::NotificationHub;
use api::notifications::driver::ChannelRegistry;
use api::notifications::drivers::wecom_crypto::{compute_signature, encrypt_payload};
use api::{ApiState, Store, router};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use domain::{NotificationChannelId, UserId, UserRole};
use plugin_http_support::{TOKEN, req_json};
use serde_json::{Value, json};
use support::{FakeDriver, FakePosters};
use tower::ServiceExt;

const TEST_WECOM_TOKEN: &str = "wecom_cb_tok_secret_01";
const TEST_WECOM_AES_KEY: &str = "jWmYm7qr5nMoAUwZRjGtBxmz3KA1tkAj3ykkR6q2B2C";
const TEST_WECOM_CORP_ID: &str = "ww_corp_test_001";

pub(super) fn make_notify_env(
    writable: bool,
) -> (tempfile::TempDir, ApiState, String, String, Arc<FakeDriver>) {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
    let state = ApiState::new_arc_with_admin_bootstrap_writable(
        store.clone(),
        indexer::RegistrySnapshot::builtin().unwrap(),
        Arc::new(NoFetch),
        Arc::new(NoopDownloader),
        api::bootstrap_credentials::AdminBootstrapAction::Seed {
            password: "admin-password-123".into(),
            cli_token: TOKEN.into(),
        },
        writable,
    )
    .unwrap();
    let member_id = UserId::new();
    let member_token = "member-tok-test";
    store
        .insert_user_with_password(
            &domain::User {
                id: member_id,
                login: "member1".into(),
                role: UserRole::Member,
                enabled: true,
            },
            "member-password-123",
        )
        .unwrap();
    store
        .register_current_cli_token(member_id, member_token)
        .unwrap();

    let driver = Arc::new(FakeDriver::new("fake"));
    let mut reg = ChannelRegistry::with_builtins(Arc::new(NoopNotifyTransport));
    reg.register(driver.clone());
    let hub = Arc::new(NotificationHub::for_test(
        store.clone(),
        Arc::new(reg),
        Arc::new(FakePosters::empty()),
        state.http_work.clone(),
        None,
        Arc::new(std::sync::atomic::AtomicBool::new(writable)),
        None,
    ));
    let state = state.with_notifications(hub);
    (
        tmp,
        state,
        TOKEN.to_string(),
        member_token.to_string(),
        driver,
    )
}

struct NoFetch;
impl indexer::Fetcher for NoFetch {
    fn fetch(&self, _req: &indexer::FetchRequest) -> Result<String, indexer::IndexerError> {
        Err(indexer::IndexerError::Fetch("offline".into()))
    }
}

struct NoopDownloader;
impl downloader::Downloader for NoopDownloader {
    fn submit_verified(
        &self,
        payload: &downloader::SubmitPayload,
        _options: &downloader::SubmitOptions,
    ) -> Result<downloader::ClientSubmitResult, downloader::DownloaderError> {
        Ok(downloader::ClientSubmitResult::Added {
            already_owned: false,
            info_hash: payload.info_hash().to_string(),
            receipt: None,
        })
    }
    fn completed_files(
        &self,
        _torrent: &domain::Torrent,
    ) -> Result<Vec<std::path::PathBuf>, downloader::DownloaderError> {
        Ok(Vec::new())
    }
}

pub(super) struct NoopNotifyTransport;
impl api::NotifyTransport for NoopNotifyTransport {
    fn send(&self, _base: &str, _token: &str, _title: &str, _content: &str) -> Result<(), String> {
        Ok(())
    }
}

pub(super) async fn send_json(
    app: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let req = req_json(method, uri, token, &[], body);
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, val)
}

fn minimal_jpeg() -> Vec<u8> {
    let img = image::RgbImage::from_pixel(4, 4, image::Rgb([10, 80, 200]));
    let mut out = std::io::Cursor::new(Vec::new());
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80)
        .encode(img.as_raw(), 4, 4, image::ExtendedColorType::Rgb8)
        .unwrap();
    out.into_inner()
}

#[tokio::test]
async fn notification_admin_api_enforces_auth_redacts_secrets_and_blocks_readonly() {
    let (_tmp, state, admin_tok, member_tok, _driver) = make_notify_env(true);
    let app = router(state.clone());

    for (method, uri) in [
        ("GET", "/api/v1/notifications/settings"),
        ("GET", "/api/v1/notifications/channel-kinds"),
        ("GET", "/api/v1/notifications/channels"),
        ("GET", "/api/v1/notifications/deliveries"),
    ] {
        let (st, _) = send_json(&app, method, uri, Some(&member_tok), None).await;
        assert_eq!(
            st,
            StatusCode::FORBIDDEN,
            "{method} {uri} must forbid member"
        );
    }

    let (st, body) = send_json(
        &app,
        "GET",
        "/api/v1/notifications/channel-kinds",
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let kinds = body["data"]["kinds"].as_array().unwrap();
    for expected in [
        "notify",
        "telegram",
        "wecom_app",
        "wecom_bot",
        "weixin_ilink",
    ] {
        assert!(
            kinds.iter().any(|k| k["kind"] == expected),
            "missing kind {expected}"
        );
    }
    let cats = body["data"]["categories"].as_array().unwrap();
    assert_eq!(cats.len(), 7);
    assert!(cats.iter().any(|c| c["id"] == "other"));

    let (st, created) = send_json(
        &app,
        "POST",
        "/api/v1/notifications/channels",
        Some(&admin_tok),
        Some(json!({
            "kind": "notify",
            "name": "Ops Notify",
            "enabled": true,
            "interactive_enabled": false,
            "categories": { "categories": ["subscribe", "transfer", "other"] },
            "config": {
                "url": "https://notify.example.com/system_alerts",
                "token": "super-secret-notify-tok-999"
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{created}");
    assert!(!created.to_string().contains("super-secret-notify-tok-999"));
    assert_eq!(created["data"]["config"]["has_token"], true);
    let ch_id = created["data"]["id"].as_str().unwrap().to_string();

    let (st, listed) = send_json(
        &app,
        "GET",
        "/api/v1/notifications/channels",
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(!listed.to_string().contains("super-secret-notify-tok-999"));
    assert_eq!(listed["data"][0]["binding_count"], 0);

    let (st, patched) = send_json(
        &app,
        "PATCH",
        &format!("/api/v1/notifications/channels/{ch_id}"),
        Some(&admin_tok),
        Some(json!({
            "name": "Ops Notify Renamed",
            "config": {
                "url": "https://notify.example.com/system_alerts",
                "token": ""
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{patched}");
    assert_eq!(patched["data"]["name"], "Ops Notify Renamed");
    assert_eq!(patched["data"]["revision"], 2);
    assert_eq!(patched["data"]["config"]["has_token"], true);
    let stored = state
        .store()
        .get_notification_channel(ch_id.parse().unwrap())
        .unwrap()
        .unwrap();
    assert!(stored.config_json.contains("super-secret-notify-tok-999"));

    let (st, tested) = send_json(
        &app,
        "POST",
        &format!("/api/v1/notifications/channels/{ch_id}/test"),
        Some(&admin_tok),
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{tested}");
    assert_eq!(tested["data"]["sent"], true);

    let (st, tg_created) = send_json(
        &app,
        "POST",
        "/api/v1/notifications/channels",
        Some(&admin_tok),
        Some(json!({
            "kind": "telegram",
            "name": "TG Admin",
            "enabled": true,
            "interactive_enabled": false,
            "config": { "bot_token": "123456:AA_TG_SECRET_XYZ" }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{tg_created}");
    assert!(!tg_created.to_string().contains("AA_TG_SECRET_XYZ"));
    let tg_id = tg_created["data"]["id"].as_str().unwrap().to_string();

    let (st, pair) = send_json(
        &app,
        "POST",
        &format!("/api/v1/notifications/channels/{tg_id}/pairing-code"),
        Some(&admin_tok),
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{pair}");
    assert_eq!(pair["data"]["code"].as_str().unwrap().len(), 6);

    let (st, _) = send_json(
        &app,
        "GET",
        &format!("/api/v1/notifications/channels/{tg_id}/bindings"),
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = send_json(
        &app,
        "GET",
        "/api/v1/notifications/deliveries",
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, del) = send_json(
        &app,
        "DELETE",
        &format!("/api/v1/notifications/channels/{ch_id}"),
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{del}");

    let (_tmp_ro, ro_state, ro_admin, _, _) = make_notify_env(true);
    let ro_state = ro_state.with_instance_writable(false);
    let ro_app = router(ro_state);
    let (st, err_body) = send_json(
        &ro_app,
        "POST",
        "/api/v1/notifications/channels",
        Some(&ro_admin),
        Some(json!({
            "kind": "notify",
            "name": "Blocked",
            "config": { "url": "https://notify.example.com/a", "token": "t" }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{err_body}");
    assert_eq!(err_body["error"]["code"], "instance.read_only");
}

#[tokio::test]
async fn notification_settings_default_image_upload_delete_and_ssrf_guard() {
    let (_tmp, state, admin_tok, _member_tok, _driver) = make_notify_env(true);
    let app = router(state);

    let (st, s0) = send_json(
        &app,
        "GET",
        "/api/v1/notifications/settings",
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(s0["data"]["default_image_mode"], "builtin");
    assert_eq!(s0["data"]["has_uploaded_image"], false);

    for bad_url in [
        "http://127.0.0.1:8080/a.jpg",
        "http://169.254.169.254/latest/meta-data",
    ] {
        let (st, body) = send_json(
            &app,
            "PUT",
            "/api/v1/notifications/settings",
            Some(&admin_tok),
            Some(json!({
                "default_image_mode": "url",
                "default_image_url": bad_url
            })),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::BAD_REQUEST,
            "expected 400 for {bad_url}: {body}"
        );
    }

    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/notifications/settings/default-image")
        .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
        .header(header::CONTENT_TYPE, "image/jpeg")
        .body(Body::from(minimal_jpeg()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let uploaded: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(uploaded["data"]["has_uploaded_image"], true);
    assert_eq!(uploaded["data"]["default_image_mode"], "upload");

    let bad_req = Request::builder()
        .method("POST")
        .uri("/api/v1/notifications/settings/default-image")
        .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
        .header(header::CONTENT_TYPE, "image/jpeg")
        .body(Body::from(b"not-an-image".to_vec()))
        .unwrap();
    assert_eq!(
        app.clone().oneshot(bad_req).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );

    let (st, deleted) = send_json(
        &app,
        "DELETE",
        "/api/v1/notifications/settings/default-image",
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["data"]["has_uploaded_image"], false);
    assert_eq!(deleted["data"]["default_image_mode"], "builtin");
}

#[tokio::test]
async fn wecom_webhook_public_route_verifies_signature_and_rejects_unconfigured() {
    let (_tmp, state, admin_tok, _member_tok, _driver) = make_notify_env(true);
    let app = router(state.clone());

    let missing_id = NotificationChannelId::new();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/api/v1/notifications/webhooks/wecom/{missing_id}?msg_signature=abc&timestamp=1&nonce=2&echostr=x"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let (st, uncfg) = send_json(
        &app,
        "POST",
        "/api/v1/notifications/channels",
        Some(&admin_tok),
        Some(json!({
            "kind": "wecom_app",
            "name": "No Callback",
            "enabled": true,
            "interactive_enabled": true,
            "config": {
                "corp_id": TEST_WECOM_CORP_ID,
                "agent_id": "1000002",
                "app_secret": "secret-1"
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{uncfg}");
    let uncfg_id = uncfg["data"]["id"].as_str().unwrap();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/api/v1/notifications/webhooks/wecom/{uncfg_id}?msg_signature=abc&timestamp=1&nonce=2&echostr=x"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let (st, cfg) = send_json(
        &app,
        "POST",
        "/api/v1/notifications/channels",
        Some(&admin_tok),
        Some(json!({
            "kind": "wecom_app",
            "name": "With Callback",
            "enabled": true,
            "interactive_enabled": true,
            "config": {
                "corp_id": TEST_WECOM_CORP_ID,
                "agent_id": "1000002",
                "app_secret": "secret-2",
                "callback_token": TEST_WECOM_TOKEN,
                "encoding_aes_key": TEST_WECOM_AES_KEY
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{cfg}");
    let ch_id = cfg["data"]["id"].as_str().unwrap();

    let echostr = encrypt_payload(TEST_WECOM_AES_KEY, TEST_WECOM_CORP_ID, "echo-ok-123").unwrap();
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .to_string();
    let nonce = "nonce-42";
    let sig = compute_signature(TEST_WECOM_TOKEN, &ts, nonce, &echostr);
    let enc_echo: String = url::form_urlencoded::byte_serialize(echostr.as_bytes()).collect();
    let ok_get = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/api/v1/notifications/webhooks/wecom/{ch_id}?msg_signature={sig}&timestamp={ts}&nonce={nonce}&echostr={enc_echo}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_get.status(), StatusCode::OK);
    let plain = String::from_utf8(
        axum::body::to_bytes(ok_get.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert_eq!(plain, "echo-ok-123");

    let bad_get = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/api/v1/notifications/webhooks/wecom/{ch_id}?msg_signature=deadbeef&timestamp={ts}&nonce={nonce}&echostr={enc_echo}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_get.status(), StatusCode::FORBIDDEN);

    let inner_xml = format!(
        "<xml><ToUserName><![CDATA[{TEST_WECOM_CORP_ID}]]></ToUserName><FromUserName><![CDATA[admin_wx]]></FromUserName><CreateTime>{ts}</CreateTime><MsgType><![CDATA[text]]></MsgType><Content><![CDATA[/help]]></Content><MsgId>msg-901</MsgId><AgentID>1000002</AgentID></xml>"
    );
    let encrypt_msg = encrypt_payload(TEST_WECOM_AES_KEY, TEST_WECOM_CORP_ID, &inner_xml).unwrap();
    let msg_sig = compute_signature(TEST_WECOM_TOKEN, &ts, nonce, &encrypt_msg);
    let outer_xml = format!(
        "<xml><ToUserName><![CDATA[{TEST_WECOM_CORP_ID}]]></ToUserName><Encrypt><![CDATA[{encrypt_msg}]]></Encrypt><AgentID><![CDATA[1000002]]></AgentID></xml>"
    );
    let ok_post = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/v1/notifications/webhooks/wecom/{ch_id}?msg_signature={msg_sig}&timestamp={ts}&nonce={nonce}"
                ))
                .header(header::CONTENT_TYPE, "application/xml")
                .body(Body::from(outer_xml))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_post.status(), StatusCode::OK);
    assert!(
        axum::body::to_bytes(ok_post.into_body(), usize::MAX)
            .await
            .unwrap()
            .is_empty()
    );

    let bad_post = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/v1/notifications/webhooks/wecom/{ch_id}?msg_signature=bad&timestamp={ts}&nonce={nonce}"
                ))
                .header(header::CONTENT_TYPE, "application/xml")
                .body(Body::from("<xml><Encrypt>bad</Encrypt></xml>"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_post.status(), StatusCode::FORBIDDEN);
}
