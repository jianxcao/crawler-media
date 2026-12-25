use super::*;

fn assert_retained_final_conflict(store: &Store, dl_id: DownloaderId, site_id: SiteId) {
    // 1) RetainedOnly: final reservation for uppercase same hash must return Conflict.
    let acc1 = store
        .accept_download_operation(&AcceptDownloadOperationInput {
            operation_id: "op-r27-re1".into(),
            idempotency_key: "ik-r27-re1".into(),
            source_kind: "boost".into(),
            subscribe_id: None,
            plugin_id: Some("builtin.boost".into()),
            subject: "builtin.boost".into(),
            cause_id: "r27".into(),
            site_id: Some(site_id),
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            enclosure: "https://pt.example/r27-re1.torrent".into(),
            ownership_tag: "tag-r27-re1".into(),
            info_hash: None,
            bytes_digest: None,
            verified_bytes: None,
            request_digest: "req-r27-re1".into(),
            now_utc: 221,
        })
        .unwrap();
    let prov1 = store
        .reserve_boost_provisional(&ReserveBoostProvisionalInput {
            reservation_id: "res-r27-re1".into(),
            operation_id: acc1.operation.operation_id.clone(),
            plugin_id: "builtin.boost".into(),
            quota_key: "pool:main".into(),
            downloader_id: dl_id,
            site_id: Some(site_id),
            info_hash: None,
            estimated_bytes: 4096,
            expires_at: Some(521),
            now_utc: 221,
        })
        .unwrap();
    let err1 = store
        .commit_boost_final_reservation(&CommitBoostFinalInput {
            operation_id: acc1.operation.operation_id.clone(),
            expected_reservation_revision: prov1.revision,
            info_hash: "HASH-R27".into(),
            bytes_digest: "dig-r27".into(),
            verified_bytes: 4096,
            disk_headroom_bytes: u64::MAX,
            disk_observation: store.observe_boost_disk(dl_id).unwrap(),
            budget_bytes: 10_240,
            max_add_per_hour: Some(10),
            max_active: None,
            mark_operation_submitting: true,
            endpoint_fingerprint: None,
            submit_tags: None,
            requested_paused: None,
            now_utc: 222,
        })
        .unwrap_err();
    assert!(
        matches!(err1, StoreError::Plugin(PluginError::Conflict)),
        "RetainedOnly must reject final reservation with Conflict, got {err1:?}"
    );
    store
        .release_boost_reservation(&acc1.operation.operation_id, prov1.revision, 222)
        .unwrap();
}

#[test]
fn round27_retained_boost_hash_blocks_final_reservation_and_upsert() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Store::open(dir.path()).unwrap();
    let dl_id = DownloaderId::new();
    let other_dl = DownloaderId::new();
    let site_id = SiteId::new();
    let tf = seed_boost_task_for_cleanup(
        &store, "op-r27-1", "tf-r27-1", dl_id, site_id, "hash-r27", 4096,
    );
    let plan_meta = r#"{"paths":["/a/x.mkv"],"allowed_roots":["/a"]}"#;
    let ret = store
        .mark_boost_task_retained_with_paths("tf-r27-1", tf.revision, 4096, Some(plan_meta), 220)
        .unwrap();

    assert_retained_final_conflict(&store, dl_id, site_id);

    // Direct upsert (settlement / recovery path) must also refuse overwriting RetainedOnly.
    let upsert_err = store
        .upsert_boost_task_fact(&UpsertBoostTaskFactInput {
            task_fact_id: "tf-r27-new".into(),
            plugin_id: "builtin.boost".into(),
            quota_key: "pool:main".into(),
            downloader_id: dl_id,
            site_id: Some(site_id),
            ownership_tag: "tag-r27-new".into(),
            info_hash: "HASH-R27".into(),
            state: BoostTaskState::Seeding,
            occupied_bytes: 4096,
            retained_bytes: 0,
            hr_active: Some(false),
            hr_until: None,
            hold_until: None,
            free_until: None,
            protection_state: BoostProtectionState::Eligible,
            protection_reason: None,
            observed_at: 223,
            expected_revision: None,
            now_utc: 223,
        })
        .unwrap_err();
    assert!(
        matches!(upsert_err, StoreError::Plugin(PluginError::Conflict)),
        "upsert must not overwrite RetainedOnly: {upsert_err:?}"
    );
    let after_ret = store.get_boost_task_fact("tf-r27-1").unwrap().unwrap();
    assert_eq!(after_ret.retained_bytes, 4096);
    assert_eq!(after_ret.cleanup_plan_json, ret.cleanup_plan_json);

    // 2) CleanupPlanned: also blocks both final reservation and direct upsert.
    let planned = store
        .prepare_boost_cleanup_plan(&PrepareBoostCleanupPlanInput {
            task_fact_id: "tf-r27-1".into(),
            expected_revision: ret.revision,
            cleanup_plan_handle: "plan-r27-1".into(),
            cleanup_plan_json: plan_meta.into(),
            ttl_secs: 600,
            now_utc: 225,
        })
        .unwrap();
    let upsert_planned_err = store
        .upsert_boost_task_fact(&UpsertBoostTaskFactInput {
            task_fact_id: "tf-r27-new2".into(),
            plugin_id: "builtin.boost".into(),
            quota_key: "pool:main".into(),
            downloader_id: dl_id,
            site_id: Some(site_id),
            ownership_tag: "tag-r27-new2".into(),
            info_hash: "hash-r27".into(),
            state: BoostTaskState::Seeding,
            occupied_bytes: 4096,
            retained_bytes: 0,
            hr_active: Some(false),
            hr_until: None,
            hold_until: None,
            free_until: None,
            protection_state: BoostProtectionState::Eligible,
            protection_reason: None,
            observed_at: 226,
            expected_revision: None,
            now_utc: 226,
        })
        .unwrap_err();
    assert!(matches!(
        upsert_planned_err,
        StoreError::Plugin(PluginError::Conflict)
    ));

    // Control: different downloader is unaffected.
    let other = seed_boost_task_for_cleanup(
        &store,
        "op-r27-other",
        "tf-r27-other-dl",
        other_dl,
        site_id,
        "hash-r27",
        4096,
    );
    assert_eq!(other.state, BoostTaskState::Seeding);

    // 3) After cleanup completes -> Cleaned CAN be reused by a new task fact.
    store
        .complete_boost_cleanup("plan-r27-1", planned.revision, 230)
        .unwrap();
    let reused = seed_boost_task_for_cleanup(
        &store,
        "op-r27-reused",
        "tf-r27-reused",
        dl_id,
        site_id,
        "hash-r27",
        4096,
    );
    assert_eq!(reused.task_fact_id, "tf-r27-reused");
    assert_eq!(reused.state, BoostTaskState::Seeding);
}
