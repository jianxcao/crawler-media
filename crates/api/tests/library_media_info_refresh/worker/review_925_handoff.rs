use super::*;

#[test]
fn review_925_cancelled_playback_after_reset() {
    let mut f = Fixture::new();
    let file = f.file(1);
    let id = file.file_id.to_string();
    let s = f.state.store();
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    clear_scan_obs(&s);
    f.state = f
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            Arc::new(SourceAwareCapture {
                calls: Default::default(),
            }),
            Arc::new(Tracks(AtomicBool::new(false))),
        )
        .unwrap();
    let p = &f.state.probe;
    p.pause_fingerprint();
    let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    assert_eq!(
        p.enqueue_auto_fingerprint_for_file(&row).unwrap(),
        AutoFingerprintAdmission::Queued
    );
    let job = s.latest_probe_job_for_ledger(&id).unwrap().unwrap();
    assert!(
        s.start_probe_unit(&job, &id, store::ProbeDispatchStage::Metadata)
            .unwrap()
    );
    s.cancel_fingerprint_probe_work(
        &store::FingerprintCancelScope {
            file_id: Some(id.clone()),
            include_running: true,
            ..Default::default()
        },
        "admin",
    )
    .unwrap();
    s.reset_running_probe_units().unwrap();
    assert!(
        s.due_auto_fingerprint_batch(i64::MAX, 10)
            .unwrap()
            .is_empty()
    );
    let r = p.request_probe(&row, ProbeRequestOrigin::Playback).unwrap();
    assert!(matches!(r, ProbeRequestResult::Queued { .. }), "{r:?}");
    assert!(
        s.due_auto_fingerprint_batch(i64::MAX, 10)
            .unwrap()
            .is_empty(),
        "cancelled handoff revived"
    );

    // Resuming workers gives playback metadata without spawning a fingerprint child.
    p.resume_background();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert!(p.try_start_workers());
        let new_job = s.latest_probe_job_for_ledger(&id).unwrap().unwrap();
        assert_ne!(new_job, job);
        wait_for_job(&s, &new_job, "succeeded").await;
        assert!(s.get_file_meta(&id).unwrap().is_some());
        assert_eq!(
            s.latest_probe_job_for_ledger(&id).unwrap().unwrap(),
            new_job
        );
        assert_eq!(
            s.get_probe_job(&new_job).unwrap().unwrap().kind,
            "media_probe"
        );
        p.shutdown_workers().await.unwrap();
    });
}

#[test]
fn review_925_uncancelled_playback_preserves_single_auto_intent_and_edge_cases() {
    // 1. Uncancelled control preserves exactly one deferred auto fingerprint intent.
    let f = Fixture::new();
    let file = f.file(1);
    let s = f.state.store();
    s.set_library_intro_settings(&f.library, true, true)
        .unwrap();
    clear_scan_obs(&s);
    let p = &f.state.probe;
    p.pause_fingerprint();
    let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    assert_eq!(
        p.enqueue_auto_fingerprint_for_file(&row).unwrap(),
        AutoFingerprintAdmission::Queued
    );
    let r = p.request_probe(&row, ProbeRequestOrigin::Playback).unwrap();
    assert!(matches!(r, ProbeRequestResult::Queued { .. }), "{r:?}");
    assert_eq!(s.due_auto_fingerprint_batch(i64::MAX, 10).unwrap().len(), 1);

    // 2. Repeated restart + past backoff on a cancelled handoff still does not revive.
    let f2 = Fixture::new();
    let file2 = f2.file(1);
    let id2 = file2.file_id.to_string();
    let s2 = f2.state.store();
    s2.set_library_intro_settings(&f2.library, true, true)
        .unwrap();
    clear_scan_obs(&s2);
    let p2 = &f2.state.probe;
    let clock2 = Arc::new(FakeClock::new(1_000_000));
    p2.set_clock(clock2.clone());
    p2.pause_fingerprint();
    let row2 = s2.file_coverage_by_id(file2.file_id).unwrap().unwrap();
    assert_eq!(
        p2.enqueue_auto_fingerprint_for_file(&row2).unwrap(),
        AutoFingerprintAdmission::Queued
    );
    let job2 = s2.latest_probe_job_for_ledger(&id2).unwrap().unwrap();
    assert!(
        s2.start_probe_unit(&job2, &id2, store::ProbeDispatchStage::Metadata)
            .unwrap()
    );
    s2.cancel_fingerprint_probe_work(
        &store::FingerprintCancelScope {
            file_id: Some(id2.clone()),
            include_running: true,
            ..Default::default()
        },
        "admin",
    )
    .unwrap();
    s2.reset_running_probe_units().unwrap();
    s2.reset_running_probe_units().unwrap();
    clock2.set(2_000_000);
    let r2 = p2
        .request_probe(&row2, ProbeRequestOrigin::Playback)
        .unwrap();
    assert!(matches!(r2, ProbeRequestResult::Queued { .. }), "{r2:?}");
    assert!(
        s2.due_auto_fingerprint_batch(i64::MAX, 10)
            .unwrap()
            .is_empty(),
        "repeated reset + past backoff must not revive cancelled handoff"
    );

    // 3. Stale row (source changed before supersede) must not defer auto fingerprint.
    let f3 = Fixture::new();
    let file3 = f3.file(1);
    let id3 = file3.file_id.to_string();
    let s3 = f3.state.store();
    s3.set_library_intro_settings(&f3.library, true, true)
        .unwrap();
    clear_scan_obs(&s3);
    let p3 = &f3.state.probe;
    p3.pause_fingerprint();
    let old_row = s3.file_coverage_by_id(file3.file_id).unwrap().unwrap();
    assert_eq!(
        p3.enqueue_auto_fingerprint_for_file(&old_row).unwrap(),
        AutoFingerprintAdmission::Queued
    );
    std::fs::write(&file3.path, b"replaced-source-content").unwrap();
    let obs = api::fingerprint_job::observe_source(&file3.path).unwrap();
    let db = rusqlite::Connection::open(f3._tmp.path().join("data/library.db")).unwrap();
    db.execute(
        "UPDATE library_files SET source_version = ?1, file_revision = file_revision + 1 WHERE file_id = ?2",
        rusqlite::params![obs.source_version, id3],
    )
    .unwrap();
    let r3 = p3
        .request_probe(&old_row, ProbeRequestOrigin::Playback)
        .unwrap();
    assert_eq!(r3, ProbeRequestResult::AlreadyRunning);
    assert!(
        s3.due_auto_fingerprint_batch(i64::MAX, 10)
            .unwrap()
            .is_empty()
    );
}
