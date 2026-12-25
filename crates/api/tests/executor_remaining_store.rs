//! Library roster and every Collection route keep synchronous work off Tokio.
mod writer_hold {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/support/writer_hold.rs"
    ));
}

use std::sync::Arc;
use std::time::{Duration, Instant};

use api::{ApiState, Store, router};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use domain::{Media, MediaId, MediaKind, UserRole};
use downloader::MemoryDownloader;
use indexer::{FetchRequest, Fetcher, IndexerError, RegistrySnapshot};
use serde_json::{Value, json};
use tower::ServiceExt;

mod budgets {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Condvar, Mutex};

    #[derive(Default)]
    struct Gate {
        open: Mutex<bool>,
        changed: Condvar,
    }

    impl Gate {
        fn wait(&self) {
            let (open, _) = self
                .changed
                .wait_timeout_while(self.open.lock().unwrap(), Duration::from_secs(5), |open| {
                    !*open
                })
                .unwrap();
            assert!(*open, "observation gate was never released");
        }
        fn release(&self) {
            *self.open.lock().unwrap() = true;
            self.changed.notify_all();
        }
    }

    struct ReleaseOnDrop(Arc<Gate>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    struct ControlledFiles {
        entered: tokio::sync::mpsc::UnboundedSender<()>,
        gate: Arc<Gate>,
        panic_first: AtomicBool,
    }

    impl api::file_stat_read::FileStatRead for ControlledFiles {
        fn read_nfo(&self, _: &std::path::Path) -> Option<library::NfoMeta> {
            None
        }
        fn metadata(&self, path: &std::path::Path) -> std::io::Result<std::fs::Metadata> {
            std::fs::metadata(path)
        }
        fn is_file(&self, path: &std::path::Path) -> bool {
            let _ = self.entered.send(());
            assert!(
                !self.panic_first.swap(false, Ordering::SeqCst),
                "fixture observation panic"
            );
            self.gate.wait();
            path.is_file()
        }
    }

    async fn wait_for_permit(budget: &api::blocking_budget::BlockingBudget) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while budget.available_permits() != 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[test]
    fn cancelled_collection_observation_keeps_budget_until_worker_exits() {
        let mut f = Fixture::new();
        let budget = Arc::new(api::blocking_budget::BlockingBudget::new(1));
        let gate = Arc::new(Gate::default());
        let _release = ReleaseOnDrop(gate.clone());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        f.state = f
            .state
            .with_http_work(budget.clone())
            .with_file_stat_read(Arc::new(ControlledFiles {
                entered: tx,
                gate: gate.clone(),
                panic_first: AtomicBool::new(false),
            }));
        runtime().block_on(async {
            let task = tokio::spawn(router(f.state.clone()).oneshot(request(
                "GET",
                &f.uri("/gallery"),
                &f.token,
                Value::Null,
            )));
            tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(budget.available_permits(), 0);
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            assert_eq!(
                budget.available_permits(),
                0,
                "cancel must not release a running worker"
            );
            gate.release();
            wait_for_permit(&budget).await;
        });
    }

    #[test]
    fn panicked_collection_observation_releases_budget_and_can_retry() {
        let mut f = Fixture::new();
        let budget = Arc::new(api::blocking_budget::BlockingBudget::new(1));
        let gate = Arc::new(Gate::default());
        gate.release();
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        f.state = f
            .state
            .with_http_work(budget.clone())
            .with_file_stat_read(Arc::new(ControlledFiles {
                entered: tx,
                gate,
                panic_first: AtomicBool::new(true),
            }));
        runtime().block_on(async {
            let app = router(f.state.clone());
            let response = app
                .clone()
                .oneshot(request("GET", &f.uri("/gallery"), &f.token, Value::Null))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            wait_for_permit(&budget).await;
            let response = app
                .oneshot(request("GET", &f.uri("/gallery"), &f.token, Value::Null))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(budget.available_permits(), 1);
        });
    }

    #[test]
    fn saturated_collection_write_leaves_no_mutation() {
        let f = Fixture::new();
        let budget = Arc::new(api::blocking_budget::BlockingBudget::new(1));
        let reservation = budget.try_reserve().unwrap();
        let state = f.state.clone().with_http_work(budget);
        let response = runtime()
            .block_on(router(state).oneshot(request(
                "PATCH",
                &f.uri(""),
                &f.token,
                json!({"name":"Late"}),
            )))
            .unwrap();
        drop(reservation);
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            f.state.store().list_collections(f.user).unwrap()[0].name,
            "Original"
        );
    }
}
mod observations {
    use super::*;

    struct SlowFiles {
        entered: std::sync::mpsc::Sender<()>,
    }

    impl api::file_stat_read::FileStatRead for SlowFiles {
        fn read_nfo(&self, _: &std::path::Path) -> Option<library::NfoMeta> {
            None
        }
        fn metadata(&self, path: &std::path::Path) -> std::io::Result<std::fs::Metadata> {
            std::fs::metadata(path)
        }
        fn is_file(&self, path: &std::path::Path) -> bool {
            let _ = self.entered.send(());
            std::thread::sleep(Duration::from_millis(300));
            path.is_file()
        }
    }

