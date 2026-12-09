use downloader::{Downloader, MemoryTaskMetrics};
use serde_json::json;
use store::{BoostProtectionState, BoostTaskState, UpsertBoostTaskFactInput};

use super::support::{
    BRUSH_PLUGIN_ID, BrushEnv, SiteFeedData, make_torrent, save_plugin_cfg, seed_library_path,
    seed_task_with_live, seed_transfer_active_hash,
};

#[tokio::test]
async fn budget_full_stop_vs_dynamic_eviction_order_and_protections() {
    let env = BrushEnv::new(4096);
    let now = api::job_loop::unix_now();
    let cand = make_torrent(
        env.site_search,
        &env.srv.url("new-evict.torrent"),
        "EvictReplacement.S01E01",
    );
    env.search_provider.feeds.lock().unwrap().insert(
        env.site_search,
        SiteFeedData {
            search_hits: vec![cand],
            ..Default::default()
        },
    );

    let (tid_slow_new, h_slow_new) = seed_task_with_live(
        &env,
        env.site_search,
        "ev-slow-new",
        "SlowNew",
        4096,
        BoostTaskState::Seeding,
        Some(false),
        None,
        None,
        BoostProtectionState::Eligible,
        None,
        MemoryTaskMetrics {
            progress: 1.0,
            upload_speed: 10,
            added_at: Some(now - 100),
            ..Default::default()
        },
    );
    let (tid_slow_old, h_slow_old) = seed_task_with_live(
        &env,
        env.site_search,
        "ev-slow-old",
        "SlowOld",
        4096,
        BoostTaskState::Seeding,
        Some(false),
        Some(now - 60),
        None,
        BoostProtectionState::Protected,
        Some("hold-active"),
        MemoryTaskMetrics {
            progress: 1.0,
            upload_speed: 10,
            added_at: Some(now - 900),
            ..Default::default()
        },
    );
    let stage = env.stage_dir();
    let f_new = stage.join("SlowNew.mkv");
    let f_old = stage.join("SlowOld.mkv");
    std::fs::write(&f_new, vec![1u8; 4096]).unwrap();
    std::fs::write(&f_old, vec![2u8; 4096]).unwrap();
    env.dl
        .set_task_files(&h_slow_new, vec![f_new.clone()], 4096);
    env.dl
        .set_task_files(&h_slow_old, vec![f_old.clone()], 4096);

    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites": [env.site_search.to_string()],
            "downloader_id": env.dl_id.to_string(),
            "budget_bytes": 8192,
            "watermark_low_bytes": 4096,
            "dynamic_delete": false,
            "dry_run": false,
        }),
    );
    let r_stop = env.run_cycle(json!({}), "dyn-off").await;
    assert_eq!(r_stop["skipped_quota"], true, "r_stop={r_stop}");
    assert_eq!(r_stop["evicted_tasks"], 0);
    assert_eq!(r_stop["added"], 0);
    assert!(f_old.exists());

    let r_evict = env
        .run_cycle(json!({ "dynamic_delete": true }), "dyn-on")
        .await;
    assert_eq!(r_evict["evicted_tasks"], 1, "r_evict={r_evict}");
    assert_eq!(r_evict["cleaned_files_tasks"], 1, "r_evict={r_evict}");
    assert_eq!(
        r_evict["added"], 1,
        "must admit new cand same cycle: {r_evict}"
    );
    assert!(
        !f_old.exists(),
        "oldest slowest eligible file must be deleted"
    );
    assert!(f_new.exists(), "newer task must be spared");
    assert_eq!(
        env.http
            .state
            .store()
            .get_boost_task_fact(&tid_slow_old)
            .unwrap()
            .unwrap()
            .state,
        BoostTaskState::Cleaned
    );
    assert_eq!(
        env.http
            .state
            .store()
            .get_boost_task_fact(&tid_slow_new)
            .unwrap()
            .unwrap()
            .state,
        BoostTaskState::Seeding
    );
}

