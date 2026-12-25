use super::*;
use crate::{ProbeDispatchStage, ProbeJobUnitSpec, ProbeStage, ProbeStageKey, ProbeStageStatus};
use domain::{Media, MediaId, MediaKind};

fn seed_cancel_isolation_files(dir: &std::path::Path, store: &Store) -> (MediaId, Vec<String>) {
    let root = dir.join("tv");
    std::fs::create_dir_all(&root).unwrap();
    store
        .create_library(
            MediaKind::Tv,
            "TV",
            &[root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let media_id = MediaId::new();
    store
        .insert_media(&Media {
            id: media_id,
            kind: MediaKind::Tv,
            title: "Isolation".into(),
            year: Some(2025),
            original_title: None,
            aliases: vec![],
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();
    let files = (1..=3)
        .map(|ep| {
            let p = root.join(format!("S01E{ep:02}.mkv"));
            std::fs::write(&p, b"tv").unwrap();
            crate::test_support::publish_fixture_file(
                store,
                &crate::test_support::FixtureFile {
                    media_id,
                    path: p.display().to_string(),
                    season: Some(1),
                    episode: Some(ep),
                    ..Default::default()
                },
            )
            .unwrap()
            .file_id
            .to_string()
        })
        .collect();
    (media_id, files)
}

fn fp_spec(ledger_id: &str, reuse: bool) -> ProbeJobUnitSpec<'_> {
    ProbeJobUnitSpec {
        ledger_id,
        kind: "tv",
        force_fingerprint: true,
        reuse_fingerprint_cache: reuse,
        overwrite_markers: true,
        reuse_media_info_cache: true,
    }
}

#[test]
fn cancel_fingerprint_preserves_running_metadata_and_respects_file_scope_before_whole_batch() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let (media_id, files) = seed_cancel_isolation_files(dir.path(), &store);
    let (f_meta, f_fp1, f_fp2) = (&files[0], &files[1], &files[2]);
    assert!(
        store
            .create_probe_job(
                "job-meta",
                "media_probe",
                &media_id.to_string(),
                Some(1),
                &format!("ledger:{f_meta}"),
                &[fp_spec(f_meta, true)],
            )
            .unwrap()
    );
    assert!(
        store
            .start_probe_unit("job-meta", f_meta, ProbeDispatchStage::Metadata)
            .unwrap()
    );
    assert!(
        store
            .create_probe_job(
                "job-refresh",
                "marker_refresh",
                &media_id.to_string(),
                Some(1),
                "marker:s1",
                &[fp_spec(f_fp1, false), fp_spec(f_fp2, false)],
            )
            .unwrap()
    );
    for f in [f_fp1, f_fp2] {
        assert!(
            store
                .advance_probe_unit_to_fingerprint("job-refresh", f)
                .unwrap()
        );
        assert!(
            store
                .start_probe_unit("job-refresh", f, ProbeDispatchStage::Fingerprint)
                .unwrap()
        );
        let key = ProbeStageKey {
            ledger_id: f.clone(),
            context_key: "ctx-1".into(),
            stage: ProbeStage::Intro,
        };
        assert!(store.claim_probe_stage(&key, "job-refresh", 100).unwrap());
    }

    // File-scoped cancel only cancels f_fp1 and leaves f_fp2 and job-meta untouched.
    let summary = store
        .cancel_fingerprint_probe_work(
            &FingerprintCancelScope {
                file_id: Some(f_fp1.clone()),
                include_running: true,
                ..Default::default()
            },
            "manual_cancel",
        )
        .unwrap();
    assert_eq!(summary.cancelled_units, 1);
    assert_eq!(summary.cancelled_file_ids, vec![f_fp1.clone()]);
    assert!(store.is_probe_unit_active("job-meta", f_meta).unwrap());
    assert!(!store.is_probe_unit_active("job-refresh", f_fp1).unwrap());
    assert!(store.is_probe_unit_active("job-refresh", f_fp2).unwrap());
    let st1 = store
        .get_probe_stage(&ProbeStageKey {
            ledger_id: f_fp1.clone(),
            context_key: "ctx-1".into(),
            stage: ProbeStage::Intro,
        })
        .unwrap()
        .unwrap();
    assert_eq!(st1.status, ProbeStageStatus::Cancelled);
    assert!(st1.active_job_id.is_none());
    let st2 = store
        .get_probe_stage(&ProbeStageKey {
            ledger_id: f_fp2.clone(),
            context_key: "ctx-1".into(),
            stage: ProbeStage::Intro,
        })
        .unwrap()
        .unwrap();
    assert_eq!(st2.active_job_id.as_deref(), Some("job-refresh"));

    // Whole-season cancel cancels remaining f_fp2 and marks f_meta's handoff cancelled.
    let summary_all = store
        .cancel_fingerprint_probe_work(
            &FingerprintCancelScope {
                media_id: Some(media_id.to_string()),
                season: Some(1),
                include_running: true,
                ..Default::default()
            },
            "manual_cancel",
        )
        .unwrap();
    assert_eq!(summary_all.cancelled_units, 2);
    let st2_after = store
        .get_probe_stage(&ProbeStageKey {
            ledger_id: f_fp2.clone(),
            context_key: "ctx-1".into(),
            stage: ProbeStage::Intro,
        })
        .unwrap()
        .unwrap();
    assert_eq!(st2_after.status, ProbeStageStatus::Cancelled);
    assert!(st2_after.active_job_id.is_none());
}

fn arm_scan_receipt(
    store: &Store,
    file: &str,
    at: i64,
    reason: &str,
) -> crate::ScanProbeObligation {
    store.arm_scan_probe_obligation(file, at, reason).unwrap();
    store
        .scan_probe_obligations(100)
        .unwrap()
        .into_iter()
        .find(|obligation| obligation.ledger_id.to_string() == file)
        .unwrap()
}

#[test]
fn cancelling_queued_fingerprint_preserves_acknowledged_metadata_without_optional_work() {
    for (kind, include_running) in [("marker_refresh", true), ("media_probe", false)] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data");
        let store = Store::open(&db).unwrap();
        let (media_id, files) = seed_cancel_isolation_files(dir.path(), &store);
        let file = &files[0];
        let obligation = arm_scan_receipt(&store, file, 1000, "publish");
        assert!(
            store
                .create_probe_job(
                    "original",
                    kind,
                    &media_id.to_string(),
                    Some(1),
                    &format!("ledger:{file}"),
                    &[fp_spec(file, true)],
                )
                .unwrap()
        );
        assert!(
            store
                .ack_scan_probe_obligation_for_work(
                    &obligation,
                    (kind == "media_probe").then_some("original"),
                    crate::ScanProbeFingerprint::NotRequired
                )
                .unwrap()
        );
        assert!(store.scan_probe_obligations(100).unwrap().is_empty());
        // ACK ownership must survive a restart before the cancellation, too.
        drop(store);
        let store = Store::open(&db).unwrap();
        let scope = FingerprintCancelScope {
            file_id: Some(file.clone()),
            include_running,
            ..Default::default()
        };
        let cancelled = store
            .cancel_fingerprint_probe_work(&scope, "manual_cancel")
            .unwrap();
        assert_eq!(cancelled.cancelled_units, 1);
        assert_eq!(
            store.get_probe_job("original").unwrap().unwrap().status,
            "cancelled"
        );
        drop(store);

        let store = Store::open(db).unwrap();
        let metadata = store
            .active_probe_unit_for_ledger(file)
            .unwrap()
            .expect("cancelled optional work must not lose the acknowledged ordinary metadata");
        assert_eq!(metadata.stage, ProbeDispatchStage::Metadata);
        assert_ne!(metadata.job_id, "original");
        assert!(!metadata.is_explicit_marker_detection());
        assert!(metadata.has_cancelled_fingerprint_handoff());
        assert_eq!(
            store
                .cancel_fingerprint_probe_work(&scope, "manual_cancel")
                .unwrap()
                .cancelled_units,
            0
        );
        assert!(
            store
                .start_probe_unit(&metadata.job_id, file, ProbeDispatchStage::Metadata)
                .unwrap()
        );
        let tracks = library::Tracks {
            video: Some(library::VideoTrack {
                width: Some(1920),
                ..Default::default()
            }),
            ..Default::default()
        };
        let version = store
            .get_file_version(file.parse().unwrap())
            .unwrap()
            .unwrap();
        store
            .put_file_meta_versioned(file, &tracks, Some(&version.source_version), Some(120_000))
            .unwrap();
        assert!(
            !store
                .complete_media_probe_and_enqueue_fingerprint(&metadata.job_id, file, "no-capture")
                .unwrap()
        );
        assert!(store.get_probe_job("no-capture").unwrap().is_none());
        assert_eq!(store.get_file_meta(file).unwrap(), Some(tracks));
        assert_eq!(
            store
                .get_probe_job(&metadata.job_id)
                .unwrap()
                .unwrap()
                .status,
            "succeeded"
        );
    }
}

#[test]
fn cancelling_queued_fingerprint_preserves_unacknowledged_obligation_without_starting_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let (media_id, files) = seed_cancel_isolation_files(dir.path(), &store);
    let file = &files[0];
    let stale = arm_scan_receipt(&store, file, 1000, "publish");
    let current = arm_scan_receipt(&store, file, 1001, "later scan");
    assert!(
        store
            .create_probe_job(
                "explicit",
                "media_probe",
                &media_id.to_string(),
                Some(1),
                &format!("ledger:{file}"),
                &[fp_spec(file, true)],
            )
            .unwrap()
    );
    assert!(
        !store
            .ack_scan_probe_obligation_for_work(
                &stale,
                Some("explicit"),
                crate::ScanProbeFingerprint::NotRequired
            )
            .unwrap()
    );
    assert_eq!(
        store
            .cancel_fingerprint_probe_work(
                &FingerprintCancelScope {
                    file_id: Some(file.clone()),
                    include_running: false,
                    ..Default::default()
                },
                "manual_cancel",
            )
            .unwrap()
            .cancelled_units,
        1
    );
    assert!(store.active_probe_unit_for_ledger(file).unwrap().is_none());
    assert_eq!(
        store.scan_probe_obligations(100).unwrap(),
        vec![crate::ScanProbeObligation {
            fingerprint_cancelled: true,
            ..current
        }]
    );
}

