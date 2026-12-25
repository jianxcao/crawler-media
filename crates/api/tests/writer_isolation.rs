//! Per-database writer isolation and concurrent Subscribe updates through public APIs.
mod cache {
    use super::support::*;
    use axum::http::StatusCode;
    use serde_json::json;
    use std::time::Duration;

    #[test]
    fn cache_write_does_not_block_library_heartbeat() {
        let fixture = Fixture::idle();
        let path = fixture.root.join("The.Matrix.1999.mkv");
        std::fs::write(&path, b"finite local Playback fixture").unwrap();
        let file = store::test_support::publish_fixture_file(
            &fixture.state.store(),
            &store::test_support::FixtureFile {
                media_id: fixture.media,
                path: path.display().to_string(),
                ..Default::default()
            },
        )
        .unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let session = fixture
            .state
            .store()
            .issue_play_session(
                fixture.user,
                "isolated-playback",
                file.file_id,
                fixture.media,
                domain::UnitKey::WHOLE,
                &file.version,
                now,
            )
            .unwrap();
        // Hold a genuine cache.db writer transaction; the production cache write
        // blocks behind it, without injecting sleeps into the production callback.
        let mut cache =
            rusqlite::Connection::open(fixture.temp.path().join("data/cache.db")).unwrap();
        let blocked = cache
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let shared = fixture.state.store();
        let (entered, wait) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            let store = shared.as_ref();
            entered.send(()).unwrap();
            store.put_catalog_cache("tmdb", "writer-isolation/movie", "{}", now, None)
        });
        wait.recv_timeout(Duration::from_secs(1)).unwrap();
        let runtime = runtime();
        let result = runtime.block_on(async {
            tokio::time::timeout(
                POSITIVE_SLO,
                fixture.request(
                    "POST",
                    "/api/v1/playback/progress",
                    json!({
                        "device_id": "isolated-playback", "play_session_id": session,
                        "event_sequence": 1, "event": "start", "media_item_id": fixture.media,
                        "file_id": file.file_id, "position_ms": 12000, "duration_ms": 600000,
                    }),
                ),
            )
            .await
        });
        blocked.commit().unwrap();
        writer.join().unwrap().unwrap();
        let (status, body) =
            result.expect("cache writer must not delay Library heartbeat beyond 2s");
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            fixture
                .state
                .store()
                .get_session(fixture.user, "isolated-playback")
                .unwrap()
                .unwrap()
                .position_ms,
            12000
        );
        assert_eq!(
            fixture
                .state
                .store()
                .get_catalog_cache("tmdb", "writer-isolation/movie")
                .unwrap()
                .as_deref(),
            Some("{}")
        );
    }
}
mod jobs {
    use super::support::*;
    use axum::http::StatusCode;
    use serde_json::Value;
    use std::time::Duration;
    use tower::ServiceExt;

    #[test]
    fn job_claim_and_job_list_do_not_serialize() {
        let fixture = Fixture::idle();
        let baseline = fixture.state.jobs().acquire().unwrap().list_defs().unwrap();
        assert!(!baseline.is_empty());
        let mut jobs =
            rusqlite::Connection::open(fixture.temp.path().join("data/jobs.db")).unwrap();
        let blocked = jobs
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let shared = fixture.state.jobs();
        let (entered, wait) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            let queue = shared.acquire().unwrap();
            entered.send(()).unwrap();
            queue.enqueue(
                jobs::JobIdentity::global(jobs::JobKind::Transfer),
                r#"{"writer_isolation":true}"#,
                0,
            )
        });
        wait.recv_timeout(Duration::from_secs(1)).unwrap();
        let runtime = runtime();
        let result = runtime.block_on(async {
            tokio::time::timeout(
                POSITIVE_SLO,
                fixture.request("GET", "/api/v1/jobs", Value::Null),
            )
            .await
        });
        blocked.commit().unwrap();
        let enqueued = writer.join().unwrap().unwrap();
        let (status, body) =
            result.expect("jobs writer must not delay the committed HTTP list beyond 2s");
        assert_eq!(status, StatusCode::OK, "{body}");
        let listed = body["data"].as_array().unwrap();
        for def in baseline {
            assert!(
                listed.iter().any(|item| item["id"] == def.id.to_string()),
                "committed def {} absent: {body}",
                def.id
            );
        }
        assert_eq!(
            fixture
                .state
                .jobs()
                .acquire()
                .unwrap()
                .get(enqueued.id)
                .unwrap()
                .unwrap()
                .id,
            enqueued.id
        );
    }

    #[test]
    fn jobs_readers_are_bounded_and_reject_writes_on_both_connections() {
        let fixture = Fixture::idle();
        let readers = fixture.state.jobs_readers();
        let mut first = readers.try_checkout().unwrap();
        let mut second = readers.try_checkout().unwrap();
        assert!(matches!(
            readers.try_checkout(),
            Err(store::LibraryReadError::Busy)
        ));
        for lease in [&mut first, &mut second] {
            let budget = store::QueryBudget {
                deadline: std::time::Instant::now() + Duration::from_secs(1),
                cancelled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            };
            lease
                .with_connection(&budget, |connection| {
                    assert!(connection.is_readonly("main")?);
                    let query_only: bool =
                        connection.pragma_query_value(None, "query_only", |row| row.get(0))?;
                    assert!(query_only);
                    assert!(
                        connection
                            .execute("UPDATE job_defs SET name=name", [])
                            .is_err()
                    );
                    assert!(
                        !jobs::QueueRead::new(connection)
                            .list_defs()
                            .unwrap()
                            .is_empty()
                    );
                    Ok(())
                })
                .unwrap();
        }
    }

    #[test]
    fn jobs_http_mutation_is_bounded_while_committed_reads_remain_available() {
        let fixture = Fixture::idle();
        let def = fixture
            .state
            .jobs()
            .acquire()
            .unwrap()
            .list_defs()
            .unwrap()
            .remove(0);
        let jobs = fixture.state.jobs();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _guard = jobs.acquire().unwrap();
            ready_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        ready_rx.recv().unwrap();
        let runtime = runtime();
        let result = runtime.block_on(async {
            let path = format!("/api/v1/jobs/{}/run", def.id);
            let mutation = fixture.request("POST", &path, Value::Null);
            let read = fixture.request("GET", "/api/v1/jobs", Value::Null);
            let (write, read) = tokio::join!(
                tokio::time::timeout(Duration::from_millis(1800), mutation),
                tokio::time::timeout(POSITIVE_SLO, read),
            );
            (write, read)
        });
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        let (status, body) = result
            .0
            .expect("Jobs mutation must finish within its writer budget");
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(result.1.unwrap().0, StatusCode::OK);
    }

    #[test]
    fn jobs_reads_succeed_when_http_work_saturated_and_under_burst() {
        let fixture = Fixture::idle();
        let def_id = fixture.state.jobs().acquire().unwrap().list_defs().unwrap()[0].id;
        let mut held = Vec::new();
        while let Ok(permit) = fixture.state.http_work.try_reserve() {
            held.push(permit);
        }
        assert!(!held.is_empty(), "http_work must be saturated");
        let app = api::router(fixture.state.clone());
        let paths = [
            "/api/v1/jobs?active_only=true&limit=200".to_string(),
            "/api/v1/jobs?limit=50".to_string(),
            format!("/api/v1/jobs/{def_id}"),
        ];
        let outcomes = runtime().block_on(async move {
            let handles: Vec<_> = (0..12)
                .map(|idx| {
                    let router = app.clone();
                    let path = paths[idx % paths.len()].clone();
                    tokio::spawn(async move {
                        let req = axum::http::Request::builder()
                            .method("GET")
                            .uri(path)
                            .header("authorization", format!("Bearer {TOKEN}"))
                            .body(axum::body::Body::empty())
                            .unwrap();
                        let resp = router.oneshot(req).await.unwrap();
                        let status = resp.status();
                        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                            .await
                            .unwrap();
                        (status, serde_json::from_slice::<Value>(&bytes).unwrap())
                    })
                })
                .collect();
            let mut out = Vec::with_capacity(handles.len());
            for handle in handles {
                out.push(handle.await.unwrap());
            }
            out
        });
        drop(held);
        for (idx, (status, body)) in outcomes.iter().enumerate() {
            assert_eq!(*status, StatusCode::OK, "burst #{idx} failed: {body}");
        }
    }
}
#[path = "writer_isolation/support.rs"]
mod support;
mod transfer {
    use super::support::*;
    use axum::http::StatusCode;
    use serde_json::{Value, json};
    use std::sync::Arc;

