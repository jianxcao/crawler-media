mod conditions {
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
        let parent = env.run_cycle_once(json!({}), "reconcile-unk-hold").await;
        assert_eq!(
            parent.state,
            store::plugins::PluginOperationState::Unknown,
            "boost.run must stay unknown while child submit_download is unknown: {parent:?}"
        );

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
}
mod eviction {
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

    fn replace_plugin_grants_live(store: &api::Store, grants: &[store::plugins::PluginGrant]) {
        let cur = store.get_plugin(BRUSH_PLUGIN_ID).unwrap().unwrap();
        let dis = store
            .begin_plugin_lifecycle(&cur.plugin_id, cur.revision, uuid::Uuid::new_v4(), false)
            .unwrap();
        let dis = store
            .finalize_plugin_lifecycle(&store::plugins::PluginLifecycleObservation {
                plugin_id: dis.plugin_id,
                operation_id: dis.active_operation_id.unwrap(),
                revision: dis.revision,
                generation: dis.generation,
                workers_exited: true,
                unknown_effects_reconciled: true,
                validation_succeeded: true,
            })
            .unwrap();
        let rep = store
            .replace_plugin_grants(&dis.plugin_id, &dis.package_hash, dis.revision, grants)
            .unwrap();
        let en = store
            .begin_plugin_lifecycle(&rep.plugin_id, rep.revision, uuid::Uuid::new_v4(), true)
            .unwrap();
        store
            .finalize_plugin_lifecycle(&store::plugins::PluginLifecycleObservation {
                plugin_id: en.plugin_id,
                operation_id: en.active_operation_id.unwrap(),
                revision: en.revision,
                generation: en.generation,
                workers_exited: true,
                unknown_effects_reconciled: true,
                validation_succeeded: true,
            })
            .unwrap();
    }

    #[tokio::test]
    async fn dynamic_eviction_skips_delete_when_delete_files_grant_or_cleanup_prereq_missing() {
        let env = BrushEnv::new(4096);
        let now = api::job_loop::unix_now();
        let stage = env.stage_dir();
        let (f1, f2) = (stage.join("NoGrant1.mkv"), stage.join("NoGrant2.mkv"));
        std::fs::write(&f1, vec![1u8; 4096]).unwrap();
        std::fs::write(&f2, vec![2u8; 4096]).unwrap();

        let (tid1, h1) = seed_task_with_live(
            &env,
            env.site_search,
            "ng-1",
            "NoGrant1",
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
        let (tid2, h2) = seed_task_with_live(
            &env,
            env.site_search,
            "ng-2",
            "NoGrant2",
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
                added_at: Some(now - 500),
                ..Default::default()
            },
        );
        env.dl.set_task_files(&h1, vec![f1.clone()], 4096);
        env.dl.set_task_files(&h2, vec![f2.clone()], 4096);

        save_plugin_cfg(
            &env.http.state,
            BRUSH_PLUGIN_ID,
            json!({
                "sites": [env.site_search.to_string()],
                "downloader_id": env.dl_id.to_string(),
                "budget_bytes": 4096,
                "watermark_low_bytes": 0,
                "dynamic_delete": true,
                "dry_run": false,
            }),
        );

        let store = env.http.state.store();
        let reduced: Vec<_> = store
            .get_plugin_grants(BRUSH_PLUGIN_ID)
            .unwrap()
            .into_iter()
            .filter(|g| g.capability != "command:downloader.delete-files")
            .collect();
        replace_plugin_grants_live(&store, &reduced);

        let r_no_grant = env.run_cycle(json!({}), "dyn-no-del-grant").await;
        assert_eq!(r_no_grant["evicted_tasks"], 0, "r_no_grant={r_no_grant}");
        assert_eq!(r_no_grant["cleaned_files_tasks"], 0);
        assert_eq!(
            store.get_boost_task_fact(&tid1).unwrap().unwrap().state,
            BoostTaskState::Seeding
        );
        assert_eq!(
            store.get_boost_task_fact(&tid2).unwrap().unwrap().state,
            BoostTaskState::Seeding
        );
        assert!(f1.exists() && f2.exists());
        assert_eq!(env.dl.task_snapshots().unwrap().len(), 2);

        let mut restored = store.get_plugin_grants(BRUSH_PLUGIN_ID).unwrap();
        restored.push(store::plugins::PluginGrant {
            capability: "command:downloader.delete-files".into(),
            scope: store::plugins::PluginGrantScope::Global,
            sensitive: true,
        });
        replace_plugin_grants_live(&store, &restored);
        let dir_target = stage.join("DirEntryTarget");
        std::fs::create_dir_all(&dir_target).unwrap();
        env.dl.set_task_files(&h1, vec![dir_target], 4096);
        env.dl.set_task_files(&h2, vec![], 4096);

        let r_bad_prereq = env.run_cycle(json!({}), "dyn-bad-prereq").await;
        assert_eq!(
            r_bad_prereq["evicted_tasks"], 0,
            "failed cleanup precheck must NOT delete torrents: {r_bad_prereq}"
        );
        assert_eq!(env.dl.task_snapshots().unwrap().len(), 2);
    }
}
mod filters {
    use serde_json::json;

