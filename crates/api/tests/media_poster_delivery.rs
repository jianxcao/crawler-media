//! Public HTTP delivery must return a completed image or a final bounded error.
mod admission {
    use super::*;

    #[test]
    fn direct_media_poster_get_obeys_the_same_unique_admission_window() {
        let source = FiniteSource::new(true, Duration::ZERO, Outcome::Image);
        let fixture = Fixture::new(source.clone(), Duration::from_millis(500), 34);
        runtime().block_on(async {
            let _release = source.release_on_drop();
            let shared_id = fixture.ids[0];
            let service = fixture.service.clone();
            let shared_leader = tokio::spawn(async move { service.get(shared_id).await });
            // Make the shared flight a real, gated worker, not an arbitrary
            // request that might be queued behind the other unique keys.
            until("the shared key has entered the upstream worker", || {
                source.active.load(Ordering::SeqCst) == 1
            })
            .await;
            let mut leaders = vec![shared_leader];
            leaders.extend(fixture.ids[1..32].iter().map(|id| {
                let service = fixture.service.clone();
                let id = *id;
                tokio::spawn(async move { service.get(id).await })
            }));
            until("the shared unique admission window is full", || {
                fixture.service.resource_counts().registry_entries == 32
            })
            .await;
            until("all upstream slots remain held by real workers", || {
                source.active.load(Ordering::SeqCst) == 4
            })
            .await;
            let service = fixture.service.clone();
            let follower = tokio::spawn(async move { service.get(shared_id).await });
            until("an existing key can still join at capacity", || {
                assert!(
                    !follower.is_finished(),
                    "the follower completed before it joined the gated shared flight"
                );
                fixture.service.inflight_waiters(shared_id) == 2
            })
            .await;
            let rejected = tokio::time::timeout(
                Duration::from_millis(100),
                fixture.service.get(fixture.ids[32]),
            )
            .await;
            let admitted = fixture.service.resource_counts().registry_entries;
            let actual_peak = source.peak.load(Ordering::SeqCst);
            source.release();
            for leader in leaders {
                let result = leader.await.unwrap();
                assert!(result.is_ok() || matches!(result, Err(PosterError::Timeout)));
            }
            let joined = follower.await.unwrap();
            fixture.drained().await;
            assert!(
                matches!(rejected, Ok(Err(PosterError::Busy))),
                "a new unique key must fail promptly while existing fills retain capacity: {rejected:?}"
            );
            assert!(admitted <= 32, "get bypassed the shared window: {admitted}");
            assert!(actual_peak <= 4);
            assert_eq!(joined.unwrap().bytes.as_ref(), IMAGE);
            image(get(fixture.app(), fixture.ids[33]).await).await;
            fixture.drained().await;
        });
    }
}
#[path = "support/cache_read_fifo.rs"]
mod cache_read_fifo;
mod support {
    use api::catalog::Catalog;
    use api::media_posters::PosterError;
    use api::media_posters::http::ImageFetcher;
    use api::media_posters::service::MediaPosterService;
    use api::{ApiState, Store};
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use domain::{Media, MediaId, MediaKind};
    use downloader::MemoryDownloader;
    use indexer::{FetchRequest, Fetcher, IndexerError, RegistrySnapshot};
    use media::CatalogHit;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};
    use tower::ServiceExt;

    pub const IMAGE: &[u8] = &[0x89, b'P', b'N', b'G', 13, 10, 26, 10];

    #[derive(Clone, Copy)]
    pub enum Outcome {
        Image,
        Timeout,
        Upstream,
        Invalid,
    }

    pub struct FiniteSource {
        gate: (Mutex<bool>, Condvar),
        delay: Mutex<Duration>,
        outcome: Mutex<Outcome>,
        pub active: AtomicUsize,
        pub peak: AtomicUsize,
        pub calls: AtomicUsize,
    }
    impl FiniteSource {
        pub fn new(gated: bool, delay: Duration, outcome: Outcome) -> Arc<Self> {
            Arc::new(Self {
                gate: (Mutex::new(!gated), Condvar::new()),
                delay: Mutex::new(delay),
                outcome: Mutex::new(outcome),
                active: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
                calls: AtomicUsize::new(0),
            })
        }
        pub fn release(&self) {
            *self.gate.0.lock().unwrap() = true;
            self.gate.1.notify_all();
        }
        pub fn succeed(&self) {
            *self.outcome.lock().unwrap() = Outcome::Image;
            *self.delay.lock().unwrap() = Duration::ZERO;
        }
        pub fn release_on_drop(self: &Arc<Self>) -> ReleaseSource {
            ReleaseSource(self.clone())
        }
    }
    pub struct ReleaseSource(Arc<FiniteSource>);
    impl Drop for ReleaseSource {
        fn drop(&mut self) {
            self.0.release();
        }
    }
    struct Active<'a>(&'a AtomicUsize);
    impl Drop for Active<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    impl ImageFetcher for FiniteSource {
        fn fetch(&self, _: &str) -> Result<(String, Vec<u8>), PosterError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(active, Ordering::SeqCst);
            let _active = Active(&self.active);
            let (gate, changed) = &self.gate;
            let (released, timeout) = changed
                .wait_timeout_while(gate.lock().unwrap(), Duration::from_secs(2), |open| !*open)
                .unwrap();
            if timeout.timed_out() && !*released {
                return Err(PosterError::Timeout);
            }
            drop(released);
            let delay = *self.delay.lock().unwrap();
            std::thread::sleep(delay);
            match *self.outcome.lock().unwrap() {
                Outcome::Image => Ok(("image/png".into(), IMAGE.to_vec())),
                Outcome::Timeout => Err(PosterError::Timeout),
                Outcome::Upstream => Err(PosterError::Upstream("finite source unavailable".into())),
                Outcome::Invalid => Err(PosterError::InvalidImage),
            }
        }
    }

    struct FiniteCatalog;
    impl Catalog for FiniteCatalog {
        fn search_movie(&self, _: &str) -> Result<Vec<CatalogHit>, String> {
            Ok(vec![])
        }
        fn search_tv(&self, _: &str) -> Result<Vec<CatalogHit>, String> {
            Ok(vec![])
        }
        fn popular_movie(&self) -> Result<Vec<CatalogHit>, String> {
            Ok(vec![])
        }
        fn popular_tv(&self) -> Result<Vec<CatalogHit>, String> {
            Ok(vec![])
        }
        fn details(&self, _: MediaKind, _: &str) -> Result<Option<Media>, String> {
            Ok(None)
        }
        fn poster_url(&self, _: MediaKind, id: &str) -> Result<Option<String>, String> {
            Ok(Some(format!("https://image.tmdb.org/t/p/w500/{id}.png")))
        }
    }
    struct Offline;
    impl Fetcher for Offline {
        fn fetch(&self, _: &FetchRequest) -> Result<String, IndexerError> {
            Err(IndexerError::Fetch("offline fixture".into()))
        }
    }

    /// Only occupies ApiState while the original service is moved and reconfigured.
    struct DetachedPosterSource;
    #[async_trait::async_trait]
    impl api::media_posters::MediaPosterSource for DetachedPosterSource {
        async fn cached(
            &self,
            _: MediaId,
        ) -> Result<Option<api::media_posters::PosterBytes>, PosterError> {
            unreachable!("no request during fixture reconfiguration")
        }
        async fn get(&self, _: MediaId) -> Result<api::media_posters::PosterBytes, PosterError> {
            unreachable!("no request during fixture reconfiguration")
        }
    }

    pub struct Fixture {
        _temp: tempfile::TempDir,
        pub state: ApiState,
        pub service: Arc<MediaPosterService>,
        pub ids: Vec<MediaId>,
    }
    impl Fixture {
        /// Called before entering the runtime so unrelated manager loops never start.
        pub fn new(source: Arc<FiniteSource>, wait: Duration, count: usize) -> Self {
            let temp = tempfile::tempdir_in("/tmp").unwrap();
            let store = Store::open(temp.path().join("data")).unwrap();
            let ids = (0..count)
                .map(|n| {
                    let id = MediaId::new();
                    store
                        .insert_media(&Media {
                            id,
                            kind: MediaKind::Movie,
                            title: format!("Finite poster {n}"),
                            year: None,
                            original_title: None,
                            aliases: vec![],
                            tmdb_id: Some(format!("finite-{n}")),
                            douban_id: None,
                            tvdb_id: None,
                            bangumi_id: None,
                            anilist_id: None,
                        })
                        .unwrap();
                    id
                })
                .collect();
            let state = ApiState::new(
                store,
                "local-fixture".into(),
                RegistrySnapshot::builtin().unwrap(),
                Arc::new(Offline),
                Arc::new(MemoryDownloader::new(temp.path().join("downloads"))),
            )
            .unwrap();
            let service = Arc::new(
                MediaPosterService::with_custom_fetcher(
                    state.store(),
                    Arc::new(FiniteCatalog),
                    temp.path().join("posters"),
                    source.clone(),
                )
                .with_wait_deadline(wait),
            );
            let state = state.with_media_posters(service.clone());
            Self {
                _temp: temp,
                state,
                service,
                ids,
            }
        }
        /// Move the same drained service, retaining its semaphore, flights and caches.
        pub fn with_wait_deadline(self, wait: Duration) -> Self {
            let Self {
                _temp,
                state,
                service,
                ids,
            } = self;
            let state = state.with_media_posters(Arc::new(DetachedPosterSource));
            let service = match Arc::try_unwrap(service) {
                Ok(service) => Arc::new(service.with_wait_deadline(wait)),
                Err(_) => {
                    panic!("poster fixture must drain all service owners before reconfiguration")
                }
            };
            let state = state.with_media_posters(service.clone());
            Self {
                _temp,
                state,
                service,
                ids,
            }
        }

        pub fn app(&self) -> axum::Router {
            api::router(self.state.clone())
        }
        pub fn cache_path(&self, index: usize) -> std::path::PathBuf {
            self._temp
                .path()
                .join("posters")
                .join(format!("{}.img", self.ids[index]))
        }
        pub async fn drained(&self) {
            until("poster workers and observers drain", || {
                let counts = self.service.resource_counts();
                counts.active_workers == 0
                    && counts.registry_entries == 0
                    && self
                        .ids
                        .iter()
                        .all(|id| self.service.inflight_waiters(*id) == 0)
            })
            .await;
        }
    }
    pub fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    }
    pub fn request(id: MediaId) -> Request<Body> {
        Request::get(format!("/api/v1/media/{id}/poster"))
            .body(Body::empty())
            .unwrap()
    }
    pub async fn image(response: axum::response::Response) {
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "image/png");
        assert_eq!(response.headers()["cache-control"], "public, max-age=86400");
        assert_eq!(
            to_bytes(response.into_body(), 1024).await.unwrap().as_ref(),
            IMAGE
        );
    }
    pub async fn get(app: axum::Router, id: MediaId) -> axum::response::Response {
        tokio::time::timeout(Duration::from_secs(1), app.oneshot(request(id)))
            .await
            .expect("finite image response must finish")
            .unwrap()
    }
    pub async fn until(label: &str, ready: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(1);
        while !ready() {
            assert!(Instant::now() < deadline, "{label}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}
use api::media_posters::{MediaPosterSource, PosterError};
use axum::body::to_bytes;
use axum::http::{Request, StatusCode};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use support::*;
use tower::ServiceExt;

#[test]
fn earlier_poster_observer_keeps_original_deadline_when_joining_later_fill() {
    let source = FiniteSource::new(true, Duration::ZERO, Outcome::Image);
    let fixture = Fixture::new(source.clone(), Duration::from_millis(600), 1);
    let (cache_read, entered) = cache_read_fifo::CacheReadPause::new(&fixture.cache_path(0));
    runtime().block_on(async {
        let _release = source.release_on_drop();
        let started = Instant::now();
        let earlier = tokio::spawn(get(fixture.app(), fixture.ids[0]));
        entered.await.unwrap();
        tokio::time::sleep(Duration::from_millis(250)).await;
        let later = tokio::spawn(get(fixture.app(), fixture.ids[0]));
        until("later observer starts the real shared source", || {
            source.active.load(Ordering::SeqCst) == 1
        })
        .await;
        cache_read.finish();
        until("both HTTP observers joined the shared fill", || {
            fixture.service.inflight_waiters(fixture.ids[0]) == 2
        })
        .await;
        let earlier_result = tokio::time::timeout_at(
            tokio::time::Instant::from_std(started + Duration::from_millis(725)),
            earlier,
        )
        .await;
        let active = source.active.load(Ordering::SeqCst);
        let later_pending = !later.is_finished();
        source.release();
        let later_response = later.await.unwrap();
        fixture.drained().await;
        let earlier_response = earlier_result
            .expect("joining a later flight must not extend the earlier HTTP deadline")
            .unwrap();
        assert_eq!(earlier_response.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(
            active, 1,
            "an observer deadline cannot release a real worker"
        );
        assert!(
            later_pending,
            "the later observer must retain its own budget"
        );
        image(later_response).await;
    });
}

#[test]
fn media_poster_cold_fill_returns_image_without_warming_503() {
    let fixture = Fixture::new(
        FiniteSource::new(false, Duration::from_millis(250), Outcome::Image),
        Duration::from_secs(1),
        1,
    );
    runtime().block_on(async {
        let response = get(fixture.app(), fixture.ids[0]).await;
        let etag = response.headers().get("etag").cloned();
        image(response).await;
        let etag = etag.expect("completed cold images need conditional validators");
        image(get(fixture.app(), fixture.ids[0]).await).await;
        let response = fixture
            .app()
            .oneshot(
                Request::get(format!("/api/v1/media/{}/poster", fixture.ids[0]))
                    .header("if-none-match", etag)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert!(
            to_bytes(response.into_body(), 1024)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            get(fixture.app(), domain::MediaId::new()).await.status(),
            StatusCode::NOT_FOUND
        );
        fixture.drained().await;
    });
}

#[test]
fn media_poster_concurrent_cold_requests_share_fill() {
    let source = FiniteSource::new(true, Duration::ZERO, Outcome::Image);
    let fixture = Fixture::new(source.clone(), Duration::from_secs(1), 1);
    runtime().block_on(async {
        let _release = source.release_on_drop();
        let handles: Vec<_> = (0..8)
            .map(|_| tokio::spawn(get(fixture.app(), fixture.ids[0])))
            .collect();
        until("one real upstream worker starts", || {
            source.active.load(Ordering::SeqCst) == 1
        })
        .await;
        tokio::time::sleep(Duration::from_millis(25)).await;
        let pending = handles.iter().all(|task| !task.is_finished());
        let live = fixture.service.resource_counts();
        source.release();
        let mut responses = Vec::new();
        for task in handles {
            responses.push(task.await.unwrap());
        }
        fixture.drained().await;
        assert!(
            pending,
            "cold observers must await the shared terminal result"
        );
        assert_eq!(live.registry_entries, 1);
        assert_eq!(source.peak.load(Ordering::SeqCst), 1);
        for response in responses {
            image(response).await;
        }
    });
}

#[test]
fn media_poster_stalled_source_releases_waiters_at_deadline() {
    let source = FiniteSource::new(false, Duration::from_millis(180), Outcome::Timeout);
    let fixture = Fixture::new(source.clone(), Duration::from_millis(70), 2);
    runtime().block_on(async {
        let started = Instant::now();
        let response = get(fixture.app(), fixture.ids[0]).await;
        let status = response.status();
        let cache_control = response.headers().get("cache-control").cloned();
        let elapsed = started.elapsed();
        fixture.drained().await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(cache_control.unwrap(), "no-store");
        assert!(elapsed < Duration::from_millis(400));
        assert_eq!(source.active.load(Ordering::SeqCst), 0);
        let resources = fixture.service.resource_counts();
        // The 70ms observer deadline was checked above. Recovery tests that the
        // same real window is usable again, including a durable disk cache write.
        let fixture = fixture.with_wait_deadline(Duration::from_secs(1));
        assert_eq!(fixture.service.resource_counts(), resources);
        source.succeed();
        let previous_calls = source.calls.load(Ordering::SeqCst);
        let recovery_started = Instant::now();
        let recovery = get(fixture.app(), fixture.ids[1]).await;
        let recovery_elapsed = recovery_started.elapsed();
        if recovery.status() != StatusCode::OK {
            let status = recovery.status();
            let counts = fixture.service.resource_counts();
            let calls_at_response = source.calls.load(Ordering::SeqCst);
            let active_at_response = source.active.load(Ordering::SeqCst);
            let cache_at_response = fixture.cache_path(1).is_file();
            let body = to_bytes(recovery.into_body(), 1024).await.unwrap();
            fixture.drained().await;
            panic!(
                "poster recovery expected 200, got {status}; elapsed={recovery_elapsed:?}; \
                 source_calls_before={previous_calls}, at_response={calls_at_response}, after_drain={}; \
                 active_at_response={active_at_response}, peak={}; \
                 workers_at_response={}, registry_at_response={}; \
                 cache_at_response={cache_at_response}, cache_after_drain={}; body={}",
                source.calls.load(Ordering::SeqCst),
                source.peak.load(Ordering::SeqCst),
                counts.active_workers,
                counts.registry_entries,
                fixture.cache_path(1).is_file(),
                String::from_utf8_lossy(&body),
            );
        }
        image(recovery).await;
        fixture.drained().await;
    });
}

#[test]
fn media_poster_preserves_actual_upstream_failure() {
    for outcome in [Outcome::Upstream, Outcome::Invalid] {
        let fixture = Fixture::new(
            FiniteSource::new(false, Duration::ZERO, outcome),
            Duration::from_secs(1),
            1,
        );
        runtime().block_on(async {
            let response = get(fixture.app(), fixture.ids[0]).await;
            let status = response.status();
            let headers = response.headers().clone();
            fixture.drained().await;
            assert_eq!(status, StatusCode::BAD_GATEWAY);
            assert_eq!(headers["cache-control"], "no-store");
            assert!(!headers.contains_key("retry-after"));
        });
    }
}

#[test]
fn cancelled_media_poster_observer_does_not_cancel_shared_fill() {
    let source = FiniteSource::new(true, Duration::ZERO, Outcome::Image);
    let fixture = Fixture::new(source.clone(), Duration::from_secs(1), 1);
    runtime().block_on(async {
        let _release = source.release_on_drop();
        let leader = tokio::spawn(get(fixture.app(), fixture.ids[0]));
        until("upstream started", || {
            source.active.load(Ordering::SeqCst) == 1
        })
        .await;
        let follower = tokio::spawn(get(fixture.app(), fixture.ids[0]));
        tokio::time::sleep(Duration::from_millis(25)).await;
        leader.abort();
        let _ = leader.await;
        let active_after_cancel = source.active.load(Ordering::SeqCst);
        source.release();
        let response = follower.await.unwrap();
        fixture.drained().await;
        assert_eq!(
            active_after_cancel, 1,
            "real worker retains its permit after one observer leaves"
        );
        assert_eq!(source.peak.load(Ordering::SeqCst), 1);
        image(response).await;
    });
}

#[test]
fn queued_media_poster_deadline_prevents_a_late_fill() {
    let source = FiniteSource::new(true, Duration::ZERO, Outcome::Image);
    let fixture = Fixture::new(source.clone(), Duration::from_millis(80), 5);
    runtime().block_on(async {
        let _release = source.release_on_drop();
        let workers: Vec<_> = fixture.ids[..4]
            .iter()
            .map(|id| {
                let service = fixture.service.clone();
                let id = *id;
                tokio::spawn(async move { service.get(id).await })
            })
            .collect();
        until("four real workers occupy upstream capacity", || {
            source.active.load(Ordering::SeqCst) == 4
        })
        .await;
        let response = get(fixture.app(), fixture.ids[4]).await;
        let status = response.status();
        let still_active = source.active.load(Ordering::SeqCst);
        source.release();
        for worker in workers {
            let outcome = worker.await.unwrap();
            assert!(outcome.is_ok() || matches!(outcome, Err(PosterError::Timeout)));
        }
        fixture.drained().await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(
            still_active, 4,
            "observer timeout must not release an actual worker's slot"
        );
        assert_eq!(source.peak.load(Ordering::SeqCst), 4);
        assert!(
            fixture
                .service
                .cached(fixture.ids[4])
                .await
                .unwrap()
                .is_none(),
            "an expired queued request must never perform a late source fetch/cache publication"
        );
    });
}
