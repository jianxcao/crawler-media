use store::test_support::FixtureFile;
use store::{ProbeJobUnitSpec, Store};

fn finish_workload(units: usize) -> (usize, usize, usize, usize, i64) {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path()).unwrap();
    let ledger_ids: Vec<_> = (0..units).map(|index| format!("ledger-{index}")).collect();
    let specs: Vec<_> = ledger_ids
        .iter()
        .map(|ledger_id| ProbeJobUnitSpec {
            ledger_id,
            kind: "movie",
            force_fingerprint: false,
            reuse_fingerprint_cache: false,
            overwrite_markers: false,
            reuse_media_info_cache: false,
        })
        .collect();
    store
        .create_probe_job("job", "scan", "media", None, "scope", &specs)
        .unwrap();
    let mut vm_steps = 0;
    let mut last_job = None;
    for ledger_id in &ledger_ids {
        let (job, changed, _, steps) = store
            .finish_probe_unit_with_status_and_vm_steps("job", ledger_id, "succeeded", None, None)
            .unwrap();
        assert!(changed);
        vm_steps += steps;
        last_job = Some(job);
    }
    let duplicate = store
        .finish_probe_unit_with_status("job", &ledger_ids[0], "failed", None, None)
        .unwrap();
    assert!(!duplicate.1);
    let job = last_job.unwrap();
    (
        job.completed,
        job.succeeded,
        job.failed,
        job.partial,
        vm_steps,
    )
}

#[test]
fn large_probe_job_finish_work_is_near_linear() {
    let (completed_100, succeeded_100, failed_100, partial_100, vm_for_100) = finish_workload(100);
    let (completed_1_000, succeeded, failed, partial, vm_for_1_000) = finish_workload(1_000);
    assert_eq!(completed_100, 100);
    assert_eq!(succeeded_100 + failed_100 + partial_100, completed_100);
    assert_eq!(succeeded + failed + partial, completed_1_000);
    assert!(vm_for_1_000 <= vm_for_100 * 15);
}

