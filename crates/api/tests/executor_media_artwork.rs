//! Media operations and background artwork must keep a single Tokio worker free.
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

mod background {
    use super::*;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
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
            let released = *open;
            drop(open);
            assert!(released, "fixture gate was never released");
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

    struct ArtworkCatalog {
        entered: tokio::sync::mpsc::UnboundedSender<String>,
        gate: Arc<Gate>,
        calls: Mutex<HashMap<String, usize>>,
        panic_first: AtomicBool,
    }

    impl api::catalog::Catalog for ArtworkCatalog {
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
        fn image_candidates(
            &self,
            _: MediaKind,
            id: &str,
        ) -> Result<api::catalog::ArtworkCandidates, String> {
            *self.calls.lock().unwrap().entry(id.into()).or_default() += 1;
            let _ = self.entered.send(id.into());
            assert!(
                !self.panic_first.swap(false, Ordering::SeqCst),
                "fixture catalog panic"
            );
            self.gate.wait();
            Ok(api::catalog::ArtworkCandidates {
                posters: vec![],
                backdrops: vec![api::catalog::ArtworkCandidate {
                    file_path: "/fixture.jpg".into(),
                    width: 1920,
                    height: 1080,
                    language: None,
                }],
            })
        }
    }

    struct FixturePoster;

    impl api::PosterFetch for FixturePoster {
        fn get(&self, _: &str) -> Result<Vec<u8>, String> {
            Ok(b"fixture image".to_vec())
        }
    }

    fn artwork_state(
        root: &Path,
        panic_first: bool,
    ) -> (
        ApiState,
        String,
        Arc<ArtworkCatalog>,
        tokio::sync::mpsc::UnboundedReceiver<String>,
    ) {
        let (state, token) = state_with_admin(root);
        let (entered, starts) = tokio::sync::mpsc::unbounded_channel();
        let catalog = Arc::new(ArtworkCatalog {
            entered,
            gate: Arc::new(Gate::default()),
            calls: Mutex::default(),
            panic_first: AtomicBool::new(panic_first),
        });
        let state = state
            .with_catalog(catalog.clone())
            .with_poster_fetch(Arc::new(FixturePoster));
        (state, token, catalog, starts)
    }