#[test]
fn cancelling_queued_fingerprint_does_not_duplicate_current_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let (media_id, files) = seed_cancel_isolation_files(dir.path(), &store);
    let file = &files[0];
    let version = store
        .get_file_version(file.parse().unwrap())
        .unwrap()
        .unwrap();
    store
        .put_file_meta_versioned(
            file,
            &library::Tracks {
                video: Some(library::VideoTrack::default()),
                ..Default::default()
            },
            Some(&version.source_version),
            Some(120_000),
        )
        .unwrap();
    assert!(
        store
            .create_probe_job(
                "already-described",
                "marker_refresh",
                &media_id.to_string(),
                Some(1),
                "marker:s1",
                &[fp_spec(file, true)],
            )
            .unwrap()
    );
    let obligation = arm_scan_receipt(&store, file, 1000, "publish");
    assert!(
        store
            .ack_scan_probe_obligation_for_work(
                &obligation,
                Some("already-described"),
                crate::ScanProbeFingerprint::NotRequired
            )
            .unwrap()
    );
    assert_eq!(
        store
            .cancel_fingerprint_probe_work(
                &FingerprintCancelScope {
                    file_id: Some(file.clone()),
                    include_running: true,
                    ..Default::default()
                },
                "manual_cancel",
            )
            .unwrap()
            .cancelled_units,
        1
    );
    assert!(store.active_probe_unit_for_ledger(file).unwrap().is_none());
}

