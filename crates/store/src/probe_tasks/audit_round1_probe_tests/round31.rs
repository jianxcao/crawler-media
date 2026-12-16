use super::*;

#[test]
fn round31_cancel_deferred_season_global_and_file_survives_reopen() {
    for target in ["season", "global", "file"] {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let store = Store::open(&data).unwrap();
        let (media, files) = seed_blocked_deferred(dir.path(), &store, false);
        let scope = FingerprintCancelScope {
            media_id: (target == "season").then(|| media.to_string()),
            season: (target == "season").then_some(1),
            file_id: (target == "file").then(|| files[0].clone()),
            include_running: true,
            ..Default::default()
        };
        let summary = store
            .cancel_fingerprint_probe_work(&scope, "manual_cancel")
            .unwrap();
        if target == "file" {
            assert!(
                store
                    .active_probe_unit_for_ledger(&files[1])
                    .unwrap()
                    .is_some()
            );
            store
                .finish_probe_unit("ep2-explicit-sib", &files[1], false, Some("decode_err"))
                .unwrap();
        }
        assert!(
            store
                .requeue_all_ready_deferred_seasons()
                .unwrap()
                .is_empty(),
            "{target}"
        );
        assert_eq!(store.requeue_deferred_season_analysis(media, 1).unwrap(), 0);
        assert_eq!(
            summary.cancelled_units,
            if target == "file" { 1 } else { 2 }
        );
        let original = store
            .probe_job_units("ep1-explicit-def")
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(original.status, "succeeded");
        assert!(
            original
                .detection_outcome_json
                .unwrap()
                .contains("uncertain")
        );
        assert!(
            original
                .sampling_plan_json
                .unwrap()
                .contains("selected_samples")
        );
        drop(store);
        let store = Store::open(&data).unwrap();
        assert_eq!(store.requeue_deferred_season_analysis(media, 1).unwrap(), 0);
        assert!(
            store
                .requeue_all_ready_deferred_seasons()
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .active_probe_unit_for_ledger(&files[0])
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .create_probe_job(
                    "explicit-again",
                    "fingerprint_probe",
                    &media.to_string(),
                    Some(1),
                    &format!("ledger:{}", files[0]),
                    &[fp_spec(&files[0], false)]
                )
                .unwrap()
        );
    }
}

#[test]
fn round31_cancel_deferred_rollback_keeps_the_capture_and_sibling_together() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let store = Store::open(&data).unwrap();
    let (media, files) = seed_blocked_deferred(dir.path(), &store, false);
    store.with_library_write(|db| {
        db.library.execute_batch(
             "CREATE TEMP TRIGGER reject_revocation BEFORE UPDATE OF sampling_plan_json ON probe_job_units
              WHEN OLD.job_id='ep1-explicit-def' BEGIN SELECT RAISE(ABORT, 'fixture rollback'); END;"
        )?;
        Ok(())
    }).unwrap();
    assert!(
        store
            .cancel_fingerprint_probe_work(&Default::default(), "manual_cancel")
            .is_err()
    );
    drop(store);
    let store = Store::open(&data).unwrap();
    assert!(
        store
            .active_probe_unit_for_ledger(&files[1])
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .requeue_all_ready_deferred_seasons()
            .unwrap()
            .is_empty()
    );
    store
        .cancel_fingerprint_probe_work(
            &FingerprintCancelScope {
                file_id: Some(files[1].clone()),
                ..Default::default()
            },
            "manual_cancel",
        )
        .unwrap();
    assert_eq!(
        store.requeue_all_ready_deferred_seasons().unwrap(),
        [(media, 1)]
    );
}