    #[test]
    fn collection_artwork_observation_does_not_hold_store_or_executor() {
        for suffix in ["list", "/items", "/gallery"] {
            let mut f = Fixture::new();
            let (tx, rx) = std::sync::mpsc::channel();
            f.state = f
                .state
                .with_file_stat_read(Arc::new(SlowFiles { entered: tx }));
            let uri = if suffix == "list" {
                "/api/v1/collections".into()
            } else {
                f.uri(suffix)
            };
            let app = router(f.state.clone());
            let store = f.state.store();
            let observer = std::thread::spawn(move || {
                rx.recv_timeout(Duration::from_secs(2))
                    .expect("file seam must be used");
                let before = Instant::now();
                store
                    .writers()
                    .with_writer_timeout(Duration::from_millis(100), store::Db::Library, |_| Ok(()))
                    .expect("slow artwork holds Library writer");
                let guard = store.as_ref();
                assert!(!guard.list_libraries().unwrap().is_empty());
                before.elapsed()
            });
            let (response, elapsed) = runtime().block_on(async {
                let started = Instant::now();
                tokio::join!(
                    app.oneshot(request("GET", &uri, &f.token, Value::Null)),
                    async {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        started.elapsed()
                    }
                )
            });
            let observed = observer.join().unwrap();
            assert_eq!(response.unwrap().status(), StatusCode::OK);
            assert!(observed < Duration::from_millis(200));
            assert!(
                elapsed < Duration::from_millis(200),
                "artwork parked executor: {elapsed:?}"
            );
        }
    }
}
mod rules {
    use super::*;

    #[test]
    fn filter_routes_keep_executor_responsive() {
        for route in 0..6 {
            let f = Fixture::new();
            let filter = domain::Filter {
                id: domain::FilterId::new(),
                name: "Original".into(),
                keep_old_versions: false,
                atoms: vec![domain::FilterAtom {
                    priority: 10,
                    exclude: false,
                    rule: domain::AtomRule::Resolution("1080p".into()),
                }],
            };
            f.state.store().insert_filter(&filter).unwrap();
            let body = json!({"name":"Edited", "atoms":[{"kind":"hdr","value":"HDR10","priority":10,"exclude":false}]});
            let uri = format!("/api/v1/rule-sets/{}", filter.id);
            let (method, uri, body, status) = match route {
                0 => (
                    "GET",
                    "/api/v1/rule-sets".to_string(),
                    Value::Null,
                    StatusCode::OK,
                ),
                1 => ("GET", uri, Value::Null, StatusCode::OK),
                2 => (
                    "POST",
                    "/api/v1/rule-sets".into(),
                    body,
                    StatusCode::CREATED,
                ),
                3 => ("PATCH", uri, body, StatusCode::OK),
                4 => ("DELETE", uri, Value::Null, StatusCode::OK),
                _ => (
                    "PUT",
                    "/api/v1/rule-sets/default".into(),
                    json!({"id":filter.id}),
                    StatusCode::OK,
                ),
            };
            let app = router(f.state.clone());
            let holder = hold_store(&f.state, store::Db::App, Duration::from_millis(500));
            let (response, elapsed) = runtime().block_on(async {
                let started = Instant::now();
                tokio::join!(app.oneshot(request(method, &uri, &f.token, body)), async {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    started.elapsed()
                })
            });
            holder.join().unwrap();
            assert_eq!(response.unwrap().status(), status, "{method} {uri}");
            assert!(
                elapsed < Duration::from_millis(200),
                "{method} {uri} parked timer: {elapsed:?}"
            );
        }
    }
}
mod settings {
    use super::*;