fn create_round30_scan_job(store: &Store, media: MediaId, file: &str, acknowledge: bool) {
    let receipt = arm_scan_receipt(store, file, 1000, "publish");
    let ordinary = ProbeJobUnitSpec {
        force_fingerprint: false,
        overwrite_markers: false,
        ..fp_spec(file, true)
    };
    assert!(
        store
            .create_probe_job(
                "scan-ordinary",
                "media_probe",
                &media.to_string(),
                Some(1),
                &format!("ledger:{file}"),
                &[ordinary]
            )
            .unwrap()
    );
    if acknowledge {
        assert!(
            store
                .ack_scan_probe_obligation_for_work(
                    &receipt,
                    Some("scan-ordinary"),
                    crate::ScanProbeFingerprint::NotRequired
                )
                .unwrap()
        );
    }
}

fn cancel_round30_predecessor(
    db: &crate::LibraryConnection<'_>,
    file: &str,
    predecessor: &str,
) -> Result<(), StoreError> {
    let cancelled = db.cancel_dormant_queued_units_for_ledgers_scoped(
        &[file.to_owned()],
        &Default::default(),
        true,
        "superseded_by_manual_probe",
    )?;
    assert_eq!(cancelled, [(predecessor.to_owned(), file.to_owned())]);
    Ok(())
}

fn reserve_round30_successor(
    db: &crate::LibraryConnection<'_>,
    media: MediaId,
    file: &str,
    predecessor: &str,
    successor: &str,
) -> Result<(), StoreError> {
    assert!(db.create_probe_job(
        successor,
        "marker_refresh",
        &media.to_string(),
        Some(1),
        "round30-season",
        &[fp_spec(file, false)]
    )?);
    db.transfer_scan_metadata_ack(predecessor, successor, file)
}

