//! Bounded chapter frame dispatch: 200 episodes must never run more than two
//! renderers, never hold more than 64 claimed IDs in memory, and never lose a
//! durable obligation. The runner is a gated fake; no ffmpeg process starts.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use api::Store;
use api::chapter_frame_service::{
    ChapterFrameRenderResult, ChapterFrameRequest, ChapterFrameRunner, ChapterFrameService,
    ChapterFrameStaged, DISPATCH_WINDOW, MAX_CHAPTER_PROCESSES, chapter_frame_artifact_path,
};
use api::library_lifecycle::LibraryWorkRegistry;
use domain::{Confidence, LedgerId, LibraryFile, Media, MediaId, MediaKind, QualitySource};
use library::WorkControl;
use store::test_support::{FixtureFile, publish_fixture_file};

const FILES: usize = 200;
const TARGETS: [(i64, i64); 2] = [(0, 60_000), (60_000, 120_000)];

struct Gate {
    state: Mutex<(usize, bool)>,
    changed: Condvar,
}

impl Gate {
    fn new() -> Self {
        Self {
            state: Mutex::new((0, false)),
            changed: Condvar::new(),
        }
    }

    fn enter(&self) {
        let mut state = self.state.lock();
        state.0 += 1;
        self.changed.notify_all();
        self.changed.wait_while_for(
            &mut state,
            |state| !state.1,
            std::time::Duration::from_secs(30),
        );
        let released = state.1;
        drop(state);
        assert!(released, "test must release the chapter frame gate");
    }

    fn entered(&self) -> usize {
        self.state.lock().0
    }

    fn release(&self) {
        self.state.lock().1 = true;
        self.changed.notify_all();
    }
}

struct FakeRunner {
    gate: Arc<Gate>,
    active: AtomicUsize,
    max_active: AtomicUsize,
}

impl FakeRunner {
    fn new(gate: Arc<Gate>) -> Self {
        Self {
            gate,
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
        }
    }

    fn max_active(&self) -> usize {
        self.max_active.load(Ordering::SeqCst)
    }
}

