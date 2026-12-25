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
use tower::ServiceExt;

mod artwork_writes {
    use super::*;

    fn json_request(
        method: &str,
        uri: &str,
        token: &str,
        body: serde_json::Value,
    ) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    #[test]
    fn artwork_mutations_require_a_filesystem_worker_before_writing() {
        for upload in [false, true] {
            let f = Fixture::new();
            let source = f._dir.path().join("candidate.jpg");
            std::fs::write(&source, b"candidate").unwrap();
            let target = f.file.path.parent().unwrap().join("poster.jpg");
            let reservations = (
                f.state.fs_work.try_reserve().unwrap(),
                f.state.fs_work.try_reserve().unwrap(),
            );
            let (action, body) = if upload {
                (
                    "upload",
                    serde_json::json!({"data_url":"data:image/jpeg;base64,Y2FuZGlkYXRl"}),
                )
            } else {
                (
                    "select",
                    serde_json::json!({"file_path":source.display().to_string()}),
                )
            };
            let uri = format!(
                "/api/v1/libraries/{}/items/{}/artwork/{action}",
                f.file.library_id, f.file.media_id
            );
            let response = runtime()
                .block_on(
                    router(f.state.clone()).oneshot(json_request("POST", &uri, &f.token, body)),
                )
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "{action}"
            );
            assert!(!target.exists());
            assert!(
                f.state
                    .store()
                    .get_setting(&format!("artwork.{}", f.file.media_id))
                    .unwrap()
                    .is_none()
            );
            drop(reservations);
        }
    }

    struct ObservedFiles(Arc<Store>);
    impl api::file_stat_read::FileStatRead for ObservedFiles {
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
                "artwork observation held Store across filesystem work"
            );
            std::thread::sleep(Duration::from_millis(10));
            path.is_file()
        }
    }

    #[test]
    fn uploaded_artwork_observation_allows_other_store_reads_and_records_its_file() {
        let mut f = Fixture::new();
        f.state = f
            .state
            .clone()
            .with_file_stat_read(Arc::new(ObservedFiles(f.state.store())));
        let uri = format!(
            "/api/v1/libraries/{}/items/{}/artwork/upload",
            f.file.library_id, f.file.media_id
        );
        let response = runtime()
            .block_on(router(f.state.clone()).oneshot(json_request(
                "POST",
                &uri,
                &f.token,
                serde_json::json!({"data_url":"data:image/jpeg;base64,Y2FuZGlkYXRl"}),
            )))
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let handle = f.state.store();
        let store = handle.as_ref();
        let file = store.file_coverage_by_id(f.file.file_id).unwrap().unwrap();
        assert!(file.file.poster_path.is_some());
        assert_eq!(
            std::fs::read(file.file.poster_path.unwrap()).unwrap(),
            b"candidate"
        );
    }
}
mod chapter_capacity {
    use super::*;

    struct ChapterGate {
        entered: parking_lot::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        released: parking_lot::Mutex<bool>,
        changed: parking_lot::Condvar,
    }

    impl api::marker_resolver::ChapterProbe for ChapterGate {
        fn probe(&self, _: &std::path::Path) -> Option<Vec<marker::Chapter>> {
            if let Some(entered) = self.entered.lock().take() {
                let _ = entered.send(());
            }
            let mut released = self.released.lock();
            self.changed.wait_while_for(
                &mut released,
                |released| !*released,
                Duration::from_secs(10),
            );
            assert!(*released, "test must release the chapter probe");
            Some(Vec::new())
        }
    }

    struct ReleaseChapters(Arc<ChapterGate>);
    impl Drop for ReleaseChapters {
        fn drop(&mut self) {
            *self.0.released.lock() = true;
            self.0.changed.notify_all();
        }
    }

