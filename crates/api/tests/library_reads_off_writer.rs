//! Task 3 RED draft: writer-independent reads and safe selected-source races.
mod writer_hold {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/support/writer_hold.rs"
    ));
}
mod probe_admission {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use media_server::provider::QueryTiming;
    use std::time::Instant;
    use tower::ServiceExt;

    async fn wait_for_recorded_probe(fixture: &Fixture, expected: bool) {
        let ledger = fixture.files[0].file_id.to_string();
        let started = Instant::now();
        loop {
            let recorded = fixture
                .state
                .store()
                .probe_unit_recorded_for_ledger(&ledger)
                .unwrap();
            if recorded == expected && (expected || started.elapsed() >= Duration::from_millis(150))
            {
                return;
            }
            assert!(
                started.elapsed() < Duration::from_millis(700),
                "expected durable probe presence={expected}, got {recorded}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn successful_page_transfers_probe_admission_until_writer_is_released() {
        let fixture = Fixture::new(1);
        let uri = fixture.items_uri();
        let writer = HeldWriter::acquire(&fixture.state);
        let (status, body) = tokio::time::timeout(
            Duration::from_millis(500),
            get_json(api::router(fixture.state.clone()), &uri),
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["Items"].as_array().unwrap().len(), 1);
        drop(writer);
        wait_for_recorded_probe(&fixture, true).await;
    }

    struct ValidationPause {
        release: Arc<(Mutex<bool>, std::sync::Condvar)>,
    }
    impl Drop for ValidationPause {
        fn drop(&mut self) {
            let (released, changed) = self.release.as_ref();
            *released.lock().unwrap() = true;
            changed.notify_all();
        }
    }

    fn pause_after_probe_assessment(
        fixture: &mut Fixture,
    ) -> (ValidationPause, tokio::sync::oneshot::Receiver<()>) {
        let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let gate = release.clone();
        let probe = fixture.state.probe.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let tx = Mutex::new(Some(tx));
        fixture.state = fixture
            .state
            .clone()
            .with_library_read_stage_barrier(Arc::new(move |stage| {
                if stage != "validate" || probe.assessments.load(Ordering::SeqCst) == 0 {
                    return;
                }
                if let Some(tx) = tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let (released, changed) = gate.as_ref();
                let guard = released.lock().unwrap();
                let (_guard, wait) = changed
                    .wait_timeout_while(guard, Duration::from_secs(3), |flag| !*flag)
                    .unwrap();
                assert!(!wait.timed_out(), "validation pause was not released");
            }));
        (ValidationPause { release }, rx)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_page_does_not_persist_a_late_probe_after_writer_release() {
        let mut fixture = Fixture::new(1);
        let uri = fixture.items_uri();
        let (validation, entered) = pause_after_probe_assessment(&mut fixture);
        let writer = HeldWriter::acquire(&fixture.state);
        let app = api::router(fixture.state.clone());
        let request = Request::get(uri)
            .header("Authorization", "Bearer management-secret")
            .body(Body::empty())
            .unwrap();
        let task = tokio::spawn(app.oneshot(request));
        tokio::time::timeout(Duration::from_millis(500), entered)
            .await
            .unwrap()
            .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        drop(validation);
        drop(writer);
        wait_for_recorded_probe(&fixture, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn expired_page_does_not_persist_a_late_probe_after_writer_release() {
        let mut fixture = Fixture::new(1);
        let uri = fixture.items_uri();
        let (validation, entered) = pause_after_probe_assessment(&mut fixture);
        let writer = HeldWriter::acquire(&fixture.state);
        let started = Instant::now();
        let mut request = Request::get(uri)
            .header("Authorization", "Bearer management-secret")
            .body(Body::empty())
            .unwrap();
        request.extensions_mut().insert(QueryTiming {
            started,
            deadline: started + Duration::from_millis(150),
        });
        let task = tokio::spawn(api::router(fixture.state.clone()).oneshot(request));
        tokio::time::timeout(Duration::from_millis(500), entered)
            .await
            .unwrap()
            .unwrap();
        let response = task.await.unwrap().unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        drop(validation);
        drop(writer);
        wait_for_recorded_probe(&fixture, false).await;
    }
}
mod support {
    use api::{ApiState, Store};
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use domain::{LibraryFile, LibraryId, Media, MediaId, MediaKind, UserId};
    use downloader::MemoryDownloader;
    use indexer::{FetchRequest, Fetcher, IndexerError, RegistrySnapshot};
    use serde_json::Value;
    use std::collections::BTreeSet;
    use std::sync::{Arc, mpsc};
    use std::time::Duration;
    use tower::ServiceExt;

    const TOKEN: &str = "management-secret";
    struct NoFetch;
    impl Fetcher for NoFetch {
        fn fetch(&self, _: &FetchRequest) -> Result<String, IndexerError> {
            Err(IndexerError::Fetch("offline fixture".into()))
        }
    }

    pub struct Fixture {
        _dir: tempfile::TempDir,
        pub state: ApiState,
        pub library: LibraryId,
        pub files: Vec<LibraryFile>,
    }

    impl Fixture {
        pub fn new(count: usize) -> Self {
            let _ = tracing_subscriber::fmt()
                .with_test_writer()
                .with_max_level(tracing::Level::ERROR)
                .try_init();
            let dir = tempfile::tempdir_in("/tmp").unwrap();
            let store = Store::open(dir.path().join("data")).unwrap();
            let root = dir.path().join("movies");
            std::fs::create_dir_all(&root).unwrap();
            let library = store
                .create_library(
                    MediaKind::Movie,
                    "Reader isolation",
                    &[root.to_str().unwrap()],
                    "everyone",
                    true,
                    &[],
                )
                .unwrap()
                .id
                .parse()
                .unwrap();
            let files = (0..count)
                .map(|index| {
                    let media = Media {
                        id: MediaId::new(),
                        kind: MediaKind::Movie,
                        title: format!("Reader item {index:03}"),
                        year: Some(2024),
                        original_title: None,
                        aliases: Vec::new(),
                        tmdb_id: None,
                        douban_id: None,
                        tvdb_id: None,
                        bangumi_id: None,
                        anilist_id: None,
                    };
                    store.insert_media(&media).unwrap();
                    let path = root.join(format!("{index:03}.mkv"));
                    std::fs::write(&path, b"finite local reader fixture").unwrap();
                    store::test_support::publish_fixture_file(
                        &store,
                        &store::test_support::FixtureFile {
                            media_id: media.id,
                            path: path.display().to_string(),
                            ..Default::default()
                        },
                    )
                    .unwrap()
                })
                .collect();
            let state = ApiState::new(
                store,
                TOKEN.into(),
                RegistrySnapshot::builtin().unwrap(),
                Arc::new(NoFetch),
                Arc::new(MemoryDownloader::new(dir.path().join("stage"))),
            )
            .unwrap();
            Self {
                _dir: dir,
                state,
                library,
                files,
            }
        }

        pub fn user(&self) -> UserId {
            self.state.store().user_by_token(TOKEN).unwrap().unwrap().id
        }

        pub fn items_uri(&self) -> String {
            format!(
                "/Users/{}/Items?ParentId={}&Recursive=true&Limit=50",
                self.user(),
                self.library
            )
        }
    }

    /// Own the writer on an OS thread, releasing it on every assertion/drop path.
    /// The three-second bound prevents a failed test from stranding the thread.
    pub struct HeldWriter {
        release: Option<mpsc::Sender<()>>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl HeldWriter {
        pub fn acquire(state: &ApiState) -> Self {
            let writer = state.store();
            let (acquired_tx, acquired_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                let _guard =
                    crate::writer_hold::WriterHold::acquire(writer.clone(), store::Db::Library);
                acquired_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(3));
            });
            let held = Self {
                release: Some(release_tx),
                worker: Some(worker),
            };
            acquired_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            held
        }
    }

    impl Drop for HeldWriter {
        fn drop(&mut self) {
            if let Some(release) = self.release.take() {
                let _ = release.send(());
            }
            if let Some(worker) = self.worker.take() {
                worker.join().unwrap();
            }
        }
    }

    pub async fn get_json(app: axum::Router, uri: &str) -> (StatusCode, Value) {
        get_json_with_token(app, uri, TOKEN).await
    }

    pub async fn get_json_with_token(
        app: axum::Router,
        uri: &str,
        token: &str,
    ) -> (StatusCode, Value) {
        let response = app
            .oneshot(
                Request::get(uri)
                    .header("Authorization", format!("Bearer {token}"))
                    .header("X-Emby-Device-Id", "task3-reader")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 16 * 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(
            status,
            StatusCode::OK,
            "unexpected response: {}",
            String::from_utf8_lossy(&bytes)
        );
        (
            status,
            serde_json::from_slice(&bytes).expect("successful response must be JSON"),
        )
    }

    pub fn item_ids(body: &Value) -> BTreeSet<String> {
        body["Items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["Id"].as_str().unwrap().to_owned())
            .collect()
    }
}

use axum::http::StatusCode;
use domain::TypedItemId;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::{Fixture, HeldWriter, get_json};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jellyfin_items_page_is_served_while_writer_is_held() {
    let fixture = Fixture::new(60);
    let user = fixture.user();
    let app = api::router(fixture.state.clone());
    let page_uri = format!(
        "/Users/{user}/Items?ParentId={}&Recursive=true&Limit=50",
        fixture.library
    );
    let latest_uri = format!(
        "/Users/{user}/Items/Latest?ParentId={}&Limit=50",
        fixture.library
    );
    let writer = HeldWriter::acquire(&fixture.state);
    let result = tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(get_json(app.clone(), &page_uri), get_json(app, &latest_uri))
    })
    .await;
    // Release before assertions, including the timeout path. The writer stayed
    // held until both response bodies completed, not merely until dispatch.
    drop(writer);
    let ((page_status, page), (latest_status, latest)) =
        result.expect("Items and Latest must finish while the writer stays locked");
    assert_eq!(page_status, StatusCode::OK, "{page}");
    assert_eq!(latest_status, StatusCode::OK, "{latest}");
    assert_eq!(page["Items"].as_array().unwrap().len(), 50);
    assert_eq!(latest.as_array().unwrap().len(), 50);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn items_page_drops_file_deleted_between_prepare_and_validate() {
    let mut fixture = Fixture::new(3);
    let observed = Arc::new(Mutex::new(Vec::new()));
    let deleted = observed.clone();
    let writer = fixture.state.store();
    fixture.state = fixture
        .state
        .clone()
        .with_protocol_selection_barrier(Arc::new(move |page| {
            let mut deleted = deleted.lock().unwrap();
            if !deleted.is_empty() {
                return;
            }
            let selected = page.items.first().expect("fixture page contains items");
            let source = selected.preferred_source.as_ref().unwrap();
            assert_eq!(
                writer
                    .as_ref()
                    .delete_files(selected.library_id, &[source.file_id])
                    .unwrap(),
                1
            );
            deleted.push(selected.item.to_wire_string());
        }));
    let (status, body) = get_json(api::router(fixture.state.clone()), &fixture.items_uri()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let deleted = observed.lock().unwrap();
    assert_eq!(deleted.len(), 1);
    let returned = support::item_ids(&body);
    assert_eq!(returned.len(), 2);
    assert!(!returned.contains(&deleted[0]));
    let expected: BTreeSet<_> = fixture
        .files
        .iter()
        .map(|file| TypedItemId::Work(file.media_id).to_wire_string())
        .filter(|id| !deleted.contains(id))
        .collect();
    assert_eq!(returned, expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_consecutive_source_changes_return_safe_200_without_third_prepare() {
    let mut fixture = Fixture::new(6);
    let attempts = Arc::new(AtomicUsize::new(0));
    let entered = attempts.clone();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let deleted = observed.clone();
    let writer = fixture.state.store();
    fixture.state = fixture
        .state
        .clone()
        .with_protocol_selection_barrier(Arc::new(move |page| {
            let attempt = entered.fetch_add(1, Ordering::SeqCst);
            if attempt >= 2 {
                return;
            }
            let selected = page.items.first().expect("fixture page contains items");
            let source = selected.preferred_source.as_ref().unwrap();
            assert_eq!(
                writer
                    .as_ref()
                    .delete_files(selected.library_id, &[source.file_id])
                    .unwrap(),
                1
            );
            deleted.lock().unwrap().push(selected.item.to_wire_string());
        }));
    let response = tokio::time::timeout(
        Duration::from_secs(2),
        get_json(api::router(fixture.state.clone()), &fixture.items_uri()),
    )
    .await
    .expect("source changes may retry only once");
    let (status, body) = response;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    let deleted = observed.lock().unwrap();
    assert_eq!(deleted.len(), 2);
    let returned = support::item_ids(&body);
    let expected: BTreeSet<_> = fixture
        .files
        .iter()
        .map(|file| TypedItemId::Work(file.media_id).to_wire_string())
        .filter(|id| !deleted.contains(id))
        .collect();
    assert_eq!(returned, expected);
    assert_eq!(returned.len(), 4);
    assert!(body["TotalRecordCount"].as_u64().unwrap() >= returned.len() as u64);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observed_session_device_remains_revocable_and_bound_reads_skip_writer() {
    use media_server::provider::MediaServerProvider;
    let fixture = Fixture::new(3);
    let user = fixture.user();
    let uri = fixture.items_uri();
    let token = "task3-ordinary-session";
    fixture.state.store().set_user_token(user, token).unwrap();
    let provider = api::media_server_provider::ApiServerProvider::new(fixture.state.clone());
    provider
        .bind_playback_credential(user, "task3-reader", token, None)
        .await
        .unwrap();
    assert!(
        fixture
            .state
            .store()
            .device_is_revocable(user, "task3-reader")
            .unwrap()
    );
    let writer = HeldWriter::acquire(&fixture.state);
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        support::get_json_with_token(api::router(fixture.state.clone()), &uri, token),
    )
    .await;
    drop(writer);
    let (status, body) = result.expect("observed device listing must not wait for writer");
    assert_eq!(status, StatusCode::OK, "{body}");
    fixture
        .state
        .store()
        .revoke_device(user, "task3-reader")
        .unwrap();
    assert!(
        provider
            .user_id_by_token(token, None)
            .await
            .unwrap()
            .is_none()
    );
}

struct PausedReaderRelease(Arc<(Mutex<bool>, std::sync::Condvar)>);
impl Drop for PausedReaderRelease {
    fn drop(&mut self) {
        let (released, changed) = self.0.as_ref();
        *released.lock().unwrap() = true;
        changed.notify_all();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exhausted_reader_pool_obeys_deadline_without_starting_a_late_worker() {
    use axum::body::Body;
    use axum::http::Request;
    use media_server::provider::QueryTiming;
    use tower::ServiceExt;
    let mut fixture = Fixture::new(1);
    let release = PausedReaderRelease(Arc::new((Mutex::new(false), std::sync::Condvar::new())));
    let gate = release.0.clone();
    let entered = Arc::new(AtomicUsize::new(0));
    let observed = entered.clone();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    fixture.state = fixture
        .state
        .clone()
        .with_library_read_stage_barrier(Arc::new(move |stage| {
            if stage != "prepare" {
                return;
            }
            observed.fetch_add(1, Ordering::SeqCst);
            tx.send(()).unwrap();
            let (released, changed) = gate.as_ref();
            let guard = released.lock().unwrap();
            let (_guard, wait) = changed
                .wait_timeout_while(guard, Duration::from_secs(5), |flag| !*flag)
                .unwrap();
            assert!(!wait.timed_out(), "reader holders were not released");
        }));
    let app = api::router(fixture.state.clone());
    let uri = format!("/api/v1/libraries/{}/facets", fixture.library);
    let mut holders = Vec::new();
    for _ in 0..8 {
        let request = Request::get(&uri)
            .header("Authorization", "Bearer management-secret")
            .body(Body::empty())
            .unwrap();
        holders.push(tokio::spawn(app.clone().oneshot(request)));
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
    }
    let started = std::time::Instant::now();
    let mut request = Request::get(&uri)
        .header("Authorization", "Bearer management-secret")
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(QueryTiming {
        started,
        deadline: started + Duration::from_millis(100),
    });
    let response = tokio::time::timeout(Duration::from_secs(1), app.oneshot(request))
        .await
        .unwrap()
        .unwrap();
    let status = response.status();
    drop(release);
    for holder in holders {
        assert_eq!(holder.await.unwrap().unwrap().status(), StatusCode::OK);
    }
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        entered.load(Ordering::SeqCst),
        8,
        "the expired reader waiter must never start SQL work"
    );
}
