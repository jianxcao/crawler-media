use std::sync::atomic::Ordering;

use api::{ApiDownloadService, DownloadOutcome};
use downloader::{
    DiskSpaceStatus, DownloadOpContext, Downloader, FrozenDownloadPlan, MemoryTaskMetrics,
    SubmissionPurpose, TorrentSource,
};
use serde_json::json;
use store::{
    AcceptDownloadOperationInput, BoostProtectionState, BoostTaskState, DownloadOwnershipState,
    DownloadProvenanceKind, RecordDownloadOwnershipInput,
};

use super::support::{
    BRUSH_PLUGIN_ID, BrushEnv, SiteFeedData, make_torrent, save_plugin_cfg, seed_task_with_live,
};

fn with_unknown_disk_reservation() -> (BrushEnv, store::BoostReservationRecord) {
    use super::support::base_support::{
        BOOST_PLUGIN_ID, boost_ctx, boost_plan, install_cm_boost_plugin, save_boost_config,
    };

    let env = BrushEnv::new(4096);
    install_cm_boost_plugin(&env.http.state.store());
    save_boost_config(&env.http.state, json!({"budget_bytes": 20000}));
    env.dl.set_disk(DiskSpaceStatus::Available, Some(12_000));
    env.dl.unknown_on_submit.store(true, Ordering::SeqCst);
    let mut plan = boost_plan(
        env.site_search,
        env.dl_id,
        &env.srv.url("held.torrent"),
        "Held",
    );
    plan.category = Some("boost".into());
    let out = ApiDownloadService::new(env.http.state.clone())
        .submit_sync(plan, boost_ctx("r32-unknown"))
        .unwrap();
    assert!(matches!(out, DownloadOutcome::Unknown { .. }), "{out:?}");
    env.dl.unknown_on_submit.store(false, Ordering::SeqCst);

    // Keep the first hash genuinely unresolved: the plugin worker reconciles
    // outstanding operations before each command, and a definitive absence
    // would legitimately release its reservation.
    let first = env
        .http
        .state
        .store()
        .get_boost_snapshot_for_plugin(BOOST_PLUGIN_ID, &[], &[])
        .unwrap();
    *env.dl.unverifiable_hash.lock().unwrap() =
        Some(first.reservations[0].info_hash.clone().unwrap());
    let env = env.reopen();
    let store = env.http.state.store();
    let held = store
        .get_boost_snapshot_for_plugin(BOOST_PLUGIN_ID, &[], &[])
        .unwrap()
        .reservations;
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].stage, store::BoostReservationStage::UnknownHeld);
    assert_eq!(held[0].reserved_bytes, 4096);
    env.search_provider.feeds.lock().unwrap().insert(
        env.site_search,
        SiteFeedData {
            search_hits: vec![make_torrent(
                env.site_search,
                &env.srv.url("fresh.torrent"),
                "Fresh",
            )],
            ..Default::default()
        },
    );
    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites": [env.site_search],
            "downloader_id": env.dl_id,
            "budget_bytes": 20_000,
            "min_free_disk_bytes": 5_000,
            "dry_run": false,
        }),
    );
    (env, held[0].clone())
}

#[tokio::test]
async fn round32_shared_disk_reservation_survives_restart_and_stays_private() {
    let (env, held) = with_unknown_disk_reservation();
    let store = env.http.state.store();
    let result = env.run_cycle(json!({}), "r32-disk").await;
    assert_eq!(
        store
            .get_boost_reservation_by_operation(&held.operation_id)
            .unwrap(),
        Some(held)
    );
    assert_eq!(result["added"], 0, "{result}");
    assert_eq!(result["skipped_disk"], true, "{result}");
    assert!(env.dl.task_snapshots().unwrap().is_empty());
    let visible = store
        .get_boost_snapshot_for_plugin(BRUSH_PLUGIN_ID, &[], &[])
        .unwrap();
    assert!(visible.reservations.is_empty());
    assert_eq!(visible.reserved_bytes, 0);

    // Exactly 5,000 bytes left: the rejected provisional must not leak.
    env.dl.set_disk(DiskSpaceStatus::Available, Some(13_192));
    let result = env.run_cycle(json!({}), "r32-disk-exact").await;
    assert_eq!(result["added"], 1, "{result}");
    assert_eq!(env.dl.task_snapshots().unwrap().len(), 1);
}

