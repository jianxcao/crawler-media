use domain::{Confidence, LedgerId, Media, MediaId, MediaKind, QualitySource};
use store::test_support::FixtureFile;
use store::{
    ProbeJobUnitSpec, ProbeStage, ProbeStageCompletion, ProbeStageKey, ProbeStageStatus, Store,
    retry_delay_ms,
};

fn create_test_media_and_ledger(store: &Store, path_suffix: &str) -> (Media, FixtureFile) {
    let media = Media {
        id: MediaId::new(),
        kind: MediaKind::Tv,
        title: "Test Show".into(),
        year: Some(2026),
        original_title: None,
        aliases: Vec::new(),
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    };
    store.insert_media(&media).unwrap();
    let row = FixtureFile {
        file_id: Some(LedgerId::new()),
        media_id: media.id,
        path: format!("/path/to/{}", path_suffix),
        season: Some(1),
        episode: Some(1),
        resolution: None,
        codec: None,
        hdr: None,
        quality_source: QualitySource::Release,
        confidence: Confidence::High,
        filter_score: None,
        ..Default::default()
    };
    if !store
        .list_library_roots()
        .unwrap()
        .iter()
        .any(|root| root.path == std::path::Path::new("/path/to"))
    {
        let library = store
            .create_library(
                domain::MediaKind::Tv,
                "probe-stage",
                &["/path/to"],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        store
            .set_library_intro_settings(&library.id, true, true)
            .unwrap();
    }
    store::test_support::publish_fixture_file(store, &row).unwrap();
    (media, row)
}

#[test]
fn retry_schedule_has_four_delays_then_stops() {
    assert_eq!(retry_delay_ms(1), Some(60_000));
    assert_eq!(retry_delay_ms(2), Some(300_000));
    assert_eq!(retry_delay_ms(3), Some(900_000));
    assert_eq!(retry_delay_ms(4), Some(3_600_000));
    assert_eq!(retry_delay_ms(5), None);
}

#[test]
fn admitted_capture_owns_receipt_without_relaxing_timed_retry_admission() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (media, row) = create_test_media_and_ledger(&store, "admitted.strm");
    let ledger = row.file_id.unwrap().to_string();
    let key = ProbeStageKey {
        ledger_id: ledger.clone(),
        context_key: "capture".into(),
        stage: ProbeStage::Outro,
    };
    assert!(store.claim_probe_stage(&key, "previous", 0).unwrap());
    assert!(
        store
            .finish_probe_stage(
                &key,
                "previous",
                &ProbeStageCompletion::Failed {
                    error_kind: "network".into(),
                    error: "tail unavailable".into()
                },
                0
            )
            .unwrap()
    );
    let claim = |job: &str| {
        store
            .library_write(|db| db.claim_admitted_capture_stage(&key, job, 1))
            .unwrap()
            .is_claimed()
    };
    assert!(!claim("not-admitted"));
    assert!(
        store
            .create_probe_job(
                "explicit",
                "marker_refresh",
                &media.id.to_string(),
                Some(1),
                "admitted",
                &[ProbeJobUnitSpec {
                    ledger_id: &ledger,
                    kind: "tv",
                    force_fingerprint: true,
                    reuse_fingerprint_cache: true,
                    overwrite_markers: false,
                    reuse_media_info_cache: true,
                }]
            )
            .unwrap()
    );
    store
        .library_write(|db| db.mark_explicit_fingerprint_retry("explicit"))
        .unwrap();
    assert!(
        store
            .start_probe_unit("explicit", &ledger, store::ProbeDispatchStage::Metadata)
            .unwrap()
    );
    assert!(
        !claim("explicit"),
        "metadata admission cannot own a capture receipt"
    );
    assert!(
        store
            .advance_probe_unit_to_fingerprint("explicit", &ledger)
            .unwrap()
    );
    assert!(!claim("explicit"), "queued capture has no stage ownership");
    assert!(
        store
            .start_probe_unit("explicit", &ledger, store::ProbeDispatchStage::Fingerprint)
            .unwrap()
    );
    assert!(!store.claim_probe_stage(&key, "background", 1).unwrap());
    assert!(claim("explicit"));
    assert!(
        claim("explicit"),
        "same admitted attempt can recover its own receipt"
    );
    assert!(!claim("another-job"));
    assert!(
        store
            .finish_probe_stage(&key, "explicit", &ProbeStageCompletion::Succeeded, 2)
            .unwrap()
    );
    let stage = store.get_probe_stage(&key).unwrap().unwrap();
    assert_eq!(stage.status, ProbeStageStatus::Succeeded);
    assert_eq!(stage.failure_count, 0);
    assert_eq!(stage.next_retry_at_ms, None);
}