    #[test]
    fn transfer_releases_subscribe_guard_during_downloader_io() {
        let gate = Arc::new(Gate::default());
        let source = tempfile::tempdir_in("/tmp").unwrap();
        let path = source.path().join("The.Matrix.1999.1080p.WEB-DL.mkv");
        std::fs::write(&path, b"finite completed transfer fixture").unwrap();
        let fixture = Fixture::new(Arc::new(GatedDownloader {
            gate: gate.clone(),
            completed: path,
        }));
        fixture.pending();
        let _release = ReleaseOnDrop(gate.clone());
        let runtime = runtime();
        runtime.block_on(async {
            let state = fixture.state.clone();
            let id = fixture.subscribe;
            let transfer =
                tokio::task::spawn_blocking(move || api::worker::transfer_one(&state, id));
            gate.entered().await;
            let uri = format!("/api/v1/subscriptions/{id}");
            let detail =
                tokio::time::timeout(POSITIVE_SLO, fixture.request("GET", &uri, Value::Null)).await;
            // PATCH actually needs subscribe_guard; GET alone already skips it and
            // cannot prove that Transfer releases the guard during Downloader IO.
            let mutation = tokio::time::timeout(
                POSITIVE_SLO,
                fixture.request("PATCH", &uri, json!({"tracking_state": "paused"})),
            )
            .await;
            gate.release();
            let _outcome = transfer.await.unwrap();
            let (status, body) =
                detail.expect("same Subscribe detail must complete during blocked Downloader IO");
            assert_eq!(status, StatusCode::OK, "{body}");
            let (status, body) = mutation.expect(
                "same Subscribe mutation must complete while Downloader IO remains blocked",
            );
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["data"]["tracking_state"], "paused");
            // The IO snapshot became stale while paused. A late worker cannot
            // overwrite the choice or publish the already-observed completed file.
            let handle = fixture.state.store();
            let store = handle.as_ref();
            assert_eq!(
                store.get_subscribe(id).unwrap().unwrap().tracking_state,
                "paused"
            );
            assert_eq!(store.load_pending(id).unwrap().len(), 1);
            assert!(
                store
                    .file_coverage_for_media(fixture.media)
                    .unwrap()
                    .is_empty()
            );
        });
    }

    #[test]
    fn duplicate_transfer_rounds_preserve_the_active_round_until_delete_cleanup() {
        let gate = Arc::new(Gate::default());
        let source = tempfile::tempdir_in("/tmp").unwrap();
        let path = source.path().join("The.Matrix.1999.1080p.WEB-DL.mkv");
        std::fs::write(&path, b"finite completed transfer fixture").unwrap();
        let fixture = Fixture::new(Arc::new(GatedDownloader {
            gate: gate.clone(),
            completed: path.clone(),
        }));
        fixture.pending();
        let _release = ReleaseOnDrop(gate.clone());
        let runtime = runtime();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    let id = fixture.subscribe;
                    let state = fixture.state.clone();
                    let first =
                        tokio::task::spawn_blocking(move || api::worker::transfer_one(&state, id));
                    gate.entered().await;
                    // Both rejected rounds must leave the first round's ownership intact.
                    // Losing that marker lets the third attempt enter the blocked IO path.
                    let state = fixture.state.clone();
                    let mut duplicates = tokio::task::spawn_blocking(move || {
                        let second = api::worker::transfer_one(&state, id);
                        let third = api::worker::transfer_one(&state, id);
                        (second, third)
                    });
                    let duplicate_result = tokio::time::timeout(POSITIVE_SLO, &mut duplicates)
                        .await
                        .ok();
                    let duplicates_returned = duplicate_result.is_some();
                    let uri = format!("/api/v1/subscriptions/{id}?delete_library_files=true");
                    let mut deletion = Box::pin(fixture.request("DELETE", &uri, Value::Null));
                    let early_delete = tokio::time::timeout(NEGATIVE_SLO, &mut deletion).await.ok();
                    let deletion_waited = early_delete.is_none();
                    gate.release();
                    let first_result = first.await.unwrap();
                    let (second, third) = match duplicate_result {
                        Some(result) => result.unwrap(),
                        None => duplicates.await.unwrap(),
                    };
                    let (status, body) = match early_delete {
                        Some(result) => result,
                        None => deletion.await,
                    };
                    assert!(
                        duplicates_returned,
                        "duplicate rounds must finish while the admitted round remains blocked"
                    );
                    assert!(
                        deletion_waited,
                        "deletion must retain the admitted round's effects"
                    );
                    assert!(first_result.is_ok(), "{first_result:?}");
                    assert!(second.is_ok(), "{second:?}");
                    assert!(third.is_ok(), "{third:?}");
                    assert_eq!(status, StatusCode::OK, "{body}");
                    let store = fixture.state.store();
                    assert!(store.get_subscribe(id).unwrap().is_none());
                    assert!(store.load_pending(id).unwrap().is_empty());
                    assert!(
                        store
                            .file_coverage_for_media(fixture.media)
                            .unwrap()
                            .is_empty()
                    );
                    assert!(
                        store
                            .load_subscribe_facts(id)
                            .unwrap()
                            .entries()
                            .next()
                            .is_none()
                    );
                    assert_eq!(
                        std::fs::read(path).unwrap(),
                        b"finite completed transfer fixture"
                    );
                })
                .await
            })
        }));
        // A broken ownership marker may deadlock a blocking worker on its own
        // mutex. Always release IO and bound runtime shutdown before reporting red.
        gate.release();
        runtime.shutdown_timeout(std::time::Duration::from_millis(100));
        let outcome = outcome.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        assert!(
            outcome.is_ok(),
            "duplicate round ownership must finish within the watchdog"
        );
    }
}

mod completion {
    //! Public Transfer completion rejects stale Subscribe and Library observations.
    use super::support::*;
    use axum::http::StatusCode;
    use downloader::{Downloader, DownloaderError};
    use serde_json::json;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct CompletionDownloader {
        observed: Arc<AtomicBool>,
    }
    impl Downloader for CompletionDownloader {
        fn submit_verified(
            &self,
            payload: &downloader::SubmitPayload,
            _options: &downloader::SubmitOptions,
        ) -> Result<downloader::ClientSubmitResult, DownloaderError> {
            Ok(downloader::ClientSubmitResult::Added {
                already_owned: false,
                info_hash: payload.info_hash().to_string(),
                receipt: None,
            })
        }
        fn completed_files(&self, _: &domain::Torrent) -> Result<Vec<PathBuf>, DownloaderError> {
            self.observed.store(true, Ordering::Release);
            Ok(Vec::new())
        }
    }

    struct CompletionFileRead {
        observed: Arc<AtomicBool>,
        blocked: AtomicBool,
        path: PathBuf,
        gate: Arc<Gate>,
    }
    impl api::file_stat_read::FileStatRead for CompletionFileRead {
        fn read_nfo(&self, path: &Path) -> Option<library::NfoMeta> {
            library::read_nfo(path)
        }
        fn metadata(&self, path: &Path) -> std::io::Result<std::fs::Metadata> {
            let result = std::fs::metadata(path);
            // Capture a successful result before the concurrent mutation. The
            // Library snapshot, not a second stat after completion, must fence it.
            if path == self.path
                && self.observed.load(Ordering::Acquire)
                && !self.blocked.swap(true, Ordering::AcqRel)
            {
                self.gate.block();
            }
            result
        }
    }