#[test]
fn cancelling_the_last_probe_unit_cancels_the_job() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path()).unwrap();
    let spec = [ProbeJobUnitSpec {
        ledger_id: "missing-ledger",
        kind: "movie",
        force_fingerprint: false,
        reuse_fingerprint_cache: false,
        overwrite_markers: false,
        reuse_media_info_cache: false,
    }];
    store
        .create_probe_job("cancelled", "scan", "media", None, "scope", &spec)
        .unwrap();

    let (job, changed, all_done) = store
        .cancel_probe_unit("cancelled", "missing-ledger", "file_deleted")
        .unwrap();

    assert!(changed);
    assert!(all_done);
    assert_eq!(job.status, "cancelled");
    assert_eq!(
        store.get_probe_job("cancelled").unwrap().unwrap().status,
        "cancelled"
    );
}
#[test]
fn transitions_reconcile_and_reject_late_messages() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path()).unwrap();
    let specs = ["success", "partial", "failed", "cancelled"].map(|ledger_id| ProbeJobUnitSpec {
        ledger_id,
        kind: "movie",
        force_fingerprint: false,
        reuse_fingerprint_cache: false,
        overwrite_markers: false,
        reuse_media_info_cache: false,
    });
    store
        .create_probe_job("job", "scan", "media", None, "scope", &specs)
        .unwrap();
    store
        .finish_probe_unit_with_status("job", "success", "succeeded", None, None)
        .unwrap();
    store
        .finish_probe_unit_with_status("job", "partial", "partial", None, None)
        .unwrap();
    store
        .finish_probe_unit_with_status("job", "failed", "failed", None, Some("failure"))
        .unwrap();
    store.cancel_probe_job("job", "cancelled").unwrap();
    let before = store.get_probe_job("job").unwrap().unwrap();
    let late = store
        .finish_probe_unit_with_status("job", "cancelled", "succeeded", None, None)
        .unwrap();
    assert!(!late.1);
    assert_eq!(late.0.status, "cancelled");
    assert_eq!(
        store.get_probe_job("job").unwrap().unwrap().completed,
        before.completed
    );
    let library_path = store
        .db_paths()
        .into_iter()
        .find(|path| path.ends_with("library.db"))
        .unwrap();
    let connection = rusqlite::Connection::open(library_path).unwrap();
    connection
        .execute(
            "UPDATE probe_jobs SET completed=0, succeeded=0, failed=0, partial=0 WHERE id='job'",
            [],
        )
        .unwrap();
    drop(connection);
    let reconciled = store.reconcile_probe_job_counts("job").unwrap();
    assert_eq!(
        (
            reconciled.completed,
            reconciled.succeeded,
            reconciled.failed,
            reconciled.partial
        ),
        (4, 1, 1, 1)
    );
    assert_eq!(reconciled.status, "cancelled");
}
#[test]
fn public_reconciliation_repairs_corrupted_counts() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path()).unwrap();
    let specs = ["one", "two"].map(|ledger_id| ProbeJobUnitSpec {
        ledger_id,
        kind: "movie",
        force_fingerprint: false,
        reuse_fingerprint_cache: false,
        overwrite_markers: false,
        reuse_media_info_cache: false,
    });
    store
        .create_probe_job("repair", "scan", "media", None, "repair", &specs)
        .unwrap();
    store
        .finish_probe_unit_with_status("repair", "one", "partial", None, None)
        .unwrap();
    let library_path = store
        .db_paths()
        .into_iter()
        .find(|path| path.ends_with("library.db"))
        .unwrap();
    let connection = rusqlite::Connection::open(library_path).unwrap();
    connection
        .execute(
            "UPDATE probe_jobs SET completed=0, succeeded=0, failed=0, partial=0 WHERE id='repair'",
            [],
        )
        .unwrap();
    drop(connection);
    let repaired = store.reconcile_probe_job_counts("repair").unwrap();
    assert_eq!(
        (
            repaired.completed,
            repaired.succeeded,
            repaired.failed,
            repaired.partial
        ),
        (1, 0, 0, 1)
    );
    assert_eq!(repaired.status, "running");
}

#[test]
fn startup_recovery_reconciles_active_job_counts_once() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path()).unwrap();
    let specs = ["done", "pending"].map(|ledger_id| ProbeJobUnitSpec {
        ledger_id,
        kind: "movie",
        force_fingerprint: false,
        reuse_fingerprint_cache: false,
        overwrite_markers: false,
        reuse_media_info_cache: false,
    });
    store
        .create_probe_job("recover", "scan", "media", None, "recover", &specs)
        .unwrap();
    store
        .finish_probe_unit_with_status("recover", "done", "partial", None, None)
        .unwrap();
    let library_path = store
        .db_paths()
        .into_iter()
        .find(|path| path.ends_with("library.db"))
        .unwrap();
    let connection = rusqlite::Connection::open(library_path).unwrap();
    connection
        .execute(
            "UPDATE probe_jobs SET completed=0, partial=0 WHERE id='recover'",
            [],
        )
        .unwrap();
    drop(connection);
    let recovered = store.recover_probe_jobs().unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!((recovered[0].0.completed, recovered[0].0.partial), (1, 1));
    assert_eq!(
        recovered[0]
            .1
            .iter()
            .find(|unit| unit.ledger_id == "done")
            .unwrap()
            .status,
        "partial"
    );
}

