//! Task 6: actual HTTP removal and completed Transfer use the same-kind default.
mod completion {
    //! Completion is public only after both independent database commits finish.
    use super::support::*;
    use axum::http::StatusCode;
    use domain::MediaKind;
    use rusqlite::Connection;
    use std::time::Duration;
    use tower::ServiceExt;

    #[test]
    fn blocked_subscribe_detachment_keeps_http_removal_cleaning_until_commit() {
        let fixture = Fixture::new(MediaKind::Movie);
        let runtime = runtime();
        let mut subscribe =
            Connection::open(fixture.temp.path().join("data/subscribe.db")).unwrap();
        let blocked = subscribe
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        runtime.block_on(async {
            let accepted = delete(&fixture).await;
            let id = accepted["data"]["operation_id"].as_str().unwrap();
            let receipt = finalized(&fixture, id).await;
            assert_eq!(fixture.raw_binding(), Some(fixture.removed.id.clone()));
            // A WAL reader can observe the Library commit while the Subscribe writer
            // is blocked. GET must stay responsive and report the existing cleaning state.
            let pending = status(&fixture, id).await;
            blocked.commit().unwrap();
            removed(&fixture, id).await;
            assert_eq!(fixture.raw_binding(), None);
            assert_eq!(raw_receipt(&fixture, id), receipt);
            assert_eq!(status(&fixture, id).await["data"]["state"], "succeeded");
            assert_eq!(
                pending["data"]["state"], "cleaning",
                "Library finalization alone cannot expose completion while Subscribe commit is blocked"
            );
        });
    }