fn cancel_round30_successor(store: &Store, file: &str) {
    let summary = store
        .cancel_fingerprint_probe_work(
            &FingerprintCancelScope {
                file_id: Some(file.to_owned()),
                ..Default::default()
            },
            "manual_cancel",
        )
        .unwrap();
    assert_eq!(summary.cancelled_units, 1);
}

#[test]
fn round30_acknowledged_metadata_survives_rolled_back_and_repeated_supersession() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let (media, files) = seed_cancel_isolation_files(dir.path(), &store);
    let file = &files[0];
    create_round30_scan_job(&store, media, file, true);
    let rolled_back: Result<(), _> = store.library_write(|db| {
        cancel_round30_predecessor(db, file, "scan-ordinary")?;
        reserve_round30_successor(db, media, file, "scan-ordinary", "rolled-back")?;
        Err(StoreError::Protected(
            "a sibling could not be reserved".into(),
        ))
    });
    assert!(matches!(rolled_back, Err(StoreError::Protected(_))));
    assert!(store.get_probe_job("rolled-back").unwrap().is_none());
    assert!(store.is_probe_unit_active("scan-ordinary", file).unwrap());

    let mut predecessor = "scan-ordinary".to_owned();
    for successor in ["first-explicit", "second-explicit"] {
        store
            .library_write(|db| {
                cancel_round30_predecessor(db, file, &predecessor)?;
                reserve_round30_successor(db, media, file, &predecessor, successor)
            })
            .unwrap();
        cancel_round30_successor(&store, file);
        let recovery = store
            .active_probe_unit_for_ledger(file)
            .unwrap()
            .expect("every supersession must carry exactly the same ordinary metadata obligation");
        assert_eq!(recovery.stage, ProbeDispatchStage::Metadata);
        assert!(!recovery.is_explicit_marker_detection());
        assert!(recovery.has_cancelled_fingerprint_handoff());
        assert_ne!(recovery.job_id, predecessor);
        predecessor = recovery.job_id;
    }
}

#[test]
fn round30_supersession_does_not_requeue_unacknowledged_cached_or_replaced_metadata() {
    for case in ["unacknowledged", "cached", "replaced"] {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        let (media, files) = seed_cancel_isolation_files(dir.path(), &store);
        let file = &files[0];
        create_round30_scan_job(&store, media, file, case != "unacknowledged");
        let old = store
            .file_coverage_by_id(file.parse().unwrap())
            .unwrap()
            .unwrap()
            .file;
        if case == "cached" {
            store
                .put_file_meta_versioned(
                    file,
                    &library::Tracks {
                        video: Some(Default::default()),
                        ..Default::default()
                    },
                    Some(&old.version.source_version),
                    Some(120_000),
                )
                .unwrap();
        }
        let replacement = (case == "replaced").then(|| {
            std::fs::write(&old.path, b"new source with different length").unwrap();
            library::observe_source(&old.path).unwrap()
        });
        let scope = crate::library_write::WriteScope {
            library_id: old.library_id,
            config_revision: store
                .library_config_revision(&old.library_id.to_string())
                .unwrap(),
        };
        store
            .library_write(|db| {
                cancel_round30_predecessor(db, file, "scan-ordinary")?;
                if let Some(replacement) = &replacement {
                    db.replace_file_source(&scope, old.file_id, &old.version, replacement, 1000)?;
                }
                reserve_round30_successor(db, media, file, "scan-ordinary", "explicit")
            })
            .unwrap();

        cancel_round30_successor(&store, file);
        assert!(
            store.active_probe_unit_for_ledger(file).unwrap().is_none(),
            "{case}"
        );
        assert_eq!(
            store
                .scan_probe_obligations(100)
                .unwrap()
                .iter()
                .any(|ob| ob.ledger_id == old.file_id),
            case != "cached",
            "{case}"
        );
    }
}