/// 台账行被删除后，退役的 `partial` 单元不得再计入任务计数。
#[test]
fn retiring_a_partial_unit_keeps_the_job_counters_honest() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path()).unwrap();
    let media = domain::Media {
        id: domain::MediaId::new(),
        kind: domain::MediaKind::Movie,
        title: "Target".into(),
        year: None,
        original_title: None,
        aliases: Vec::new(),
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    };
    store.insert_media(&media).unwrap();
    let library = store
        .create_library(
            domain::MediaKind::Movie,
            "Probe",
            &["/library"],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    store
        .set_library_intro_settings(&library.id, true, true)
        .unwrap();
    let rows = ["a", "b"].map(|suffix| FixtureFile {
        file_id: Some(domain::LedgerId::new()),
        media_id: media.id,
        path: format!("/library/{suffix}.mkv"),
        season: None,
        episode: None,
        resolution: None,
        codec: None,
        hdr: None,
        quality_source: domain::QualitySource::Probe,
        confidence: domain::Confidence::High,
        filter_score: None,
        ..Default::default()
    });
    for row in &rows {
        store::test_support::publish_fixture_file(&store, row).unwrap();
    }
    let ids: Vec<String> = rows
        .iter()
        .map(|row| row.file_id.expect("fixture file id").to_string())
        .collect();
    let specs: Vec<_> = ids
        .iter()
        .map(|ledger_id| ProbeJobUnitSpec {
            ledger_id,
            kind: "movie",
            force_fingerprint: false,
            reuse_fingerprint_cache: false,
            overwrite_markers: false,
            reuse_media_info_cache: false,
        })
        .collect();
    store
        .create_probe_job("job", "scan", "media", None, "scope", &specs)
        .unwrap();
    let (job, changed, _, _) = store
        .finish_probe_unit_with_status_and_vm_steps("job", &ids[0], "partial", None, None)
        .unwrap();
    assert!(changed);
    assert_eq!(job.partial, 1);

    // 台账行消失 -> 该单元退役，任务仍在跑。
    store.delete_ledger_path(&rows[0].path).unwrap();

    let (job, changed, _, _) = store
        .finish_probe_unit_with_status_and_vm_steps("job", &ids[1], "succeeded", None, None)
        .unwrap();
    assert!(changed);
    assert_eq!(
        job.partial, 0,
        "retired partial unit must stop being counted"
    );
    assert_eq!(
        (job.total, job.completed, job.succeeded, job.failed),
        (1, 1, 1, 0)
    );
    assert_eq!(job.status, "succeeded");
    assert_eq!(job.succeeded + job.failed + job.partial, job.completed);
}

#[test]
fn review_68_idle_reconciliation() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path()).unwrap();
    let (jobs, stats) = store.with_stats(store::stats::StatsScope::Library, || {
        store.reconcile_terminal_marker_refresh_jobs(64).unwrap()
    });
    assert!(jobs.is_empty());
    assert_eq!(stats.covered_owned_write_tx_count, 0, "empty refresh queue");
}

#[test]
fn review_68_marker_cost() {
    let run = |n: usize, kind: &str| {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path()).unwrap();
        store.relax_sync_for_scale_seed();
        let ids: Vec<_> = (0..n).map(|i| format!("file-{i}")).collect();
        let specs: Vec<_> = ids
            .iter()
            .map(|id| ProbeJobUnitSpec {
                ledger_id: id,
                kind: "tv",
                force_fingerprint: true,
                reuse_fingerprint_cache: true,
                overwrite_markers: true,
                reuse_media_info_cache: true,
            })
            .collect();
        assert!(
            store
                .create_probe_job("job", "scan", "series", Some(1), "season", &specs)
                .unwrap()
        );
        if kind == "marker_refresh" {
            let seed = rusqlite::Connection::open(store.data_dir().join("library.db")).unwrap();
            seed.execute_batch(
                "BEGIN;
                 UPDATE probe_jobs SET kind='marker_refresh' WHERE id='job';
                 UPDATE probe_job_units SET stage='fingerprint' WHERE job_id='job';
                 COMMIT;",
            )
            .unwrap();
        }
        let (_, stats) = store.with_stats(store::stats::StatsScope::Library, || {
            for id in &ids {
                let (_, accepted, _) = store
                    .finish_probe_unit_with_status(
                        "job",
                        id,
                        "succeeded",
                        Some("no_audio_track"),
                        Some("no_audio_track"),
                    )
                    .unwrap();
                assert!(accepted);
            }
        });
        let job = store.get_probe_job("job").unwrap().unwrap();
        assert_eq!(job.completed, n);
        assert_eq!(job.status, "succeeded");
        stats.vm_steps
    };
    let control = (run(100, "scan"), run(1000, "scan"));
    let marker = (run(100, "marker_refresh"), run(1000, "marker_refresh"));
    assert!(
        control.0 > 0 && control.1 <= control.0 * 15,
        "scan={control:?}"
    );
    assert!(
        marker.1 <= marker.0 * 15,
        "marker={marker:?}, scan={control:?}"
    );
}

