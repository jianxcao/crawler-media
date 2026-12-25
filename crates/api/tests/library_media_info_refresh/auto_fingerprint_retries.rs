use super::*;
use api::probe_manager::AutoFingerprintAdmission;
use api::probe_manager::policy::{ProbeRequestOrigin, ProbeRequestResult};

async fn wait_for_auto_fingerprint(fixture: &Fixture, file: &LibraryFile) {
    let ledger = file.file_id.to_string();
    let store = fixture.state.store();
    let (unit, job) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if let Some(unit) = store.active_probe_unit_for_ledger(&ledger).unwrap() {
                let pending = store
                    .auto_fingerprint_obligations(i64::MAX, None, 100)
                    .unwrap()
                    .into_iter()
                    .any(|ob| ob.ledger_id == file.file_id);
                if !pending {
                    let job = store.get_probe_job(&unit.job_id).unwrap().unwrap();
                    break (unit, job);
                }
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

fn clear_scan_obligations(store: &store::Store) {
    for ob in store.scan_probe_obligations(100).unwrap() {
        let _ = store.ack_scan_probe_obligation_if_current(&ob).unwrap();
    }
}

fn active_unit_count_readonly(db_path: &std::path::Path) -> i64 {
    let conn =
        rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM probe_job_units WHERE status IN ('queued', 'running')",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

#[test]
fn enable_during_playback_retains_fingerprint_work() {
    enable_during_playback(false);
}

#[test]
fn paused_scan_keeps_independent_fingerprint() {
    enable_during_playback(true);
}

fn enable_during_playback(keep_scan_obligation: bool) {
    let fixture = Fixture::new();
    let store = fixture.state.store();
    store
        .set_library_intro_settings(&fixture.library, false, false)
        .unwrap();
    let mut files = [fixture.file(1), fixture.file(2)];
    clear_scan_obligations(&store);
    assert!(store.scan_probe_obligations(10).unwrap().is_empty());
    files.sort_by_key(|f| f.file_id.to_string());
    let (first, second) = (&files[0], &files[1]);
    if keep_scan_obligation {
        fixture.state.probe.pause_background();
        store
            .arm_scan_probe_obligation(&first.file_id.to_string(), 4000, "publish")
            .unwrap();
    }

    let first_row = store.file_coverage_by_id(first.file_id).unwrap().unwrap();
    let playback_job = match fixture
        .state
        .probe
        .request_probe(&first_row, ProbeRequestOrigin::Playback)
        .unwrap()
    {
        ProbeRequestResult::Queued { job_id } => job_id,
        other => panic!("expected Playback to queue metadata probe, got {other:?}"),
    };
    assert!(
        store
            .start_probe_unit(
                &playback_job,
                &first.file_id.to_string(),
                store::ProbeDispatchStage::Metadata,
            )
            .unwrap()
    );

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let res = router(fixture.state.clone())
                .oneshot(request(
                    "PATCH",
                    &format!("/api/v1/libraries/{}", fixture.library),
                    Some("management-secret"),
                    json!({ "detect_intros": true, "enable_fingerprint": true }),
                ))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);

            wait_for_auto_fingerprint(&fixture, second).await;
            let obs = store
                .auto_fingerprint_obligations(i64::MAX, None, 10)
                .unwrap();
            assert_eq!(obs.len(), 1);
            assert_eq!(obs[0].ledger_id, first.file_id);
            if !keep_scan_obligation {
                assert_eq!(store.probe_queue_summary().unwrap().pending_obligations, 0);
            }

            fixture.cache(first, Some(2_400_000));
            assert!(
                store
                    .finish_probe_unit(&playback_job, &first.file_id.to_string(), true, None)
                    .unwrap()
                    .1
            );
            let _ = api::scan_probe_dispatch::dispatch_once(fixture.state.clone())
                .await
                .unwrap();
            assert_eq!(
                api::scan_probe_dispatch::dispatch_once(fixture.state.clone())
                    .await
                    .unwrap(),
                0
            );

            assert_eq!(store.fingerprint_queue_counts().unwrap().total_pending, 2);
            for file in [first, second] {
                let unit = store
                    .active_probe_unit_for_ledger(&file.file_id.to_string())
                    .unwrap()
                    .expect("expected active fingerprint unit");
                assert_eq!(unit.ledger_id, file.file_id.to_string());
                let job = store.get_probe_job(&unit.job_id).unwrap().unwrap();
                assert_eq!(job.kind, "fingerprint_probe");
                assert_eq!(job.status, "queued");
            }
            assert_eq!(
                store.scan_probe_obligations(10).unwrap().len(),
                usize::from(keep_scan_obligation),
            );
            if keep_scan_obligation {
                let response = router(fixture.state.clone())
                    .oneshot(request(
                        "POST",
                        "/api/v1/probe/fingerprint/cancel",
                        Some("management-secret"),
                        json!({"file_id": first.file_id}),
                    ))
                    .await
                    .unwrap();
                let body = json_body(response).await;
                assert_eq!(body["data"]["cancelled_units"], 1, "{body}");
                assert_eq!(store.fingerprint_queue_counts().unwrap().total_pending, 1);
                fixture.state.probe.resume_background();
                api::scan_probe_dispatch::dispatch_once(fixture.state.clone())
                    .await
                    .unwrap();
                assert_eq!(
                    store.fingerprint_queue_counts().unwrap().total_pending,
                    1,
                    "old scan resurrects fingerprint"
                );
            }
        });
}

