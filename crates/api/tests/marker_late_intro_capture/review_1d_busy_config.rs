use super::*;

fn occupy_meta_only(s: &support::ProbeScenario, id: &str) {
    s.manager.pause_background();
    let unit = store::ProbeJobUnitSpec {
        ledger_id: id,
        kind: "tv",
        force_fingerprint: false,
        reuse_fingerprint_cache: true,
        overwrite_markers: false,
        reuse_media_info_cache: true,
    };
    let scope = format!("ledger:{id}");
    let media = s.media_id.to_string();
    assert!(
        s.store
            .create_probe_job("meta-only", "media_probe", &media, Some(1), &scope, &[unit])
            .unwrap()
    );
}

fn release_meta_only(s: &support::ProbeScenario, id: &str) {
    s.store
        .start_probe_unit("meta-only", id, store::ProbeDispatchStage::Metadata)
        .unwrap();
    s.store
        .finish_probe_unit("meta-only", id, true, None)
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_1d_busy() {
    let (s, _engine, key, _, _) = exhaust_intro_to_four("first_io").await;
    let id = &key.ledger_id;
    s.set_time_ms(
        s.store
            .get_probe_stage(&key)
            .unwrap()
            .unwrap()
            .next_retry_at_ms
            .unwrap()
            + 1000,
    );
    occupy_meta_only(&s, id);
    assert_eq!(s.dispatch_due(), 0);
    let snapshot = s.store.get_probe_stage(&key).unwrap().unwrap();
    release_meta_only(&s, id);
    let n = s.dispatch_due();
    s.manager.shutdown_workers().await.unwrap();
    assert_eq!(n, 1, "{snapshot:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_1d_busy_restart() {
    let (mut s, engine, key, _, _) = exhaust_intro_to_four("first_io").await;
    let id = key.ledger_id.clone();
    s.set_time_ms(
        s.store
            .get_probe_stage(&key)
            .unwrap()
            .unwrap()
            .next_retry_at_ms
            .unwrap()
            + 1000,
    );
    occupy_meta_only(&s, &id);
    assert_eq!(s.dispatch_due(), 0);
    release_meta_only(&s, &id);
    engine.requests.lock().unwrap().clear();
    reopen_with_late(&mut s, &engine).await;
    let n = s.dispatch_due();
    assert_eq!(n, 1);
    let jid = s.store.latest_probe_job_for_ledger(&id).unwrap().unwrap();
    wait_job_idle(&s, &jid).await;
    assert_eq!(s.dispatch_due(), 0);
    let reqs = engine.requests.lock().unwrap().clone();
    s.manager.shutdown_workers().await.unwrap();
    let intro_reads = reqs.iter().filter(|(_, w)| w.end_ms <= 600_000).count();
    let outro_reads = reqs
        .iter()
        .filter(|(_, w)| w.start_ms == 2_220_000 && w.end_ms == 2_400_000)
        .count();
    assert_eq!((intro_reads, outro_reads), (0, 1), "{reqs:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_1d_config() {
    let (mut s, engine, key, due) = setup_failed_second_window("second_io").await;
    reopen_with_late(&mut s, &engine).await;
    s.set_time_ms(due + 1000);
    let db = rusqlite::Connection::open(s.store.data_dir().join("library.db")).unwrap();
    let saved = s.store.raw_scrape_settings().unwrap();
    db.execute("DELETE FROM scrape_settings", []).unwrap();
    assert!(s.store.raw_scrape_settings().is_err());
    assert_eq!(s.dispatch_due(), 0);
    db.execute(
        "INSERT INTO scrape_settings(singleton,revision,value) VALUES(1,?1,?2)",
        rusqlite::params![saved.revision, saved.value],
    )
    .unwrap();
    assert_eq!(s.store.raw_scrape_settings().unwrap(), saved);
    assert!(s.store.get_probe_stage(&key).unwrap().is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_1d_config_changed() {
    let (mut s, engine, key, due) = setup_failed_second_window("second_io").await;
    reopen_with_late(&mut s, &engine).await;
    let before = s.store.get_probe_stage(&key).unwrap().unwrap();
    let target = before.retry_target.as_ref().unwrap().clone();
    s.set_time_ms(due + 1000);
    let db = rusqlite::Connection::open(s.store.data_dir().join("library.db")).unwrap();
    let saved = s.store.raw_scrape_settings().unwrap();
    db.execute("DELETE FROM scrape_settings", []).unwrap();
    assert_eq!(s.dispatch_due(), 0);
    db.execute(
        "INSERT INTO scrape_settings(singleton,revision,value) VALUES(1,?1,?2)",
        rusqlite::params![saved.revision, saved.value],
    )
    .unwrap();
    drop(db);
    let after = s.store.get_probe_stage(&key).unwrap().unwrap();
    assert_eq!(after.retry_target, before.retry_target);
    engine.requests.lock().unwrap().clear();
    *engine.fault.lock().unwrap() = None;
    assert!(s.dispatch_due() >= 1);
    let jid = s
        .store
        .latest_probe_job_for_ledger(&key.ledger_id)
        .unwrap()
        .unwrap();
    wait_job_idle(&s, &jid).await;
    let reqs = engine.requests.lock().unwrap().clone();
    assert!(
        reqs.iter()
            .any(|(_, w)| w.start_ms == target.window_start_ms && w.end_ms == target.window_end_ms),
        "{reqs:?}"
    );
    let (mut s2, engine2, old_key, due2) = setup_failed_second_window("second_io").await;
    reopen_with_late(&mut s2, &engine2).await;
    s2.store
        .save_raw_scrape_settings(
            r#"{"fingerprint_sampling_mode":"full_window","fingerprint_duration_secs":180}"#,
        )
        .unwrap();
    s2.set_time_ms(due2 + 1000);
    assert_eq!(s2.dispatch_due(), 0);
    assert!(s2.store.get_probe_stage(&old_key).unwrap().is_none());
    s.manager.shutdown_workers().await.unwrap();
    s2.manager.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_b0_metadata() {
    use api::probe_manager::policy::{ProbeRequestOrigin, ProbeRequestResult};
    let (s, _engine) = scenario(1, 330_000, 410_000, None).await;
    let row = &s.ledgers[0];
    let id = row.file.file_id.to_string();
    s.store.delete_file_meta_by_ledger_id(&id).unwrap();
    assert!(s.store.get_file_meta(&id).unwrap().is_none());
    let db = rusqlite::Connection::open(s.store.data_dir().join("library.db")).unwrap();
    db.execute("DELETE FROM scrape_settings", []).unwrap();
    assert!(s.store.raw_scrape_settings().is_err());
    let result = s
        .manager
        .request_probe(row, ProbeRequestOrigin::Detail)
        .unwrap();
    s.manager.shutdown_workers().await.unwrap();
    assert!(
        matches!(result, ProbeRequestResult::Queued { .. }),
        "{result:?}"
    );
}