    #[test]
    fn transfer_completion_observation_does_not_overwrite_pause() {
        assert_stale_completion_rejected(false);
    }

    #[test]
    fn transfer_completion_does_not_publish_after_library_ledger_changes() {
        assert_stale_completion_rejected(true);
    }

    fn assert_stale_completion_rejected(remove_ledger: bool) {
        let observed = Arc::new(AtomicBool::new(false));
        let gate = Arc::new(Gate::default());
        let mut fixture = Fixture::new(Arc::new(CompletionDownloader {
            observed: observed.clone(),
        }));
        let path = fixture.root.join("The.Matrix.1999.mkv");
        std::fs::write(&path, b"complete local Library fixture").unwrap();
        let file = store::test_support::publish_fixture_file(
            &fixture.state.store(),
            &store::test_support::FixtureFile {
                media_id: fixture.media,
                path: path.display().to_string(),
                ..Default::default()
            },
        )
        .unwrap();
        fixture.pending();
        fixture.state = fixture
            .state
            .with_file_stat_read(Arc::new(CompletionFileRead {
                observed,
                blocked: AtomicBool::new(false),
                path,
                gate: gate.clone(),
            }));
        let _release = ReleaseOnDrop(gate.clone());
        runtime().block_on(async {
            let state = fixture.state.clone();
            let id = fixture.subscribe;
            let transfer =
                tokio::task::spawn_blocking(move || api::worker::transfer_one(&state, id));
            gate.entered().await;
            let store = fixture.state.store();
            if remove_ledger {
                assert_eq!(
                    store
                        .delete_files(file.library_id, &[file.file_id])
                        .unwrap(),
                    1
                );
                assert!(
                    file.path.is_file(),
                    "the prior file observation still reports present"
                );
            } else {
                let (status, body) = tokio::time::timeout(
                    POSITIVE_SLO,
                    fixture.request(
                        "PATCH",
                        &format!("/api/v1/subscriptions/{id}"),
                        json!({"tracking_state": "paused"}),
                    ),
                )
                .await
                .expect("completion disk observation must release Subscribe guard");
                assert_eq!(status, StatusCode::OK, "{body}");
            }
            gate.release();
            transfer.await.unwrap().unwrap();
            assert_eq!(
                store.get_subscribe(id).unwrap().unwrap().tracking_state,
                if remove_ledger { "active" } else { "paused" },
                "an observation taken before this mutation cannot publish completion"
            );
            assert!(
                store
                    .get_setting(&format!("subscribe.completed:{id}"))
                    .unwrap()
                    .is_none(),
                "stale completion must not publish a completion notice marker"
            );
        });
    }
}

mod pool_lifetime {
    use super::support::*;
    use axum::http::StatusCode;
    use serde_json::Value;
    use std::num::NonZeroUsize;

    #[test]
    fn resizing_the_shared_reader_pool_keeps_library_requests_available() {
        let mut fixture = Fixture::idle();
        fixture.state = fixture
            .state
            .with_library_read_pool_size(NonZeroUsize::new(1).unwrap())
            .unwrap();
        let library = fixture
            .state
            .store()
            .default_library(domain::MediaKind::Movie)
            .unwrap()
            .unwrap();
        runtime().block_on(async {
            let (status, body) = fixture
                .request(
                    "GET",
                    &format!("/api/v1/libraries/{}/items", library.id),
                    Value::Null,
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        });
    }

    #[test]
    fn jobs_writer_rejects_reverse_database_acquisition() {
        let fixture = Fixture::idle();
        let jobs = fixture.state.jobs();
        let _jobs = jobs.acquire().unwrap();
        let result = fixture
            .state
            .store()
            .with_writer(store::Db::Cache, |_| Ok(()));
        assert!(
            matches!(result, Err(store::StoreError::LockOrder { held, requested: store::WriterRank::Cache }) if held == [store::WriterRank::Jobs])
        );
    }
}

mod manual {
    //! Manual HTTP admission must release the Subscribe guard around Downloader IO.
    use super::support::*;
    use axum::http::StatusCode;
    use downloader::{Downloader, DownloaderError};
    use indexer::{FetchRequest, Fetcher, IndexerError};
    use serde_json::{Value, json};
    use std::path::PathBuf;
    use std::sync::Arc;

    struct SearchPage;
    impl Fetcher for SearchPage {
        fn fetch(&self, _: &FetchRequest) -> Result<String, IndexerError> {
            Ok(r#"<html><table class="torrents"><tr class="torrent">
    <td><a class="name" title="The.Matrix.1999.1080p.WEB-DL" href="details.php?id=1">x</a></td>
    <td><a class="download" href="download.php?id=1&amp;passkey=abc"></a></td>
    <td class="size">4.00 GB</td><td class="seeders">42</td><td class="leechers">7</td>
    <td class="snatched">180</td><td class="upload_time">2024-01-15 08:30</td>
    <td class="category">Movies</td></tr></table></html>"#
                .into())
        }
    }

    struct ManualDownloader {
        gate: Arc<Gate>,
        block_add: bool,
    }
    impl Downloader for ManualDownloader {
        fn submit_verified(
            &self,
            payload: &downloader::SubmitPayload,
            _options: &downloader::SubmitOptions,
        ) -> Result<downloader::ClientSubmitResult, DownloaderError> {
            if self.block_add {
                self.gate.block();
            }
            Ok(downloader::ClientSubmitResult::Added {
                already_owned: false,
                info_hash: payload.info_hash().to_string(),
                receipt: None,
            })
        }
        fn completed_files(&self, _: &domain::Torrent) -> Result<Vec<PathBuf>, DownloaderError> {
            if !self.block_add {
                self.gate.block();
            }
            Ok(Vec::new())
        }
    }

    fn fixture(gate: Arc<Gate>, block_add: bool) -> Fixture {
        configured_fixture(
            Arc::new(ManualDownloader { gate, block_add }),
            Arc::new(SearchPage),
        )
    }

    fn configured_fixture<F: Fetcher + 'static>(
        downloader: Arc<dyn Downloader>,
        fetcher: Arc<F>,
    ) -> Fixture {
        with_site(Fixture::with_fetcher(downloader, fetcher))
    }

    fn with_site(fixture: Fixture) -> Fixture {
        fixture
            .state
            .store()
            .insert_site(&domain::Site {
                id: domain::SiteId::new(),
                name: "Manual search fixture".into(),
                url: "https://pt.example".into(),
                profile_id: "demo".into(),
                cookie: None,
                api_key: None,
                rss_url: None,
                proxy: None,
                rate_limit_per_minute: None,
                cdp_url: None,
                downloader_id: None,
                enabled: true,
                maintenance_via: domain::MaintenanceVia::Http,
                browser_search: false,
                timezone: "UTC".into(),
            })
            .unwrap();
        fixture
    }