#[test]
fn playback_preemption_preserves_auto_fingerprint() {
    playback_preemption(false);
}

#[test]
fn cancel_also_clears_deferred_fingerprint() {
    playback_preemption(true);
}

fn playback_preemption(cancel: bool) {
    let fixture = Fixture::new();
    let store = fixture.state.store();
    let ep = fixture.file(1);
    clear_scan_obligations(&store);
    fixture.state.probe.pause_fingerprint();

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let app = router(fixture.state.clone());
            let patch = app
                .clone()
                .oneshot(request(
                    "PATCH",
                    &format!("/api/v1/libraries/{}", fixture.library),
                    Some("management-secret"),
                    json!({ "detect_intros": true, "enable_fingerprint": true }),
                ))
                .await
                .unwrap();
            assert_eq!(patch.status(), StatusCode::OK);
            wait_for_auto_fingerprint(&fixture, &ep).await;
            let auto_unit = store
                .active_probe_unit_for_ledger(&ep.file_id.to_string())
                .unwrap()
                .unwrap();
            let row = store.file_coverage_by_id(ep.file_id).unwrap().unwrap();
            let playback_job = match fixture
                .state
                .probe
                .request_probe(&row, ProbeRequestOrigin::Playback)
                .unwrap()
            {
                ProbeRequestResult::Queued { job_id } => job_id,
                other => panic!("expected Playback to supersede auto fingerprint, got {other:?}"),
            };
            assert_eq!(
                store
                    .get_probe_job(&auto_unit.job_id)
                    .unwrap()
                    .unwrap()
                    .status,
                "cancelled"
            );
            let obs = store
                .auto_fingerprint_obligations(i64::MAX, None, 10)
                .unwrap();
            assert_eq!(obs.len(), 1);
            assert_eq!(obs[0].ledger_id, ep.file_id);

            fixture.cache(&ep, Some(2_400_000));
            assert!(
                store
                    .finish_probe_unit(&playback_job, &ep.file_id.to_string(), true, None)
                    .unwrap()
                    .1
            );
            assert_eq!(store.probe_queue_summary().unwrap().total_pending, 0);
            let cleared = store.cancel_queued_probe_work(None, "clear_meta").unwrap();
            assert_eq!(cleared.cleared_obligations, 0);

            // While fingerprint queue stays paused, dispatch_once must not enqueue it.
            assert_eq!(
                api::scan_probe_dispatch::dispatch_once(fixture.state.clone())
                    .await
                    .unwrap(),
                0
            );
            assert_eq!(store.fingerprint_queue_counts().unwrap().total_pending, 0);

            if cancel {
                let response = app
                    .clone()
                    .oneshot(request(
                        "POST",
                        "/api/v1/probe/fingerprint/cancel",
                        Some("management-secret"),
                        json!({ "file_id": ep.file_id }),
                    ))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
            }
            let resume = app
                .oneshot(request(
                    "POST",
                    "/api/v1/probe/fingerprint/resume",
                    Some("management-secret"),
                    json!({}),
                ))
                .await
                .unwrap();
            assert_eq!(resume.status(), StatusCode::OK);

            // Even with metadata queue paused, independent auto_fingerprint still dispatches.
            fixture.state.probe.pause_background();
            assert_eq!(
                api::scan_probe_dispatch::dispatch_once(fixture.state.clone())
                    .await
                    .unwrap(),
                usize::from(!cancel)
            );
            if cancel {
                assert_eq!(store.fingerprint_queue_counts().unwrap().total_pending, 0);
                return;
            }
            assert_eq!(store.fingerprint_queue_counts().unwrap().total_pending, 1);
            let unit = store
                .active_probe_unit_for_ledger(&ep.file_id.to_string())
                .unwrap()
                .expect("auto fingerprint must survive playback preemption");
            assert_eq!(unit.ledger_id, ep.file_id.to_string());
            let job = store.get_probe_job(&unit.job_id).unwrap().unwrap();
            assert_eq!(job.kind, "fingerprint_probe");
            assert_eq!(job.status, "queued");
            assert!(store.scan_probe_obligations(10).unwrap().is_empty());
        });
}

