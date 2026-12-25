//! Integration tests for `NotificationHub`, `ChannelDriver` registry,
//! default notification image handling, and the built-in `notify` driver.

mod round1_regressions {
    //! Round 1 review remediation regression tests for `NotificationHub`.

    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use api::Store;
    use api::blocking_budget::BlockingBudget;
    use api::notifications::default_image::{DefaultImageFetcher, normalize_poster_for_delivery};
    use api::notifications::driver::{
        BoxFuture, ChannelAccountRuntime, ChannelConfigError, ChannelDriver, ChannelRegistry,
        DeliveryOutcome, InboundContext, OutboundTarget, RenderedOutbound, SendContext,
    };
    use api::notifications::hub::NotificationHub;
    use api::write_gate::WriteGate;
    use domain::{
        CategorySubscription, ChannelBindingMode, ChannelCapabilities, ChannelKindDescriptor,
        DefaultNotificationImageMode, NotificationCategory, NotificationChannelStatus,
        NotificationDeliveryStatus,
    };
    use parking_lot::Mutex;
    use serde_json::{Value, json};
    use store::DeliveryLogFilter;
    use tokio::task::JoinHandle;
    use tokio_util::sync::CancellationToken;

    use super::support::{FakePosters, create_channel, msg, wait_for};

    struct StateRecordingDriver {
        states: Arc<Mutex<Vec<Value>>>,
        inbound_ctxs: Arc<Mutex<Vec<InboundContext>>>,
        spawns: Arc<AtomicUsize>,
        stops: Arc<AtomicUsize>,
    }

