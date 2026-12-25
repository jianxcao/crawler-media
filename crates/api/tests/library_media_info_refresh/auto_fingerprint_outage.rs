use super::*;

fn clear_scan_obligations(store: &store::Store) {
    for ob in store.scan_probe_obligations(100).unwrap() {
        let _ = store.ack_scan_probe_obligation_if_current(&ob).unwrap();
    }
}

#[test]
fn outage_after_admission_retains_request() {
    let fixture = Fixture::new();
    let store = fixture.state.store();
    store
        .set_library_intro_settings(&fixture.library, true, true)
        .unwrap();
    let file = fixture.file(1);
    fixture.cache(&file, Some(2_400_000));
    let row = store.file_coverage_by_id(file.file_id).unwrap().unwrap();
    clear_scan_obligations(&store);
    store.defer_auto_fingerprint(&row, 0).unwrap();
    let clock = Arc::new(api::probe_manager::clock::FakeClock::new(0));
    fixture.state.probe.set_clock(clock);
    let root = file.path.parent().unwrap();
    let moved = root.with_extension("offline");
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert_eq!(
            api::scan_probe_dispatch::dispatch_once(fixture.state.clone())
                .await
                .unwrap(),
            1
        );
        let job = store
            .active_probe_unit_for_ledger(&file.file_id.to_string())
            .unwrap()
            .unwrap()
            .job_id;
        std::fs::rename(root, &moved).unwrap();
        assert!(fixture.state.probe.try_start_workers());
        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            while store.get_probe_job(&job).unwrap().unwrap().is_active() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        std::fs::rename(moved, root).unwrap();
        fixture.state.probe.shutdown_workers().await.unwrap();
        assert_eq!(
            api::fingerprint_job::current_source_version(&file.path),
            file.version.source_version
        );
        assert_eq!(
            store
                .auto_fingerprint_obligations(i64::MAX, None, 10)
                .unwrap()
                .len(),
            1,
            "lost work after transient outage"
        );
    });
}

#[test]
fn outage_dispatch_budget() {
    let fixture = Fixture::new();
    let store = fixture.state.store();
    store
        .set_library_intro_settings(&fixture.library, true, true)
        .unwrap();
    fixture.state.probe.pause_background();
    fixture
        .state
        .probe
        .set_clock(Arc::new(api::probe_manager::clock::FakeClock::new(0)));
    let mut path = std::path::PathBuf::new();
    for episode in 1..=101 {
        let file = fixture.file(episode);
        path = file.path;
        let row = store.file_coverage_by_id(file.file_id).unwrap().unwrap();
        store.defer_auto_fingerprint(&row, 0).unwrap();
    }
    assert_eq!(
        store
            .auto_fingerprint_obligations(0, None, 200)
            .unwrap()
            .len(),
        101
    );
    let root = path.parent().unwrap();
    let moved = root.with_extension("offline");
    std::fs::rename(root, &moved).unwrap();
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(api::scan_probe_dispatch::dispatch_once(
            fixture.state.clone(),
        ))
        .unwrap();
    std::fs::rename(moved, root).unwrap();
    assert_eq!(
        store
            .auto_fingerprint_obligations(0, None, 101)
            .unwrap()
            .len(),
        1,
        "only 100 rows should be deferred in one tick"
    );
    assert_eq!(
        store
            .auto_fingerprint_obligations(5_000, None, 101)
            .unwrap()
            .len(),
        101
    );
}

