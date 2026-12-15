//! The adaptive-capture wakeup runs even when no analysis key is pending.
//! Check its actual reader/writer SQL rather than an approximation of the query.
use super::measure::{Work, measure};
use store::{Store, stats::StatsScope};

fn idle_work(count: i64) -> Work {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    store.relax_sync_for_scale_seed();
    let conn = rusqlite::Connection::open(dir.path().join("library.db")).unwrap();
    let media = domain::MediaId::new().to_string();
    let tx = conn.unchecked_transaction().unwrap();
    tx.execute(
        "INSERT INTO media(media_id,kind,title,identity_state) VALUES(?1,'tv','Scale','confirmed')",
        [&media],
    )
    .unwrap();
    tx.execute(
        "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<?1)
         INSERT INTO library_files(file_id,library_id,root_id,media_id,kind,path_key,
            display_path,presence_state,publication_state,file_revision,source_version,
            quality_source,confidence)
         SELECT printf('ep-%08d',n),l.library_id,r.root_id,?2,'tv',r.path_key||'/'||n,
            r.display_path||'/'||n,'present','published',1,'source','probe','high'
         FROM seq CROSS JOIN libraries l JOIN library_roots r USING(library_id)
         WHERE l.kind='tv' AND l.is_default=1",
        rusqlite::params![count, media],
    )
    .unwrap();
    tx.execute_batch(
        r#"INSERT INTO library_file_units(file_id,library_id,media_id,season,episode)
           SELECT file_id,library_id,media_id,1,rowid FROM library_files;
           INSERT INTO probe_jobs(id,kind,media_id,season,scope_key,status,total,completed,succeeded,created_at_ms)
           SELECT file_id,'fingerprint_probe',media_id,1,'ledger:'||file_id,'succeeded',1,1,1,1 FROM library_files;
           INSERT INTO probe_job_units(job_id,file_id,kind,stage,status,overwrite_markers,
              file_revision,source_version,sampling_plan_json,analysis_context_json,detection_outcome_json)
           SELECT file_id,file_id,'tv','analysis','succeeded',1,file_revision,source_version,
              '{"searches":[{"deferred_for_siblings":false}]}','{}','{"status":"uncertain"}'
              FROM library_files;"#,
    ).unwrap();
    assert_eq!(
        tx.query_row("SELECT count(*) FROM probe_job_units", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        count
    );
    tx.commit().unwrap();
    let work = measure(&store, "idle adaptive capture", 1, 2, || {
        let (woken, stats) = store.with_stats(StatsScope::Library, || {
            store.requeue_all_ready_deferred_seasons().unwrap()
        });
        assert!(woken.is_empty());
        assert!(stats.vm_steps > 0);
        assert_eq!(stats.covered_owned_write_tx_count, 0);
        Work::from_stats(&stats)
    })
    .work;
    assert_deferred_hit(&store, &conn, &media, &format!("ep-{count:08}"));
    work
}

// The same large fixture must still find and consume a real obligation.
fn assert_deferred_hit(store: &Store, db: &rusqlite::Connection, media: &str, file: &str) {
    let spec = store::ProbeJobUnitSpec {
        ledger_id: file,
        kind: "tv",
        force_fingerprint: true,
        reuse_fingerprint_cache: true,
        overwrite_markers: true,
        reuse_media_info_cache: true,
    };
    assert!(
        store
            .create_probe_job(
                "pending",
                "fingerprint_probe",
                media,
                Some(1),
                &format!("ledger:{file}"),
                &[spec]
            )
            .unwrap()
    );
    db.execute(
        "UPDATE probe_job_units SET stage='analysis', analysis_context_json='{}'
         WHERE job_id='pending'",
        [],
    )
    .unwrap();
    assert!(
        store
            .put_probe_sampling_plan(
                "pending",
                file,
                r#"{"searches":[{"deferred_for_siblings":true}]}"#
            )
            .unwrap()
    );
    assert!(
        store
            .put_probe_detection_outcome("pending", file, r#"{"status":"uncertain"}"#)
            .unwrap()
    );
    assert!(
        store
            .finish_probe_unit("pending", file, true, None)
            .unwrap()
            .1
    );
    assert_eq!(
        store.requeue_all_ready_deferred_seasons().unwrap(),
        [(media.parse().unwrap(), 1)]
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
fn round31_deferred_idle() {
    let small = idle_work(100);
    let large = idle_work(10_000);
    eprintln!("100: {small:?}; 10000: {large:?}");
    assert!(large.vm_steps.unwrap() <= small.vm_steps.unwrap() * 2 + 1000);
    assert_eq!(large.fullscan_steps, Some(0));
}