    impl StateRecordingDriver {
        fn new() -> Self {
            Self {
                states: Arc::new(Mutex::new(Vec::new())),
                inbound_ctxs: Arc::new(Mutex::new(Vec::new())),
                spawns: Arc::new(AtomicUsize::new(0)),
                stops: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl ChannelDriver for StateRecordingDriver {
        fn descriptor(&self) -> ChannelKindDescriptor {
            ChannelKindDescriptor {
                kind: "state_rec".into(),
                display_name: "StateRec".into(),
                description: "test".into(),
                capabilities: ChannelCapabilities {
                    outbound: true,
                    inbound: true,
                    photo: true,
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
            self.states.lock().push(account.state.clone());
            Box::pin(async { DeliveryOutcome::Delivered })
        }
        fn spawn_inbound(
            &self,
            ctx: InboundContext,
            _account: ChannelAccountRuntime,
            cancel: CancellationToken,
        ) -> Option<JoinHandle<()>> {
            self.spawns.fetch_add(1, Ordering::SeqCst);
            self.inbound_ctxs.lock().push(ctx);
            struct StopGuard(Arc<AtomicUsize>);
            impl Drop for StopGuard {
                fn drop(&mut self) {
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
            }
            let guard = StopGuard(self.stops.clone());
            Some(tokio::spawn(async move {
                let _guard = guard;
                cancel.cancelled().await;
            }))
        }
    }

    #[tokio::test]
    async fn worker_reads_live_state_after_on_state_update() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
        let driver = Arc::new(StateRecordingDriver::new());
        let mut reg = ChannelRegistry::new();
        reg.register(driver.clone());
        let ch = create_channel(
            &store,
            "state_rec",
            "WeixinLive",
            CategorySubscription::default_subscription(),
            true,
            json!({ "chat_id": "u1" }),
        );
        let hub = NotificationHub::for_test(
            store.clone(),
            Arc::new(reg),
            Arc::new(FakePosters::empty()),
            Arc::new(BlockingBudget::new(2)),
            None,
            Arc::new(AtomicBool::new(true)),
            None,
        );
        hub.start_all().await;
        wait_for(Duration::from_secs(2), || {
            !driver.inbound_ctxs.lock().is_empty()
        })
        .await;

        let ctx = driver.inbound_ctxs.lock()[0].clone();
        (ctx.on_state_update)(ch, json!({ "context_token": "tok_live" }));

        hub.publish(msg("m-live", NotificationCategory::Transfer, None, None));
        wait_for(Duration::from_secs(2), || !driver.states.lock().is_empty()).await;
        assert_eq!(driver.states.lock()[0]["context_token"], json!("tok_live"));
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn hub_write_gate_skips_sqlite_writes_for_state_status_and_delivery() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
        let driver = Arc::new(StateRecordingDriver::new());
        let mut reg = ChannelRegistry::new();
        reg.register(driver.clone());
        let ch = create_channel(
            &store,
            "state_rec",
            "Gated",
            CategorySubscription::default_subscription(),
            true,
            json!({ "chat_id": "u1" }),
        );
        let gate = Arc::new(WriteGate::new());
        let hub = NotificationHub::for_test(
            store.clone(),
            Arc::new(reg),
            Arc::new(FakePosters::empty()),
            Arc::new(BlockingBudget::new(2)),
            None,
            Arc::new(AtomicBool::new(true)),
            None,
        )
        .with_write_gate(gate.clone());
        hub.start_all().await;
        wait_for(Duration::from_secs(2), || {
            !driver.inbound_ctxs.lock().is_empty()
        })
        .await;

        let _closed = gate.close();
        let ctx = driver.inbound_ctxs.lock()[0].clone();
        (ctx.on_state_update)(ch, json!({ "seq": 99 }));
        (ctx.on_status_change)(ch, NotificationChannelStatus::Error, Some("boom".into()));
        hub.publish(msg("m-gated", NotificationCategory::Transfer, None, None));
        wait_for(Duration::from_secs(2), || !driver.states.lock().is_empty()).await;
        tokio::time::sleep(Duration::from_millis(80)).await;

        let rec = store.get_notification_channel(ch).unwrap().unwrap();
        assert_eq!(rec.state_json, "{}");
        assert_eq!(rec.status, NotificationChannelStatus::Active);
        let deliveries = store
            .list_notification_deliveries(&DeliveryLogFilter {
                channel_id: Some(ch),
                ..Default::default()
            })
            .unwrap();
        assert!(
            deliveries.is_empty(),
            "expected no SQLite delivery write while gated"
        );
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn hub_pause_and_resume_channels_keeps_active_state_and_restarts_cleanly() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
        let driver = Arc::new(StateRecordingDriver::new());
        let mut reg = ChannelRegistry::new();
        reg.register(driver.clone());
        let _ch = create_channel(
            &store,
            "state_rec",
            "PauseResume",
            CategorySubscription::default_subscription(),
            true,
            json!({ "chat_id": "u1" }),
        );
        let hub = NotificationHub::for_test(
            store.clone(),
            Arc::new(reg),
            Arc::new(FakePosters::empty()),
            Arc::new(BlockingBudget::new(2)),
            None,
            Arc::new(AtomicBool::new(true)),
            None,
        );
        hub.start_all().await;
        wait_for(Duration::from_secs(2), || {
            driver.spawns.load(Ordering::SeqCst) == 1
        })
        .await;

        hub.pause_all_channels().await;
        assert_eq!(driver.stops.load(Ordering::SeqCst), 1);

        hub.start_all().await;
        wait_for(Duration::from_secs(2), || {
            driver.spawns.load(Ordering::SeqCst) == 2
        })
        .await;
        hub.shutdown().await;
    }

    #[test]
    fn hub_validates_custom_proxy_url_against_self_listen_and_metadata() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
        let driver = Arc::new(StateRecordingDriver::new());
        let mut reg = ChannelRegistry::new();
        reg.register(driver);
        let self_listen = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 18765);
        let hub = NotificationHub::for_test(
            store,
            Arc::new(reg),
            Arc::new(FakePosters::empty()),
            Arc::new(BlockingBudget::new(2)),
            Some(self_listen),
            Arc::new(AtomicBool::new(true)),
            None,
        );
        assert!(
            hub.validate_channel_config(
                "state_rec",
                &json!({ "custom_proxy_url": "http://127.0.0.1:18765" }),
                None,
            )
            .is_err()
        );
        assert!(
            hub.validate_channel_config(
                "state_rec",
                &json!({ "custom_proxy_url": "http://169.254.169.254/latest/meta-data/" }),
                None,
            )
            .is_err()
        );
        assert!(
            hub.validate_channel_config(
                "state_rec",
                &json!({ "custom_proxy_url": "socks5://127.0.0.1:7890" }),
                None,
            )
            .is_ok()
        );
    }

    #[tokio::test]
    async fn hub_caches_remote_default_image_across_deliveries() {
        struct CountingFetcher(Arc<AtomicUsize>);
        impl DefaultImageFetcher for CountingFetcher {
            fn fetch(
                &self,
                _url: &url::Url,
                _self_listen: Option<SocketAddr>,
            ) -> Result<(Vec<u8>, String), String> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok((
                    api::notifications::default_image::BUILTIN_BANNER_BYTES.to_vec(),
                    "image/jpeg".to_string(),
                ))
            }
        }

        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
        api::notifications::default_image::save_settings(
            &store,
            DefaultNotificationImageMode::Url,
            Some("https://example.com/banner.jpg".to_string()),
            None,
        )
        .unwrap();
        let driver = Arc::new(StateRecordingDriver::new());
        let mut reg = ChannelRegistry::new();
        reg.register(driver.clone());
        let ch = create_channel(
            &store,
            "state_rec",
            "ImgCache",
            CategorySubscription::default_subscription(),
            false,
            json!({ "chat_id": "u1", "use_default_image": true }),
        );
        let hits = Arc::new(AtomicUsize::new(0));
        let hub = NotificationHub::for_test(
            store.clone(),
            Arc::new(reg),
            Arc::new(FakePosters::empty()),
            Arc::new(BlockingBudget::new(2)),
            None,
            Arc::new(AtomicBool::new(true)),
            Some(Arc::new(CountingFetcher(hits.clone()))),
        );
        hub.start_all().await;
        hub.publish(msg("img-1", NotificationCategory::Transfer, None, None));
        hub.publish(msg("img-2", NotificationCategory::Transfer, None, None));
        wait_for(Duration::from_secs(2), || driver.states.lock().len() == 2).await;
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "remote image should be cached"
        );

        let logs = store
            .list_notification_deliveries(&DeliveryLogFilter {
                channel_id: Some(ch),
                status: Some(NotificationDeliveryStatus::Delivered),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(logs.len(), 2);
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn hub_drop_without_shutdown_cancels_tasks_and_releases_store() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
        let weak_store = Arc::downgrade(&store);
        let driver = Arc::new(StateRecordingDriver::new());
        let mut reg = ChannelRegistry::new();
        reg.register(driver.clone());
        let _ch = create_channel(
            &store,
            "state_rec",
            "DropMe",
            CategorySubscription::default_subscription(),
            true,
            json!({ "chat_id": "u1" }),
        );
        let hub = NotificationHub::for_test(
            store.clone(),
            Arc::new(reg),
            Arc::new(FakePosters::empty()),
            Arc::new(BlockingBudget::new(2)),
            None,
            Arc::new(AtomicBool::new(true)),
            None,
        );
        hub.start_all().await;
        wait_for(Duration::from_secs(2), || {
            driver.spawns.load(Ordering::SeqCst) == 1
        })
        .await;
        let stops = driver.stops.clone();
        driver.inbound_ctxs.lock().clear();
        drop(driver);
        drop(hub);
        drop(store);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if stops.load(Ordering::SeqCst) == 1 && weak_store.strong_count() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "hub drop leaked: stops={}, weak_store.strong_count={}",
            stops.load(Ordering::SeqCst),
            weak_store.strong_count()
        );
    }

    #[test]
    fn normalize_poster_handles_oversized_dimensions_safely() {
        // 1x1 valid WebP is fine; a crafted oversized GIF header must be rejected without OOM.
        let mut big_gif = Vec::from(&b"GIF89a"[..]);
        big_gif.extend_from_slice(&20_000u16.to_le_bytes()); // width = 20000
        big_gif.extend_from_slice(&20_000u16.to_le_bytes()); // height = 20000
        big_gif.extend_from_slice(&[0x00, 0x00, 0x00, 0x3B]);
        assert!(normalize_poster_for_delivery(big_gif, "image/gif").is_none());
    }

    #[tokio::test]
    async fn hub_guards_start_and_reload_when_readonly_or_shutting_down() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
        let driver = Arc::new(StateRecordingDriver::new());
        let mut reg = ChannelRegistry::new();
        reg.register(driver.clone());
        let ch = create_channel(
            &store,
            "state_rec",
            "GuardLife",
            CategorySubscription::default_subscription(),
            true,
            json!({ "chat_id": "u1" }),
        );
        let writable = Arc::new(AtomicBool::new(false));
        let hub = NotificationHub::for_test(
            store,
            Arc::new(reg),
            Arc::new(FakePosters::empty()),
            Arc::new(BlockingBudget::new(2)),
            None,
            writable.clone(),
            None,
        );

        // Read-only hub must not start channels on start_all or reload_channel.
        hub.start_all().await;
        hub.reload_channel(ch).await;
        assert!(!hub.is_channel_active(ch));
        assert_eq!(driver.spawns.load(Ordering::SeqCst), 0);

        // Turning writable back on allows startup.
        writable.store(true, Ordering::Release);
        hub.start_all().await;
        wait_for(Duration::from_secs(2), || {
            driver.spawns.load(Ordering::SeqCst) == 1
        })
        .await;
        assert!(hub.is_channel_active(ch));

        // After shutdown(), start_all and reload_channel must not restart channels.
        hub.shutdown().await;
        assert!(!hub.is_channel_active(ch));
        hub.start_all().await;
        hub.reload_channel(ch).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!hub.is_channel_active(ch));
        assert_eq!(driver.spawns.load(Ordering::SeqCst), 1);
    }
}
#[path = "notification_hub/support.rs"]
mod support;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use api::blocking_budget::BlockingBudget;
use api::notifications::default_image::{
    BUILTIN_BANNER_BYTES, DEFAULT_IMAGE_MAX_UPLOAD_BYTES, delete_uploaded_image,
    detect_image_content_type, save_settings, store_uploaded_image, validate_channel_base_url,
    validate_default_image_url,
};
use api::notifications::driver::{
    ChannelAccountRuntime, ChannelDriver, ChannelRegistry, DeliveryOutcome, OutboundTarget,
    RenderedOutbound, SendContext,
};
use api::notifications::drivers::notify::{NotifyDriver, http_transport};
use api::{NotifyTransport, Store};
use axum::Router;
use axum::body::Bytes;
use axum::extract::Path as AxumPath;
use axum::http::HeaderMap;
use axum::routing::post;
use domain::{
    CategorySubscription, DefaultNotificationImageMode, MediaId, NotificationCategory,
    NotificationChannelId, NotificationChannelStatus, NotificationDeliveryStatus,
    NotificationSeverity, PosterSource,
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use store::DeliveryLogFilter;
use support::{FakeDriver, FakePosters, create_channel, make_hub, msg, wait_for};
use tokio::sync::Notify;

#[tokio::test]
async fn hub_routes_by_category_and_supports_other_toggle() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
    let driver = Arc::new(FakeDriver::new("fake"));
    let mut reg = ChannelRegistry::new();
    reg.register(driver.clone());

    let ch_a = create_channel(
        &store,
        "fake",
        "A",
        CategorySubscription {
            categories: vec![
                NotificationCategory::Subscribe,
                NotificationCategory::Transfer,
            ],
            plugin_ids: None,
        },
        false,
        json!({ "chat_id": "a" }),
    );
    let ch_b = create_channel(
        &store,
        "fake",
        "B",
        CategorySubscription {
            categories: vec![NotificationCategory::Other],
            plugin_ids: None,
        },
        false,
        json!({ "chat_id": "b" }),
    );

    let hub = make_hub(
        store.clone(),
        reg,
        Arc::new(FakePosters::empty()),
        true,
        None,
    );
    hub.start_all().await;

    hub.publish(msg("e1", NotificationCategory::Transfer, None, None));
    hub.publish(msg("e2", NotificationCategory::Other, None, None));
    wait_for(Duration::from_secs(2), || driver.recorded().len() == 2).await;

    let sent = driver.recorded();
    assert!(
        sent.iter()
            .any(|s| s.channel_id == ch_a && s.target_chat_id == "a" && s.msg.event_id == "e1")
    );
    assert!(
        sent.iter()
            .any(|s| s.channel_id == ch_b && s.target_chat_id == "b" && s.msg.event_id == "e2")
    );

    store
        .update_notification_channel(
            ch_b,
            &store::UpdateNotificationChannel {
                categories: Some(CategorySubscription {
                    categories: vec![NotificationCategory::Subscribe],
                    plugin_ids: None,
                }),
                ..Default::default()
            },
        )
        .unwrap();
    hub.reload_channel(ch_b).await;

    hub.publish(msg("e3", NotificationCategory::Other, None, None));
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(driver.recorded().len(), 2);
    hub.shutdown().await;
}