    #[test]
    fn failed_subscribe_detachment_retries_without_rewriting_the_succeeded_receipt() {
        let fixture = Fixture::new(MediaKind::Tv);
        let subscribe = Connection::open(fixture.temp.path().join("data/subscribe.db")).unwrap();
        subscribe
            .execute_batch("CREATE TRIGGER fail_library_detach BEFORE UPDATE OF library_id ON subscribes WHEN OLD.library_id IS NOT NULL AND NEW.library_id IS NULL BEGIN SELECT RAISE(ABORT,'injected one-attempt detach failure'); END;")
            .unwrap();
        runtime().block_on(async {
            let accepted = delete(&fixture).await;
            let id = accepted["data"]["operation_id"].as_str().unwrap();
            let receipt = finalized(&fixture, id).await;
            // Repeated DELETE waits for the first cleanup's Store window to finish,
            // proving the aborting trigger has rejected its detachment attempt.
            let repeated = delete(&fixture).await;
            assert_eq!(repeated["data"]["operation_id"], id);
            assert_eq!(fixture.raw_binding(), Some(fixture.removed.id.clone()));
            let pending = status(&fixture, id).await;
            subscribe
                .execute_batch("DROP TRIGGER fail_library_detach")
                .unwrap();
            // Let the existing automatic driver retry; no extra DELETE or startup
            // recovery is allowed to complete the detachment for this assertion.
            tokio::time::timeout(Duration::from_secs(8), async {
                while fixture.raw_binding().is_some() {
                    assert_eq!(raw_receipt(&fixture, id), receipt);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("first automatic retry must finish the independent Subscribe commit");
            assert_eq!(raw_receipt(&fixture, id), receipt);
            assert_eq!(status(&fixture, id).await["data"]["state"], "succeeded");
            assert_eq!(
                repeated["data"]["state"], "cleaning",
                "repeated DELETE cannot expose completion after Subscribe detachment failed"
            );
            assert_eq!(pending["data"]["state"], "cleaning");
        });
    }

    async fn delete(fixture: &Fixture) -> serde_json::Value {
        let response = fixture
            .app()
            .oneshot(request(
                "DELETE",
                &format!("/api/v1/libraries/{}", fixture.removed.id),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        json(response).await
    }

    async fn status(fixture: &Fixture, id: &str) -> serde_json::Value {
        let response = tokio::time::timeout(
            Duration::from_secs(1),
            fixture
                .app()
                .oneshot(request("GET", &format!("/api/v1/library-removals/{id}"))),
        )
        .await
        .expect("removal status must remain readable while Subscribe commit is blocked")
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        json(response).await
    }

    async fn finalized(fixture: &Fixture, id: &str) -> store::LibraryRemoval {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let receipt = raw_receipt(fixture, id);
                if receipt.state == "succeeded" {
                    return receipt;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("Library finalization must commit independently of Subscribe detachment")
    }

    fn raw_receipt(fixture: &Fixture, id: &str) -> store::LibraryRemoval {
        Connection::open(fixture.temp.path().join("data/library.db"))
            .unwrap()
            .query_row(
                "SELECT operation_id,library_id,state,error FROM library_removals WHERE operation_id=?1",
                [id],
                |row| Ok(store::LibraryRemoval {
                    operation_id: row.get(0)?,
                    library_id: row.get(1)?,
                    state: row.get(2)?,
                    error: row.get(3)?,
                }),
            )
            .unwrap()
    }

    #[test]
    fn detach_retry_recovers_completed() {
        let f = Fixture::new(MediaKind::Tv);
        f.pending(MediaKind::Tv);
        let s = f.state.store();
        runtime().block_on(async {
            let state = f.state.clone();
            let sub = f.subscribe;
            tokio::task::spawn_blocking(move || api::worker::transfer_one(&state, sub))
                .await
                .unwrap()
                .unwrap();
            let tracking = || s.get_subscribe(sub).unwrap().unwrap().tracking_state;
            assert_eq!(tracking(), "completed");
            assert!(s.pending_subscribe_completion(sub).unwrap().is_none());
            let db = Connection::open(f.temp.path().join("data/subscribe.db")).unwrap();
            db.execute_batch(
                "CREATE TRIGGER reject_detach BEFORE UPDATE OF library_id ON subscribes
                 WHEN OLD.library_id IS NOT NULL AND NEW.library_id IS NULL
                 BEGIN SELECT RAISE(ABORT,'first detach failed'); END;",
            )
            .unwrap();
            let result = delete(&f).await;
            let id = result["data"]["operation_id"].as_str().unwrap();
            let receipt = finalized(&f, id).await;
            assert_eq!(delete(&f).await["data"]["operation_id"], id);
            assert!(f.raw_binding().is_some());
            db.execute_batch("DROP TRIGGER reject_detach").unwrap();
            tokio::time::timeout(Duration::from_secs(8), async {
                while f.raw_binding().is_some() || tracking() != "active" {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("detach retry must recover completed subscription");
            assert_eq!(raw_receipt(&f, id), receipt);
            assert_eq!(status(&f, id).await["data"]["state"], "succeeded");
            assert_eq!(tracking(), "active");
        });
    }

    #[test]
    fn detach_review_survives_restart_and_preserves_copy_in_new_default() {
        let f = Fixture::new(MediaKind::Tv);
        f.pending(MediaKind::Tv);
        let s = f.state.store();
        runtime().block_on(async {
            let state = f.state.clone();
            let sub = f.subscribe;
            tokio::task::spawn_blocking(move || api::worker::transfer_one(&state, sub))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                s.get_subscribe(sub).unwrap().unwrap().tracking_state,
                "completed"
            );
            // Seed an intact copy in the fallback default library.
            let copy = f.default.root_paths[0].join("The Long Watch S01E01.mkv");
            std::fs::write(&copy, b"intact fallback copy").unwrap();
            store::test_support::publish_fixture_file(
                &s,
                &store::test_support::FixtureFile {
                    media_id: f.media,
                    path: copy.display().to_string(),
                    season: Some(1),
                    episode: Some(1),
                    ..Default::default()
                },
            )
            .unwrap();
            // Detach directly to leave a durable review row without consuming it yet.
            let operation = s.begin_library_removal(&f.removed.id).unwrap();
            s.set_removal_state(&operation.operation_id, "cleaning", None)
                .unwrap();
            let receipt = s.clean_library_removal(&operation.operation_id).unwrap();
            assert_eq!(receipt.state, "succeeded");
            assert_eq!(f.raw_binding(), None);
            // Restart-equivalent tick against the same store.
            let now_ms = api::job_loop::unix_now().saturating_mul(1_000) + 60_000;
            let state = f.state.clone();
            let handle =
                api::job_loop::spawn_job_loop_with(state, Duration::from_millis(40), move || {
                    now_ms / 1_000
                });
            tokio::time::sleep(Duration::from_millis(120)).await;
            handle.shutdown().await.unwrap();
            assert_eq!(
                s.get_subscribe(sub).unwrap().unwrap().tracking_state,
                "completed"
            );
            assert_eq!(raw_receipt(&f, &operation.operation_id), receipt);
        });
    }
}
mod fence {
    //! A completed Library removal permanently closes its Subscribe target identity.
    use super::support::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use domain::{MediaKind, SubscribeId};
    use serde_json::json;
    use tower::ServiceExt;

    #[test]
    fn closed_library_rejects_stale_subscribe_update_and_keeps_default_transfer() {
        let fixture = Fixture::new(MediaKind::Movie);
        fixture.pending(MediaKind::Movie);
        let store = fixture.state.store();
        let mut stale = store.get_subscribe(fixture.subscribe).unwrap().unwrap();
        runtime().block_on(async {
            let operation = delete(&fixture).await;
            stale.tracking_state = "paused".into();
            assert!(matches!(
                store.update_subscribe(&stale),
                Err(store::StoreError::Conflict(_))
            ));
            assert_eq!(fixture.binding(), None);
            assert_eq!(
                store
                    .library_removal_status(&operation)
                    .unwrap()
                    .unwrap()
                    .state,
                "succeeded"
            );
            let state = fixture.state.clone();
            let id = fixture.subscribe;
            tokio::task::spawn_blocking(move || api::worker::transfer_one(&state, id))
                .await
                .unwrap()
                .unwrap();
            let rows = store.file_coverage_for_media(fixture.media).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].file.library_id.to_string(), fixture.default.id);
        });
    }

    #[test]
    fn closed_library_rejects_a_creator_retained_before_detachment() {
        let fixture = Fixture::new(MediaKind::Movie);
        let store = fixture.state.store();
        let mut late = store.get_subscribe(fixture.subscribe).unwrap().unwrap();
        late.id = SubscribeId::new();
        let creation = store.begin_subscribe_creation(&late).unwrap();
        store.retain_subscribe_creation(&creation).unwrap();
        runtime().block_on(async {
            let operation = delete(&fixture).await;
            assert!(matches!(
                store.commit_subscribe_creation(&creation, &late, false, false),
                Err(store::StoreError::Conflict(_))
            ));
            assert!(store.get_subscribe(late.id).unwrap().is_none());
            store.abort_subscribe_creation(&creation).unwrap();
            assert_eq!(
                store
                    .library_removal_status(&operation)
                    .unwrap()
                    .unwrap()
                    .state,
                "succeeded"
            );
        });
    }

    #[test]
    fn closed_library_target_stays_closed_after_reopening_store() {
        let fixture = Fixture::new(MediaKind::Movie);
        let mut late = fixture
            .state
            .store()
            .get_subscribe(fixture.subscribe)
            .unwrap()
            .unwrap();
        late.id = SubscribeId::new();
        runtime().block_on(async { delete(&fixture).await });
        let reopened = store::Store::open(fixture.temp.path().join("data")).unwrap();
        assert!(matches!(
            reopened.insert_subscribe(&late),
            Err(store::StoreError::Conflict(_))
        ));
        assert!(reopened.get_subscribe(late.id).unwrap().is_none());
        assert_eq!(fixture.binding(), None);
    }

    #[test]
    fn closed_or_missing_library_cannot_be_explicitly_selected_over_http() {
        let fixture = Fixture::new(MediaKind::Movie);
        runtime().block_on(async {
            let operation = delete(&fixture).await;
            for id in [
                &fixture.removed.id,
                &domain::LibraryId::new().to_string(),
                "not-a-uuid",
            ] {
                let response = fixture
                    .app()
                    .oneshot(json_request(
                        "POST",
                        "/api/v1/subscriptions",
                        json!({
                            "media": {"kind": "movie", "title": "Rejected closed target"},
                            "coverage": {"kind": "movie"}, "library_id": id,
                        }),
                    ))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::BAD_REQUEST, "target {id}");
            }
            let response = fixture
                .app()
                .oneshot(json_request(
                    "PATCH",
                    &format!("/api/v1/subscriptions/{}", fixture.subscribe),
                    json!({"library_id": fixture.removed.id}),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(fixture.binding(), None);
            assert_eq!(
                fixture
                    .state
                    .store()
                    .library_removal_status(&operation)
                    .unwrap()
                    .unwrap()
                    .state,
                "succeeded"
            );
        });
    }

    async fn delete(fixture: &Fixture) -> String {
        let response = fixture
            .app()
            .oneshot(request(
                "DELETE",
                &format!("/api/v1/libraries/{}", fixture.removed.id),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = super::support::json(response).await;
        let id = body["data"]["operation_id"].as_str().unwrap().to_string();
        removed(fixture, &id).await;
        id
    }

    fn json_request(method: &str, path: &str, value: serde_json::Value) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", "Bearer removal-subscribe-secret")
            .header("content-type", "application/json")
            .body(Body::from(value.to_string()))
            .unwrap()
    }
}
mod support {
    use api::{ApiState, Store};
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use domain::{
        Coverage, FetchMode, Filter, FilterId, Media, MediaId, MediaKind, Subscribe, SubscribeId,
        Torrent, UserId,
    };
    use downloader::{Downloader, DownloaderError};
    use indexer::{FetchRequest, Fetcher, IndexerError, RegistrySnapshot};
    use media::CatalogHit;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;
    use tower::ServiceExt;

    struct Offline;
    impl Fetcher for Offline {
        fn fetch(&self, _: &FetchRequest) -> Result<String, IndexerError> {
            Err(IndexerError::Fetch("offline removal fixture".into()))
        }
    }
    impl api::catalog::Catalog for Offline {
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
    }
    struct CompletedFile(PathBuf);
    impl Downloader for CompletedFile {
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
        fn remove(&self, _: &Torrent, _: bool) -> Result<(), DownloaderError> {
            Ok(())
        }
        fn completed_files(&self, _: &Torrent) -> Result<Vec<PathBuf>, DownloaderError> {
            Ok(vec![self.0.clone()])
        }
    }

    pub struct Fixture {
        pub temp: tempfile::TempDir,
        pub state: ApiState,
        pub removed: store::Library,
        pub default: store::Library,
        pub source: PathBuf,
        pub subscribe: SubscribeId,
        pub media: MediaId,
    }
    impl Fixture {
        /// Construct outside Tokio so unrelated probe/catalog background drivers stay off.
        pub fn new(kind: MediaKind) -> Self {
            let temp = tempfile::tempdir_in("/tmp").unwrap();
            let store = Store::open(temp.path().join("data")).unwrap();
            store::test_support::reconfigure_default_root(
                &store,
                kind,
                &temp.path().join("default"),
            )
            .unwrap();
            let default = store.default_library(kind).unwrap().unwrap();
            std::fs::create_dir_all(&default.root_paths[0]).unwrap();
            let root = temp.path().join("removed");
            std::fs::create_dir_all(&root).unwrap();
            let removed = store
                .create_library(
                    kind,
                    "Bound Library",
                    &[root.to_str().unwrap()],
                    "everyone",
                    true,
                    &[],
                )
                .unwrap();
            // Default-root reconfiguration also queues ownership work. Finish setup's
            // root migrations before these tests exercise Subscribe detachment.
            store.drain_root_reassignments().unwrap();
            for library in [&default, &removed] {
                assert!(
                    store
                        .root_reassignments_for_library(&library.id)
                        .unwrap()
                        .iter()
                        .all(|operation| operation.state == "succeeded")
                );
            }
            store.set_default_library(&removed.id).unwrap();
            store.set_transfer_mode("copy").unwrap();
            store.set_scrape_enabled(false).unwrap();
            let title = match kind {
                MediaKind::Tv => "The Long Watch",
                _ => "The Matrix",
            };
            let media = Media {
                id: MediaId::new(),
                kind,
                title: title.into(),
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
            let filter = Filter::new(FilterId::new(), "No transfer restrictions", vec![]);
            store.insert_filter(&filter).unwrap();
            let subscribe = Subscribe {
                id: SubscribeId::new(),
                user_id: UserId::new(),
                media_id: media.id,
                coverage: if kind == MediaKind::Tv {
                    Coverage::Tv {
                        season: 1,
                        episode_from: 1,
                        episode_to: Some(1),
                    }
                } else {
                    Coverage::Movie
                },
                fetch_mode: FetchMode::Search,
                filter_id: filter.id,
                wash_cut: false,
                wash_cut_filter_id: None,
                keep_old_versions: false,
                full_season_pack: false,
                downloader_id: None,
                library_id: Some(removed.id.parse().unwrap()),
                tracking_state: "active".into(),
                follow_future: false,
                search_interval_secs: 1800,
            };
            store.insert_subscribe(&subscribe).unwrap();
            let name = if kind == MediaKind::Tv {
                "The.Long.Watch.S01E01.1080p.WEB-DL.mkv"
            } else {
                "The.Matrix.1999.1080p.WEB-DL.mkv"
            };
            let source = temp.path().join(name);
            std::fs::write(&source, b"finite completed download fixture").unwrap();
            let state = ApiState::new(
                store,
                "removal-subscribe-secret".into(),
                RegistrySnapshot::builtin().unwrap(),
                Arc::new(Offline),
                Arc::new(CompletedFile(source.clone())),
            )
            .unwrap()
            .with_catalog(Arc::new(Offline));
            Self {
                temp,
                state,
                removed,
                default,
                source,
                subscribe: subscribe.id,
                media: media.id,
            }
        }
        pub fn app(&self) -> axum::Router {
            api::router(self.state.clone())
        }
        pub fn binding(&self) -> Option<domain::LibraryId> {
            self.state
                .store()
                .get_subscribe(self.subscribe)
                .unwrap()
                .unwrap()
                .library_id
        }
        pub fn raw_binding(&self) -> Option<String> {
            rusqlite::Connection::open(self.temp.path().join("data/subscribe.db"))
                .unwrap()
                .query_row(
                    "SELECT library_id FROM subscribes WHERE id=?1",
                    [self.subscribe.to_string()],
                    |row| row.get(0),
                )
                .unwrap()
        }
        pub fn pending(&self, kind: MediaKind) {
            let torrent = Torrent {
                id: None,
                site_id: domain::SiteId::new(),
                title: if kind == MediaKind::Tv {
                    "The.Long.Watch.S01E01.1080p.WEB-DL".into()
                } else {
                    "The.Matrix.1999.1080p.WEB-DL".into()
                },
                enclosure: "magnet:?xt=urn:btih:finite-removal-transfer".into(),
                size_bytes: Some(1024),
                seeders: Some(1),
                free: false,
                free_2x: false,
                free_until: None,
                hr: Some(false),
                imdb_id: None,
                leechers: None,
                snatched: None,
                upload_time: None,
                detail_url: None,
                category: None,
                poster_url: None,
            };
            self.state
                .store()
                .record_pending_submission(
                    self.subscribe,
                    100,
                    &api::store::PendingDownload {
                        submitted_at: Some(1000),
                        torrent,
                        release_override: None,
                        downloader_id: None,
                    },
                )
                .unwrap();
        }
        pub fn succeeded_with_binding_gap(&self) -> store::LibraryRemoval {
            let handle = self.state.store();
            let store = handle.as_ref();
            let operation = store.begin_library_removal(&self.removed.id).unwrap();
            store
                .set_removal_state(&operation.operation_id, "cleaning", None)
                .unwrap();
            let receipt = store
                .clean_library_removal(&operation.operation_id)
                .unwrap();
            assert_eq!(receipt.state, "succeeded");
            assert!(store.get_library(&self.removed.id).unwrap().is_none());
            // Model the durable state between library commit and subscribe commit.
            rusqlite::Connection::open(self.temp.path().join("data/subscribe.db"))
                .unwrap()
                .execute(
                    "UPDATE subscribes SET library_id=?2 WHERE id=?1",
                    rusqlite::params![self.subscribe.to_string(), self.removed.id],
                )
                .unwrap();
            receipt
        }
    }
    pub fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    }
    pub fn request(method: &str, path: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", "Bearer removal-subscribe-secret")
            .body(Body::empty())
            .unwrap()
    }
    pub async fn json(response: axum::response::Response) -> serde_json::Value {
        serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap()).unwrap()
    }
    pub async fn removed(fixture: &Fixture, operation: &str) {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let response = fixture
                    .app()
                    .oneshot(request(
                        "GET",
                        &format!("/api/v1/library-removals/{operation}"),
                    ))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let body = json(response).await;
                assert_ne!(body["data"]["state"], "failed", "{body}");
                if body["data"]["state"] == "succeeded" {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("finite Library removal must complete");
    }
    pub async fn detached(fixture: &Fixture) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while fixture.binding().is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("successful removal recovery must detach Subscribe bindings");
        assert_eq!(fixture.raw_binding(), None);
    }
}
use axum::http::StatusCode;
use domain::MediaKind;
use support::*;
use tower::ServiceExt;

#[test]
fn subscribe_bound_to_deleted_library_falls_back_to_default() {
    for kind in [MediaKind::Movie, MediaKind::Tv] {
        let fixture = Fixture::new(kind);
        fixture.pending(kind);
        runtime().block_on(async {
            let lease = fixture
                .state
                .acquire_library_work(&fixture.removed.id)
                .unwrap();
            let response = fixture
                .app()
                .oneshot(request(
                    "DELETE",
                    &format!("/api/v1/libraries/{}", fixture.removed.id),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            assert!(
                lease.control().is_cancelled(),
                "DELETE must immediately cancel Library work"
            );
            let body = json(response).await;
            let operation = body["data"]["operation_id"].as_str().unwrap();
            removed(&fixture, operation).await;
            assert_eq!(
                fixture.raw_binding(),
                None,
                "durable Subscribe binding must be NULL before success is exposed"
            );
            assert_eq!(fixture.binding(), None);
            assert!(lease.publish(|| Ok(())).is_err());
            let store = fixture.state.store();
            assert_eq!(
                store.as_ref().default_library(kind).unwrap().unwrap().id,
                fixture.default.id
            );
            let state = fixture.state.clone();
            let id = fixture.subscribe;
            let result = tokio::task::spawn_blocking(move || api::worker::transfer_one(&state, id))
                .await
                .unwrap();
            assert!(
                result.is_ok(),
                "Transfer must resolve the same-kind default: {result:?}"
            );
            let rows = store
                .as_ref()
                .file_coverage_for_media(fixture.media)
                .unwrap();
            assert_eq!(
                rows.len(),
                1,
                "a completed download must really publish into the default Library"
            );
            assert_eq!(rows[0].file.library_id.to_string(), fixture.default.id);
            assert!(
                rows[0]
                    .file
                    .path
                    .starts_with(&fixture.default.root_paths[0])
            );
            assert_eq!(
                std::fs::read(&rows[0].file.path).unwrap(),
                std::fs::read(&fixture.source).unwrap()
            );
            assert!(
                store
                    .as_ref()
                    .load_pending(fixture.subscribe)
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(
                store
                    .as_ref()
                    .load_pending_state(fixture.subscribe, "imported")
                    .unwrap()
                    .len(),
                1
            );
        });
    }
}

#[test]
fn startup_recovery_detaches_bindings_after_a_succeeded_library_commit() {
    let fixture = Fixture::new(MediaKind::Movie);
    let receipt = fixture.succeeded_with_binding_gap();
    runtime().block_on(async {
        api::library_lifecycle::resume_library_removals(&fixture.state).unwrap();
        detached(&fixture).await;
        api::library_lifecycle::resume_library_removals(&fixture.state).unwrap();
        let store = fixture.state.store();
        assert_eq!(
            store
                .as_ref()
                .library_removal(&receipt.operation_id)
                .unwrap()
                .unwrap(),
            receipt
        );
        assert_eq!(fixture.binding(), None);
    });
}

#[test]
fn repeating_successful_removal_retries_detachment_instead_of_early_returning() {
    let fixture = Fixture::new(MediaKind::Tv);
    let receipt = fixture.succeeded_with_binding_gap();
    runtime().block_on(async {
        let retried =
            api::library_lifecycle::start_library_removal(&fixture.state, &fixture.removed.id)
                .unwrap();
        assert_eq!(retried.operation_id, receipt.operation_id);
        detached(&fixture).await;
        let again =
            api::library_lifecycle::start_library_removal(&fixture.state, &fixture.removed.id)
                .unwrap();
        assert_eq!(again.operation_id, receipt.operation_id);
        assert_eq!(fixture.binding(), None);
    });
}