fn seed_protected_eviction_cases(env: &BrushEnv, now: i64, files: &[std::path::PathBuf; 5]) {
    let m_seed = MemoryTaskMetrics {
        progress: 1.0,
        added_at: Some(now - 500),
        ..Default::default()
    };
    let cases = [
        (
            "p-hr",
            "ProtHr",
            BoostTaskState::Seeding,
            Some(true),
            None,
            BoostProtectionState::Protected,
            Some("hr-active"),
            m_seed.clone(),
            0usize,
        ),
        (
            "p-hold",
            "ProtHold",
            BoostTaskState::Seeding,
            Some(false),
            Some(now + 86_400),
            BoostProtectionState::Protected,
            Some("hold-active"),
            m_seed.clone(),
            1,
        ),
        (
            "p-lib",
            "ProtLib",
            BoostTaskState::Seeding,
            Some(false),
            None,
            BoostProtectionState::Eligible,
            None,
            m_seed.clone(),
            2,
        ),
        (
            "p-transfer",
            "ProtTransfer",
            BoostTaskState::Seeding,
            Some(false),
            None,
            BoostProtectionState::Eligible,
            None,
            m_seed.clone(),
            3,
        ),
        (
            "p-sib-a",
            "ProtSibA",
            BoostTaskState::Seeding,
            Some(false),
            None,
            BoostProtectionState::Eligible,
            None,
            m_seed,
            4,
        ),
        (
            "p-sib-b",
            "ProtSibB",
            BoostTaskState::Downloading,
            Some(false),
            None,
            BoostProtectionState::Eligible,
            None,
            MemoryTaskMetrics {
                progress: 0.5,
                added_at: Some(now - 100),
                ..Default::default()
            },
            4,
        ),
    ];
    for (tag, name, st, hr, hold, prot, reason, metrics, file_idx) in cases {
        let (_, hash) = seed_task_with_live(
            env,
            env.site_search,
            tag,
            name,
            2048,
            st,
            hr,
            hold,
            None,
            prot,
            reason,
            metrics,
        );
        env.dl
            .set_task_files(&hash, vec![files[file_idx].clone()], 2048);
        if tag == "p-transfer" {
            seed_transfer_active_hash(env.http.state.store().as_ref(), &hash);
        }
    }
}

#[tokio::test]
async fn dynamic_eviction_protects_hr_hold_library_transfer_and_siblings() {
    let env = BrushEnv::new(4096);
    let now = api::job_loop::unix_now();
    let cand = make_torrent(
        env.site_search,
        &env.srv.url("prot-cand.torrent"),
        "ProtectedBlocked.S01E01",
    );
    env.search_provider.feeds.lock().unwrap().insert(
        env.site_search,
        SiteFeedData {
            search_hits: vec![cand],
            ..Default::default()
        },
    );

    let stage = env.stage_dir();
    let files = [
        stage.join("ProtHr.mkv"),
        stage.join("ProtHold.mkv"),
        stage.join("ProtLib.mkv"),
        stage.join("ProtTransfer.mkv"),
        stage.join("ProtShared.mkv"),
    ];
    for f in &files {
        std::fs::write(f, vec![9u8; 2048]).unwrap();
    }
    seed_library_path(env.http.state.store().as_ref(), &files[2]);
    seed_protected_eviction_cases(&env, now, &files);

    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites": [env.site_search.to_string()],
            "downloader_id": env.dl_id.to_string(),
            "budget_bytes": 12_288,
            "watermark_low_bytes": 2048,
            "dynamic_delete": true,
            "dry_run": false,
        }),
    );
    let r = env.run_cycle(json!({}), "prot-evict").await;
    assert_eq!(r["evicted_tasks"], 0, "all tasks protected: {r}");
    assert_eq!(r["cleaned_files_tasks"], 0);
    assert_eq!(r["skipped_quota"], true);
    assert_eq!(r["added"], 0);
    for f in &files {
        assert!(f.exists(), "protected file must stay on disk: {f:?}");
    }
}

