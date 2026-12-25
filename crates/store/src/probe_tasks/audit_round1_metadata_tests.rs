use super::*;

#[test]
fn metadata_blocks_but_does_not_supersede_analysis() {
    for succeeded in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let store = Store::open(&data).unwrap();
        let (media, files) = seed_blocked_deferred(dir.path(), &store, false);
        let mut spec = fp_spec(&files[0], true);
        spec.force_fingerprint = false;
        spec.overwrite_markers = false;
        spec.reuse_media_info_cache = false;
        let id = "ep1-info";
        assert!(
            store
                .create_probe_job(
                    id,
                    "media_probe",
                    &media.to_string(),
                    Some(1),
                    &format!("ledger:{}", files[0]),
                    &[spec],
                )
                .unwrap()
        );
        // While metadata job is active, sibling cancel must not requeue concurrently.
        store
            .cancel_fingerprint_probe_work(
                &FingerprintCancelScope {
                    file_id: Some(files[1].clone()),
                    ..Default::default()
                },
                "manual_cancel",
            )
            .unwrap();
        assert!(
            store
                .requeue_all_ready_deferred_seasons()
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .start_probe_unit(id, &files[0], ProbeDispatchStage::Metadata)
                .unwrap()
        );
        assert!(
            store
                .finish_probe_unit(
                    id,
                    &files[0],
                    succeeded,
                    (!succeeded).then_some("metadata unavailable"),
                )
                .unwrap()
                .1
        );
        drop(store);
        let store = Store::open(&data).unwrap();
        assert_eq!(
            store.requeue_all_ready_deferred_seasons().unwrap(),
            [(media, 1)],
            "succeeded={succeeded}"
        );
        assert!(
            store
                .requeue_all_ready_deferred_seasons()
                .unwrap()
                .is_empty(),
            "must recover exactly once"
        );
    }
}

#[test]
fn deferred_metadata_cancel_and_recapture_supersede_and_delete() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let (media, files) = seed_blocked_deferred(dir.path(), &store, false);
    let mut meta = fp_spec(&files[0], true);
    meta.force_fingerprint = false;
    meta.overwrite_markers = false;
    meta.reuse_media_info_cache = false;
    assert!(
        store
            .create_probe_job(
                "ep1-meta",
                "media_probe",
                &media.to_string(),
                Some(1),
                &format!("ledger:{}", files[0]),
                &[meta],
            )
            .unwrap()
    );
    assert!(
        store
            .start_probe_unit("ep1-meta", &files[0], ProbeDispatchStage::Metadata)
            .unwrap()
    );
    assert!(
        store
            .finish_probe_unit("ep1-meta", &files[0], true, None)
            .unwrap()
            .1
    );
    // Cancelling ep1's deferred analysis after a pure media_probe must still clear it.
    store
        .cancel_fingerprint_probe_work(
            &FingerprintCancelScope {
                file_id: Some(files[0].clone()),
                ..Default::default()
            },
            "cancel_ep1",
        )
        .unwrap();
    store
        .cancel_fingerprint_probe_work(
            &FingerprintCancelScope {
                file_id: Some(files[1].clone()),
                ..Default::default()
            },
            "cancel_ep2",
        )
        .unwrap();
    assert!(
        store
            .requeue_all_ready_deferred_seasons()
            .unwrap()
            .is_empty()
    );

    // Real recapture supersedes deferred analysis; library removal never resurrects.
    let dir2 = tempfile::tempdir().unwrap();
    let store2 = Store::open(dir2.path().join("data")).unwrap();
    let (media2, files2) = seed_blocked_deferred(dir2.path(), &store2, false);
    assert!(
        store2
            .create_probe_job(
                "ep1-recap",
                "fingerprint_probe",
                &media2.to_string(),
                Some(1),
                &format!("ledger:{}", files2[0]),
                &[fp_spec(&files2[0], false)],
            )
            .unwrap()
    );
    assert!(
        store2
            .start_probe_unit("ep1-recap", &files2[0], ProbeDispatchStage::Fingerprint)
            .unwrap()
    );
    assert!(
        store2
            .finish_probe_unit("ep1-recap", &files2[0], false, Some("fail"))
            .unwrap()
            .1
    );
    store2
        .cancel_fingerprint_probe_work(
            &FingerprintCancelScope {
                file_id: Some(files2[1].clone()),
                ..Default::default()
            },
            "cancel_ep2",
        )
        .unwrap();
    assert!(
        store2
            .requeue_all_ready_deferred_seasons()
            .unwrap()
            .is_empty()
    );
}