    #[test]
    fn metadata_and_browser_settings_keep_executor_responsive() {
        for (method, uri, body, expected) in [
            (
                "GET",
                "/api/v1/settings/metadata",
                Value::Null,
                StatusCode::OK,
            ),
            (
                "PUT",
                "/api/v1/settings/metadata",
                json!({}),
                StatusCode::OK,
            ),
            (
                "POST",
                "/api/v1/settings/metadata/test",
                Value::Null,
                StatusCode::BAD_REQUEST,
            ),
            (
                "GET",
                "/api/v1/settings/browser",
                Value::Null,
                StatusCode::OK,
            ),
            (
                "PUT",
                "/api/v1/settings/browser",
                json!({"cdp":{"enabled":false}}),
                StatusCode::OK,
            ),
            (
                "POST",
                "/api/v1/settings/browser/sync-cdp",
                Value::Null,
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let f = Fixture::new();
            f.state.store().put_setting("tmdb.api_key", "").unwrap();
            let app = router(f.state.clone());
            let holder = hold_store(&f.state, store::Db::App, Duration::from_millis(500));
            let (response, elapsed) = runtime().block_on(async {
                let started = Instant::now();
                tokio::join!(app.oneshot(request(method, uri, &f.token, body)), async {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    started.elapsed()
                })
            });
            holder.join().unwrap();
            assert_eq!(response.unwrap().status(), expected, "{method} {uri}");
            assert!(
                elapsed < Duration::from_millis(200),
                "{method} {uri} parked timer: {elapsed:?}"
            );
        }
    }

    #[test]
    fn notify_proxy_and_scrape_settings_keep_executor_responsive() {
        for (method, uri, body, expected) in [
            (
                "GET",
                "/api/v1/notifications/settings",
                Value::Null,
                StatusCode::OK,
            ),
            (
                "PUT",
                "/api/v1/notifications/settings",
                json!({ "default_image_mode": "builtin" }),
                StatusCode::OK,
            ),
            (
                "GET",
                "/api/v1/notifications/channels",
                Value::Null,
                StatusCode::OK,
            ),
            ("GET", "/api/v1/settings/proxy", Value::Null, StatusCode::OK),
            ("PUT", "/api/v1/settings/proxy", json!({}), StatusCode::OK),
            (
                "GET",
                "/api/v1/settings/scrape",
                Value::Null,
                StatusCode::OK,
            ),
            (
                "PUT",
                "/api/v1/settings/scrape",
                json!({"setting":{}}),
                StatusCode::OK,
            ),
            (
                "POST",
                "/api/v1/settings/scrape/preview-naming",
                Value::Null,
                StatusCode::OK,
            ),
        ] {
            let f = Fixture::new();
            let app = router(f.state.clone());
            let holder = hold_store(&f.state, store::Db::App, Duration::from_millis(500));
            let (response, elapsed) = runtime().block_on(async {
                let started = Instant::now();
                tokio::join!(app.oneshot(request(method, uri, &f.token, body)), async {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    started.elapsed()
                })
            });
            holder.join().unwrap();
            assert_eq!(response.unwrap().status(), expected, "{method} {uri}");
            assert!(
                elapsed < Duration::from_millis(200),
                "{method} {uri} parked timer: {elapsed:?}"
            );
        }
    }

    #[test]
    fn proxy_diagnosis_reads_off_executor_and_obeys_capacity_without_network() {
        let f = Fixture::new();
        let budget = Arc::new(api::blocking_budget::BlockingBudget::new(1));
        let reservation = budget.try_reserve().unwrap();
        let state = f.state.clone().with_http_work(budget);
        let holder = hold_store(&state, store::Db::App, Duration::from_millis(500));
        let (response, elapsed) = runtime().block_on(async {
            let app = router(state);
            let started = Instant::now();
            tokio::join!(
                app.oneshot(request(
                    "POST",
                    "/api/v1/settings/proxy/diagnose",
                    &f.token,
                    Value::Null,
                )),
                async {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    started.elapsed()
                }
            )
        });
        holder.join().unwrap();
        drop(reservation);
        let response = response.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = runtime().block_on(json_response(response));
        let items = body["data"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 5);
        assert!(items.iter().all(|item| item["ok"] == false));
        assert!(items.iter().all(|item| {
            item["error"]
                .as_str()
                .unwrap()
                .contains("capacity exhausted")
        }));
        assert!(elapsed < Duration::from_millis(200));
    }

    #[test]
    fn metadata_key_hint_handles_unicode_without_panicking() {
        let f = Fixture::new();
        f.state
            .store()
            .put_setting("tmdb.api_key", "密钥测试")
            .unwrap();
        let response = runtime()
            .block_on(router(f.state.clone()).oneshot(request(
                "GET",
                "/api/v1/settings/metadata",
                &f.token,
                Value::Null,
            )))
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = runtime().block_on(json_response(response));
        assert_eq!(body["data"]["tmdb"]["api_key_hint"], "已配置");
    }

    #[test]
    fn proxy_test_obeys_http_work_capacity_without_network() {
        let f = Fixture::new();
        let budget = Arc::new(api::blocking_budget::BlockingBudget::new(1));
        let reservation = budget.try_reserve().unwrap();
        let state = f.state.clone().with_http_work(budget);
        let response = runtime()
            .block_on(router(state).oneshot(request(
                "POST",
                "/api/v1/settings/proxy/test",
                &f.token,
                json!({ "target": "http://127.0.0.1:9" }),
            )))
            .unwrap();
        drop(reservation);
        assert_eq!(response.status(), StatusCode::OK);
        let body = runtime().block_on(json_response(response));
        assert_eq!(body["data"]["ok"], false);
        assert!(
            body["data"]["error"]
                .as_str()
                .unwrap()
                .contains("capacity exhausted"),
            "{body}"
        );
    }

    #[test]
    fn put_metadata_trims_api_keys_and_clears_whitespace_only_keys() {
        let f = Fixture::new();
        let app = router(f.state.clone());
        let resp = runtime()
            .block_on(app.clone().oneshot(request(
                "PUT",
                "/api/v1/settings/metadata",
                &f.token,
                json!({
                    "tmdb_api_key": "  my-tmdb-key  ",
                    "tvdb_api_key": "   ",
                }),
            )))
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = runtime().block_on(json_response(resp));
        assert_eq!(body["data"]["tmdb"]["configured"], true);
        assert_eq!(body["data"]["tvdb"]["configured"], false);
        assert_eq!(
            f.state
                .store()
                .get_setting(api::settings_keys::TMDB_API_KEY)
                .unwrap()
                .as_deref(),
            Some("my-tmdb-key")
        );
        assert_eq!(
            f.state
                .store()
                .get_setting(api::settings_keys::TVDB_API_KEY)
                .unwrap()
                .as_deref(),
            Some("")
        );
    }
}
mod subscriptions {
    use super::*;