#[test]
fn cancel_clears_retry_target_and_respects_retry_lease_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let (media_id, files) = seed_cancel_isolation_files(dir.path(), &store);
    let (f_scope, f_lease, f_other) = (&files[0], &files[1], &files[2]);
    let target = crate::ProbeRetryTarget {
        window_start_ms: 120_000,
        window_end_ms: 420_000,
        source_profile_key: "prof-1".into(),
        sampling_mode: "adaptive".into(),
        phase: "fallback_full_window".into(),
        sampling_plan_json: "{}".into(),
        origin_job_id: Some("prev-job".into()),
        prior_attempts: 2,
        selected_audio_index: Some(1),
    };
    let make_key = |fid: &String, stage: ProbeStage| ProbeStageKey {
        ledger_id: fid.clone(),
        context_key: "ctx-1".into(),
        stage,
    };
    let scope_key = make_key(f_scope, ProbeStage::Intro);
    let lease_key = make_key(f_lease, ProbeStage::Intro);
    let other_stage_key = make_key(f_lease, ProbeStage::Outro);
    let preempt_key = make_key(f_other, ProbeStage::Intro);
    for key in [&scope_key, &lease_key, &other_stage_key, &preempt_key] {
        assert!(store.claim_probe_stage(key, "prev-job", 1_000).unwrap());
        assert!(
            store
                .finish_probe_stage_with_target(
                    key,
                    "prev-job",
                    &crate::ProbeStageCompletion::Failed {
                        error_kind: "network".into(),
                        error: "offline".into(),
                    },
                    Some(&target),
                    None,
                    1_000,
                )
                .unwrap()
        );
    }

    // Scope cancellation clears retry_target_json and dispatch_claim_token.
    let scope_claimed = store
        .claim_due_probe_stages_for_queues(62_000, 600_000, 10, false, true, None)
        .unwrap();
    let lease_token = scope_claimed
        .iter()
        .find(|s| s.key == lease_key)
        .unwrap()
        .dispatch_claim_token
        .clone()
        .unwrap();
    store
        .cancel_fingerprint_probe_work(
            &FingerprintCancelScope {
                file_id: Some(f_scope.clone()),
                ..Default::default()
            },
            "manual_cancel",
        )
        .unwrap();
    let st = store.get_probe_stage(&scope_key).unwrap().unwrap();
    assert_eq!(st.status, ProbeStageStatus::Cancelled);
    assert_eq!(st.failure_count, 1);
    assert!(st.retry_target.is_none());
    assert!(st.dispatch_claim_token.is_none());
    assert!(st.next_retry_at_ms.is_none());

    // Cancelling a unit with matching retry_lease cancels only that stage without
    // incrementing failure_count or touching the sibling Outro stage.
    store
        .create_probe_job(
            "retry-job",
            "fingerprint_probe",
            &media_id.to_string(),
            Some(1),
            &format!("ledger:{f_lease}"),
            &[fp_spec(f_lease, true)],
        )
        .unwrap();
    store
        .with_library_write(|db| {
            db.record_unit_retry_lease(
                "retry-job",
                f_lease,
                "ctx-1",
                ProbeStage::Intro,
                &lease_token,
            )?;
            db.record_unit_selected_audio("retry-job", f_lease, 1)
        })
        .unwrap();
    assert_eq!(
        store
            .probe_unit_selected_audio("retry-job", f_lease)
            .unwrap(),
        Some(1)
    );
    store
        .cancel_probe_unit("retry-job", f_lease, "cancelled_by_engine")
        .unwrap();
    let st = store.get_probe_stage(&lease_key).unwrap().unwrap();
    assert_eq!(st.status, ProbeStageStatus::Cancelled);
    assert_eq!(st.failure_count, 1);
    assert!(st.retry_target.is_none());
    assert!(st.dispatch_claim_token.is_none());
    assert!(st.next_retry_at_ms.is_none());
    let outro = store.get_probe_stage(&other_stage_key).unwrap().unwrap();
    assert_eq!(outro.status, ProbeStageStatus::Failed);
    assert_eq!(outro.retry_target.as_ref(), Some(&target));

    // A stale claim_token must NOT cancel a preempted lease on another file.
    store
        .create_probe_job(
            "stale-job",
            "fingerprint_probe",
            &media_id.to_string(),
            Some(1),
            &format!("ledger:{f_other}"),
            &[fp_spec(f_other, true)],
        )
        .unwrap();
    store
        .with_library_write(|db| {
            db.record_unit_retry_lease(
                "stale-job",
                f_other,
                "ctx-1",
                ProbeStage::Intro,
                "stale-token",
            )
        })
        .unwrap();
    store
        .cancel_probe_unit("stale-job", f_other, "late_cancel")
        .unwrap();
    let preempted = store.get_probe_stage(&preempt_key).unwrap().unwrap();
    assert_eq!(preempted.status, ProbeStageStatus::Failed);
    assert_eq!(preempted.retry_target.as_ref(), Some(&target));
}