    #[test]
    fn manual_run_releases_subscribe_guard_during_downloader_io() {
        let gate = Arc::new(Gate::default());
        let fixture = fixture(gate.clone(), false);
        let _release = ReleaseOnDrop(gate.clone());
        runtime().block_on(async {
            let state = fixture.state.clone();
            let id = fixture.subscribe;
            let manual = tokio::spawn(async move {
                use tower::ServiceExt;
                api::router(state)
                    .oneshot(
                        axum::http::Request::post(format!("/api/v1/subscriptions/{id}/run"))
                            .header("authorization", format!("Bearer {TOKEN}"))
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap()
            });
            gate.entered().await;
            let uri = format!("/api/v1/subscriptions/{id}");
            let detail =
                tokio::time::timeout(POSITIVE_SLO, fixture.request("GET", &uri, Value::Null)).await;
            let mutation = tokio::time::timeout(
                POSITIVE_SLO,
                fixture.request("PATCH", &uri, json!({"tracking_state":"paused"})),
            )
            .await;
            gate.release();
            let response = manual.await.unwrap();
            let (status, body) =
                detail.expect("same Subscribe read must finish during manual Downloader IO");
            assert_eq!(status, StatusCode::OK, "{body}");
            let (status, body) =
                mutation.expect("same Subscribe PATCH must finish during manual Downloader IO");
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(
                fixture
                    .state
                    .store()
                    .get_subscribe(id)
                    .unwrap()
                    .unwrap()
                    .tracking_state,
                "paused"
            );
            assert!(
                !response.status().is_success(),
                "manual snapshot paused during IO must be refused"
            );
            let store = fixture.state.store();
            let pending = store.load_pending(id).unwrap();
            assert_eq!(
                pending.len(),
                1,
                "the accepted external task must remain tracked after pause"
            );
            assert_eq!(
                pending[0].1.torrent.enclosure,
                "https://pt.example/download.php?id=1&passkey=abc"
            );
            assert!(
                pending[0]
                    .1
                    .submitted_at
                    .is_some_and(|submitted| submitted > 0)
            );
            assert!(
                store
                    .load_subscribe_facts(id)
                    .unwrap()
                    .entries()
                    .next()
                    .is_none(),
                "stale manual result must not publish facts"
            );
            assert!(
                store
                    .file_coverage_for_media(fixture.media)
                    .unwrap()
                    .is_empty(),
                "stale manual result must not publish Library files"
            );
        });
    }

    #[test]
    fn manual_run_records_successful_add_after_pause_without_publishing_stale_files() {
        let gate = Arc::new(Gate::default());
        let fixture = fixture(gate.clone(), true);
        let _release = ReleaseOnDrop(gate.clone());
        runtime().block_on(async {
            let state = fixture.state.clone();
            let id = fixture.subscribe;
            let manual = tokio::spawn(async move {
                use tower::ServiceExt;
                api::router(state)
                    .oneshot(
                        axum::http::Request::post(format!("/api/v1/subscriptions/{id}/run"))
                            .header("authorization", format!("Bearer {TOKEN}"))
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap()
            });
            gate.entered().await;
            // The sending operation reserves a durable slot without presenting
            // it as an accepted submission or exposing its provisional hash.
            let store = fixture.state.store();
            let intent = store.load_pending(id).unwrap();
            let hashes = store.load_pending_info_hashes(id).unwrap();
            let wanted = store.load_wanted_history(id).unwrap();
            let mutation = tokio::time::timeout(
                POSITIVE_SLO,
                fixture.request(
                    "PATCH",
                    &format!("/api/v1/subscriptions/{id}"),
                    json!({"tracking_state":"paused"}),
                ),
            )
            .await;
            gate.release();
            let response = manual.await.unwrap();
            assert_eq!(intent.len(), 1);
            assert!(
                intent[0].1.submitted_at.is_none(),
                "slot is not yet confirmed"
            );
            assert!(hashes.is_empty() && wanted.is_empty());
            let (status, body) = mutation.expect("pause must finish while remote add is blocked");
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(!response.status().is_success());
            let pending = store.load_pending(id).unwrap();
            assert_eq!(
                pending.len(),
                1,
                "successful add remains tracked even after pause"
            );
            assert!(
                pending[0]
                    .1
                    .submitted_at
                    .is_some_and(|submitted| submitted > 0)
            );
            assert_eq!(
                store.get_subscribe(id).unwrap().unwrap().tracking_state,
                "paused"
            );
            assert!(
                store
                    .file_coverage_for_media(fixture.media)
                    .unwrap()
                    .is_empty()
            );
        });
    }

    #[test]
    fn scheduled_search_releases_subscribe_guard_during_add_and_tracks_success_after_pause() {
        let gate = Arc::new(Gate::default());
        let fixture = fixture(gate.clone(), true);
        let _release = ReleaseOnDrop(gate.clone());
        let id = fixture.subscribe;
        let job = fixture
            .state
            .jobs()
            .acquire()
            .unwrap()
            .enqueue(
                jobs::JobIdentity::subscribe_search(id),
                &json!({"subscribe_id": id}).to_string(),
                0,
            )
            .unwrap();
        runtime().block_on(async {
            let state = fixture.state.clone();
            let search = tokio::task::spawn_blocking(move || {
                use jobs::Runner;
                api::worker::StateRunner { state }.run(&job)
            });
            gate.entered().await;
            let mutation = tokio::time::timeout(
                POSITIVE_SLO,
                fixture.request(
                    "PATCH",
                    &format!("/api/v1/subscriptions/{id}"),
                    json!({"tracking_state":"paused"}),
                ),
            )
            .await;
            gate.release();
            let _outcome = search.await.unwrap();
            let (status, body) =
                mutation.expect("scheduled add must release the Subscribe guard for PATCH");
            assert_eq!(status, StatusCode::OK, "{body}");
            let store = fixture.state.store();
            assert_eq!(
                store.get_subscribe(id).unwrap().unwrap().tracking_state,
                "paused"
            );
            let pending = store.load_pending(id).unwrap();
            assert_eq!(
                pending.len(),
                1,
                "accepted external task must remain tracked after pause"
            );
            assert_eq!(
                pending[0].1.torrent.enclosure,
                "https://pt.example/download.php?id=1&passkey=abc"
            );
            assert!(
                store
                    .file_coverage_for_media(fixture.media)
                    .unwrap()
                    .is_empty()
            );
            assert!(
                store
                    .load_subscribe_facts(id)
                    .unwrap()
                    .entries()
                    .next()
                    .is_none()
            );
        });
    }

    struct TwoEpisodesPage;
    impl Fetcher for TwoEpisodesPage {
        fn fetch(&self, request: &FetchRequest) -> Result<String, IndexerError> {
            let page = SearchPage.fetch(request)?;
            let episode = page.replace(
                "The.Matrix.1999.1080p.WEB-DL",
                "The.Matrix.S01E01.1080p.WEB-DL",
            );
            let start = episode.find("<tr ").unwrap();
            let end = episode.find("</tr>").unwrap() + "</tr>".len();
            let second = episode[start..end]
                .replace("S01E01", "S01E02")
                .replace("id=1", "id=2");
            Ok(episode.replace("</table>", &format!("{second}</table>")))
        }
    }

    struct GatedTaskList {
        gate: Arc<Gate>,
        tasks: Arc<parking_lot::Mutex<Vec<domain::Torrent>>>,
    }
    impl Downloader for GatedTaskList {
        fn submit_verified(
            &self,
            payload: &downloader::SubmitPayload,
            options: &downloader::SubmitOptions,
        ) -> Result<downloader::ClientSubmitResult, DownloaderError> {
            if self.tasks.lock().is_empty() {
                self.gate.block();
            }
            self.tasks.lock().push(domain::Torrent {
                site_id: domain::SiteId::new(),
                title: options.ownership_tag.clone(),
                enclosure: payload.info_hash().to_string(),
                size_bytes: None,
                seeders: None,
                free: false,
                free_2x: false,
                free_until: None,
                hr: None,
                imdb_id: None,
                id: None,
                leechers: None,
                snatched: None,
                upload_time: None,
                detail_url: None,
                category: None,
                poster_url: None,
            });
            Ok(downloader::ClientSubmitResult::Added {
                already_owned: false,
                info_hash: payload.info_hash().to_string(),
                receipt: None,
            })
        }
        fn remember_identity(
            &self,
            torrent: &domain::Torrent,
            _hash: &str,
        ) -> Result<(), DownloaderError> {
            if let Some(last) = self.tasks.lock().last_mut() {
                last.enclosure = torrent.enclosure.clone();
            }
            Ok(())
        }
        fn completed_files(&self, _: &domain::Torrent) -> Result<Vec<PathBuf>, DownloaderError> {
            Ok(vec![])
        }
    }

    fn assert_cancelled_library_stops_further_adds(manual: bool) {
        let gate = Arc::new(Gate::default());
        let tasks = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let fixture = with_site(Fixture::with_fetcher_kind(
            Arc::new(GatedTaskList {
                gate: gate.clone(),
                tasks: tasks.clone(),
            }),
            Arc::new(TwoEpisodesPage),
            domain::MediaKind::Tv,
        ));
        let _release = ReleaseOnDrop(gate.clone());
        let store = fixture.state.store();
        let library = store
            .default_library(domain::MediaKind::Tv)
            .unwrap()
            .unwrap();
        runtime().block_on(async {
            let state = fixture.state.clone();
            let id = fixture.subscribe;
            let mut run = tokio::spawn(async move {
                if manual {
                    use tower::ServiceExt;
                    let response = api::router(state)
                        .oneshot(
                            axum::http::Request::post(format!("/api/v1/subscriptions/{id}/run"))
                                .header("authorization", format!("Bearer {TOKEN}"))
                                .body(axum::body::Body::empty())
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                    let status = response.status();
                    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    return format!("{status}: {}", String::from_utf8_lossy(&body));
                }
                let job = state
                    .jobs()
                    .acquire()
                    .unwrap()
                    .enqueue(
                        jobs::JobIdentity::subscribe_search(id),
                        &json!({"subscribe_id": id}).to_string(),
                        0,
                    )
                    .unwrap();
                tokio::task::spawn_blocking(move || {
                    use jobs::Runner;
                    format!("{:?}", api::worker::StateRunner { state }.run(&job))
                })
                .await
                .unwrap()
            });
            tokio::select! {
                _ = gate.entered() => {},
                outcome = &mut run => panic!("run ended before the first external add: {outcome:?}"),
            }
            fixture.state.library_work().cancel(&library.id);
            gate.release();
            let _refused = run.await.unwrap();
            let external: Vec<_> = tasks
                .lock()
                .iter()
                .map(|torrent| torrent.enclosure.clone())
                .collect();
            assert_eq!(
                external,
                vec!["https://pt.example/download.php?id=1&passkey=abc"],
                "Library cancellation must leave only the already accepted external task"
            );
            assert_eq!(
                store.load_pending(id).unwrap().len(),
                1,
                "the first accepted external task must stay tracked"
            );
            assert!(
                store
                    .file_coverage_for_media(fixture.media)
                    .unwrap()
                    .is_empty()
            );
        });
    }

    #[test]
    fn manual_run_stops_further_adds_when_library_is_cancelled() {
        assert_cancelled_library_stops_further_adds(true);
    }

    #[test]
    fn scheduled_search_stops_further_adds_when_library_is_cancelled() {
        assert_cancelled_library_stops_further_adds(false);
    }

    struct GatedSearchFetcher(Arc<Gate>);
    impl Fetcher for GatedSearchFetcher {
        fn fetch(&self, req: &FetchRequest) -> Result<String, IndexerError> {
            self.0.block();
            SearchPage.fetch(req)
        }
    }

    #[test]
    fn admit_releases_subscribe_guard_during_search_and_downloader_submit() {
        let search_gate = Arc::new(Gate::default());
        let f1 = configured_fixture(
            Arc::new(ManualDownloader {
                gate: Arc::new(Gate::default()),
                block_add: false,
            }),
            Arc::new(GatedSearchFetcher(search_gate.clone())),
        );
        let _r1 = ReleaseOnDrop(search_gate.clone());
        runtime().block_on(async {
            let state = f1.state.clone();
            let id = f1.subscribe;
            let admit = tokio::spawn(async move {
                use tower::ServiceExt;
                api::router(state)
                    .oneshot(
                        axum::http::Request::post("/api/v1/search/admit")
                            .header("authorization", format!("Bearer {TOKEN}"))
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(
                                json!({
                                    "subscribe_id": id.to_string(),
                                    "enclosure": "https://pt.example/download.php?id=1&passkey=abc"
                                })
                                .to_string(),
                            ))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
            });
            search_gate.entered().await;
            let uri = format!("/api/v1/subscriptions/{id}");
            let patched = tokio::time::timeout(
                POSITIVE_SLO,
                f1.request("PATCH", &uri, json!({ "tracking_state": "paused" })),
            )
            .await
            .expect("PATCH must finish while admit is blocked in PT search");
            assert_eq!(patched.0, StatusCode::OK, "{}", patched.1);
            search_gate.release();
            let resp = admit.await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        });

        // Also prove admit releases subscribe_guard during Downloader::add and aborts if deleted during search.
        let add_gate = Arc::new(Gate::default());
        let f2 = fixture(add_gate.clone(), true);
        let _r2 = ReleaseOnDrop(add_gate.clone());
        runtime().block_on(async {
            let state = f2.state.clone();
            let id = f2.subscribe;
            let admit = tokio::spawn(async move {
                use tower::ServiceExt;
                api::router(state)
                    .oneshot(
                        axum::http::Request::post("/api/v1/search/admit")
                            .header("authorization", format!("Bearer {TOKEN}"))
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(
                                json!({
                                    "subscribe_id": id.to_string(),
                                    "enclosure": "https://pt.example/download.php?id=1&passkey=abc"
                                })
                                .to_string(),
                            ))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
            });
            add_gate.entered().await;
            let uri = format!("/api/v1/subscriptions/{id}");
            let patched = tokio::time::timeout(
                POSITIVE_SLO,
                f2.request("PATCH", &uri, json!({ "tracking_state": "paused" })),
            )
            .await
            .expect("PATCH must finish while admit is blocked in Downloader::add");
            assert_eq!(patched.0, StatusCode::OK, "{}", patched.1);
            add_gate.release();
            assert_eq!(admit.await.unwrap().status(), StatusCode::OK);
        });
    }

    struct GatedFileStats {
        gate: Arc<Gate>,
        blocked_once: std::sync::atomic::AtomicBool,
    }
    impl api::file_stat_read::FileStatRead for GatedFileStats {
        fn read_nfo(&self, _: &std::path::Path) -> Option<library::NfoMeta> {
            None
        }
        fn metadata(&self, path: &std::path::Path) -> std::io::Result<std::fs::Metadata> {
            if !self
                .blocked_once
                .swap(true, std::sync::atomic::Ordering::AcqRel)
            {
                self.gate.block();
            }
            std::fs::metadata(path)
        }
    }

    struct RollbackCheckDownloader {
        add_gate: Arc<Gate>,
        rollback_guard_free: Arc<std::sync::atomic::AtomicBool>,
        state: Arc<parking_lot::Mutex<Option<api::ApiState>>>,
        subscribe: Arc<parking_lot::Mutex<domain::SubscribeId>>,
    }
    impl Downloader for RollbackCheckDownloader {
        fn submit_verified(
            &self,
            payload: &downloader::SubmitPayload,
            _options: &downloader::SubmitOptions,
        ) -> Result<downloader::ClientSubmitResult, DownloaderError> {
            self.add_gate.block();
            Ok(downloader::ClientSubmitResult::Added {
                already_owned: false,
                info_hash: payload.info_hash().to_string(),
                receipt: None,
            })
        }
        fn completed_files(&self, _: &domain::Torrent) -> Result<Vec<PathBuf>, DownloaderError> {
            Ok(vec![])
        }
        fn remove_owned(&self, _: &domain::Torrent, _: bool) -> Result<(), DownloaderError> {
            let sid = *self.subscribe.lock();
            let unlocked = self
                .state
                .lock()
                .as_ref()
                .is_some_and(|s| s.subscribe_guard(sid).try_lock().is_some());
            self.rollback_guard_free
                .store(unlocked, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    fn seed_tv_submit_fixture(
        tmp: &std::path::Path,
        dl: Arc<dyn Downloader>,
        fs_gate: Arc<Gate>,
    ) -> (api::ApiState, domain::SubscribeId) {
        let state = api::ApiState::new(
            api::Store::open(tmp.join("data2")).unwrap(),
            TOKEN.into(),
            indexer::RegistrySnapshot::builtin().unwrap(),
            Arc::new(SearchPage),
            dl,
        )
        .unwrap()
        .with_file_stat_read(Arc::new(GatedFileStats {
            gate: fs_gate,
            blocked_once: std::sync::atomic::AtomicBool::new(false),
        }));
        let store = state.store();
        let media = domain::Media {
            id: domain::MediaId::new(),
            kind: domain::MediaKind::Tv,
            title: "The Matrix".into(),
            year: Some(1999),
            original_title: None,
            aliases: vec![],
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        };
        store.insert_media(&media).unwrap();
        let filter = domain::Filter::new(domain::FilterId::new(), "Unrestricted", vec![]);
        store.insert_filter(&filter).unwrap();
        let sub = domain::Subscribe {
            id: domain::SubscribeId::new(),
            user_id: store.user_by_token(TOKEN).unwrap().unwrap().id,
            media_id: media.id,
            coverage: domain::Coverage::Tv {
                season: 1,
                episode_from: 1,
                episode_to: Some(2),
            },
            fetch_mode: domain::FetchMode::Search,
            filter_id: filter.id,
            wash_cut: false,
            wash_cut_filter_id: None,
            keep_old_versions: false,
            full_season_pack: false,
            downloader_id: None,
            library_id: None,
            tracking_state: "active".into(),
            follow_future: false,
            search_interval_secs: 1800,
        };
        store.insert_subscribe(&sub).unwrap();
        let existing = tmp.join("data2/library/tv/s01e01.mkv");
        std::fs::create_dir_all(existing.parent().unwrap()).unwrap();
        std::fs::write(&existing, b"v").unwrap();
        store::test_support::publish_fixture_file(
            &store,
            &store::test_support::FixtureFile {
                media_id: media.id,
                path: existing.display().to_string(),
                season: Some(1),
                episode: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        (state, sub.id)
    }

    #[test]
    fn manual_submit_releases_subscribe_guard_during_fs_stats_add_and_rollback() {
        let fs_gate = Arc::new(Gate::default());
        let add_gate = Arc::new(Gate::default());
        let rollback_free = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let shared_state = Arc::new(parking_lot::Mutex::new(None));
        let shared_sub = Arc::new(parking_lot::Mutex::new(domain::SubscribeId::new()));
        let dl = Arc::new(RollbackCheckDownloader {
            add_gate: add_gate.clone(),
            rollback_guard_free: rollback_free.clone(),
            state: shared_state.clone(),
            subscribe: shared_sub.clone(),
        });
        let (state, sub_id) = seed_tv_submit_fixture(tmp.path(), dl, fs_gate.clone());
        *shared_state.lock() = Some(state.clone());
        *shared_sub.lock() = sub_id;
        let _r_fs = ReleaseOnDrop(fs_gate.clone());
        let _r_add = ReleaseOnDrop(add_gate.clone());
        runtime().block_on(async {
            let submit_state = state.clone();
            let submit = tokio::spawn(async move {
                use tower::ServiceExt;
                api::router(submit_state)
                    .oneshot(
                        axum::http::Request::post("/api/v1/downloaders/submit")
                            .header("authorization", format!("Bearer {TOKEN}"))
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(
                                json!({
                                    "download_url": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
                                    "title": "The.Matrix.S01E02.1080p.WEB-DL",
                                    "subscribe_id": sub_id.to_string(),
                                })
                                .to_string(),
                            ))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
            });
            let patch_req = |body: Value| {
                let state = state.clone();
                async move {
                    use tower::ServiceExt;
                    api::router(state)
                        .oneshot(
                            axum::http::Request::builder()
                                .method("PATCH")
                                .uri(format!("/api/v1/subscriptions/{sub_id}"))
                                .header("authorization", format!("Bearer {TOKEN}"))
                                .header("content-type", "application/json")
                                .body(axum::body::Body::from(body.to_string()))
                                .unwrap(),
                        )
                        .await
                        .unwrap()
                }
            };
            fs_gate.entered().await;
            let p1 = tokio::time::timeout(POSITIVE_SLO, patch_req(json!({"follow_future": true}))).await;
            assert_eq!(p1.expect("PATCH must finish during FileStatRead::is_file").status(), StatusCode::OK);
            fs_gate.release();

            add_gate.entered().await;
            let p2 = tokio::time::timeout(POSITIVE_SLO, patch_req(json!({"tracking_state": "paused"}))).await;
            assert_eq!(p2.expect("PATCH must finish during Downloader::add").status(), StatusCode::OK);
            let del = tokio::time::timeout(POSITIVE_SLO, async {
                use tower::ServiceExt;
                api::router(state.clone())
                    .oneshot(
                        axum::http::Request::builder()
                            .method("DELETE")
                            .uri(format!("/api/v1/subscriptions/{sub_id}"))
                            .header("authorization", format!("Bearer {TOKEN}"))
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap()
            })
            .await;
            assert_eq!(del.expect("DELETE must finish while Downloader::add runs").status(), StatusCode::OK);
            add_gate.release();
            let resp = submit.await.unwrap();
            assert_eq!(resp.status(), StatusCode::CONFLICT);
            assert!(rollback_free.load(std::sync::atomic::Ordering::SeqCst), "remove_owned must run outside subscribe_guard");
            assert!(state.store().load_pending(sub_id).unwrap().is_empty());
        });
    }
}

mod manual_races {
    //! Concurrency races for manual admit and manual downloader submit.
    use super::support::*;
    use axum::http::StatusCode;
    use downloader::{Downloader, DownloaderError};
    use indexer::{FetchRequest, Fetcher, IndexerError};
    use serde_json::{Value, json};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct SearchPage;
    impl Fetcher for SearchPage {
        fn fetch(&self, _: &FetchRequest) -> Result<String, IndexerError> {
            Ok(r#"<html><table class="torrents"><tr class="torrent">
    <td><a class="name" title="The.Matrix.1999.1080p.WEB-DL" href="details.php?id=1">x</a></td>
    <td><a class="download" href="download.php?id=1&amp;passkey=abc"></a></td>
    <td class="size">4.00 GB</td><td class="seeders">42</td><td class="leechers">7</td>
    <td class="snatched">180</td><td class="upload_time">2024-01-15 08:30</td>
    <td class="category">Movies</td></tr></table></html>"#
                .into())
        }
    }

    struct GatedRollbackDownloader {
        add_gate: Arc<Gate>,
        added: Arc<AtomicUsize>,
        removed: Arc<AtomicUsize>,
        rollback_guard_free: Arc<AtomicBool>,
        state: Arc<parking_lot::Mutex<Option<api::ApiState>>>,
        subscribe: Arc<parking_lot::Mutex<domain::SubscribeId>>,
    }

    impl Downloader for GatedRollbackDownloader {
        fn submit_verified(
            &self,
            payload: &downloader::SubmitPayload,
            _options: &downloader::SubmitOptions,
        ) -> Result<downloader::ClientSubmitResult, DownloaderError> {
            self.add_gate.block();
            self.added.fetch_add(1, Ordering::SeqCst);
            Ok(downloader::ClientSubmitResult::Added {
                already_owned: false,
                info_hash: payload.info_hash().to_string(),
                receipt: None,
            })
        }
        fn completed_files(&self, _: &domain::Torrent) -> Result<Vec<PathBuf>, DownloaderError> {
            Ok(vec![])
        }
        fn remove_owned(&self, _: &domain::Torrent, _: bool) -> Result<(), DownloaderError> {
            let sid = *self.subscribe.lock();
            let unlocked = self
                .state
                .lock()
                .as_ref()
                .is_some_and(|s| s.subscribe_guard(sid).try_lock().is_some());
            self.rollback_guard_free.store(unlocked, Ordering::SeqCst);
            self.removed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn race_fixture(
        kind: domain::MediaKind,
    ) -> (
        Fixture,
        Arc<Gate>,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
        Arc<AtomicBool>,
    ) {
        let add_gate = Arc::new(Gate::default());
        let added = Arc::new(AtomicUsize::new(0));
        let removed = Arc::new(AtomicUsize::new(0));
        let rollback_free = Arc::new(AtomicBool::new(false));
        let shared_state = Arc::new(parking_lot::Mutex::new(None));
        let shared_sub = Arc::new(parking_lot::Mutex::new(domain::SubscribeId::new()));
        let dl = Arc::new(GatedRollbackDownloader {
            add_gate: add_gate.clone(),
            added: added.clone(),
            removed: removed.clone(),
            rollback_guard_free: rollback_free.clone(),
            state: shared_state.clone(),
            subscribe: shared_sub.clone(),
        });
        let fixture = Fixture::with_fetcher_kind(dl, Arc::new(SearchPage), kind);
        fixture
            .state
            .store()
            .insert_site(&domain::Site {
                id: domain::SiteId::new(),
                name: "Manual search fixture".into(),
                url: "https://pt.example".into(),
                profile_id: "demo".into(),
                cookie: None,
                api_key: None,
                rss_url: None,
                proxy: None,
                rate_limit_per_minute: None,
                cdp_url: None,
                downloader_id: None,
                enabled: true,
                maintenance_via: domain::MaintenanceVia::Http,
                browser_search: false,
                timezone: "UTC".into(),
            })
            .unwrap();
        *shared_state.lock() = Some(fixture.state.clone());
        *shared_sub.lock() = fixture.subscribe;
        (fixture, add_gate, added, removed, rollback_free)
    }

    #[test]
    fn admit_aborts_with_conflict_and_rolls_back_outside_guard_when_deleted_during_submit() {
        let (fixture, add_gate, added, removed, rollback_free) =
            race_fixture(domain::MediaKind::Movie);
        let _release = ReleaseOnDrop(add_gate.clone());
        runtime().block_on(async {
            let state = fixture.state.clone();
            let id = fixture.subscribe;
            let admit = tokio::spawn(async move {
                use tower::ServiceExt;
                api::router(state)
                    .oneshot(
                        axum::http::Request::post("/api/v1/search/admit")
                            .header("authorization", format!("Bearer {TOKEN}"))
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(
                                json!({
                                    "subscribe_id": id.to_string(),
                                    "enclosure": "https://pt.example/download.php?id=1&passkey=abc"
                                })
                                .to_string(),
                            ))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
            });
            add_gate.entered().await;
            let del = tokio::time::timeout(
                POSITIVE_SLO,
                fixture.request(
                    "DELETE",
                    &format!("/api/v1/subscriptions/{id}"),
                    Value::Null,
                ),
            )
            .await
            .expect("DELETE must finish while admit is blocked in Downloader::add");
            assert_eq!(del.0, StatusCode::OK, "{}", del.1);
            add_gate.release();

            let resp = admit.await.unwrap();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(body["error"]["code"], "subscription.deleting", "{body}");
            assert_eq!(added.load(Ordering::SeqCst), 1);
            assert_eq!(removed.load(Ordering::SeqCst), 1);
            assert!(
                rollback_free.load(Ordering::SeqCst),
                "delivery.rollback must run outside subscribe_guard"
            );
            assert!(fixture.state.store().load_pending(id).unwrap().is_empty());
        });
    }

    #[test]
    fn manual_submit_rolls_back_with_conflict_when_coverage_changes_during_add() {
        let (fixture, add_gate, added, removed, rollback_free) =
            race_fixture(domain::MediaKind::Tv);
        let _release = ReleaseOnDrop(add_gate.clone());
        runtime().block_on(async {
            let state = fixture.state.clone();
            let id = fixture.subscribe;
            let submit = tokio::spawn(async move {
                use tower::ServiceExt;
                api::router(state)
                    .oneshot(
                        axum::http::Request::post("/api/v1/downloaders/submit")
                            .header("authorization", format!("Bearer {TOKEN}"))
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(
                                json!({
                                    "download_url": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
                                    "title": "The.Matrix.S01E02.1080p.WEB-DL",
                                    "subscribe_id": id.to_string(),
                                })
                                .to_string(),
                            ))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
            });
            add_gate.entered().await;
            let patch = tokio::time::timeout(
                POSITIVE_SLO,
                fixture.request(
                    "PATCH",
                    &format!("/api/v1/subscriptions/{id}"),
                    json!({
                        "coverage": { "kind": "tv", "season": 2, "episode_from": 1, "episode_to": 2 }
                    }),
                ),
            )
            .await
            .expect("PATCH coverage must finish while Downloader::add runs");
            assert_eq!(patch.0, StatusCode::OK, "{}", patch.1);
            add_gate.release();

            let resp = submit.await.unwrap();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(body["error"]["code"], "subscription.changed", "{body}");
            assert_eq!(added.load(Ordering::SeqCst), 1);
            assert_eq!(removed.load(Ordering::SeqCst), 1);
            assert!(
                rollback_free.load(Ordering::SeqCst),
                "rollback_untracked_delivery must run outside subscribe_guard"
            );
            assert!(fixture.state.store().load_pending(id).unwrap().is_empty());
        });
    }

    struct ConfigurableGatedDownloader {
        add_gate: Arc<Gate>,
        fail_add: Arc<AtomicBool>,
        added: Arc<AtomicUsize>,
    }

    impl Downloader for ConfigurableGatedDownloader {
        fn submit_verified(
            &self,
            payload: &downloader::SubmitPayload,
            _options: &downloader::SubmitOptions,
        ) -> Result<downloader::ClientSubmitResult, DownloaderError> {
            self.add_gate.block();
            self.added.fetch_add(1, Ordering::SeqCst);
            if self.fail_add.load(Ordering::SeqCst) {
                Err(DownloaderError::Message("injected add failure".into()))
            } else {
                Ok(downloader::ClientSubmitResult::Added {
                    already_owned: false,
                    info_hash: payload.info_hash().to_string(),
                    receipt: None,
                })
            }
        }
        fn completed_files(&self, _: &domain::Torrent) -> Result<Vec<PathBuf>, DownloaderError> {
            Ok(vec![])
        }
    }

    fn configurable_race_fixture(
        fail_add: bool,
    ) -> (Fixture, Arc<Gate>, Arc<AtomicBool>, Arc<AtomicUsize>) {
        let add_gate = Arc::new(Gate::default());
        let fail = Arc::new(AtomicBool::new(fail_add));
        let added = Arc::new(AtomicUsize::new(0));
        let dl = Arc::new(ConfigurableGatedDownloader {
            add_gate: add_gate.clone(),
            fail_add: fail.clone(),
            added: added.clone(),
        });
        let fixture =
            Fixture::with_fetcher_kind(dl, Arc::new(SearchPage), domain::MediaKind::Movie);
        fixture
            .state
            .store()
            .insert_site(&domain::Site {
                id: domain::SiteId::new(),
                name: "Manual search fixture".into(),
                url: "https://pt.example".into(),
                profile_id: "demo".into(),
                cookie: None,
                api_key: None,
                rss_url: None,
                proxy: None,
                rate_limit_per_minute: None,
                cdp_url: None,
                downloader_id: None,
                enabled: true,
                maintenance_via: domain::MaintenanceVia::Http,
                browser_search: false,
                timezone: "UTC".into(),
            })
            .unwrap();
        (fixture, add_gate, fail, added)
    }

    #[test]
    fn concurrent_identical_enclosure_admit_rejects_second_and_keeps_deterministic_pending_state() {
        for fail_first in [false, true] {
            let (fixture, add_gate, fail_add, added) = configurable_race_fixture(fail_first);
            let _release = ReleaseOnDrop(add_gate.clone());
            runtime().block_on(async {
                let state = fixture.state.clone();
                let id = fixture.subscribe;
                let enclosure = "https://pt.example/download.php?id=1&passkey=abc";
                let first = tokio::spawn(async move {
                    use tower::ServiceExt;
                    api::router(state)
                        .oneshot(
                            axum::http::Request::post("/api/v1/search/admit")
                                .header("authorization", format!("Bearer {TOKEN}"))
                                .header("content-type", "application/json")
                                .body(axum::body::Body::from(
                                    json!({ "subscribe_id": id.to_string(), "enclosure": enclosure })
                                        .to_string(),
                                ))
                                .unwrap(),
                        )
                        .await
                        .unwrap()
                });
                add_gate.entered().await;

                let second = tokio::time::timeout(
                    POSITIVE_SLO,
                    fixture.request(
                        "POST",
                        "/api/v1/search/admit",
                        json!({ "subscribe_id": id.to_string(), "enclosure": enclosure }),
                    ),
                )
                .await
                .expect("second concurrent identical admit must not wait behind first");
                assert_eq!(second.0, StatusCode::CONFLICT, "{}", second.1);
                assert_eq!(second.1["error"]["code"], "subscription.admitting");

                add_gate.release();
                let resp = first.await.unwrap();
                let status = resp.status();
                let pending = fixture.state.store().load_pending(id).unwrap();
                if fail_first {
                    assert!(!status.is_success(), "expected failure, got {status}");
                    assert!(
                        pending.is_empty(),
                        "failed first admit must clean up unconfirmed row"
                    );
                    // Guard must be released so a subsequent retry can succeed.
                    fail_add.store(false, Ordering::SeqCst);
                    let retry = fixture
                        .request(
                            "POST",
                            "/api/v1/search/admit",
                            json!({ "subscribe_id": id.to_string(), "enclosure": enclosure }),
                        )
                        .await;
                    assert_eq!(retry.0, StatusCode::OK, "{}", retry.1);
                    assert_eq!(added.load(Ordering::SeqCst), 2);
                } else {
                    assert_eq!(status, StatusCode::OK);
                    assert_eq!(pending.len(), 1);
                    assert!(pending[0].1.submitted_at.is_some());
                    assert_eq!(added.load(Ordering::SeqCst), 1);
                }
            });
        }
    }

    #[test]
    fn admit_rejects_already_confirmed_pending_row_without_overwriting_or_deleting() {
        let (fixture, add_gate, _fail_add, added) = configurable_race_fixture(true);
        add_gate.release();
        let enclosure = "https://pt.example/download.php?id=1&passkey=abc";
        let torrent = domain::Torrent {
            id: None,
            site_id: domain::SiteId::new(),
            title: "The.Matrix.1999.1080p.WEB-DL".into(),
            enclosure: enclosure.into(),
            size_bytes: Some(4 * 1024 * 1024 * 1024),
            seeders: Some(42),
            free: false,
            free_2x: false,
            free_until: None,
            hr: Some(false),
            imdb_id: None,
            leechers: Some(7),
            snatched: Some(180),
            upload_time: None,
            detail_url: None,
            category: None,
            poster_url: None,
        };
        fixture
            .state
            .store()
            .record_manual_pending_submissions(
                fixture.subscribe,
                &[(
                    100,
                    api::store::PendingDownload {
                        submitted_at: Some(12345),
                        torrent,
                        release_override: None,
                        downloader_id: None,
                    },
                )],
            )
            .unwrap();

        runtime().block_on(async {
            let resp = fixture
                .request(
                    "POST",
                    "/api/v1/search/admit",
                    json!({
                        "subscribe_id": fixture.subscribe.to_string(),
                        "enclosure": enclosure,
                    }),
                )
                .await;
            assert_eq!(resp.0, StatusCode::CONFLICT, "{}", resp.1);
            assert_eq!(resp.1["error"]["code"], "subscription.already_pending");
            assert_eq!(added.load(Ordering::SeqCst), 0);
            let pending = fixture
                .state
                .store()
                .load_pending(fixture.subscribe)
                .unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].1.submitted_at, Some(12345));
        });
    }
}

mod catalog {
    //! Production catalog/Fanart storage shares the Cache writer and readonly pool.
    use super::support::*;
    use media::{CatalogGet, TmdbError};
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    struct FakeCatalogHttp(mpsc::Sender<String>);
    impl CatalogGet for FakeCatalogHttp {
        fn get(&self, path: &str) -> Result<String, TmdbError> {
            self.0.send(path.into()).unwrap();
            Ok(r#"{"results":[],"hdmovielogo":[{"url":"https://art.example/logo.png","lang":"en","likes":"1"}]}"#.into())
        }
    }

    type Fetch = Arc<dyn Fn(&str) -> Result<(), TmdbError> + Send + Sync>;

    fn assert_shared_cache(fanart: bool) {
        let fixture = Fixture::idle();
        let (http_entered, http_calls) = mpsc::channel();
        let source = if fanart {
            media::response_cache::CacheSource::Fanart
        } else {
            media::response_cache::CacheSource::Tmdb
        };
        let cache = fixture.state.catalog_cache(source);
        let fetch: Fetch = if fanart {
            let client = media::fanart::FanartClient::with_cache(
                FakeCatalogHttp(http_entered),
                Arc::new(cache),
                "fixture-api-key",
            );
            Arc::new(move |key| client.movie(key, &["en"]).map(|_| ()))
        } else {
            let client = media::Tmdb::with_cache(FakeCatalogHttp(http_entered), cache);
            Arc::new(move |key| client.search_movie(key).map(|_| ()))
        };
        fetch("cached").unwrap();
        http_calls.recv_timeout(Duration::from_secs(1)).unwrap();

        let gate = Arc::new(Gate::default());
        let _release = ReleaseOnDrop(gate.clone());
        let store = fixture.state.store();
        let held = gate.clone();
        let writer = std::thread::spawn(move || {
            store.with_writer(store::Db::Cache, |_| {
                held.block();
                Ok(())
            })
        });
        runtime().block_on(gate.entered());

        let (refresh_done, refresh_result) = mpsc::channel();
        let refresh = fetch.clone();
        let refreshing =
            std::thread::spawn(move || refresh_done.send(refresh("uncached")).unwrap());
        http_calls
            .recv_timeout(Duration::from_secs(1))
            .expect("cache miss must fetch outside Cache writer");
        let early_write = refresh_result.recv_timeout(NEGATIVE_SLO);

        let (hit_done, hit_result) = mpsc::channel();
        let hit = fetch.clone();
        let reading = std::thread::spawn(move || hit_done.send(hit("cached")).unwrap());
        let cached = hit_result.recv_timeout(POSITIVE_SLO);
        gate.release();
        writer.join().unwrap().unwrap();
        refreshing.join().unwrap();
        reading.join().unwrap();
        assert!(
            early_write.is_err(),
            "cache miss must queue behind the application's only Cache writer"
        );
        cached
            .expect("fresh cache hits must use readonly pool while Cache writer is held")
            .unwrap();
        refresh_result
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .unwrap();
        assert!(
            http_calls.try_recv().is_err(),
            "fresh cache hit must not access HTTP"
        );
    }

    #[test]
    fn catalog_refresh_uses_shared_writer_and_fresh_reads_use_pool() {
        assert_shared_cache(false);
    }

    #[test]
    fn fanart_refresh_uses_shared_writer_and_fresh_reads_use_pool() {
        assert_shared_cache(true);
    }
}