#[tokio::test]
async fn hub_dedupes_same_channel_and_dedupe_key_within_window() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
    let driver = Arc::new(FakeDriver::new("fake"));
    let mut reg = ChannelRegistry::new();
    reg.register(driver.clone());

    create_channel(
        &store,
        "fake",
        "A",
        CategorySubscription::default_subscription(),
        false,
        json!({ "chat_id": "a" }),
    );
    let hub = make_hub(store, reg, Arc::new(FakePosters::empty()), true, None);
    hub.start_all().await;

    hub.publish(msg(
        "d1",
        NotificationCategory::Subscribe,
        Some("sub:42:done"),
        None,
    ));
    hub.publish(msg(
        "d2",
        NotificationCategory::Subscribe,
        Some("sub:42:done"),
        None,
    ));
    hub.publish(msg(
        "d3",
        NotificationCategory::Subscribe,
        Some("sub:43:done"),
        None,
    ));

    wait_for(Duration::from_secs(2), || driver.recorded().len() == 2).await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    let ids: Vec<_> = driver
        .recorded()
        .into_iter()
        .map(|s| s.msg.event_id)
        .collect();
    assert_eq!(ids, vec!["d1", "d3"]);
    hub.shutdown().await;
}

#[tokio::test]
async fn hub_retries_retryable_does_not_replay_unknown_and_marks_auth_invalid_stale() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
    let driver = Arc::new(FakeDriver::new("fake").with_inbound());
    let mut reg = ChannelRegistry::new();
    reg.register(driver.clone());

    let ch_id = create_channel(
        &store,
        "fake",
        "A",
        CategorySubscription::default_subscription(),
        true,
        json!({ "chat_id": "a" }),
    );
    driver.push_outcomes(vec![
        DeliveryOutcome::Retryable {
            retry_after_ms: Some(10),
            reason: "rate limit".into(),
        },
        DeliveryOutcome::Delivered,
        DeliveryOutcome::Unknown {
            reason: "read timeout".into(),
        },
        DeliveryOutcome::Permanent {
            reason: "token revoked Bearer sec_tok_123".into(),
            auth_invalid: true,
        },
    ]);

    let hub = make_hub(
        store.clone(),
        reg,
        Arc::new(FakePosters::empty()),
        true,
        None,
    );
    hub.start_all().await;

    hub.publish(msg("r1", NotificationCategory::Site, None, None));
    hub.publish(msg("u1", NotificationCategory::Site, None, None));
    hub.publish(msg("p1", NotificationCategory::Site, None, None));

    wait_for(Duration::from_secs(2), || {
        store
            .list_notification_deliveries(&DeliveryLogFilter {
                channel_id: Some(ch_id),
                ..Default::default()
            })
            .unwrap()
            .len()
            == 3
    })
    .await;

    let logs = store
        .list_notification_deliveries(&DeliveryLogFilter {
            channel_id: Some(ch_id),
            ..Default::default()
        })
        .unwrap();
    let find = |eid: &str| logs.iter().find(|l| l.event_id == eid).unwrap();

    assert_eq!(find("r1").status, NotificationDeliveryStatus::Delivered);
    assert_eq!(find("r1").attempts, 2);
    assert_eq!(find("u1").status, NotificationDeliveryStatus::Unknown);
    assert_eq!(find("u1").attempts, 1);
    assert_eq!(find("p1").status, NotificationDeliveryStatus::Failed);
    assert_eq!(find("p1").attempts, 1);
    assert!(
        !find("p1")
            .error_message
            .as_deref()
            .unwrap_or_default()
            .contains("sec_tok_123")
    );
    let channel = store.get_notification_channel(ch_id).unwrap().unwrap();
    assert_eq!(channel.status, NotificationChannelStatus::Stale);
    hub.shutdown().await;
}