impl ChapterFrameRunner for FakeRunner {
    fn render(
        &self,
        request: &ChapterFrameRequest,
        _control: &WorkControl,
    ) -> Result<Vec<ChapterFrameRenderResult>, String> {
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(active, Ordering::SeqCst);
        self.gate.enter();
        let mut staged = Vec::new();
        for &(index, ref artifact) in &request.candidates {
            let target =
                chapter_frame_artifact_path(&request.video, &request.generation, index, artifact);
            let staged_path = request
                .video
                .with_file_name(format!(".chapter-fake-{}-{index}.jpg", request.file_id));
            write_frame(&staged_path);
            staged.push(ChapterFrameRenderResult {
                index,
                staged: Ok(ChapterFrameStaged {
                    staged: staged_path,
                    target,
                }),
            });
        }
        self.active.fetch_sub(1, Ordering::SeqCst);
        Ok(staged)
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    store: Arc<Store>,
    registry: Arc<LibraryWorkRegistry>,
    runner: Arc<FakeRunner>,
    gate: Arc<Gate>,
    service: Arc<ChapterFrameService>,
    rows: Vec<LibraryFile>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // A failed assertion must not leave gated blocking renderers parked:
        // tokio's blocking pool would keep the test process alive on teardown.
        self.gate.release();
    }
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("data")).unwrap();
        let root = temp.path().join("shows");
        std::fs::create_dir_all(&root).unwrap();
        let library = store
            .create_library(
                MediaKind::Tv,
                "Shows",
                &[root.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        store
            .set_library_switch_settings(&library.id, None, None, Some(true), None, None)
            .unwrap();
        let media_id = MediaId::new();
        store
            .insert_media(&Media {
                id: media_id,
                kind: MediaKind::Tv,
                title: "Batch".into(),
                year: None,
                original_title: None,
                aliases: Vec::new(),
                tmdb_id: None,
                douban_id: None,
                tvdb_id: None,
                bangumi_id: None,
                anilist_id: None,
            })
            .unwrap();
        let mut rows = Vec::with_capacity(FILES);
        for index in 0..FILES {
            let path = root.join(format!("Batch.S01E{:03}.mkv", index + 1));
            std::fs::write(&path, b"fixture").unwrap();
            let file_id = LedgerId::new();
            let spec = FixtureFile {
                file_id: Some(file_id),
                media_id,
                path: path.display().to_string(),
                season: Some(1),
                episode: Some(index as u32 + 1),
                resolution: None,
                codec: None,
                hdr: None,
                quality_source: QualitySource::Release,
                confidence: Confidence::High,
                filter_score: None,
                ..Default::default()
            };
            let published = publish_fixture_file(&store, &spec).unwrap();
            rows.push(published);
        }

        let store = Arc::new(store);
        let registry = Arc::new(LibraryWorkRegistry::default());
        let gate = Arc::new(Gate::new());
        let runner = Arc::new(FakeRunner::new(gate.clone()));
        let service = Arc::new(ChapterFrameService::with_runner(
            store.clone(),
            registry.clone(),
            runner.clone(),
        ));
        Self {
            _temp: temp,
            store,
            registry,
            runner,
            gate,
            service,
            rows,
        }
    }

    fn enqueue_all(&self) -> usize {
        self.rows
            .iter()
            .filter(|file| {
                self.service
                    .enqueue_ledger(&file.file_id.to_string(), TARGETS.to_vec())
                    .unwrap()
            })
            .count()
    }

    fn counts(&self) -> store::ChapterFrameTaskCounts {
        self.store.as_ref().chapter_frame_task_counts().unwrap()
    }

    fn durable_total(&self) -> usize {
        let counts = self.counts();
        counts.queued + counts.running + counts.terminal()
    }

    fn published_frames(&self, file: &LibraryFile) -> usize {
        self.store
            .current_chapter_frame_task(file.file_id)
            .unwrap()
            .map_or(0, |snapshot| {
                snapshot
                    .targets
                    .iter()
                    .filter(|target| {
                        target.published.as_ref().is_some_and(|artifact| {
                            chapter_frame_artifact_path(
                                &file.path,
                                &snapshot.status.generation,
                                target.index,
                                artifact,
                            )
                            .exists()
                        })
                    })
                    .count()
            })
    }

    async fn wait_entered(&self, expected: usize) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.runner.gate.entered() < expected {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("fake renderer did not reach the gate");
    }

    async fn drain(&self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            assert!(
                self.service.pending_memory() <= DISPATCH_WINDOW,
                "in-memory window exceeded: {}",
                self.service.pending_memory()
            );
            assert!(
                self.runner.max_active() <= MAX_CHAPTER_PROCESSES,
                "renderer concurrency exceeded: {}",
                self.runner.max_active()
            );
            let counts = self.counts();
            if counts.queued == 0 && counts.running == 0 {
                return;
            }
            self.service.dispatch_once().await.unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
            assert!(Instant::now() < deadline, "chapter batch did not drain");
        }
    }
}

#[tokio::test]
async fn chapter_batch_keeps_process_and_queue_limits() {
    // The plan pins the production numbers; asserting the constants keeps a
    // later "temporary" widening from silently passing the behavioral checks.
    assert_eq!(
        MAX_CHAPTER_PROCESSES, 2,
        "chapter process bound must stay 2"
    );
    assert_eq!(DISPATCH_WINDOW, 64, "chapter dispatch window must stay 64");
    let fixture = Fixture::new();
    assert_eq!(fixture.enqueue_all(), FILES);
    fixture.service.start();
    fixture.wait_entered(MAX_CHAPTER_PROCESSES).await;

    assert!(fixture.runner.max_active() <= 2);
    assert!(fixture.service.pending_memory() <= 64);

    fixture.runner.gate.release();
    fixture.drain().await;

    let counts = fixture.counts();
    assert_eq!(counts.completed, FILES);
    assert_eq!(counts.failed, 0);
    assert_eq!(fixture.durable_total(), FILES);
    assert!(fixture.runner.max_active() <= 2);
    // Terminal DB rows precede the dispatcher's in-memory metrics. Join it before
    // inspecting those metrics so the assertion cannot race a completed publish.
    let _ = fixture.service.shutdown().await;
    assert!(fixture.service.published_images() >= FILES * TARGETS.len());
}

