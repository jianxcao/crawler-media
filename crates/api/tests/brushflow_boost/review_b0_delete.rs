use super::*;

#[tokio::test]
async fn review_b0_retry_delete() {
    let env = BrushEnv::new(4096);
    let store = env.http.state.store();
    let now = api::job_loop::unix_now();
    let (tid, hash, file) = seed_original_seeding(&env, "pending-delete", now);
    let body = json!({"kind":"downloader.delete-task","payload":{"task_id":tid}});
    env.dl.delay_delete.store(true, Ordering::SeqCst);
    let (id, op) = submit_cmd(&env, "first-delete", body.clone()).await;
    let _ = api::run_plugin_command_for_test(&env.http.state, op);
    let first = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert!(!first.state.is_terminal(), "{first:?}");
    assert!(env.dl.task_files_by_hash(&hash).unwrap().is_some());
    let rev = store.get_boost_task_fact(&tid).unwrap().unwrap().revision;
    let (_, op2) = submit_cmd(&env, "second-delete", body).await;
    let _ = api::run_plugin_command_for_test(&env.http.state, op2);
    let live = env.dl.task_files_by_hash(&hash).unwrap().is_some();
    let rev2 = store.get_boost_task_fact(&tid).unwrap().unwrap().revision;
    if live {
        env.dl.inner.delete_task(&hash, false).unwrap();
    }
    for _ in 0..2 {
        reconcile_round(&env.http.state, op);
    }
    let after = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert_eq!(std::fs::read(&file).unwrap(), vec![5; 4096]);
    assert_eq!(
        (live, rev2, after.state.is_terminal()),
        (true, rev, true),
        "{after:?}"
    );
}

#[tokio::test]
async fn review_b0_config_delete() {
    config_delete_observation(false).await;
}

#[tokio::test]
async fn review_b0_config_conflict() {
    config_delete_observation(true).await;
}

