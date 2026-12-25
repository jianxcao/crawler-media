use domain::{Confidence, LedgerId, MediaId, QualitySource};
use store::Store;

/// Fixture scan row: a whole-unit file with a release observation and no NFO facts.
fn sample_row(media_id: MediaId, path: &str) -> store::ScannedLedger {
    store::ScannedLedger {
        file_id: LedgerId::new(),
        media_id,
        path: path.to_string(),
        units: vec![domain::UnitKey::WHOLE],
        resolution: None,
        codec: None,
        hdr: None,
        quality_source: QualitySource::Release,
        confidence: Confidence::High,
        filter_score: None,
        source_version: "fixture-v1".into(),
        source_digest: None,
        size_bytes: None,
        created_ns: None,
        modified_ns: None,
        artwork: Default::default(),
        observations: Vec::new(),
    }
}

fn setup(data_dir: &std::path::Path) -> (Store, store::Library, MediaId) {
    let store = Store::open(data_dir).unwrap();
    let lib = store
        .create_library(
            domain::MediaKind::Movie,
            "Movies",
            &["/movies"],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let media = domain::Media {
        id: MediaId::new(),
        kind: domain::MediaKind::Movie,
        title: "Test Movie".to_string(),
        year: Some(2024),
        original_title: None,
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
        aliases: vec![],
    };
    store.insert_media(&media).unwrap();
    (store, lib, media.id)
}

#[test]
fn insert_and_obligation_are_atomic() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let (store, _lib, media_id) = setup(&data_dir);

    let row = sample_row(media_id, "/movies/test.mkv");

    // Add trigger on library.db that fails on obligation insert
    let lib_conn = rusqlite::Connection::open(data_dir.join("library.db")).unwrap();
    lib_conn
        .execute(
            "CREATE TRIGGER fail_ob_insert BEFORE INSERT ON file_probe_obligations
             BEGIN
                 SELECT RAISE(ABORT, 'forced obligation fail');
             END;",
            [],
        )
        .unwrap();

    let res = store.insert_scanned_files(std::slice::from_ref(&row), 1000);
    assert!(res.is_err(), "atomic insert must fail due to trigger");

    // Ledger row must NOT exist because transaction rolled back
    assert!(store.file_coverage_by_id(row.file_id).unwrap().is_none());
}

#[test]
fn ledger_cleanup_removes_obligation_not_user_facts() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, lib, media_id) = setup(&tmp.path().join("data"));

    let row = sample_row(media_id, "/movies/clean.mkv");
    store
        .insert_scanned_files(std::slice::from_ref(&row), 1000)
        .unwrap();

    // Verify obligation exists
    let obs = store.scan_probe_obligations(10).unwrap();
    assert_eq!(obs.len(), 1);
    assert_eq!(obs[0].ledger_id, row.file_id);

    // Delete files via Store::delete_files
    let removed = store
        .delete_files(lib.id.parse().unwrap(), &[row.file_id])
        .unwrap();
    assert_eq!(removed, 1);

    // Ledger and obligation must both be gone
    assert!(store.file_coverage_by_id(row.file_id).unwrap().is_none());
    let obs_after = store.scan_probe_obligations(10).unwrap();
    assert!(
        obs_after.is_empty(),
        "obligation must be deleted on ledger cleanup"
    );
}

#[test]
fn ack_removes_obligation() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, _lib, media_id) = setup(&tmp.path().join("data"));

    let row = sample_row(media_id, "/movies/ack.mkv");
    store
        .insert_scanned_files(std::slice::from_ref(&row), 1000)
        .unwrap();

    let obligations = store.scan_probe_obligations(10).unwrap();
    assert_eq!(obligations.len(), 1);
    assert_eq!(obligations[0].ledger_id, row.file_id);
    assert!(
        store
            .ack_scan_probe_obligation_if_current(&obligations[0])
            .unwrap()
    );
    assert_eq!(store.scan_probe_obligations(10).unwrap().len(), 0);
}

