use super::*;

#[test]
fn library_markers_refresh_works_when_auto_switches_off_and_rejects_movies() {
    let fixture = Fixture::new();
    let _ep1 = fixture.file(1);
    let _ep2 = fixture.file(2);

    // Ensure auto switches are OFF on the TV library.
    let store = fixture.state.store();
    store
        .set_library_intro_settings(&fixture.library, false, false)
        .unwrap();

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let app = router(fixture.state.clone());
    let res = runtime
        .block_on(app.clone().oneshot(request(
            "POST",
            &format!("/api/v1/libraries/{}/markers/refresh", fixture.library),
            Some("management-secret"),
            json!({ "mode": "missing" }),
        )))
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = runtime.block_on(json_body(res));
    assert_eq!(body["data"]["seasons_total"], 1);
    assert_eq!(body["data"]["seasons_queued"], 1);
    assert_eq!(body["data"]["files_queued"], 2);

    // Queue counts must be strictly isolated: 0 in metadata queue, 2 in fingerprint queue.
    let meta_status = runtime.block_on(async {
        let res = app
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/probe/status",
                Some("management-secret"),
                json!({}),
            ))
            .await
            .unwrap();
        json_body(res).await
    });
    assert_eq!(meta_status["data"]["total_pending"], 0);

    let fp_status = runtime.block_on(async {
        let res = app
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/probe/fingerprint/status",
                Some("management-secret"),
                json!({}),
            ))
            .await
            .unwrap();
        json_body(res).await
    });
    assert_eq!(fp_status["data"]["total_pending"], 2);
    assert_eq!(fp_status["data"]["libraries"].as_array().unwrap().len(), 1);

    // Clearing metadata queue must NOT cancel the marker_refresh jobs.
    let cancel_meta = runtime
        .block_on(app.clone().oneshot(request(
            "POST",
            "/api/v1/probe/cancel",
            Some("management-secret"),
            json!({}),
        )))
        .unwrap();
    assert_eq!(cancel_meta.status(), StatusCode::OK);
    let cancel_body = runtime.block_on(json_body(cancel_meta));
    assert_eq!(cancel_body["data"]["cancelled_units"], 0);
    assert_eq!(store.fingerprint_queue_counts().unwrap().total_pending, 2);

    // Movie library must be rejected.
    let movie_lib = store.default_library(MediaKind::Movie).unwrap().unwrap();
    let movie_res = runtime
        .block_on(app.oneshot(request(
            "POST",
            &format!("/api/v1/libraries/{}/markers/refresh", movie_lib.id),
            Some("management-secret"),
            json!({ "mode": "missing" }),
        )))
        .unwrap();
    assert_eq!(movie_res.status(), StatusCode::BAD_REQUEST);
}