#[tokio::test]
async fn round32_shared_disk_reservation_committed_during_disk_read_is_not_lost() {
    let (env, held) = with_unknown_disk_reservation();
    let store = env.http.state.store();
    let op = store
        .get_download_operation(&held.operation_id)
        .unwrap()
        .unwrap();
    *env.dl.during_disk_probe.lock().unwrap() = Some(Box::new(move || {
        store
            .reconcile_download_operation(&store::ReconcileDownloadOperationInput {
                operation_id: op.operation_id,
                expected_revision: op.revision,
                resolved_state: store::DownloadOperationState::Submitted,
                info_hash: op.info_hash,
                session_id: None,
                task_instance_id: None,
                outcome_code: None,
                error_message: None,
                ownership: None,
                boost_task_fact: None,
                settle_subscribe_pending: false,
                now_utc: api::job_loop::unix_now(),
            })
            .unwrap();
    }));
    let result = env.run_cycle(json!({}), "r32-disk-overlap").await;
    assert_eq!(result["added"], 0, "{result}");
    assert_eq!(result["skipped_disk"], true, "{result}");
    assert!(env.dl.task_snapshots().unwrap().is_empty());
    assert_eq!(
        env.http
            .state
            .store()
            .get_boost_reservation_by_operation(&held.operation_id)
            .unwrap()
            .unwrap()
            .stage,
        store::BoostReservationStage::Committed,
    );
}

#[tokio::test]
async fn min_free_disk_bytes_guard_and_round_reservation_reject_overflowing_torrents() {
    let env = BrushEnv::new(4096);
    let c1 = make_torrent(
        env.site_search,
        &env.srv.url("disk-guard-1.torrent"),
        "DiskGuard.1",
    );
    let c2 = make_torrent(
        env.site_search,
        &env.srv.url("disk-guard-2.torrent"),
        "DiskGuard.2",
    );
    env.search_provider.feeds.lock().unwrap().insert(
        env.site_search,
        SiteFeedData {
            search_hits: vec![c1.clone(), c2],
            ..Default::default()
        },
    );

    // 1) Raw free_bytes (10_000) > verified_bytes (4_096), but 10_000 - 4_096 = 5_904 < 7_000.
    env.dl.set_disk(DiskSpaceStatus::Available, Some(10_000));
    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites": [env.site_search.to_string()],
            "downloader_id": env.dl_id.to_string(),
            "min_free_disk_bytes": 7_000,
            "dry_run": false,
        }),
    );
    let r_breach = env.run_cycle(json!({}), "disk-guard-single").await;
    assert_eq!(
        r_breach["added"], 0,
        "torrent breaching min_free_disk_bytes must be rejected: {r_breach}"
    );
    assert!(env.dl.task_snapshots().unwrap().is_empty());

    // 2) Two 4_096B torrents with free_bytes = 12_000 and min_free_disk_bytes = 5_000:
    //    first leaves 7_904 >= 5_000 (admit), second would leave 3_808 < 5_000 (reject).
    env.dl.set_disk(DiskSpaceStatus::Available, Some(12_000));
    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites": [env.site_search.to_string()],
            "downloader_id": env.dl_id.to_string(),
            "min_free_disk_bytes": 5_000,
            "dry_run": false,
        }),
    );
    let r_second = env.run_cycle(json!({}), "disk-guard-second").await;
    assert_eq!(
        r_second["added"], 1,
        "second torrent breaching min_free_disk_bytes after first reservation must be rejected: {r_second}"
    );
    assert_eq!(env.dl.task_snapshots().unwrap().len(), 1);

    // 3) Direct Boost submission when disk space is Unavailable fails closed.
    env.dl.set_disk(DiskSpaceStatus::Unavailable, None);
    let url3 = env.srv.url("disk-guard-3.torrent");
    let plan = FrozenDownloadPlan {
        torrent: make_torrent(env.site_search, &url3, "DiskGuard.3"),
        source: TorrentSource::from_site_enclosure(&url3).unwrap(),
        purpose: SubmissionPurpose::Boost,
        downloader_id: Some(env.dl_id),
        frozen_endpoint: None,
        subscribe_id: None,
        subscribe_generation: None,
        policy_revision: None,
        media_id: None,
        score: None,
        release_override: None,
        force: false,
        save_path: None,
        category: Some("boost".into()),
        tags: vec![],
        paused: false,
        upload_limit: None,
        download_limit: None,
        sequential: false,
        first_last_piece: false,
        budget_key: Some(format!("{BRUSH_PLUGIN_ID}:{}", env.dl_id)),
        plan_digest: None,
    };
    let op = DownloadOpContext {
        operation_id: domain::PluginOperationId::new(),
        cause_id: "disk-unavail".into(),
        subject: BRUSH_PLUGIN_ID.into(),
        idempotency_key: "disk-guard-unavail-3".into(),
        plugin_id: Some(BRUSH_PLUGIN_ID.into()),
        generation: None,
        config_revision: None,
        dry_run: false,
    };
    let out = ApiDownloadService::new(env.http.state.clone())
        .submit_sync(plan, op)
        .unwrap();
    assert!(
        matches!(out, DownloadOutcome::Rejected { ref reason, .. } if reason.contains("disk")),
        "unavailable disk space must fail closed for boost submission: {out:?}"
    );
}