#[tokio::test]
async fn max_downloading_and_global_speed_gates_block_new_adds() {
    let env = BrushEnv::new(4096);
    let cand = make_torrent(env.site_search, &env.srv.url("gate.torrent"), "Gate.S01E01");
    env.search_provider.feeds.lock().unwrap().insert(
        env.site_search,
        SiteFeedData {
            search_hits: vec![cand],
            ..Default::default()
        },
    );
    seed_task_with_live(
        &env,
        env.site_search,
        "gate-dl",
        "GateDl",
        2048,
        BoostTaskState::Downloading,
        Some(false),
        None,
        None,
        BoostProtectionState::Eligible,
        None,
        MemoryTaskMetrics {
            progress: 0.3,
            upload_speed: 1500,
            download_speed: 2500,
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
    let r_dl = env
        .run_cycle(json!({ "max_downloading": 1 }), "gate-max-dl")
        .await;
    assert_eq!(r_dl["added"], 0, "max_downloading=1 must block: {r_dl}");

    let r_up = env
        .run_cycle(json!({ "global_max_upspeed_bytes": 1000 }), "gate-up")
        .await;
    assert_eq!(
        r_up["added"], 0,
        "global_max_upspeed_bytes must block: {r_up}"
    );

    let r_dn = env
        .run_cycle(json!({ "global_max_dlspeed_bytes": 2000 }), "gate-dn")
        .await;
    assert_eq!(
        r_dn["added"], 0,
        "global_max_dlspeed_bytes must block: {r_dn}"
    );
}

fn set_eviction_hr_until(env: &BrushEnv, tid: &str, hr_until: i64, now: i64) {
    let tf = env
        .http
        .state
        .store()
        .get_boost_task_fact(tid)
        .unwrap()
        .unwrap();
    env.http
        .state
        .store()
        .upsert_boost_task_fact(&UpsertBoostTaskFactInput {
            task_fact_id: tf.task_fact_id,
            plugin_id: tf.plugin_id,
            quota_key: tf.quota_key,
            downloader_id: tf.downloader_id,
            ownership_tag: tf.ownership_tag,
            info_hash: tf.info_hash,
            site_id: tf.site_id,
            state: tf.state,
            occupied_bytes: tf.occupied_bytes,
            retained_bytes: tf.retained_bytes,
            hr_active: tf.hr_active,
            hr_until: Some(hr_until),
            hold_until: tf.hold_until,
            free_until: tf.free_until,
            protection_state: tf.protection_state,
            protection_reason: tf.protection_reason,
            observed_at: now,
            expected_revision: Some(tf.revision),
            now_utc: now,
        })
        .unwrap();
}

#[tokio::test]
async fn dynamic_eviction_scopes_sites_disabled_rules_and_hr_unknown_or_hr_until() {
    let env = BrushEnv::new(4096);
    let now = api::job_loop::unix_now();
    let seed_m = MemoryTaskMetrics {
        progress: 1.0,
        added_at: Some(now - 500),
        ..Default::default()
    };
    let (tid_other_site, h_other) = seed_task_with_live(
        &env,
        env.site_rss,
        "scope-other",
        "ScopeOther",
        4096,
        BoostTaskState::Seeding,
        Some(false),
        None,
        None,
        BoostProtectionState::Eligible,
        None,
        seed_m.clone(),
    );
    let (tid_hr_none, h_hr_none) = seed_task_with_live(
        &env,
        env.site_search,
        "scope-hr-none",
        "ScopeHrNone",
        4096,
        BoostTaskState::Seeding,
        None,
        None,
        None,
        BoostProtectionState::Unknown,
        Some("hr-unknown"),
        seed_m.clone(),
    );
    let (tid_hr_until, h_hr_until) = seed_task_with_live(
        &env,
        env.site_search,
        "scope-hr-until",
        "ScopeHrUntil",
        4096,
        BoostTaskState::Seeding,
        Some(false),
        None,
        None,
        BoostProtectionState::Eligible,
        None,
        seed_m.clone(),
    );
    set_eviction_hr_until(&env, &tid_hr_until, now + 3600, now);
    let (tid_disabled, h_dis) = seed_task_with_live(
        &env,
        env.site_search,
        "scope-dis",
        "ScopeDis",
        4096,
        BoostTaskState::Seeding,
        Some(false),
        None,
        None,
        BoostProtectionState::Eligible,
        None,
        seed_m,
    );
    for (idx, h) in [h_other, h_hr_none, h_hr_until, h_dis].iter().enumerate() {
        let f = env.stage_dir().join(format!("Scope{idx}.mkv"));
        std::fs::write(&f, vec![1u8; 4096]).unwrap();
        env.dl.set_task_files(h, vec![f], 4096);
    }

    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites": [env.site_search.to_string()],
            "downloader_id": env.dl_id.to_string(),
            "budget_bytes": 4096,
            "watermark_low_bytes": 0,
            "dynamic_delete": true,
            "rules": [{ "site_id": env.site_search.to_string(), "enabled": false }],
            "dry_run": false,
        }),
    );
    let r = env.run_cycle(json!({}), "scope-disabled-evict").await;
    assert_eq!(
        r["evicted_tasks"], 0,
        "disabled site & out-of-scope must skip: {r}"
    );
    let store = env.http.state.store();
    for tid in [tid_other_site, tid_hr_none, tid_hr_until, tid_disabled] {
        assert_eq!(
            store.get_boost_task_fact(&tid).unwrap().unwrap().state,
            BoostTaskState::Seeding
        );
    }
}