#[test]
fn temporary_source_outage_retains_obligation() {
    let fixture = Fixture::new();
    let store = fixture.state.store();
    store
        .set_library_intro_settings(&fixture.library, true, true)
        .unwrap();
    let file = fixture.file(1);
    let row = store.file_coverage_by_id(file.file_id).unwrap().unwrap();
    clear_scan_obligations(&store);
    store.defer_auto_fingerprint(&row, 0).unwrap();

    let clock = Arc::new(api::probe_manager::clock::FakeClock::new(0));
    fixture.state.probe.set_clock(clock.clone());
    let root = file.path.parent().unwrap();
    let moved = root.with_extension("offline");
    std::fs::rename(root, &moved).unwrap();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        api::scan_probe_dispatch::dispatch_once(fixture.state.clone())
            .await
            .unwrap();
        std::fs::rename(moved, root).unwrap();
        assert_eq!(
            api::fingerprint_job::current_source_version(&file.path),
            file.version.source_version
        );
        assert_eq!(
            store
                .auto_fingerprint_obligations(i64::MAX, None, 10)
                .unwrap()
                .len(),
            1
        );
        clock.set(5_000);
        api::scan_probe_dispatch::dispatch_once(fixture.state.clone())
            .await
            .unwrap();
        assert_eq!(store.fingerprint_queue_counts().unwrap().total_pending, 1);
    });
}