#[tokio::test]
async fn chapter_capacity_defers_without_losing_requests() {
    assert_eq!(
        MAX_CHAPTER_PROCESSES, 2,
        "chapter process bound must stay 2"
    );
    assert_eq!(DISPATCH_WINDOW, 64, "chapter dispatch window must stay 64");
    let fixture = Fixture::new();
    assert_eq!(fixture.enqueue_all(), FILES);
    fixture.service.start();
    fixture.wait_entered(MAX_CHAPTER_PROCESSES).await;

    // The window is full: the rest stays `queued` in SQLite.
    let gated = fixture.counts();
    assert_eq!(gated.running, 64);
    assert_eq!(gated.queued, FILES - 64);
    assert_eq!(fixture.service.pending_memory(), 64);
    assert_eq!(fixture.durable_total(), FILES);

    // Extra dispatches while full must not widen the window or lose rows.
    for _ in 0..3 {
        assert_eq!(fixture.service.dispatch_once().await.unwrap(), 0);
        assert!(fixture.service.pending_memory() <= 64);
        assert_eq!(fixture.durable_total(), FILES);
    }

    fixture.runner.gate.release();
    fixture.drain().await;

    let counts = fixture.counts();
    assert_eq!(counts.queued + counts.running + counts.completed, FILES);
    assert_eq!(counts.completed, FILES);
    assert!(fixture.runner.max_active() <= 2);
    let _ = fixture.service.shutdown().await;
}

#[tokio::test]
async fn superseded_source_publishes_no_late_frames() {
    let fixture = Fixture::new();
    assert_eq!(fixture.enqueue_all(), FILES);
    // Replace the first episode after enqueue: its captured source version is
    // now stale, so the late frames must be discarded, not written.
    std::fs::write(&fixture.rows[0].path, b"replaced-fixture-bytes").unwrap();

    fixture.service.start();
    fixture.wait_entered(MAX_CHAPTER_PROCESSES).await;
    fixture.runner.gate.release();
    fixture.drain().await;

    let old_version_published_images = fixture.published_frames(&fixture.rows[0]);
    assert_eq!(old_version_published_images, 0);
    assert_eq!(fixture.counts().completed, FILES - 1);
    assert_eq!(fixture.counts().failed, 1);
    assert_eq!(fixture.durable_total(), FILES);
    assert!(
        !std::fs::read_dir(
            std::path::Path::new(&fixture.rows[0].path)
                .parent()
                .unwrap()
        )
        .unwrap()
        .any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".chapter-fake-"))
    );
    let _ = fixture.service.shutdown().await;
}

#[tokio::test]
async fn obligations_wait_durably_without_a_runtime() {
    let fixture = Fixture::new();
    assert_eq!(fixture.enqueue_all(), FILES);

    // `start()` on a thread without a Tokio runtime must persist-only: no
    // worker is spawned and no row leaves `queued`.
    let service = fixture.service.clone();
    std::thread::spawn(move || service.start())
        .join()
        .expect("runtime-less start must return");
    let counts = fixture.counts();
    assert_eq!(counts.queued, FILES);
    assert_eq!(counts.running, 0);
    assert_eq!(fixture.service.pending_memory(), 0);
    assert_eq!(fixture.service.published_images(), 0);
    assert_eq!(fixture.durable_total(), FILES);
}

#[tokio::test]
async fn empty_targets_supersede_the_obligation_without_queueing_work() {
    let fixture = Fixture::new();
    let file = &fixture.rows[0];
    assert!(
        !fixture
            .service
            .enqueue_ledger(&file.file_id.to_string(), vec![])
            .unwrap()
    );
    assert_eq!(fixture.durable_total(), 0);
    assert!(
        fixture
            .service
            .enqueue_ledger(&file.file_id.to_string(), TARGETS.to_vec())
            .unwrap()
    );
    assert!(
        !fixture
            .service
            .enqueue_ledger(&file.file_id.to_string(), vec![])
            .unwrap()
    );
    assert_eq!(fixture.counts().queued, 0);
    assert_eq!(fixture.counts().superseded, 1);
    assert_eq!(fixture.service.pending_memory(), 0);
}

struct PanicRunner;

impl ChapterFrameRunner for PanicRunner {
    fn render(
        &self,
        _request: &ChapterFrameRequest,
        _control: &WorkControl,
    ) -> Result<Vec<ChapterFrameRenderResult>, String> {
        panic!("renderer panicked");
    }
}