#[test]
fn playback_probe_never_triggers_fingerprint_even_when_library_auto_enabled() {
    let fixture = Fixture::new();
    let ep1 = fixture.file(1);
    let store = fixture.state.store();
    store
        .set_library_intro_settings(&fixture.library, true, true)
        .unwrap();

    // Seed valid media info (duration_ms > 0) so metadata is already valid, while fingerprint is missing.
    let tracks = library::Tracks {
        video: Some(library::VideoTrack {
            codec: Some("h264".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    store
        .put_file_meta_versioned(
            &ep1.file_id.to_string(),
            &tracks,
            Some(&ep1.version.source_version),
            Some(2_400_000),
        )
        .unwrap();

    let coverage = store.file_coverage_by_id(ep1.file_id).unwrap().unwrap();
    let result = fixture
        .state
        .probe
        .request_probe(
            &coverage,
            api::probe_manager::policy::ProbeRequestOrigin::Playback,
        )
        .unwrap();
    assert_eq!(
        result,
        api::probe_manager::policy::ProbeRequestResult::Complete,
        "Playback must not enqueue fingerprint work when metadata is already valid"
    );
    assert_eq!(store.fingerprint_queue_counts().unwrap().total_pending, 0);
}

#[test]
fn metadata_pause_does_not_pause_fingerprint_queue() {
    let fixture = Fixture::new();
    fixture.state.probe.pause_background();
    assert!(fixture.state.probe.background_is_paused());
    assert!(
        !fixture.state.probe.fingerprint_is_paused(),
        "pausing metadata queue must not pause the independent fingerprint queue"
    );
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let app = router(fixture.state.clone());
    let fp_status = runtime.block_on(async {
        let res = app
            .oneshot(request(
                "GET",
                "/api/v1/probe/fingerprint/status",
                Some("management-secret"),
                json!({}),
            ))
            .await
            .unwrap();
        json_body(res).await
    });
    assert_eq!(fp_status["data"]["paused"], false);
}

#[test]
fn enabling_library_intro_and_fingerprint_auto_enqueues_existing_episodes() {
    let fixture = Fixture::new();
    let ep1 = fixture.file(1);
    let _ep2 = fixture.file(2);
    let store = fixture.state.store();
    store
        .set_library_intro_settings(&fixture.library, false, false)
        .unwrap();

    // Seed valid metadata (with an audio track) on ep1; leave ep2 without metadata. Both must enter fingerprint queue.
    let tracks = library::Tracks {
        video: Some(library::VideoTrack::default()),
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
    };
    store
        .put_file_meta_versioned(
            &ep1.file_id.to_string(),
            &tracks,
            Some(&ep1.version.source_version),
            Some(2_400_000),
        )
        .unwrap();

    // Pause both queues so jobs stay durable for deterministic inspection.
    fixture.state.probe.pause_background();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let app = router(fixture.state.clone());
    let _ = runtime
        .block_on(app.clone().oneshot(request(
            "POST",
            "/api/v1/probe/fingerprint/pause",
            Some("management-secret"),
            json!({}),
        )))
        .unwrap();

    let patch_res = runtime
        .block_on(app.oneshot(request(
            "PATCH",
            &format!("/api/v1/libraries/{}", fixture.library),
            Some("management-secret"),
            json!({ "detect_intros": true, "enable_fingerprint": true }),
        )))
        .unwrap();
    assert_eq!(patch_res.status(), StatusCode::OK);

    // Wait briefly for the spawned background enqueue task to register both files.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        if store.fingerprint_queue_counts().unwrap().total_pending >= 2 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let counts = store.fingerprint_queue_counts().unwrap();
    assert_eq!(
        counts.total_pending, 2,
        "enabling detect_intros + enable_fingerprint must enqueue existing TV episodes into the independent fingerprint queue"
    );
    assert_eq!(
        store.probe_queue_summary().unwrap().total_pending,
        0,
        "auto-enqueued fingerprint jobs must not inflate metadata queue"
    );
}

async fn wait_for_auto_fingerprint(fixture: &Fixture, file: &LibraryFile) {
    let ledger = file.file_id.to_string();
    let store = fixture.state.store();
    let (unit, job) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if let Some(unit) = store.active_probe_unit_for_ledger(&ledger).unwrap() {
                let job = store.get_probe_job(&unit.job_id).unwrap().unwrap();
                break (unit, job);
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the committed switch must queue existing episodes once contention clears");
    assert_eq!(unit.ledger_id, ledger);
    assert_eq!(job.kind, "fingerprint_probe");
    assert_eq!(job.status, "queued");
}

#[test]
fn enabling_auto_fingerprint_retries_after_all_fs_slots_are_busy() {
    let fixture = Fixture::new();
    let existing = fixture.file(1);
    fixture.cache(&existing, Some(2_400_000));
    let held: Vec<_> = std::iter::from_fn(|| fixture.state.fs_work.try_reserve().ok()).collect();
    assert!(!held.is_empty());

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let response = router(fixture.state.clone())
                .oneshot(request(
                    "PATCH",
                    &format!("/api/v1/libraries/{}", fixture.library),
                    Some("management-secret"),
                    json!({ "detect_intros": true, "enable_fingerprint": true }),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                json_body(response).await["data"]["enable_fingerprint"],
                true
            );

            // Let the ready background task turn while capacity is still
            // held, then make a worker available without a second PATCH.
            tokio::task::yield_now().await;
            assert_eq!(fixture.state.fs_work.available_permits(), 0);
            assert_eq!(
                fixture
                    .state
                    .store()
                    .fingerprint_queue_counts()
                    .unwrap()
                    .total_pending,
                0
            );
            drop(held);
            wait_for_auto_fingerprint(&fixture, &existing).await;
        });
}

#[test]
fn enabling_auto_fingerprint_waits_for_reconfiguration_in_the_same_patch() {
    let fixture = Fixture::new();
    let existing = fixture.file(1);
    fixture.cache(&existing, Some(2_400_000));
    let work = fixture
        .state
        .acquire_library_work(&fixture.library)
        .unwrap();

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let response = router(fixture.state.clone())
                .oneshot(request(
                    "PATCH",
                    &format!("/api/v1/libraries/{}", fixture.library),
                    Some("management-secret"),
                    json!({
                        "display_locale": "en-US",
                        "detect_intros": true,
                        "enable_fingerprint": true,
                    }),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            assert!(json_body(response).await["data"]["operation_id"].is_string());

            // The accepted reindex is waiting for the old Library lease to
            // drain. Its combined enable request must not disappear.
            tokio::task::yield_now().await;
            assert_eq!(
                fixture
                    .state
                    .store()
                    .fingerprint_queue_counts()
                    .unwrap()
                    .total_pending,
                0
            );
            drop(work);
            wait_for_auto_fingerprint(&fixture, &existing).await;
        });
}

#[test]
fn jellyfin_playback_info_enqueues_metadata_probe_even_when_paused() {
    let fixture = Fixture::new();
    let ep1 = fixture.file(1);
    let store = fixture.state.store();
    // Turn ON auto-fingerprint to prove Jellyfin playback ONLY queues metadata, never fingerprint.
    store
        .set_library_intro_settings(&fixture.library, true, true)
        .unwrap();
    // Pause metadata queue to prove Jellyfin playback gets pause-exempt metadata probing.
    fixture.state.probe.pause_background();

    let admin_id = store.admin_user_id().unwrap();
    let token = "jellyfin-playback-probe-token";
    store.set_user_token(admin_id, token).unwrap();

    let item_id = domain::TypedItemId::Unit {
        media: fixture.media,
        key: domain::UnitKey::new(1, 1),
    }
    .to_wire_string();

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let app = router(fixture.state.clone());
    let req = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/Items/{item_id}/PlaybackInfo"))
        .header("X-Emby-Token", token)
        .header(
            "X-Emby-Authorization",
            r#"MediaBrowser Client="Infuse", Device="AppleTV", DeviceId="dev-1", Version="8.0""#,
        )
        .body(axum::body::Body::empty())
        .unwrap();
    let res = runtime.block_on(app.oneshot(req)).unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let job = store
        .active_probe_job_for_scope(&format!("ledger:{}", ep1.file_id))
        .unwrap()
        .expect("Jellyfin PlaybackInfo must enqueue a metadata probe job");
    assert_eq!(job.kind, "media_probe");
    assert_eq!(
        store.fingerprint_queue_counts().unwrap().total_pending,
        0,
        "Jellyfin playback must never enqueue fingerprint work"
    );
    assert!(
        fixture.state.probe.has_paused_exempt_work(),
        "Jellyfin playback metadata probe must be exempt from background metadata pause"
    );
}

#[test]
fn jellyfin_get_playback_info_enqueues_metadata_probe_even_when_paused() {
    let fixture = Fixture::new();
    let ep1 = fixture.file(1);
    let store = fixture.state.store();
    store
        .set_library_intro_settings(&fixture.library, true, true)
        .unwrap();
    fixture.state.probe.pause_background();

    let admin_id = store.admin_user_id().unwrap();
    let token = "jellyfin-get-playback-probe-token";
    store.set_user_token(admin_id, token).unwrap();

    let item_id = domain::TypedItemId::Unit {
        media: fixture.media,
        key: domain::UnitKey::new(1, 1),
    }
    .to_wire_string();

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let app = router(fixture.state.clone());
    let req = axum::http::Request::builder()
        .method("GET")
        .uri(format!("/Items/{item_id}/PlaybackInfo"))
        .header("X-Emby-Token", token)
        .header(
            "X-Emby-Authorization",
            r#"MediaBrowser Client="VidHub", Device="iPad", DeviceId="dev-get-1", Version="3.0""#,
        )
        .body(axum::body::Body::empty())
        .unwrap();
    let res = runtime.block_on(app.oneshot(req)).unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let job = store
        .active_probe_job_for_scope(&format!("ledger:{}", ep1.file_id))
        .unwrap()
        .expect("GET Jellyfin PlaybackInfo must enqueue a metadata probe job");
    assert_eq!(job.kind, "media_probe");
    assert_eq!(
        store.fingerprint_queue_counts().unwrap().total_pending,
        0,
        "GET Jellyfin playback must never enqueue fingerprint work"
    );
    assert!(
        fixture.state.probe.has_paused_exempt_work(),
        "GET Jellyfin playback metadata probe must be exempt from background metadata pause"
    );
}

#[test]
fn auto_fingerprint_resumes_after_separate_locale_patch() {
    assert_locale_interruption_outcome(false);
}

#[test]
fn auto_fingerprint_does_not_resume_if_disabled_during_locale_patch() {
    assert_locale_interruption_outcome(true);
}

fn assert_locale_interruption_outcome(disable_automation: bool) {
    let fixture = Fixture::new();
    let existing: Vec<_> = (1..=120)
        .map(|episode| {
            let file = fixture.file(episode);
            fixture.cache(&file, Some(2_400_000));
            file
        })
        .collect();
    let work = fixture
        .state
        .acquire_library_work(&fixture.library)
        .unwrap();
    let store = fixture.state.store();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let app = router(fixture.state.clone());
            let path = format!("/api/v1/libraries/{}", fixture.library);
            let response = app
                .clone()
                .oneshot(request(
                    "PATCH",
                    &path,
                    Some("management-secret"),
                    json!({ "detect_intros": true, "enable_fingerprint": true }),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                loop {
                    let pending = store.fingerprint_queue_counts().unwrap().total_pending;
                    if pending > 0 {
                        assert!(pending < 120, "the initial pass must still have work");
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            let response = app
                .oneshot(request(
                    "PATCH",
                    &path,
                    Some("management-secret"),
                    if disable_automation {
                        json!({ "display_locale": "en-US", "enable_fingerprint": false })
                    } else {
                        json!({ "display_locale": "en-US" })
                    },
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            drop(work);
            let expected = if disable_automation { 0 } else { 120 };
            let filled = tokio::time::timeout(std::time::Duration::from_secs(6), async {
                loop {
                    if store.library_lifecycle_state(&fixture.library).unwrap() == "ready"
                        && store.fingerprint_queue_counts().unwrap().total_pending == expected
                        && fixture.state.library_work_idle_for_test()
                    {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(
                filled.is_ok(),
                "locale reindex did not converge to {expected} queued tasks: {} remain queued",
                store.fingerprint_queue_counts().unwrap().total_pending,
            );
            if disable_automation {
                assert!(
                    !store
                        .get_library(&fixture.library)
                        .unwrap()
                        .unwrap()
                        .enable_fingerprint
                );
                return;
            }
            for file in &existing {
                let unit = store
                    .active_probe_unit_for_ledger(&file.file_id.to_string())
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    store.get_probe_job(&unit.job_id).unwrap().unwrap().kind,
                    "fingerprint_probe"
                );
            }
        });
}

#[test]
fn review_fcd_episode_zero() {
    let mut results = vec![];
    for mode in ["force", "missing"] {
        let fixture = Fixture::new();
        let file = fixture.file(0);
        let row = fixture
            .state
            .store()
            .file_coverage_by_id(file.file_id)
            .unwrap()
            .unwrap();
        assert_eq!(row.units, vec![domain::UnitKey::new(1, 0)]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let resp = runtime
            .block_on(router(fixture.state.clone()).oneshot(request(
                "POST",
                &format!("/api/v1/libraries/{}/markers/refresh", fixture.library),
                Some("management-secret"),
                json!({"mode":mode}),
            )))
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = runtime.block_on(json_body(resp));
        let data = &body["data"];
        results.push((
            data["seasons_total"].as_u64().unwrap(),
            data["files_queued"].as_u64().unwrap(),
        ));
    }
    assert_eq!(results, vec![(1, 1), (1, 1)]);
}

#[test]
fn review_fcd_episode_zero_controls() {
    let fixture = Fixture::new();
    let store = fixture.state.store();
    let lib = store.get_library(&fixture.library).unwrap().unwrap();
    let root = &lib.root_paths[0];
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let call_refresh = |mode: &str| {
        let resp = runtime
            .block_on(router(fixture.state.clone()).oneshot(request(
                "POST",
                &format!("/api/v1/libraries/{}/markers/refresh", fixture.library),
                Some("management-secret"),
                json!({"mode": mode}),
            )))
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = runtime.block_on(json_body(resp));
        (
            body["data"]["seasons_total"].as_u64().unwrap(),
            body["data"]["files_queued"].as_u64().unwrap(),
        )
    };

    // 1. S00E00 + S01E00 + S01E01 coexist; multi-episode file is excluded.
    let s0e0_path = root.join("S00E00.mkv");
    std::fs::write(&s0e0_path, b"video-s0e0").unwrap();
    publish_fixture_file(
        &store,
        &FixtureFile {
            media_id: fixture.media,
            path: s0e0_path.display().to_string(),
            season: Some(0),
            episode: Some(0),
            ..Default::default()
        },
    )
    .unwrap();
    let _ep0 = fixture.file(0);
    let _ep1 = fixture.file(1);
    let multi_path = root.join("S01E02E03.mkv");
    std::fs::write(&multi_path, b"video-multi").unwrap();
    let multi = publish_fixture_file(
        &store,
        &FixtureFile {
            media_id: fixture.media,
            path: multi_path.display().to_string(),
            season: Some(1),
            episode: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    let db = rusqlite::Connection::open(store.data_dir().join("library.db")).unwrap();
    db.execute(
        "INSERT INTO library_file_units(file_id, library_id, media_id, season, episode)
         VALUES (?1, ?2, ?3, 1, 3)",
        rusqlite::params![
            multi.file_id.to_string(),
            fixture.library,
            fixture.media.to_string()
        ],
    )
    .unwrap();
    drop(db);
    assert_eq!(call_refresh("force"), (2, 3));

    // 2. Deferred analysis capture check sees queued episode 0 (S01E00).
    assert!(
        store
            .has_pending_initial_season_captures(fixture.media, 1)
            .unwrap()
    );

    // 3. On a fresh fixture where season 0 (S00E00) already has markers, missing skips season 0
    //    and queues season 1 (S01E00 + S01E01) with seasons_total=2, files_queued=2.
    let fixture2 = Fixture::new();
    let store2 = fixture2.state.store();
    let lib2 = store2.get_library(&fixture2.library).unwrap().unwrap();
    let s0e0_2 = lib2.root_paths[0].join("S00E00.mkv");
    std::fs::write(&s0e0_2, b"video-s0e0").unwrap();
    publish_fixture_file(
        &store2,
        &FixtureFile {
            media_id: fixture2.media,
            path: s0e0_2.display().to_string(),
            season: Some(0),
            episode: Some(0),
            ..Default::default()
        },
    )
    .unwrap();
    let _ep0_2 = fixture2.file(0);
    let _ep1_2 = fixture2.file(1);
    let mut marker =
        store::test_support::fixture_marker(&store2, fixture2.media, domain::UnitKey::new(0, 0));
    marker.intro_start_ms = Some(0);
    marker.intro_end_ms = Some(30_000);
    store2.put_fixture_marker(&marker).unwrap();
    let resp = runtime
        .block_on(router(fixture2.state.clone()).oneshot(request(
            "POST",
            &format!("/api/v1/libraries/{}/markers/refresh", fixture2.library),
            Some("management-secret"),
            json!({"mode": "missing"}),
        )))
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = runtime.block_on(json_body(resp));
    assert_eq!(
        (
            body["data"]["seasons_total"].as_u64().unwrap(),
            body["data"]["files_queued"].as_u64().unwrap(),
        ),
        (2, 2)
    );
}
