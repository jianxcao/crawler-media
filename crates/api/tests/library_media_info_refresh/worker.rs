use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

struct Tracks(AtomicBool);
impl api::probe_manager::TracksProbe for Tracks {
    fn probe(
        &self,
        _: &std::path::Path,
        _: &library::WorkControl,
    ) -> Result<(library::Tracks, Option<i64>), library::LibraryError> {
        if self.0.load(Ordering::SeqCst) {
            return Err(library::LibraryError::Probe(
                "source temporarily offline".into(),
            ));
        }
        Ok((
            library::Tracks {
                video: Some(library::VideoTrack {
                    codec: Some("hevc".into()),
                    width: Some(3840),
                    height: Some(2160),
                    ..Default::default()
                }),
                ..Default::default()
            },
            Some(120_000),
        ))
    }
}

struct NoCapture;
impl marker::FingerprintCaptureEngine for NoCapture {
    fn capture_window(
        &self,
        _: &marker::CaptureRequest,
    ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
        Err(marker::CaptureFailure {
            kind: marker::CaptureFailureKind::InvalidWindow,
            message: "disabled fingerprint must not be read".into(),
            metrics: Default::default(),
        })
    }
}

async fn wait_for_job(store: &api::Store, id: &str, expected: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let job = store.get_probe_job(id).unwrap().unwrap();
            if !job.is_active() {
                assert_eq!(job.status, expected);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("media information job must finish");
}

#[test]
fn failed_media_information_can_be_retried_immediately_without_enabling_intros() {
    for (detect, fingerprint) in [(false, false), (true, false), (false, true)] {
        retry_with_settings(detect, fingerprint, "missing");
    }
}

#[test]
fn force_refresh_keeps_old_information_after_failure_and_replaces_it_after_success() {
    retry_with_settings(false, false, "force");
}

fn retry_with_settings(detect: bool, fingerprint: bool, mode: &str) {
    let mut fixture = Fixture::new();
    let file = fixture.file(1);
    if mode == "force" {
        fixture.cache(&file, Some(60_000));
    }
    let original = fixture
        .state
        .store()
        .get_file_meta(&file.file_id.to_string())
        .unwrap();
    fixture
        .state
        .store()
        .set_library_intro_settings(&fixture.library, detect, fingerprint)
        .unwrap();
    let tracks = Arc::new(Tracks(AtomicBool::new(true)));
    fixture.state = fixture
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            Arc::new(NoCapture),
            tracks.clone(),
        )
        .unwrap();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert!(fixture.state.probe.try_start_workers());
        let store = fixture.state.store();
        let app = router(fixture.state.clone());
        let uri = format!("/api/v1/libraries/{}/media-info/refresh", fixture.library);
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                &uri,
                Some("management-secret"),
                json!({ "mode": mode, "request_id": uuid::Uuid::new_v4().to_string() }),
            ))
            .await
            .unwrap();
        assert_eq!(json_body(response).await["data"]["queued"], 1);
        let failed = store
            .latest_probe_job_for_ledger(&file.file_id.to_string())
            .unwrap()
            .unwrap();
        wait_for_job(&store, &failed, "failed").await;
        assert_eq!(
            store.get_file_meta(&file.file_id.to_string()).unwrap(),
            original
        );
        tracks.0.store(false, Ordering::SeqCst);
        let response = app
            .oneshot(request(
                "POST",
                &uri,
                Some("management-secret"),
                json!({ "mode": mode, "request_id": uuid::Uuid::new_v4().to_string() }),
            ))
            .await
            .unwrap();
        assert_eq!(
            json_body(response).await["data"]["queued"],
            1,
            "manual retry must bypass recent failure backoff"
        );
        let retried = store
            .latest_probe_job_for_ledger(&file.file_id.to_string())
            .unwrap()
            .unwrap();
        assert_ne!(retried, failed);
        wait_for_job(&store, &retried, "succeeded").await;
        assert_eq!(
            store
                .latest_probe_job_for_ledger(&file.file_id.to_string())
                .unwrap()
                .unwrap(),
            retried,
            "disabled optional work must not create a successor job"
        );
        let cached = store
            .get_file_meta(&file.file_id.to_string())
            .unwrap()
            .unwrap();
        assert_eq!(cached.video.unwrap().codec.as_deref(), Some("hevc"));
        assert!(
            store
                .get_fingerprint_cache(&file.file_id.to_string())
                .unwrap()
                .is_none()
        );
        fixture.state.probe.shutdown_workers().await.unwrap();
    });
}

struct ProbeStartOrder(Mutex<Vec<String>>);

impl api::probe_manager::TracksProbe for ProbeStartOrder {
    fn probe(
        &self,
        path: &std::path::Path,
        _: &library::WorkControl,
    ) -> Result<(library::Tracks, Option<i64>), library::LibraryError> {
        self.0
            .lock()
            .push(path.file_name().unwrap().to_string_lossy().into_owned());
        Ok((library::Tracks::default(), Some(120_000)))
    }
}