#[tokio::test]
async fn external_deletion_marks_ownership_deleted_and_retained_sync_survives_snapshot_error() {
    let env = BrushEnv::new(4096);
    let now = api::job_loop::unix_now();
    let (tid_ext, h_ext) = seed_task_with_live(
        &env,
        env.site_search,
        "ext-own-tag",
        "ExtOwnDel",
        4096,
        BoostTaskState::Seeding,
        Some(false),
        None,
        None,
        BoostProtectionState::Eligible,
        None,
        MemoryTaskMetrics {
            progress: 1.0,
            ..Default::default()
        },
    );
    // Simulate external deletion in qBittorrent.
    env.dl.delete_task(&h_ext, true).unwrap();

    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites": [env.site_search.to_string()],
            "downloader_id": env.dl_id.to_string(),
            "dry_run": false,
        }),
    );
    let r1 = env.run_cycle(json!({}), "ext-own-sync").await;
    assert_eq!(r1["reconciled_tasks"], 1, "r1={r1}");
    let store = env.http.state.store();
    assert_eq!(
        store.get_boost_task_fact(&tid_ext).unwrap().unwrap().state,
        BoostTaskState::Cleaned
    );
    let own = store
        .get_download_ownership(env.dl_id, "ext-own-tag")
        .unwrap()
        .unwrap();
    assert_eq!(
        own.ownership_state,
        DownloadOwnershipState::Deleted,
        "externally deleted boost task must also mark download_ownership as Deleted"
    );

    // RetainedOnly task with expired hold_until must still sync to Eligible when task_snapshots fails.
    let (tid_ret, _) = seed_task_with_live(
        &env,
        env.site_search,
        "ret-snap-fail",
        "RetSnapFail",
        4096,
        BoostTaskState::Seeding,
        Some(false),
        Some(now - 60),
        None,
        BoostProtectionState::Protected,
        Some("hold-active"),
        MemoryTaskMetrics {
            progress: 1.0,
            ..Default::default()
        },
    );
    store
        .mark_boost_task_retained(&tid_ret, 1, 4096, now - 10)
        .unwrap();

    env.dl.fail_snapshots.store(true, Ordering::SeqCst);
    let r2 = env.run_cycle(json!({}), "ret-sync-snap-fail").await;
    env.dl.fail_snapshots.store(false, Ordering::SeqCst);
    assert_eq!(
        r2["reconciled_tasks"], 1,
        "RetainedOnly hold expiration must still reconcile when task_snapshots fails: {r2}"
    );
    let tf_ret = store.get_boost_task_fact(&tid_ret).unwrap().unwrap();
    assert_eq!(tf_ret.protection_state, BoostProtectionState::Eligible);
    assert_eq!(tf_ret.protection_reason, None);
}

