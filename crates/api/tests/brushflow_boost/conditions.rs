use std::sync::atomic::Ordering;

use downloader::{Downloader, MemoryTaskMetrics, SubmitOptions, SubmitPayload};
use serde_json::json;
use store::{BoostProtectionState, BoostTaskState, UpsertBoostTaskFactInput};

use super::support::{
    BRUSH_PLUGIN_ID, BrushEnv, SiteFeedData, make_torrent, save_plugin_cfg, seed_library_path,
    seed_task_with_live, seed_transfer_active_hash,
};

#[tokio::test]
async fn delete_on_free_expired_aborts_incomplete_downloading_and_spares_seeding() {
    let env = BrushEnv::new(4096);
    let now = api::job_loop::unix_now();

    let (tid_exp, _) = seed_task_with_live(
        &env,
        env.site_search,
        "fe-exp",
        "FreeExpDl",
        4096,
        BoostTaskState::Downloading,
        Some(false),
        None,
        Some(now + 120),
        BoostProtectionState::Eligible,
        None,
        MemoryTaskMetrics {
            progress: 0.4,
            ..Default::default()
        },
    );
    let (tid_seed, _) = seed_task_with_live(
        &env,
        env.site_search,
        "fe-seed",
        "FreeExpSeed",
        4096,
        BoostTaskState::Seeding,
        Some(false),
        None,
        Some(now + 120),
        BoostProtectionState::Eligible,
        None,
        MemoryTaskMetrics {
            progress: 1.0,
            ..Default::default()
        },
    );
    let (tid_far, _) = seed_task_with_live(
        &env,
        env.site_search,
        "fe-far",
        "FreeFarDl",
        4096,
        BoostTaskState::Downloading,
        Some(false),
        None,
        Some(now + 3600),
        BoostProtectionState::Eligible,
        None,
        MemoryTaskMetrics {
            progress: 0.4,
            ..Default::default()
        },
    );

    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites": [env.site_search.to_string()],
            "downloader_id": env.dl_id.to_string(),
            "delete_on_free_expired": true,
            "dry_run": false,
        }),
    );
    let res = env.run_cycle(json!({}), "free-exp").await;
    assert_eq!(res["evicted_tasks"], 1, "res={res}");
    assert_eq!(
        env.http
            .state
            .store()
            .get_boost_task_fact(&tid_exp)
            .unwrap()
            .unwrap()
            .state,
        BoostTaskState::RetainedOnly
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
    assert_eq!(
        env.http
            .state
            .store()
            .get_boost_task_fact(&tid_far)
            .unwrap()
            .unwrap()
            .state,
        BoostTaskState::Downloading
    );
}

fn build_condition_cases(
    now: i64,
) -> Vec<(
    &'static str,
    &'static str,
    i64,
    BoostTaskState,
    MemoryTaskMetrics,
)> {
    vec![
        (
            "c-sh",
            "CondSeedHours",
            1000,
            BoostTaskState::Seeding,
            MemoryTaskMetrics {
                progress: 1.0,
                seeding_secs: 7200,
                upload_speed: 500,
                last_activity_at: Some(now),
                ..Default::default()
            },
        ),
        (
            "c-rt",
            "CondRatio",
            1000,
            BoostTaskState::Seeding,
            MemoryTaskMetrics {
                progress: 1.0,
                uploaded_bytes: 2500,
                upload_speed: 500,
                last_activity_at: Some(now),
                ..Default::default()
            },
        ),
        (
            "c-ub",
            "CondUpBytes",
            10_000,
            BoostTaskState::Seeding,
            MemoryTaskMetrics {
                progress: 1.0,
                uploaded_bytes: 5000,
                upload_speed: 500,
                last_activity_at: Some(now),
                ..Default::default()
            },
        ),
        (
            "c-dh",
            "CondDlHours",
            10_000,
            BoostTaskState::Downloading,
            MemoryTaskMetrics {
                progress: 0.2,
                added_at: Some(now - 7200),
                uploaded_bytes: 1_000_000,
                upload_speed: 500,
                last_activity_at: Some(now),
                ..Default::default()
            },
        ),
        (
            "c-au",
            "CondAvgUp",
            10_000,
            BoostTaskState::Seeding,
            MemoryTaskMetrics {
                progress: 1.0,
                added_at: Some(now - 1000),
                seeding_secs: 1000,
                uploaded_bytes: 500,
                upload_speed: 500,
                last_activity_at: Some(now),
                ..Default::default()
            },
        ),
        (
            "c-in",
            "CondInact",
            10_000,
            BoostTaskState::Seeding,
            MemoryTaskMetrics {
                progress: 1.0,
                added_at: Some(now - 1000),
                uploaded_bytes: 1_000_000,
                last_activity_at: Some(now - 3600),
                ..Default::default()
            },
        ),
    ]
}