    fn seed_subscribe(f: &Fixture) -> domain::SubscribeId {
        let handle = f.state.store();
        let store = handle.as_ref();
        let id = domain::SubscribeId::new();
        store
            .insert_subscribe(&domain::Subscribe {
                id,
                user_id: f.user,
                media_id: f.media,
                coverage: domain::Coverage::Movie,
                fetch_mode: domain::FetchMode::Search,
                filter_id: store.list_filters().unwrap()[0].id,
                wash_cut: false,
                wash_cut_filter_id: None,
                keep_old_versions: false,
                full_season_pack: false,
                downloader_id: None,
                library_id: None,
                tracking_state: "active".into(),
                follow_future: false,
                search_interval_secs: 1800,
            })
            .unwrap();
        f.state
            .jobs()
            .acquire()
            .unwrap()
            .ensure_def(jobs::NewDef {
                kind: jobs::JobKind::SubscribeSearch,
                scope: jobs::JobScope::Subscribe(id),
                name: format!("search {id}"),
                enabled: true,
                schedule: Some(jobs::Schedule::Interval { secs: 1800 }),
                payload: json!({"subscribe_id":id}).to_string(),
                timeout_secs: Some(120),
                concurrency_key: Some(format!("subscribe:{id}")),
            })
            .unwrap();
        id
    }

    #[test]
    fn subscription_detail_and_depth_routes_keep_executor_responsive() {
        for route in 0..8 {
            let f = Fixture::new();
            let id = seed_subscribe(&f);
            let base = format!("/api/v1/subscriptions/{id}");
            let (method, uri, body) = match route {
                0 => ("GET", base, Value::Null),
                1 => ("GET", format!("{base}/release-forecast"), Value::Null),
                2 => ("GET", format!("{base}/activities"), Value::Null),
                3 => ("GET", format!("{base}/removal-preview"), Value::Null),
                4 => (
                    "POST",
                    format!("{base}/upgrade-runs"),
                    json!({"wash_cut":false}),
                ),
                5 => (
                    "POST",
                    format!("{base}/season-cleanup"),
                    json!({"seasons":[1]}),
                ),
                6 => (
                    "GET",
                    "/api/v1/subscriptions/today-arrivals".into(),
                    Value::Null,
                ),
                _ => (
                    "GET",
                    "/api/v1/subscriptions/automation-readiness".into(),
                    Value::Null,
                ),
            };
            let app = router(f.state.clone());
            let holder = hold_store(&f.state, store::Db::Subscribe, Duration::from_millis(500));
            let (response, elapsed) = runtime().block_on(async {
                let started = Instant::now();
                tokio::join!(app.oneshot(request(method, &uri, &f.token, body)), async {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    started.elapsed()
                })
            });
            holder.join().unwrap();
            let response = response.unwrap();
            let status = response.status();
            let body = runtime().block_on(json_response(response));
            assert_eq!(status, StatusCode::OK, "{method} {uri}: {body}");
            assert!(
                elapsed < Duration::from_millis(200),
                "{method} {uri} parked timer: {elapsed:?}"
            );
        }
    }

    struct SlowCachedCatalog(Arc<Store>);
    impl api::catalog::Catalog for SlowCachedCatalog {
        fn search_movie(&self, _: &str) -> Result<Vec<media::CatalogHit>, String> {
            Ok(vec![])
        }
        fn search_tv(&self, _: &str) -> Result<Vec<media::CatalogHit>, String> {
            Ok(vec![])
        }
        fn popular_movie(&self) -> Result<Vec<media::CatalogHit>, String> {
            Ok(vec![])
        }
        fn popular_tv(&self) -> Result<Vec<media::CatalogHit>, String> {
            Ok(vec![])
        }
        fn details(&self, _: MediaKind, _: &str) -> Result<Option<Media>, String> {
            Ok(None)
        }
        fn cached_season_episodes(
            &self,
            _: &str,
            _: u32,
        ) -> Result<Option<Vec<media::SeasonEpisode>>, String> {
            assert!(
                self.0
                    .writers()
                    .with_writer_timeout(Duration::from_millis(100), store::Db::Library, |_| Ok(()))
                    .is_ok(),
                "Cached catalog called under Store writer"
            );
            std::thread::sleep(Duration::from_millis(500));
            Ok(Some(vec![media::SeasonEpisode {
                episode_number: 1,
                air_date: Some("2024-01-01".into()),
            }]))
        }
    }

    #[test]
    fn subscription_detail_cached_catalog_is_off_executor_and_outside_store() {
        let mut f = Fixture::new();
        let id = seed_subscribe(&f);
        let id = {
            let handle = f.state.store();
            let store = handle.as_ref();
            let media = Media {
                id: MediaId::new(),
                kind: MediaKind::Tv,
                title: "TV fixture".into(),
                year: None,
                original_title: None,
                aliases: vec![],
                tmdb_id: Some("100".into()),
                douban_id: None,
                tvdb_id: None,
                bangumi_id: None,
                anilist_id: None,
            };
            store.insert_media(&media).unwrap();
            let mut subscription = store.get_subscribe(id).unwrap().unwrap();
            subscription.media_id = media.id;
            subscription.coverage = domain::Coverage::Tv {
                season: 1,
                episode_from: 1,
                episode_to: Some(2),
            };
            subscription.id = domain::SubscribeId::new();
            store.insert_subscribe(&subscription).unwrap();
            subscription.id
        };
        f.state = f
            .state
            .clone()
            .with_catalog(Arc::new(SlowCachedCatalog(f.state.store())));
        let (response, elapsed) = runtime().block_on(async {
            let started = Instant::now();
            tokio::join!(
                router(f.state.clone()).oneshot(request(
                    "GET",
                    &format!("/api/v1/subscriptions/{id}"),
                    &f.token,
                    Value::Null,
                )),
                async {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    started.elapsed()
                }
            )
        });
        let response = response.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = runtime().block_on(json_response(response));
        assert_eq!(body["data"]["wanted"][0]["air_date"], "2024-01-01");
        assert!(
            elapsed < Duration::from_millis(200),
            "Catalog parked executor: {elapsed:?}"
        );
    }

