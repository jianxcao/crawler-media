#[path = "management/common.rs"]
mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use downloader::MemoryDownloader;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tower::ServiceExt;

fn state(root: &std::path::Path) -> api::ApiState {
    common::state(
        root,
        Arc::new(common::Fixtures {
            requests: Mutex::new(Vec::new()),
            bodies: HashMap::new(),
        }),
        Arc::new(MemoryDownloader::new(root.join("dl"))),
    )
}

async fn get(app: &axum::Router) -> Value {
    let response = app
        .clone()
        .oneshot(common::request(
            "GET",
            "/api/v1/settings/probe",
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    common::json_data(response).await
}

async fn save(app: &axum::Router, value: Value) {
    let response = app
        .clone()
        .oneshot(common::request(
            "PUT",
            "/api/v1/settings/probe",
            Some("management-secret"),
            value.clone(),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(common::json_data(response).await, value);
}

const REMOTE_READS: &str = "/api/v1/settings/probe/remote-reads";

async fn remote_reads_request(app: &axum::Router, method: &str, body: Value) -> Value {
    let response = app
        .clone()
        .oneshot(common::request(
            method,
            REMOTE_READS,
            Some("management-secret"),
            body,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    common::json_data(response).await
}

async fn remote_pause_survives_restart(state_before: api::ApiState, root: &std::path::Path) {
    let path = root.join("remote.strm");
    let app = api::router(state_before.clone());
    assert_eq!(
        remote_reads_request(&app, "GET", Value::Null).await,
        json!({"paused": false})
    );
    let (_, token) = common::create_member(&app, "remote-reader").await;
    let response = app
        .clone()
        .oneshot(common::request(
            "PUT",
            REMOTE_READS,
            Some(&token),
            json!({"paused": true}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let active =
        marker::media_read::acquire_media_read(&path, &marker::WorkControl::default()).unwrap();
    assert_eq!(
        remote_reads_request(&app, "PUT", json!({"paused": true})).await,
        json!({"paused": true})
    );
    drop(active);
    state_before.probe.shutdown_workers().await.unwrap();

    // Starting an instance with default settings resets the process-wide gate.
    let other_dir = tempfile::tempdir().unwrap();
    let other = state(other_dir.path());
    other.probe.shutdown_workers().await.unwrap();
    let restarted = state(root);
    let app = api::router(restarted.clone());
    let paused = remote_reads_request(&app, "GET", Value::Null).await;
    let control = marker::WorkControl::default();
    let (entered_tx, mut entered) = tokio::sync::oneshot::channel();
    let waiting = tokio::task::spawn_blocking({
        let control = control.clone();
        move || {
            let _permit = marker::media_read::acquire_media_read(&path, &control)?;
            let _ = entered_tx.send(());
            Ok::<_, String>(())
        }
    });
    // A gate regression must fail promptly instead of leaving a blocking thread parked.
    let deadline = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(3)).await;
        control.cancel();
    });
    let held = tokio::time::timeout(Duration::from_millis(100), &mut entered).await;
    marker::media_read::acquire_media_read(
        &root.join("local.mkv"),
        &marker::WorkControl::default(),
    )
    .unwrap();
    let stopped = waiting.await.unwrap().unwrap_err();
    deadline.abort();
    assert_eq!(stopped, marker::media_read::READ_WAIT_STOPPED);
    assert_eq!(
        remote_reads_request(&app, "PUT", json!({"paused": false})).await,
        json!({"paused": false})
    );
    assert_eq!(paused, json!({"paused": true}));
    assert!(
        !matches!(held, Ok(Ok(()))),
        "STRM read started while paused"
    );
    assert_eq!(stopped, marker::media_read::READ_WAIT_STOPPED);
    let (resumed_tx, resumed) = tokio::sync::oneshot::channel();
    let path = root.join("remote.strm");
    let read = tokio::task::spawn_blocking(move || {
        let permit =
            marker::media_read::acquire_media_read(&path, &marker::WorkControl::default())?;
        let _ = resumed_tx.send(());
        Ok::<_, String>(permit)
    });
    tokio::time::timeout(Duration::from_secs(1), resumed)
        .await
        .unwrap()
        .unwrap();
    drop(read.await.unwrap().unwrap());
    restarted.probe.shutdown_workers().await.unwrap();
}

async fn paused_metadata_requeues_on_shutdown(root: &std::path::Path) {
    let (first, _waiting, mut reads) = state_with_gated_tracks(root).await;
    let app = api::router(first.clone());
    remote_reads_request(&app, "PUT", json!({"paused": true})).await;
    let store = first.store();
    store
        .create_library(
            domain::MediaKind::Movie,
            "Remote",
            &[root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let path = root.join("movie.strm");
    let row = queue_movie_source(
        &first,
        &store,
        &path,
        0,
        "https://fixture.invalid/video.mkv",
    );
    let ledger_id = row.file.file_id.to_string();
    let local = queue_movie(&first, &store, root, 1);
    let result = tokio::time::timeout(Duration::from_secs(2), reads.recv()).await;
    if result.is_err() {
        first.probe.shutdown_workers().await.unwrap();
    }
    let (started, release) = result
        .expect("local metadata blocked behind paused STRM")
        .unwrap();
    assert_eq!(started, local.file.path);
    release.send(()).unwrap();
    first.probe.shutdown_workers().await.unwrap();
    assert_eq!(
        store
            .active_probe_unit_for_ledger(&ledger_id)
            .unwrap()
            .unwrap()
            .status,
        "queued"
    );

    let (restarted, _waiting, mut reads) = state_with_gated_tracks(root).await;
    let app = api::router(restarted.clone());
    assert!(
        tokio::time::timeout(Duration::from_millis(100), reads.recv())
            .await
            .is_err()
    );
    remote_reads_request(&app, "PUT", json!({"paused": false})).await;
    let (read_path, release) = tokio::time::timeout(Duration::from_secs(3), reads.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read_path, path);
    release.send(()).unwrap();
    restarted.probe.shutdown_workers().await.unwrap();
    assert!(store.get_file_meta(&ledger_id).unwrap().is_some());
}

async fn pausing_a_gate_waiter_releases_the_metadata_worker(root: &std::path::Path) {
    let (state, mut waiting, mut reads) = state_with_gated_tracks(root).await;
    let app = api::router(state.clone());
    let store = state.store();
    let occupied_gate = marker::media_read::acquire_media_read(
        &root.join("occupied.strm"),
        &marker::WorkControl::default(),
    )
    .unwrap();
    store
        .create_library(
            domain::MediaKind::Movie,
            "Remote",
            &[root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let remote = queue_movie_source(
        &state,
        &store,
        &root.join("waiting.strm"),
        0,
        "https://fixture.invalid/video.mkv",
    );
    tokio::time::timeout(Duration::from_secs(2), waiting.recv())
        .await
        .unwrap()
        .unwrap();
    remote_reads_request(&app, "PUT", json!({"paused": true})).await;
    drop(occupied_gate);

    let local = queue_movie(&state, &store, root, 1);
    let (started, release) = tokio::time::timeout(Duration::from_secs(2), reads.recv())
        .await
        .expect("a paused STRM gate waiter must release the metadata slot")
        .unwrap();
    assert_eq!(started, local.file.path);
    release.send(()).unwrap();
    state.probe.shutdown_workers().await.unwrap();
    assert_eq!(
        store
            .active_probe_unit_for_ledger(&remote.file.file_id.to_string())
            .unwrap()
            .unwrap()
            .status,
        "queued",
        "pausing a pending remote read must preserve its durable work"
    );
}

async fn state_with_gated_tracks(
    root: &std::path::Path,
) -> (
    api::ApiState,
    tokio::sync::mpsc::UnboundedReceiver<()>,
    tokio::sync::mpsc::UnboundedReceiver<StartedRead>,
) {
    // Construct outside the runtime so the production engine cannot claim a
    // recovered unit before the fixture engine replaces it.
    let root = root.to_path_buf();
    let state = std::thread::spawn(move || state(&root)).join().unwrap();
    let (waiting, wait_rx) = tokio::sync::mpsc::unbounded_channel();
    let (reads, read_rx) = tokio::sync::mpsc::unbounded_channel();
    let state = state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            Arc::new(marker::ChromaprintEngine),
            Arc::new(GatedTracks {
                waiting,
                reads: HeldTracks(reads),
            }),
        )
        .unwrap();
    assert!(state.probe.try_start_workers());
    (state, wait_rx, read_rx)
}

async fn settings_roundtrip(app: &axum::Router) {
    assert_eq!(
        get(app).await,
        json!({
            "metadata_workers": 1, "remote_concurrency": 1, "remote_cooldown_ms": 500,
        })
    );
    let configured = json!({
        "metadata_workers": 3, "remote_concurrency": 2, "remote_cooldown_ms": 40,
    });
    save(app, configured.clone()).await;
    assert_eq!(get(app).await, configured);
    save(
        app,
        json!({"metadata_workers": 8, "remote_concurrency": 8, "remote_cooldown_ms": 60000}),
    )
    .await;
    save(app, configured.clone()).await;
    for (field, invalid) in [
        ("metadata_workers", json!(0)),
        ("metadata_workers", json!(9)),
        ("remote_concurrency", json!(0)),
        ("remote_concurrency", json!(9)),
        ("remote_cooldown_ms", json!(-1)),
        ("remote_cooldown_ms", json!(60001)),
        ("metadata_workers", json!(1.5)),
    ] {
        let mut body = configured.clone();
        body[field] = invalid;
        let response = app
            .clone()
            .oneshot(common::request(
                "PUT",
                "/api/v1/settings/probe",
                Some("management-secret"),
                body,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{field}");
        assert_eq!(
            common::json_body(response).await["error"]["code"],
            "probe.invalid"
        );
        assert_eq!(get(app).await, configured);
    }
    let (_, token) = common::create_member(app, "probe-member").await;
    for method in ["GET", "PUT"] {
        let response = app
            .clone()
            .oneshot(common::request(
                method,
                "/api/v1/settings/probe",
                Some(&token),
                configured.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}

async fn remote_admission_changes(app: &axum::Router, path: std::path::PathBuf) {
    save(
        app,
        json!({"metadata_workers": 1, "remote_concurrency": 1, "remote_cooldown_ms": 0}),
    )
    .await;
    let first =
        marker::media_read::acquire_media_read(&path, &marker::WorkControl::default()).unwrap();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let second_path = path.clone();
    let pending = tokio::task::spawn_blocking(move || {
        let _permit =
            marker::media_read::acquire_media_read(&second_path, &marker::WorkControl::default())
                .unwrap();
        entered_tx.send(()).unwrap();
        release_rx.recv().unwrap();
    });
    let mut entered = entered_rx;
    assert!(
        tokio::time::timeout(Duration::from_millis(60), &mut entered)
            .await
            .is_err()
    );
    save(
        app,
        json!({"metadata_workers": 1, "remote_concurrency": 2, "remote_cooldown_ms": 0}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(1), &mut entered)
        .await
        .unwrap()
        .unwrap();
    // Lowering the limit preserves both existing reads and blocks the next one.
    save(
        app,
        json!({"metadata_workers": 1, "remote_concurrency": 1, "remote_cooldown_ms": 40}),
    )
    .await;
    let (third_entered_tx, mut third_entered) = tokio::sync::oneshot::channel();
    let third = tokio::task::spawn_blocking(move || {
        let _permit =
            marker::media_read::acquire_media_read(&path, &marker::WorkControl::default()).unwrap();
        third_entered_tx.send(Instant::now()).unwrap();
    });
    drop(first);
    assert!(
        tokio::time::timeout(Duration::from_millis(60), &mut third_entered)
            .await
            .is_err()
    );
    release_tx.send(()).unwrap();
    pending.await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), third_entered)
        .await
        .unwrap()
        .unwrap();
    third.await.unwrap();
}

async fn default_remote_admission(path: std::path::PathBuf) {
    let first =
        marker::media_read::acquire_media_read(&path, &marker::WorkControl::default()).unwrap();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let pending = tokio::task::spawn_blocking(move || {
        let _permit =
            marker::media_read::acquire_media_read(&path, &marker::WorkControl::default()).unwrap();
        entered_tx.send(Instant::now()).unwrap();
    });
    let mut entered = entered_rx;
    assert!(
        tokio::time::timeout(Duration::from_millis(60), &mut entered)
            .await
            .is_err()
    );
    let released = Instant::now();
    drop(first);
    let started = tokio::time::timeout(Duration::from_secs(2), entered)
        .await
        .unwrap()
        .unwrap();
    assert!(started.duration_since(released) >= Duration::from_millis(500));
    pending.await.unwrap();
}

type StartedRead = (std::path::PathBuf, std::sync::mpsc::Sender<()>);

struct HeldTracks(tokio::sync::mpsc::UnboundedSender<StartedRead>);

struct GatedTracks {
    waiting: tokio::sync::mpsc::UnboundedSender<()>,
    reads: HeldTracks,
}

impl api::probe_manager::TracksProbe for GatedTracks {
    fn probe(
        &self,
        path: &std::path::Path,
        control: &library::WorkControl,
    ) -> Result<(library::Tracks, Option<i64>), library::LibraryError> {
        self.waiting.send(()).unwrap();
        let _permit =
            marker::media_read::acquire_media_read(path, control.signal()).map_err(|error| {
                if error == marker::media_read::READ_WAIT_STOPPED {
                    library::LibraryError::ReadWaitStopped
                } else {
                    library::LibraryError::Probe(error)
                }
            })?;
        self.reads.probe(path, control)
    }
}

impl api::probe_manager::TracksProbe for HeldTracks {
    fn probe(
        &self,
        path: &std::path::Path,
        _: &library::WorkControl,
    ) -> Result<(library::Tracks, Option<i64>), library::LibraryError> {
        let (release, wait) = std::sync::mpsc::channel();
        self.0.send((path.to_path_buf(), release)).unwrap();
        wait.recv_timeout(Duration::from_secs(3)).unwrap();
        Ok((
            library::Tracks {
                video: Some(library::VideoTrack::default()),
                ..Default::default()
            },
            Some(60_000),
        ))
    }
}

fn queue_movies(
    state: &api::ApiState,
    root: &std::path::Path,
    count: usize,
) -> Vec<domain::FileCoverage> {
    let store = state.store();
    store
        .create_library(
            domain::MediaKind::Movie,
            "Movies",
            &[root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    (0..count)
        .map(|index| queue_movie(state, &store, root, index))
        .collect()
}

fn queue_movie(
    state: &api::ApiState,
    store: &api::Store,
    root: &std::path::Path,
    index: usize,
) -> domain::FileCoverage {
    let path = root.join(format!("movie-{index}.mkv"));
    queue_movie_source(state, store, &path, index, "fixture")
}

fn queue_movie_source(
    state: &api::ApiState,
    store: &api::Store,
    path: &std::path::Path,
    index: usize,
    source: &str,
) -> domain::FileCoverage {
    std::fs::write(path, source).unwrap();
    let media_id = domain::MediaId::new();
    store
        .insert_media(&domain::Media {
            id: media_id,
            kind: domain::MediaKind::Movie,
            title: format!("Movie {index}"),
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
    let file = store::test_support::publish_fixture_file(
        store,
        &store::test_support::FixtureFile {
            media_id,
            path: path.display().to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    let row = store.file_coverage_by_id(file.file_id).unwrap().unwrap();
    state
        .probe
        .request_probe(
            &row,
            api::probe_manager::policy::ProbeRequestOrigin::ManualRefresh,
        )
        .unwrap();
    row
}

async fn metadata_worker_changes(
    app: &axum::Router,
    state: &api::ApiState,
    root: &std::path::Path,
    reads: &mut tokio::sync::mpsc::UnboundedReceiver<StartedRead>,
) {
    let rows = queue_movies(state, root, 4);
    let (first_path, first_release) = tokio::time::timeout(Duration::from_secs(1), reads.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(60), reads.recv())
            .await
            .is_err(),
        "default worker count must serialize metadata"
    );
    save(
        app,
        json!({"metadata_workers": 2, "remote_concurrency": 1, "remote_cooldown_ms": 500}),
    )
    .await;
    let (_, second_release) = tokio::time::timeout(Duration::from_secs(1), reads.recv())
        .await
        .unwrap()
        .unwrap();
    save(
        app,
        json!({"metadata_workers": 1, "remote_concurrency": 1, "remote_cooldown_ms": 500}),
    )
    .await;
    first_release.send(()).unwrap();
    let first = rows.iter().find(|row| row.file.path == first_path).unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while state
            .store()
            .get_file_meta(&first.file.file_id.to_string())
            .unwrap()
            .is_none()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let premature = tokio::time::timeout(Duration::from_millis(80), reads.recv()).await;
    second_release.send(()).unwrap();
    let exceeded = premature.is_ok();
    if let Ok(Some((_, release))) = premature {
        release.send(()).unwrap();
    }
    for _ in 0..if exceeded { 1 } else { 2 } {
        let (_, release) = tokio::time::timeout(Duration::from_secs(1), reads.recv())
            .await
            .unwrap()
            .unwrap();
        release.send(()).unwrap();
    }
    assert!(
        !exceeded,
        "lowering worker count must wait for existing reads before admitting another file"
    );
}

async fn older_metadata_waiters_start_before_newer_queued_files() {
    let root = tempfile::tempdir().unwrap();
    let (started, mut reads) = tokio::sync::mpsc::unbounded_channel();
    let state = tokio::task::spawn_blocking({
        let root = root.path().to_path_buf();
        move || state(&root)
    })
    .await
    .unwrap();
    state.probe.shutdown_workers().await.unwrap();
    let state = state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            Arc::new(marker::ChromaprintEngine),
            Arc::new(HeldTracks(started)),
        )
        .unwrap();
    assert!(state.probe.try_start_workers());
    let older = queue_movies(&state, root.path(), 8);
    let (first_path, first_release) = tokio::time::timeout(Duration::from_secs(1), reads.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.probe.queued_ledger_count(), 8);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let late = queue_movie(&state, &state.store(), root.path(), 8);
    tokio::time::sleep(Duration::from_millis(80)).await;

    first_release.send(()).unwrap();
    let mut order = vec![first_path];
    for _ in 1..9 {
        let (path, release) = tokio::time::timeout(Duration::from_secs(2), reads.recv())
            .await
            .unwrap()
            .unwrap();
        order.push(path);
        release.send(()).unwrap();
    }
    state.probe.shutdown_workers().await.unwrap();

    let late_position = order
        .iter()
        .position(|path| path == &late.file.path)
        .unwrap();
    assert_eq!(
        late_position, 8,
        "newer file must follow all eight older queued files: {order:?}"
    );
    assert_eq!(
        order
            .iter()
            .filter(|path| older.iter().any(|row| &row.file.path == *path))
            .count(),
        8
    );
    assert_eq!(
        order,
        older
            .iter()
            .map(|row| row.file.path.clone())
            .chain([late.file.path])
            .collect::<Vec<_>>(),
        "metadata must retain dispatch order with one active read"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn probe_settings_persist_validate_and_apply_without_restart() {
    let _serial = PROCESS_GATE.lock().await;
    // Both scenarios use process-wide remote settings, so keep them within one
    // test instead of allowing parallel runtimes to change each other's gate.
    older_metadata_waiters_start_before_newer_queued_files().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("remote.strm");
    std::fs::write(&path, "https://fixture.invalid/video.mkv").unwrap();
    let (started, mut reads) = tokio::sync::mpsc::unbounded_channel();
    let first_state = tokio::task::spawn_blocking({
        let root = root.path().to_path_buf();
        move || state(&root)
    })
    .await
    .unwrap();
    first_state.probe.shutdown_workers().await.unwrap();
    let first_state = first_state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            Arc::new(marker::ChromaprintEngine),
            Arc::new(HeldTracks(started)),
        )
        .unwrap();
    assert!(first_state.probe.try_start_workers());
    default_remote_admission(path.clone()).await;
    let app = api::router(first_state.clone());
    metadata_worker_changes(&app, &first_state, root.path(), &mut reads).await;
    settings_roundtrip(&app).await;
    remote_admission_changes(&app, path.clone()).await;
    first_state.probe.shutdown_workers().await.unwrap();
    let restarted = state(root.path());
    assert_eq!(
        get(&api::router(restarted.clone())).await,
        json!({
            "metadata_workers": 1, "remote_concurrency": 1, "remote_cooldown_ms": 40,
        })
    );
    assert!(restarted.probe.try_start_workers());
    let released = tokio::task::spawn_blocking({
        let path = path.clone();
        move || {
            drop(
                marker::media_read::acquire_media_read(&path, &marker::WorkControl::default())
                    .unwrap(),
            );
            Instant::now()
        }
    })
    .await
    .unwrap();
    tokio::task::spawn_blocking(move || {
        let _permit =
            marker::media_read::acquire_media_read(&path, &marker::WorkControl::default()).unwrap();
        assert!(released.elapsed() >= Duration::from_millis(40));
        assert!(
            released.elapsed() < Duration::from_millis(400),
            "startup must load the saved cooldown"
        );
    })
    .await
    .unwrap();
    remote_pause_survives_restart(restarted, root.path()).await;
}

static PROCESS_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn paused_remote_jobs_allow_local_metadata() {
    let _serial = PROCESS_GATE.lock().await;
    paused_metadata_requeues_on_shutdown(tempfile::tempdir().unwrap().path()).await;
    pausing_a_gate_waiter_releases_the_metadata_worker(tempfile::tempdir().unwrap().path()).await;
}

mod pause_requeue {
    use super::*;
    use std::sync::mpsc::{Receiver, Sender};

    struct DeferredAfterPause {
        entered_probe: Sender<()>,
        paused_applied: std::sync::Mutex<Receiver<()>>,
        reached_gate: Sender<()>,
        resume: std::sync::Mutex<Receiver<()>>,
        calls: std::sync::atomic::AtomicUsize,
        completed: Sender<()>,
    }

    impl api::probe_manager::TracksProbe for DeferredAfterPause {
        fn probe(
            &self,
            path: &std::path::Path,
            control: &library::WorkControl,
        ) -> Result<(library::Tracks, Option<i64>), library::LibraryError> {
            assert_eq!(
                path.extension().and_then(|value| value.to_str()),
                Some("strm"),
                "{path:?}"
            );
            if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                self.entered_probe.send(()).unwrap();
                self.paused_applied
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap();
                assert!(marker::media_read::remote_reads_paused());
                let error = match marker::media_read::acquire_media_read(path, control.signal()) {
                    Ok(_permit) => panic!("the request was paused before it entered the gate"),
                    Err(error) => error,
                };
                assert_eq!(error, marker::media_read::READ_WAIT_STOPPED);
                self.reached_gate.send(()).unwrap();
                self.resume
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap();
                return Err(library::LibraryError::ReadWaitStopped);
            }
            self.completed.send(()).unwrap();
            Ok((
                library::Tracks {
                    video: Some(library::VideoTrack::default()),
                    ..Default::default()
                },
                Some(60_000),
            ))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn immediate_resume_does_not_turn_a_stopped_strm_probe_into_failure() {
        let _serial = PROCESS_GATE.lock().await;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let base = std::thread::spawn({
            let root = root.clone();
            move || state(&root)
        })
        .join()
        .unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (paused_tx, paused_rx) = std::sync::mpsc::channel();
        let (reached_tx, reached_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let (completed_tx, completed_rx) = std::sync::mpsc::channel();
        let state = base
            .with_probe_engines(
                Arc::new(marker::ChromaprintEngine),
                Arc::new(marker::ChromaprintEngine),
                Arc::new(DeferredAfterPause {
                    entered_probe: entered_tx,
                    paused_applied: std::sync::Mutex::new(paused_rx),
                    reached_gate: reached_tx,
                    resume: std::sync::Mutex::new(resume_rx),
                    calls: std::sync::atomic::AtomicUsize::new(0),
                    completed: completed_tx,
                }),
            )
            .unwrap();
        assert!(state.probe.try_start_workers());
        let app = api::router(state.clone());

        let store = state.store();
        let library_root = root.join("movies");
        std::fs::create_dir_all(&library_root).unwrap();
        store
            .create_library(
                domain::MediaKind::Movie,
                "Movies",
                &[library_root.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        let row = queue_movie_source(
            &state,
            &store,
            &library_root.join("paused.strm"),
            0,
            "https://fixture.invalid/movie.mkv",
        );
        tokio::task::spawn_blocking(move || {
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap()
        })
        .await
        .unwrap();
        assert_eq!(
            remote_reads_request(&app, "PUT", json!({"paused": true})).await,
            json!({"paused": true})
        );
        paused_tx.send(()).unwrap();
        tokio::task::spawn_blocking(move || {
            reached_rx.recv_timeout(Duration::from_secs(2)).unwrap()
        })
        .await
        .unwrap();

        remote_reads_request(&app, "PUT", json!({"paused": false})).await;
        resume_tx.send(()).unwrap();
        tokio::task::spawn_blocking(move || {
            completed_rx.recv_timeout(Duration::from_secs(2)).unwrap()
        })
        .await
        .unwrap();
        let ledger_id = row.file.file_id.to_string();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if store.get_file_meta(&ledger_id).unwrap().is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the resumed probe must publish its stream details");
        state.probe.shutdown_workers().await.unwrap();
    }

    fn publish_strm_file(
        store: &api::Store,
        kind: domain::MediaKind,
        title: &str,
        path: &std::path::Path,
        season_ep: Option<(u32, u32)>,
    ) -> domain::FileCoverage {
        std::fs::write(path, "https://fixture.invalid/strm.mkv").unwrap();
        let media_id = domain::MediaId::new();
        store
            .insert_media(&domain::Media {
                id: media_id,
                kind,
                title: title.into(),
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
        let (season, episode) = season_ep.map_or((None, None), |(s, e)| (Some(s), Some(e)));
        let file = store::test_support::publish_fixture_file(
            store,
            &store::test_support::FixtureFile {
                media_id,
                path: path.display().to_string(),
                season,
                episode,
                ..Default::default()
            },
        )
        .unwrap();
        store.file_coverage_by_id(file.file_id).unwrap().unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn paused_remote_reads_keep_strm_probes_out_of_dispatch_channels() {
        let _serial = PROCESS_GATE.lock().await;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let base = std::thread::spawn({
            let root = root.clone();
            move || state(&root)
        })
        .join()
        .unwrap();
        let app = api::router(base.clone());
        assert_eq!(
            remote_reads_request(&app, "PUT", json!({"paused": true})).await,
            json!({"paused": true})
        );
        let store = base.store();
        let movies = root.join("movies");
        let shows = root.join("shows");
        std::fs::create_dir_all(&movies).unwrap();
        std::fs::create_dir_all(&shows).unwrap();
        store
            .create_library(
                domain::MediaKind::Movie,
                "Movies",
                &[movies.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        let tv_lib = store
            .create_library(
                domain::MediaKind::Tv,
                "Shows",
                &[shows.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        store
            .set_library_intro_settings(&tv_lib.id, true, true)
            .unwrap();

        let meta_row = queue_movie_source(
            &base,
            &store,
            &movies.join("meta.strm"),
            0,
            "https://fixture.invalid/meta.mkv",
        );
        let force_row = publish_strm_file(
            &store,
            domain::MediaKind::Movie,
            "Force",
            &movies.join("force.strm"),
            None,
        );
        assert!(base.probe.enqueue_force(api::probe_manager::ProbeUnit {
            row: force_row.clone(),
            kind: domain::MediaKind::Movie,
            force_fingerprint: false,
            reuse_fingerprint_cache: false,
            overwrite_markers: false,
            reuse_media_info_cache: false,
            marker_refresh_id: None,
            job_id: None,
        }));
        let ep_row = publish_strm_file(
            &store,
            domain::MediaKind::Tv,
            "Show",
            &shows.join("Show.S01E01.strm"),
            Some((1, 1)),
        );
        assert!(
            base.probe
                .enqueue_direct_fingerprint(
                    api::probe_manager::ProbeUnit {
                        row: ep_row.clone(),
                        kind: domain::MediaKind::Tv,
                        force_fingerprint: true,
                        reuse_fingerprint_cache: true,
                        overwrite_markers: false,
                        reuse_media_info_cache: true,
                        marker_refresh_id: None,
                        job_id: None,
                    },
                    Some(120_000),
                    ep_row.file.version.source_version.clone(),
                    180,
                )
                .is_some()
        );
        assert_eq!(
            base.probe.queued_ledger_count(),
            0,
            "paused remote reads must keep STRM units out of in-memory dispatch channels"
        );
        for id in [
            meta_row.file.file_id,
            force_row.file.file_id,
            ep_row.file.file_id,
        ] {
            assert_eq!(
                store
                    .active_probe_unit_for_ledger(&id.to_string())
                    .unwrap()
                    .unwrap()
                    .status,
                "queued"
            );
        }
        remote_reads_request(&app, "PUT", json!({"paused": false})).await;
        base.probe.shutdown_workers().await.unwrap();
    }
}

mod fingerprint_order {
    use super::*;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const FP_SETTINGS: &str = "/api/v1/settings/probe/fingerprint";
    const FP_STATUS: &str = "/api/v1/probe/fingerprint/status";

    async fn fp_req(
        app: &axum::Router,
        method: &str,
        path: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let resp = app
            .clone()
            .oneshot(common::request(
                method,
                path,
                Some("management-secret"),
                body,
            ))
            .await
            .unwrap();
        let status = resp.status();
        let data = common::json_data(resp).await;
        (status, data)
    }

    struct GateFingerprint {
        active: AtomicUsize,
        max_active: AtomicUsize,
        release: AtomicBool,
        started_tx: Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>>,
    }

    impl GateFingerprint {
        fn new() -> (Arc<Self>, tokio::sync::mpsc::UnboundedReceiver<String>) {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            (
                Arc::new(Self {
                    active: AtomicUsize::new(0),
                    max_active: AtomicUsize::new(0),
                    release: AtomicBool::new(false),
                    started_tx: Mutex::new(Some(tx)),
                }),
                rx,
            )
        }
    }

    impl marker::FingerprintEngine for GateFingerprint {
        fn extract_at(
            &self,
            _path: &Path,
            _start_secs: u32,
            _duration_secs: u32,
            _control: &marker::WorkControl,
        ) -> Result<marker::AudioFingerprint, String> {
            Ok((0..300).map(|i| i as u32 + 1).collect())
        }

        fn find_common_segment(
            &self,
            _first: &[u32],
            _second: &[u32],
            _min_duration_secs: f32,
            _max_duration_secs: f32,
        ) -> Option<marker::CommonSegment> {
            None
        }
    }

    impl marker::FingerprintCaptureEngine for GateFingerprint {
        fn capture_window_controlled(
            &self,
            request: &marker::CaptureRequest,
            control: &marker::WorkControl,
        ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(now, Ordering::SeqCst);
            if let Some(tx) = self.started_tx.lock().as_ref() {
                let _ = tx.send(request.path.display().to_string());
            }
            while !self.release.load(Ordering::Acquire) {
                if control.is_cancelled() {
                    self.active.fetch_sub(1, Ordering::SeqCst);
                    return Err(marker::CaptureFailure {
                        kind: marker::CaptureFailureKind::Cancelled,
                        message: "cancelled".into(),
                        metrics: marker::CaptureMetrics::default(),
                    });
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            self.active.fetch_sub(1, Ordering::SeqCst);
            let dur_ms = request.window.duration_ms();
            let num_words = (dur_ms / 120).max(32) as usize;
            Ok(marker::CapturedFingerprint {
                window: request.window.clone(),
                words: (0..num_words).map(|i| i as u32 + 1).collect(),
                pcm_duration_ms: Some(dur_ms),
                metrics: marker::CaptureMetrics {
                    time_mapping_version: 3,
                    pcm_frame_ms: 20,
                    audio_stream_index: Some(0),
                    pcm_timeline: marker::PcmTimeline::Contiguous,
                    contiguous_pcm_start_ms: Some(request.window.start_ms),
                    elapsed_ms: 1,
                    pcm_bytes: (num_words * 4) as u64,
                    ..Default::default()
                },
            })
        }

        fn capture_window_from_source_controlled(
            &self,
            request: &marker::CaptureRequest,
            _source: &marker::CaptureSourceFacts,
            control: &marker::WorkControl,
        ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
            self.capture_window_controlled(request, control)
        }

        fn capture_window(
            &self,
            request: &marker::CaptureRequest,
        ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
            self.capture_window_controlled(request, &marker::WorkControl::default())
        }
    }

    fn seed_tv_episodes_with_cached_meta(
        store: &api::Store,
        root: &Path,
        episodes: &[u32],
    ) -> (String, domain::MediaId, Vec<domain::LedgerId>) {
        let tv_root = root.join("tv_order");
        std::fs::create_dir_all(&tv_root).unwrap();
        let lib = store
            .create_library(
                domain::MediaKind::Tv,
                "TV Order",
                &[tv_root.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        store
            .set_library_intro_settings(&lib.id, true, true)
            .unwrap();
        let media_id = domain::MediaId::new();
        store
            .insert_media(&domain::Media {
                id: media_id,
                kind: domain::MediaKind::Tv,
                title: "Order Test".into(),
                year: Some(2025),
                original_title: None,
                aliases: Vec::new(),
                tmdb_id: None,
                douban_id: None,
                tvdb_id: None,
                bangumi_id: None,
                anilist_id: None,
            })
            .unwrap();
        let mut ids = Vec::new();
        for &ep in episodes {
            let path = tv_root.join(format!("Order.S01E{ep:02}.mkv"));
            std::fs::write(&path, format!("ep-{ep}")).unwrap();
            let fid = domain::LedgerId::new();
            let sv = api::fingerprint_job::current_source_version(&path);
            store
                .insert_scanned_files(
                    &[store::ScannedLedger {
                        file_id: fid,
                        media_id,
                        path: path.to_string_lossy().into_owned(),
                        units: vec![domain::UnitKey::new(1, ep as i32)],
                        resolution: Some("1080p".into()),
                        codec: None,
                        hdr: None,
                        quality_source: domain::QualitySource::Release,
                        confidence: domain::Confidence::High,
                        filter_score: None,
                        source_version: sv.clone(),
                        source_digest: None,
                        size_bytes: None,
                        created_ns: None,
                        modified_ns: None,
                        artwork: Default::default(),
                        observations: Vec::new(),
                    }],
                    1,
                )
                .unwrap();
            store
                .put_file_meta_versioned(
                    &fid.to_string(),
                    &library::Tracks {
                        video: Some(Default::default()),
                        audio: vec![library::AudioTrack {
                            stream_index: Some(0),
                            codec: Some("aac".into()),
                            channels: Some(2),
                            is_default: true,
                            capture_source: Some(marker::CaptureSourceFacts {
                                audio_stream_index: 0,
                                format_start_time_us: Some(0),
                                stream_start_pts: Some(0),
                                stream_time_base: Some("1/16000".into()),
                                codec_name: Some("aac".into()),
                                native_sample_rate: Some(48_000),
                                audio_channels: Some(2),
                                provenance: "fixture".into(),
                            }),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                    Some(&sv),
                    Some(1_500_000),
                )
                .unwrap();
            ids.push(fid);
        }
        (lib.id, media_id, ids)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn fingerprint_settings_late_put_does_not_overwrite_newer_pause_and_worker_limit() {
        let _serial = PROCESS_GATE.lock().await;
        let root = tempfile::tempdir().unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let entered = Arc::new(Mutex::new(Some(entered_tx)));
        let release = Arc::new(Mutex::new(Some(release_rx)));
        let st = state(root.path()).with_fingerprint_settings_after_write_barrier(Arc::new(
            move |workers, paused| {
                if workers == 4 && !paused {
                    if let Some(tx) = entered.lock().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release.lock().take() {
                        let _ = rx.recv_timeout(Duration::from_secs(5));
                    }
                }
            },
        ));
        let app = api::router(st.clone());

        let app_a = app.clone();
        let req_a = tokio::spawn(async move {
            fp_req(
                &app_a,
                "PUT",
                FP_SETTINGS,
                json!({"workers": 4, "paused": false}),
            )
            .await
        });
        tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(5)))
            .await
            .unwrap()
            .expect("request A must reach post-write barrier");

        let (st_b, _) = fp_req(
            &app,
            "PUT",
            FP_SETTINGS,
            json!({"workers": 1, "paused": true}),
        )
        .await;
        assert_eq!(st_b, StatusCode::OK);

        release_tx.send(()).unwrap();
        let (st_a, _) = req_a.await.unwrap();
        assert_eq!(st_a, StatusCode::OK);

        let (_, saved) = fp_req(&app, "GET", FP_SETTINGS, Value::Null).await;
        let (_, status) = fp_req(&app, "GET", FP_STATUS, Value::Null).await;
        assert_eq!(saved["workers"], status["workers"]);
        assert_eq!(saved["paused"], status["paused"]);
        assert_eq!(status["workers"], 1);
        assert_eq!(status["paused"], true);
        st.probe.shutdown_workers().await.unwrap();

        // Restarted ApiState must read back the exact same persisted settings.
        let restarted = state(root.path());
        let restarted_app = api::router(restarted.clone());
        let (_, after_restart) = fp_req(&restarted_app, "GET", FP_SETTINGS, Value::Null).await;
        let (_, restart_status) = fp_req(&restarted_app, "GET", FP_STATUS, Value::Null).await;
        assert_eq!(after_restart, json!({"workers": 1, "paused": true}));
        assert_eq!(restart_status["workers"], 1);
        assert_eq!(restart_status["paused"], true);
        restarted.probe.shutdown_workers().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn fingerprint_settings_late_pause_does_not_drain_or_clobber_newer_resume() {
        let _serial = PROCESS_GATE.lock().await;
        let root = tempfile::tempdir().unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let entered = Arc::new(Mutex::new(Some(entered_tx)));
        let release = Arc::new(Mutex::new(Some(release_rx)));
        let (fp_engine, mut started_rx) = GateFingerprint::new();
        fp_engine.release.store(true, Ordering::Release);

        let base = state(root.path());
        base.probe.shutdown_workers().await.unwrap();
        let st = base
            .with_probe_engines(
                fp_engine.clone(),
                fp_engine.clone(),
                Arc::new(HeldTracks(tokio::sync::mpsc::unbounded_channel().0)),
            )
            .unwrap()
            .with_fingerprint_settings_after_write_barrier(Arc::new(move |_workers, paused| {
                if paused {
                    if let Some(tx) = entered.lock().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release.lock().take() {
                        let _ = rx.recv_timeout(Duration::from_secs(5));
                    }
                }
            }));
        assert!(st.probe.try_start_workers());
        let app = api::router(st.clone());

        let (_lib, media_id, fids) =
            seed_tv_episodes_with_cached_meta(&st.store(), root.path(), &[1]);
        let app_a = app.clone();
        let req_pause = tokio::spawn(async move {
            fp_req(&app_a, "POST", "/api/v1/probe/fingerprint/pause", json!({})).await
        });
        tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(5)))
            .await
            .unwrap()
            .expect("pause request must reach post-write barrier");

        // Enqueue a fingerprint job while paused, then resume before the older pause returns.
        assert!(
            st.store()
                .create_probe_job(
                    "fp-after-resume",
                    "fingerprint_probe",
                    &media_id.to_string(),
                    Some(1),
                    &format!("ledger:{}", fids[0]),
                    &[store::ProbeJobUnitSpec {
                        ledger_id: &fids[0].to_string(),
                        kind: "tv",
                        force_fingerprint: true,
                        reuse_fingerprint_cache: false,
                        overwrite_markers: true,
                        reuse_media_info_cache: true,
                    }],
                )
                .unwrap()
        );

        let (st_res, _) = fp_req(&app, "POST", "/api/v1/probe/fingerprint/resume", json!({})).await;
        assert_eq!(st_res, StatusCode::OK);
        release_tx.send(()).unwrap();
        let (st_p, _) = req_pause.await.unwrap();
        assert_eq!(st_p, StatusCode::OK);

        let (_, saved) = fp_req(&app, "GET", FP_SETTINGS, Value::Null).await;
        let (_, status) = fp_req(&app, "GET", FP_STATUS, Value::Null).await;
        assert_eq!(saved["paused"], false);
        assert_eq!(status["paused"], false);

        // The queued fingerprint job must actually run and complete after resume.
        tokio::time::timeout(Duration::from_secs(5), started_rx.recv())
            .await
            .expect("resumed fingerprint work must start")
            .unwrap();
        st.probe.shutdown_workers().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn fingerprint_worker_decrease_and_paused_explicit_detect_exemption() {
        let _serial = PROCESS_GATE.lock().await;
        let root = tempfile::tempdir().unwrap();
        let (fp_engine, mut started_rx) = GateFingerprint::new();
        let base = state(root.path());
        base.probe.shutdown_workers().await.unwrap();
        let st = base
            .with_probe_engines(
                fp_engine.clone(),
                fp_engine.clone(),
                Arc::new(HeldTracks(tokio::sync::mpsc::unbounded_channel().0)),
            )
            .unwrap();
        assert!(st.probe.try_start_workers());
        let app = api::router(st.clone());

        let (st_put, _) = fp_req(
            &app,
            "PUT",
            FP_SETTINGS,
            json!({"workers": 2, "paused": false}),
        )
        .await;
        assert_eq!(st_put, StatusCode::OK);

        let (lib_id, media_id, fids) =
            seed_tv_episodes_with_cached_meta(&st.store(), root.path(), &[1, 2, 3, 4]);
        for (idx, fid) in fids[..3].iter().enumerate() {
            let jid = format!("fp-lim-{idx}");
            assert!(
                st.store()
                    .create_probe_job(
                        &jid,
                        "fingerprint_probe",
                        &media_id.to_string(),
                        Some(1),
                        &format!("ledger:{fid}"),
                        &[store::ProbeJobUnitSpec {
                            ledger_id: &fid.to_string(),
                            kind: "tv",
                            force_fingerprint: true,
                            reuse_fingerprint_cache: false,
                            overwrite_markers: true,
                            reuse_media_info_cache: true,
                        }],
                    )
                    .unwrap()
            );
        }
        st.probe.wake_dispatch();

        for _ in 0..2 {
            tokio::time::timeout(Duration::from_secs(5), started_rx.recv())
                .await
                .expect("two workers must start")
                .unwrap();
        }
        assert_eq!(fp_engine.active.load(Ordering::SeqCst), 2);

        // Decreasing workers to 1 must NOT interrupt active 2, and 3rd must not start while 2 active.
        let (st_dec, _) = fp_req(
            &app,
            "PUT",
            FP_SETTINGS,
            json!({"workers": 1, "paused": false}),
        )
        .await;
        assert_eq!(st_dec, StatusCode::OK);
        assert!(
            tokio::time::timeout(Duration::from_millis(120), started_rx.recv())
                .await
                .is_err(),
            "3rd unit must wait while active >= new limit 1"
        );
        fp_engine.release.store(true, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(5), started_rx.recv())
            .await
            .expect("3rd unit must run once active drops below 1")
            .unwrap();

        // Pause queue and verify explicit single-episode detect still runs as pause-exempt.
        let (st_pause, _) =
            fp_req(&app, "POST", "/api/v1/probe/fingerprint/pause", json!({})).await;
        assert_eq!(st_pause, StatusCode::OK);
        let (st_det, _) = fp_req(
            &app,
            "POST",
            &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect"),
            json!({"season": 1, "episode": 4, "file_id": fids[3].to_string(), "mode": "recapture"}),
        )
        .await;
        assert_eq!(st_det, StatusCode::OK);
        tokio::time::timeout(Duration::from_secs(5), started_rx.recv())
            .await
            .expect("explicit detect must remain pause-exempt")
            .unwrap();
        st.probe.shutdown_workers().await.unwrap();
    }
}
mod stale_startup {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_startup_does_not_publish_a_stale_pause_snapshot() {
        let _serial = PROCESS_GATE.lock().await;
        let root = tempfile::tempdir().unwrap();
        let state = state(root.path());
        let handle = tokio::runtime::Handle::current();
        let (loaded_tx, loaded_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker_state = state.clone();
        let worker = std::thread::spawn(move || {
            let _entered = handle.enter();
            worker_state
                .store()
                .with_read_snapshot(&[store::Db::App], Duration::from_secs(5), || {
                    assert_eq!(
                        worker_state
                            .store()
                            .get_setting("probe.remote_reads")
                            .unwrap(),
                        None
                    );
                    loaded_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    assert!(worker_state.probe.try_start_workers());
                })
                .unwrap();
        });
        loaded_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            remote_reads_request(&api::router(state.clone()), "PUT", json!({"paused": true})).await,
            json!({"paused": true})
        );
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        assert!(marker::media_read::remote_reads_paused());
        state.probe.shutdown_workers().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn startup_does_not_clobber_concurrent_resume_remote_reads() {
        let _serial = PROCESS_GATE.lock().await;
        let root = tempfile::tempdir().unwrap();
        let root_path = root.path().to_path_buf();
        let media_dir = root.path().join("remote-resume");
        std::fs::create_dir_all(&media_dir).unwrap();

        // Persist `paused: true` and queue a `.strm` probe before workers start.
        let (waiting, mut wait_rx) = tokio::sync::mpsc::unbounded_channel();
        let (reads, mut read_rx) = tokio::sync::mpsc::unbounded_channel();
        let unstarted = std::thread::spawn(move || state(&root_path))
            .join()
            .unwrap()
            .with_probe_engines(
                Arc::new(marker::ChromaprintEngine),
                Arc::new(marker::ChromaprintEngine),
                Arc::new(GatedTracks {
                    waiting,
                    reads: HeldTracks(reads),
                }),
            )
            .unwrap();
        let app = api::router(unstarted.clone());
        assert_eq!(
            remote_reads_request(&app, "PUT", json!({"paused": true})).await,
            json!({"paused": true})
        );
        let store = unstarted.store();
        store
            .create_library(
                domain::MediaKind::Movie,
                "RemoteResume",
                &[media_dir.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        let strm_path = media_dir.join("resume_me.strm");
        let queued = queue_movie_source(
            &unstarted,
            &store,
            &strm_path,
            0,
            "https://fixture.invalid/resume_me.mkv",
        );

        // Interleave `PUT {"paused": false}` between startup reading persisted `paused: true`
        // and completing worker startup.
        let handle = tokio::runtime::Handle::current();
        let (loaded_tx, loaded_rx) = std::sync::mpsc::channel();
        let (resumed_tx, resumed_rx) = std::sync::mpsc::channel();
        let worker_state = unstarted.clone();
        let starter = std::thread::spawn(move || {
            let _entered = handle.enter();
            assert!(worker_state.probe.try_start_workers_observed(|| {
                loaded_tx.send(()).unwrap();
                resumed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            }));
        });
        loaded_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            remote_reads_request(&app, "PUT", json!({"paused": false})).await,
            json!({"paused": false})
        );
        resumed_tx.send(()).unwrap();
        starter.join().unwrap();

        // The queued STRM task must genuinely acquire its remote read permit and finish.
        let _ = tokio::time::timeout(Duration::from_secs(3), wait_rx.recv()).await;
        let (started_path, release) = tokio::time::timeout(Duration::from_secs(5), read_rx.recv())
            .await
            .expect("STRM task must acquire a remote read permit after concurrent resume")
            .unwrap();
        assert_eq!(started_path, queued.file.path);
        release.send(()).unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if store
                .active_probe_unit_for_ledger(&queued.file.file_id.to_string())
                .unwrap()
                .is_none()
            {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            store
                .file_coverage_by_id(queued.file.file_id)
                .unwrap()
                .unwrap()
                .file
                .duration_ms
                .is_some()
        );
        unstarted.probe.shutdown_workers().await.unwrap();
    }
}
mod standby {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn promoted_standby_uses_recent_remote_pause() {
        let _serial = PROCESS_GATE.lock().await;
        let root = tempfile::tempdir().unwrap();
        let primary = state(root.path());
        let standby = api::ApiState::new_arc_with_admin_bootstrap_writable(
            primary.store(),
            indexer::RegistrySnapshot::builtin().unwrap(),
            Arc::new(common::Fixtures {
                requests: Mutex::new(Vec::new()),
                bodies: HashMap::new(),
            }),
            Arc::new(MemoryDownloader::new(root.path().join("dl"))),
            api::bootstrap_credentials::AdminBootstrapAction::Keep {
                cli_token: "management-secret".into(),
            },
            false,
        )
        .unwrap();
        remote_reads_request(
            &api::router(primary.clone()),
            "PUT",
            json!({"paused": true}),
        )
        .await;
        assert_eq!(
            remote_reads_request(&api::router(primary.clone()), "GET", Value::Null).await,
            json!({"paused": true})
        );
        primary.probe.shutdown_workers().await.unwrap();
        assert_eq!(
            remote_reads_request(&api::router(standby.clone()), "GET", Value::Null).await,
            json!({"paused": true})
        );
        standby.ensure_writable_runtime_started().unwrap();

        let path = root.path().join("movie.strm");
        let stop = marker::WorkControl::default();
        let waiter = tokio::task::spawn_blocking({
            let stop = stop.clone();
            move || marker::media_read::acquire_media_read(&path, &stop).is_ok()
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        stop.cancel();
        let admitted = waiter.await.unwrap();
        standby.probe.shutdown_workers().await.unwrap();
        assert!(!admitted, "takeover ignored the saved pause");
    }
}