    async fn get_up_next(app: &axum::Router, token: &str) {
        let response = app
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/playback/up-next",
                token,
                Value::Null,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    async fn next_start(starts: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> String {
        tokio::time::timeout(Duration::from_secs(2), starts.recv())
            .await
            .unwrap()
            .unwrap()
    }

    async fn wait_for_artwork(paths: &[PathBuf]) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while paths.iter().any(|path| !path.is_file()) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("background work must publish the fixture artwork");
    }

    #[test]
    fn artwork_fanout_is_bounded_deduplicated_and_retries_skipped_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, token, catalog, mut starts) = artwork_state(tmp.path(), false);
        let paths: Vec<_> = (0..3)
            .map(|n| publish_in_progress_movie(&state, &token, &format!("bounded-{n}")))
            .collect();
        let app = router(state.clone());
        let runtime = runtime();
        let _release = ReleaseOnDrop(catalog.gate.clone());
        runtime.block_on(async {
            get_up_next(&app, &token).await;
            let first = next_start(&mut starts).await;
            let second = next_start(&mut starts).await;
            assert_ne!(first, second);
            for _ in 0..3 {
                get_up_next(&app, &token).await;
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(50), starts.recv())
                    .await
                    .is_err(),
                "repeated requests must neither duplicate targets nor queue over capacity"
            );
            assert_eq!(
                state.http_work.available_permits(),
                8,
                "background artwork has its own capacity"
            );
            catalog.gate.release();
            let admitted: Vec<_> = [first, second]
                .iter()
                .map(|name| {
                    paths
                        .iter()
                        .find(|path| {
                            path.parent().unwrap().file_name().unwrap().to_str() == Some(name)
                        })
                        .unwrap()
                        .clone()
                })
                .collect();
            wait_for_artwork(&admitted).await;
            tokio::time::timeout(Duration::from_secs(2), async {
                while paths.iter().any(|path| !path.is_file()) {
                    get_up_next(&app, &token).await;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            assert!(
                catalog
                    .calls
                    .lock()
                    .unwrap()
                    .values()
                    .all(|count| *count == 1),
                "each target must issue only one background Catalog request"
            );
            for path in &paths {
                assert_eq!(std::fs::read(path).unwrap(), b"fixture image");
            }
        });
    }

    #[test]
    fn artwork_panic_releases_capacity_and_target_for_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, token, catalog, mut starts) = artwork_state(tmp.path(), true);
        let path = publish_in_progress_movie(&state, &token, "panic-retry");
        let app = router(state);
        let runtime = runtime();
        let _release = ReleaseOnDrop(catalog.gate.clone());
        runtime.block_on(async {
            get_up_next(&app, &token).await;
            assert_eq!(next_start(&mut starts).await, "panic-retry");
            catalog.gate.release();
            tokio::time::timeout(Duration::from_secs(2), async {
                while !path.is_file() {
                    get_up_next(&app, &token).await;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(std::fs::read(path).unwrap(), b"fixture image");
            assert_eq!(catalog.calls.lock().unwrap()["panic-retry"], 2);
        });
    }

    struct PauseStillObservation(Arc<Gate>);

    impl api::file_stat_read::FileStatRead for PauseStillObservation {
        fn read_nfo(&self, _: &Path) -> Option<library::NfoMeta> {
            None
        }
        fn metadata(&self, path: &Path) -> std::io::Result<std::fs::Metadata> {
            std::fs::metadata(path)
        }
        fn is_file(&self, path: &Path) -> bool {
            if path.to_string_lossy().ends_with("-thumb.jpg") {
                self.0.wait();
            }
            path.is_file()
        }
    }

    #[test]
    fn cancelled_response_keeps_background_target_reserved_until_worker_finishes() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, token, catalog, mut starts) = artwork_state(tmp.path(), false);
        let path = publish_in_progress_movie(&state, &token, "cancel-response");
        let render_gate = Arc::new(Gate::default());
        let paused_app = router(
            state
                .clone()
                .with_file_stat_read(Arc::new(PauseStillObservation(render_gate.clone()))),
        );
        let app = router(state);
        let runtime = runtime();
        let _release_catalog = ReleaseOnDrop(catalog.gate.clone());
        let _release_render = ReleaseOnDrop(render_gate.clone());
        runtime.block_on(async {
            let request_token = token.clone();
            let pending =
                tokio::spawn(async move { get_up_next(&paused_app, &request_token).await });
            assert_eq!(next_start(&mut starts).await, "cancel-response");
            assert!(
                !pending.is_finished(),
                "render gate must leave the response pending"
            );
            pending.abort();
            assert!(pending.await.unwrap_err().is_cancelled());
            get_up_next(&app, &token).await;
            assert!(
                tokio::time::timeout(Duration::from_millis(50), starts.recv())
                    .await
                    .is_err(),
                "cancelling the requester must retain the worker's target reservation"
            );
            render_gate.release();
            catalog.gate.release();
            wait_for_artwork(&[path]).await;
            assert_eq!(catalog.calls.lock().unwrap()["cancel-response"], 1);
        });
    }
}
mod operations {
    use super::*;