#[tokio::test]
async fn zero_thresholds_are_disabled_and_max_downloading_caps_round() {
    let env = BrushEnv::new(4096);
    let now = api::job_loop::unix_now();
    let (tid_seed, _) = seed_task_with_live(
        &env,
        env.site_search,
        "zero-seed",
        "ZeroSeed",
        2048,
        BoostTaskState::Seeding,
        Some(false),
        None,
        None,
        BoostProtectionState::Eligible,
        None,
        MemoryTaskMetrics {
            progress: 1.0,
            seeding_secs: 600,
            uploaded_bytes: 100,
            upload_speed: 5000,
            download_speed: 5000,
            last_activity_at: Some(now - 3600),
            ..Default::default()
        },
    );
    seed_task_with_live(
        &env,
        env.site_search,
        "zero-dl",
        "ZeroDl",
        2048,
        BoostTaskState::Downloading,
        Some(false),
        None,
        None,
        BoostProtectionState::Eligible,
        None,
        MemoryTaskMetrics {
            progress: 0.2,
            added_at: Some(now - 600),
            ..Default::default()
        },
    );
    let cands: Vec<_> = (1..=3)
        .map(|i| {
            make_torrent(
                env.site_search,
                &env.srv.url(&format!("cap-{i}.torrent")),
                &format!("CapItem.{i}"),
            )
        })
        .collect();
    env.search_provider.feeds.lock().unwrap().insert(
        env.site_search,
        SiteFeedData {
            search_hits: cands,
            ..Default::default()
        },
    );
    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites": [env.site_search.to_string()],
            "downloader_id": env.dl_id.to_string(),
            "max_downloading": 2,
            "global_max_upspeed_bytes": 0,
            "global_max_dlspeed_bytes": 0,
            "max_seed_hours": 0.0,
            "target_task_ratio": 0.0,
            "target_uploaded_bytes": 0,
            "max_download_hours": 0.0,
            "min_avg_upspeed_bytes": 0,
            "max_inactive_minutes": 0,
            "dry_run": false,
        }),
    );
    let r = env.run_cycle(json!({}), "zero-and-cap").await;
    assert_eq!(
        r["evicted_tasks"], 0,
        "zero thresholds must be disabled: {r}"
    );
    assert_eq!(
        r["added"], 1,
        "max_downloading=2 with 1 active must cap adds to 1: {r}"
    );
    assert_eq!(
        env.http
            .state
            .store()
            .get_boost_task_fact(&tid_seed)
            .unwrap()
            .unwrap()
            .state,
        BoostTaskState::Seeding
    );
}

#[tokio::test]
async fn externally_deleted_downloader_task_reconciles_to_cleaned_and_unblocks_readd() {
    let env = BrushEnv::new(4096);
    let url = env.srv.url("readd-ext.torrent");
    env.search_provider.feeds.lock().unwrap().insert(
        env.site_search,
        SiteFeedData {
            search_hits: vec![make_torrent(env.site_search, &url, "ExtDeleted")],
            ..Default::default()
        },
    );
    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites": [env.site_search.to_string()],
            "downloader_id": env.dl_id.to_string(),
            "budget_bytes": 5000,
            "dry_run": false,
        }),
    );
    let r1 = env.run_cycle(json!({}), "add-before-ext-del").await;
    assert_eq!(r1["added"], 1, "initial add must succeed: {r1}");
    let facts = env
        .http
        .state
        .store()
        .list_active_boost_task_facts()
        .unwrap();
    assert_eq!(facts.len(), 1);
    let tid_gone = facts[0].task_fact_id.clone();
    let h_gone = facts[0].info_hash.clone();

    // Simulate a user manually deleting the torrent directly in qBittorrent.
    env.dl.delete_task(&h_gone, true).unwrap();

    // Next cycle must reconcile the vanished task to Cleaned AND admit a fresh add of the same URL/hash.
    let r2 = env.run_cycle(json!({}), "reconcile-and-readd").await;
    assert_eq!(
        r2["reconciled_tasks"], 1,
        "expected 1 reconciled task: {r2}"
    );
    assert_eq!(r2["added"], 1, "re-add must succeed after reconcile: {r2}");
    let after = env
        .http
        .state
        .store()
        .list_active_boost_task_facts()
        .unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].info_hash, h_gone);
    assert_ne!(after[0].task_fact_id, tid_gone);
    assert_eq!(after[0].state, BoostTaskState::Downloading);
}