#[test]
fn deferred_auto_fingerprint_clears_on_source_change_disable_delete_and_checks_intro_only_cache() {
    let fixture = Fixture::new();
    let store = fixture.state.store();
    store
        .set_library_intro_settings(&fixture.library, true, true)
        .unwrap();
    let changed = fixture.file(1);
    let disabled = fixture.file(2);
    let intro_only = fixture.file(3);
    clear_scan_obligations(&store);

    let row = store.file_coverage_by_id(changed.file_id).unwrap().unwrap();
    store.defer_auto_fingerprint(&row, 100).unwrap();
    // Disk replacement while missing_at IS NULL must clear obligation without creating stale job.
    std::fs::write(&changed.path, b"replaced-source-with-different-length").unwrap();
    // Seed intro-only fingerprint cache without valid metadata duration on intro_only.
    let sample_secs = marker::SamplingPolicy::default().full_window_duration_secs;
    let cache_key = api::fingerprint_job::fingerprint_cache_key_with_profile(
        &intro_only.version.source_version,
        sample_secs,
        None,
        &api::fingerprint_job::profile_for_source(None),
    );
    let intro = marker::CapturedFingerprint {
        window: marker::SampleWindow::new(0, i64::from(sample_secs) * 1000),
        words: vec![1, 2, 3],
        pcm_duration_ms: Some(i64::from(sample_secs) * 1000),
        metrics: Default::default(),
    };
    store
        .put_fingerprint_cache(
            &intro_only.file_id.to_string(),
            &store::FingerprintCacheEntry {
                cache_key,
                algorithm_version: marker::FINGERPRINT_ALGORITHM_VERSION,
                sample_duration_secs: sample_secs,
                media_duration_ms: None,
                intro,
                outro: None,
            },
        )
        .unwrap();
    let intro_row = store
        .file_coverage_by_id(intro_only.file_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        fixture
            .state
            .probe
            .enqueue_auto_fingerprint_for_file(&intro_row)
            .unwrap(),
        AutoFingerprintAdmission::Queued,
        "intro-only cache without valid duration metadata must not be treated as Covered"
    );

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            assert_eq!(
                api::scan_probe_dispatch::dispatch_once(fixture.state.clone())
                    .await
                    .unwrap(),
                1,
                "changed source obligation must be cleared"
            );
            assert!(
                store
                    .active_probe_unit_for_ledger(&changed.file_id.to_string())
                    .unwrap()
                    .is_none()
            );

            let row = store
                .file_coverage_by_id(disabled.file_id)
                .unwrap()
                .unwrap();
            store.defer_auto_fingerprint(&row, 150).unwrap();
            store
                .set_library_intro_settings(&fixture.library, true, false)
                .unwrap();
            assert_eq!(
                api::scan_probe_dispatch::dispatch_once(fixture.state.clone())
                    .await
                    .unwrap(),
                0,
                "switch disable clears the obligation with the settings change"
            );
            assert!(
                store
                    .active_probe_unit_for_ledger(&disabled.file_id.to_string())
                    .unwrap()
                    .is_none()
            );

            // Re-enable, defer, begin removal, and confirm removal clears the obligation.
            store
                .set_library_intro_settings(&fixture.library, true, true)
                .unwrap();
            let row = store
                .file_coverage_by_id(disabled.file_id)
                .unwrap()
                .unwrap();
            store.defer_auto_fingerprint(&row, 200).unwrap();
            assert_eq!(
                store
                    .auto_fingerprint_obligations(i64::MAX, None, 10)
                    .unwrap()
                    .len(),
                1
            );
            let backup_root = fixture._tmp.path().join("tv-backup");
            std::fs::create_dir_all(&backup_root).unwrap();
            let _second_lib = store
                .create_library(
                    MediaKind::Tv,
                    "TV Backup",
                    &[backup_root.to_str().unwrap()],
                    "everyone",
                    true,
                    &[],
                )
                .unwrap();
            let _ = store.begin_library_removal(&fixture.library).unwrap();
            assert_eq!(
                api::scan_probe_dispatch::dispatch_once(fixture.state.clone())
                    .await
                    .unwrap(),
                1,
                "removing library obligation must be cleared"
            );
            assert!(store.scan_probe_obligations(10).unwrap().is_empty());
        });
}