#[tokio::test]
async fn hub_does_not_block_caller_when_channel_queue_full_and_logs_dropped() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
    let entered = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());
    let driver = Arc::new(FakeDriver::new("fake").with_block(entered.clone(), gate.clone()));
    let mut reg = ChannelRegistry::new();
    reg.register(driver.clone());

    let ch_id = create_channel(
        &store,
        "fake",
        "Slow",
        CategorySubscription::default_subscription(),
        false,
        json!({ "chat_id": "slow" }),
    );
    let hub = make_hub(
        store.clone(),
        reg,
        Arc::new(FakePosters::empty()),
        true,
        None,
    );
    hub.start_all().await;

    hub.publish(msg("m0", NotificationCategory::Other, None, None));
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("worker entered send");

    let start = Instant::now();
    for i in 1..=140 {
        hub.publish(msg(
            &format!("m{i}"),
            NotificationCategory::Other,
            None,
            None,
        ));
    }
    assert!(start.elapsed() < Duration::from_millis(500));

    wait_for(Duration::from_secs(2), || {
        store
            .list_notification_deliveries(&DeliveryLogFilter {
                channel_id: Some(ch_id),
                status: Some(NotificationDeliveryStatus::Dropped),
                limit: Some(200),
                ..Default::default()
            })
            .unwrap()
            .len()
            >= 12
    })
    .await;

    gate.notify_waiters();
    hub.shutdown().await;
}