async fn config_delete_observation(live: bool) {
    let env = BrushEnv::new(4096);
    let store = env.http.state.store();
    let now = api::job_loop::unix_now();
    let (tid, hash, file) = seed_original_seeding(&env, "auto-cleanup-off", now);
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
    env.dl.lose_delete_response.store(!live, Ordering::SeqCst);
    env.dl.delay_delete.store(live, Ordering::SeqCst);
    env.dl.fail_snapshots.store(!live, Ordering::SeqCst);
    let (id, op) = submit_cmd(
        &env,
        "r1d-off",
        json!({"kind":"downloader.delete-task","payload":{"task_id":tid}}),
    )
    .await;
    let _ = api::run_plugin_command_for_test(&env.http.state, op);
    assert_eq!(env.dl.task_files_by_hash(&hash).unwrap().is_some(), live);
    if live {
        assert!(
            env.dl
                .task_snapshots()
                .unwrap()
                .iter()
                .any(|task| task.info_hash == hash)
        );
        env.dl.query_omits_live.store(true, Ordering::SeqCst);
    }
    reconcile_round(&env.http.state, op);
    assert!(
        !store
            .get_plugin_operation_admin(id)
            .unwrap()
            .unwrap()
            .operation
            .state
            .is_terminal()
    );

    let (st, _, body) = env
        .http
        .send(req_json(
            "DELETE",
            &format!("/api/v1/downloaders/{}", env.dl_id),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    reconcile_round(&env.http.state, op);
    let after = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert!(file.exists());
    assert_eq!(env.dl.task_files_by_hash(&hash).unwrap().is_some(), live);
    assert_eq!(
        (
            st.as_u16(),
            store.get_downloader(env.dl_id).unwrap().is_some(),
            after.state.is_terminal()
        ),
        (503, true, false),
        "{body} {after:?}"
    );
}

#[tokio::test]
async fn review_b0_delayed_sync() {
    let env = BrushEnv::new(4096);
    let store = env.http.state.store();
    let now = api::job_loop::unix_now();
    let (tid, hash, file) = seed_original_seeding(&env, "pending-delete", now);
    let body = json!({"kind":"downloader.delete-task","payload":{"task_id":tid}});
    env.dl.delay_delete.store(true, Ordering::SeqCst);
    let (id, op) = submit_cmd(&env, "first-delete", body.clone()).await;
    let _ = api::run_plugin_command_for_test(&env.http.state, op);
    let first = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert!(!first.state.is_terminal(), "{first:?}");
    assert!(env.dl.task_files_by_hash(&hash).unwrap().is_some());
    let rev = store.get_boost_task_fact(&tid).unwrap().unwrap().revision;

    env.dl.inner.pause_task(&hash).unwrap();
    let _ = env
        .run_cycle_once(json!({"dry_run":true}), "during-delay")
        .await;
    let observed = store.get_boost_task_fact(&tid).unwrap().unwrap();
    env.dl.inner.delete_task(&hash, false).unwrap();
    reconcile_round(&env.http.state, op);
    let _ = env
        .run_cycle_once(json!({"dry_run":true}), "after-delay")
        .await;
    reconcile_round(&env.http.state, op);
    let after = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    let tf = store.get_boost_task_fact(&tid).unwrap().unwrap();
    assert!(file.exists());
    assert!(
        after.state.is_terminal() && tf.state == BoostTaskState::RetainedOnly,
        "{rev} -> {} {:?} {:?} {after:?}",
        observed.revision,
        observed.state,
        tf.state
    );
}

#[tokio::test]
async fn review_b0_config_delete_positive() {
    let env = BrushEnv::new(4096);
    let store = env.http.state.store();
    let now = api::job_loop::unix_now();
    let (tid, hash, file) = seed_original_seeding(&env, "cfg-del-ok", now);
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
    env.dl.lose_delete_response.store(true, Ordering::SeqCst);
    env.dl.fail_snapshots.store(true, Ordering::SeqCst);
    let (id, op) = submit_cmd(
        &env,
        "cfg-del-ok",
        json!({"kind":"downloader.delete-task","payload":{"task_id":tid}}),
    )
    .await;
    let _ = api::run_plugin_command_for_test(&env.http.state, op);
    assert!(env.dl.task_files_by_hash(&hash).unwrap().is_none());

    let (st_blocked, _, _) = env
        .http
        .send(req_json(
            "DELETE",
            &format!("/api/v1/downloaders/{}", env.dl_id),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_eq!(st_blocked.as_u16(), 503);
    assert!(store.get_downloader(env.dl_id).unwrap().is_some());

    // Recover both list and targeted lookup: both now confirm absence.
    env.dl.fail_snapshots.store(false, Ordering::SeqCst);
    let (st_ok, _, body_ok) = env
        .http
        .send(req_json(
            "DELETE",
            &format!("/api/v1/downloaders/{}", env.dl_id),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_eq!(st_ok.as_u16(), 200, "{body_ok}");
    assert!(store.get_downloader(env.dl_id).unwrap().is_none());
    assert!(file.exists());
    reconcile_round(&env.http.state, op);
    let after = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert_eq!(
        after.state,
        store::plugins::PluginOperationState::Succeeded,
        "{after:?}"
    );
}

#[tokio::test]
async fn review_b0_protection_strengthen_with_receipt() {
    let env = BrushEnv::new(4096);
    let store = env.http.state.store();
    let now = api::job_loop::unix_now();
    let (tid, hash, file) = seed_original_seeding(&env, "prot-rcpt", now);
    env.dl.delay_delete.store(true, Ordering::SeqCst);
    let (id, op) = submit_cmd(
        &env,
        "prot-rcpt",
        json!({"kind":"downloader.delete-task","payload":{"task_id":tid}}),
    )
    .await;
    let _ = api::run_plugin_command_for_test(&env.http.state, op);
    let staged = store.get_boost_task_fact(&tid).unwrap().unwrap();
    let plan = staged.cleanup_plan_json.clone().unwrap();

    // Unrelated pause bump by revision must be rejected.
    let mut pause_input = store::UpsertBoostTaskFactInput {
        task_fact_id: staged.task_fact_id.clone(),
        plugin_id: staged.plugin_id.clone(),
        quota_key: staged.quota_key.clone(),
        downloader_id: staged.downloader_id,
        ownership_tag: staged.ownership_tag.clone(),
        info_hash: staged.info_hash.clone(),
        site_id: staged.site_id,
        state: BoostTaskState::Paused,
        occupied_bytes: staged.occupied_bytes,
        retained_bytes: staged.retained_bytes,
        hr_active: staged.hr_active,
        hr_until: staged.hr_until,
        hold_until: staged.hold_until,
        free_until: staged.free_until,
        protection_state: staged.protection_state,
        protection_reason: staged.protection_reason.clone(),
        observed_at: now + 10,
        expected_revision: Some(staged.revision),
        now_utc: now + 10,
    };
    assert!(store.upsert_boost_task_fact(&pause_input).is_err());

    // By-key upsert with a different task_fact_id must also be rejected while receipt is open.
    let mut by_key_input = pause_input.clone();
    by_key_input.task_fact_id = "other-id-bypass".into();
    by_key_input.expected_revision = None;
    by_key_input.state = staged.state;
    assert!(store.upsert_boost_task_fact(&by_key_input).is_err());

    // HTTP same-content delete staging must be blocked while standalone receipt is open.
    assert!(
        store
            .stage_boost_task_delete_intent(
                &tid,
                staged.revision,
                &plan,
                store::download_operations::DeleteIntentOrigin::Http,
                now + 11,
            )
            .is_err()
    );

    // Strengthening protection to admin-pinned succeeds and syncs staged_revision on receipt.
    pause_input.state = staged.state;
    pause_input.protection_state = BoostProtectionState::Protected;
    pause_input.protection_reason = Some("admin-pinned".into());
    let strengthened = store.upsert_boost_task_fact(&pause_input).unwrap();
    assert_eq!(strengthened.revision, staged.revision + 1);
    let rcpt = store
        .get_plugin_delete_task_receipt(&id.to_string(), 1)
        .unwrap()
        .unwrap();
    assert_eq!(rcpt.staged_revision, strengthened.revision);

    // Delayed delete completes; reconciliation settles cleanly and preserves admin-pinned.
    env.dl.inner.delete_task(&hash, false).unwrap();
    reconcile_round(&env.http.state, op);
    let after = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    let tf = store.get_boost_task_fact(&tid).unwrap().unwrap();
    assert_eq!(after.state, store::plugins::PluginOperationState::Succeeded);
    assert_eq!(tf.state, BoostTaskState::RetainedOnly);
    assert_eq!(tf.protection_state, BoostProtectionState::Protected);
    assert_eq!(tf.protection_reason.as_deref(), Some("admin-pinned"));
    assert_eq!(tf.retained_bytes, 4096);
    assert_eq!(std::fs::read(&file).unwrap(), vec![5; 4096]);
}

#[tokio::test]
async fn review_b0_http_same_content_retry_without_receipt() {
    let env = BrushEnv::new(4096);
    let store = env.http.state.store();
    let now = api::job_loop::unix_now();
    let (tid, hash, _) = seed_original_seeding(&env, "http-retry", now);
    let before = store.get_boost_task_fact(&tid).unwrap().unwrap();
    let plan = json!({
        "save_path": env.stage_dir().to_string_lossy(),
        "allowed_roots": [env.stage_dir().to_string_lossy()],
        "paths": [],
        "delete_intent": {
            "status": "pending",
            "delete_files": false,
            "expected_retained_bytes": 4096,
            "ownership_tag": "http-retry",
            "info_hash": hash,
            "endpoint_fingerprint": "qbittorrent|http://127.0.0.1:9",
        }
    })
    .to_string();
    let first = store
        .stage_boost_task_delete_intent(
            &tid,
            before.revision,
            &plan,
            store::download_operations::DeleteIntentOrigin::Http,
            now,
        )
        .unwrap();
    let replay = store
        .stage_boost_task_delete_intent(
            &tid,
            first.revision,
            &plan,
            store::download_operations::DeleteIntentOrigin::Http,
            now + 5,
        )
        .unwrap();
    assert_eq!(replay.revision, first.revision);
}