fn jellyfin_playback(
    fixture: &Fixture,
    episode: u32,
    stream: bool,
) -> axum::http::Request<axum::body::Body> {
    let id = domain::TypedItemId::Unit {
        media: fixture.media,
        key: domain::UnitKey::new(1, episode as i32),
    }
    .to_wire_string();
    let (method, path) = if stream {
        ("GET", format!("/emby/Videos/{id}/stream.mp4"))
    } else {
        ("POST", format!("/Items/{id}/PlaybackInfo"))
    };
    axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header("X-Emby-Token", "jellyfin-playback-probe-token")
        .header(
            "X-Emby-Authorization",
            r#"MediaBrowser Client="VidHub", Device="Fixture", DeviceId="media-info-regression""#,
        )
        .header("Range", "bytes=0-3")
        .body(axum::body::Body::empty())
        .unwrap()
}

fn bind_test_device(fixture: &Fixture) {
    let store = fixture.state.store();
    store
        .set_user_token(
            store.admin_user_id().unwrap(),
            "jellyfin-playback-probe-token",
        )
        .unwrap();
}

#[test]
fn jellyfin_ranged_stream_without_session_enqueues_media_information_only() {
    for paused in [false, true] {
        let fixture = Fixture::new();
        let file = fixture.file(1);
        bind_test_device(&fixture);
        let store = fixture.state.store();
        store
            .set_library_intro_settings(&fixture.library, true, true)
            .unwrap();
        if paused {
            fixture.state.probe.pause_background();
        }
        let app = router(fixture.state.clone());
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut head = jellyfin_playback(&fixture, 1, true);
        *head.method_mut() = axum::http::Method::HEAD;
        let response = rt.block_on(app.clone().oneshot(head)).unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        let scope = format!("ledger:{}", file.file_id);
        let mut invalid_range = jellyfin_playback(&fixture, 1, true);
        invalid_range.headers_mut().insert(
            axum::http::header::RANGE,
            axum::http::HeaderValue::from_static("bytes=1000-1001"),
        );
        let response = rt.block_on(app.clone().oneshot(invalid_range)).unwrap();
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert!(store.active_probe_job_for_scope(&scope).unwrap().is_none());
        let response = rt
            .block_on(app.clone().oneshot(jellyfin_playback(&fixture, 1, true)))
            .unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()["content-range"], "bytes 0-3/13");
        let bytes = rt
            .block_on(axum::body::to_bytes(response.into_body(), 16))
            .unwrap();
        assert_eq!(&bytes[..], b"fixt");
        let job = rt.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                loop {
                    if let Some(job) = store.active_probe_job_for_scope(&scope).unwrap() {
                        break job;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("direct range should queue media information without PlaybackInfo")
        });
        let response = rt
            .block_on(app.oneshot(jellyfin_playback(&fixture, 1, true)))
            .unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            store
                .active_probe_job_for_scope(&scope)
                .unwrap()
                .unwrap()
                .id,
            job.id
        );
        assert_eq!(job.kind, "media_probe");
        assert_eq!(store.fingerprint_queue_counts().unwrap().total_pending, 0);
        assert_eq!(fixture.state.probe.background_is_paused(), paused);
    }
}

#[test]
fn jellyfin_playback_media_info_precedes_existing_ordinary_backlog() {
    for (paused, already_queued) in [(false, true), (false, false), (true, true), (true, false)] {
        let mut fixture = Fixture::new();
        let ordinary = fixture.file(1);
        let preferred = fixture.file(2);
        bind_test_device(&fixture);
        let observed = Arc::new(ProbeStartOrder(Mutex::new(Vec::new())));
        fixture.state = fixture
            .state
            .with_probe_engines(
                Arc::new(marker::ChromaprintEngine),
                Arc::new(NoCapture),
                observed.clone(),
            )
            .unwrap();
        let store = fixture.state.store();
        if paused {
            fixture.state.probe.pause_background();
        }
        let queue = |file: &LibraryFile| {
            let coverage = store.file_coverage_by_id(file.file_id).unwrap().unwrap();
            fixture
                .state
                .probe
                .request_probe(
                    &coverage,
                    api::probe_manager::policy::ProbeRequestOrigin::Detail,
                )
                .unwrap();
        };
        queue(&ordinary);
        if already_queued {
            queue(&preferred);
        }
        let previous_job = store
            .latest_probe_job_for_ledger(&preferred.file_id.to_string())
            .unwrap();
        let app = router(fixture.state.clone());
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let response = app
                .oneshot(jellyfin_playback(&fixture, 2, false))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let job = store
                .latest_probe_job_for_ledger(&preferred.file_id.to_string())
                .unwrap()
                .unwrap();
            if let Some(previous) = previous_job {
                assert_eq!(previous, job);
            }
            assert!(fixture.state.probe.try_start_workers());
            wait_for_job(&store, &job, "succeeded").await;
            assert_eq!(
                observed.0.lock().first().map(String::as_str),
                Some("Episode.2.mkv"),
                "paused={paused}, already_queued={already_queued}"
            );
            if paused {
                assert_eq!(&*observed.0.lock(), &["Episode.2.mkv"]);
                assert!(fixture.state.probe.background_is_paused());
            }
            fixture.state.probe.shutdown_workers().await.unwrap();
        });
    }
}