#[test]
fn superseding_recovered_capture_releases_its_stage() {
    check_capture_retirement(|store, ledger| {
        let retired = store
            .library_write(|db| {
                db.cancel_dormant_queued_units_for_ledgers_scoped(
                    &[ledger.to_owned()],
                    &Default::default(),
                    false,
                    "superseded",
                )
            })
            .unwrap();
        assert_eq!(retired, vec![("old".into(), ledger.to_owned())]);
    });
}

#[test]
fn bulk_cancel_releases_recovered_capture_stage() {
    check_capture_retirement(|store, _| {
        assert_eq!(
            store
                .cancel_fingerprint_probe_work(&Default::default(), "cancelled")
                .unwrap()
                .cancelled_units,
            1
        );
    });
}

#[test]
fn cancelling_unit_releases_recovered_capture_stage() {
    check_capture_retirement(|store, ledger| {
        store
            .cancel_probe_unit("old", ledger, "file_missing")
            .unwrap();
    });
}

#[test]
fn cancelling_job_releases_recovered_capture_stage() {
    check_capture_retirement(|store, _| {
        store.cancel_probe_job("old", "cancelled").unwrap();
    });
}

#[test]
fn missing_then_restored_source_releases_recovered_capture_stage() {
    check_capture_retirement(|store, ledger| {
        let id = ledger.parse().unwrap();
        let observe = |presence, missing_at, now| {
            let file = store.file_coverage_by_id(id).unwrap().unwrap();
            store
                .apply_ledger_presence(
                    &[store::LedgerPresenceObservation {
                        path_key: file.path_key.clone(),
                        file,
                        presence,
                        missing_at,
                        observed_source: None,
                    }],
                    store::LedgerPresenceMode::Verify,
                    now,
                )
                .unwrap()
        };
        assert_eq!(
            observe(domain::FilePresence::Missing, None, 1200).missing,
            1
        );
        assert_eq!(
            observe(domain::FilePresence::Present, Some(1200), 1300).restored,
            1
        );
    });
}

#[test]
fn disabling_optional_detection_releases_recovered_capture_stage() {
    for settings in [(false, true), (true, false)] {
        check_capture_retirement(|store, ledger| {
            let file = store
                .file_coverage_by_id(ledger.parse().unwrap())
                .unwrap()
                .unwrap();
            let library = file.file.library_id.to_string();
            store
                .set_library_intro_settings(&library, settings.0, settings.1)
                .unwrap();
            store
                .set_library_intro_settings(&library, true, true)
                .unwrap();
        });
    }
}

fn check_capture_retirement(cancel: impl FnOnce(&Store, &str)) {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (media, row) = create_test_media_and_ledger(&store, "restart.strm");
    let ledger = row.file_id.unwrap().to_string();
    let key = ProbeStageKey {
        ledger_id: ledger.clone(),
        context_key: "capture".into(),
        stage: ProbeStage::Intro,
    };
    let start = |job: &str| {
        assert!(
            store
                .create_probe_job(
                    job,
                    "fingerprint_probe",
                    &media.id.to_string(),
                    Some(1),
                    "scope",
                    &[ProbeJobUnitSpec {
                        ledger_id: &ledger,
                        kind: "tv",
                        force_fingerprint: true,
                        reuse_fingerprint_cache: true,
                        overwrite_markers: false,
                        reuse_media_info_cache: true,
                    }],
                )
                .unwrap()
        );
        assert!(
            store
                .start_probe_unit(job, &ledger, store::ProbeDispatchStage::Fingerprint)
                .unwrap()
        );
        assert!(
            store
                .library_write(|db| db.claim_admitted_capture_stage(&key, job, 1000))
                .unwrap()
                .is_claimed()
        );
    };
    start("old");
    store.reset_running_probe_units().unwrap();
    cancel(&store, &ledger);
    let stage = store.get_probe_stage(&key).unwrap().unwrap();
    assert_eq!(stage.status, ProbeStageStatus::Cancelled);
    assert!(stage.active_job_id.is_none());
    start("new");
    assert!(
        !store
            .finish_probe_stage(&key, "old", &ProbeStageCompletion::Succeeded, 2000)
            .unwrap()
    );
    assert!(
        store
            .finish_probe_stage(&key, "new", &ProbeStageCompletion::Succeeded, 2000)
            .unwrap()
    );
}

