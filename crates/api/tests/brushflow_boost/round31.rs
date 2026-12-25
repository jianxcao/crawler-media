use downloader::{Downloader, MemoryTaskMetrics, PathMap};
use serde_json::json;
use store::{BoostProtectionState, BoostTaskState};

use super::support::{
    BRUSH_PLUGIN_ID, BrushEnv, SiteFeedData, base_support::seed_boost_task, make_torrent,
    save_plugin_cfg, seed_task_with_live,
};

#[tokio::test]
async fn round31_auto_cleanup_checks_host_and_disabled_siblings_before_detaching() {
    let env = BrushEnv::new(4096);
    let store = env.http.state.store();
    let now = api::job_loop::unix_now();
    env.search_provider.feeds.lock().unwrap().insert(
        env.site_search,
        SiteFeedData {
            search_hits: vec![make_torrent(
                env.site_search,
                &env.srv.url("new.torrent"),
                "New.S01E02",
            )],
            ..Default::default()
        },
    );
    let (tid, hash) = seed_task_with_live(
        &env,
        env.site_search,
        "auto-cleanup",
        "Original",
        4096,
        BoostTaskState::Seeding,
        Some(false),
        None,
        None,
        BoostProtectionState::Eligible,
        None,
        MemoryTaskMetrics {
            progress: 1.0,
            upload_speed: 1,
            added_at: Some(now - 900),
            ..Default::default()
        },
    );
    let file = env.stage_dir().join("Original.mkv");
    std::fs::write(&file, [5; 4096]).unwrap();
    env.dl.set_task_files(&hash, vec![file.clone()], 4096);
    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites":[env.site_search.to_string()],
            "downloader_id":env.dl_id,
            "budget_bytes":4096,
            "watermark_low_bytes":0,
            "dynamic_delete":true,
            "dry_run":false,
        }),
    );
    let assert_untouched = |summary: serde_json::Value| {
        assert_eq!(summary["evicted_tasks"], 0, "{summary}");
        assert_eq!(summary["cleaned_files_tasks"], 0, "{summary}");
        let fact = store.get_boost_task_fact(&tid).unwrap().unwrap();
        assert_eq!(fact.state, BoostTaskState::Seeding);
        assert_eq!(fact.occupied_bytes, 4096);
        assert_eq!(std::fs::read(&file).unwrap(), [5; 4096]);
        assert!(env.dl.task_files_by_hash(&hash).unwrap().is_some());
    };

    let mut source = store.get_downloader(env.dl_id).unwrap().unwrap();
    let maps = std::mem::take(&mut source.path_maps);
    store.save_downloader(&source).unwrap();
    assert_untouched(env.run_cycle(json!({}), "r31-auto-unmapped").await);

    source.path_maps = maps;
    store.save_downloader(&source).unwrap();
    let other = env.http.insert_downloader("PausedSibling");
    let mut row = store.get_downloader(other).unwrap().unwrap();
    row.path_maps = vec![PathMap::new("/shared", env.stage_dir())];
    row.enabled = false;
    store.save_downloader(&row).unwrap();
    let sibling = seed_boost_task(
        &store,
        other,
        env.site_search,
        "sibling",
        "ba31000011111111111111111111111111111111",
        BoostTaskState::Seeding,
        4096,
        0,
        Some(false),
        None,
    );
    assert_untouched(env.run_cycle(json!({}), "r31-auto-shared").await);

    store
        .mark_boost_task_retained_with_paths(&sibling, 1, 4096, None, now)
        .unwrap();
    let mut ordinary =
        super::support::base_support::seed_ordinary_owner(&store, env.site_search, other);
    assert_untouched(env.run_cycle(json!({}), "r32-auto-ordinary").await);
    ordinary.ownership_state = store::DownloadOwnershipState::Deleted;
    store.record_download_ownership(&ordinary).unwrap();
    let mut old = super::support::base_support::seed_ordinary_owner_at(
        &store,
        env.site_search,
        env.dl_id,
        Some("qbittorrent|http://127.0.0.1:1".into()),
    );
    assert_untouched(env.run_cycle(json!({}), "r32-auto-previous-endpoint").await);
    old.ownership_state = store::DownloadOwnershipState::Deleted;
    store.record_download_ownership(&old).unwrap();
    let result = env.run_cycle(json!({}), "r31-auto-eligible").await;
    assert_eq!(result["evicted_tasks"], 1, "{result}");
    assert_eq!(result["cleaned_files_tasks"], 1, "{result}");
    assert_eq!(
        store
            .get_boost_task_fact(&tid)
            .unwrap()
            .unwrap()
            .retained_bytes,
        0
    );
    assert!(!file.exists());
}