#[tokio::test]
async fn condition_deletes_cover_seed_ratio_uploaded_dl_hours_upspeed_and_inactive() {
    let env = BrushEnv::new(4096);
    let now = api::job_loop::unix_now();

    let mut targets = Vec::new();
    for (tag, name, size, st, metrics) in build_condition_cases(now) {
        let (tid, _) = seed_task_with_live(
            &env,
            env.site_search,
            tag,
            name,
            size,
            st,
            Some(false),
            None,
            None,
            BoostProtectionState::Eligible,
            None,
            metrics,
        );
        targets.push(tid);
    }
    let (tid_spare, _) = seed_task_with_live(
        &env,
        env.site_search,
        "c-sp",
        "CondSpare",
        10_000,
        BoostTaskState::Seeding,
        Some(false),
        None,
        None,
        BoostProtectionState::Eligible,
        None,
        MemoryTaskMetrics {
            progress: 1.0,
            added_at: Some(now - 100),
            seeding_secs: 100,
            uploaded_bytes: 3000,
            upload_speed: 500,
            last_activity_at: Some(now),
            ..Default::default()
        },
    );

    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites": [env.site_search.to_string()],
            "downloader_id": env.dl_id.to_string(),
            "max_seed_hours": 1.5,
            "target_task_ratio": 2.0,
            "target_uploaded_bytes": 4000,
            "max_download_hours": 1.5,
            "min_avg_upspeed_bytes": 10,
            "max_inactive_minutes": 30,
            "dry_run": false,
        }),
    );
    let res = env.run_cycle(json!({}), "cond-del").await;
    assert_eq!(res["evicted_tasks"], 6, "res={res}");
    for tid in targets {
        assert_eq!(
            env.http
                .state
                .store()
                .get_boost_task_fact(&tid)
                .unwrap()
                .unwrap()
                .state,
            BoostTaskState::RetainedOnly
        );
    }
    assert_eq!(
        env.http
            .state
            .store()
            .get_boost_task_fact(&tid_spare)
            .unwrap()
            .unwrap()
            .state,
        BoostTaskState::Seeding
    );
}