#[test]
fn partial_job_is_terminal_after_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (_media, row) = create_test_media_and_ledger(&store, "ep1.strm");
    let ledger_id = row.file_id.expect("fixture file id").to_string();

    let job_id = "test-job-partial";
    let spec = ProbeJobUnitSpec {
        ledger_id: &ledger_id,
        kind: "tv",
        force_fingerprint: false,
        reuse_fingerprint_cache: true,
        overwrite_markers: false,
        reuse_media_info_cache: true,
    };
    assert!(
        store
            .create_probe_job(
                job_id,
                "fingerprint_probe",
                &row.media_id.to_string(),
                Some(1),
                "test_scope",
                &[spec]
            )
            .unwrap()
    );
    assert!(
        store
            .start_probe_unit(job_id, &ledger_id, store::ProbeDispatchStage::Fingerprint)
            .unwrap()
    );

    // Finish unit with partial outcome: succeeded=false, but custom status "partial"
    let (job_result, changed, all_done) = store
        .finish_probe_unit_with_status(
            job_id,
            &ledger_id,
            "partial",
            Some("http_403"),
            Some("Forbidden"),
        )
        .unwrap();
    assert!(changed);
    assert!(all_done);
    assert_eq!(job_result.status, "partial");
    let job = store.get_probe_job(job_id).unwrap().unwrap();
    assert_eq!(job.status, "partial");
    assert!(!job.is_active());

    drop(store);

    let reopened = Store::open(tmp.path()).unwrap();
    let job_after = reopened.get_probe_job(job_id).unwrap().unwrap();
    assert_eq!(job_after.status, "partial");
    assert!(!job_after.is_active());
}

#[test]
fn stale_job_cannot_finish_new_context() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (_media, row) = create_test_media_and_ledger(&store, "ep1.strm");
    let ledger_id = row.file_id.expect("fixture file id").to_string();

    let key_old = ProbeStageKey {
        ledger_id: ledger_id.clone(),
        context_key: "ctx_v1".to_string(),
        stage: ProbeStage::Outro,
    };

    let key_new = ProbeStageKey {
        ledger_id: ledger_id.clone(),
        context_key: "ctx_v2".to_string(),
        stage: ProbeStage::Outro,
    };

    assert!(
        store
            .claim_probe_stage(&key_old, "job_1", 1_000_000)
            .unwrap()
    );

    // Switch context to v2
    assert!(
        store
            .claim_probe_stage(&key_new, "job_2", 1_000_100)
            .unwrap()
    );

    // Old job attempts to finish stage for key_old: succeeds for key_old, but cannot finish key_new
    let finished_old = store
        .finish_probe_stage(
            &key_old,
            "job_1",
            &ProbeStageCompletion::Succeeded,
            1_000_200,
        )
        .unwrap();
    assert!(finished_old);

    // Old job attempts to finish key_new with job_1: rejected because active_job_id is job_2
    let finished_stale = store
        .finish_probe_stage(
            &key_new,
            "job_1",
            &ProbeStageCompletion::Succeeded,
            1_000_300,
        )
        .unwrap();
    assert!(!finished_stale);

    let state_new = store.get_probe_stage(&key_new).unwrap().unwrap();
    assert_eq!(state_new.status, ProbeStageStatus::Running);
    assert_eq!(state_new.active_job_id, Some("job_2".to_string()));
}