#[tokio::test]
async fn review_38_large_eviction() {
    let env = BrushEnv::new(4096);
    let store = env.http.state.store();
    let now = api::job_loop::unix_now();
    env.search_provider.feeds.lock().unwrap().insert(
        env.site_search,
        SiteFeedData {
            search_hits: vec![make_torrent(
                env.site_search,
                &env.srv.url("new.torrent"),
                "New.S01E02",
            )],
            ..Default::default()
        },
    );
    let (tid, hash) = seed_task_with_live(
        &env,
        env.site_search,
        "auto-cleanup",
        "Original",
        4096,
        BoostTaskState::Seeding,
        Some(false),
        None,
        None,
        BoostProtectionState::Eligible,
        None,
        MemoryTaskMetrics {
            progress: 1.0,
            upload_speed: 1,
            added_at: Some(now - 900),
            ..Default::default()
        },
    );
    let file = env.stage_dir().join("Original.mkv");
    std::fs::write(&file, [5; 4096]).unwrap();
    env.dl.set_task_files(&hash, vec![file.clone()], 4096);
    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites":[env.site_search.to_string()],
            "downloader_id":env.dl_id,
            "budget_bytes":4096,
            "watermark_low_bytes":0,
            "dynamic_delete":true,
            "dry_run":false,
        }),
    );
    let assert_untouched = |summary: serde_json::Value| {
        assert_eq!(summary["evicted_tasks"], 0, "{summary}");
        assert_eq!(summary["cleaned_files_tasks"], 0, "{summary}");
        let fact = store.get_boost_task_fact(&tid).unwrap().unwrap();
        assert_eq!(fact.state, BoostTaskState::Seeding);
        assert_eq!(fact.occupied_bytes, 4096);
        assert_eq!(std::fs::read(&file).unwrap(), [5; 4096]);
        assert!(env.dl.task_files_by_hash(&hash).unwrap().is_some());
    };

    let mut paths = vec![file.clone()];
    for i in 0..4500 {
        let path = env
            .stage_dir()
            .join(format!("{i:04}-{}.mkv", "x".repeat(230)));
        std::fs::write(&path, b"").unwrap();
        paths.push(path);
    }
    env.dl.set_task_files(&hash, paths, 4096);
    assert_untouched(env.run_cycle(json!({}), "oversize").await);
}

#[tokio::test]
async fn review_38_cleanup_size_boundary() {
    use store::download_operations::{
        CleanupAdmission, PrepareBoostCleanupPlanInput, build_file_operation_result,
    };
    const MAX_BYTES: usize = 1_048_576;
    let env = BrushEnv::new(4096);
    let store = env.http.state.store();
    let now = api::job_loop::unix_now();
    let (tid, _hash) = seed_task_with_live(
        &env,
        env.site_search,
        "boundary",
        "Boundary",
        4096,
        BoostTaskState::Seeding,
        Some(false),
        None,
        None,
        BoostProtectionState::Eligible,
        None,
        MemoryTaskMetrics::default(),
    );
    store
        .mark_boost_task_retained_with_paths(&tid, 1, 4096, None, now)
        .unwrap();
    let tf = store.get_boost_task_fact(&tid).unwrap().unwrap();
    let op_id = store::download_operations::CLEANUP_ID_PLACEHOLDER;
    let handle = uuid::Uuid::new_v4().to_string();
    let probe = build_file_operation_result(
        op_id,
        &handle,
        &tid,
        tf.downloader_id,
        &["/".to_string()],
        tf.retained_bytes,
        i64::MAX,
        "host-fs-verified",
    );
    let overhead = serde_json::to_vec(&probe).unwrap().len() - 1;
    let exact = vec!["a".repeat(MAX_BYTES - overhead)];
    let over = vec!["a".repeat(MAX_BYTES - overhead + 1)];
    let escaped = vec![format!("\"\\电影-{}", "z".repeat(MAX_BYTES - overhead))];
    let try_auto = |paths: &[String], rev: i64, h: String| {
        store.prepare_boost_cleanup_plan_with_receipt(
            &PrepareBoostCleanupPlanInput {
                task_fact_id: tid.clone(),
                expected_revision: rev,
                cleanup_plan_handle: h,
                cleanup_plan_json: json!({ "paths": paths }).to_string(),
                ttl_secs: 600,
                now_utc: now,
            },
            CleanupAdmission::Automatic,
            None,
        )
    };
    assert!(try_auto(&over, tf.revision, handle.clone()).is_err());
    assert!(try_auto(&escaped, tf.revision, handle.clone()).is_err());
    assert_eq!(
        store.get_boost_task_fact(&tid).unwrap().unwrap().revision,
        tf.revision
    );
    let (ok, _) = try_auto(&exact, tf.revision, handle).expect("exact MAX_BYTES allowed");
    assert_eq!(ok.state, BoostTaskState::CleanupPlanned);
}