#[tokio::test]
async fn hub_skips_inbound_startup_when_instance_is_read_only() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
    let driver = Arc::new(FakeDriver::new("fake").with_inbound());
    let mut reg = ChannelRegistry::new();
    reg.register(driver.clone());

    create_channel(
        &store,
        "fake",
        "Interactive",
        CategorySubscription::default_subscription(),
        true,
        json!({ "chat_id": "i" }),
    );
    let hub = make_hub(store, reg, Arc::new(FakePosters::empty()), false, None);
    hub.start_all().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(driver.inbound_spawns.load(Ordering::SeqCst), 0);
    hub.shutdown().await;
}

struct NoopNotifyTransport;

impl NotifyTransport for NoopNotifyTransport {
    fn send(&self, _: &str, _: &str, _: &str, _: &str) -> Result<(), String> {
        Ok(())
    }
}

#[tokio::test]
async fn notify_driver_preserves_jianxcao_notify_protocol_and_redacts_token() {
    let driver = NotifyDriver::new(Arc::new(NoopNotifyTransport));
    let raw =
        json!({ "url": "http://127.0.0.1:9000/system_alerts", "token": "top-secret-notify-tok" });
    let normalized = driver.validate_and_normalize_config(&raw, None).unwrap();
    let edited = driver
        .validate_and_normalize_config(
            &json!({ "url": "http://127.0.0.1:9000/new_app", "token": "" }),
            Some(&normalized),
        )
        .unwrap();
    assert_eq!(edited["token"], "top-secret-notify-tok");
    let redacted = driver.redact_config(&normalized);
    assert_eq!(redacted["has_token"], true);
    assert!(redacted.get("token").is_none());
    assert!(!redacted.to_string().contains("top-secret-notify-tok"));

    let captured = Arc::new(Mutex::new(None::<(String, String, Value)>));
    let cap_clone = captured.clone();
    let app = Router::new().route(
        "/api/v1/notify/{app_id}",
        post(
            move |AxumPath(app_id): AxumPath<String>, headers: HeaderMap, body: Bytes| {
                let cap = cap_clone.clone();
                async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_string();
                    let payload: Value = serde_json::from_slice(&body).unwrap();
                    *cap.lock() = Some((app_id, auth, payload));
                    axum::http::StatusCode::OK
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let real_driver = NotifyDriver::new(Arc::new(http_transport()));
    let account = ChannelAccountRuntime {
        id: NotificationChannelId::new(),
        kind: "notify".into(),
        name: "Notify".into(),
        enabled: true,
        interactive_enabled: false,
        categories: CategorySubscription::default_subscription(),
        config: json!({ "url": format!("http://{addr}/system_alerts"), "token": "wire-secret-99" }),
        state: json!({}),
        status: NotificationChannelStatus::Active,
        revision: 1,
    };
    let send_ctx = SendContext {
        self_listen: None,
        http_work: Arc::new(BlockingBudget::new(2)),
        on_state_update: Arc::new(|_, _| {}),
    };
    let target = OutboundTarget {
        chat_id: "notify".into(),
        thread_id: None,
        platform_user_id: None,
    };
    let rendered = RenderedOutbound {
        event_id: "n1".into(),
        category: NotificationCategory::Other,
        event_kind: "other.system".into(),
        severity: NotificationSeverity::Info,
        title: "Hello".into(),
        body: "World".into(),
        poster: None,
        deep_link: None,
        buttons: Vec::new(),
    };
    assert_eq!(
        real_driver
            .send(&send_ctx, &account, &target, &rendered)
            .await,
        DeliveryOutcome::Delivered
    );
    let (app_id, auth, payload) = captured.lock().clone().expect("wire request received");
    assert_eq!(app_id, "system_alerts");
    assert_eq!(auth, "Bearer wire-secret-99");
    assert_eq!(payload, json!({ "title": "Hello", "content": "World" }));
    server.abort();
}

fn encode_webp_bytes() -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([20, 120, 220, 255]));
    let mut out = Vec::new();
    let encoder = image::codecs::webp::WebPEncoder::new_lossless(&mut out);
    image::ImageEncoder::write_image(encoder, img.as_raw(), 4, 4, image::ExtendedColorType::Rgba8)
        .unwrap();
    out
}

fn encode_png_bytes() -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([200, 80, 40, 255]));
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    out.into_inner()
}