#[test]
fn enable_retries_after_library_reader_contention() {
    let fixture = Fixture::new();
    let existing = fixture.file(1);
    fixture.cache(&existing, Some(2_400_000));
    let db_path = fixture._tmp.path().join("data/library.db");
    let held: Vec<_> = std::iter::from_fn(|| fixture.state.fs_work.try_reserve().ok()).collect();
    assert!(!held.is_empty());

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let app = router(fixture.state.clone());
            let patch_path = format!("/api/v1/libraries/{}", fixture.library);
            let response = app
                .oneshot(request(
                    "PATCH",
                    &patch_path,
                    Some("management-secret"),
                    json!({ "detect_intros": true, "enable_fingerprint": true }),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            let pool = fixture.state.store().reader_pool(store::Db::Library);
            let readers: Vec<_> = std::iter::from_fn(|| pool.try_checkout().ok()).collect();
            assert!(!readers.is_empty());
            assert_eq!(pool.available(), 0);
            drop(held);

            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while pool.waiting() == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("background auto-fingerprint pass must hit the exhausted reader pool");
            tokio::time::timeout(std::time::Duration::from_secs(8), async {
                while pool.waiting() > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("first read must exit with ReadBusy after wait deadline");
            assert_eq!(active_unit_count_readonly(&db_path), 0);
            let other_fs = fixture
                .state
                .fs_work
                .try_reserve()
                .expect("fs_work must be released while backing off after reader contention");
            drop(other_fs);
            drop(readers);
            // No second PATCH — the original accepted pass must recover on its own.
            wait_for_auto_fingerprint(&fixture, &existing).await;
            assert_eq!(
                fixture
                    .state
                    .store()
                    .fingerprint_queue_counts()
                    .unwrap()
                    .total_pending,
                1
            );
        });
}

#[test]
fn duplicate_patch_during_reader_contention_restarts_cleanly() {
    let fixture = Fixture::new();
    let existing = fixture.file(1);
    fixture.cache(&existing, Some(2_400_000));
    let db_path = fixture._tmp.path().join("data/library.db");
    let held: Vec<_> = std::iter::from_fn(|| fixture.state.fs_work.try_reserve().ok()).collect();
    assert!(!held.is_empty());

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let app = router(fixture.state.clone());
            let patch_path = format!("/api/v1/libraries/{}", fixture.library);
            let response = app
                .clone()
                .oneshot(request(
                    "PATCH",
                    &patch_path,
                    Some("management-secret"),
                    json!({ "detect_intros": true, "enable_fingerprint": true }),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            let pool = fixture.state.store().reader_pool(store::Db::Library);
            let readers: Vec<_> = std::iter::from_fn(|| pool.try_checkout().ok()).collect();
            drop(held);
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while pool.waiting() == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(8), async {
                while pool.waiting() > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(active_unit_count_readonly(&db_path), 0);
            // Hold `fs_work` so the retrying task stays parked in backoff, then release
            // readers so the second PATCH passes `reject_conflicting_writes` and arms `rerun_pending`.
            let fs_hold: Vec<_> =
                std::iter::from_fn(|| fixture.state.fs_work.try_reserve().ok()).collect();
            assert!(!fs_hold.is_empty());
            drop(readers);
            fixture
                .state
                .store()
                .set_library_intro_settings(&fixture.library, true, false)
                .unwrap();
            let second = app
                .oneshot(request(
                    "PATCH",
                    &patch_path,
                    Some("management-secret"),
                    json!({ "detect_intros": true, "enable_fingerprint": true }),
                ))
                .await
                .unwrap();
            assert_eq!(second.status(), StatusCode::OK);
            drop(fs_hold);
            wait_for_auto_fingerprint(&fixture, &existing).await;
            assert_eq!(
                fixture
                    .state
                    .store()
                    .fingerprint_queue_counts()
                    .unwrap()
                    .total_pending,
                1
            );
        });
}

#[test]
fn enable_retries_after_reader_contention_with_duplicate_patch_and_stops_on_closed_pool() {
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
            let app = router(fixture.state.clone());
            let patch_path = format!("/api/v1/libraries/{}", fixture.library);
            let response = app
                .clone()
                .oneshot(request(
                    "PATCH",
                    &patch_path,
                    Some("management-secret"),
                    json!({ "detect_intros": true, "enable_fingerprint": true }),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            // Close the Library reader pool before the pass runs: ReadClosed must NOT spin.
            fixture
                .state
                .store()
                .reader_pool(store::Db::Library)
                .close();
            drop(held);

            let max_fs = fixture.state.fs_work.available_permits();
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                loop {
                    if fixture.state.fs_work.available_permits() == max_fs
                        && fixture.state.library_work_idle_for_test()
                    {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("ReadClosed must exit cleanly without spinning or retaining fs_work");
        });
}
