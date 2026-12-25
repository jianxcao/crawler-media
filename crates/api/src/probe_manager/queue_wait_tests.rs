fn seed_wait_fixture(
    filename: &str,
) -> (
    tempfile::TempDir,
    Arc<Store>,
    Arc<ProbeManager>,
    domain::FileCoverage,
) {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
    let root = tmp.path().join("movies");
    std::fs::create_dir_all(&root).unwrap();
    store
        .create_library(
            MediaKind::Movie,
            "Movies",
            &[root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let media_id = MediaId::new();
    store
        .insert_media(&domain::Media {
            id: media_id,
            kind: MediaKind::Movie,
            title: "Wait Fixture".into(),
            year: None,
            original_title: None,
            aliases: vec![],
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();
    let path = root.join(filename);
    std::fs::write(&path, b"fixture").unwrap();
    let mut row =
        super::super::test_support::coverage(media_id, &path.to_string_lossy(), None, None);
    super::super::test_support::publish_into(&store, &mut row);
    let manager = Arc::new(ProbeManager::new(store.clone()).unwrap());
    manager.workers_started.store(true, Ordering::Release);
    (tmp, store, manager, row)
}

fn plain_movie_unit(row: &domain::FileCoverage) -> ProbeUnit {
    ProbeUnit {
        row: row.clone(),
        kind: MediaKind::Movie,
        force_fingerprint: false,
        reuse_fingerprint_cache: true,
        overwrite_markers: false,
        reuse_media_info_cache: true,
        marker_refresh_id: None,
        job_id: None,
    }
}

#[tokio::test]
async fn wait_for_playback_metadata_wakes_immediately_on_cancel_ledger_work() {
    let (_tmp, store, manager, row) = seed_wait_fixture("cancel.mkv");
    let ledger_id = row.file.file_id.to_string();
    assert!(manager.enqueue(plain_movie_unit(&row)));
    let waiter_mgr = manager.clone();
    let waiter_lid = ledger_id.clone();
    let waiter_path = row.file.path.clone();
    let started = std::time::Instant::now();
    let waiter = tokio::spawn(async move {
        waiter_mgr
            .wait_for_playback_metadata(&waiter_lid, &waiter_path, Duration::from_secs(4))
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    manager
        .cancel_ledger_work(std::slice::from_ref(&ledger_id), "test_cancel")
        .unwrap();
    let result = tokio::time::timeout(Duration::from_millis(500), waiter)
        .await
        .expect("cancel_ledger_work must wake playback metadata wait promptly")
        .unwrap();
    assert!(!result);
    assert!(started.elapsed() < Duration::from_millis(500));
    assert!(
        store
            .active_probe_unit_for_ledger(&ledger_id)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn wait_for_playback_metadata_wakes_immediately_on_pause_background() {
    let (_tmp, _store, manager, row) = seed_wait_fixture("pause.mkv");
    let ledger_id = row.file.file_id.to_string();
    assert!(manager.enqueue(plain_movie_unit(&row)));
    let waiter_mgr = manager.clone();
    let waiter_lid = ledger_id.clone();
    let waiter_path = row.file.path.clone();
    let started = std::time::Instant::now();
    let waiter = tokio::spawn(async move {
        waiter_mgr
            .wait_for_playback_metadata(&waiter_lid, &waiter_path, Duration::from_secs(4))
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    manager.pause_background();
    let result = tokio::time::timeout(Duration::from_millis(500), waiter)
        .await
        .expect("pause_background must wake playback metadata wait promptly")
        .unwrap();
    assert!(!result);
    assert!(started.elapsed() < Duration::from_millis(500));
}

#[tokio::test]
async fn wait_for_playback_metadata_wakes_immediately_on_remote_reads_pause() {
    let (_tmp, _store, manager, row) = seed_wait_fixture("remote.strm");
    let ledger_id = row.file.file_id.to_string();
    assert!(manager.enqueue(plain_movie_unit(&row)));
    let waiter_mgr = manager.clone();
    let waiter_lid = ledger_id.clone();
    let waiter_path = row.file.path.clone();
    let started = std::time::Instant::now();
    let waiter = tokio::spawn(async move {
        waiter_mgr
            .wait_for_playback_metadata(&waiter_lid, &waiter_path, Duration::from_secs(4))
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    manager.apply_remote_reads_pause(true);
    let result = tokio::time::timeout(Duration::from_millis(500), waiter)
        .await
        .expect("apply_remote_reads_pause(true) must wake playback metadata wait promptly")
        .unwrap();
    manager.apply_remote_reads_pause(false);
    assert!(!result);
    assert!(started.elapsed() < Duration::from_millis(500));
}

#[tokio::test]
async fn wait_for_playback_metadata_wakes_immediately_on_purge_cancelled_seen() {
    let (_tmp, store, manager, row) = seed_wait_fixture("purge.mkv");
    let ledger_id = row.file.file_id.to_string();
    assert!(manager.enqueue(plain_movie_unit(&row)));
    let waiter_mgr = manager.clone();
    let waiter_lid = ledger_id.clone();
    let waiter_path = row.file.path.clone();
    let started = std::time::Instant::now();
    let waiter = tokio::spawn(async move {
        waiter_mgr
            .wait_for_playback_metadata(&waiter_lid, &waiter_path, Duration::from_secs(4))
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let summary = store
        .cancel_queued_probe_work(None, "manual_cancel")
        .unwrap();
    manager.purge_cancelled_seen(&summary.cancelled_file_ids, false);
    let result = tokio::time::timeout(Duration::from_millis(500), waiter)
        .await
        .expect("purge_cancelled_seen must wake playback metadata wait promptly")
        .unwrap();
    assert!(!result);
    assert!(started.elapsed() < Duration::from_millis(500));
}

#[tokio::test]
async fn wait_for_playback_metadata_wakes_immediately_on_pause_fingerprint_for_marker_unit() {
    let (_tmp, store, manager, row) = seed_wait_fixture("marker-pause.mkv");
    let ledger_id = row.file.file_id.to_string();
    let job_id = "job-marker-pause";
    store
        .create_probe_job(
            job_id,
            "marker_refresh",
            &row.file.media_id.to_string(),
            None,
            &format!("ledger:{ledger_id}"),
            &[store::ProbeJobUnitSpec {
                ledger_id: &ledger_id,
                kind: "movie",
                force_fingerprint: true,
                reuse_fingerprint_cache: true,
                overwrite_markers: true,
                reuse_media_info_cache: true,
            }],
        )
        .unwrap();
    manager.set_seen(ledger_id.clone(), job_id.into());
    let waiter_mgr = manager.clone();
    let waiter_lid = ledger_id.clone();
    let waiter_path = row.file.path.clone();
    let started = std::time::Instant::now();
    let waiter = tokio::spawn(async move {
        waiter_mgr
            .wait_for_playback_metadata_until(
                &waiter_lid,
                &waiter_path,
                tokio::time::Instant::now() + Duration::from_secs(4),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    manager.pause_fingerprint();
    let result = tokio::time::timeout(Duration::from_millis(500), waiter)
        .await
        .expect("pause_fingerprint must wake playback metadata wait for marker_refresh promptly")
        .unwrap();
    assert!(!result);
    assert!(started.elapsed() < Duration::from_millis(500));
}
