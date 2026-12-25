//! Interactive reads and durable login must remain usable during a Library write batch.
mod writer_hold {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/support/writer_hold.rs"
    ));
}
mod app_admission {
    use super::app_writer::HeldAppWriter;
    use super::doubles::PASSWORD;
    use super::fixture::{Fixture, MEMBER_TOKEN};
    use super::requests::{exchange, get, login};
    use api::password_login::{PasswordEngine, PasswordLogin};
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use serde_json::{Value, json};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tower::ServiceExt;

    struct Verified(tokio::sync::mpsc::UnboundedSender<()>);

    impl PasswordEngine for Verified {
        fn verify(&self, password: &str, stored: &str) -> bool {
            let valid = password == PASSWORD && store::password::is_argon2_hash(stored);
            self.0.send(()).unwrap();
            valid
        }
    }

    fn password_request(jellyfin: bool) -> Request<Body> {
        if !jellyfin {
            return login();
        }
        Request::post("/Users/AuthenticateByName")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"Username": "interactive-member", "Pw": PASSWORD}).to_string(),
            ))
            .unwrap()
    }

    async fn assert_refused(response: axum::response::Response, maintenance: bool) {
        assert_eq!(
            response.status(),
            if maintenance {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::CONFLICT
            }
        );
        assert!(response.headers().get("set-cookie").is_none());
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        // Jellyfin admission refusals return an empty body; REST returns JSON.
        // Never include credential-bearing response bodies in assertion diagnostics.
        if !bytes.is_empty() {
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(body.get("AccessToken").is_none());
            assert!(
                body.get("data")
                    .and_then(|data| data.get("token"))
                    .is_none()
            );
        }
    }

    async fn queued_password_login(maintenance: bool, jellyfin: bool) {
        let fixture = Fixture::new();
        let (verified_tx, mut verified_rx) = tokio::sync::mpsc::unbounded_channel();
        let state = fixture
            .state
            .clone()
            .with_password_login(Arc::new(PasswordLogin::new(
                Arc::new(Verified(verified_tx)),
                1,
            )));
        let app = api::router(state.clone());
        let token_before = state.store().latest_token_for_user(fixture.user).unwrap();
        let held = HeldAppWriter::acquire(&state);
        let mut request = Box::pin(app.clone().oneshot(password_request(jellyfin)));
        // Poll both futures: verification must finish while the actual app writer is
        // held. No outer Store guard is involved in the obstruction.
        tokio::select! {
            response = &mut request => panic!("login finished before app writer release: {}", response.unwrap().status()),
            verified = verified_rx.recv() => assert!(verified.is_some()),
            _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("credential read waited for app writer"),
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut request)
                .await
                .is_err()
        );
        let gate = state.write_gate();
        let closed = if maintenance {
            Some(gate.close())
        } else {
            let _ = state.clone().with_instance_writable(false);
            None
        };
        drop(held);
        assert_refused(request.await.unwrap(), maintenance).await;
        let token_after = state.store().latest_token_for_user(fixture.user).unwrap();
        assert!(
            token_after == token_before,
            "refused login must not persist a token"
        );
        drop(closed);
        let _ = state.clone().with_instance_writable(true);
        let successful = exchange(app.clone(), password_request(jellyfin), Instant::now()).await;
        assert_eq!(successful.status, StatusCode::OK);
        let token = if jellyfin {
            successful.body["AccessToken"].as_str().unwrap()
        } else {
            successful.body["data"]["token"].as_str().unwrap()
        };
        let authenticated = exchange(app, get("/api/v1/auth/me", token), Instant::now()).await;
        assert_eq!(authenticated.status, StatusCode::OK);
        assert_eq!(authenticated.body["data"]["id"], fixture.user.to_string());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_app_login_rechecks_admission_after_acquiring_its_writer() {
        for maintenance in [false, true] {
            for jellyfin in [false, true] {
                queued_password_login(maintenance, jellyfin).await;
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_app_history_write_rechecks_admission_after_acquiring_its_writer() {
        for maintenance in [false, true] {
            let fixture = Fixture::new();
            let history_id = "app-admission-history";
            let history_key = format!("user.{}.search.history", fixture.user);
            let history = json!([{"id": history_id, "query": "preserve me"}]).to_string();
            {
                let handle = fixture.state.store();
                let store = handle.as_ref();
                store.put_setting(&history_key, &history).unwrap();
                store
                    .insert_search_snapshot(history_id, "torrents", "preserve me", "{}", 1)
                    .unwrap();
            }
            let app = api::router(fixture.state.clone());
            let held = HeldAppWriter::acquire(&fixture.state);
            let input = || {
                Request::delete(format!("/api/v1/search/history/{history_id}"))
                    .header("authorization", format!("Bearer {MEMBER_TOKEN}"))
                    .body(Body::empty())
                    .unwrap()
            };
            let mut request = Box::pin(app.clone().oneshot(input()));
            assert!(
                tokio::time::timeout(Duration::from_millis(100), &mut request)
                    .await
                    .is_err()
            );
            let gate = fixture.state.write_gate();
            let closed = if maintenance {
                Some(gate.close())
            } else {
                let _ = fixture.state.clone().with_instance_writable(false);
                None
            };
            drop(held);
            assert_refused(request.await.unwrap(), maintenance).await;
            {
                let handle = fixture.state.store();
                let store = handle.as_ref();
                assert_eq!(
                    store.get_setting(&history_key).unwrap().as_deref(),
                    Some(history.as_str())
                );
                assert!(store.get_search_snapshot(history_id).unwrap().is_some());
            }
            drop(closed);
            let _ = fixture.state.clone().with_instance_writable(true);
            assert_eq!(app.oneshot(input()).await.unwrap().status(), StatusCode::OK);
            assert!(
                fixture
                    .state
                    .store()
                    .get_search_snapshot(history_id)
                    .unwrap()
                    .is_none()
            );
        }
    }

    // A logout queued at the App writer must not revoke the session after the
    // foreground gate closes. The session must still work until an admitted logout.
    async fn queued_logout(maintenance: bool) {
        let fixture = Fixture::new();
        let app = api::router(fixture.state.clone());
        let input = || {
            Request::post("/api/v1/auth/logout")
                .header("authorization", format!("Bearer {MEMBER_TOKEN}"))
                .body(Body::empty())
                .unwrap()
        };
        assert_eq!(
            app.clone()
                .oneshot(get("/api/v1/auth/me", MEMBER_TOKEN))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let held = HeldAppWriter::acquire(&fixture.state);
        let mut request = Box::pin(app.clone().oneshot(input()));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut request)
                .await
                .is_err()
        );
        let gate = fixture.state.write_gate();
        let closed = if maintenance {
            Some(gate.close())
        } else {
            let _ = fixture.state.clone().with_instance_writable(false);
            None
        };
        drop(held);
        assert_refused(request.await.unwrap(), maintenance).await;
        assert_eq!(
            app.clone()
                .oneshot(get("/api/v1/auth/me", MEMBER_TOKEN))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        drop(closed);
        let _ = fixture.state.clone().with_instance_writable(true);
        assert_eq!(
            app.clone().oneshot(input()).await.unwrap().status(),
            StatusCode::OK
        );
        assert_eq!(
            app.oneshot(get("/api/v1/auth/me", MEMBER_TOKEN))
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_app_logout_rechecks_maintenance_after_acquiring_its_writer() {
        queued_logout(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_app_logout_rechecks_instance_after_acquiring_its_writer() {
        queued_logout(false).await;
    }

    async fn queued_transfer_settings(maintenance: bool) {
        let fixture = Fixture::new();
        let app = api::router(fixture.state.clone());
        let before = fixture.state.store().transfer_settings().unwrap();
        let input = || {
            Request::patch("/api/v1/settings/transfer")
                .header("authorization", "Bearer interactive-admin-fixture-token")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "expected_revision": before.revision,
                        "transfer_mode": "copy",
                        "scrape": true,
                    })
                    .to_string(),
                ))
                .unwrap()
        };
        let held = HeldAppWriter::acquire_db(&fixture.state, store::Db::Library);
        let mut request = Box::pin(app.clone().oneshot(input()));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut request)
                .await
                .is_err()
        );
        let gate = fixture.state.write_gate();
        let closed = if maintenance {
            Some(gate.close())
        } else {
            let _ = fixture.state.clone().with_instance_writable(false);
            None
        };
        drop(held);
        assert_refused(request.await.unwrap(), maintenance).await;
        assert_eq!(fixture.state.store().transfer_settings().unwrap(), before);
        drop(closed);
        let _ = fixture.state.clone().with_instance_writable(true);
        assert_eq!(app.oneshot(input()).await.unwrap().status(), StatusCode::OK);
        let after = fixture.state.store().transfer_settings().unwrap();
        assert_eq!(after.revision, before.revision + 1);
        assert_eq!(after.transfer_mode, "copy");
        assert!(after.scrape);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_library_transfer_settings_rechecks_maintenance_after_acquiring_its_writer() {
        queued_transfer_settings(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_library_transfer_settings_rechecks_instance_after_acquiring_its_writer() {
        queued_transfer_settings(false).await;
    }
}
mod app_heartbeat {
    use super::app_writer::HeldAppWriter;
    use super::fixture::Fixture;
    use super::requests::HeldWriter;
    use rusqlite::{Connection, OpenFlags};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    fn beat(path: &Path) -> i64 {
        let connection =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        connection
            .query_row(
                "SELECT heartbeat_at FROM instance_lock WHERE id=1",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    async fn changed(path: &Path, previous: i64, deadline: Duration) -> bool {
        tokio::time::timeout(deadline, async {
            loop {
                if beat(path) > previous {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok()
    }

    struct LeaseTimers(Vec<(&'static str, Option<std::ffi::OsString>)>);

    impl LeaseTimers {
        fn fast() -> Self {
            let overrides = [
                ("CRAWLER_MEDIA_LEASE_HEARTBEAT_MS", "50"),
                ("CRAWLER_MEDIA_LEASE_TTL_MS", "30000"),
            ];
            let previous = overrides
                .iter()
                .map(|(name, _)| (*name, std::env::var_os(name)))
                .collect();
            for (name, value) in overrides {
                // SAFETY: this binary has one lease test; the values only shorten
                // heartbeat cadence and retain a TTL longer than the test obstruction.
                unsafe { std::env::set_var(name, value) };
            }
            Self(previous)
        }
    }

    impl Drop for LeaseTimers {
        fn drop(&mut self) {
            for (name, value) in &self.0 {
                // SAFETY: restore the sole lease test's process-local timer overrides.
                unsafe {
                    if let Some(value) = value {
                        std::env::set_var(name, value);
                    } else {
                        std::env::remove_var(name);
                    }
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn heartbeat_uses_the_shared_app_writer_and_remains_independent_of_outer_store() {
        let _timers = LeaseTimers::fast();
        let fixture = Fixture::new();
        let path: PathBuf = fixture.state.store().app_db_path().to_owned();
        let loop_handle = api::job_loop::spawn_job_loop(fixture.state.clone());
        assert!(!loop_handle.is_read_only());
        let previous = beat(&path);
        let outer = HeldWriter::acquire(&fixture.state);
        let refreshed_under_outer = changed(&path, previous, Duration::from_millis(500)).await;
        outer.finish();
        assert!(
            refreshed_under_outer,
            "heartbeat queued behind the outer Store"
        );
        let app = HeldAppWriter::acquire(&fixture.state);
        let previous = beat(&path);
        let escaped_app = changed(&path, previous, Duration::from_millis(180)).await;
        drop(app);
        assert!(!escaped_app, "heartbeat used another app writer connection");
        assert!(changed(&path, previous, Duration::from_secs(2)).await);
        assert!(
            !loop_handle.is_read_only(),
            "brief app contention must not lose the lease"
        );
        loop_handle.shutdown().await.unwrap();
    }
}
mod app_writer {
    use api::ApiState;
    use std::sync::mpsc;
    use std::time::Duration;

    /// Hold the real App writer on a dedicated thread.
    pub struct HeldAppWriter {
        release: Option<mpsc::Sender<()>>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl HeldAppWriter {
        pub fn acquire(state: &ApiState) -> Self {
            Self::acquire_db(state, store::Db::App)
        }

        pub fn acquire_db(state: &ApiState, db: store::Db) -> Self {
            let writers = state.store().writers();
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                writers
                    .with_writer(db, |_| {
                        entered_tx.send(()).unwrap();
                        // Disconnection also releases this lease during unwinding.
                        let _ = release_rx.recv_timeout(Duration::from_secs(5));
                        Ok(())
                    })
                    .unwrap();
            });
            entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            Self {
                release: Some(release_tx),
                worker: Some(worker),
            }
        }
    }

    impl Drop for HeldAppWriter {
        fn drop(&mut self) {
            self.release.take();
            if let Some(worker) = self.worker.take() {
                worker.join().unwrap();
            }
        }
    }
}
mod doubles {
    use api::catalog::Catalog;
    use api::password_login::PasswordEngine;
    use domain::{Media, MediaKind};
    use indexer::{FetchRequest, Fetcher, IndexerError};
    use media::CatalogHit;

    pub const PASSWORD: &str = "interactive-fixture-password";

    /// Keep password CPU scheduling deterministic; the Store still owns the real
    /// Argon2 credential row, final CAS, transaction and token issuance.
    pub struct ImmediatePassword;

    impl PasswordEngine for ImmediatePassword {
        fn verify(&self, password: &str, stored: &str) -> bool {
            password == PASSWORD && store::password::is_argon2_hash(stored)
        }
    }

    pub struct OfflineFetcher;

    impl Fetcher for OfflineFetcher {
        fn fetch(&self, _: &FetchRequest) -> Result<String, IndexerError> {
            Err(IndexerError::Fetch("offline interactive fixture".into()))
        }
    }

    /// Optional catalog enrichment finishes locally. This test isolates writer
    /// contention from the separate catalog latency fixes in Task12.1.
    pub struct OfflineCatalog;

    impl Catalog for OfflineCatalog {
        fn search_movie(&self, _: &str) -> Result<Vec<CatalogHit>, String> {
            Ok(Vec::new())
        }

        fn search_tv(&self, _: &str) -> Result<Vec<CatalogHit>, String> {
            Ok(Vec::new())
        }

        fn popular_movie(&self) -> Result<Vec<CatalogHit>, String> {
            Ok(Vec::new())
        }

        fn popular_tv(&self) -> Result<Vec<CatalogHit>, String> {
            Ok(Vec::new())
        }

        fn details(&self, _: MediaKind, _: &str) -> Result<Option<Media>, String> {
            Ok(None)
        }
    }
}
mod fixture {
    use api::password_login::PasswordLogin;
    use api::{ApiState, Store};
    use domain::{
        Coverage, FetchMode, FieldValue, Filter, FilterId, JobDefId, LibraryId, Media, MediaId,
        MediaKind, Subscribe, SubscribeId, User, UserId, UserRole,
    };
    use downloader::MemoryDownloader;
    use indexer::RegistrySnapshot;
    use std::sync::Arc;

    use super::doubles::{ImmediatePassword, OfflineCatalog, OfflineFetcher, PASSWORD};

    pub const MEMBER_TOKEN: &str = "interactive-member-fixture-token";

    pub struct Fixture {
        _dir: tempfile::TempDir,
        pub state: ApiState,
        pub user: UserId,
        pub library: LibraryId,
        pub item: String,
        pub subscribe: SubscribeId,
        pub job: JobDefId,
    }

    impl Fixture {
        pub fn new() -> Self {
            let dir = tempfile::tempdir_in("/tmp").unwrap();
            let store = Store::open(dir.path().join("data")).unwrap();
            let user = User {
                id: UserId::new(),
                login: "interactive-member".into(),
                enabled: true,
                role: UserRole::Member,
            };
            store.insert_user_with_password(&user, PASSWORD).unwrap();
            store.set_user_token(user.id, MEMBER_TOKEN).unwrap();
            let root = dir.path().join("tv");
            std::fs::create_dir_all(&root).unwrap();
            let library = store
                .create_library(
                    MediaKind::Tv,
                    "Interactive Library",
                    &[root.to_str().unwrap()],
                    "everyone",
                    true,
                    &[],
                )
                .unwrap()
                .id
                .parse()
                .unwrap();
            let media = seed_media(&store, &root);
            let subscribe = seed_subscribe(&store, user.id, media, library);
            let state = ApiState::new(
                store,
                "interactive-admin-fixture-token".into(),
                RegistrySnapshot::builtin().unwrap(),
                Arc::new(OfflineFetcher),
                Arc::new(MemoryDownloader::new(dir.path().join("stage"))),
            )
            .unwrap()
            .with_catalog(Arc::new(OfflineCatalog))
            .with_password_login(Arc::new(PasswordLogin::new(Arc::new(ImmediatePassword), 2)));
            let job = state
                .jobs
                .acquire()
                .unwrap()
                .ensure_def(jobs::NewDef {
                    kind: jobs::JobKind::SubscribeSearch,
                    scope: jobs::JobScope::Subscribe(subscribe),
                    name: "search interactive series".into(),
                    enabled: true,
                    schedule: None,
                    payload: serde_json::json!({"subscribe_id": subscribe.to_string()}).to_string(),
                    timeout_secs: None,
                    concurrency_key: None,
                })
                .unwrap()
                .id;
            Self {
                _dir: dir,
                state,
                user: user.id,
                library,
                item: domain::TypedItemId::Work(media).to_wire_string(),
                subscribe,
                job,
            }
        }
    }

    fn seed_media(store: &Store, root: &std::path::Path) -> MediaId {
        let media = Media {
            id: MediaId::new(),
            kind: MediaKind::Tv,
            title: "Interactive series".into(),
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
        let path = root.join("episode.mkv");
        std::fs::write(&path, b"finite local interactive fixture").unwrap();
        store::test_support::publish_fixture_file(
            store,
            &store::test_support::FixtureFile {
                media_id: media.id,
                path: path.display().to_string(),
                season: Some(1),
                episode: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        store
            .adopt_metadata(
                &domain::MetadataAdoption {
                    media_id: media.id,
                    scope: domain::EntityScope::Work,
                    locale: "zh-CN".into(),
                    source: "tmdb".into(),
                    provider_entity_id: "interactive-fixture".into(),
                    provider_work_id: "interactive-fixture".into(),
                    fetched_at: 1,
                    normalized: domain::NormalizedMetadata {
                        fields: domain::MetadataFields {
                            overview: FieldValue::Value("adopted interactive plot".into()),
                            ..Default::default()
                        },
                        field_origins: Default::default(),
                    },
                    expected_revision: Some(0),
                    preferences: domain::MetadataPreferences {
                        language_priority: vec!["zh-CN".into()],
                        cert_country_priority: Vec::new(),
                    },
                },
                1,
            )
            .unwrap();
        media.id
    }

    fn seed_subscribe(
        store: &Store,
        user: UserId,
        media: MediaId,
        library: LibraryId,
    ) -> SubscribeId {
        let filter = Filter::new(FilterId::new(), "Interactive filter", Vec::new());
        store.insert_filter(&filter).unwrap();
        let id = SubscribeId::new();
        store
            .insert_subscribe(&Subscribe {
                id,
                user_id: user,
                media_id: media,
                coverage: Coverage::Tv {
                    season: 1,
                    episode_from: 1,
                    episode_to: Some(1),
                },
                fetch_mode: FetchMode::Search,
                filter_id: filter.id,
                wash_cut: false,
                wash_cut_filter_id: None,
                keep_old_versions: false,
                full_season_pack: false,
                downloader_id: None,
                library_id: Some(library),
                tracking_state: "active".into(),
                follow_future: false,
                search_interval_secs: 1800,
            })
            .unwrap();
        id
    }
}
mod requests {
    use api::ApiState;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::{Duration, Instant};
    use tower::ServiceExt;

    use super::doubles::PASSWORD;

    pub fn get(uri: &str, token: &str) -> Request<Body> {
        Request::get(uri)
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap()
    }

    pub fn login() -> Request<Body> {
        Request::post("/api/v1/auth/login")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"username": "interactive-member", "password": PASSWORD}).to_string(),
            ))
            .unwrap()
    }

    pub struct Response {
        pub status: StatusCode,
        pub elapsed: Duration,
        pub body: Value,
    }

    pub async fn exchange(app: axum::Router, request: Request<Body>, started: Instant) -> Response {
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        Response {
            status,
            elapsed: started.elapsed(),
            body: serde_json::from_slice(&bytes).unwrap(),
        }
    }

    /// The real outer writer is held for three seconds, even on an assertion path.
    /// No early-release channel can accidentally let a request satisfy the test.
    pub struct HeldWriter {
        held: Arc<AtomicBool>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl HeldWriter {
        pub fn acquire(state: &ApiState) -> Self {
            let writer = state.store();
            let held = Arc::new(AtomicBool::new(false));
            let marker = held.clone();
            let (ready_tx, ready_rx) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                let guard =
                    crate::writer_hold::WriterHold::acquire(writer.clone(), store::Db::Library);
                marker.store(true, Ordering::SeqCst);
                ready_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_secs(3));
                marker.store(false, Ordering::SeqCst);
                drop(guard);
            });
            ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            Self {
                held,
                worker: Some(worker),
            }
        }

        pub fn is_held(&self) -> bool {
            self.held.load(Ordering::SeqCst)
        }

        pub fn finish(mut self) {
            self.worker.take().unwrap().join().unwrap();
        }
    }

    impl Drop for HeldWriter {
        fn drop(&mut self) {
            if let Some(worker) = self.worker.take() {
                worker.join().unwrap();
            }
        }
    }
}

use axum::http::StatusCode;
use fixture::{Fixture, MEMBER_TOKEN};
use requests::{HeldWriter, exchange, get, login};
use std::time::{Duration, Instant};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interactive_reads_succeed_while_writer_is_held() {
    let fixture = Fixture::new();
    let app = api::router(fixture.state.clone());
    let held = HeldWriter::acquire(&fixture.state);
    let started = Instant::now();
    // Spawn every request before awaiting any result. The shared start also counts
    // scheduling delays; a task starting after the batch cannot get a fresh budget.
    let login = tokio::spawn(exchange(app.clone(), login(), started));
    let views = tokio::spawn(exchange(
        app.clone(),
        get(&format!("/Users/{}/Views", fixture.user), MEMBER_TOKEN),
        started,
    ));
    let item = tokio::spawn(exchange(
        app.clone(),
        get(
            &format!("/Users/{}/Items/{}", fixture.user, fixture.item),
            MEMBER_TOKEN,
        ),
        started,
    ));
    let jobs = tokio::spawn(exchange(
        app.clone(),
        get("/api/v1/jobs", MEMBER_TOKEN),
        started,
    ));
    let subscriptions = tokio::spawn(exchange(
        app.clone(),
        get("/api/v1/subscriptions", MEMBER_TOKEN),
        started,
    ));
    let (login, views, item, jobs, subscriptions) =
        tokio::join!(login, views, item, jobs, subscriptions);
    let results = [
        ("login", login.unwrap()),
        ("views", views.unwrap()),
        ("item", item.unwrap()),
        ("jobs", jobs.unwrap()),
        ("subscriptions", subscriptions.unwrap()),
    ];
    let all_timely = results
        .iter()
        .all(|(_, response)| response.elapsed < Duration::from_secs(1));
    // A real second HTTP request must see the committed token while the original
    // outer Store is still held. No token value or response body enters diagnostics.
    let authenticated = if all_timely && results[0].1.status == StatusCode::OK && held.is_held() {
        let token = results[0].1.body["data"]["token"].as_str().unwrap();
        assert!(token != MEMBER_TOKEN, "login must issue a new session");
        Some(exchange(app, get("/api/v1/auth/me", token), Instant::now()).await)
    } else {
        None
    };
    held.finish();
    for (name, response) in &results {
        assert!(
            response.elapsed < Duration::from_secs(1),
            "{name} waited for the three-second writer batch: {:?} ({})",
            response.elapsed,
            response.status
        );
        assert_eq!(response.status, StatusCode::OK, "{name}");
    }
    let authenticated = authenticated.expect("login token must be usable during the writer batch");
    assert_eq!(authenticated.status, StatusCode::OK);
    assert!(authenticated.elapsed < Duration::from_secs(1));
    assert_eq!(authenticated.body["data"]["id"], fixture.user.to_string());
    assert!(
        results[1].1.body["Items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| {
                row["Id"] == fixture.library.to_string() && row["Name"] == "Interactive Library"
            })
    );
    assert_eq!(results[2].1.body["Id"], fixture.item);
    assert_eq!(results[2].1.body["Overview"], "adopted interactive plot");
    assert!(
        results[3].1.body["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| { row["id"] == fixture.job.to_string() })
    );
    let subscriptions = results[4].1.body["data"].as_array().unwrap();
    assert_eq!(subscriptions.len(), 1);
    assert_eq!(subscriptions[0]["id"], fixture.subscribe.to_string());
    assert_eq!(subscriptions[0]["media"]["title"], "Interactive series");
}