#[test]
fn round31_cancel_deferred_distinct_library_matching_same_episode() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let (media, files) = seed_blocked_deferred(dir.path(), &store, false);
    let original = store
        .file_coverage_by_id(files[0].parse().unwrap())
        .unwrap()
        .unwrap();
    let root = dir.path().join("other");
    std::fs::create_dir_all(&root).unwrap();
    store
        .create_library(
            MediaKind::Tv,
            "Other",
            &[root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let file = crate::test_support::publish_fixture_file(
        &store,
        &crate::test_support::FixtureFile {
            media_id: media,
            path: root.join("S01E01.mkv").display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let other = file.file_id.to_string();
    assert_ne!(file.library_id, original.file.library_id);
    assert!(
        store
            .create_probe_job(
                "other-library",
                "fingerprint_probe",
                &media.to_string(),
                Some(1),
                &format!("ledger:{other}"),
                &[fp_spec(&other, false)]
            )
            .unwrap()
    );
    store
        .with_library_write(|db| {
            db.library.execute(
                r#"UPDATE probe_job_units SET stage='analysis',analysis_context_json='{}',
               detection_outcome_json='{"status":"partial"}',
               sampling_plan_json='{"searches":[{"deferred_for_siblings":true}]}'
               WHERE job_id='other-library'"#,
                [],
            )?;
            Ok(())
        })
        .unwrap();
    store
        .finish_probe_unit_with_status("other-library", &other, "partial", None, None)
        .unwrap();
    store
        .cancel_fingerprint_probe_work(
            &FingerprintCancelScope {
                library_id: Some(original.file.library_id.to_string()),
                media_id: Some(media.to_string()),
                season: Some(1),
                ..Default::default()
            },
            "manual_cancel",
        )
        .unwrap();
    assert_eq!(
        store.requeue_all_ready_deferred_seasons().unwrap(),
        [(media, 1)]
    );
    assert!(
        store
            .active_probe_unit_for_ledger(&files[0])
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .active_probe_unit_for_ledger(&other)
            .unwrap()
            .is_some()
    );
}

#[test]
fn round31_cancel_deferred_after_read_does_not_revive_stale_work() {
    for change in ["cancel", "retire", "replace"] {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        let (media, files) = seed_blocked_deferred(dir.path(), &store, false);
        store
            .cancel_fingerprint_probe_work(
                &FingerprintCancelScope {
                    file_id: Some(files[1].clone()),
                    ..Default::default()
                },
                "manual_cancel",
            )
            .unwrap();
        std::thread::scope(|threads| {
            let mut scan = None;
            store.with_library_write(|db| {
                scan = Some(threads.spawn(|| store.requeue_all_ready_deferred_seasons()));
                let deadline = std::time::Instant::now() + crate::test_support::gate::DEFAULT_GATE_TIMEOUT;
                while store.writers().writer_waiters(crate::Db::Library)==0 {
                    assert!(std::time::Instant::now() < deadline, "reader did not find the ready episode");
                    std::thread::yield_now();
                }
                match change {
                    "cancel" => {
                        db.cancel_fingerprint_probe_work(&Default::default(), "manual_cancel")?;
                    }
                    "retire" => crate::probe_tasks::retire_marker_targets_for_file(db.library, &files[0])?,
                    _ => {
                        db.library.execute(
                            "UPDATE library_files SET file_revision=file_revision+1, source_version='changed' WHERE file_id=?1",
                            [&files[0]]
                        )?;
                    }
                }
                Ok(())
            }).unwrap();
            assert!(
                scan.unwrap().join().unwrap().unwrap().is_empty(),
                "{change}"
            );
        });
        assert_eq!(store.requeue_deferred_season_analysis(media, 1).unwrap(), 0);
        assert!(
            store
                .active_probe_unit_for_ledger(&files[0])
                .unwrap()
                .is_none()
        );
    }
}

fn publish_deferred(
    store: &Store,
    root: &std::path::Path,
    media: MediaId,
    n: u32,
    season: u32,
) -> String {
    let id = uuid::Uuid::from_u128(u128::from(n)).to_string();
    let job_id = format!("deferred-{n:04}");
    crate::test_support::publish_fixture_file(
        store,
        &crate::test_support::FixtureFile {
            media_id: media,
            path: root.join(format!("ep-{n}.mkv")).display().to_string(),
            season: Some(season),
            episode: Some(n),
            file_id: Some(id.parse().unwrap()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        store
            .create_probe_job(
                &job_id,
                "fingerprint_probe",
                &media.to_string(),
                Some(season),
                &format!("ledger:{id}"),
                &[fp_spec(&id, false)]
            )
            .unwrap()
    );
    store
        .with_library_write(|db| {
            db.library.execute(
                "UPDATE probe_job_units SET stage='analysis',analysis_context_json='{}'
                WHERE job_id=?1",
                [&job_id],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(
        store
            .put_probe_sampling_plan(
                &job_id,
                &id,
                r#"{"searches":[{"deferred_for_siblings":true}]}"#
            )
            .unwrap()
    );
    assert!(
        store
            .put_probe_detection_outcome(&job_id, &id, r#"{"status":"uncertain"}"#)
            .unwrap()
    );
    store.finish_probe_unit(&job_id, &id, true, None).unwrap();
    id
}

#[test]
fn round31_pending_page_advances_past_blocked_first_64_and_wraps() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let (media, files) = seed_tv_season(dir.path(), &store);
    assert!(
        store
            .create_probe_job(
                "blocker",
                "fingerprint_probe",
                &media.to_string(),
                Some(1),
                "scope:blocker",
                &[fp_spec(&files[0], false)]
            )
            .unwrap()
    );
    for n in 10..74 {
        publish_deferred(&store, &dir.path().join("tv"), media, n, 1);
    }
    let ready = publish_deferred(&store, &dir.path().join("tv"), media, 74, 2);
    let (first, cursor) = store.requeue_deferred_season_page(None).unwrap();
    assert!(first.is_empty());
    assert!(cursor.is_some());
    assert!(
        store
            .active_probe_unit_for_ledger(&ready)
            .unwrap()
            .is_none()
    );
    let (second, end) = store
        .requeue_deferred_season_page(cursor.as_deref())
        .unwrap();
    assert_eq!(second, [(media, 2)]);
    assert!(end.is_none());
    assert_eq!(
        store
            .active_probe_unit_for_ledger(&ready)
            .unwrap()
            .unwrap()
            .stage,
        ProbeDispatchStage::Analysis
    );
    store
        .cancel_probe_unit("blocker", &files[0], "manual_cancel")
        .unwrap();
    let (last, _) = store.requeue_deferred_season_page(end.as_deref()).unwrap();
    assert_eq!(last, [(media, 1)]);
    assert_eq!(store.queued_analysis_unit_count().unwrap(), 65);
    assert!(
        store
            .requeue_all_ready_deferred_seasons()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn round31_recovered_history_is_bounded_and_rechecked_on_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let store = Store::open(&data).unwrap();
    let (media, _) = seed_tv_season(dir.path(), &store);
    let root = dir.path().join("tv");
    let first = publish_deferred(&store, &root, media, 1, 2);
    let last = publish_deferred(&store, &root, media, 50, 3);
    for n in 2..50 {
        let id = uuid::Uuid::from_u128(n).to_string();
        crate::test_support::publish_fixture_file(
            &store,
            &crate::test_support::FixtureFile {
                media_id: media,
                path: root.join(format!("ep-{n}.mkv")).display().to_string(),
                season: Some(1),
                episode: Some(n as u32 + 16),
                file_id: Some(id.parse().unwrap()),
                ..Default::default()
            },
        )
        .unwrap();
    }
    // Simulate opening the same v8 schema with only authoritative history.
    store
        .with_library_write(|db| {
            db.library.execute(
                "DELETE FROM reference_recovery_cursors WHERE kind LIKE 'probe.deferred%'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    drop(store);
    let store = Store::open(&data).unwrap();
    assert_eq!(
        store.requeue_deferred_season_page(None).unwrap().0,
        [(media, 2)]
    );
    assert!(
        store
            .active_probe_unit_for_ledger(&first)
            .unwrap()
            .is_some()
    );
    assert!(store.active_probe_unit_for_ledger(&last).unwrap().is_none());
    drop(store);
    let store = Store::open(&data).unwrap();
    assert_eq!(
        store.requeue_deferred_season_page(None).unwrap().0,
        [(media, 3)]
    );
    assert!(store.active_probe_unit_for_ledger(&last).unwrap().is_some());
    assert!(
        store
            .requeue_all_ready_deferred_seasons()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn round31_reservation_rollback_keeps_pending_capture_on_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let store = Store::open(&data).unwrap();
    let (media, _) = seed_tv_season(dir.path(), &store);
    let file = publish_deferred(&store, &dir.path().join("tv"), media, 11, 1);
    store
        .with_library_write(|db| {
            db.library.execute_batch(
                "CREATE TEMP TRIGGER reject_successor BEFORE UPDATE OF stage ON probe_job_units
             WHEN NEW.stage='analysis' BEGIN SELECT RAISE(ABORT, 'abort successor'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    assert!(store.requeue_deferred_season_page(None).is_err());
    assert!(store.active_probe_unit_for_ledger(&file).unwrap().is_none());
    drop(store);
    let store = Store::open(&data).unwrap();
    assert_eq!(
        store.requeue_deferred_season_page(None).unwrap().0,
        [(media, 1)]
    );
    assert_eq!(store.queued_analysis_unit_count().unwrap(), 1);
    assert!(
        store
            .requeue_all_ready_deferred_seasons()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn round31_unindexed_history_respects_cancel_and_supersession() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let store = Store::open(&data).unwrap();
    let (media, _) = seed_tv_season(dir.path(), &store);
    let root = dir.path().join("tv");
    let cancelled = publish_deferred(&store, &root, media, 15, 2);
    let superseded = publish_deferred(&store, &root, media, 16, 2);
    let valid = publish_deferred(&store, &root, media, 17, 2);
    assert!(
        store
            .create_probe_job(
                "newer",
                "fingerprint_probe",
                &media.to_string(),
                Some(2),
                &format!("ledger:{superseded}"),
                &[fp_spec(&superseded, false)]
            )
            .unwrap()
    );
    store
        .cancel_probe_unit("newer", &superseded, "manual_cancel")
        .unwrap();
    store
        .with_library_write(|db| {
            db.library.execute(
                "DELETE FROM reference_recovery_cursors WHERE kind LIKE 'probe.deferred%'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    drop(store);
    let store = Store::open(&data).unwrap();
    let summary = store
        .cancel_fingerprint_probe_work(
            &FingerprintCancelScope {
                file_id: Some(cancelled.clone()),
                ..Default::default()
            },
            "manual_cancel",
        )
        .unwrap();
    assert_eq!(summary.cancelled_units, 1);
    assert!(
        !store
            .put_probe_sampling_plan(
                "deferred-0015",
                &cancelled,
                r#"{"searches":[{"deferred_for_siblings":true}]}"#
            )
            .unwrap(),
        "late plan writes must not undo revocation"
    );
    assert_eq!(
        store.requeue_deferred_season_page(None).unwrap().0,
        [(media, 2)]
    );
    assert!(
        store
            .active_probe_unit_for_ledger(&cancelled)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .active_probe_unit_for_ledger(&superseded)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .active_probe_unit_for_ledger(&valid)
            .unwrap()
            .is_some()
    );
    assert_eq!(store.queued_analysis_unit_count().unwrap(), 1);
}

#[test]
fn round31_history_retention_keeps_only_outstanding_deferred_work() {
    for indexed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        let (media, _) = seed_tv_season(dir.path(), &store);
        let file = publish_deferred(&store, &dir.path().join("tv"), media, 15, 2);
        store
            .with_library_write(|db| {
                // Later jobs sharing the same scope affect *other* files. The
                // episode borrowed a sample, so it has no own captured_job_id.
                db.library.execute_batch(
                    "UPDATE probe_jobs SET finished_at_ms=10 WHERE id='deferred-0015';
                 WITH newer(ts) AS (VALUES(20),(30),(40))
                 INSERT INTO probe_jobs(id,kind,media_id,season,scope_key,status,total,completed,
                      succeeded,created_at_ms,finished_at_ms)
                 SELECT 'next-'||ts,kind,media_id,season,scope_key,'succeeded',1,1,1,ts,ts
                 FROM probe_jobs CROSS JOIN newer WHERE id='deferred-0015';",
                )?;
                if !indexed {
                    db.library.execute(
                        "DELETE FROM reference_recovery_cursors WHERE kind LIKE 'probe.deferred%'",
                        [],
                    )?;
                }
                Ok(())
            })
            .unwrap();
        let prune = || {
            store
                .prune_data_history(crate::RetentionClass::ProbeHistory, 1000, None, 500, false)
                .unwrap()
                .deleted
        };
        assert_eq!(prune(), 0, "ready work was pruned, indexed={indexed}");
        assert_eq!(
            store.requeue_deferred_season_page(None).unwrap().0,
            [(media, 2)]
        );
        assert!(store.active_probe_unit_for_ledger(&file).unwrap().is_some());
        assert_eq!(prune(), 1, "consumed plan retained forever");
    }
}