    struct SlowPoster(Arc<Store>);
    impl api::file_stat_read::FileStatRead for SlowPoster {
        fn read_nfo(&self, _: &std::path::Path) -> Option<library::NfoMeta> {
            None
        }
        fn metadata(&self, path: &std::path::Path) -> std::io::Result<std::fs::Metadata> {
            std::fs::metadata(path)
        }
        fn is_file(&self, path: &std::path::Path) -> bool {
            assert!(
                self.0
                    .writers()
                    .with_writer_timeout(Duration::from_millis(100), store::Db::Library, |_| Ok(()))
                    .is_ok(),
                "poster observed under Store"
            );
            std::thread::sleep(Duration::from_millis(300));
            path.is_file()
        }
    }

    #[test]
    fn subscription_list_detail_create_and_patch_observe_posters_outside_store() {
        for route in 0..4 {
            let mut f = Fixture::new();
            f.state
                .store()
                .add_media_alias(
                    f.media,
                    &domain::MediaAlias {
                        source: "tmdb".into(),
                        kind: MediaKind::Movie,
                        external_id: "123".into(),
                    },
                )
                .unwrap();
            let id = if route == 3 {
                domain::SubscribeId::new()
            } else {
                seed_subscribe(&f)
            };
            f.state = f
                .state
                .clone()
                .with_file_stat_read(Arc::new(SlowPoster(f.state.store())));
            let base = format!("/api/v1/subscriptions/{id}");
            let (method, uri, body, status) = match route {
                0 => (
                    "GET",
                    "/api/v1/subscriptions".to_string(),
                    Value::Null,
                    StatusCode::OK,
                ),
                1 => ("GET", base, Value::Null, StatusCode::OK),
                2 => ("PATCH", base, json!({"wash_cut":true}), StatusCode::OK),
                _ => (
                    "POST",
                    "/api/v1/subscriptions".into(),
                    json!({"media":{"kind":"movie","title":"Collection fixture","tmdb_id":"123"},"coverage":{"kind":"movie"}}),
                    StatusCode::CREATED,
                ),
            };
            let (response, elapsed) = runtime().block_on(async {
                let started = Instant::now();
                tokio::join!(
                    router(f.state.clone()).oneshot(request(method, &uri, &f.token, body)),
                    async {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        started.elapsed()
                    }
                )
            });
            let response = response.unwrap();
            assert_eq!(response.status(), status, "{method} {uri}");
            let body = runtime().block_on(json_response(response));
            let data = if route == 0 {
                &body["data"][0]
            } else {
                &body["data"]
            };
            assert!(
                data["media"]["poster_url"]
                    .as_str()
                    .unwrap()
                    .starts_with("/posters/")
            );
            assert!(
                elapsed < Duration::from_millis(200),
                "{method} {uri}: {elapsed:?}"
            );
        }
    }

    struct SlowDownloader(std::sync::OnceLock<Arc<Store>>);
    impl downloader::Downloader for SlowDownloader {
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
            _: &domain::Torrent,
        ) -> Result<Vec<std::path::PathBuf>, downloader::DownloaderError> {
            Ok(vec![])
        }
        fn task_snapshots(
            &self,
        ) -> Result<Vec<downloader::TaskSnapshot>, downloader::DownloaderError> {
            assert!(
                self.0
                    .get()
                    .unwrap()
                    .writers()
                    .with_writer_timeout(Duration::from_millis(100), store::Db::Subscribe, |_| Ok(
                        ()
                    ))
                    .is_ok(),
                "Downloader under Store"
            );
            std::thread::sleep(Duration::from_millis(500));
            Ok(vec![])
        }
    }

    #[test]
    fn subscription_removal_preview_downloader_is_off_executor_and_outside_store() {
        let mut f = Fixture::new();
        let media = f.state.store().get_media(f.media).unwrap().unwrap();
        let downloader = Arc::new(SlowDownloader(std::sync::OnceLock::new()));
        f.state = ApiState::new(
            Store::open(f._tmp.path().join("preview-data")).unwrap(),
            f.token.clone(),
            RegistrySnapshot::builtin().unwrap(),
            Arc::new(NoFetch),
            downloader.clone(),
        )
        .unwrap();
        assert!(downloader.0.set(f.state.store()).is_ok());
        f.user = f.state.store().user_id_by_token(&f.token).unwrap().unwrap();
        f.state.store().insert_media(&media).unwrap();
        let id = seed_subscribe(&f);
        let (response, elapsed) = runtime().block_on(async {
            let started = Instant::now();
            tokio::join!(
                router(f.state.clone()).oneshot(request(
                    "GET",
                    &format!("/api/v1/subscriptions/{id}/removal-preview"),
                    &f.token,
                    Value::Null
                )),
                async {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    started.elapsed()
                }
            )
        });
        assert_eq!(response.unwrap().status(), StatusCode::OK);
        assert!(elapsed < Duration::from_millis(200));
    }
}
mod writes {
    use super::*;