fn assert_ssrf_and_upload_rules(data_dir: &std::path::Path, self_listen: SocketAddr) {
    assert_eq!(
        detect_image_content_type(BUILTIN_BANNER_BYTES),
        Some("image/jpeg")
    );
    assert!(store_uploaded_image(data_dir, b"not an image").is_err());
    assert!(
        store_uploaded_image(data_dir, &vec![0u8; DEFAULT_IMAGE_MAX_UPLOAD_BYTES + 1]).is_err()
    );
    assert!(validate_default_image_url("http://127.0.0.1:8080/a.jpg", Some(self_listen)).is_err());
    assert!(
        validate_default_image_url("http://192.168.1.50:18765/health", Some(self_listen)).is_err()
    );
    assert!(
        validate_default_image_url("http://169.254.169.254/latest/", Some(self_listen)).is_err()
    );
    assert!(
        validate_default_image_url("http://192.168.1.10/banner.jpg", Some(self_listen)).is_err()
    );
    assert!(
        validate_channel_base_url("http://192.168.1.10:8080/notify", Some(self_listen), true)
            .is_ok()
    );
    assert!(
        validate_channel_base_url("http://192.168.1.50:18765/api/v1", Some(self_listen), true)
            .is_err()
    );
    assert!(
        validate_channel_base_url("http://169.254.169.254/hook", Some(self_listen), true).is_err()
    );
}

