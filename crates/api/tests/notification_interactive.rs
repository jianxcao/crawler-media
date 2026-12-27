//! Integration tests for Task 8: `PairingManager` and deterministic `InteractiveRouter`.

mod fakes {
    //! Shared fakes and helpers for `notification_interactive` integration tests.

    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use api::Store;
    use api::notifications::driver::{BoxFuture, InboundCallback, InboundMessage};
    use api::notifications::interactive::{
        CatalogCandidate, CatalogSearcher, CheckinSummary, CheckinTrigger, InteractiveDeps,
        InteractiveDownloader, JobSummary, JobsLister, SubscribeCreator, TorrentCandidate,
        TorrentSearcher,
    };
    use api::notifications::pairing::PairingManager;
    use domain::{
        Coverage, FetchMode, Filter, FilterId, Media, MediaId, MediaKind, NotificationChannelId,
        SiteId, Subscribe, SubscribeId, Torrent, User, UserId, UserRole,
    };
    use parking_lot::Mutex;

    pub struct FakeCatalog {
        pub calls: AtomicUsize,
        items: Vec<CatalogCandidate>,
    }

    impl FakeCatalog {
        pub fn sample() -> Self {
            Self {
                calls: AtomicUsize::new(0),
                items: vec![
                    CatalogCandidate {
                        media: Media {
                            id: MediaId::new(),
                            kind: MediaKind::Tv,
                            title: "三体".to_string(),
                            year: Some(2023),
                            original_title: Some("Three-Body".to_string()),
                            aliases: Vec::new(),
                            tmdb_id: Some("203483".to_string()),
                            douban_id: None,
                            tvdb_id: None,
                            bangumi_id: None,
                            anilist_id: None,
                        },
                        overview: Some("地球往事".to_string()),
                        poster_url: None,
                    },
                    CatalogCandidate {
                        media: Media {
                            id: MediaId::new(),
                            kind: MediaKind::Tv,
                            title: "三体（美国版）".to_string(),
                            year: Some(2024),
                            original_title: Some("3 Body Problem".to_string()),
                            aliases: Vec::new(),
                            tmdb_id: Some("108545".to_string()),
                            douban_id: None,
                            tvdb_id: None,
                            bangumi_id: None,
                            anilist_id: None,
                        },
                        overview: Some("Netflix adaptation".to_string()),
                        poster_url: None,
                    },
                ],
            }
        }
    }

