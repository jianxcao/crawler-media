use std::collections::HashSet;

use crate::{ProbeDispatchStage, ProbeJobUnitSpec, Store};

#[test]
fn cancel_dormant_queued_units_returns_job_and_file_pairs_while_preserving_exempt_and_running() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    for (job_id, file_id) in [
        ("job-dormant", "file-1"),
        ("job-exempt", "file-2"),
        ("job-running", "file-3"),
    ] {
        assert!(
            store
                .create_probe_job(
                    job_id,
                    "media_probe",
                    "media-1",
                    None,
                    &format!("ledger:{file_id}"),
                    &[ProbeJobUnitSpec {
                        ledger_id: file_id,
                        kind: "movie",
                        force_fingerprint: false,
                        reuse_fingerprint_cache: true,
                        overwrite_markers: false,
                        reuse_media_info_cache: true,
                    }],
                )
                .unwrap()
        );
    }
    assert!(
        store
            .start_probe_unit("job-running", "file-3", ProbeDispatchStage::Metadata)
            .unwrap()
    );
    let exempt = HashSet::from(["job-exempt".to_string()]);
    let target_ids = vec![
        "file-1".to_string(),
        "file-2".to_string(),
        "file-3".to_string(),
    ];
    let cancelled = store
        .with_library_write(|db| {
            db.cancel_dormant_queued_units_for_ledgers(&target_ids, &exempt, "superseded")
        })
        .unwrap();
    assert_eq!(
        cancelled,
        vec![("job-dormant".to_string(), "file-1".to_string())]
    );
    assert_eq!(
        store.get_probe_job("job-dormant").unwrap().unwrap().status,
        "cancelled"
    );
    assert!(store.is_probe_unit_active("job-exempt", "file-2").unwrap());
    assert!(store.is_probe_unit_active("job-running", "file-3").unwrap());
}

#[test]
fn with_write_tx_rolls_back_nested_mutations_when_borrowed_inside_library_write() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    assert!(
        store
            .create_probe_job(
                "job-dormant",
                "media_probe",
                "media-1",
                None,
                "ledger:file-1",
                &[ProbeJobUnitSpec {
                    ledger_id: "file-1",
                    kind: "movie",
                    force_fingerprint: false,
                    reuse_fingerprint_cache: true,
                    overwrite_markers: false,
                    reuse_media_info_cache: true,
                }],
            )
            .unwrap()
    );
    let target_ids = vec!["file-1".to_string()];
    let exempt = HashSet::new();
    store
        .library_write(|db| {
            let nested: Result<(), crate::StoreError> =
                db.with_write_tx(std::convert::identity, |db| {
                    let cancelled = db.cancel_dormant_queued_units_for_ledgers(
                        &target_ids,
                        &exempt,
                        "superseded_by_manual_probe",
                    )?;
                    assert_eq!(
                        cancelled,
                        vec![("job-dormant".to_string(), "file-1".to_string())]
                    );
                    Err(crate::StoreError::Invalid("conflict".into()))
                });
            assert!(nested.is_err());
            Ok(())
        })
        .unwrap();
    assert_eq!(
        store.get_probe_job("job-dormant").unwrap().unwrap().status,
        "queued",
        "aborted nested with_write_tx must roll back dormant unit cancellation"
    );
    assert!(store.is_probe_unit_active("job-dormant", "file-1").unwrap());
}

fn seed_cross_lib_marker_refresh(dir: &std::path::Path, store: &Store) -> (String, Vec<String>) {
    use crate::test_support::{FixtureFile, publish_fixture_file};
    use domain::{Media, MediaId, MediaKind};

    let root_a = dir.join("tv-a");
    let root_b = dir.join("tv-b");
    std::fs::create_dir_all(&root_a).unwrap();
    std::fs::create_dir_all(&root_b).unwrap();
    store
        .create_library(
            MediaKind::Tv,
            "TV-A",
            &[root_a.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let lib_b = store
        .create_library(
            MediaKind::Tv,
            "TV-B",
            &[root_b.to_str().unwrap()],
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
            title: "Refresh Cancel Show".into(),
            year: Some(2026),
            original_title: None,
            aliases: Vec::new(),
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();
    let ids: Vec<String> = [(1, &root_a), (2, &root_a), (3, &root_b)]
        .into_iter()
        .map(|(ep, root)| {
            let p = root.join(format!("S01E{ep:02}.mkv"));
            std::fs::write(&p, b"tv").unwrap();
            publish_fixture_file(
                store,
                &FixtureFile {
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
    let specs: Vec<_> = ids
        .iter()
        .map(|lid| ProbeJobUnitSpec {
            ledger_id: lid,
            kind: "tv",
            force_fingerprint: true,
            reuse_fingerprint_cache: false,
            overwrite_markers: true,
            reuse_media_info_cache: false,
        })
        .collect();
    assert!(
        store
            .create_probe_job(
                "refresh-cross-lib",
                "marker_refresh",
                &media_id.to_string(),
                Some(1),
                "marker:cross-lib",
                &specs,
            )
            .unwrap()
    );
    (lib_b.id, ids)
}

#[test]
fn cancel_queued_probe_work_ignores_marker_refresh_and_counts_queues_independently() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let (lib_b_id, ids) = seed_cross_lib_marker_refresh(dir.path(), &store);

    let meta_summary = store.probe_queue_summary().unwrap();
    assert_eq!(
        meta_summary.total_pending, 0,
        "marker_refresh 不应计入媒体信息队列"
    );
    let fp_counts = store.fingerprint_queue_counts().unwrap();
    assert_eq!(fp_counts.queued_fingerprint, 3);
    assert_eq!(fp_counts.total_pending, 3);
    assert_eq!(fp_counts.libraries.len(), 2);

    let summary = store
        .library_write(|db| db.cancel_queued_probe_work(Some(&lib_b_id), "manual_cancel"))
        .unwrap();
    assert_eq!(
        summary.cancelled_units, 0,
        "清空媒体信息队列不得取消独立的片头片尾任务"
    );
    let job = store.get_probe_job("refresh-cross-lib").unwrap().unwrap();
    assert_eq!(job.status, "queued");
    assert!(
        store
            .active_probe_unit_for_ledger(&ids[2])
            .unwrap()
            .is_some()
    );
}