#[tokio::test]
async fn delivery_options_free_until_and_per_site_rules_persist_accurately() {
    let env = BrushEnv::new(4096);
    let now = api::job_loop::unix_now();
    let free_deadline = now + 7200;

    let mut t_a = make_torrent(env.site_search, &env.srv.url("site-a.torrent"), "SiteA.TV");
    t_a.free_until = Some(free_deadline);
    let mut t_b = make_torrent(env.site_rss, &env.srv.url("site-b.torrent"), "SiteB.TV");
    t_b.free_2x = true;
    t_b.free_until = Some(free_deadline + 600);

    env.search_provider.feeds.lock().unwrap().insert(
        env.site_search,
        SiteFeedData {
            search_hits: vec![t_a],
            ..Default::default()
        },
    );
    env.rss_provider.feeds.lock().unwrap().insert(
        env.site_rss,
        SiteFeedData {
            rss_hits: vec![t_b],
            ..Default::default()
        },
    );

    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites": [env.site_search.to_string(), env.site_rss.to_string()],
            "downloader_id": env.dl_id.to_string(),
            "hold_days": 2,
            "relative_directory": "brush/global",
            "category": "brush-global",
            "tags": ["global-tag"],
            "upload_limit_bytes": 100_000,
            "download_limit_bytes": 200_000,
            "sequential": false,
            "first_last_piece": false,
            "rules": [{
                "site_id": env.site_rss.to_string(),
                "free_mode": "2x_free",
                "hold_days": 9,
                "relative_directory": "brush/rss-vip",
                "category": "rss-cat",
                "tags": ["rss-tag"],
                "upload_limit_bytes": 555_000,
                "download_limit_bytes": 777_000,
                "sequential": true,
                "first_last_piece": true
            }],
            "dry_run": false,
        }),
    );

    let res = env.run_cycle(json!({}), "delivery-rules").await;
    assert_eq!(res["added"], 2, "res={res}");

    let opts = env.dl.submitted_options();
    assert_eq!(opts.len(), 2);
    let opt_b = opts
        .iter()
        .find(|o| o.category.as_deref() == Some("rss-cat"))
        .expect("rule delivery option category=rss-cat");
    assert_eq!(opt_b.save_path.as_deref(), Some("brush/rss-vip"));
    assert_eq!(opt_b.upload_limit, Some(555_000));
    assert_eq!(opt_b.download_limit, Some(777_000));
    assert!(opt_b.sequential);
    assert!(opt_b.first_last_piece);
    assert!(
        opt_b
            .extra_tags
            .contains(&format!("plugin:{BRUSH_PLUGIN_ID}:auto"))
    );
    assert!(opt_b.extra_tags.contains(&"global-tag".to_string()));
    assert!(opt_b.extra_tags.contains(&"rss-tag".to_string()));

    let facts = env
        .http
        .state
        .store()
        .get_boost_snapshot_for_plugin(BRUSH_PLUGIN_ID, &[], &[env.dl_id])
        .unwrap()
        .tasks;
    assert_eq!(facts.len(), 2);
    let fact_a = facts
        .iter()
        .find(|f| f.site_id == Some(env.site_search))
        .unwrap();
    let fact_b = facts
        .iter()
        .find(|f| f.site_id == Some(env.site_rss))
        .unwrap();
    assert_eq!(fact_a.free_until, Some(free_deadline));
    assert_eq!(fact_b.free_until, Some(free_deadline + 600));
    let hold_a = fact_a.hold_until.unwrap();
    let hold_b = fact_b.hold_until.unwrap();
    assert!(
        hold_b - hold_a >= 6 * 86_400,
        "rule hold_days=9 vs global hold_days=2: a={hold_a}, b={hold_b}"
    );
}