    impl CatalogSearcher for FakeCatalog {
        fn search<'a>(
            &'a self,
            _query: &'a str,
            limit: usize,
        ) -> BoxFuture<'a, Result<Vec<CatalogCandidate>, String>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let out = self.items.iter().take(limit).cloned().collect();
            Box::pin(async move { Ok(out) })
        }
    }

    pub struct FakeTorrents {
        pub calls: AtomicUsize,
        items: Vec<TorrentCandidate>,
    }

    impl FakeTorrents {
        pub fn sample() -> Self {
            let site_id = SiteId::new();
            Self {
                calls: AtomicUsize::new(0),
                items: vec![
                    TorrentCandidate {
                        site_name: "MTeam".to_string(),
                        torrent: Torrent {
                            site_id,
                            id: Some("t1".to_string()),
                            title: "Three.Body.S01.2160p.WEB-DL.H265-GRP".to_string(),
                            enclosure: "https://example.test/t1.torrent".to_string(),
                            size_bytes: Some(12 * 1024 * 1024 * 1024),
                            seeders: Some(120),
                            leechers: Some(10),
                            snatched: Some(500),
                            upload_time: None,
                            poster_url: None,
                            free: true,
                            free_2x: false,
                            free_until: None,
                            hr: Some(false),
                            imdb_id: None,
                            detail_url: None,
                            category: None,
                        },
                    },
                    TorrentCandidate {
                        site_name: "CHDBits".to_string(),
                        torrent: Torrent {
                            site_id,
                            id: Some("t2".to_string()),
                            title: "Three.Body.S01.1080p.WEB-DL.H264-GRP".to_string(),
                            enclosure: "https://example.test/t2.torrent".to_string(),
                            size_bytes: Some(4 * 1024 * 1024 * 1024),
                            seeders: Some(45),
                            leechers: Some(4),
                            snatched: Some(200),
                            upload_time: None,
                            poster_url: None,
                            free: false,
                            free_2x: false,
                            free_until: None,
                            hr: Some(false),
                            imdb_id: None,
                            detail_url: None,
                            category: None,
                        },
                    },
                ],
            }
        }
    }

    impl TorrentSearcher for FakeTorrents {
        fn search<'a>(
            &'a self,
            _query: &'a str,
            limit: usize,
        ) -> BoxFuture<'a, Result<Vec<TorrentCandidate>, String>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let out = self.items.iter().take(limit).cloned().collect();
            Box::pin(async move { Ok(out) })
        }
    }

    pub struct StoreSubscribeCreator {
        store: Arc<Store>,
        filter_id: FilterId,
        pub created: Mutex<Vec<SubscribeId>>,
    }

    impl SubscribeCreator for StoreSubscribeCreator {
        fn create_subscribe<'a>(
            &'a self,
            user_id: UserId,
            media: Media,
            coverage: Coverage,
        ) -> BoxFuture<'a, Result<Subscribe, String>> {
            let store = self.store.clone();
            let sub = Subscribe {
                id: SubscribeId::new(),
                user_id,
                media_id: media.id,
                coverage,
                fetch_mode: FetchMode::Search,
                filter_id: self.filter_id,
                wash_cut: false,
                keep_old_versions: false,
                wash_cut_filter_id: None,
                full_season_pack: false,
                downloader_id: None,
                library_id: None,
                tracking_state: "active".to_string(),
                follow_future: false,
                search_interval_secs: 3600,
            };
            let res = store
                .insert_media(&media)
                .and_then(|()| store.insert_subscribe(&sub))
                .map(|()| sub.clone())
                .map_err(|e| e.to_string());
            if let Ok(ref s) = res {
                self.created.lock().push(s.id);
            }
            Box::pin(async move { res })
        }
    }

    pub struct FakeDownloader {
        pub submitted: Mutex<Vec<Torrent>>,
    }

    impl InteractiveDownloader for FakeDownloader {
        fn submit_download<'a>(
            &'a self,
            _user_id: UserId,
            torrent: Torrent,
        ) -> BoxFuture<'a, Result<String, String>> {
            let title = torrent.title.clone();
            self.submitted.lock().push(torrent);
            Box::pin(async move { Ok(format!("已提交：{title}")) })
        }
    }

    pub struct FakeCheckin {
        pub calls: AtomicUsize,
    }

    impl CheckinTrigger for FakeCheckin {
        fn trigger_checkin<'a>(
            &'a self,
            _user_id: UserId,
        ) -> BoxFuture<'a, Result<CheckinSummary, String>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Box::pin(async {
                Ok(CheckinSummary {
                    total_sites: 2,
                    succeeded: 2,
                    failed: 0,
                    detail: "全部站点签到成功".to_string(),
                })
            })
        }
    }

    pub struct FakeJobs {
        pub calls: AtomicUsize,
        items: Vec<JobSummary>,
    }

    impl JobsLister for FakeJobs {
        fn list_recent<'a>(
            &'a self,
            limit: usize,
        ) -> BoxFuture<'a, Result<Vec<JobSummary>, String>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let out = self.items.iter().take(limit).cloned().collect();
            Box::pin(async move { Ok(out) })
        }
    }

    pub struct TestDeps {
        pub deps: InteractiveDeps,
        pub catalog: Arc<FakeCatalog>,
        pub subs: Arc<StoreSubscribeCreator>,
        pub downloader: Arc<FakeDownloader>,
        pub checkin: Arc<FakeCheckin>,
        pub jobs: Arc<FakeJobs>,
    }

    pub fn setup_store_and_users() -> (tempfile::TempDir, Arc<Store>, UserId, UserId, FilterId) {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
        let admin = User {
            id: UserId::new(),
            login: "admin".to_string(),
            enabled: true,
            role: UserRole::Admin,
        };
        let member = User {
            id: UserId::new(),
            login: "member".to_string(),
            enabled: true,
            role: UserRole::Member,
        };
        store.insert_user(&admin).unwrap();
        store.insert_user(&member).unwrap();
        let filter = Filter::new(FilterId::new(), "默认", Vec::new());
        store.save_filter(&filter).unwrap();
        (tmp, store, admin.id, member.id, filter.id)
    }

    pub fn seed_tv_subscribe(
        store: &Store,
        user_id: UserId,
        filter_id: FilterId,
        title: &str,
        tmdb_id: &str,
        season: u32,
        episode_to: u32,
    ) {
        let media = Media {
            id: MediaId::new(),
            kind: MediaKind::Tv,
            title: title.to_string(),
            year: Some(2024),
            original_title: None,
            aliases: Vec::new(),
            tmdb_id: Some(tmdb_id.to_string()),
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        };
        store.insert_media(&media).unwrap();
        store
            .insert_subscribe(&Subscribe {
                id: SubscribeId::new(),
                user_id,
                media_id: media.id,
                coverage: Coverage::Tv {
                    season,
                    episode_from: 1,
                    episode_to: Some(episode_to),
                },
                fetch_mode: FetchMode::Search,
                filter_id,
                wash_cut: false,
                keep_old_versions: false,
                wash_cut_filter_id: None,
                full_season_pack: false,
                downloader_id: None,
                library_id: None,
                tracking_state: "active".to_string(),
                follow_future: false,
                search_interval_secs: 3600,
            })
            .unwrap();
    }

    pub fn inbound(
        channel_id: NotificationChannelId,
        msg_id: &str,
        platform_user_id: &str,
        text: &str,
    ) -> InboundMessage {
        InboundMessage {
            channel_id,
            message_id: msg_id.to_string(),
            platform_user_id: platform_user_id.to_string(),
            chat_id: format!("chat-{platform_user_id}"),
            thread_id: Some("thread-1".to_string()),
            display_name: Some("Tester".to_string()),
            text: Some(text.to_string()),
            callback: None,
            received_at_ms: 1_700_000_000_000,
        }
    }

    pub fn callback_msg(
        channel_id: NotificationChannelId,
        cb_id: &str,
        platform_user_id: &str,
        data: &str,
    ) -> InboundMessage {
        InboundMessage {
            channel_id,
            message_id: format!("msg-{cb_id}"),
            platform_user_id: platform_user_id.to_string(),
            chat_id: format!("chat-{platform_user_id}"),
            thread_id: None,
            display_name: Some("Tester".to_string()),
            text: None,
            callback: Some(InboundCallback {
                callback_id: cb_id.to_string(),
                data: data.to_string(),
            }),
            received_at_ms: 1_700_000_000_000,
        }
    }

    pub fn make_deps(
        store: Arc<Store>,
        pairing: Arc<PairingManager>,
        filter_id: FilterId,
    ) -> TestDeps {
        let catalog = Arc::new(FakeCatalog::sample());
        let torrents = Arc::new(FakeTorrents::sample());
        let subs = Arc::new(StoreSubscribeCreator {
            store: store.clone(),
            filter_id,
            created: Mutex::new(Vec::new()),
        });
        let downloader = Arc::new(FakeDownloader {
            submitted: Mutex::new(Vec::new()),
        });
        let checkin = Arc::new(FakeCheckin {
            calls: AtomicUsize::new(0),
        });
        let jobs = Arc::new(FakeJobs {
            calls: AtomicUsize::new(0),
            items: vec![
                JobSummary {
                    kind: "rss".to_string(),
                    status: "succeeded".to_string(),
                    summary: "RSS 同步完成".to_string(),
                },
                JobSummary {
                    kind: "transfer".to_string(),
                    status: "running".to_string(),
                    summary: "整理入库中 token=super_secret_job_tok".to_string(),
                },
            ],
        });
        let deps = InteractiveDeps {
            store: api::notifications::StoreHandle::Strong(store),
            pairing,
            instance_writable: None,
            write_gate: None,
            jobs_lister: jobs.clone(),
            catalog_search: catalog.clone(),
            torrent_search: torrents,
            subscribe_creator: subs.clone(),
            download_submitter: downloader.clone(),
            checkin_trigger: checkin.clone(),
        };
        TestDeps {
            deps,
            catalog,
            subs,
            downloader,
            checkin,
            jobs,
        }
    }
}
#[path = "notification_hub/support.rs"]
mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use api::notifications::driver::{ChannelRegistry, OutboundButton};
use api::notifications::interactive::InteractiveRouter;
use api::notifications::pairing::{PAIRING_CODE_TTL_MS, PairingManager, PairingOutcome};
use domain::{CategorySubscription, Coverage, NotificationChannelStatus};
use fakes::{callback_msg, inbound, make_deps, seed_tv_subscribe, setup_store_and_users};
use serde_json::json;
use store::UpsertNotificationBinding;
use support::{FakeDriver, FakePosters, create_channel, make_hub, wait_for};

