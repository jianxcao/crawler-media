use super::*;

pub(super) fn setup_env() -> (
    HttpEnv,
    domain::SiteId,
    domain::DownloaderId,
    std::path::PathBuf,
) {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let stage = dir.path().join("stage");
    std::fs::create_dir_all(&stage).unwrap();
    let dl = Arc::new(BoostTestDownloader::new(stage.clone()));
    let (state, site_id, dl_id) = setup_state(dir.path(), dl, None);
    let env = HttpEnv {
        _dir: dir,
        app: router(state.clone()),
        state,
        member_token: String::new(),
    };
    (env, site_id, dl_id, stage)
}

pub(super) fn seed_retained(
    store: &store::Store,
    dl_id: domain::DownloaderId,
    site_id: domain::SiteId,
    stage: &std::path::Path,
    name: &str,
    hash: &str,
    files: &[&std::path::Path],
) -> (String, String) {
    let tid = seed_boost_task(
        store,
        dl_id,
        site_id,
        name,
        hash,
        BoostTaskState::Seeding,
        100,
        0,
        Some(false),
        None,
    );
    let pjson = plugin_http_support::plugins_fixture::cleanup_plan_json_with_identities(
        store,
        &tid,
        stage,
        &[stage],
        files,
    );
    store
        .mark_boost_task_retained_with_paths(&tid, 1, 100, Some(&pjson), 1_700_000_010)
        .unwrap();
    (tid, pjson)
}