#[test]
fn outage_after_admission_backoff_and_restart() {
    let fixture = Fixture::new();
    let store = fixture.state.store();
    let data_dir = fixture._tmp.path().join("data");
    store
        .set_library_intro_settings(&fixture.library, true, true)
        .unwrap();
    let file = fixture.file(1);
    fixture.cache(&file, Some(2_400_000));
    let row = store.file_coverage_by_id(file.file_id).unwrap().unwrap();
    clear_scan_obligations(&store);
    store.defer_auto_fingerprint(&row, 0).unwrap();
    let clock = Arc::new(api::probe_manager::clock::FakeClock::new(0));
    fixture.state.probe.set_clock(clock.clone());
    let root = file.path.parent().unwrap();
    let moved = root.with_extension("offline");
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert_eq!(
            api::scan_probe_dispatch::dispatch_once(fixture.state.clone())
                .await
                .unwrap(),
            1
        );
        let job = store
            .active_probe_unit_for_ledger(&file.file_id.to_string())
            .unwrap()
            .unwrap()
            .job_id;
        std::fs::rename(root, &moved).unwrap();
        assert!(fixture.state.probe.try_start_workers());
        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            while store.get_probe_job(&job).unwrap().unwrap().is_active() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        std::fs::rename(moved, root).unwrap();
        fixture.state.probe.shutdown_workers().await.unwrap();
    });
    // 4_999ms not due; 5_000ms due once; survives store reopen.
    assert!(
        store
            .auto_fingerprint_obligations(4_999, None, 10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .auto_fingerprint_obligations(5_000, None, 10)
            .unwrap()
            .len(),
        1
    );
    let reopened = store::Store::open(&data_dir).unwrap();
    assert_eq!(
        reopened
            .auto_fingerprint_obligations(5_000, None, 10)
            .unwrap()
            .len(),
        1
    );
    clock.set(5_000);
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert_eq!(
            api::scan_probe_dispatch::dispatch_once(fixture.state.clone())
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            api::scan_probe_dispatch::dispatch_once(fixture.state.clone())
                .await
                .unwrap(),
            0
        );
    });
}

#[test]
fn outage_does_not_rearm_cancelled_replaced_missing_disabled_or_manual() {
    let cases = ["cancelled", "replaced", "missing", "disabled", "manual"];
    for case in cases {
        let fixture = Fixture::new();
        let store = fixture.state.store();
        store
            .set_library_intro_settings(&fixture.library, true, true)
            .unwrap();
        let file = fixture.file(1);
        fixture.cache(&file, Some(2_400_000));
        let row = store.file_coverage_by_id(file.file_id).unwrap().unwrap();
        clear_scan_obligations(&store);
        let ledger = file.file_id.to_string();
        let kind = if case == "manual" {
            "marker_refresh"
        } else {
            "fingerprint_probe"
        };
        let overwrite = case == "manual";
        assert!(
            store
                .library_write(|db| {
                    db.create_probe_job_at_stage(
                        "job-1",
                        kind,
                        &fixture.media.to_string(),
                        Some(1),
                        &format!("scope:{ledger}"),
                        &[store::ProbeJobUnitSpec {
                            ledger_id: &ledger,
                            kind: "tv",
                            force_fingerprint: true,
                            reuse_fingerprint_cache: true,
                            overwrite_markers: overwrite,
                            reuse_media_info_cache: true,
                        }],
                        store::ProbeDispatchStage::Fingerprint,
                    )
                })
                .unwrap()
        );
        assert!(
            store
                .start_probe_unit("job-1", &ledger, store::ProbeDispatchStage::Fingerprint)
                .unwrap()
        );
        match case {
            "cancelled" => {
                store.cancel_probe_job("job-1", "user_cancel").unwrap();
            }
            "replaced" => {
                let conn = rusqlite::Connection::open(fixture._tmp.path().join("data/library.db"))
                    .unwrap();
                conn.execute(
                    "UPDATE library_files SET source_version = 'replaced-v2', file_revision = file_revision + 1 WHERE file_id = ?1",
                    [&ledger],
                )
                .unwrap();
            }
            "missing" => {
                let conn = rusqlite::Connection::open(fixture._tmp.path().join("data/library.db"))
                    .unwrap();
                conn.execute(
                    "UPDATE library_files SET missing_at = 100, presence_state = 'missing' WHERE file_id = ?1",
                    [&ledger],
                )
                .unwrap();
            }
            "disabled" => {
                store
                    .set_library_intro_settings(&fixture.library, false, false)
                    .unwrap();
            }
            "manual" => {}
            _ => unreachable!(),
        }
        let (_, rearmed) = store
            .library_write(|db| {
                db.cancel_unit_and_rearm_auto_in_tx("job-1", &row, "source_unavailable", 5_000, 0)
            })
            .unwrap();
        assert!(!rearmed, "case {case} must not re-arm automatic request");
        assert!(
            store
                .auto_fingerprint_obligations(i64::MAX, None, 10)
                .unwrap()
                .is_empty(),
            "case {case} left an automatic obligation"
        );
    }
}