fn poster_for(
    driver: &FakeDriver,
    channel_id: NotificationChannelId,
    event_id: &str,
) -> Option<api::notifications::driver::PosterImage> {
    driver
        .recorded()
        .into_iter()
        .find(|s| s.channel_id == channel_id && s.msg.event_id == event_id)
        .and_then(|s| s.msg.poster)
}

#[tokio::test]
async fn hub_applies_default_image_transcodes_webp_and_blocks_ssrf_urls() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let data_dir = tmp.path().join("data");
    let store = Arc::new(Store::open(&data_dir).unwrap());
    let self_listen = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)), 18765);
    assert_ssrf_and_upload_rules(&data_dir, self_listen);

    let media_id = MediaId::new();
    let webp_bytes = encode_webp_bytes();
    assert_eq!(detect_image_content_type(&webp_bytes), Some("image/webp"));
    let driver = Arc::new(FakeDriver::new("photo_fake").with_photo());
    let mut reg = ChannelRegistry::new();
    reg.register(driver.clone());
    let ch_with = create_channel(
        &store,
        "photo_fake",
        "With",
        CategorySubscription::default_subscription(),
        false,
        json!({ "chat_id": "d1", "use_default_image": true }),
    );
    let ch_no = create_channel(
        &store,
        "photo_fake",
        "No",
        CategorySubscription::default_subscription(),
        false,
        json!({ "chat_id": "d2", "use_default_image": false }),
    );
    let posters = Arc::new(FakePosters::with_media(media_id, "image/webp", webp_bytes));
    let hub = make_hub(store.clone(), reg, posters, true, Some(self_listen));
    hub.start_all().await;

    hub.publish(msg("img1", NotificationCategory::Other, None, None));
    wait_for(Duration::from_secs(2), || driver.recorded().len() == 2).await;
    assert_eq!(
        poster_for(&driver, ch_with, "img1")
            .unwrap()
            .bytes
            .as_slice(),
        BUILTIN_BANNER_BYTES
    );
    assert!(poster_for(&driver, ch_no, "img1").is_none());

    let transfer = msg(
        "img2",
        NotificationCategory::Transfer,
        None,
        Some(PosterSource::Media(media_id)),
    );
    hub.publish(transfer);
    wait_for(Duration::from_secs(2), || driver.recorded().len() == 4).await;
    let p_webp = poster_for(&driver, ch_with, "img2").unwrap();
    assert_eq!(p_webp.content_type, "image/jpeg");
    assert_eq!(detect_image_content_type(&p_webp.bytes), Some("image/jpeg"));

    let png_bytes = encode_png_bytes();
    store_uploaded_image(&data_dir, &png_bytes).unwrap();
    save_settings(
        &store,
        DefaultNotificationImageMode::Upload,
        None,
        Some(self_listen),
    )
    .unwrap();
    hub.publish(msg("img3", NotificationCategory::Other, None, None));
    wait_for(Duration::from_secs(2), || driver.recorded().len() == 6).await;
    let p_up = poster_for(&driver, ch_with, "img3").unwrap();
    assert_eq!(
        (p_up.content_type.as_str(), p_up.bytes.as_slice()),
        ("image/png", png_bytes.as_slice())
    );

    save_settings(
        &store,
        DefaultNotificationImageMode::None,
        None,
        Some(self_listen),
    )
    .unwrap();
    hub.publish(msg("img4", NotificationCategory::Other, None, None));
    wait_for(Duration::from_secs(2), || driver.recorded().len() == 8).await;
    assert!(poster_for(&driver, ch_with, "img4").is_none());
    assert!(delete_uploaded_image(&data_dir).unwrap());
    hub.shutdown().await;
}