    fn insert_merge_pair(state: &ApiState) -> Value {
        let survivor = MediaId::new();
        let loser = MediaId::new();
        let handle = state.store();
        let store = handle.as_ref();
        for id in [survivor, loser] {
            store
                .insert_media(&Media {
                    id,
                    kind: MediaKind::Movie,
                    title: "Merge fixture".into(),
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
        }
        json!({
            "request_id": MediaId::new().to_string(),
            "survivor": survivor.to_string(), "loser": loser.to_string(),
            "survivor_revision": 0, "loser_revision": 0,
        })
    }

    async fn assert_not_started_then_retry(app: &axum::Router, token: &str, body: Value) {
        let uri = format!(
            "/api/v1/media/operations/{}",
            body["request_id"].as_str().unwrap()
        );
        let response = app
            .clone()
            .oneshot(request("GET", &uri, token, Value::Null))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "a busy write must leave no operation"
        );
        let response = app
            .clone()
            .oneshot(request("POST", "/api/v1/media/merges", token, body))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::ACCEPTED,
            "retry must be able to freeze the original pair"
        );
        let response = app
            .clone()
            .oneshot(request("GET", &uri, token, Value::Null))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let status: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status["data"]["state"], "frozen");
    }

    #[test]
    fn merge_write_rejects_full_capacity_without_queuing_a_late_write() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, token) = state_with_admin(tmp.path());
        let body = insert_merge_pair(&state);
        let reservations: Vec<_> = (0..8)
            .map(|_| state.http_work.try_reserve().unwrap())
            .collect();
        let app = router(state);
        let runtime = runtime();
        runtime.block_on(async {
            let response = app
                .clone()
                .oneshot(request(
                    "POST",
                    "/api/v1/media/merges",
                    &token,
                    body.clone(),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(response.headers()["retry-after"], "1");
            drop(reservations);
            assert_not_started_then_retry(&app, &token, body).await;
        });
    }

    #[test]
    fn merge_write_bounds_store_wait_without_queuing_a_late_write() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, token) = state_with_admin(tmp.path());
        let body = insert_merge_pair(&state);
        let app = router(state.clone());
        let runtime = runtime();
        let store = state.store();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _guard = crate::writer_hold::WriterHold::acquire(store.clone(), store::Db::Library);
            locked_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(1500));
        });
        locked_rx.recv().unwrap();
        let response = runtime
            .block_on(app.clone().oneshot(request(
                "POST",
                "/api/v1/media/merges",
                &token,
                body.clone(),
            )))
            .unwrap();
        holder.join().unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()["retry-after"], "1");
        runtime.block_on(assert_not_started_then_retry(&app, &token, body));
    }
}

struct NoFetch;

impl Fetcher for NoFetch {
    fn fetch(&self, _: &FetchRequest) -> Result<String, IndexerError> {
        Err(IndexerError::Fetch("offline fixture".into()))
    }
}

// No runtime exists during construction, so unrelated background drivers stay off.
fn state_with_admin(root: &std::path::Path) -> (ApiState, String) {
    let state = ApiState::new(
        Store::open(root.join("data")).unwrap(),
        "executor-secret".into(),
        RegistrySnapshot::builtin().unwrap(),
        Arc::new(NoFetch),
        Arc::new(MemoryDownloader::new(root.join("stage"))),
    )
    .unwrap();
    let user = domain::User {
        id: domain::UserId::new(),
        login: "artwork-admin".into(),
        enabled: true,
        role: UserRole::Admin,
    };
    let token = "artwork-admin-session".to_string();
    {
        let handle = state.store();
        let store = handle.as_ref();
        store
            .insert_user_with_password(&user, "admin-pass")
            .unwrap();
        store.set_user_token(user.id, &token).unwrap();
    }
    (state, token)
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

fn assert_contended_operation_stays_responsive(method: &str, uri: &str, body: Value) {
    let tmp = tempfile::tempdir().unwrap();
    let (state, token) = state_with_admin(tmp.path());
    let app = router(state.clone());
    let runtime = runtime();
    let store = state.store();
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _guard = crate::writer_hold::WriterHold::acquire(store.clone(), store::Db::Library);
        locked_tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(500));
    });
    locked_rx.recv().unwrap();
    let (response, elapsed) = runtime.block_on(async {
        let started = Instant::now();
        tokio::join!(app.oneshot(request(method, uri, &token, body)), async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            started.elapsed()
        })
    });
    holder.join().unwrap();
    assert_eq!(response.unwrap().status(), StatusCode::NOT_FOUND);
    assert!(
        elapsed < Duration::from_millis(200),
        "{uri} parked the executor for {elapsed:?}"
    );
}

#[test]
fn merge_status_does_not_park_executor_on_store() {
    assert_contended_operation_stays_responsive(
        "GET",
        "/api/v1/media/operations/00000000-0000-0000-0000-00000000dead",
        Value::Null,
    );
}

#[test]
fn merge_write_does_not_park_executor_on_store() {
    assert_contended_operation_stays_responsive(
        "POST",
        "/api/v1/media/merges",
        json!({
            "request_id": MediaId::new().to_string(),
            "survivor": MediaId::new().to_string(),
            "loser": MediaId::new().to_string(),
            "survivor_revision": 0,
            "loser_revision": 0,
        }),
    );
}