    use super::support::{BRUSH_PLUGIN_ID, BrushEnv, SiteFeedData, make_torrent, save_plugin_cfg};

    fn format_utc_hhmm_window(start_min: i64, end_min: i64) -> String {
        let s = start_min.rem_euclid(1440);
        let e = end_min.rem_euclid(1440);
        format!("{:02}:{:02}-{:02}:{:02}", s / 60, s % 60, e / 60, e % 60)
    }

    fn format_site_time_local(utc_ts: i64, offset_secs: i32) -> String {
        let offset = time::UtcOffset::from_whole_seconds(offset_secs).unwrap();
        let dt = time::OffsetDateTime::from_unix_timestamp(utc_ts)
            .unwrap()
            .to_offset(offset);
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            dt.year(),
            u8::from(dt.month()),
            dt.day(),
            dt.hour(),
            dt.minute(),
            dt.second()
        )
    }

    #[tokio::test]
    async fn categories_search_filter_and_rss_post_filter_skip_movie_without_tmdb() {
        let env = BrushEnv::new(4096);
        let mut tv_s = make_torrent(env.site_search, &env.srv.url("s-tv.torrent"), "Show.S01E01");
        tv_s.category = Some("tv".into());
        let mut mov_s = make_torrent(
            env.site_search,
            &env.srv.url("s-mov.torrent"),
            "Film.2026.1080p",
        );
        mov_s.category = Some("movie".into());

        let mut tv_r = make_torrent(env.site_rss, &env.srv.url("r-tv.torrent"), "RssShow.S01E02");
        tv_r.category = Some("tv".into());
        let mut mov_r = make_torrent(
            env.site_rss,
            &env.srv.url("r-mov.torrent"),
            "RssFilm.2026.1080p",
        );
        mov_r.category = Some("movie".into());

        env.search_provider.feeds.lock().unwrap().insert(
            env.site_search,
            SiteFeedData {
                search_hits: vec![mov_s, tv_s],
                ..Default::default()
            },
        );
        env.rss_provider.feeds.lock().unwrap().insert(
            env.site_rss,
            SiteFeedData {
                rss_hits: vec![mov_r, tv_r],
                ..Default::default()
            },
        );

        save_plugin_cfg(
            &env.http.state,
            BRUSH_PLUGIN_ID,
            json!({
                "sites": [env.site_search.to_string(), env.site_rss.to_string()],
                "downloader_id": env.dl_id.to_string(),
                "categories": ["tv"],
                "dry_run": false,
            }),
        );
        let res = env.run_cycle(json!({}), "cat-tv").await;
        assert_eq!(res["added"], 2, "res={res}");

        let captured = env
            .search_provider
            .captured_search_categories
            .lock()
            .unwrap()
            .clone();
        assert_eq!(captured, vec![(env.site_search, vec!["tv".to_string()])]);

        let added_titles: Vec<String> = env.dl.inner.added().into_iter().map(|t| t.title).collect();
        assert!(added_titles.contains(&"Show.S01E01".to_string()));
        assert!(added_titles.contains(&"RssShow.S01E02".to_string()));
        assert!(!added_titles.iter().any(|t| t.contains("Film")));
    }

    fn build_filter_candidates(
        env: &BrushEnv,
        sh_site: domain::SiteId,
        now: i64,
        site_offset: i32,
    ) -> Vec<domain::Torrent> {
        let mut t_good = make_torrent(
            sh_site,
            &env.srv.url("good.torrent"),
            "Show.Good.1080p.WEB-DL",
        );
        t_good.free = true;
        t_good.free_2x = true;
        t_good.hr = Some(false);
        t_good.seeders = Some(10);
        t_good.leechers = Some(4);
        t_good.size_bytes = Some(3000);
        t_good.upload_time = Some(format_site_time_local(now - 300, site_offset));

        let mut t_only_free = t_good.clone();
        t_only_free.title = "Show.Free.1080p".into();
        t_only_free.enclosure = env.srv.url("free.torrent");
        t_only_free.free = true;
        t_only_free.free_2x = false;

        let mut t_paid = t_good.clone();
        t_paid.title = "Show.Paid.1080p".into();
        t_paid.enclosure = env.srv.url("paid.torrent");
        t_paid.free = false;
        t_paid.free_2x = false;

        let mut t_hr = t_good.clone();
        t_hr.title = "Show.HR.1080p".into();
        t_hr.enclosure = env.srv.url("hr.torrent");
        t_hr.hr = Some(true);

        let mut t_many_seed = t_good.clone();
        t_many_seed.title = "Show.TooManySeed.1080p".into();
        t_many_seed.enclosure = env.srv.url("many.torrent");
        t_many_seed.seeders = Some(50);

        let mut t_few_leech = t_good.clone();
        t_few_leech.title = "Show.FewLeech.1080p".into();
        t_few_leech.enclosure = env.srv.url("leech.torrent");
        t_few_leech.leechers = Some(1);

        let mut t_too_big = t_good.clone();
        t_too_big.title = "Show.TooBig.1080p".into();
        t_too_big.enclosure = env.srv.url("big.torrent");
        t_too_big.size_bytes = Some(9000);

        let mut t_too_old = t_good.clone();
        t_too_old.title = "Show.TooOld.1080p".into();
        t_too_old.enclosure = env.srv.url("old.torrent");
        t_too_old.upload_time = Some(format_site_time_local(now - 7200, site_offset));

        let mut t_cam = t_good.clone();
        t_cam.title = "Show.CAM.1080p".into();
        t_cam.enclosure = env.srv.url("cam.torrent");

        vec![
            t_only_free,
            t_paid,
            t_hr,
            t_many_seed,
            t_few_leech,
            t_too_big,
            t_too_old,
            t_cam,
            t_good,
        ]
    }

    #[tokio::test]
    async fn candidate_filters_free_mode_hr_seeders_leechers_size_age_regex() {
        let env = BrushEnv::new(4096);
        let now = api::job_loop::unix_now();
        let site_offset = indexer::resolve_offset_secs("Asia/Shanghai", now);
        let sh_site =
            super::support::insert_site(&env.http.state, "SH", "brush_search_idx", "Asia/Shanghai");

        let hits = build_filter_candidates(&env, sh_site, now, site_offset);
        env.search_provider.feeds.lock().unwrap().insert(
            sh_site,
            SiteFeedData {
                search_hits: hits,
                ..Default::default()
            },
        );

        save_plugin_cfg(
            &env.http.state,
            BRUSH_PLUGIN_ID,
            json!({
                "sites": [sh_site.to_string()],
                "downloader_id": env.dl_id.to_string(),
                "free_mode": "2x_free",
                "exclude_hr": true,
                "min_seeders": 5,
                "max_seeders": 20,
                "min_leechers": 3,
                "min_size_bytes": 2000,
                "max_size_bytes": 5000,
                "max_pub_age_minutes": 30,
                "include_regex": "1080p",
                "exclude_regex": "CAM|TS",
                "dry_run": false,
            }),
        );
        let r1 = env.run_cycle(json!({}), "flt-2x").await;
        assert_eq!(r1["added"], 1, "r1={r1}");
        assert_eq!(env.dl.inner.added()[0].title, "Show.Good.1080p.WEB-DL");

        let r2 = env
            .run_cycle(json!({ "free_mode": "free" }), "flt-free")
            .await;
        assert_eq!(r2["added"], 1, "r2={r2}");
        assert!(
            env.dl
                .inner
                .added()
                .iter()
                .any(|t| t.title == "Show.Free.1080p")
        );

        let r3 = env
            .run_cycle(json!({ "free_mode": "any" }), "flt-any")
            .await;
        assert_eq!(r3["added"], 1, "r3={r3}");
        assert!(
            env.dl
                .inner
                .added()
                .iter()
                .any(|t| t.title == "Show.Paid.1080p")
        );
    }

    #[tokio::test]
    async fn active_hours_and_target_site_ratio_gate_site_discovery() {
        let env = BrushEnv::new(4096);
        let now = api::job_loop::unix_now();
        let cur_min = now.rem_euclid(86_400) / 60;
        let outside = format_utc_hhmm_window(cur_min + 120, cur_min + 180);
        let inside = format_utc_hhmm_window(cur_min - 30, cur_min + 30);

        let cand = make_torrent(
            env.site_search,
            &env.srv.url("ah.torrent"),
            "Active.Hours.TV",
        );
        env.search_provider.feeds.lock().unwrap().insert(
            env.site_search,
            SiteFeedData {
                search_hits: vec![cand],
                stats: Some((4000, 1000)),
                ..Default::default()
            },
        );

        save_plugin_cfg(
            &env.http.state,
            BRUSH_PLUGIN_ID,
            json!({
                "sites": [env.site_search.to_string()],
                "downloader_id": env.dl_id.to_string(),
                "active_hours": outside,
                "dry_run": false,
            }),
        );
        let r_out = env.run_cycle(json!({}), "ah-out").await;
        assert_eq!(r_out["added"], 0, "outside active_hours must skip: {r_out}");

        let r_ratio = env
            .run_cycle(
                json!({ "active_hours": inside, "target_site_ratio": 3.0 }),
                "ratio-high",
            )
            .await;
        assert_eq!(r_ratio["added"], 0, "ratio 4.0 >= 3.0 must skip: {r_ratio}");

        env.search_provider
            .feeds
            .lock()
            .unwrap()
            .get_mut(&env.site_search)
            .unwrap()
            .stats = Some((1500, 1000));
        let r_ok = env
            .run_cycle(
                json!({ "active_hours": inside, "target_site_ratio": 3.0 }),
                "ratio-ok",
            )
            .await;
        assert_eq!(r_ok["added"], 1, "ratio 1.5 < 3.0 must admit: {r_ok}");
    }
}
mod guards_and_budget {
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

        let parent = env.run_cycle_once(json!({}), "r32-release-failure").await;
        assert_eq!(
            parent.state,
            store::plugins::PluginOperationState::Unknown,
            "boost.run must stay unknown while failed reservation release leaves Intent: {parent:?}"
        );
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
}
#[path = "brushflow_boost/round31.rs"]
mod round31;
#[path = "brushflow_boost/support.rs"]
mod support;