#[tokio::test]
async fn boost_submission_does_not_reuse_foreign_or_subscribe_ownership_tag() {
    let env = BrushEnv::new(4096);
    let now = api::job_loop::unix_now();
    let url = env.srv.url("foreign-tag.torrent");
    let expected_hash = downloader::torrent_info_hash(
        &super::support::base_support::minimal_torrent_bytes("foreign-tag.torrent", 4096),
    )
    .unwrap();

    let store = env.http.state.store();
    store
        .accept_download_operation(&AcceptDownloadOperationInput {
            operation_id: "sub-op-1".into(),
            idempotency_key: "sub-ik-1".into(),
            source_kind: "subscribe".into(),
            subscribe_id: None,
            plugin_id: None,
            subject: "subscribe".into(),
            cause_id: "sub-cause".into(),
            site_id: Some(env.site_search),
            downloader_id: Some(env.dl_id),
            endpoint_fingerprint: None,
            enclosure: url.clone(),
            ownership_tag: "cm-op:sub-op-1".into(),
            info_hash: Some(expected_hash.clone()),
            bytes_digest: Some("sub-dig".into()),
            verified_bytes: Some(4096),
            request_digest: "sub-req".into(),
            now_utc: now,
        })
        .unwrap();
    store
        .record_download_ownership(&RecordDownloadOwnershipInput {
            downloader_id: env.dl_id,
            ownership_tag: "cm-op:sub-op-1".into(),
            info_hash: Some(expected_hash.clone()),
            operation_id: "sub-op-1".into(),
            subscribe_id: None,
            plugin_id: None,
            subject: "subscribe".into(),
            site_id: Some(env.site_search),
            enclosure: url.clone(),
            ownership_state: DownloadOwnershipState::Owned,
            provenance_kind: DownloadProvenanceKind::CreatedFresh,
            verified_bytes: Some(4096),
            bytes_digest: Some("sub-dig".into()),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            fresh_creation_proof: None,
            now_utc: now,
        })
        .unwrap();

    env.search_provider.feeds.lock().unwrap().insert(
        env.site_search,
        SiteFeedData {
            search_hits: vec![make_torrent(env.site_search, &url, "ForeignTagShow")],
            ..Default::default()
        },
    );
    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites": [env.site_search.to_string()],
            "downloader_id": env.dl_id.to_string(),
            "dry_run": false,
        }),
    );
    let r = env.run_cycle(json!({}), "foreign-tag-boost").await;
    assert_eq!(r["added"], 1, "r={r}");

    let facts = store.list_active_boost_task_facts().unwrap();
    assert_eq!(facts.len(), 1);
    assert_ne!(
        facts[0].ownership_tag, "cm-op:sub-op-1",
        "boost task must NOT inherit Subscribe (plugin_id=None) ownership tag"
    );
    let boost_own = store
        .get_download_ownership(env.dl_id, &facts[0].ownership_tag)
        .unwrap()
        .expect("boost task must have its own download_ownership row");
    assert_eq!(boost_own.plugin_id.as_deref(), Some(BRUSH_PLUGIN_ID));
}

#[tokio::test]
async fn max_adds_per_round_does_not_starve_second_site_across_multi_site_cycle() {
    let env = BrushEnv::new(4096);

    let search_hits: Vec<_> = (1..=4)
        .map(|i| {
            make_torrent(
                env.site_search,
                &env.srv.url(&format!("ms-search-{i}.torrent")),
                &format!("MultiSearch.{i}"),
            )
        })
        .collect();
    let rss_hits: Vec<_> = (1..=4)
        .map(|i| {
            make_torrent(
                env.site_rss,
                &env.srv.url(&format!("ms-rss-{i}.torrent")),
                &format!("MultiRss.{i}"),
            )
        })
        .collect();
    env.search_provider.feeds.lock().unwrap().insert(
        env.site_search,
        SiteFeedData {
            search_hits,
            ..Default::default()
        },
    );
    env.rss_provider.feeds.lock().unwrap().insert(
        env.site_rss,
        SiteFeedData {
            rss_hits,
            ..Default::default()
        },
    );

    // Two active sites with per-site max_adds_per_round = 2 (no unrelated rules):
    // Site A must not consume Site B's per-round budget (expected 2 + 2 = 4).
    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites": [env.site_search.to_string(), env.site_rss.to_string()],
            "downloader_id": env.dl_id.to_string(),
            "max_active": 20,
            "max_adds_per_hour": 10,
            "max_adds_per_round": 2,
            "dry_run": false,
        }),
    );

    let r = env.run_cycle(json!({}), "multi-site-round-cap").await;
    assert_eq!(
        r["added"], 4,
        "site_search (cap 2) + site_rss (cap 2) must both receive their round budgets: {r}"
    );
    let facts = env
        .http
        .state
        .store()
        .list_active_boost_task_facts()
        .unwrap();
    let from_search = facts
        .iter()
        .filter(|f| f.site_id == Some(env.site_search))
        .count();
    let from_rss = facts
        .iter()
        .filter(|f| f.site_id == Some(env.site_rss))
        .count();
    assert_eq!(from_search, 2, "site_search must be capped at 2");
    assert_eq!(from_rss, 2, "site_rss must NOT be starved and must get 2");
}