// Authentication uses its own AppReader; contend the handler Store instead.
// The independent holder releases even if Tokio is parked.
#[test]
fn library_detail_and_file_page_do_not_park_executor() {
    for suffix in ["", "/files?limit=1"] {
        let tmp = tempfile::tempdir().unwrap();
        let (state, token) = state_with_admin(tmp.path());
        let library_id = state.store().list_libraries().unwrap()[0].id.clone();
        let app = router(state.clone());
        let runtime = runtime();
        let store = state.store();
        let (tx, rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _guard = crate::writer_hold::WriterHold::acquire(store.clone(), store::Db::Library);
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(500));
        });
        rx.recv().unwrap();
        // Session authentication reads app.db without taking the Store mutex.
        let uri = format!(
            "/api/v1/libraries/{library_id}/items/{}{suffix}",
            MediaId::new()
        );
        let elapsed = runtime.block_on(async {
            let started = Instant::now();
            let (response, elapsed) = tokio::join!(
                app.oneshot(request("GET", &uri, &token, Value::Null)),
                async {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    started.elapsed()
                }
            );
            let expected = if suffix.is_empty() {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::OK
            };
            assert_eq!(response.unwrap().status(), expected);
            elapsed
        });
        holder.join().unwrap();
        assert!(
            elapsed < Duration::from_millis(200),
            "{uri} blocked for {elapsed:?}"
        );
    }
}

struct SlowArtwork {
    entered: Arc<tokio::sync::Notify>,
}

impl api::catalog::Catalog for SlowArtwork {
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
    fn image_candidates(
        &self,
        _: MediaKind,
        _: &str,
    ) -> Result<api::catalog::ArtworkCandidates, String> {
        self.entered.notify_one();
        std::thread::sleep(Duration::from_millis(500));
        Ok(api::catalog::ArtworkCandidates::default())
    }
}

fn publish_in_progress_movie(state: &ApiState, token: &str, name: &str) -> std::path::PathBuf {
    let handle = state.store();
    let store = handle.as_ref();
    let library = store.default_library(MediaKind::Movie).unwrap().unwrap();
    let dir = library.root_paths[0].join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let video = dir.join(format!("{name}.mkv"));
    std::fs::write(&video, b"fixture video").unwrap();
    let media_id = MediaId::new();
    store
        .insert_media(&Media {
            id: media_id,
            kind: MediaKind::Movie,
            title: name.into(),
            year: None,
            original_title: None,
            aliases: vec![],
            tmdb_id: Some(name.into()),
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();
    store::test_support::publish_fixture_file(
        store,
        &store::test_support::FixtureFile {
            media_id,
            path: video.to_string_lossy().into_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    let user_id = store.user_by_token(token).unwrap().unwrap().id;
    store
        .upsert_unit(
            user_id,
            media_id,
            -1,
            -1,
            1000,
            None,
            None,
            Some(100_000),
            None,
            None,
            false,
            1000,
        )
        .unwrap();
    dir.join("fanart.jpg")
}

#[test]
fn up_next_missing_artwork_does_not_park_executor() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, token) = state_with_admin(tmp.path());
    let entered = Arc::new(tokio::sync::Notify::new());
    let state = state.with_catalog(Arc::new(SlowArtwork {
        entered: entered.clone(),
    }));
    publish_in_progress_movie(&state, &token, "slow-artwork");
    let app = router(state);
    let runtime = runtime();
    let (response, elapsed) = runtime.block_on(async {
        let started = Instant::now();
        tokio::join!(
            app.oneshot(request(
                "GET",
                "/api/v1/playback/up-next",
                &token,
                Value::Null
            )),
            async {
                tokio::time::timeout(Duration::from_secs(2), entered.notified())
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
                started.elapsed()
            }
        )
    });
    assert_eq!(response.unwrap().status(), StatusCode::OK);
    assert!(
        elapsed < Duration::from_millis(200),
        "background Catalog call parked the executor for {elapsed:?}"
    );
}