#[test]
fn pairing_code_binds_admin_and_invalidates_after_five_wrong_attempts() {
    let (_tmp, store, admin_id, _member_id, _filter_id) = setup_store_and_users();
    let ch = create_channel(
        &store,
        "telegram",
        "TG",
        CategorySubscription::default_subscription(),
        false,
        json!({}),
    );
    let clock_ms = Arc::new(AtomicU64::new(1_700_000_000_000));
    let clock_c = clock_ms.clone();
    let pairing =
        PairingManager::with_clock(Arc::new(move || clock_c.load(Ordering::Relaxed) as i64));

    let issued = pairing.issue_code(ch, admin_id);
    assert_eq!(issued.code.len(), 6);
    assert!(issued.code.bytes().all(|b| b.is_ascii_digit()));
    assert_eq!(issued.max_attempts, 5);
    assert_eq!(pairing.active_code_for(ch).unwrap().code, issued.code);

    // Normal search text must NOT burn pairing attempts.
    assert_eq!(
        pairing.try_consume(&store, &inbound(ch, "n1", "tg-1", "三体")),
        PairingOutcome::NotPairing
    );
    assert!(pairing.active_code_for(ch).is_some());

    let wrong = if issued.code == "000000" {
        "111111"
    } else {
        "000000"
    };
    for rem in [4, 3, 2, 1] {
        assert_eq!(
            pairing.try_consume(&store, &inbound(ch, "w", "tg-1", wrong)),
            PairingOutcome::InvalidCode {
                remaining_attempts: rem
            }
        );
    }
    assert_eq!(
        pairing.try_consume(
            &store,
            &inbound(ch, "w5", "tg-1", &format!("/pair {wrong}"))
        ),
        PairingOutcome::Exhausted
    );
    assert!(pairing.active_code_for(ch).is_none());
    assert!(!matches!(
        pairing.try_consume(&store, &inbound(ch, "late", "tg-1", &issued.code)),
        PairingOutcome::Paired { .. }
    ));

    // Expired code fails.
    let exp = pairing.issue_code(ch, admin_id);
    clock_ms.fetch_add(PAIRING_CODE_TTL_MS as u64 + 1, Ordering::Relaxed);
    assert!(pairing.active_code_for(ch).is_none());
    assert_eq!(
        pairing.try_consume(&store, &inbound(ch, "e1", "tg-1", &exp.code)),
        PairingOutcome::NotPairing
    );
    let exp_cmd = pairing.issue_code(ch, admin_id);
    clock_ms.fetch_add(PAIRING_CODE_TTL_MS as u64 + 1, Ordering::Relaxed);
    assert_eq!(
        pairing.try_consume(
            &store,
            &inbound(ch, "e2", "tg-1", &format!("/pair {}", exp_cmd.code))
        ),
        PairingOutcome::Expired
    );

    // Valid code binds admin and cannot be replayed.
    let fresh = pairing.issue_code(ch, admin_id);
    let paired = pairing.try_consume(
        &store,
        &inbound(ch, "ok", "tg-admin", &format!("/pair {}", fresh.code)),
    );
    let PairingOutcome::Paired {
        user_id,
        binding_id,
    } = paired
    else {
        panic!("expected Paired, got {paired:?}");
    };
    assert_eq!(user_id, admin_id);
    let stored = store
        .find_notification_binding_by_platform(ch, "tg-admin")
        .unwrap()
        .expect("binding stored");
    assert_eq!(stored.id, binding_id);
    assert!(stored.allow_interaction);
    assert!(pairing.active_code_for(ch).is_none());

    let replay = pairing.try_consume(
        &store,
        &inbound(ch, "replay", "tg-other", &format!("/pair {}", fresh.code)),
    );
    assert!(!matches!(replay, PairingOutcome::Paired { .. }));
    assert!(
        store
            .find_notification_binding_by_platform(ch, "tg-other")
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn unbound_disabled_or_non_admin_users_are_rejected_live_without_data_leak() {
    let (_tmp, store, admin_id, member_id, filter_id) = setup_store_and_users();
    let ch = create_channel(
        &store,
        "telegram",
        "TG",
        CategorySubscription::default_subscription(),
        false,
        json!({}),
    );
    let secret = "机密剧集XYZ";
    seed_tv_subscribe(&store, admin_id, filter_id, secret, "999001", 1, 10);

    for (uid, pid, allow) in [
        (member_id, "tg-member", true),
        (admin_id, "tg-admin-ni", false),
        (admin_id, "tg-admin", true),
    ] {
        store
            .upsert_notification_binding(&UpsertNotificationBinding {
                channel_id: ch,
                user_id: uid,
                platform_user_id: pid.to_string(),
                platform_chat_id: format!("chat-{pid}"),
                platform_thread_id: None,
                display_name: Some(pid.to_string()),
                receive_notifications: true,
                allow_interaction: allow,
            })
            .unwrap();
    }

    let td = make_deps(store.clone(), Arc::new(PairingManager::new()), filter_id);
    let router = InteractiveRouter::new(td.deps);

    for (id, pid, text) in [
        ("u-1", "tg-unknown", "/subs"),
        ("u-2", "tg-unknown", secret),
        ("m-1", "tg-member", "/subs"),
        ("ni-1", "tg-admin-ni", "/subs"),
    ] {
        let reply = router
            .handle_inbound(inbound(ch, id, pid, text))
            .await
            .expect("rejection reply");
        assert!(!reply.text.contains(secret));
    }

    let ok_reply = router
        .handle_inbound(inbound(ch, "a-ok", "tg-admin", "/subs"))
        .await
        .expect("subs reply");
    assert!(ok_reply.text.contains(secret));

    // Flip admin enabled = false (simulates 202 async deletion in progress).
    let mut disabled_admin = store.get_user(admin_id).unwrap().unwrap();
    disabled_admin.enabled = false;
    store.save_user(&disabled_admin).unwrap();

    let disabled_subs = router
        .handle_inbound(inbound(ch, "a-d1", "tg-admin", "/subs"))
        .await
        .expect("rejection reply");
    assert!(!disabled_subs.text.contains(secret));
    let disabled_search = router
        .handle_inbound(inbound(ch, "a-d2", "tg-admin", "三体"))
        .await
        .expect("rejection reply");
    assert!(!disabled_search.text.contains("三体"));
    assert_eq!(td.catalog.calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn interactive_search_creates_subscribe_and_submits_torrent_download() {
    let (_tmp, store, admin_id, _member_id, filter_id) = setup_store_and_users();
    let ch = create_channel(
        &store,
        "telegram",
        "TG",
        CategorySubscription::default_subscription(),
        false,
        json!({}),
    );
    store
        .upsert_notification_binding(&UpsertNotificationBinding {
            channel_id: ch,
            user_id: admin_id,
            platform_user_id: "tg-admin".to_string(),
            platform_chat_id: "chat-tg-admin".to_string(),
            platform_thread_id: None,
            display_name: Some("Admin".to_string()),
            receive_notifications: true,
            allow_interaction: true,
        })
        .unwrap();

    let td = make_deps(store.clone(), Arc::new(PairingManager::new()), filter_id);
    let router = InteractiveRouter::new(td.deps);

    let search = router
        .handle_inbound(inbound(ch, "s1", "tg-admin", "三体"))
        .await
        .unwrap();
    assert!(search.text.contains("1.") && search.text.contains("三体"));
    let btns: Vec<&OutboundButton> = search.buttons.iter().flatten().collect();
    let sel1_cb = btns
        .iter()
        .find(|b| b.label.starts_with("1."))
        .expect("missing button 1")
        .callback_data
        .clone();
    let sel2_cb = btns
        .iter()
        .find(|b| b.label.starts_with("2."))
        .expect("missing button 2")
        .callback_data
        .clone();
    assert!(sel1_cb.starts_with("sel:") && sel1_cb.ends_with(":1") && sel1_cb.len() <= 64);

    let sel = router
        .handle_inbound(inbound(ch, "s2", "tg-admin", "1"))
        .await
        .unwrap();
    let sel_btns: Vec<&OutboundButton> = sel.buttons.iter().flatten().collect();
    assert!(
        sel_btns
            .iter()
            .any(|b| b.callback_data.starts_with("act:") && b.callback_data.ends_with(":sub"))
    );
    assert!(
        sel_btns
            .iter()
            .any(|b| b.callback_data.starts_with("act:") && b.callback_data.ends_with(":dl"))
    );

    let sub = router
        .handle_inbound(inbound(ch, "s3", "tg-admin", "s"))
        .await
        .unwrap();
    assert!(sub.text.contains("三体"));
    assert_eq!(store.list_all_subscribes().unwrap().len(), 1);
    assert_eq!(td.subs.created.lock().len(), 1);

    let dl_list = router
        .handle_inbound(inbound(ch, "s4", "tg-admin", "d"))
        .await
        .unwrap();
    assert!(dl_list.text.contains("MTeam") && dl_list.text.contains("Free"));
    let dl_btns: Vec<&OutboundButton> = dl_list.buttons.iter().flatten().collect();
    assert!(
        dl_btns
            .iter()
            .any(|b| b.callback_data.starts_with("dl:") && b.callback_data.ends_with(":1"))
    );

    let dl_done = router
        .handle_inbound(inbound(ch, "s5", "tg-admin", "d1"))
        .await
        .unwrap();
    assert!(dl_done.text.contains("Three.Body.S01.2160p"));
    assert_eq!(td.downloader.submitted.lock().len(), 1);

    // Callback button flow using fresh stage-scoped tokens: sel:2 -> s 2 -> act:dl -> dl:2
    let mut sel2_msg = callback_msg(ch, "10", "tg-admin", &sel2_cb);
    sel2_msg.thread_id = Some("thread-1".to_string());
    let cb_sel = router.handle_inbound(sel2_msg).await.unwrap();
    assert!(cb_sel.text.contains("三体（美国版）"));
    let cb_act_dl = cb_sel
        .buttons
        .iter()
        .flatten()
        .find(|b| b.callback_data.ends_with(":dl"))
        .expect("missing act:dl button")
        .callback_data
        .clone();
    let cb_s2 = router
        .handle_inbound(inbound(ch, "s6", "tg-admin", "s 2"))
        .await
        .unwrap();
    assert!(cb_s2.text.contains("2"));
    assert!(
        store
            .list_all_subscribes()
            .unwrap()
            .iter()
            .any(|s| matches!(s.coverage, Coverage::Tv { season: 2, .. }))
    );
    let mut act_dl_msg = callback_msg(ch, "11", "tg-admin", &cb_act_dl);
    act_dl_msg.thread_id = Some("thread-1".to_string());
    let cb_torrents = router.handle_inbound(act_dl_msg).await.unwrap();
    assert!(cb_torrents.text.contains("CHDBits"));
    let cb_dl2 = cb_torrents
        .buttons
        .iter()
        .flatten()
        .find(|b| b.callback_data.ends_with(":2"))
        .expect("missing dl:2 button")
        .callback_data
        .clone();
    let mut dl2_msg = callback_msg(ch, "12", "tg-admin", &cb_dl2);
    dl2_msg.thread_id = Some("thread-1".to_string());
    let cb_dl = router.handle_inbound(dl2_msg).await.unwrap();
    assert!(cb_dl.text.contains("1080p"));
    assert_eq!(td.downloader.submitted.lock().len(), 2);
}

#[tokio::test]
async fn interactive_commands_list_subs_jobs_and_trigger_checkin_with_dedupe() {
    let (_tmp, store, admin_id, _member_id, filter_id) = setup_store_and_users();
    let driver = Arc::new(FakeDriver::new("fake").with_inbound());
    let mut reg = ChannelRegistry::new();
    reg.register(driver.clone());
    let ch = create_channel(
        &store,
        "fake",
        "Interactive Fake",
        CategorySubscription::default_subscription(),
        false,
        json!({ "interactive": true }),
    );
    store
        .update_notification_channel(
            ch,
            &store::UpdateNotificationChannel {
                interactive_enabled: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
    seed_tv_subscribe(&store, admin_id, filter_id, "庆余年", "888123", 2, 36);

    let hub = make_hub(
        store.clone(),
        reg,
        Arc::new(FakePosters::empty()),
        true,
        None,
    );
    let pairing = hub.pairing().clone();
    let issued = pairing.issue_code(ch, admin_id);
    let td = make_deps(store.clone(), pairing, filter_id);
    let router = Arc::new(InteractiveRouter::new(td.deps));
    hub.set_interactive_router(router.clone());
    hub.start_all().await;
    wait_for(Duration::from_secs(2), || {
        !driver.inbound_contexts.lock().is_empty()
    })
    .await;

    // Pair via NotificationHub inbound callback using bare 6-digit code.
    let on_inbound = driver.inbound_contexts.lock()[0].on_inbound.clone();
    on_inbound(inbound(ch, "pair-1", "tg-admin", &issued.code)).await;
    wait_for(Duration::from_secs(2), || !driver.recorded().is_empty()).await;
    assert!(
        store
            .find_notification_binding_by_platform(ch, "tg-admin")
            .unwrap()
            .is_some()
    );

    let help = router
        .handle_inbound(inbound(ch, "c-help", "tg-admin", "/help"))
        .await
        .unwrap();
    assert!(
        help.text.contains("/subs")
            && help.text.contains("/jobs")
            && help.text.contains("/checkin")
    );

    let subs_reply = router
        .handle_inbound(inbound(ch, "c-subs", "tg-admin", "订阅"))
        .await
        .unwrap();
    assert!(subs_reply.text.contains("庆余年") && subs_reply.text.contains("S02"));

    let jobs_reply = router
        .handle_inbound(inbound(ch, "c-jobs", "tg-admin", "/jobs"))
        .await
        .unwrap();
    assert!(jobs_reply.text.contains("RSS 同步完成"));
    assert!(!jobs_reply.text.contains("super_secret_job_tok"));
    assert_eq!(td.jobs.calls.load(Ordering::Relaxed), 1);

    // Empty callback IDs must not collapse to a shared "cb:" dedupe key.
    let cb_empty_1 = router
        .handle_inbound(callback_msg(ch, "", "tg-admin", "unknown:1"))
        .await;
    let cb_empty_2 = router
        .handle_inbound(callback_msg(ch, "", "tg-admin", "unknown:2"))
        .await;
    assert!(cb_empty_1.is_some() && cb_empty_2.is_some());

    let ci_first = router
        .handle_inbound(inbound(ch, "c-ci", "tg-admin", "/checkin"))
        .await
        .unwrap();
    assert!(ci_first.text.contains("2/2"));
    assert!(
        router
            .handle_inbound(inbound(ch, "c-ci", "tg-admin", "/checkin"))
            .await
            .is_none()
    );
    assert_eq!(td.checkin.calls.load(Ordering::Relaxed), 1);

    // Stale channel must NOT emit outbound reply on inbound.
    store
        .set_notification_channel_status(ch, NotificationChannelStatus::Stale, Some("expired"))
        .unwrap();
    hub.reload_channel(ch).await;
    let before = driver.recorded().len();
    on_inbound(inbound(ch, "c-stale", "tg-admin", "/help")).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(driver.recorded().len(), before);

    hub.shutdown().await;
}

fn review_chat() -> (
    tempfile::TempDir,
    Arc<api::Store>,
    domain::NotificationChannelId,
    fakes::TestDeps,
) {
    let (_tmp, store, admin_id, _member_id, filter_id) = setup_store_and_users();
    let ch = create_channel(
        &store,
        "telegram",
        "TG",
        CategorySubscription::default_subscription(),
        false,
        json!({}),
    );
    store
        .upsert_notification_binding(&UpsertNotificationBinding {
            channel_id: ch,
            user_id: admin_id,
            platform_user_id: "tg-admin".to_string(),
            platform_chat_id: "chat-tg-admin".to_string(),
            platform_thread_id: None,
            display_name: Some("Admin".to_string()),
            receive_notifications: true,
            allow_interaction: true,
        })
        .unwrap();

    let td = make_deps(store.clone(), Arc::new(PairingManager::new()), filter_id);
    (_tmp, store, ch, td)
}

#[tokio::test]
async fn review_efae_old_subscription_button() {
    let (_tmp, store, ch, td) = review_chat();
    let router = InteractiveRouter::new(td.deps);
    router
        .handle_inbound(inbound(ch, "s1", "tg-admin", "三体"))
        .await
        .unwrap();
    let one = router
        .handle_inbound(inbound(ch, "s2", "tg-admin", "1"))
        .await
        .unwrap();
    let old = one
        .buttons
        .iter()
        .flatten()
        .find(|b| b.label == "添加订阅")
        .unwrap();
    let two = router
        .handle_inbound(inbound(ch, "s3", "tg-admin", "2"))
        .await
        .unwrap();
    assert!(two.text.contains("美国版"));
    let mut msg = callback_msg(ch, "10", "tg-admin", &old.callback_data);
    msg.thread_id = Some("thread-1".into());
    let reply = router.handle_inbound(msg).await.unwrap();
    assert!(
        store.list_all_subscribes().unwrap().is_empty(),
        "{}",
        reply.text
    );
    assert!(reply.text.contains("过期"));
}

#[tokio::test]
async fn review_efae_same_message_id_in_two_chats() {
    let (_tmp, _store, ch, td) = review_chat();
    let router = InteractiveRouter::new(td.deps);
    let a = inbound(ch, "41", "tg-admin", "/help");
    let mut b = a.clone();
    b.chat_id = "other-chat".into();
    let mut control = b.clone();
    control.message_id = "40".into();
    let expected = router.handle_inbound(control).await.unwrap();
    assert!(!expected.text.contains("未授权"));
    assert!(router.handle_inbound(a.clone()).await.is_some());
    assert_eq!(
        router
            .handle_inbound(b)
            .await
            .expect("second chat was suppressed"),
        expected
    );
    assert!(router.handle_inbound(a).await.is_none());
}

#[tokio::test]
async fn review_efae_text_selection_is_thread_local() {
    let (_tmp, _store, ch, td) = review_chat();
    let router = InteractiveRouter::new(td.deps);
    let results = router
        .handle_inbound(inbound(ch, "a1", "tg-admin", "三体"))
        .await
        .unwrap();
    assert!(results.text.contains("三体"));
    let mut other = inbound(ch, "a2", "tg-admin", "2");
    other.thread_id = Some("thread-2".into());
    let response = router.handle_inbound(other).await.unwrap();
    let original = router
        .handle_inbound(inbound(ch, "a3", "tg-admin", "2"))
        .await
        .unwrap();
    assert!(original.text.contains("美国版"));
    assert!(!response.text.contains("美国版"), "{}", response.text);
}

#[tokio::test]
async fn review_efae_old_download_button() {
    use api::notifications::driver::BoxFuture;
    use api::notifications::interactive::{TorrentCandidate, TorrentSearcher};
    struct DifferentOrder(fakes::FakeTorrents);
    impl TorrentSearcher for DifferentOrder {
        fn search<'a>(
            &'a self,
            query: &'a str,
            limit: usize,
        ) -> BoxFuture<'a, Result<Vec<TorrentCandidate>, String>> {
            Box::pin(async move {
                let mut rows = self.0.search(query, limit).await?;
                if query.contains("美国版") {
                    rows.reverse();
                }
                Ok(rows)
            })
        }
    }
    let (_tmp, _store, ch, mut td) = review_chat();
    td.deps.torrent_search = Arc::new(DifferentOrder(fakes::FakeTorrents::sample()));
    let router = InteractiveRouter::new(td.deps);
    for (id, text) in [("d1", "三体"), ("d2", "1")] {
        router
            .handle_inbound(inbound(ch, id, "tg-admin", text))
            .await
            .unwrap();
    }
    let first = router
        .handle_inbound(inbound(ch, "d3", "tg-admin", "d"))
        .await
        .unwrap();
    let old = first.buttons[0][0].callback_data.clone();
    assert!(first.buttons[0][0].label.contains("MTeam"));
    router
        .handle_inbound(inbound(ch, "d4", "tg-admin", "2"))
        .await
        .unwrap();
    let second = router
        .handle_inbound(inbound(ch, "d5", "tg-admin", "d"))
        .await
        .unwrap();
    assert!(second.buttons[0][0].label.contains("CHDBits"));
    let mut msg = callback_msg(ch, "d6", "tg-admin", &old);
    msg.thread_id = Some("thread-1".into());
    let reply = router.handle_inbound(msg).await.unwrap();
    assert!(td.downloader.submitted.lock().is_empty(), "{}", reply.text);
    assert!(reply.text.contains("过期"));
}

#[tokio::test]
async fn review_efae_empty_search_clears_tokens_and_invalid_callback_rejected() {
    use api::notifications::driver::BoxFuture;
    use api::notifications::interactive::{CatalogCandidate, CatalogSearcher};
    struct EmptyCatalog;
    impl CatalogSearcher for EmptyCatalog {
        fn search<'a>(
            &'a self,
            _query: &'a str,
            _limit: usize,
        ) -> BoxFuture<'a, Result<Vec<CatalogCandidate>, String>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }
    let (_tmp, store, ch, mut td) = review_chat();
    let first_router = InteractiveRouter::new(td.deps.clone());
    let search = first_router
        .handle_inbound(inbound(ch, "e1", "tg-admin", "三体"))
        .await
        .unwrap();
    let old_sel = search.buttons[0][0].callback_data.clone();
    assert!((1..=64).contains(&old_sel.len()));
    let mut legacy = callback_msg(ch, "e2", "tg-admin", "sel:1");
    legacy.thread_id = Some("thread-1".into());
    assert!(
        first_router
            .handle_inbound(legacy)
            .await
            .unwrap()
            .text
            .contains("过期")
    );
    let mut out_of_range = callback_msg(
        ch,
        "e3",
        "tg-admin",
        &format!("{}:9", old_sel.rsplit_once(':').unwrap().0),
    );
    out_of_range.thread_id = Some("thread-1".into());
    assert!(
        first_router
            .handle_inbound(out_of_range)
            .await
            .unwrap()
            .text
            .contains("超出范围")
    );
    let _ = first_router
        .handle_inbound(inbound(ch, "e4", "tg-admin", "1"))
        .await
        .unwrap();

    // Empty search via a second router sharing the same store semantics: verify empty reply
    td.deps.catalog_search = Arc::new(EmptyCatalog);
    let empty_router = InteractiveRouter::new(td.deps);
    let empty_reply = empty_router
        .handle_inbound(inbound(ch, "e5", "tg-admin", "不存在的片名"))
        .await
        .unwrap();
    assert!(empty_reply.text.contains("未找到"));
    let mut stale = callback_msg(ch, "e6", "tg-admin", &old_sel);
    stale.thread_id = Some("thread-1".into());
    assert!(
        empty_router
            .handle_inbound(stale)
            .await
            .unwrap()
            .text
            .contains("过期")
    );
    assert!(store.list_all_subscribes().unwrap().is_empty());
}

#[tokio::test]
async fn review_efae_callback_and_message_dedupe_are_typed() {
    let (_tmp, _store, ch, td) = review_chat();
    let router = InteractiveRouter::new(td.deps);
    let text_msg = inbound(ch, "77", "tg-admin", "/help");
    let mut cb_msg = callback_msg(ch, "77", "tg-admin", "sel:invalid");
    cb_msg.thread_id = Some("thread-1".into());
    assert!(router.handle_inbound(text_msg.clone()).await.is_some());
    assert!(
        router.handle_inbound(cb_msg.clone()).await.is_some(),
        "callback with same raw id as text message must not be suppressed"
    );
    assert!(router.handle_inbound(text_msg).await.is_none());
    assert!(router.handle_inbound(cb_msg).await.is_none());
}