    #[test]
    fn collection_write_times_out_without_late_mutation() {
        let f = Fixture::new();
        let app = router(f.state.clone());
        let holder = hold_store(&f.state, store::Db::Library, Duration::from_millis(1500));
        let response = runtime()
            .block_on(app.oneshot(request(
                "PATCH",
                &f.uri(""),
                &f.token,
                json!({"name":"Late"}),
            )))
            .unwrap();
        holder.join().unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()["retry-after"], "1");
        let store = f.state.store();
        let guard = store.as_ref();
        assert_eq!(guard.list_collections(f.user).unwrap()[0].name, "Original");
    }

    #[test]
    fn collection_write_rechecks_readonly_after_waiting_for_store() {
        let f = Fixture::new();
        let app = router(f.state.clone());
        let store = f.state.store();
        let state = f.state.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _guard = crate::writer_hold::WriterHold::acquire(store.clone(), store::Db::Library);
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(250));
            let _ = state.with_instance_writable(false);
        });
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let response = runtime()
            .block_on(app.oneshot(request(
                "PATCH",
                &f.uri(""),
                &f.token,
                json!({"name":"Late"}),
            )))
            .unwrap();
        holder.join().unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            f.state.store().list_collections(f.user).unwrap()[0].name,
            "Original"
        );
    }

    #[test]
    fn collection_write_rechecks_maintenance_after_waiting_for_store() {
        let f = Fixture::new();
        let app = router(f.state.clone());
        let store = f.state.store();
        let gate = f.state.write_gate();
        let (tx, rx) = std::sync::mpsc::channel();
        let (closed_tx, closed_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let guard = crate::writer_hold::WriterHold::acquire(store.clone(), store::Db::Library);
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(250));
            let _closed = gate.close();
            drop(guard);
            closed_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        });
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let response = runtime()
            .block_on(app.oneshot(request(
                "PATCH",
                &f.uri(""),
                &f.token,
                json!({"name":"Late"}),
            )))
            .unwrap();
        closed_tx.send(()).unwrap();
        holder.join().unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            f.state.store().list_collections(f.user).unwrap()[0].name,
            "Original"
        );
    }

    #[test]
    fn collection_ownership_and_current_response_remain_intact() {
        let f = Fixture::new();
        let other = domain::User {
            id: domain::UserId::new(),
            login: "other".into(),
            enabled: true,
            role: UserRole::Member,
        };
        {
            let store = f.state.store();
            let guard = store.as_ref();
            guard
                .insert_user_with_password(&other, "other-pass")
                .unwrap();
            guard.set_user_token(other.id, "other-token").unwrap();
        }
        runtime().block_on(async {
            let app = router(f.state.clone());
            for (method, uri, body) in [
                ("GET", f.uri("/items"), Value::Null),
                ("GET", f.uri("/gallery"), Value::Null),
                ("PATCH", f.uri(""), json!({"name":"Forbidden"})),
                ("DELETE", f.uri(""), Value::Null),
            ] {
                let response = app
                    .clone()
                    .oneshot(request(method, &uri, "other-token", body))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
            }
            let response = app
                .oneshot(request("GET", &f.uri("/items"), &f.token, Value::Null))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = json_response(response).await;
            assert_eq!(body["data"]["items"].as_array().unwrap().len(), 1);
            assert_eq!(body["data"]["total"], 1);
            assert!(body["data"]["next_cursor"].is_null());
            assert_eq!(
                body["data"]["items"][0]["media_item_id"],
                f.media.to_string()
            );
            assert!(
                body["data"]["items"][0]["poster_url"]
                    .as_str()
                    .unwrap()
                    .starts_with("/posters/")
            );
        });
        assert_eq!(
            f.state.store().list_collections(f.user).unwrap()[0].name,
            "Original"
        );
    }
}

struct NoFetch;
impl Fetcher for NoFetch {
    fn fetch(&self, _: &FetchRequest) -> Result<String, IndexerError> {
        Err(IndexerError::Fetch("offline fixture".into()))
    }
}

struct Fixture {
    _tmp: tempfile::TempDir,
    state: ApiState,
    token: String,
    user: domain::UserId,
    collection: String,
    media: MediaId,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let state = ApiState::new(
            Store::open(tmp.path().join("data")).unwrap(),
            "executor-secret".into(),
            RegistrySnapshot::builtin().unwrap(),
            Arc::new(NoFetch),
            Arc::new(MemoryDownloader::new(tmp.path().join("stage"))),
        )
        .unwrap();
        let user = domain::User {
            id: domain::UserId::new(),
            login: "remaining-admin".into(),
            enabled: true,
            role: UserRole::Admin,
        };
        let token = "remaining-admin-token".to_string();
        let media = MediaId::new();
        let collection = {
            let handle = state.store();
            let store = handle.as_ref();
            store
                .insert_user_with_password(&user, "admin-pass")
                .unwrap();
            store.set_user_token(user.id, &token).unwrap();
            store
                .insert_media(&Media {
                    id: media,
                    kind: MediaKind::Movie,
                    title: "Collection fixture".into(),
                    year: None,
                    original_title: None,
                    aliases: vec![],
                    tmdb_id: None,
                    douban_id: None,
                    tvdb_id: None,
                    bangumi_id: None,
                    anilist_id: None,
                })
                .unwrap();
            let library = store.default_library(MediaKind::Movie).unwrap().unwrap();
            std::fs::create_dir_all(&library.root_paths[0]).unwrap();
            let path = library.root_paths[0].join("fixture.mkv");
            std::fs::write(&path, b"fixture").unwrap();
            std::fs::write(library.root_paths[0].join("poster.jpg"), b"poster").unwrap();
            store::test_support::publish_fixture_file(
                store,
                &store::test_support::FixtureFile {
                    media_id: media,
                    path: path.display().to_string(),
                    ..Default::default()
                },
            )
            .unwrap();
            let collection = store.create_collection(user.id, "Original").unwrap();
            store
                .add_collection_item(&collection, &media.to_string())
                .unwrap();
            collection
        };
        Self {
            _tmp: tmp,
            state,
            token,
            user: user.id,
            collection,
            media,
        }
    }

    fn uri(&self, suffix: &str) -> String {
        format!("/api/v1/collections/{}{}", self.collection, suffix)
    }
}