pub(super) async fn preview_token(
    env: &HttpEnv,
    task_id: &str,
    idem: &str,
) -> (String, i64, String) {
    let rev = env
        .state
        .store()
        .get_plugin(BOOST_PLUGIN_ID)
        .unwrap()
        .unwrap()
        .revision;
    let (st_p, _, prep_body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{BOOST_PLUGIN_ID}/commands"),
            Some(TOKEN),
            &[
                ("If-Match", &format!("\"{rev}\"")),
                ("Idempotency-Key", idem),
            ],
            Some(json!({
                "kind": "downloader.prepare-cleanup",
                "payload": { "task_ids": [task_id], "ttl_secs": 600 }
            })),
        ))
        .await;
    assert_eq!(st_p, StatusCode::ACCEPTED, "prepare={prep_body}");
    let prep_id: uuid::Uuid = prep_body["data"]["operation_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    api::run_plugin_command_for_test(&env.state, domain::PluginOperationId::from_uuid(prep_id))
        .unwrap();
    let prep_op = env
        .state
        .store()
        .get_plugin_operation_admin(prep_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        prep_op.operation.state,
        store::plugins::PluginOperationState::Succeeded,
        "prep={prep_op:?}"
    );
    let prep_res = prep_op.result_json.expect("prepare result");
    let handle = prep_res["plan_handle"].as_str().unwrap().to_string();
    let plan_rev = prep_res["revision"].as_i64().unwrap();
    let (st, _, body) = env
        .send(req_json(
            "GET",
            &format!(
                "/api/v1/plugins/{BOOST_PLUGIN_ID}/brush-cleanup-preview?plan_handle={handle}"
            ),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_eq!(st, StatusCode::OK, "preview={body}");
    (
        handle,
        plan_rev,
        body["data"]["confirmation_token"]
            .as_str()
            .unwrap()
            .to_string(),
    )
}

pub(super) async fn submit_delete(
    env: &HttpEnv,
    idem: &str,
    handle: &str,
    plan_rev: i64,
    token: &str,
) -> (StatusCode, serde_json::Value) {
    let rev = env
        .state
        .store()
        .get_plugin(BOOST_PLUGIN_ID)
        .unwrap()
        .unwrap()
        .revision;
    let (st, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{BOOST_PLUGIN_ID}/commands"),
            Some(TOKEN),
            &[
                ("If-Match", &format!("\"{rev}\"")),
                ("Idempotency-Key", idem),
            ],
            Some(json!({
                "kind": "downloader.delete-files",
                "payload": {
                    "host_file_plan_handle": handle,
                    "revision": plan_rev,
                    "confirmation_token": token
                }
            })),
        ))
        .await;
    (st, body)
}

#[tokio::test]
async fn review_38_cancel_after_replan() {
    let (env, site_id, dl_id, stage) = setup_env();
    let (f1, f2, f_norm) = (
        stage.join("Partial1.mkv"),
        stage.join("Partial2.mkv"),
        stage.join("NormalExp.mkv"),
    );
    std::fs::write(&f1, b"aaa").unwrap();
    std::fs::write(&f2, b"bbb").unwrap();
    std::fs::write(&f_norm, b"ccc").unwrap();
    let store = env.state.store();
    let (t_part, _) = seed_retained(
        &store,
        dl_id,
        site_id,
        &stage,
        "part-replan",
        "7777aaaa11111111111111111111111111111111",
        &[&f1, &f2],
    );
    let (t_norm, p_norm) = seed_retained(
        &store,
        dl_id,
        site_id,
        &stage,
        "norm-exp",
        "8888aaaa11111111111111111111111111111111",
        &[&f_norm],
    );
    let norm_fact = store.get_boost_task_fact(&t_norm).unwrap().unwrap();
    store
        .prepare_boost_cleanup_plan(&store::PrepareBoostCleanupPlanInput {
            task_fact_id: t_norm.clone(),
            expected_revision: norm_fact.revision,
            cleanup_plan_handle: "norm-exp-plan".into(),
            cleanup_plan_json: p_norm,
            ttl_secs: 600,
            now_utc: 1,
        })
        .unwrap();
    save_boost_config(
        &env.state,
        json!({ "sites": [site_id.to_string()], "auto_cleanup_files": true, "dry_run": false }),
    );
    let db = rusqlite::Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    db.execute_batch(&format!(
        "CREATE TRIGGER stop_one BEFORE UPDATE OF stage ON boost_cleanup_receipts
        WHEN NEW.task_fact_id='{t_part}' AND NEW.stage='deleting' AND json_array_length(NEW.deleted_paths_json)=1
        BEGIN SELECT RAISE(ABORT,'fixture: progress unavailable'); END;"
    ))
    .unwrap();
    run_boost_cycle_cmd(&env, site_id, dl_id, false, "c1-first").await;
    db.execute_batch("DROP TRIGGER stop_one").unwrap();
    assert!(!f_norm.exists());
    assert_eq!(
        store
            .get_boost_task_fact(&t_norm)
            .unwrap()
            .unwrap()
            .retained_bytes,
        0
    );
    assert_ne!(f1.exists(), f2.exists());
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    api::reconcile_plugin_pending_for_test(&env.state).unwrap();
    db.execute(
        "UPDATE boost_task_facts SET cleanup_plan_expires_at=1 WHERE task_fact_id=?1",
        [&t_part],
    )
    .unwrap();
    let (stale_h, stale_r, stale_t) = preview_token(&env, &t_part, "c1-prep-1").await;
    assert!(
        store
            .get_boost_task_fact(&t_part)
            .unwrap()
            .unwrap()
            .cleanup_reconfirm_required
    );
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    api::reconcile_plugin_pending_for_test(&env.state).unwrap();
    db.execute(
        "UPDATE boost_task_facts SET cleanup_plan_expires_at=1 WHERE task_fact_id=?1",
        [&t_part],
    )
    .unwrap();
    run_boost_cycle_cmd(&env, site_id, dl_id, false, "c1-after-cancel").await;
    assert_ne!(
        f1.exists(),
        f2.exists(),
        "remaining file must stay after cancel+restart+expire"
    );
    assert_eq!(
        store
            .get_boost_task_fact(&t_part)
            .unwrap()
            .unwrap()
            .retained_bytes,
        100
    );
    let (new_h, new_r, new_t) = preview_token(&env, &t_part, "c1-prep-2").await;
    assert_ne!(new_h, stale_h);
    let (st_stale, _) = submit_delete(&env, "c1-stale", &stale_h, stale_r, &stale_t).await;
    assert!(
        st_stale.is_client_error(),
        "stale token must be rejected: {st_stale}"
    );
    let (st_ok, ok_body) = submit_delete(&env, "c1-confirm", &new_h, new_r, &new_t).await;
    assert_eq!(st_ok, StatusCode::ACCEPTED, "confirm={ok_body}");
    let del_id: uuid::Uuid = ok_body["data"]["operation_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    api::run_plugin_command_for_test(&env.state, domain::PluginOperationId::from_uuid(del_id))
        .unwrap();
    assert!(!f1.exists() && !f2.exists());
    let done = store.get_boost_task_fact(&t_part).unwrap().unwrap();
    assert_eq!(done.retained_bytes, 0);
    assert!(!done.cleanup_reconfirm_required);
}

#[tokio::test]
async fn review_38_parent_multi_effect() {
    use store::download_operations::{
        BoostRunActionKind, BoostRunEffectStatus, CleanupAdmission, CleanupProgressWrite,
        CleanupReceiptOrigin, CleanupReceiptStage, CleanupSettleReceiptInput, CycleAttempt,
    };
    let (env, site_id, dl_id, stage) = setup_env();
    let store = env.state.store();
    let f2 = stage.join("Multi2.mkv");
    std::fs::write(&f2, b"data").unwrap();
    let (t2, p2) = seed_retained(
        &store,
        dl_id,
        site_id,
        &stage,
        "multi-2",
        "9999aaaa11111111111111111111111111111111",
        &[&f2],
    );
    let tf2 = store.get_boost_task_fact(&t2).unwrap().unwrap();
    let planned2 = store
        .prepare_boost_cleanup_plan(&store::PrepareBoostCleanupPlanInput {
            task_fact_id: t2.clone(),
            expected_revision: tf2.revision,
            cleanup_plan_handle: "multi-plan-2".into(),
            cleanup_plan_json: p2,
            ttl_secs: 600,
            now_utc: 1_700_000_100,
        })
        .unwrap();
    let rev = store.get_plugin(BOOST_PLUGIN_ID).unwrap().unwrap().revision;
    let (st, _, b) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{BOOST_PLUGIN_ID}/commands"),
            Some(TOKEN),
            &[("If-Match", &format!("\"{rev}\"")), ("Idempotency-Key", "multi-parent")],
            Some(json!({
                "kind": "boost.run",
                "payload": { "site_id": site_id.to_string(), "downloader_id": dl_id.to_string(), "dry_run": false }
            })),
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "body={b}");
    let parent_uuid: uuid::Uuid = b["data"]["operation_id"].as_str().unwrap().parse().unwrap();
    let parent_op = domain::PluginOperationId::from_uuid(parent_uuid);
    let parent = CycleAttempt {
        operation_id: parent_op,
        attempt: 1,
    };
    let child_op = domain::PluginOperationId::new().to_string();
    let now = api::job_loop::unix_now();
    store.start_boost_run_attempt(parent, now).unwrap();
    let seq1 = store
        .record_boost_run_effect_intent(
            parent,
            BoostRunActionKind::AutoCleanup,
            None,
            Some("done"),
            now,
        )
        .unwrap();
    store
        .update_boost_run_effect_status(parent, seq1, BoostRunEffectStatus::Settled, None, now)
        .unwrap();
    store
        .record_boost_run_effect_intent(
            parent,
            BoostRunActionKind::AutoCleanup,
            Some((&child_op, 1)),
            Some(&t2),
            now,
        )
        .unwrap();
    let prog = json!({
        "status": "deleting", "operation_id": child_op, "attempt": 1,
        "plan_handle": "multi-plan-2", "plan_revision": planned2.revision,
        "started": true, "deleted_paths": [], "deleted_count": 0, "total_targets": 1,
    })
    .to_string();
    let paths_json = serde_json::to_string(&[f2.to_string_lossy()]).unwrap();
    store
        .record_boost_cleanup_progress_with_receipt(&CleanupProgressWrite {
            operation_id: &child_op,
            attempt: 1,
            origin: CleanupReceiptOrigin::Auto,
            admission: CleanupAdmission::Automatic,
            plan_handle: "multi-plan-2",
            plan_revision: planned2.revision,
            stage: CleanupReceiptStage::Deleting,
            started: true,
            absence_verified: false,
            progress_json: &prog,
            paths_json: &paths_json,
            file_identities_json: None,
            deleted_paths_json: "[]",
            retained_bytes_before: 100,
            review_due_at: Some(now + 600),
            now_utc: now,
        })
        .unwrap();
    store
        .complete_boost_run_attempt(parent, r#"{"dry_run":false,"added":0}"#, now)
        .unwrap();
    let db = rusqlite::Connection::open(store.data_dir().join("app.db")).unwrap();
    db.execute(
        "UPDATE plugin_operations SET state='unknown', phase='worker-interrupted', revision=revision+1 WHERE operation_id=?1",
        [parent_uuid.to_string()],
    )
    .unwrap();
    db.execute(
        "UPDATE plugin_commands SET attempt=1, effect='unknown' WHERE operation_id=?1",
        [parent_uuid.to_string()],
    )
    .unwrap();
    let _ = api::run_plugin_reconcile_for_test(&env.state, parent_op);
    assert!(
        !store
            .get_plugin_operation_admin(parent_uuid)
            .unwrap()
            .unwrap()
            .operation
            .state
            .is_terminal()
    );
    store
        .settle_boost_cleanup_reconciled_with_receipt(
            "multi-plan-2",
            planned2.revision,
            now,
            &CleanupSettleReceiptInput {
                operation_id: &child_op,
                attempt: 1,
                origin: CleanupReceiptOrigin::Auto,
                admission: CleanupAdmission::Automatic,
                deleted_paths: &[],
                paths_json: &paths_json,
                file_identities_json: None,
                proof: "host-fs-verified",
            },
        )
        .unwrap();
    let _ = api::run_plugin_reconcile_for_test(&env.state, parent_op);
    let _ = api::run_plugin_reconcile_for_test(&env.state, parent_op);
    let after = store
        .get_plugin_operation_admin(parent_uuid)
        .unwrap()
        .unwrap()
        .operation;
    assert_eq!(
        after.state,
        store::plugins::PluginOperationState::Succeeded,
        "{after:?}"
    );
    assert_eq!(
        store
            .get_boost_task_fact(&t2)
            .unwrap()
            .unwrap()
            .retained_bytes,
        0
    );
    let plug = store.get_plugin(BOOST_PLUGIN_ID).unwrap().unwrap();
    let (st_dis, _, dis_b) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{BOOST_PLUGIN_ID}/disable"),
            Some(TOKEN),
            &[
                ("If-Match", &format!("\"{}\"", plug.revision)),
                ("Idempotency-Key", "multi-disable"),
            ],
            Some(json!({})),
        ))
        .await;
    assert!(
        st_dis.is_success(),
        "plugin must be disableable after parent settles: {st_dis} {dis_b}"
    );
}