fn set_task_hr_until(env: &BrushEnv, tid: &str, hr_until: i64, now: i64) {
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

fn seed_free_expired_guard_cases(
    env: &BrushEnv,
    now: i64,
    hold: Option<i64>,
) -> (String, [String; 4]) {
    let dl_metrics = MemoryTaskMetrics {
        progress: 0.4,
        added_at: Some(now - 600),
        ..Default::default()
    };
    let (tid_fe_hold, _) = seed_task_with_live(
        env,
        env.site_search,
        "fe-hold",
        "FeHold",
        4096,
        BoostTaskState::Downloading,
        Some(false),
        hold,
        Some(now + 60),
        BoostProtectionState::Protected,
        Some("hold-active"),
        dl_metrics.clone(),
    );
    let (tid_hr_none, _) = seed_task_with_live(
        env,
        env.site_search,
        "fe-hr-none",
        "FeHrNone",
        4096,
        BoostTaskState::Downloading,
        None,
        hold,
        Some(now + 60),
        BoostProtectionState::Unknown,
        Some("hr-unknown"),
        dl_metrics.clone(),
    );
    let (tid_hr_until, _) = seed_task_with_live(
        env,
        env.site_search,
        "fe-hr-until",
        "FeHrUntil",
        4096,
        BoostTaskState::Downloading,
        Some(false),
        None,
        Some(now + 60),
        BoostProtectionState::Eligible,
        None,
        dl_metrics.clone(),
    );
    set_task_hr_until(env, &tid_hr_until, now + 3600, now);
    let (tid_sub, h_sub) = seed_task_with_live(
        env,
        env.site_search,
        "fe-sub",
        "FeSub",
        4096,
        BoostTaskState::Downloading,
        Some(false),
        None,
        Some(now + 60),
        BoostProtectionState::Eligible,
        None,
        dl_metrics.clone(),
    );
    seed_transfer_active_hash(env.http.state.store().as_ref(), &h_sub);
    let (tid_lib, h_lib) = seed_task_with_live(
        env,
        env.site_search,
        "fe-lib",
        "FeLib",
        4096,
        BoostTaskState::Downloading,
        Some(false),
        None,
        Some(now + 60),
        BoostProtectionState::Eligible,
        None,
        dl_metrics,
    );
    let lib_file = env.stage_dir().join("FeLib.mkv");
    std::fs::write(&lib_file, b"lib").unwrap();
    env.dl.set_task_files(&h_lib, vec![lib_file.clone()], 4096);
    seed_library_path(env.http.state.store().as_ref(), &lib_file);
    (tid_fe_hold, [tid_hr_none, tid_hr_until, tid_sub, tid_lib])
}

#[tokio::test]
async fn free_expired_and_max_dl_hours_bypass_hold_while_respecting_hr_and_protections() {
    let env = BrushEnv::new(4096);
    let now = api::job_loop::unix_now();
    let hold = Some(now + 7 * 86_400);
    let (tid_fe_hold, protected_dl) = seed_free_expired_guard_cases(&env, now, hold);

    let (tid_max_dl_hold, _) = seed_task_with_live(
        &env,
        env.site_search,
        "dl-hold",
        "DlHold",
        4096,
        BoostTaskState::Downloading,
        Some(false),
        hold,
        None,
        BoostProtectionState::Protected,
        Some("hold-active"),
        MemoryTaskMetrics {
            progress: 0.3,
            added_at: Some(now - 7200),
            ..Default::default()
        },
    );
    let (tid_seed_hold, _) = seed_task_with_live(
        &env,
        env.site_search,
        "seed-hold",
        "SeedHold",
        4096,
        BoostTaskState::Seeding,
        Some(false),
        hold,
        None,
        BoostProtectionState::Protected,
        Some("hold-active"),
        MemoryTaskMetrics {
            progress: 1.0,
            seeding_secs: 7200,
            ..Default::default()
        },
    );

    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites": [env.site_search.to_string()],
            "downloader_id": env.dl_id.to_string(),
            "hold_days": 7,
            "delete_on_free_expired": true,
            "max_download_hours": 1.0,
            "max_seed_hours": 1.0,
            "dry_run": false,
        }),
    );
    let res = env.run_cycle(json!({}), "hold-bypass-guards").await;
    assert_eq!(res["evicted_tasks"], 2, "res={res}");
    let store = env.http.state.store();
    for evicted in [&tid_fe_hold, &tid_max_dl_hold] {
        assert_eq!(
            store.get_boost_task_fact(evicted).unwrap().unwrap().state,
            BoostTaskState::RetainedOnly,
            "expected evicted: {evicted}"
        );
    }
    for kept in &protected_dl {
        assert_eq!(
            store.get_boost_task_fact(kept).unwrap().unwrap().state,
            BoostTaskState::Downloading,
            "expected kept: {kept}"
        );
    }
    assert_eq!(
        store
            .get_boost_task_fact(&tid_seed_hold)
            .unwrap()
            .unwrap()
            .state,
        BoostTaskState::Seeding
    );
}