#[test]
fn review_68_reconciliation_controls() {
    // 1. Holding Library writer must not block idle reconciliation (read-only fast path).
    let temp = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(Store::open(temp.path()).unwrap());
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (rel_tx, rel_rx) = std::sync::mpsc::channel();
    let s_bg = store.clone();
    let holder = std::thread::spawn(move || {
        s_bg.with_writer(store::Db::Library, |_| {
            held_tx.send(()).unwrap();
            let _ = rel_rx.recv_timeout(std::time::Duration::from_secs(5));
            Ok(())
        })
    });
    held_rx
        .recv_timeout(std::time::Duration::from_secs(3))
        .unwrap();
    let (jobs, stats) = store.with_stats(store::stats::StatsScope::Library, || {
        store.reconcile_terminal_marker_refresh_jobs(64).unwrap()
    });
    assert!(jobs.is_empty());
    assert_eq!(stats.covered_owned_write_tx_count, 0);
    rel_tx.send(()).unwrap();
    holder.join().unwrap().unwrap();

    // 2. 65 normal waiting-audio jobs must not starve a 66th silent no_audio_track job.
    let db = rusqlite::Connection::open(store.data_dir().join("library.db")).unwrap();
    db.execute_batch("BEGIN;").unwrap();
    for i in 0..65 {
        let jid = format!("wait-{i:03}");
        let fid = format!("f-wait-{i:03}");
        db.execute(
            "INSERT INTO probe_jobs(id, kind, media_id, season, scope_key, status, total, completed, succeeded, failed, partial, created_at_ms)
             VALUES (?1, 'marker_refresh', 'm1', 1, ?2, 'running', 1, 1, 1, 0, 0, ?3)",
            rusqlite::params![jid, format!("sc:{jid}"), 1000 + i],
        )
        .unwrap();
        db.execute(
            "INSERT INTO probe_job_units(job_id, file_id, kind, stage, status)
             VALUES (?1, ?2, 'tv', 'fingerprint', 'succeeded')",
            rusqlite::params![jid, fid],
        )
        .unwrap();
    }
    db.execute(
        "INSERT INTO probe_jobs(id, kind, media_id, season, scope_key, status, total, completed, succeeded, failed, partial, created_at_ms)
         VALUES ('silent-66', 'marker_refresh', 'm1', 1, 'sc:silent-66', 'running', 1, 1, 1, 0, 0, 2000)",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO probe_job_units(job_id, file_id, kind, stage, status, error)
         VALUES ('silent-66', 'f-silent-66', 'tv', 'fingerprint', 'succeeded', 'no_audio_track')",
        [],
    )
    .unwrap();
    db.execute_batch("COMMIT;").unwrap();
    drop(db);

    let finalized = store.reconcile_terminal_marker_refresh_jobs(64).unwrap();
    assert_eq!(finalized.len(), 1);
    assert_eq!(finalized[0].id, "silent-66");
    assert_eq!(finalized[0].status, "succeeded");
    let finished_at = finalized[0].finished_at_ms;
    // Double reconciliation is idle (0 write tx) and preserves finished_at_ms.
    let (again, stats2) = store.with_stats(store::stats::StatsScope::Library, || {
        store.reconcile_terminal_marker_refresh_jobs(64).unwrap()
    });
    assert!(again.is_empty());
    assert_eq!(stats2.covered_owned_write_tx_count, 0);
    assert_eq!(
        store
            .get_probe_job("silent-66")
            .unwrap()
            .unwrap()
            .finished_at_ms,
        finished_at
    );
}