fn setup_tv(data_dir: &std::path::Path) -> (Store, store::Library, MediaId, String) {
    let root = data_dir.parent().unwrap().join("tv");
    std::fs::create_dir_all(&root).unwrap();
    let store = Store::open(data_dir).unwrap();
    let lib = store
        .create_library(
            domain::MediaKind::Tv,
            "TV",
            &[root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    store
        .set_library_intro_settings(&lib.id, true, true)
        .unwrap();
    let media = domain::Media {
        id: MediaId::new(),
        kind: domain::MediaKind::Tv,
        title: "Test Show".to_string(),
        year: Some(2024),
        original_title: None,
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
        aliases: vec![],
    };
    store.insert_media(&media).unwrap();
    (store, lib, media.id, root.to_str().unwrap().to_string())
}

#[test]
fn defer_auto_fingerprint_guards_eligibility_preserves_scan_and_isolates_metadata_queue() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let (store, lib, media_id, root) = setup_tv(&data_dir);
    let p1 = format!("{root}/S01E01.mkv");
    std::fs::write(&p1, b"ep1").unwrap();
    let f1 = store::test_support::publish_fixture_file(
        &store,
        &store::test_support::FixtureFile {
            media_id,
            path: p1.clone(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let row1 = store.file_coverage_by_id(f1.file_id).unwrap().unwrap();
    store
        .arm_scan_probe_obligation(&f1.file_id.to_string(), 4000, "publish")
        .unwrap();
    let scan_ob = store.scan_probe_obligations(10).unwrap().remove(0);
    assert_eq!(scan_ob.reason, "publish");

    // Existing scan obligation must never be overwritten by defer_auto_fingerprint.
    store.defer_auto_fingerprint(&row1, 5000).unwrap();
    let kept = store.scan_probe_obligations(10).unwrap();
    assert_eq!(kept, std::slice::from_ref(&scan_ob));

    let obs = store.auto_fingerprint_obligations(5000, None, 10).unwrap();
    assert_eq!(obs.len(), 1);
    assert_eq!(obs[0].ledger_id, f1.file_id);
    assert!(
        store
            .ack_scan_probe_obligation_if_current(&scan_ob)
            .unwrap()
    );
    assert_eq!(store.probe_queue_summary().unwrap().pending_obligations, 0);
    assert_eq!(store.probe_queue_summary().unwrap().total_pending, 0);
    let cancel = store
        .cancel_queued_probe_work(Some(&lib.id), "clear")
        .unwrap();
    assert_eq!(cancel.cleared_obligations, 0);
    assert_eq!(
        store.auto_fingerprint_obligations(5000, None, 10).unwrap(),
        obs
    );

    // Playback can rearm the same source after dispatch queued its job and
    // before that dispatcher confirms the original request.
    store.defer_auto_fingerprint(&row1, 6000).unwrap();
    assert!(
        !store
            .settle_auto_fingerprint_obligation(&obs[0], None)
            .unwrap()
    );
    let obs = store.auto_fingerprint_obligations(6000, None, 10).unwrap();
    assert_eq!(obs.len(), 1);
    assert_eq!(obs[0].ledger_id, f1.file_id);

    let mut stale = row1.clone();
    stale.file.version.revision += 1;
    assert!(
        store
            .settle_auto_fingerprint_obligation(&obs[0], None)
            .unwrap()
    );
    store.defer_auto_fingerprint(&stale, 7000).unwrap();
    assert!(
        store
            .auto_fingerprint_obligations(7000, None, 10)
            .unwrap()
            .is_empty()
    );
    store
        .set_library_intro_settings(&lib.id, true, false)
        .unwrap();
    store.defer_auto_fingerprint(&row1, 7001).unwrap();
    assert!(
        store
            .auto_fingerprint_obligations(7001, None, 10)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn active_fingerprint_unit_check_excludes_retired_handoff_cancelled_and_metadata_only() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let (store, _lib, media_id, root) = setup_tv(&data_dir);
    let p1 = format!("{root}/S01E01.mkv");
    std::fs::write(&p1, b"ep1").unwrap();
    let f1 = store::test_support::publish_fixture_file(
        &store,
        &store::test_support::FixtureFile {
            media_id,
            path: p1,
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let lid = f1.file_id.to_string();
    let spec = |force: bool| store::ProbeJobUnitSpec {
        ledger_id: &lid,
        kind: "tv",
        force_fingerprint: force,
        reuse_fingerprint_cache: true,
        overwrite_markers: false,
        reuse_media_info_cache: true,
    };

    // Metadata-only media_probe does not count.
    assert!(
        store
            .create_probe_job(
                "meta-only",
                "media_probe",
                &media_id.to_string(),
                Some(1),
                &format!("ledger:{lid}"),
                &[spec(false)],
            )
            .unwrap()
    );
    assert!(
        !store
            .has_active_fingerprint_unit_for_ledger_version(&lid, &f1.version)
            .unwrap()
    );
    store.cancel_probe_job("meta-only", "done").unwrap();

    // Active same-source fingerprint_probe counts.
    assert!(
        store
            .library_write(|db| {
                db.create_probe_job_at_stage(
                    "fp-active",
                    "fingerprint_probe",
                    &media_id.to_string(),
                    Some(1),
                    &format!("ledger:{lid}"),
                    &[spec(true)],
                    store::ProbeDispatchStage::Metadata,
                )
            })
            .unwrap()
    );
    assert!(
        store
            .has_active_fingerprint_unit_for_ledger_version(&lid, &f1.version)
            .unwrap()
    );
    let mut wrong_ver = f1.version.clone();
    wrong_ver.revision += 1;
    assert!(
        !store
            .has_active_fingerprint_unit_for_ledger_version(&lid, &wrong_ver)
            .unwrap()
    );

    // Retired marker target does not count.
    let conn = rusqlite::Connection::open(data_dir.join("library.db")).unwrap();
    conn.execute(
        "UPDATE probe_job_units SET analysis_context_json = '{\"marker_target_retired\":1}' WHERE job_id = 'fp-active'",
        [],
    )
    .unwrap();
    assert!(
        !store
            .has_active_fingerprint_unit_for_ledger_version(&lid, &f1.version)
            .unwrap()
    );

    // Cancelled fingerprint handoff does not count.
    conn.execute(
        "UPDATE probe_job_units SET analysis_context_json = NULL, error = 'fingerprint_handoff_cancelled:user' WHERE job_id = 'fp-active'",
        [],
    )
    .unwrap();
    assert!(
        !store
            .has_active_fingerprint_unit_for_ledger_version(&lid, &f1.version)
            .unwrap()
    );
}