#[tokio::test]
async fn reconciled_unknown_boost_download_applies_per_site_hold_days() {
    let env = BrushEnv::new(4096);
    let now = api::job_loop::unix_now();
    let cand = make_torrent(
        env.site_rss,
        &env.srv.url("reconcile-hold.torrent"),
        "ReconcilePerSiteHold",
    );
    env.rss_provider.feeds.lock().unwrap().insert(
        env.site_rss,
        SiteFeedData {
            rss_hits: vec![cand],
            ..Default::default()
        },
    );
    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites": [env.site_rss.to_string()],
            "downloader_id": env.dl_id.to_string(),
            "hold_days": 2,
            "rules": [{ "site_id": env.site_rss.to_string(), "hold_days": 9 }],
            "dry_run": false,
        }),
    );
    env.dl.unknown_on_submit.store(true, Ordering::SeqCst);
    let res = env.run_cycle(json!({}), "reconcile-unk-hold").await;
    assert_eq!(res["added"], 0, "res={res}");

    let snap = env
        .http
        .state
        .store()
        .get_boost_snapshot_for_plugin(BRUSH_PLUGIN_ID, &[], &[env.dl_id])
        .unwrap();
    assert_eq!(snap.reservations.len(), 1);
    let op_id = snap.reservations[0].operation_id.clone();
    let hash = snap.reservations[0].info_hash.clone().unwrap();

    env.dl.unknown_on_submit.store(false, Ordering::SeqCst);
    env.dl
        .submit_verified(
            &SubmitPayload::Magnet {
                uri: format!("magnet:?xt=urn:btih:{hash}"),
                info_hash: hash,
            },
            &SubmitOptions {
                ownership_tag: format!("cm-op:{op_id}"),
                existing_owned_tags: Vec::new(),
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

    let after = env
        .http
        .state
        .store()
        .get_boost_snapshot_for_plugin(BRUSH_PLUGIN_ID, &[], &[env.dl_id])
        .unwrap();
    assert_eq!(after.tasks.len(), 1);
    let tf = &after.tasks[0];
    assert_eq!(tf.site_id, Some(env.site_rss));
    assert_eq!(tf.hr_active, None);
    assert_eq!(tf.protection_state, BoostProtectionState::Protected);
    let hold_until = tf.hold_until.expect("reconciled task must have hold_until");
    assert!(
        hold_until - now >= 8 * 86_400,
        "expected per-site hold_days=9, got delta={}",
        hold_until - now
    );
}

#[tokio::test]
async fn hold_bypass_eviction_clears_hold_for_cleanup_and_expired_retained_converges() {
    let env = BrushEnv::new(4096);
    let now = api::job_loop::unix_now();

    let (tid_fe, h_fe) = seed_task_with_live(
        &env,
        env.site_search,
        "fe-hold-clean",
        "FeHoldClean",
        4096,
        BoostTaskState::Downloading,
        Some(false),
        Some(now + 7 * 86_400),
        Some(now + 60),
        BoostProtectionState::Protected,
        Some("hold-active"),
        MemoryTaskMetrics {
            progress: 0.4,
            ..Default::default()
        },
    );
    let fe_file = env.stage_dir().join("FeHoldClean.mkv");
    std::fs::write(&fe_file, b"payload").unwrap();
    env.dl.set_task_files(&h_fe, vec![fe_file.clone()], 4096);

    let (tid_ret, _) = seed_task_with_live(
        &env,
        env.site_search,
        "ret-exp-hold",
        "RetExpHold",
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
    let ret_file = env.stage_dir().join("RetExpHold.mkv");
    std::fs::write(&ret_file, b"old-ret").unwrap();
    let pjson = super::support::base_support::plugin_http_support::plugins_fixture::cleanup_plan_json_with_identities(
        &env.http.state.store(), &tid_ret, &env.stage_dir(), &[&env.stage_dir()], &[&ret_file],
    );
    env.http
        .state
        .store()
        .mark_boost_task_retained_with_paths(&tid_ret, 1, 4096, Some(&pjson), now)
        .unwrap();

    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites": [env.site_search.to_string()],
            "downloader_id": env.dl_id.to_string(),
            "delete_on_free_expired": true,
            "auto_cleanup_files": false,
            "dry_run": false,
        }),
    );
    let r1 = env.run_cycle(json!({}), "bypass-clear-1").await;
    assert_eq!(r1["evicted_tasks"], 1, "r1={r1}");
    let store = env.http.state.store();
    let tf_fe = store.get_boost_task_fact(&tid_fe).unwrap().unwrap();
    assert_eq!(tf_fe.state, BoostTaskState::RetainedOnly);
    assert_eq!(tf_fe.protection_state, BoostProtectionState::Eligible);
    assert_eq!(tf_fe.protection_reason, None);
    assert_eq!(tf_fe.hold_until, None);
    let tf_ret = store.get_boost_task_fact(&tid_ret).unwrap().unwrap();
    assert_eq!(tf_ret.state, BoostTaskState::RetainedOnly);
    assert_eq!(tf_ret.protection_state, BoostProtectionState::Eligible);

    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites": [env.site_search.to_string()],
            "downloader_id": env.dl_id.to_string(),
            "delete_on_free_expired": true,
            "auto_cleanup_files": true,
            "dry_run": false,
        }),
    );
    let r2 = env.run_cycle(json!({}), "bypass-clear-2").await;
    assert_eq!(r2["cleaned_files_tasks"], 2, "r2={r2}");
    assert_eq!(
        store.get_boost_task_fact(&tid_fe).unwrap().unwrap().state,
        BoostTaskState::Cleaned
    );
    assert_eq!(
        store.get_boost_task_fact(&tid_ret).unwrap().unwrap().state,
        BoostTaskState::Cleaned
    );
    assert!(!fe_file.exists());
    assert!(!ret_file.exists());
}