#[tokio::test]
async fn enforce_budget_on_all_controls_cross_site_dynamic_eviction_scope() {
    let env = BrushEnv::new(4096);
    let now = api::job_loop::unix_now();
    let cand = make_torrent(
        env.site_search,
        &env.srv.url("enforce-all-new.torrent"),
        "EnforceAllNew.S01E01",
    );
    env.search_provider.feeds.lock().unwrap().insert(
        env.site_search,
        SiteFeedData {
            search_hits: vec![cand],
            ..Default::default()
        },
    );

    let (tid_other, h_other) = seed_task_with_live(
        &env,
        env.site_rss,
        "eb-other-site",
        "OtherSiteSeed",
        4096,
        BoostTaskState::Seeding,
        Some(false),
        None,
        None,
        BoostProtectionState::Eligible,
        None,
        MemoryTaskMetrics {
            progress: 1.0,
            upload_speed: 5,
            added_at: Some(now - 900),
            ..Default::default()
        },
    );
    let f_other = env.stage_dir().join("OtherSiteSeed.mkv");
    std::fs::write(&f_other, vec![3u8; 4096]).unwrap();
    env.dl.set_task_files(&h_other, vec![f_other.clone()], 4096);

    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites": [env.site_search.to_string()],
            "downloader_id": env.dl_id.to_string(),
            "budget_bytes": 4096,
            "watermark_low_bytes": 0,
            "dynamic_delete": true,
            "enforce_budget_on_all": false,
            "dry_run": false,
        }),
    );
    let r_scoped = env.run_cycle(json!({}), "eb-all-false").await;
    assert_eq!(r_scoped["evicted_tasks"], 0, "scoped={r_scoped}");
    assert_eq!(r_scoped["skipped_quota"], true, "scoped={r_scoped}");
    assert_eq!(r_scoped["added"], 0, "scoped={r_scoped}");
    assert!(f_other.exists());

    let r_all = env
        .run_cycle(json!({ "enforce_budget_on_all": true }), "eb-all-true")
        .await;
    assert_eq!(r_all["evicted_tasks"], 1, "all={r_all}");
    assert_eq!(r_all["cleaned_files_tasks"], 1, "all={r_all}");
    assert_eq!(r_all["added"], 1, "all={r_all}");
    assert!(!f_other.exists());
    assert_eq!(
        env.http
            .state
            .store()
            .get_boost_task_fact(&tid_other)
            .unwrap()
            .unwrap()
            .state,
        BoostTaskState::Cleaned
    );
}

#[tokio::test]
async fn round32_shared_disk_reservation_rejection_and_release_rollback_together() {
    let (env, held) = with_unknown_disk_reservation();
    let store = env.http.state.store();
    store
        .with_writer(store::Db::Subscribe, |conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER fail_release BEFORE UPDATE OF stage ON boost_reservations
             WHEN OLD.stage = 'provisional' AND NEW.stage = 'released'
             BEGIN SELECT RAISE(ABORT, 'fixture rejected release'); END;",
            )?;
            Ok(())
        })
        .unwrap();

    let result = env.run_cycle(json!({}), "r32-release-failure").await;
    assert_eq!(result["added"], 0, "{result}");
    assert!(env.dl.task_snapshots().unwrap().is_empty());
    let ops = store
        .list_download_operations(
            &store::DownloadOperationFilter {
                plugin_id: Some(BRUSH_PLUGIN_ID.into()),
                ..Default::default()
            },
            None,
            Some(10),
        )
        .unwrap()
        .items;
    assert_eq!(ops.len(), 1);
    let op = &ops[0];
    let stage = || {
        store
            .get_boost_reservation_by_operation(&op.operation_id)
            .unwrap()
            .unwrap()
            .stage
    };
    assert_eq!(stage(), store::BoostReservationStage::Provisional);
    assert_eq!(op.state, store::DownloadOperationState::Intent);

    // Startup can recover the unsubmitted operation once storage is writable.
    store
        .with_writer(store::Db::Subscribe, |conn| {
            conn.execute_batch("DROP TRIGGER temp.fail_release;")?;
            Ok(())
        })
        .unwrap();
    assert!(
        store
            .reclaim_orphaned_intent_operation(
                &op.operation_id,
                op.revision,
                api::job_loop::unix_now()
            )
            .unwrap()
    );
    assert_eq!(stage(), store::BoostReservationStage::Released);
    assert_eq!(
        store
            .get_boost_reservation_by_operation(&held.operation_id)
            .unwrap(),
        Some(held)
    );
}