#[tokio::test]
async fn hub_auth_invalid_stops_remaining_targets_and_queued_messages() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
    let u1 = domain::UserId::new();
    store
        .seed_admin_with_credentials(u1, "pass1", "tok1")
        .unwrap();

    let driver = Arc::new(FakeDriver::new("fake").with_inbound());
    let mut reg = ChannelRegistry::new();
    reg.register(driver.clone());
    let ch_id = create_channel(
        &store,
        "fake",
        "MultiTarget",
        CategorySubscription::default_subscription(),
        true,
        json!({ "chat_id": "default" }),
    );
    store
        .upsert_notification_binding(&store::UpsertNotificationBinding {
            channel_id: ch_id,
            user_id: u1,
            platform_user_id: "p1".into(),
            platform_chat_id: "chat-1".into(),
            platform_thread_id: None,
            display_name: None,
            receive_notifications: true,
            allow_interaction: true,
        })
        .unwrap();
    store
        .upsert_notification_binding(&store::UpsertNotificationBinding {
            channel_id: ch_id,
            user_id: u1,
            platform_user_id: "p2".into(),
            platform_chat_id: "chat-2".into(),
            platform_thread_id: None,
            display_name: None,
            receive_notifications: true,
            allow_interaction: true,
        })
        .unwrap();
    driver.push_outcomes(vec![DeliveryOutcome::Permanent {
        reason: "http status: 401".into(),
        auth_invalid: true,
    }]);

    let hub = make_hub(
        store.clone(),
        reg,
        Arc::new(FakePosters::empty()),
        true,
        None,
    );
    hub.start_all().await;
    hub.publish(msg("a1", NotificationCategory::Site, None, None));
    hub.publish(msg("a2", NotificationCategory::Site, None, None));

    wait_for(Duration::from_secs(2), || {
        store
            .get_notification_channel(ch_id)
            .unwrap()
            .unwrap()
            .status
            == NotificationChannelStatus::Stale
    })
    .await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(driver.recorded().len(), 1);
    hub.shutdown().await;
}

#[tokio::test]
async fn hub_fences_stale_callback_after_reload_and_skips_stale_startup() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
    let driver = Arc::new(FakeDriver::new("fake").with_inbound());
    let mut reg = ChannelRegistry::new();
    reg.register(driver.clone());
    let ch_id = create_channel(
        &store,
        "fake",
        "Fence",
        CategorySubscription::default_subscription(),
        true,
        json!({ "chat_id": "f1" }),
    );
    store
        .set_notification_channel_status(ch_id, NotificationChannelStatus::Stale, Some("old"))
        .unwrap();

    let hub = make_hub(
        store.clone(),
        reg,
        Arc::new(FakePosters::empty()),
        true,
        None,
    );
    hub.start_all().await;
    hub.publish(msg("skip1", NotificationCategory::Site, None, None));
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(driver.recorded().len(), 0);
    assert_eq!(driver.inbound_spawns.load(Ordering::SeqCst), 0);

    // Spoofed content_type header must not bypass magic-byte detection.
    assert!(
        api::notifications::default_image::normalize_poster_for_delivery(
            b"not-a-real-jpeg".to_vec(),
            "image/jpeg"
        )
        .is_none()
    );

    // Reloading as Active spawns generation 1; then reloading again spawns generation 2.
    // An old generation's Stale callback must be fenced out and rapid state updates must converge.
    store
        .set_notification_channel_status(ch_id, NotificationChannelStatus::Active, None)
        .unwrap();
    hub.reload_channel(ch_id).await;
    let old_ctx = driver.inbound_contexts.lock()[0].clone();
    hub.reload_channel(ch_id).await;
    let new_ctx = driver.inbound_contexts.lock()[1].clone();

    (old_ctx.on_status_change)(
        ch_id,
        NotificationChannelStatus::Stale,
        Some("stale gen1".into()),
    );
    for seq in 1..=20 {
        (new_ctx.on_state_update)(ch_id, json!({ "seq": seq }));
    }
    wait_for(Duration::from_secs(2), || {
        let rec = store.get_notification_channel(ch_id).unwrap().unwrap();
        let state: Value = serde_json::from_str(&rec.state_json).unwrap();
        state["seq"] == 20
    })
    .await;
    assert_eq!(
        store
            .get_notification_channel(ch_id)
            .unwrap()
            .unwrap()
            .status,
        NotificationChannelStatus::Active
    );
    hub.shutdown().await;
}