#[test]
fn two_connections_claim_due_stage_once() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (_media, row) = create_test_media_and_ledger(&store, "ep1.strm");
    let ledger_id = row.file_id.expect("fixture file id").to_string();

    let key = ProbeStageKey {
        ledger_id,
        context_key: "ctx_v1".to_string(),
        stage: ProbeStage::Outro,
    };

    // First, fail the stage once so it has a retry schedule
    assert!(
        store
            .claim_probe_stage(&key, "job_initial", 1_000_000)
            .unwrap()
    );
    store
        .finish_probe_stage(
            &key,
            "job_initial",
            &ProbeStageCompletion::Failed {
                error_kind: "http_403".to_string(),
                error: "Forbidden".to_string(),
            },
            1_000_050,
        )
        .unwrap();

    let stage = store.get_probe_stage(&key).unwrap().unwrap();
    assert_eq!(stage.status, ProbeStageStatus::Failed);
    assert_eq!(stage.failure_count, 1);
    assert_eq!(stage.next_retry_at_ms, Some(1_000_050 + 60_000));

    // At time 1_000_050 + 60_000, stage is due
    let due_time = 1_000_050 + 60_000;
    let due_list = store.claim_due_probe_stages(due_time, 60_000, 10).unwrap();
    assert_eq!(due_list.len(), 1);

    // Claim with two simulated concurrent workers
    let claimed_1 = store
        .claim_probe_stage(&key, "job_worker_1", due_time)
        .unwrap();
    let claimed_2 = store
        .claim_probe_stage(&key, "job_worker_2", due_time)
        .unwrap();

    assert!(claimed_1);
    assert!(!claimed_2);

    let current = store.get_probe_stage(&key).unwrap().unwrap();
    assert_eq!(current.status, ProbeStageStatus::Running);
    assert_eq!(current.active_job_id, Some("job_worker_1".to_string()));
}

#[test]
fn deleting_ledger_removes_only_its_stage_state() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (_m1, r1) = create_test_media_and_ledger(&store, "ep1.strm");
    let (_m2, r2) = create_test_media_and_ledger(&store, "ep2.strm");

    let k1 = ProbeStageKey {
        ledger_id: r1.file_id.expect("fixture file id").to_string(),
        context_key: "ctx1".into(),
        stage: ProbeStage::Intro,
    };
    let k2 = ProbeStageKey {
        ledger_id: r2.file_id.expect("fixture file id").to_string(),
        context_key: "ctx2".into(),
        stage: ProbeStage::Intro,
    };

    store.claim_probe_stage(&k1, "job1", 100).unwrap();
    store.claim_probe_stage(&k2, "job2", 100).unwrap();

    assert!(store.get_probe_stage(&k1).unwrap().is_some());
    assert!(store.get_probe_stage(&k2).unwrap().is_some());

    // Delete r1 ledger
    store.delete_ledger_path(&r1.path).unwrap();

    assert!(store.get_probe_stage(&k1).unwrap().is_none());
    assert!(store.get_probe_stage(&k2).unwrap().is_some());
}

#[test]
fn current_database_reopens_without_losing_probe_jobs() {
    let tmp = tempfile::tempdir().unwrap();
    // Initialize the current layout and persist a queued Probe Job.
    let store = Store::open(tmp.path()).unwrap();
    let (_m, r) = create_test_media_and_ledger(&store, "ep1.strm");
    let ledger_id = r.file_id.expect("fixture file id").to_string();

    let job_id = "job-before-reopen";
    let spec = ProbeJobUnitSpec {
        ledger_id: &ledger_id,
        kind: "tv",
        force_fingerprint: false,
        reuse_fingerprint_cache: true,
        overwrite_markers: false,
        reuse_media_info_cache: true,
    };
    assert!(
        store
            .create_probe_job(
                job_id,
                "media_probe",
                &r.media_id.to_string(),
                Some(1),
                "scope_current",
                &[spec]
            )
            .unwrap()
    );
    drop(store);

    // Reopening the current layout preserves the Job; no layout migration occurs.
    let reopened = Store::open(tmp.path()).unwrap();
    let job = reopened.get_probe_job(job_id).unwrap().unwrap();
    assert_eq!(job.id, job_id);
    assert_eq!(job.status, "queued");
}

#[test]
fn round35_pause_filter_does_not_lease_or_limit_out_earlier_metadata() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (_first, a) = create_test_media_and_ledger(&store, "round35-metadata.strm");
    let (_second, b) = create_test_media_and_ledger(&store, "round35-outro.strm");
    let metadata = ProbeStageKey {
        ledger_id: a.file_id.unwrap().to_string(),
        context_key: "metadata-fixture".into(),
        stage: ProbeStage::Metadata,
    };
    let outro = ProbeStageKey {
        ledger_id: b.file_id.unwrap().to_string(),
        context_key: "outro-fixture".into(),
        stage: ProbeStage::Outro,
    };
    for (key, now) in [(&metadata, 1_000_000), (&outro, 1_000_001)] {
        assert!(store.claim_probe_stage(key, "first", now).unwrap());
        assert!(
            store
                .finish_probe_stage(
                    key,
                    "first",
                    &ProbeStageCompletion::Failed {
                        error_kind: "fixture".into(),
                        error: "synthetic failure".into(),
                    },
                    now
                )
                .unwrap()
        );
    }
    let now = 1_060_001;
    assert!(
        store
            .claim_due_probe_stages_for_queues(now, 600_000, 1, false, false, None)
            .unwrap()
            .is_empty()
    );
    let claimed = store
        .claim_due_probe_stages_for_queues(now, 600_000, 1, false, true, None)
        .unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].key, outro);
    let claimed = store
        .claim_due_probe_stages_for_queues(now, 600_000, 1, true, false, None)
        .unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].key, metadata);
}

