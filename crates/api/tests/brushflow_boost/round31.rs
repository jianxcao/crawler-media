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