#[tokio::test]
async fn review_9cc_rpc_done() {
    let env = BrushEnv::new(4096);
    let store = env.http.state.store();
    let now = api::job_loop::unix_now();
    env.search_provider.feeds.lock().unwrap().insert(
        env.site_search,
        SiteFeedData {
            search_hits: vec![make_torrent(
                env.site_search,
                &env.srv.url("new.torrent"),
                "New.S01E02",
            )],
            ..Default::default()
        },
    );
    let (tid, hash) = seed_task_with_live(
        &env,
        env.site_search,
        "auto-cleanup",
        "Original",
        4096,
        BoostTaskState::Seeding,
        Some(false),
        None,
        None,
        BoostProtectionState::Eligible,
        None,
        MemoryTaskMetrics {
            progress: 1.0,
            upload_speed: 1,
            added_at: Some(now - 900),
            ..Default::default()
        },
    );
    let file = env.stage_dir().join("Original.mkv");
    std::fs::write(&file, [5; 4096]).unwrap();
    env.dl.set_task_files(&hash, vec![file.clone()], 4096);
    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites":[env.site_search.to_string()],
            "downloader_id":env.dl_id,
            "budget_bytes":4096,
            "watermark_low_bytes":0,
            "dynamic_delete":true,
            "dry_run":false,
        }),
    );
    let db = rusqlite::Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_retained BEFORE UPDATE OF state ON boost_task_facts
        WHEN NEW.state='retained_only' BEGIN SELECT RAISE(ABORT,'fixture: write unavailable'); END;",
    )
    .unwrap();
    use super::support::base_support::plugin_http_support::{TOKEN, req_json};
    let rev = store.get_plugin(BRUSH_PLUGIN_ID).unwrap().unwrap().revision;
    let (st, _, body) = env
        .http
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{BRUSH_PLUGIN_ID}/commands"),
            Some(TOKEN),
            &[
                ("If-Match", &format!("\"{rev}\"")),
                ("Idempotency-Key", "r9cc-rpc"),
            ],
            Some(json!({"kind":"boost.run","payload":{}})),
        ))
        .await;
    assert_eq!(st, 202, "{body}");
    let id = body["data"]["operation_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let op = domain::PluginOperationId::from_uuid(id);
    let _ = api::run_plugin_command_for_test(&env.http.state, op);
    let result = store.get_plugin_operation_admin(id).unwrap().unwrap();
    assert!(
        env.dl.task_files_by_hash(&hash).unwrap().is_none(),
        "{result:?}"
    );
    db.execute_batch("DROP TRIGGER fail_retained").unwrap();

    // Unavailable downloader control: task stays unresolved while offline.
    env.dl
        .fail_snapshots
        .store(true, std::sync::atomic::Ordering::SeqCst);
    api::recover_plugin_startup_for_test(&env.http.state).unwrap();
    api::reconcile_plugin_pending_for_test(&env.http.state).unwrap();
    let _ = api::run_plugin_reconcile_for_test(&env.http.state, op);
    assert_eq!(
        store.get_boost_task_fact(&tid).unwrap().unwrap().state,
        BoostTaskState::Seeding
    );
    env.dl
        .fail_snapshots
        .store(false, std::sync::atomic::Ordering::SeqCst);

    // Replaced identity control: a foreign same-hash task must keep unresolved.
    env.dl
        .inner
        .submit_verified(
            &downloader::SubmitPayload::Magnet {
                uri: format!("magnet:?xt=urn:btih:{hash}"),
                info_hash: hash.clone(),
            },
            &downloader::SubmitOptions {
                ownership_tag: "other-owner".into(),
                existing_owned_tags: vec![],
                save_path: None,
                category: None,
                extra_tags: vec![],
                paused: false,
                upload_limit: None,
                download_limit: None,
                sequential: false,
                first_last_piece: false,
            },
        )
        .unwrap();
    api::recover_plugin_startup_for_test(&env.http.state).unwrap();
    api::reconcile_plugin_pending_for_test(&env.http.state).unwrap();
    let _ = api::run_plugin_reconcile_for_test(&env.http.state, op);
    assert_eq!(
        store.get_boost_task_fact(&tid).unwrap().unwrap().state,
        BoostTaskState::Seeding
    );
    env.dl.inner.delete_task(&hash, false).unwrap();

    api::recover_plugin_startup_for_test(&env.http.state).unwrap();
    api::reconcile_plugin_pending_for_test(&env.http.state).unwrap();
    let _ = api::run_plugin_reconcile_for_test(&env.http.state, op);
    let _ = api::run_plugin_reconcile_for_test(&env.http.state, op);
    let tf = store.get_boost_task_fact(&tid).unwrap().unwrap();
    assert_eq!(
        tf.state,
        BoostTaskState::RetainedOnly,
        "{result:?} tf={tf:?}"
    );
    assert_eq!(tf.retained_bytes, 4096);
    assert_eq!(std::fs::read(&file).unwrap(), vec![5; 4096]);
    let after = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert_ne!(
        after.state,
        store::plugins::PluginOperationState::Succeeded,
        "stale evicted_tasks=0 success summary must not be replayed: {after:?}"
    );
}

#[path = "review_1d_delete.rs"]
mod review_1d_delete;