#[test]
fn outage_dispatch_budget_scan_enabled_starvation_and_paused() {
    // 1. Scan enabled: 51 offline auto files -> 50 deferred, 51st still due at 0.
    let fixture = Fixture::new();
    let store = fixture.state.store();
    store
        .set_library_intro_settings(&fixture.library, true, true)
        .unwrap();
    let clock = Arc::new(api::probe_manager::clock::FakeClock::new(0));
    fixture.state.probe.set_clock(clock.clone());
    let mut offline_dir = std::path::PathBuf::new();
    for episode in 1..=51 {
        let file = fixture.file(episode);
        offline_dir = file.path.parent().unwrap().to_path_buf();
        let row = store.file_coverage_by_id(file.file_id).unwrap().unwrap();
        store.defer_auto_fingerprint(&row, 0).unwrap();
    }
    clear_scan_obligations(&store);
    let moved = offline_dir.with_extension("offline");
    std::fs::rename(&offline_dir, &moved).unwrap();
    let acked = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(api::scan_probe_dispatch::dispatch_once(
            fixture.state.clone(),
        ))
        .unwrap();
    std::fs::rename(&moved, &offline_dir).unwrap();
    assert_eq!(acked, 0);
    assert_eq!(
        store
            .auto_fingerprint_obligations(0, None, 51)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .auto_fingerprint_obligations(5_000, None, 51)
            .unwrap()
            .len(),
        51
    );

    // 2. Paused fingerprint dispatch: 0 auto attempts.
    fixture.state.probe.pause_fingerprint();
    let before = store
        .auto_fingerprint_obligations(0, None, 51)
        .unwrap()
        .len();
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(api::scan_probe_dispatch::dispatch_once(
            fixture.state.clone(),
        ))
        .unwrap();
    assert_eq!(
        store
            .auto_fingerprint_obligations(0, None, 51)
            .unwrap()
            .len(),
        before
    );
    // 3. 100 deferred + 101st readable: next tick admits the 101st and returns 1.
    let fixture = Fixture::new();
    let store = fixture.state.store();
    store
        .set_library_intro_settings(&fixture.library, true, true)
        .unwrap();
    fixture.state.probe.pause_background();
    let clock = Arc::new(api::probe_manager::clock::FakeClock::new(0));
    fixture.state.probe.set_clock(clock);
    for episode in 1..=100 {
        let file = fixture.file(episode);
        let row = store.file_coverage_by_id(file.file_id).unwrap().unwrap();
        store.defer_auto_fingerprint(&row, 5_000).unwrap();
    }
    let readable = fixture.file(101);
    fixture.cache(&readable, Some(2_400_000));
    let row = store
        .file_coverage_by_id(readable.file_id)
        .unwrap()
        .unwrap();
    store.defer_auto_fingerprint(&row, 0).unwrap();
    let acked = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(api::scan_probe_dispatch::dispatch_once(
            fixture.state.clone(),
        ))
        .unwrap();
    assert_eq!(acked, 1);
    assert!(
        store
            .active_probe_unit_for_ledger(&readable.file_id.to_string())
            .unwrap()
            .is_some()
    );
}

#[test]
fn outage_rearm_rotates_token_against_late_ack() {
    let f = Fixture::new();
    let s = f.state.store();
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    let file = f.file(1);
    f.cache(&file, Some(2_400_000));
    let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    clear_scan_obligations(&s);
    s.defer_auto_fingerprint(&row, 0).unwrap();
    let old = s
        .auto_fingerprint_obligations(0, None, 1)
        .unwrap()
        .pop()
        .unwrap();
    f.state
        .probe
        .enqueue_auto_fingerprint_for_file(&row)
        .unwrap();
    let job = s
        .active_probe_unit_for_ledger(&file.file_id.to_string())
        .unwrap()
        .unwrap()
        .job_id;
    let (_, rearmed) = s
        .library_write(|db| {
            db.cancel_unit_and_rearm_auto_in_tx(&job, &row, "source_unavailable", 5_000, 0)
        })
        .unwrap();
    assert!(rearmed);
    let early = s
        .auto_fingerprint_obligations(4_999, None, 10)
        .unwrap()
        .len();
    let ack = s.settle_auto_fingerprint_obligation(&old, None).unwrap();
    let due = s
        .auto_fingerprint_obligations(5_000, None, 10)
        .unwrap()
        .len();
    assert_eq!((early, ack, due), (0, false, 1));
}