fn request(method: &str, uri: &str, token: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

async fn json_response(response: axum::response::Response) -> Value {
    serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap()
}

fn hold_store(state: &ApiState, db: store::Db, duration: Duration) -> std::thread::JoinHandle<()> {
    let store = state.store();
    let (tx, rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _guard = crate::writer_hold::WriterHold::acquire(store.clone(), db);
        tx.send(()).unwrap();
        std::thread::sleep(duration);
    });
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    holder
}

#[test]
fn remaining_roster_and_collection_routes_keep_executor_responsive() {
    for route in 0..10 {
        let f = Fixture::new();
        let (method, uri, body) = match route {
            0 => ("GET", "/api/v1/libraries".into(), Value::Null),
            1 => ("GET", "/api/v1/collections".into(), Value::Null),
            2 => ("GET", f.uri("/items"), Value::Null),
            3 => ("GET", f.uri("/gallery"), Value::Null),
            4 => (
                "POST",
                "/api/v1/collections".into(),
                json!({"name":"Created"}),
            ),
            5 => ("PATCH", f.uri(""), json!({"name":"Renamed"})),
            6 => ("POST", f.uri("/items"), json!({"media_item_id": f.media})),
            7 => ("DELETE", f.uri(&format!("/items/{}", f.media)), Value::Null),
            8 => ("PUT", f.uri("/order"), json!({"media_item_ids":[f.media]})),
            _ => ("DELETE", f.uri(""), Value::Null),
        };
        let app = router(f.state.clone());
        let holder = hold_store(&f.state, store::Db::Library, Duration::from_millis(500));
        let (response, elapsed) = runtime().block_on(async {
            let started = Instant::now();
            tokio::join!(app.oneshot(request(method, &uri, &f.token, body)), async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                started.elapsed()
            })
        });
        holder.join().unwrap();
        assert_eq!(response.unwrap().status(), StatusCode::OK, "{method} {uri}");
        assert!(
            elapsed < Duration::from_millis(200),
            "{method} {uri} blocked timer: {elapsed:?}"
        );
    }
}

mod projections {
    use super::*;

