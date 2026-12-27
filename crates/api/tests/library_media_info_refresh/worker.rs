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

#[test]
fn round35_playback_range_does_not_restart_metadata_during_backoff() {
    let mut fixture = Fixture::new();
    let file = fixture.file(1);
    bind_test_device(&fixture);
    let tracks = Arc::new(Tracks(AtomicBool::new(true)));
    let budget = Arc::new(api::blocking_budget::BlockingBudget::new(1));
    fixture.state = fixture
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            Arc::new(NoCapture),
            tracks,
        )
        .unwrap()
        .with_http_work(budget.clone());
    let clock = Arc::new(api::probe_manager::clock::FakeClock::new(1_000_000));
    fixture.state.probe.set_clock(clock.clone());
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert!(fixture.state.probe.try_start_workers());
        let store = fixture.state.store();
        let app = router(fixture.state.clone());
        let key = store::ProbeStageKey {
            ledger_id: file.file_id.to_string(),
            context_key: api::fingerprint_job::current_source_version(&file.path),
            stage: store::ProbeStage::Metadata,
        };
        let play = || async {
            let response = app
                .clone()
                .oneshot(jellyfin_playback(&fixture, 1, true))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
            assert_eq!(response.headers()["content-range"], "bytes 0-3/13");
            assert_eq!(
                &axum::body::to_bytes(response.into_body(), 16)
                    .await
                    .unwrap()[..],
                b"fixt"
            );
            // The callback reserves this sole permit synchronously when the route
            // opens the ranged body; it is held until the admission closure returns.
            drop(
                budget
                    .reserve(std::time::Duration::from_secs(2))
                    .await
                    .unwrap(),
            );
        };
        play().await;
        let failed = store
            .latest_probe_job_for_ledger(&key.ledger_id)
            .unwrap()
            .unwrap();
        wait_for_job(&store, &failed, "failed").await;
        let stage = store.get_probe_stage(&key).unwrap().unwrap();
        assert_eq!(stage.failure_count, 1);
        assert_eq!(stage.next_retry_at_ms, Some(1_060_000));

        clock.set(1_059_999);
        play().await;
        assert_eq!(
            store
                .latest_probe_job_for_ledger(&key.ledger_id)
                .unwrap()
                .as_deref(),
            Some(failed.as_str())
        );
        let unchanged = store.get_probe_stage(&key).unwrap().unwrap();
        assert_eq!(unchanged.failure_count, 1);
        assert_eq!(unchanged.next_retry_at_ms, stage.next_retry_at_ms);
        fixture.state.probe.shutdown_workers().await.unwrap();
    });
}

#[test]
fn round35_pause_retry_tick_dispatches_fingerprint_with_only_metadata_paused() {
    let mut fixture = Fixture::new();
    let file = fixture.file(1);
    fixture.cache(&file, Some(2_400_000));
    let store = fixture.state.store();
    store
        .set_library_intro_settings(&fixture.library, true, true)
        .unwrap();
    store
        .save_raw_scrape_settings(
            r#"{"fingerprint_sampling_mode":"full_window","fingerprint_duration_secs":180}"#,
        )
        .unwrap();
    fixture.state = fixture
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            Arc::new(NoCapture),
            Arc::new(Tracks(AtomicBool::new(false))),
        )
        .unwrap();
    let now = api::job_loop::unix_now();
    let clock = Arc::new(api::probe_manager::clock::FakeClock::new(now * 1000));
    fixture.state.probe.set_clock(clock);
    fixture.state.probe.pause_background();
    assert!(!fixture.state.probe.fingerprint_is_paused());
    let key = store::ProbeStageKey {
        ledger_id: file.file_id.to_string(),
        context_key: fixture_context_key(&store, &file, 180, Some(2_400_000)),
        stage: store::ProbeStage::Intro,
    };
    let failure_at = (now - 60) * 1000;
    assert!(
        store
            .claim_probe_stage(&key, "tick-fixture", failure_at)
            .unwrap()
    );
    assert!(
        store
            .finish_probe_stage(
                &key,
                "tick-fixture",
                &store::ProbeStageCompletion::Failed {
                    error_kind: "fixture".into(),
                    error: "synthetic failure".into(),
                },
                failure_at
            )
            .unwrap()
    );
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let handle = api::job_loop::spawn_job_loop_with(
            fixture.state.clone(),
            std::time::Duration::from_millis(10),
            move || now,
        );
        let dispatched = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(id) = store.latest_probe_job_for_ledger(&key.ledger_id).unwrap() {
                    break id;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        handle.shutdown().await.unwrap();
        let id = dispatched.expect("actual scheduler tick must run eligible fingerprint retries");
        assert_eq!(
            store.get_probe_job(&id).unwrap().unwrap().kind,
            "fingerprint_probe"
        );
        assert!(fixture.state.probe.background_is_paused());
    });
}