#[test]
fn late_worker_cannot_replace_new_source_retry() {
    let f = Fixture::new();
    let s = f.state.store();
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    let file = f.file(1);
    f.cache(&file, Some(2_400_000));
    let old_row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    clear_scan_obligations(&s);
    s.defer_auto_fingerprint(&old_row, 0).unwrap();
    let old_ob = s
        .auto_fingerprint_obligations(0, None, 1)
        .unwrap()
        .pop()
        .unwrap();
    f.state
        .probe
        .enqueue_auto_fingerprint_for_file(&old_row)
        .unwrap();
    let ledger = file.file_id.to_string();
    let old_job = s
        .active_probe_unit_for_ledger(&ledger)
        .unwrap()
        .unwrap()
        .job_id;
    // Simulate file replaced with a new source version and a new obligation registered.
    let conn = rusqlite::Connection::open(f._tmp.path().join("data/library.db")).unwrap();
    conn.execute(
        "UPDATE library_files SET source_version = 'replaced-v2', file_revision = file_revision + 1 WHERE file_id = ?1",
        [&ledger],
    )
    .unwrap();
    let new_row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    s.defer_auto_fingerprint(&new_row, 9_000).unwrap();
    let new_ob = s
        .auto_fingerprint_obligations(9_000, None, 1)
        .unwrap()
        .pop()
        .unwrap();
    assert_ne!(new_ob, old_ob);
    // Late old worker returns and tries to rearm the old source version.
    let (_, rearmed) = s
        .library_write(|db| {
            db.cancel_unit_and_rearm_auto_in_tx(&old_job, &old_row, "source_unavailable", 5_000, 0)
        })
        .unwrap();
    assert!(!rearmed);
    assert!(
        s.auto_fingerprint_obligations(8_999, None, 10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        s.auto_fingerprint_obligations(9_000, None, 10).unwrap(),
        vec![new_ob]
    );
}

#[test]
fn ack_before_outage_rearm_keeps_single_retry() {
    let f = Fixture::new();
    let s = f.state.store();
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    let file = f.file(1);
    f.cache(&file, Some(2_400_000));
    let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    clear_scan_obligations(&s);
    s.defer_auto_fingerprint(&row, 0).unwrap();
    let old = s
        .auto_fingerprint_obligations(0, None, 1)
        .unwrap()
        .pop()
        .unwrap();
    f.state
        .probe
        .enqueue_auto_fingerprint_for_file(&row)
        .unwrap();
    let job = s
        .active_probe_unit_for_ledger(&file.file_id.to_string())
        .unwrap()
        .unwrap()
        .job_id;
    assert!(s.settle_auto_fingerprint_obligation(&old, None).unwrap());
    let (_, rearmed) = s
        .library_write(|db| {
            db.cancel_unit_and_rearm_auto_in_tx(&job, &row, "source_unavailable", 5_000, 0)
        })
        .unwrap();
    assert!(rearmed);
    assert!(
        s.auto_fingerprint_obligations(4_999, None, 10)
            .unwrap()
            .is_empty()
    );
    let due = s.auto_fingerprint_obligations(5_000, None, 10).unwrap();
    assert_eq!(due.len(), 1);
    assert_ne!(due[0], old);
}

#[test]
fn outage_honors_cancelled_handoff() {
    let f = Fixture::new();
    let s = f.state.store();
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    let file = f.file(1);
    let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    clear_scan_obligations(&s);
    f.state
        .probe
        .enqueue_auto_fingerprint_for_file(&row)
        .unwrap();
    let ledger = file.file_id.to_string();
    let job = s
        .active_probe_unit_for_ledger(&ledger)
        .unwrap()
        .unwrap()
        .job_id;
    assert!(
        s.start_probe_unit(&job, &ledger, store::ProbeDispatchStage::Metadata)
            .unwrap()
    );
    let summary = s
        .cancel_fingerprint_probe_work(
            &store::FingerprintCancelScope {
                file_id: Some(ledger.clone()),
                ..Default::default()
            },
            "admin",
        )
        .unwrap();
    assert_eq!(summary.cancelled_units, 1);
    let (_, rearmed) = s
        .library_write(|db| {
            db.cancel_unit_and_rearm_auto_in_tx(&job, &row, "source_unavailable", 5_000, 0)
        })
        .unwrap();
    assert_eq!(
        (
            rearmed,
            s.auto_fingerprint_obligations(5_000, None, 10)
                .unwrap()
                .len()
        ),
        (false, 0)
    );
}

#[test]
fn cancelled_handoff_survives_restart() {
    let f = Fixture::new();
    let s = f.state.store();
    let data_dir = f._tmp.path().join("data");
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    let file = f.file(1);
    let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    clear_scan_obligations(&s);
    f.state
        .probe
        .enqueue_auto_fingerprint_for_file(&row)
        .unwrap();
    let ledger = file.file_id.to_string();
    let job = s
        .active_probe_unit_for_ledger(&ledger)
        .unwrap()
        .unwrap()
        .job_id;
    assert!(
        s.start_probe_unit(&job, &ledger, store::ProbeDispatchStage::Metadata)
            .unwrap()
    );
    assert_eq!(
        s.cancel_fingerprint_probe_work(
            &store::FingerprintCancelScope {
                file_id: Some(ledger),
                ..Default::default()
            },
            "admin",
        )
        .unwrap()
        .cancelled_units,
        1
    );
    let (_, rearmed) = s
        .library_write(|db| {
            db.cancel_unit_and_rearm_auto_in_tx(&job, &row, "source_unavailable", 5_000, 0)
        })
        .unwrap();
    assert!(!rearmed);
    let reopened = store::Store::open(&data_dir).unwrap();
    assert!(
        reopened
            .auto_fingerprint_obligations(i64::MAX, None, 10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        reopened.get_probe_job(&job).unwrap().unwrap().status,
        "running"
    );
    // Retrying outage recovery after reopen still honors the cancelled handoff.
    let (_, rearmed_after) = reopened
        .library_write(|db| {
            db.cancel_unit_and_rearm_auto_in_tx(&job, &row, "source_unavailable", 10_000, 5_000)
        })
        .unwrap();
    assert!(!rearmed_after);
    assert!(
        reopened
            .auto_fingerprint_obligations(i64::MAX, None, 10)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn uncancelled_neighbor_still_rearms() {
    let f = Fixture::new();
    let s = f.state.store();
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    let ep1 = f.file(1);
    let ep2 = f.file(2);
    let row1 = s.file_coverage_by_id(ep1.file_id).unwrap().unwrap();
    let row2 = s.file_coverage_by_id(ep2.file_id).unwrap().unwrap();
    clear_scan_obligations(&s);
    f.state
        .probe
        .enqueue_auto_fingerprint_for_file(&row1)
        .unwrap();
    f.state
        .probe
        .enqueue_auto_fingerprint_for_file(&row2)
        .unwrap();
    let ledger1 = ep1.file_id.to_string();
    let ledger2 = ep2.file_id.to_string();
    let job1 = s
        .active_probe_unit_for_ledger(&ledger1)
        .unwrap()
        .unwrap()
        .job_id;
    let job2 = s
        .active_probe_unit_for_ledger(&ledger2)
        .unwrap()
        .unwrap()
        .job_id;
    assert!(
        s.start_probe_unit(&job1, &ledger1, store::ProbeDispatchStage::Metadata)
            .unwrap()
    );
    assert!(
        s.start_probe_unit(&job2, &ledger2, store::ProbeDispatchStage::Metadata)
            .unwrap()
    );
    assert_eq!(
        s.cancel_fingerprint_probe_work(
            &store::FingerprintCancelScope {
                file_id: Some(ledger1),
                ..Default::default()
            },
            "admin",
        )
        .unwrap()
        .cancelled_units,
        1
    );
    let (_, rearmed1) = s
        .library_write(|db| {
            db.cancel_unit_and_rearm_auto_in_tx(&job1, &row1, "source_unavailable", 5_000, 0)
        })
        .unwrap();
    let (_, rearmed2) = s
        .library_write(|db| {
            db.cancel_unit_and_rearm_auto_in_tx(&job2, &row2, "source_unavailable", 5_000, 0)
        })
        .unwrap();
    assert!(!rearmed1);
    assert!(rearmed2);
    let due = s.auto_fingerprint_obligations(5_000, None, 10).unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].ledger_id, ep2.file_id);
}