    #[test]
    fn background_chapter_probe_cannot_reject_foreground_playback_session() {
        let mut f = Fixture::new();
        let (entered, started) = tokio::sync::oneshot::channel();
        let gate = Arc::new(ChapterGate {
            entered: parking_lot::Mutex::new(Some(entered)),
            released: parking_lot::Mutex::new(false),
            changed: parking_lot::Condvar::new(),
        });
        let release = ReleaseChapters(gate.clone());
        f.state = f
            .state
            .with_http_work(Arc::new(api::blocking_budget::BlockingBudget::new(1)))
            .with_chapter_probe(gate);
        let store = f.state.store();
        let row = store.file_coverage_by_id(f.file.file_id).unwrap().unwrap();
        let media = store.get_media(f.file.media_id).unwrap().unwrap();
        runtime().block_on(async {
            let state = f.state.clone();
            let background = tokio::spawn(async move {
                api::marker_resolver::resolve_item_chapters(
                    &state,
                    &row,
                    domain::UnitKey::WHOLE,
                    &media,
                    None,
                )
                .await
            });
            tokio::time::timeout(Duration::from_secs(3), started)
                .await
                .expect("chapter probe should enter")
                .unwrap();
            let response = router(f.state.clone())
                .oneshot(
                    Request::post("/api/v1/playback/sessions")
                        .header("authorization", format!("Bearer {}", f.token))
                        .header("content-type", "application/json")
                        .body(Body::from(
                            serde_json::json!({
                                "media_item_id": f.file.media_id,
                                "device_id": "foreground-playback"
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            let session_status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let session: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let heartbeat = router(f.state.clone())
                .oneshot(
                    Request::post("/api/v1/playback/progress")
                        .header("authorization", format!("Bearer {}", f.token))
                        .header("content-type", "application/json")
                        .body(Body::from(
                            serde_json::json!({
                                "media_item_id": f.file.media_id,
                                "file_id": session["data"]["file_id"],
                                "play_session_id": session["data"]["play_session_id"],
                                "device_id": "foreground-playback",
                                "event": "start", "event_sequence": 1,
                                "position_ms": 0, "duration_ms": 120_000
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            drop(release);
            background.await.unwrap();
            assert_eq!(session_status, StatusCode::OK);
            assert_eq!(heartbeat.status(), StatusCode::OK);
            assert!(
                store
                    .get_cached_chapters(&f.file.file_id.to_string())
                    .unwrap()
                    .is_some()
            );
        });
    }
}
mod images {
    use super::*;

    fn artwork(f: &Fixture) -> Vec<String> {
        let parent = f.file.path.parent().unwrap();
        for name in ["poster.jpg", "fanart.jpg", "fixture-thumb.jpg"] {
            std::fs::write(parent.join(name), b"image bytes").unwrap();
        }
        let handle = f.state.store();
        let store = handle.as_ref();
        let library = store
            .get_library(&f.file.library_id.to_string())
            .unwrap()
            .unwrap();
        store
            .compare_set_library_cover(
                &library.id,
                library.cover_revision,
                Some(&parent.join("poster.jpg").display().to_string()),
                "manual",
            )
            .unwrap();
        vec![
            format!("/api/v1/posters/{}", f.file.file_id),
            format!("/api/v1/fanart/{}", f.file.file_id),
            format!("/api/v1/stills/{}", f.file.file_id),
            chapter_image(f, store),
            format!("/api/v1/libraries/{}/cover", f.file.library_id),
        ]
    }

    fn chapter_image(f: &Fixture, store: &Store) -> String {
        store
            .set_library_switch_settings(
                &f.file.library_id.to_string(),
                None,
                None,
                Some(true),
                None,
                None,
            )
            .unwrap();
        store
            .put_cached_chapters(
                &f.file.file_id.to_string(),
                &[library::ChapterMarker {
                    start_ms: 0,
                    end_ms: 10_000,
                    title: None,
                    marker_type: None,
                    synthetic: false,
                }],
            )
            .unwrap();
        let current = store
            .current_chapter_frame_task(f.file.file_id)
            .unwrap()
            .unwrap();
        let claim = store
            .claim_chapter_frame_task(&current.task.id)
            .unwrap()
            .unwrap();
        let artifact = claim.targets[0].candidate.as_ref().unwrap();
        let path = api::chapter_frame_service::chapter_frame_artifact_path(
            &f.file.path,
            &claim.generation,
            0,
            artifact,
        );
        image::RgbImage::from_pixel(2, 2, image::Rgb([30, 60, 90]))
            .save_with_format(path, image::ImageFormat::Jpeg)
            .unwrap();
        assert!(
            store
                .finish_chapter_frame_attempt(
                    &claim.task.id,
                    claim.attempt,
                    &[store::ChapterFrameTargetResult {
                        index: 0,
                        ready: true,
                        error: None
                    },]
                )
                .unwrap()
        );
        format!(
            "/api/v1/chapters/{}/0?generation={}&artifact={}-{}",
            f.file.file_id, claim.generation, artifact.attempt, artifact.id
        )
    }

    fn image_request(uri: &str) -> Request<Body> {
        Request::builder().uri(uri).body(Body::empty()).unwrap()
    }

    #[test]
    fn native_artwork_routes_remain_public_and_keep_executor_responsive() {
        let f = Fixture::new();
        for uri in artwork(&f) {
            let handle = f.state.store();
            let (tx, rx) = std::sync::mpsc::channel();
            let holder = std::thread::spawn(move || {
                let _guard =
                    crate::writer_hold::WriterHold::acquire(handle.clone(), store::Db::Library);
                tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(500));
            });
            rx.recv_timeout(Duration::from_secs(2)).unwrap();
            let (response, elapsed) = runtime().block_on(async {
                let started = Instant::now();
                tokio::join!(
                    router(f.state.clone()).oneshot(image_request(&uri)),
                    async {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        started.elapsed()
                    }
                )
            });
            holder.join().unwrap();
            assert_eq!(response.unwrap().status(), StatusCode::OK, "{uri}");
            assert!(
                elapsed < Duration::from_millis(200),
                "{uri} parked timer for {elapsed:?}"
            );
        }
    }

    struct SlowImageFiles;
    impl api::file_stat_read::FileStatRead for SlowImageFiles {
        fn read_nfo(&self, _: &std::path::Path) -> Option<library::NfoMeta> {
            None
        }
        fn metadata(&self, path: &std::path::Path) -> std::io::Result<std::fs::Metadata> {
            std::fs::metadata(path)
        }
        fn is_file(&self, path: &std::path::Path) -> bool {
            std::thread::sleep(Duration::from_millis(40));
            path.is_file()
        }
    }

    #[test]
    fn concurrent_native_images_queue_within_the_dedicated_read_budget() {
        let mut f = Fixture::new();
        let uris = artwork(&f);
        f.state = f.state.with_file_stat_read(Arc::new(SlowImageFiles));
        runtime().block_on(async {
            let mut requests = tokio::task::JoinSet::new();
            for i in 0..24 {
                let app = router(f.state.clone());
                let uri = uris[i % 3].clone();
                requests
                    .spawn(async move { app.oneshot(image_request(&uri)).await.unwrap().status() });
            }
            while let Some(status) = requests.join_next().await {
                assert_eq!(status.unwrap(), StatusCode::OK);
            }
        });
        assert_eq!(f.state.fs_work.available_permits(), 2);
    }

    #[test]
    fn missing_episode_still_does_not_serve_the_backdrop() {
        let f = Fixture::new();
        std::fs::write(
            f.file.path.parent().unwrap().join("fanart.jpg"),
            b"backdrop",
        )
        .unwrap();
        let uri = format!("/api/v1/stills/{}", f.file.file_id);
        let response = runtime()
            .block_on(router(f.state.clone()).oneshot(image_request(&uri)))
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    struct StalledImageFiles;
    impl api::file_stat_read::FileStatRead for StalledImageFiles {
        fn read_nfo(&self, _: &std::path::Path) -> Option<library::NfoMeta> {
            None
        }
        fn metadata(&self, path: &std::path::Path) -> std::io::Result<std::fs::Metadata> {
            std::fs::metadata(path)
        }
        fn is_file(&self, path: &std::path::Path) -> bool {
            std::thread::sleep(Duration::from_secs(2));
            path.is_file()
        }
    }

    #[test]
    fn slow_native_sidecar_read_has_a_bounded_response_time() {
        let mut f = Fixture::new();
        let uris = artwork(&f);
        f.state = f.state.with_file_stat_read(Arc::new(StalledImageFiles));
        let response = runtime().block_on(async {
            tokio::time::timeout(
                Duration::from_millis(1500),
                router(f.state.clone()).oneshot(image_request(&uris[0])),
            )
            .await
        });
        assert_eq!(
            response
                .expect(
                    "slow sidecar reads must free the browser connection within the image deadline"
                )
                .unwrap()
                .status(),
            StatusCode::GATEWAY_TIMEOUT
        );
    }

    #[test]
    fn cached_native_images_do_not_wait_for_maintenance_filesystem_work() {
        let f = Fixture::new();
        let uris = artwork(&f);
        let one = f.state.fs_work.try_reserve().unwrap();
        let two = f.state.fs_work.try_reserve().unwrap();
        runtime().block_on(async {
            for uri in uris {
                let response = tokio::time::timeout(
                    Duration::from_millis(500),
                    router(f.state.clone()).oneshot(image_request(&uri)),
                )
                .await;
                assert_eq!(
                    response
                        .expect("cached images must not queue behind directory scans")
                        .unwrap()
                        .status(),
                    StatusCode::OK
                );
            }
        });
        drop((one, two));
    }
}
mod read_queue {
    use super::*;

    #[test]
    fn maintenance_reads_wait_for_filesystem_capacity_then_succeed() {
        let f = Fixture::new();
        f.state
            .store()
            .insert_unidentified(f.file.path.display().to_string(), domain::Confidence::Low)
            .unwrap();
        let library = f.file.library_id;
        let media = f.file.media_id;
        for uri in [
            "/api/v1/unidentified".to_string(),
            "/api/v1/ledger".to_string(),
            "/api/v1/fs/browse?path=/tmp".to_string(),
            format!("/api/v1/libraries/{library}/duplicates"),
            format!("/api/v1/libraries/{library}/items/{media}/reidentification-preview"),
        ] {
            let one = f.state.fs_work.try_reserve().unwrap();
            let two = f.state.fs_work.try_reserve().unwrap();
            let app = router(f.state.clone());
            runtime().block_on(async {
                let mut read = tokio::spawn(app.oneshot(request("GET", &uri, &f.token)));
                let early = tokio::time::timeout(Duration::from_millis(100), &mut read).await;
                drop((one, two));
                assert!(early.is_err(), "{uri} must queue instead of returning 503");
                let response = tokio::time::timeout(Duration::from_secs(2), read)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK, "{uri}");
                if uri == "/api/v1/unidentified" {
                    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                        .await
                        .unwrap();
                    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(body["data"][0]["total_size_bytes"], 7);
                }
            });
        }
    }

    #[test]
    fn empty_unidentified_returns_while_filesystem_capacity_is_exhausted() {
        let f = Fixture::new();
        let _one = f.state.fs_work.try_reserve().unwrap();
        let _two = f.state.fs_work.try_reserve().unwrap();
        runtime().block_on(async {
            let response = tokio::time::timeout(
                Duration::from_secs(1),
                router(f.state.clone()).oneshot(request("GET", "/api/v1/unidentified", &f.token)),
            )
            .await
            .expect("empty list should not wait for filesystem capacity")
            .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["data"], serde_json::json!([]));
        });
    }
}
mod resolvers {
    use super::*;

    #[test]
    fn cached_marker_resolver_waits_for_store_off_executor() {
        let f = Fixture::new();
        let coverage = {
            let handle = f.state.store();
            let store = handle.as_ref();
            store
                .put_cached_chapters(&f.file.file_id.to_string(), &[])
                .unwrap();
            store.file_coverage_by_id(f.file.file_id).unwrap().unwrap()
        };
        let media = f.state.store().get_media(f.file.media_id).unwrap().unwrap();
        let handle = f.state.store();
        let (tx, rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _guard =
                crate::writer_hold::WriterHold::acquire(handle.clone(), store::Db::Library);
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(500));
        });
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let (chapters, elapsed) = runtime().block_on(async {
            let started = Instant::now();
            tokio::join!(
                api::marker_resolver::resolve_item_chapters(
                    &f.state,
                    &coverage,
                    domain::UnitKey::WHOLE,
                    &media,
                    None
                ),
                async {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    started.elapsed()
                }
            )
        });
        holder.join().unwrap();
        assert!(chapters.is_empty());
        assert!(
            elapsed < Duration::from_millis(200),
            "marker resolver parked timer for {elapsed:?}"
        );
    }

    struct ContendedCoverRenderer {
        store: Arc<Store>,
        entered: parking_lot::Mutex<Option<tokio::sync::oneshot::Sender<Instant>>>,
        holders: Arc<parking_lot::Mutex<Vec<std::thread::JoinHandle<()>>>>,
    }

    impl api::library_cover_service::CoverRenderer for ContendedCoverRenderer {
        fn render(
            &self,
            _: &store::Library,
            _: &[domain::LibraryFile],
            _: &cover_generator::CoverOptions,
        ) -> Result<Option<Vec<u8>>, String> {
            let store = self.store.clone();
            let entered = self.entered.lock().take().unwrap();
            let (locked, acquired) = std::sync::mpsc::channel();
            let holder = std::thread::spawn(move || {
                let _guard =
                    crate::writer_hold::WriterHold::acquire(store.clone(), store::Db::Library);
                locked.send(()).unwrap();
                let _ = entered.send(Instant::now());
                std::thread::sleep(Duration::from_millis(500));
            });
            acquired.recv_timeout(Duration::from_secs(2)).unwrap();
            self.holders.lock().push(holder);
            Ok(Some(b"cover bytes".to_vec()))
        }
    }

    #[test]
    fn explicit_library_cover_cas_keeps_executor_responsive_after_rendering() {
        let mut f = Fixture::new();
        let (entered, started) = tokio::sync::oneshot::channel();
        let holders = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let renderer = ContendedCoverRenderer {
            store: f.state.store(),
            entered: parking_lot::Mutex::new(Some(entered)),
            holders: holders.clone(),
        };
        f.state = f.state.with_cover_service(Arc::new(
            api::library_cover_service::LibraryCoverService::new(Arc::new(renderer)),
        ));
        let uri = format!("/api/v1/libraries/{}/cover/generate", f.file.library_id);
        let (response, elapsed) = runtime().block_on(async {
            tokio::join!(
                router(f.state.clone()).oneshot(
                    Request::post(uri)
                        .header("authorization", format!("Bearer {}", f.token))
                        .header("content-type", "application/json")
                        .body(Body::from("{}"))
                        .unwrap()
                ),
                async {
                    let start = tokio::time::timeout(Duration::from_secs(3), started)
                        .await
                        .unwrap()
                        .unwrap();
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    start.elapsed()
                }
            )
        });
        for holder in std::mem::take(&mut *holders.lock()) {
            holder.join().unwrap();
        }
        assert_eq!(response.unwrap().status(), StatusCode::OK);
        assert!(
            elapsed < Duration::from_millis(200),
            "cover CAS parked timer for {elapsed:?}"
        );
    }

    struct EmptyAfterManual {
        entered: parking_lot::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: parking_lot::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl api::library_cover_service::CoverRenderer for EmptyAfterManual {
        fn render(
            &self,
            _: &store::Library,
            _: &[domain::LibraryFile],
            _: &cover_generator::CoverOptions,
        ) -> Result<Option<Vec<u8>>, String> {
            let _ = self.entered.lock().take().unwrap().send(());
            self.release
                .lock()
                .recv_timeout(Duration::from_secs(3))
                .unwrap();
            Ok(None)
        }
    }

    #[test]
    fn late_empty_auto_render_does_not_change_a_newer_manual_cover_marker() {
        let mut f = Fixture::new();
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        let service = Arc::new(api::library_cover_service::LibraryCoverService::new(
            Arc::new(EmptyAfterManual {
                entered: parking_lot::Mutex::new(Some(entered)),
                release: parking_lot::Mutex::new(released),
            }),
        ));
        f.state = f.state.with_cover_service(service);
        runtime().block_on(async {
            let worker = f.state.clone();
            let id = f.file.library_id.to_string();
            let worker_id = id.clone();
            let auto = tokio::spawn(async move {
                worker
                    .cover_service()
                    .ensure_cover(&worker, &worker_id)
                    .await
            });
            tokio::time::timeout(Duration::from_secs(2), started)
                .await
                .unwrap()
                .unwrap();
            let manual = f
                .state
                .cover_service()
                .replace_cover(&f.state, &id, b"manual".to_vec())
                .await;
            release.send(()).unwrap();
            let manual = manual.unwrap();
            assert!(auto.await.unwrap().unwrap().is_none());
            let handle = f.state.store();
            let store = handle.as_ref();
            assert_eq!(
                store.get_library(&id).unwrap().unwrap().cover_path,
                Some(manual.display().to_string())
            );
            assert_eq!(
                store
                    .get_setting(&format!("library_cover_checked.{id}"))
                    .unwrap()
                    .as_deref(),
                Some("manual")
            );
        });
    }

    #[test]
    fn marker_resolver_does_not_return_a_new_sources_cache_for_a_stale_file_snapshot() {
        let f = Fixture::new();
        let stale = f
            .state
            .store()
            .file_coverage_by_id(f.file.file_id)
            .unwrap()
            .unwrap();
        std::fs::write(&f.file.path, b"new source bytes").unwrap();
        let observed = library::observe_source(&f.file.path).unwrap();
        let handle = f.state.store();
        let store = handle.as_ref();
        let library = f.file.library_id.to_string();
        store
            .replace_file_source(
                &store::library_write::WriteScope {
                    library_id: f.file.library_id,
                    config_revision: store.library_config_revision(&library).unwrap(),
                },
                f.file.file_id,
                &f.file.version,
                &observed,
                1000,
            )
            .unwrap();
        store
            .put_cached_chapters(
                &f.file.file_id.to_string(),
                &[marker::ChapterMarker {
                    start_ms: 10,
                    end_ms: 20,
                    title: Some("new source".into()),
                    marker_type: None,
                    synthetic: false,
                }],
            )
            .unwrap();
        let media = store.get_media(f.file.media_id).unwrap().unwrap();
        let chapters = runtime().block_on(api::marker_resolver::resolve_item_chapters(
            &f.state,
            &stale,
            domain::UnitKey::WHOLE,
            &media,
            None,
        ));
        assert!(
            chapters.is_empty(),
            "stale snapshot returned a new source's chapter cache"
        );
        let refreshed = runtime().block_on(api::marker_resolver::force_refresh_item_chapters(
            &f.state,
            &stale,
            domain::UnitKey::WHOLE,
            &media,
            None,
        ));
        assert!(matches!(
            refreshed,
            Err(api::marker_resolver::ChapterRefreshError::SourceChanged(_))
        ));
        let handle = f.state.store();
        let store = handle.as_ref();
        let retained = store
            .get_cached_chapters(&f.file.file_id.to_string())
            .unwrap()
            .unwrap();
        assert_eq!(retained[0].title.as_deref(), Some("new source"));
    }
}

struct NoFetch;
impl Fetcher for NoFetch {
    fn fetch(&self, _: &FetchRequest) -> Result<String, IndexerError> {
        Err(IndexerError::Fetch("offline".into()))
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    state: ApiState,
    token: String,
    file: domain::LibraryFile,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let state = ApiState::new(
            Store::open(dir.path().join("data")).unwrap(),
            "admin-secret".into(),
            RegistrySnapshot::builtin().unwrap(),
            Arc::new(NoFetch),
            Arc::new(MemoryDownloader::new(dir.path().join("stage"))),
        )
        .unwrap();
        let token = "admin-route-token".to_string();
        let handle = state.store();
        let store = handle.as_ref();
        let user = domain::User {
            id: domain::UserId::new(),
            login: "admin-route".into(),
            enabled: true,
            role: UserRole::Admin,
        };
        store.insert_user_with_password(&user, "password").unwrap();
        store.set_user_token(user.id, &token).unwrap();
        let media = MediaId::new();
        store
            .insert_media(&Media {
                id: media,
                kind: MediaKind::Movie,
                title: "Admin fixture".into(),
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
        let file = store::test_support::publish_fixture_file(
            store,
            &store::test_support::FixtureFile {
                media_id: media,
                path: path.display().to_string(),
                ..Default::default()
            },
        )
        .unwrap();
        Self {
            _dir: dir,
            state,
            token,
            file,
        }
    }

    fn deletion_uri(&self, item: bool) -> String {
        if item {
            format!(
                "/api/v1/libraries/{}/items/{}",
                self.file.library_id, self.file.media_id
            )
        } else {
            format!("/api/v1/ledger/{}?delete_file=true", self.file.file_id)
        }
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn request(method: &str, uri: &str, token: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap()
}

#[test]
fn admin_read_routes_keep_executor_responsive_under_store_contention() {
    for uri in [
        "/api/v1/ledger",
        "/api/v1/unidentified",
        "/api/v1/library/pending-deletions",
    ] {
        let f = Fixture::new();
        let store = f.state.store();
        let (tx, rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _guard = crate::writer_hold::WriterHold::acquire(store.clone(), store::Db::Library);
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(500));
        });
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let app = router(f.state.clone());
        let (response, elapsed) = runtime().block_on(async {
            let started = Instant::now();
            tokio::join!(app.oneshot(request("GET", uri, &f.token)), async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                started.elapsed()
            })
        });
        holder.join().unwrap();
        assert_eq!(response.unwrap().status(), StatusCode::OK, "{uri}");
        assert!(
            elapsed < Duration::from_millis(200),
            "{uri} parked timer for {elapsed:?}"
        );
    }
}

#[test]
fn physical_deletion_refuses_exhausted_filesystem_budget_before_facts_change() {
    for item in [false, true] {
        let f = Fixture::new();
        let _one = f.state.fs_work.try_reserve().unwrap();
        let _two = f.state.fs_work.try_reserve().unwrap();
        let response = runtime()
            .block_on(router(f.state.clone()).oneshot(request(
                "DELETE",
                &f.deletion_uri(item),
                &f.token,
            )))
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let handle = f.state.store();
        let store = handle.as_ref();
        assert!(store.file_coverage_by_id(f.file.file_id).unwrap().is_some());
        assert!(store.list_pending_file_deletions().unwrap().is_empty());
        assert_eq!(std::fs::read(&f.file.path).unwrap(), b"fixture");
    }
}

#[test]
fn physical_deletion_purges_orphan_media_and_finishes_durable_intent() {
    for item in [false, true] {
        let f = Fixture::new();
        let response = runtime()
            .block_on(router(f.state.clone()).oneshot(request(
                "DELETE",
                &f.deletion_uri(item),
                &f.token,
            )))
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let handle = f.state.store();
        let store = handle.as_ref();
        assert!(store.file_coverage_by_id(f.file.file_id).unwrap().is_none());
        assert!(store.list_pending_file_deletions().unwrap().is_empty());
        // Its only file is gone, so the orphan Media is purged too (2026-10-29 E2E).
        assert!(store.get_media(f.file.media_id).unwrap().is_none());
        assert!(!f.file.path.exists());
    }
}

#[test]
fn admin_cleanup_failure_reports_pending_conflict_and_retry_finishes_intent() {
    let f = Fixture::new();
    let db = rusqlite::Connection::open(f.state.store().data_dir().join("library.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_cleanup BEFORE DELETE ON library_files
        BEGIN SELECT RAISE(ABORT,'cleanup unavailable'); END;",
    )
    .unwrap();
    let response = runtime()
        .block_on(router(f.state.clone()).oneshot(request(
            "DELETE",
            &f.deletion_uri(false),
            &f.token,
        )))
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body: serde_json::Value = runtime().block_on(async {
        serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap()
    });
    assert_eq!(body["error"]["code"], "file.delete_pending");
    assert!(!f.file.path.exists());
    assert!(
        f.state
            .store()
            .file_coverage_by_id(f.file.file_id)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        f.state.store().list_pending_file_deletions().unwrap().len(),
        1
    );
    db.execute_batch("DROP TRIGGER fail_cleanup").unwrap();
    let response = runtime()
        .block_on(router(f.state.clone()).oneshot(request(
            "DELETE",
            &f.deletion_uri(false),
            &f.token,
        )))
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        f.state
            .store()
            .file_coverage_by_id(f.file.file_id)
            .unwrap()
            .is_none()
    );
    assert!(
        f.state
            .store()
            .list_pending_file_deletions()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn physical_deletion_preserves_a_source_changed_without_a_new_file_row() {
    for item in [false, true] {
        let f = Fixture::new();
        std::thread::sleep(Duration::from_millis(2));
        std::fs::write(&f.file.path, b"changed").unwrap();
        let response = runtime()
            .block_on(router(f.state.clone()).oneshot(request(
                "DELETE",
                &f.deletion_uri(item),
                &f.token,
            )))
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(std::fs::read(&f.file.path).unwrap(), b"changed");
        assert!(
            f.state
                .store()
                .file_coverage_by_id(f.file.file_id)
                .unwrap()
                .is_some()
        );
        assert!(
            f.state
                .store()
                .list_pending_file_deletions()
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn retransfer_is_budgeted_and_publishes_the_actual_restored_source_version() {
    let f = Fixture::new();
    let source = f._dir.path().join("source.mkv");
    std::fs::write(&source, b"restored source").unwrap();
    let db = rusqlite::Connection::open(f.state.store().data_dir().join("library.db")).unwrap();
    db.execute("UPDATE library_files SET source_path=?2,presence_state='missing',missing_at=1 WHERE file_id=?1",
        rusqlite::params![f.file.file_id.to_string(),source.display().to_string()]).unwrap();
    std::fs::remove_file(&f.file.path).unwrap();
    let uri = format!("/api/v1/ledger/{}/retransfer", f.file.file_id);
    let one = f.state.fs_work.try_reserve().unwrap();
    let two = f.state.fs_work.try_reserve().unwrap();
    let response = runtime()
        .block_on(router(f.state.clone()).oneshot(request("POST", &uri, &f.token)))
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!f.file.path.exists());
    drop((one, two));
    let response = runtime()
        .block_on(router(f.state.clone()).oneshot(request("POST", &uri, &f.token)))
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(std::fs::read(&f.file.path).unwrap(), b"restored source");
    let observed = library::observe_source(&f.file.path).unwrap();
    let current = f
        .state
        .store()
        .file_coverage_by_id(f.file.file_id)
        .unwrap()
        .unwrap();
    assert_eq!(current.file.file_id, f.file.file_id);
    assert_eq!(current.file.version.source_version, observed.source_version);
    assert_eq!(current.file.version.revision, f.file.version.revision + 1);
    assert_eq!(current.file.presence, domain::FilePresence::Present);
}

struct SlowMetadata(std::sync::mpsc::Sender<()>);

impl api::file_stat_read::FileStatRead for SlowMetadata {
    fn read_nfo(&self, _: &std::path::Path) -> Option<library::NfoMeta> {
        None
    }
    fn metadata(&self, path: &std::path::Path) -> std::io::Result<std::fs::Metadata> {
        let _ = self.0.send(());
        std::thread::sleep(Duration::from_millis(300));
        std::fs::metadata(path)
    }
}

#[test]
fn ledger_filesystem_observation_releases_store_and_executor() {
    let mut f = Fixture::new();
    let (entered, started) = std::sync::mpsc::channel();
    f.state = f.state.with_file_stat_read(Arc::new(SlowMetadata(entered)));
    let store = f.state.store();
    let observer = std::thread::spawn(move || {
        started.recv_timeout(Duration::from_secs(3)).unwrap();
        store
            .writers()
            .with_writer_timeout(Duration::from_millis(100), store::Db::Library, |_| Ok(()))
            .expect("metadata held Library writer");
        let guard = store.as_ref();
        assert!(!guard.list_libraries().unwrap().is_empty());
    });
    let (response, elapsed) = runtime().block_on(async {
        let started = Instant::now();
        tokio::join!(
            router(f.state.clone()).oneshot(request("GET", "/api/v1/ledger", &f.token)),
            async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                started.elapsed()
            }
        )
    });
    observer.join().unwrap();
    assert_eq!(response.unwrap().status(), StatusCode::OK);
    assert!(
        elapsed < Duration::from_millis(200),
        "metadata blocked timer: {elapsed:?}"
    );
}