#[test]
fn round35_playback_does_not_supersede_a_paused_fingerprint_while_metadata_waits() {
    let fixture = Fixture::new();
    let file = fixture.file(1);
    let ledger_id = file.file_id.to_string();
    let store = fixture.state.store();
    store
        .set_library_intro_settings(&fixture.library, true, true)
        .unwrap();
    let clock = Arc::new(api::probe_manager::clock::FakeClock::new(1_000_000));
    fixture.state.probe.set_clock(clock.clone());
    fixture.state.probe.pause_fingerprint();
    let row = store.file_coverage_by_id(file.file_id).unwrap().unwrap();
    assert_eq!(
        fixture
            .state
            .probe
            .enqueue_auto_fingerprint_for_file(&row)
            .unwrap(),
        api::probe_manager::AutoFingerprintAdmission::Queued
    );
    let queued = store
        .latest_probe_job_for_ledger(&ledger_id)
        .unwrap()
        .unwrap();
    // Crash after the versioned metadata failure commits but before the
    // worker finishes its durable unit. Recovery requeues the original job.
    let key = store::ProbeStageKey {
        ledger_id: ledger_id.clone(),
        context_key: api::fingerprint_job::current_source_version(&file.path),
        stage: store::ProbeStage::Metadata,
    };
    assert!(
        store
            .start_probe_unit(&queued, &ledger_id, store::ProbeDispatchStage::Metadata)
            .unwrap()
    );
    assert!(
        store
            .library_write(|db| db.claim_metadata_failure(&key, &queued, 1_000_000))
            .unwrap()
    );
    assert!(
        store
            .finish_probe_stage(
                &key,
                &queued,
                &store::ProbeStageCompletion::Failed {
                    error_kind: "network".into(),
                    error: "fixture failure".into(),
                },
                1_000_000,
            )
            .unwrap()
    );
    store.reset_running_probe_units().unwrap();
    let due = store
        .get_probe_stage(&key)
        .unwrap()
        .unwrap()
        .next_retry_at_ms
        .unwrap();
    bind_test_device(&fixture);
    let budget = Arc::new(api::blocking_budget::BlockingBudget::new(1));
    let app = router(fixture.state.clone().with_http_work(budget.clone()));
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let play = || async {
            let response = app
                .clone()
                .oneshot(jellyfin_playback(&fixture, 1, true))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
            let _ = axum::body::to_bytes(response.into_body(), 16)
                .await
                .unwrap();
            drop(
                budget
                    .reserve(std::time::Duration::from_secs(2))
                    .await
                    .unwrap(),
            );
        };
        clock.set(due - 1);
        play().await;
        assert_eq!(
            store
                .latest_probe_job_for_ledger(&ledger_id)
                .unwrap()
                .as_deref(),
            Some(queued.as_str())
        );
        assert_eq!(
            store.get_probe_job(&queued).unwrap().unwrap().status,
            "queued"
        );
        clock.set(due);
        play().await;
        let playback = store
            .latest_probe_job_for_ledger(&ledger_id)
            .unwrap()
            .unwrap();
        assert_ne!(playback, queued);
        assert_eq!(
            store.get_probe_job(&playback).unwrap().unwrap().kind,
            "media_probe"
        );
        assert_eq!(
            store.get_probe_job(&queued).unwrap().unwrap().status,
            "cancelled"
        );
        assert!(fixture.state.probe.fingerprint_is_paused());
    });
}