#[test]
fn round35_only_an_explicit_running_metadata_job_can_fail_before_its_deadline() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (media, fixture) = create_test_media_and_ledger(&store, "round35-early-failure.strm");
    let id = fixture.file_id.unwrap();
    let row = store.file_coverage_by_id(id).unwrap().unwrap();
    let key = ProbeStageKey {
        ledger_id: id.to_string(),
        context_key: row.file.version.source_version,
        stage: ProbeStage::Metadata,
    };
    let failed = ProbeStageCompletion::Failed {
        error_kind: "fixture".into(),
        error: "synthetic failure".into(),
    };
    assert!(store.claim_probe_stage(&key, "first", 1_000_000).unwrap());
    assert!(
        store
            .finish_probe_stage(&key, "first", &failed, 1_000_000)
            .unwrap()
    );
    store
        .library_write(|db| {
            assert!(db.create_probe_job(
                "current",
                "media_probe",
                &media.id.to_string(),
                Some(1),
                "round35-explicit-fixture",
                &[ProbeJobUnitSpec {
                    ledger_id: &key.ledger_id,
                    kind: "tv",
                    force_fingerprint: false,
                    reuse_fingerprint_cache: true,
                    overwrite_markers: false,
                    reuse_media_info_cache: true,
                }],
            )?);
            assert!(db.start_probe_unit(
                "current",
                &key.ledger_id,
                store::ProbeDispatchStage::Metadata
            )?);
            assert!(!db.claim_metadata_failure(&key, "current", 1_000_001)?);
            assert_eq!(db.get_probe_stage(&key)?.unwrap().failure_count, 1);
            db.mark_explicit_metadata_retry("current")?;
            assert!(!db.claim_metadata_failure(&key, "wrong-job", 1_000_001)?);
            assert!(db.claim_metadata_failure(&key, "current", 1_000_001)?);
            assert!(db.finish_probe_stage(&key, "current", &failed, 1_000_001)?);
            assert_eq!(db.get_probe_stage(&key)?.unwrap().failure_count, 2);
            Ok(())
        })
        .unwrap();
}

#[test]
fn retry_cursor_does_not_repeat_same_deadline_stages_after_release() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (_, row) = create_test_media_and_ledger(&store, "retry-cursor.strm");
    let id = row.file_id.unwrap().to_string();
    let key = |context: &str, stage| ProbeStageKey {
        ledger_id: id.clone(),
        context_key: context.into(),
        stage,
    };
    let expected = [
        key("a", ProbeStage::Intro),
        key("a", ProbeStage::Outro),
        key("b", ProbeStage::Metadata),
    ];
    let at = 1_000_000;
    let now = at + 60_000;
    for stage in &expected {
        assert!(store.claim_probe_stage(stage, "failed", at).unwrap());
        assert!(
            store
                .finish_probe_stage(
                    stage,
                    "failed",
                    &ProbeStageCompletion::Failed {
                        error_kind: "fixture".into(),
                        error: "synthetic".into()
                    },
                    at,
                )
                .unwrap()
        );
    }

    let mut after = None;
    for expected in expected {
        let page = store
            .claim_due_probe_stages_for_queues(now, 600_000, 1, true, true, after.as_ref())
            .unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].key, expected);
        let token = page[0].dispatch_claim_token.clone().unwrap();
        assert!(
            store
                .library_write(|db| db.finish_due_probe_stage_claim(
                    &expected,
                    now + 600_000,
                    page[0].retry_fingerprint,
                    &token,
                    false
                ))
                .unwrap()
        );
        after = Some(store::ProbeRetryCursor {
            next_retry_at_ms: now,
            key: expected,
        });
    }
    assert!(
        store
            .claim_due_probe_stages_for_queues(now, 600_000, 1, true, true, after.as_ref())
            .unwrap()
            .is_empty()
    );
}