fn write_frame(path: &std::path::Path) {
    image::RgbImage::from_pixel(2, 2, image::Rgb([25, 50, 75]))
        .save_with_format(path, image::ImageFormat::Jpeg)
        .unwrap();
}

mod recovery {
    //! Partial retries, immutable recovery and exact missing-image repair.
    use super::*;

    struct PartialRunner;

    impl ChapterFrameRunner for PartialRunner {
        fn render(
            &self,
            request: &ChapterFrameRequest,
            _: &WorkControl,
        ) -> Result<Vec<ChapterFrameRenderResult>, String> {
            Ok(request
                .candidates
                .iter()
                .map(|(index, artifact)| {
                    if *index == 1 && request.attempt == 1 {
                        return ChapterFrameRenderResult {
                            index: *index,
                            staged: Err("read failed".into()),
                        };
                    }
                    let target = chapter_frame_artifact_path(
                        &request.video,
                        &request.generation,
                        *index,
                        artifact,
                    );
                    let staged = target.with_extension("staging.jpg");
                    write_frame(&staged);
                    ChapterFrameRenderResult {
                        index: *index,
                        staged: Ok(ChapterFrameStaged { staged, target }),
                    }
                })
                .collect())
        }
    }

    pub(super) async fn wait_state(
        store: &Store,
        file_id: LedgerId,
        state: store::ChapterFrameState,
    ) -> store::ChapterFrameTaskSnapshot {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(snapshot) = store.current_chapter_frame_task(file_id).unwrap()
                    && snapshot.status.state == state
                {
                    return snapshot;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "frame task did not reach {state:?}: current={:?}, counts={:?}",
                store.current_chapter_frame_task(file_id).unwrap(),
                store.chapter_frame_task_counts().unwrap()
            )
        })
    }

    #[tokio::test]
    async fn partial_retry_preserves_published_artifact_and_only_renders_pending_target() {
        use store::ChapterFrameState;
        let fixture = Fixture::new();
        let service = Arc::new(ChapterFrameService::with_runner(
            fixture.store.clone(),
            fixture.registry.clone(),
            Arc::new(PartialRunner),
        ));
        let file = &fixture.rows[0];
        service
            .enqueue_ledger(&file.file_id.to_string(), TARGETS.to_vec())
            .unwrap();
        service.start();
        let partial = wait_state(&fixture.store, file.file_id, ChapterFrameState::Partial).await;
        assert_eq!((partial.status.ready, partial.status.failed), (1, 1));
        let artifact = partial.targets[0].published.clone().unwrap();
        let path =
            chapter_frame_artifact_path(&file.path, &partial.status.generation, 0, &artifact);
        let bytes = std::fs::read(&path).unwrap();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert!(
            service
                .enqueue_ledger(&file.file_id.to_string(), TARGETS.to_vec())
                .unwrap()
        );
        let complete = wait_state(&fixture.store, file.file_id, ChapterFrameState::Completed).await;
        assert_eq!(complete.status.ready, 2);
        assert_eq!(complete.targets[0].published.as_ref(), Some(&artifact));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            modified
        );
        service.shutdown().await.unwrap();
    }

    struct UnacknowledgedRunner {
        gate: Arc<Gate>,
    }

    impl ChapterFrameRunner for UnacknowledgedRunner {
        fn render(
            &self,
            request: &ChapterFrameRequest,
            _: &WorkControl,
        ) -> Result<Vec<ChapterFrameRenderResult>, String> {
            let results = request
                .candidates
                .iter()
                .map(|(index, artifact)| {
                    let target = chapter_frame_artifact_path(
                        &request.video,
                        &request.generation,
                        *index,
                        artifact,
                    );
                    // Simulate process interruption after immutable file publication,
                    // before its result is acknowledged in the Store.
                    write_frame(&target);
                    let staged = target.with_extension("staging.jpg");
                    write_frame(&staged);
                    ChapterFrameRenderResult {
                        index: *index,
                        staged: Ok(ChapterFrameStaged { staged, target }),
                    }
                })
                .collect();
            self.gate.enter();
            Ok(results)
        }
    }

    struct ReleaseGate(Arc<Gate>);
    impl Drop for ReleaseGate {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    #[tokio::test]
    async fn late_worker_cleanup_preserves_artifacts_adopted_by_recovery() {
        use store::ChapterFrameState;
        let fixture = Fixture::new();
        let gate = Arc::new(Gate::new());
        let _release = ReleaseGate(gate.clone());
        let old = Arc::new(ChapterFrameService::with_runner(
            fixture.store.clone(),
            fixture.registry.clone(),
            Arc::new(UnacknowledgedRunner { gate: gate.clone() }),
        ));
        let file = &fixture.rows[0];
        old.enqueue_ledger(&file.file_id.to_string(), TARGETS.to_vec())
            .unwrap();
        old.start();
        tokio::time::timeout(Duration::from_secs(10), async {
            while gate.entered() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let running = fixture
            .store
            .current_chapter_frame_task(file.file_id)
            .unwrap()
            .unwrap();
        let candidate = running.targets[0].candidate.clone().unwrap();
        let path =
            chapter_frame_artifact_path(&file.path, &running.status.generation, 0, &candidate);
        let bytes = std::fs::read(&path).unwrap();
        let recovered = Arc::new(ChapterFrameService::with_runner(
            fixture.store.clone(),
            fixture.registry.clone(),
            Arc::new(PanicRunner),
        ));
        recovered.start();
        let adopted = wait_state(&fixture.store, file.file_id, ChapterFrameState::Completed).await;
        assert!(adopted.status.attempt > running.status.attempt);
        assert_eq!(adopted.targets[0].published.as_ref(), Some(&candidate));
        gate.release();
        tokio::time::timeout(Duration::from_secs(10), async {
            while old.pending_memory() != 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(
            fixture
                .store
                .current_chapter_frame_task(file.file_id)
                .unwrap()
                .unwrap(),
            adopted
        );
        old.shutdown().await.unwrap();
        recovered.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn missing_or_invalid_published_images_are_repaired_without_rewriting_good_images() {
        use store::ChapterFrameState;
        let fixture = Fixture::new();
        fixture.gate.release();
        let file = &fixture.rows[0];
        fixture
            .service
            .enqueue_ledger(&file.file_id.to_string(), TARGETS.to_vec())
            .unwrap();
        fixture.service.start();
        let mut snapshot =
            wait_state(&fixture.store, file.file_id, ChapterFrameState::Completed).await;
        let good = snapshot.targets[0].published.clone().unwrap();
        let good_path =
            chapter_frame_artifact_path(&file.path, &snapshot.status.generation, 0, &good);
        let good_bytes = std::fs::read(&good_path).unwrap();
        let good_modified = std::fs::metadata(&good_path).unwrap().modified().unwrap();
        for invalid in [None, Some(b"".as_slice()), Some(b"not a JPEG".as_slice())] {
            let broken = chapter_frame_artifact_path(
                &file.path,
                &snapshot.status.generation,
                1,
                snapshot.targets[1].published.as_ref().unwrap(),
            );
            match invalid {
                None => std::fs::remove_file(&broken).unwrap(),
                Some(bytes) => std::fs::write(&broken, bytes).unwrap(),
            }
            let old_attempt = snapshot.status.attempt;
            fixture
                .service
                .enqueue_ledger(&file.file_id.to_string(), TARGETS.to_vec())
                .unwrap();
            snapshot = wait_state(&fixture.store, file.file_id, ChapterFrameState::Completed).await;
            assert!(snapshot.status.attempt > old_attempt);
            let repaired = chapter_frame_artifact_path(
                &file.path,
                &snapshot.status.generation,
                1,
                snapshot.targets[1].published.as_ref().unwrap(),
            );
            assert!(image::load_from_memory(&std::fs::read(repaired).unwrap()).is_ok());
            assert_eq!(snapshot.targets[0].published.as_ref(), Some(&good));
            assert_eq!(std::fs::read(&good_path).unwrap(), good_bytes);
            assert_eq!(
                std::fs::metadata(&good_path).unwrap().modified().unwrap(),
                good_modified
            );
        }
        fixture.service.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn startup_repairs_a_missing_published_target_before_rerendering() {
        use store::ChapterFrameState;
        let fixture = Fixture::new();
        fixture.gate.release();
        let file = &fixture.rows[0];
        fixture
            .service
            .enqueue_ledger(&file.file_id.to_string(), TARGETS.to_vec())
            .unwrap();
        fixture.service.start();
        let before = wait_state(&fixture.store, file.file_id, ChapterFrameState::Completed).await;
        fixture.service.shutdown().await.unwrap();
        let path = chapter_frame_artifact_path(
            &file.path,
            &before.status.generation,
            1,
            before.targets[1].published.as_ref().unwrap(),
        );
        std::fs::remove_file(&path).unwrap();
        fixture.service.start();
        let after = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let current = fixture
                    .store
                    .current_chapter_frame_task(file.file_id)
                    .unwrap()
                    .unwrap();
                if current.status.state == ChapterFrameState::Completed
                    && current.status.attempt > before.status.attempt
                {
                    return current;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("restart did not repair missing image");
        assert_eq!(after.targets[0].published, before.targets[0].published);
        assert_ne!(after.targets[1].published, before.targets[1].published);
        fixture.service.shutdown().await.unwrap();
    }

    #[derive(Default)]
    struct CancellationRunner {
        started: std::sync::atomic::AtomicBool,
        stopped: std::sync::atomic::AtomicBool,
        force_release: std::sync::atomic::AtomicBool,
    }

    impl ChapterFrameRunner for CancellationRunner {
        fn render(
            &self,
            _: &ChapterFrameRequest,
            control: &WorkControl,
        ) -> Result<Vec<ChapterFrameRenderResult>, String> {
            self.started.store(true, Ordering::SeqCst);
            while !control.is_cancelled() && !self.force_release.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
            self.stopped.store(true, Ordering::SeqCst);
            Err("render cancelled".into())
        }
    }

    struct ReleaseCancellationRunner(Arc<CancellationRunner>);

    impl Drop for ReleaseCancellationRunner {
        fn drop(&mut self) {
            self.0.force_release.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn aborted_service_retains_render_lease_until_library_freeze_stops_it() {
        let fixture = Fixture::new();
        let runner = Arc::new(CancellationRunner::default());
        let _release = ReleaseCancellationRunner(runner.clone());
        let service = Arc::new(ChapterFrameService::with_runner(
            fixture.store.clone(),
            fixture.registry.clone(),
            runner.clone(),
        ));
        let file = &fixture.rows[0];
        service
            .enqueue_ledger(&file.file_id.to_string(), TARGETS.to_vec())
            .unwrap();
        service.start();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !runner.started.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("cancellable renderer did not start");
        let task = fixture
            .store
            .current_chapter_frame_task(file.file_id)
            .unwrap()
            .unwrap();

        service.abort();
        let library_id = file.library_id.to_string();
        assert!(
            tokio::time::timeout(
                Duration::from_millis(100),
                fixture.registry.wait_idle(&library_id)
            )
            .await
            .is_err(),
            "aborting async dispatch must not unregister an active blocking render"
        );
        fixture
            .registry
            .freeze(&fixture.store, &library_id)
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(3),
            fixture.registry.wait_idle(&library_id),
        )
        .await
        .expect("Library freeze did not stop the detached renderer");
        assert!(runner.stopped.load(Ordering::SeqCst));
        assert_eq!(
            fixture
                .store
                .chapter_frame_task_status(&task.task.id)
                .unwrap()
                .unwrap()
                .state,
            store::ChapterFrameState::Cancelled
        );
    }
}

mod integrity {
    //! Public startup/dispatch behavior under another Library's shared-Media barrier.
    use super::recovery::wait_state;
    use super::*;
    use store::{ChapterFrameState, ChapterFrameTask};

    fn shared_library(fixture: &Fixture) -> domain::LibraryId {
        let root = fixture._temp.path().join("shared");
        std::fs::create_dir(&root).unwrap();
        let library = fixture
            .store
            .create_library(
                MediaKind::Tv,
                "Shared",
                &[root.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        fixture
            .store
            .set_library_switch_settings(&library.id, None, None, Some(true), None, None)
            .unwrap();
        let path = root.join("shared.mkv");
        std::fs::write(&path, b"shared source").unwrap();
        publish_fixture_file(
            &fixture.store,
            &FixtureFile {
                media_id: fixture.rows[0].media_id,
                path: path.display().to_string(),
                season: Some(1),
                episode: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        library.id.parse().unwrap()
    }

    fn healthy_file(fixture: &Fixture, name: &str) -> LibraryFile {
        let mut media = fixture
            .store
            .get_media(fixture.rows[0].media_id)
            .unwrap()
            .unwrap();
        media.id = MediaId::new();
        media.title = name.into();
        fixture.store.insert_media(&media).unwrap();
        let path = fixture.rows[0].path.with_file_name(format!("{name}.mkv"));
        std::fs::write(&path, b"healthy source").unwrap();
        publish_fixture_file(
            &fixture.store,
            &FixtureFile {
                media_id: media.id,
                path: path.display().to_string(),
                season: Some(1),
                episode: Some(1),
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn enqueue(fixture: &Fixture, file: &LibraryFile, id: String) -> store::ChapterFrameTaskStatus {
        fixture
            .store
            .ensure_chapter_frame_task(
                &ChapterFrameTask {
                    id,
                    file_id: file.file_id,
                    source_version: file.version.source_version.clone(),
                    targets: TARGETS.to_vec(),
                    targets_hash: String::new(),
                },
                false,
            )
            .unwrap()
    }

    async fn release_integrity(store: Arc<Store>) {
        tokio::task::spawn_blocking(move || {
            for step in 1..1000 {
                let status = store
                    .advance_library_operation("frame-integrity", step, 100)
                    .unwrap();
                if status.state == "succeeded" {
                    return;
                }
                assert_eq!(status.state, "applying", "{status:?}");
            }
            panic!("Integrity did not release its owner");
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn startup_defers_shared_media_and_automatically_resumes_after_integrity() {
        let fixture = Fixture::new();
        fixture.gate.release();
        let shared = shared_library(&fixture);
        let healthy = healthy_file(&fixture, "healthy");
        let blocked = enqueue(&fixture, &fixture.rows[0], "blocked".into());
        let running = fixture
            .store
            .claim_chapter_frame_task(&blocked.task_id)
            .unwrap()
            .unwrap();
        enqueue(&fixture, &healthy, "healthy".into());
        fixture
            .store
            .begin_library_integrity(shared, false, "frame-integrity", 0)
            .unwrap();
        fixture.service.start();

        wait_state(
            &fixture.store,
            healthy.file_id,
            ChapterFrameState::Completed,
        )
        .await;
        let deferred = fixture
            .store
            .chapter_frame_task_status(&blocked.task_id)
            .unwrap()
            .unwrap();
        assert_eq!(deferred.state, ChapterFrameState::Queued);
        assert!(deferred.attempt > running.attempt);
        release_integrity(fixture.store.clone()).await;
        let resumed = wait_state(
            &fixture.store,
            fixture.rows[0].file_id,
            ChapterFrameState::Completed,
        )
        .await;
        assert!(resumed.status.attempt > deferred.attempt);
        fixture.service.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn dispatch_skips_blocked_fifo_pages_and_resumes_them_after_integrity() {
        let fixture = Fixture::new();
        fixture.gate.release();
        let shared = shared_library(&fixture);
        let warmup = healthy_file(&fixture, "warmup");
        let healthy = healthy_file(&fixture, "healthy");
        fixture
            .service
            .enqueue_ledger(&warmup.file_id.to_string(), TARGETS.to_vec())
            .unwrap();
        fixture.service.start();
        wait_state(&fixture.store, warmup.file_id, ChapterFrameState::Completed).await;
        for (index, file) in fixture.rows[..199].iter().enumerate() {
            enqueue(&fixture, file, format!("blocked-{index:03}"));
        }
        enqueue(&fixture, &healthy, "healthy-last".into());
        fixture
            .store
            .begin_library_integrity(shared, false, "frame-integrity", 0)
            .unwrap();
        fixture.service.dispatch_once().await.unwrap();

        wait_state(
            &fixture.store,
            healthy.file_id,
            ChapterFrameState::Completed,
        )
        .await;
        assert_eq!(fixture.counts().queued, 199);
        assert_eq!(fixture.counts().cancelled, 0);
        assert!(fixture.service.pending_memory() <= DISPATCH_WINDOW);
        release_integrity(fixture.store.clone()).await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while fixture.counts().completed != 201 {
                assert!(fixture.service.pending_memory() <= DISPATCH_WINDOW);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("deferred tasks did not resume automatically");
        assert!(fixture.runner.max_active() <= MAX_CHAPTER_PROCESSES);
        fixture.service.shutdown().await.unwrap();
    }

    fn retry_with_valid_candidate_and_missing_published_image(
        fixture: &Fixture,
    ) -> store::ChapterFrameClaim {
        let file = &fixture.rows[0];
        let queued = enqueue(fixture, file, "mixed-recovery".into());
        let first = fixture
            .store
            .claim_chapter_frame_task(&queued.task_id)
            .unwrap()
            .unwrap();
        let published = chapter_frame_artifact_path(
            &file.path,
            &first.generation,
            0,
            first.targets[0].candidate.as_ref().unwrap(),
        );
        write_frame(&published);
        fixture
            .store
            .finish_chapter_frame_attempt(
                &queued.task_id,
                first.attempt,
                &[
                    store::ChapterFrameTargetResult {
                        index: 0,
                        ready: true,
                        error: None,
                    },
                    store::ChapterFrameTargetResult {
                        index: 1,
                        ready: false,
                        error: Some("read failed".into()),
                    },
                ],
            )
            .unwrap();
        let partial = fixture
            .store
            .current_chapter_frame_task(file.file_id)
            .unwrap()
            .unwrap();
        assert_eq!(partial.status.state, ChapterFrameState::Partial);
        fixture
            .store
            .ensure_chapter_frame_task(&partial.task, true)
            .unwrap();
        let retry = fixture
            .store
            .claim_chapter_frame_task(&queued.task_id)
            .unwrap()
            .unwrap();
        write_frame(&chapter_frame_artifact_path(
            &file.path,
            &retry.generation,
            1,
            retry.targets[1].candidate.as_ref().unwrap(),
        ));
        std::fs::remove_file(published).unwrap();
        retry
    }

    #[tokio::test]
    async fn deferred_candidate_adoption_still_repairs_a_missing_published_image() {
        let fixture = Fixture::new();
        fixture.gate.release();
        let shared = shared_library(&fixture);
        let healthy = healthy_file(&fixture, "healthy");
        let retry = retry_with_valid_candidate_and_missing_published_image(&fixture);
        enqueue(&fixture, &healthy, "healthy".into());
        fixture
            .store
            .begin_library_integrity(shared, false, "frame-integrity", 0)
            .unwrap();
        fixture.service.start();
        wait_state(
            &fixture.store,
            healthy.file_id,
            ChapterFrameState::Completed,
        )
        .await;
        let deferred = fixture
            .store
            .chapter_frame_task_snapshot(&retry.task.id)
            .unwrap()
            .unwrap();
        assert_eq!(deferred.status.state, ChapterFrameState::Queued);
        assert!(deferred.status.attempt > retry.attempt);

        release_integrity(fixture.store.clone()).await;
        let completed = wait_state(
            &fixture.store,
            fixture.rows[0].file_id,
            ChapterFrameState::Completed,
        )
        .await;
        assert_eq!((completed.status.ready, completed.status.failed), (2, 0));
        for target in &completed.targets {
            assert!(target.ready);
            let path = chapter_frame_artifact_path(
                &fixture.rows[0].path,
                &completed.status.generation,
                target.index,
                target.published.as_ref().unwrap(),
            );
            let bytes = std::fs::read(&path).unwrap_or_else(|error| {
                panic!(
                    "completed target{} has no published image at {}: {error}",
                    target.index,
                    path.display()
                )
            });
            assert!(image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg).is_ok());
        }
        assert_ne!(completed.targets[0].published, retry.targets[0].published);
        fixture.service.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn panicking_runner_is_acked_as_failed() {
    let fixture = Fixture::new();
    let service = Arc::new(ChapterFrameService::with_runner(
        fixture.store.clone(),
        fixture.registry.clone(),
        Arc::new(PanicRunner),
    ));
    let row = &fixture.rows[0];
    assert!(
        service
            .enqueue_ledger(&row.file_id.to_string(), TARGETS.to_vec())
            .unwrap()
    );
    service.start();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let counts = fixture.counts();
            if counts.queued == 0 && counts.running == 0 && counts.failed == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("panicking renderer must still ack its obligation");
    assert_eq!(fixture.counts().failed, 1);
    let _ = service.shutdown().await;
}