#[test]
fn playback_info_waits_briefly_and_returns_probed_media_streams_on_first_play() {
    struct DelayedTracks;
    impl api::probe_manager::TracksProbe for DelayedTracks {
        fn probe(
            &self,
            _: &std::path::Path,
            _: &library::WorkControl,
        ) -> Result<(library::Tracks, Option<i64>), library::LibraryError> {
            std::thread::sleep(std::time::Duration::from_millis(30));
            Ok((
                library::Tracks {
                    video: Some(library::VideoTrack {
                        stream_index: Some(0),
                        codec: Some("hevc".into()),
                        width: Some(3840),
                        height: Some(1608),
                        color_transfer: Some("smpte2084".into()),
                        is_default: true,
                        ..Default::default()
                    }),
                    audio: vec![library::AudioTrack {
                        stream_index: Some(1),
                        codec: Some("eac3".into()),
                        channels: Some(6),
                        is_default: true,
                        ..Default::default()
                    }],
                    subtitles: vec![],
                },
                Some(2_742_091),
            ))
        }
    }

    let mut fixture = Fixture::new();
    let _ep1 = fixture.file(1);
    fixture.state = fixture
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            Arc::new(NoCapture),
            Arc::new(DelayedTracks),
        )
        .unwrap();
    fixture.state.probe.pause_background();

    let store = fixture.state.store();
    let admin_id = store.admin_user_id().unwrap();
    let token = "playback-sync-wait-token";
    store.set_user_token(admin_id, token).unwrap();
    let item_id = domain::TypedItemId::Unit {
        media: fixture.media,
        key: domain::UnitKey::new(1, 1),
    }
    .to_wire_string();

    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert!(fixture.state.probe.try_start_workers());
        let app = router(fixture.state.clone());
        let req = axum::http::Request::builder()
            .method("POST")
            .uri(format!("/Items/{item_id}/PlaybackInfo"))
            .header("X-Emby-Token", token)
            .header(
                "X-Emby-Authorization",
                r#"MediaBrowser Client="SenPlayer", Device="iPhone", DeviceId="sp-1", Version="1.0""#,
            )
            .body(axum::body::Body::empty())
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = json_body(res).await;
        assert!(body["PlaySessionId"].is_string());
        let source = &body["MediaSources"][0];
        assert_eq!(source["RunTimeTicks"], 27_420_910_000i64);
        assert_eq!(source["MediaStreams"][0]["Codec"], "hevc");
        assert_eq!(source["MediaStreams"][0]["Width"], 3840);
        assert_eq!(source["MediaStreams"][0]["VideoRangeType"], "HDR10");
        assert_eq!(source["MediaStreams"][1]["Codec"], "eac3");
        assert_eq!(source["MediaStreams"][1]["Channels"], 6);
    });
}

#[test]
fn playback_info_returns_promptly_when_probe_fails() {
    let mut fixture = Fixture::new();
    let _ep1 = fixture.file(1);
    fixture.state = fixture
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            Arc::new(NoCapture),
            Arc::new(Tracks(AtomicBool::new(true))),
        )
        .unwrap();
    fixture.state.probe.pause_background();

    let store = fixture.state.store();
    let admin_id = store.admin_user_id().unwrap();
    let token = "playback-fail-fast-token";
    store.set_user_token(admin_id, token).unwrap();
    let item_id = domain::TypedItemId::Unit {
        media: fixture.media,
        key: domain::UnitKey::new(1, 1),
    }
    .to_wire_string();

    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert!(fixture.state.probe.try_start_workers());
        let app = router(fixture.state.clone());
        let started = std::time::Instant::now();
        let req = axum::http::Request::builder()
            .method("POST")
            .uri(format!("/Items/{item_id}/PlaybackInfo"))
            .header("X-Emby-Token", token)
            .body(axum::body::Body::empty())
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "PlaybackInfo must wake up promptly on probe failure instead of waiting full timeout"
        );
        let body = json_body(res).await;
        assert!(body["PlaySessionId"].is_string());
    });
}

#[path = "worker/intro_backoff.rs"]
mod intro_backoff;
#[path = "worker/playback_deadline.rs"]
mod playback_deadline;

#[test]
fn review_efae_playback_before_auto_fingerprint_metadata() {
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
    store
        .set_library_intro_settings(&fixture.library, true, true)
        .unwrap();
    let row = store
        .file_coverage_by_id(ordinary.file_id)
        .unwrap()
        .unwrap();
    fixture
        .state
        .probe
        .request_probe(&row, api::probe_manager::policy::ProbeRequestOrigin::Detail)
        .unwrap();
    let pref = store
        .file_coverage_by_id(preferred.file_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        fixture
            .state
            .probe
            .enqueue_auto_fingerprint_for_file(&pref)
            .unwrap(),
        api::probe_manager::AutoFingerprintAdmission::Queued
    );
    let unit = store
        .active_probe_unit_for_ledger(&preferred.file_id.to_string())
        .unwrap()
        .unwrap();
    assert_eq!(unit.stage, store::ProbeDispatchStage::Metadata);
    assert_eq!(
        store.get_probe_job(&unit.job_id).unwrap().unwrap().kind,
        "fingerprint_probe"
    );
    let app = router(fixture.state.clone());
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let response = app
            .oneshot(jellyfin_playback(&fixture, 2, false))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(fixture.state.probe.try_start_workers());
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while observed.0.lock().len() < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        fixture.state.probe.shutdown_workers().await.unwrap();
        assert_eq!(
            observed.0.lock().as_slice(),
            &["Episode.2.mkv", "Episode.1.mkv"]
        );
    });
}