    fn check_projection(f: &Fixture, method: &str, uri: String, body: Value, expected: StatusCode) {
        let app = router(f.state.clone());
        let holder = hold_store(&f.state, store::Db::Library, Duration::from_millis(500));
        let (response, elapsed) = runtime().block_on(async {
            let started = Instant::now();
            tokio::join!(app.oneshot(request(method, &uri, &f.token, body)), async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                started.elapsed()
            })
        });
        holder.join().unwrap();
        assert_eq!(response.unwrap().status(), expected, "{method} {uri}");
        assert!(
            elapsed < Duration::from_millis(200),
            "{method} {uri} parked timer: {elapsed:?}"
        );
    }

    #[test]
    fn favorites_reads_keep_executor_responsive() {
        for suffix in ["", "/gallery"] {
            let f = Fixture::new();
            check_projection(
                &f,
                "GET",
                format!("/api/v1/playback/favorites{suffix}"),
                Value::Null,
                StatusCode::OK,
            );
        }
    }

    #[test]
    fn library_preview_and_missing_reads_keep_executor_responsive() {
        for suffix in [
            "missing",
            "path-reconciliation-preview",
            "root-consolidation-preview",
            "reidentify",
        ] {
            let f = Fixture::new();
            let library = f
                .state
                .store()
                .default_library(MediaKind::Movie)
                .unwrap()
                .unwrap()
                .id;
            let uri = if suffix == "reidentify" {
                format!(
                    "/api/v1/libraries/{library}/items/{}/reidentification-preview",
                    f.media
                )
            } else {
                format!("/api/v1/libraries/{library}/{suffix}")
            };
            check_projection(&f, "GET", uri, Value::Null, StatusCode::OK);
        }
    }

    #[test]
    fn metadata_override_and_library_order_keep_executor_responsive() {
        let f = Fixture::new();
        check_projection(
            &f,
            "PUT",
            format!("/api/v1/media/{}/metadata-overrides", f.media),
            json!({"scope":"work","locale":"en-US","fields":{},"expected_revision":0}),
            StatusCode::OK,
        );
        let ids: Vec<_> = f
            .state
            .store()
            .list_libraries()
            .unwrap()
            .into_iter()
            .map(|l| l.id)
            .collect();
        check_projection(
            &f,
            "PUT",
            "/api/v1/libraries/order".into(),
            json!({"ids":ids}),
            StatusCode::OK,
        );
    }

    #[test]
    fn removal_status_read_keeps_executor_responsive() {
        let f = Fixture::new();
        check_projection(
            &f,
            "GET",
            format!("/api/v1/library-removals/{}", MediaId::new()),
            Value::Null,
            StatusCode::NOT_FOUND,
        );
    }

    struct OfflineCatalog {
        slow: bool,
    }
    impl api::catalog::Catalog for OfflineCatalog {
        fn search_movie(&self, _: &str) -> Result<Vec<media::CatalogHit>, String> {
            Ok(vec![])
        }
        fn search_tv(&self, _: &str) -> Result<Vec<media::CatalogHit>, String> {
            Ok(vec![])
        }
        fn popular_movie(&self) -> Result<Vec<media::CatalogHit>, String> {
            Ok(vec![])
        }
        fn popular_tv(&self) -> Result<Vec<media::CatalogHit>, String> {
            Ok(vec![])
        }
        fn details(&self, _: MediaKind, _: &str) -> Result<Option<Media>, String> {
            if self.slow {
                std::thread::sleep(Duration::from_millis(500));
            }
            Ok(None)
        }
        fn genres(&self, _: MediaKind) -> Result<Vec<(i64, String)>, String> {
            if self.slow {
                std::thread::sleep(Duration::from_millis(250));
            }
            Ok(vec![])
        }
    }

    #[test]
    fn discovery_routing_and_log_export_keep_executor_responsive() {
        for (method, uri, body) in [
            ("GET", "/api/v1/discover/movie", Value::Null),
            (
                "POST",
                "/api/v1/subscriptions/download-routing-preview",
                json!({"kind":"movie"}),
            ),
            ("GET", "/api/v1/system/logs/export", Value::Null),
        ] {
            let mut f = Fixture::new();
            f.state = f
                .state
                .with_catalog(Arc::new(OfflineCatalog { slow: false }));
            check_projection(&f, method, uri.into(), body, StatusCode::OK);
        }
    }

    #[test]
    fn catalog_preview_and_routing_genres_do_not_run_on_executor() {
        for (method, uri, body) in [
            (
                "POST",
                "/api/v1/subscriptions/title-preview",
                json!({"title_ref":"tmdb:movie:123"}),
            ),
            ("GET", "/api/v1/libraries/routing-options", Value::Null),
        ] {
            let mut f = Fixture::new();
            f.state = f
                .state
                .with_catalog(Arc::new(OfflineCatalog { slow: true }));
            check_projection(&f, method, uri.into(), body, StatusCode::OK);
        }
    }

    #[test]
    fn retired_root_writer_is_unavailable() {
        let f = Fixture::new();
        let library = f
            .state
            .store()
            .default_library(MediaKind::Movie)
            .unwrap()
            .unwrap()
            .id;
        let response = runtime()
            .block_on(router(f.state.clone()).oneshot(request(
                "POST",
                &format!("/api/v1/libraries/{library}/root-consolidations"),
                &f.token,
                json!({"roots":[]}),
            )))
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn metadata_refresh_and_extras_keep_executor_responsive() {
        for refresh in [true, false] {
            let f = Fixture::new();
            let (uri, body) = {
                let handle = f.state.store();
                let store = handle.as_ref();
                let library = store.default_library(MediaKind::Movie).unwrap().unwrap();
                if refresh {
                    (
                        format!("/api/v1/libraries/{}/metadata/refresh", library.id),
                        json!({}),
                    )
                } else {
                    let file = store
                        .file_coverage_for_media(f.media)
                        .unwrap()
                        .remove(0)
                        .file
                        .file_id;
                    (
                        "/api/v1/reidentify/extras".into(),
                        json!({"file_ids":[file]}),
                    )
                }
            };
            check_projection(&f, "POST", uri, body, StatusCode::OK);
        }
    }

    #[test]
    fn anonymous_person_image_lookup_does_not_park_executor() {
        let f = Fixture::new();
        let provider = api::media_server_provider::ApiServerProvider::new(f.state.clone());
        let holder = hold_store(&f.state, store::Db::Library, Duration::from_millis(500));
        use media_server::provider::MediaServerProvider;
        let (result, elapsed) = runtime().block_on(async {
            let started = Instant::now();
            tokio::join!(
                provider.resolve_person_image_url(None, "absent-person"),
                async {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    started.elapsed()
                }
            )
        });
        holder.join().unwrap();
        assert_eq!(result.unwrap(), None);
        assert!(
            elapsed < Duration::from_millis(200),
            "person image lookup parked timer: {elapsed:?}"
        );
    }
}

mod extras {
    use super::*;

    #[test]
    fn extras_failure_rolls_back_parked_identity_and_published_file_together() {
        let f = Fixture::new();
        let (file, path) = {
            let handle = f.state.store();
            let store = handle.as_ref();
            let row = store
                .file_coverage_for_media(f.media)
                .unwrap()
                .remove(0)
                .file;
            (row.file_id, row.path)
        };
        let conn = rusqlite::Connection::open(f._tmp.path().join("data/library.db")).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_extras_delete BEFORE DELETE ON library_files
            BEGIN SELECT RAISE(ABORT, 'fixture rejects demotion delete'); END;",
        )
        .unwrap();
        let response = runtime()
            .block_on(router(f.state.clone()).oneshot(request(
                "POST",
                "/api/v1/reidentify/extras",
                &f.token,
                json!({"file_ids":[file]}),
            )))
            .unwrap();
        let status = response.status();
        let body = runtime().block_on(json_response(response));
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        let handle = f.state.store();
        let store = handle.as_ref();
        assert!(store.file_coverage_by_id(file).unwrap().is_some());
        assert!(
            store
                .get_unidentified(path.to_str().unwrap())
                .unwrap()
                .is_none(),
            "failed demotion cannot also park the published path"
        );
        assert!(path.is_file());
    }
}
