use super::*;

#[tokio::test]
async fn review_0d_auto_recovery() {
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

    let f_ok = stage.join("AutoOk.mkv");
    let f_hr = stage.join("AutoHrUnknown.mkv");
    let f_lib = stage.join("AutoLib.mkv");
    for f in [&f_ok, &f_hr, &f_lib] {
        std::fs::write(f, b"data").unwrap();
    }
    let t_ok = seed_boost_task(
        env.state.store().as_ref(),
        dl_id,
        site_id,
        "auto-ok",
        "1111aaaa11111111111111111111111111111111",
        BoostTaskState::Seeding,
        100,
        0,
        Some(false),
        None,
    );
    let t_hr = seed_boost_task(
        env.state.store().as_ref(),
        dl_id,
        site_id,
        "auto-hr",
        "2222aaaa11111111111111111111111111111111",
        BoostTaskState::Seeding,
        100,
        0,
        None,
        None,
    );
    let t_lib = seed_boost_task(
        env.state.store().as_ref(),
        dl_id,
        site_id,
        "auto-lib",
        "3333aaaa11111111111111111111111111111111",
        BoostTaskState::Seeding,
        100,
        0,
        Some(false),
        None,
    );
    seed_library_file_entry(env.state.store().as_ref(), &f_lib);
    for (tid, f) in [(&t_ok, &f_ok), (&t_hr, &f_hr), (&t_lib, &f_lib)] {
        let pjson = plugin_http_support::plugins_fixture::cleanup_plan_json_with_identities(
            &env.state.store(),
            tid,
            &stage,
            &[&stage],
            &[f],
        );
        env.state
            .store()
            .mark_boost_task_retained_with_paths(tid, 1, 100, Some(&pjson), 1_700_000_010)
            .unwrap();
    }

    save_boost_config(
        &env.state,
        json!({ "sites": [site_id.to_string()], "auto_cleanup_files": true, "dry_run": true }),
    );
    run_boost_cycle_cmd(&env, site_id, dl_id, true, "auto-dry").await;
    assert!(f_ok.exists(), "dry_run=true must not delete files");

    save_boost_config(
        &env.state,
        json!({ "sites": [site_id.to_string()], "auto_cleanup_files": true, "dry_run": false }),
    );
    let store = env.state.store();
    let db = rusqlite::Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_finish BEFORE UPDATE OF state ON boost_task_facts
        WHEN NEW.state='cleaned' BEGIN SELECT RAISE(ABORT,'fixture: completion unavailable'); END;",
    )
    .unwrap();
    let rev = env
        .state
        .store()
        .get_plugin(BOOST_PLUGIN_ID)
        .unwrap()
        .unwrap()
        .revision;
    let (st, _, b) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{BOOST_PLUGIN_ID}/commands"),
            Some(TOKEN),
            &[
                ("If-Match", &format!("\"{rev}\"")),
                ("Idempotency-Key", "auto-live"),
            ],
            Some(json!({
                "kind": "boost.run",
                "payload": { "site_id": site_id.to_string(), "downloader_id": dl_id.to_string(), "dry_run": false }
            })),
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "body={b}");
    let live_id = b["data"]["operation_id"].as_str().unwrap().parse().unwrap();
    let live_op = domain::PluginOperationId::from_uuid(live_id);
    let _ = api::run_plugin_command_for_test(&env.state, live_op);
    assert!(!f_ok.exists(), "eligible retained file must be cleaned");
    let pending_parent = store
        .get_plugin_operation_admin(live_id)
        .unwrap()
        .unwrap()
        .operation;
    assert!(!pending_parent.state.is_terminal(), "{pending_parent:?}");
    db.execute_batch("DROP TRIGGER fail_finish").unwrap();
    db.execute(
        "UPDATE boost_task_facts SET cleanup_plan_expires_at=1 WHERE task_fact_id=?1",
        [&t_ok],
    )
    .unwrap();
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    api::reconcile_plugin_pending_for_test(&env.state).unwrap();
    run_boost_cycle_cmd(&env, site_id, dl_id, false, "auto-recover").await;
    assert!(f_hr.exists(), "hr_active=None must remain protected");
    assert!(
        f_lib.exists(),
        "library-referenced file must remain protected"
    );
    let fact = env
        .state
        .store()
        .get_boost_task_fact(&t_ok)
        .unwrap()
        .unwrap();
    assert_eq!(fact.state, BoostTaskState::Cleaned);
    assert_eq!(fact.retained_bytes, 0);
}

#[tokio::test]
async fn review_0d_auto_recovery_replaced_path() {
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
    let f_rep = stage.join("AutoReplace.mkv");
    std::fs::write(&f_rep, b"orig").unwrap();
    let t_rep = seed_boost_task(
        env.state.store().as_ref(),
        dl_id,
        site_id,
        "auto-rep",
        "4444aaaa11111111111111111111111111111111",
        BoostTaskState::Seeding,
        100,
        0,
        Some(false),
        None,
    );
    let pjson = plugin_http_support::plugins_fixture::cleanup_plan_json_with_identities(
        &env.state.store(),
        &t_rep,
        &stage,
        &[&stage],
        &[&f_rep],
    );
    env.state
        .store()
        .mark_boost_task_retained_with_paths(&t_rep, 1, 100, Some(&pjson), 1_700_000_010)
        .unwrap();
    save_boost_config(
        &env.state,
        json!({ "sites": [site_id.to_string()], "auto_cleanup_files": true, "dry_run": false }),
    );
    let tmp = f_rep.with_extension("new");
    let f_clone = f_rep.clone();
    env.state
        .plugins()
        .set_cleanup_intent_hook_for_test(Some(Arc::new(move |_| {
            std::fs::write(&tmp, b"replacement").unwrap();
            std::fs::rename(&tmp, &f_clone).unwrap();
        })));
    run_boost_cycle_cmd(&env, site_id, dl_id, false, "auto-replace").await;
    env.state.plugins().set_cleanup_intent_hook_for_test(None);
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    api::reconcile_plugin_pending_for_test(&env.state).unwrap();
    assert_eq!(std::fs::read(&f_rep).unwrap(), b"replacement");
    let fact = env
        .state
        .store()
        .get_boost_task_fact(&t_rep)
        .unwrap()
        .unwrap();
    assert_eq!(fact.state, BoostTaskState::CleanupPlanned);
    assert_eq!(fact.retained_bytes, 100);
    let prog: serde_json::Value =
        serde_json::from_str(fact.cleanup_progress_json.as_deref().unwrap()).unwrap();
    assert_eq!(prog["status"], json!("partial"));
    assert_eq!(prog["reconfirm_required"], json!(true));
    let op_id = prog["operation_id"].as_str().unwrap();
    let rec = env
        .state
        .store()
        .get_boost_cleanup_receipt(op_id, 1)
        .unwrap()
        .unwrap();
    assert_eq!(
        rec.stage,
        store::download_operations::CleanupReceiptStage::Partial
    );
    assert_eq!(
        rec.origin,
        store::download_operations::CleanupReceiptOrigin::Auto
    );
    assert!(rec.review_due_at.is_none());
}

#[tokio::test]
async fn review_0d_auto_and_manual_exclusive() {
    use store::download_operations::{
        CleanupProgressWrite as W, CleanupReceiptOrigin as O, CleanupReceiptStage as S,
    };
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let stage = dir.path().join("stage");
    std::fs::create_dir_all(&stage).unwrap();
    let dl = Arc::new(BoostTestDownloader::new(stage.clone()));
    let (state, site_id, dl_id) = setup_state(dir.path(), dl, None);
    let f = stage.join("Excl.mkv");
    std::fs::write(&f, b"data").unwrap();
    let tid = seed_boost_task(
        state.store().as_ref(),
        dl_id,
        site_id,
        "auto-excl",
        "5555aaaa11111111111111111111111111111111",
        BoostTaskState::Seeding,
        100,
        0,
        Some(false),
        None,
    );
    let pjson = plugin_http_support::plugins_fixture::cleanup_plan_json_with_identities(
        &state.store(),
        &tid,
        &stage,
        &[&stage],
        &[&f],
    );
    state
        .store()
        .mark_boost_task_retained_with_paths(&tid, 1, 100, Some(&pjson), 1_700_000_010)
        .unwrap();
    let fact = state.store().get_boost_task_fact(&tid).unwrap().unwrap();
    let planned = state
        .store()
        .prepare_boost_cleanup_plan(&store::PrepareBoostCleanupPlanInput {
            task_fact_id: tid.clone(),
            expected_revision: fact.revision,
            cleanup_plan_handle: "plan-excl".into(),
            cleanup_plan_json: pjson,
            ttl_secs: 600,
            now_utc: 1_700_000_100,
        })
        .unwrap();
    let canon = std::fs::canonicalize(&f).unwrap();
    let paths_json = serde_json::to_string(&[canon.to_string_lossy()]).unwrap();
    let prog = json!({
        "status": "entering", "operation_id": "op-auto-1", "attempt": 1,
        "plan_handle": "plan-excl", "plan_revision": planned.revision,
        "started": false, "deleted_paths": [], "deleted_count": 0, "total_targets": 1,
    })
    .to_string();
    let write = |op: &str, origin: O, stage: S, started: bool, due: Option<i64>, now: i64| {
        state
            .store()
            .record_boost_cleanup_progress_with_receipt(&W {
                operation_id: op,
                attempt: 1,
                origin,
                admission: store::download_operations::CleanupAdmission::Automatic,
                plan_handle: "plan-excl",
                plan_revision: planned.revision,
                stage,
                started,
                absence_verified: false,
                progress_json: &prog,
                paths_json: &paths_json,
                file_identities_json: None,
                deleted_paths_json: "[]",
                retained_bytes_before: 100,
                review_due_at: due,
                now_utc: now,
            })
    };
    write(
        "op-auto-1",
        O::Auto,
        S::Entering,
        false,
        Some(1_700_000_100),
        1_700_000_100,
    )
    .unwrap();
    assert!(
        write(
            "op-manual-2",
            O::Manual,
            S::Entering,
            false,
            None,
            1_700_000_101
        )
        .is_err(),
        "second executor must be rejected on same task/plan_revision"
    );
    assert!(
        write(
            "op-auto-1",
            O::Manual,
            S::Deleting,
            true,
            None,
            1_700_000_102
        )
        .is_err(),
        "origin must not change on existing receipt"
    );
}

#[tokio::test]
async fn review_38_partial_requires_reconfirmation() {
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
    let f_rep = stage.join("AutoReplace.mkv");
    std::fs::write(&f_rep, b"orig").unwrap();
    let second = stage.join("other.mkv");
    std::fs::write(&second, b"more").unwrap();
    let t_rep = seed_boost_task(
        env.state.store().as_ref(),
        dl_id,
        site_id,
        "auto-rep",
        "4444aaaa11111111111111111111111111111111",
        BoostTaskState::Seeding,
        100,
        0,
        Some(false),
        None,
    );
    let pjson = plugin_http_support::plugins_fixture::cleanup_plan_json_with_identities(
        &env.state.store(),
        &t_rep,
        &stage,
        &[&stage],
        &[&f_rep, &second],
    );
    env.state
        .store()
        .mark_boost_task_retained_with_paths(&t_rep, 1, 100, Some(&pjson), 1_700_000_010)
        .unwrap();
    save_boost_config(
        &env.state,
        json!({ "sites": [site_id.to_string()], "auto_cleanup_files": true, "dry_run": false }),
    );
    let store = env.state.store();
    let db = rusqlite::Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER stop_after_one BEFORE UPDATE OF stage ON boost_cleanup_receipts
        WHEN NEW.stage='deleting' AND json_array_length(NEW.deleted_paths_json)=1
        BEGIN SELECT RAISE(ABORT,'fixture: progress unavailable'); END;",
    )
    .unwrap();
    run_boost_cycle_cmd(&env, site_id, dl_id, false, "auto-first").await;
    db.execute_batch("DROP TRIGGER stop_after_one").unwrap();
    assert_ne!(f_rep.exists(), second.exists());
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    api::reconcile_plugin_pending_for_test(&env.state).unwrap();
    let fact = store.get_boost_task_fact(&t_rep).unwrap().unwrap();
    let prog: serde_json::Value =
        serde_json::from_str(fact.cleanup_progress_json.as_deref().unwrap()).unwrap();
    assert_eq!(prog["reconfirm_required"], json!(true));
    db.execute(
        "UPDATE boost_task_facts SET cleanup_plan_expires_at=1 WHERE task_fact_id=?1",
        [&t_rep],
    )
    .unwrap();
    run_boost_cycle_cmd(&env, site_id, dl_id, false, "auto-again").await;
    assert_ne!(
        f_rep.exists(),
        second.exists(),
        "one file must remain until confirmation"
    );
    let remaining_content = if f_rep.exists() {
        (std::fs::read(&f_rep).unwrap(), b"orig".as_slice())
    } else {
        (std::fs::read(&second).unwrap(), b"more".as_slice())
    };
    assert_eq!(remaining_content.0.as_slice(), remaining_content.1);
    assert_eq!(
        store
            .get_boost_task_fact(&t_rep)
            .unwrap()
            .unwrap()
            .retained_bytes,
        100
    );
    assert!(
        store
            .get_boost_task_fact(&t_rep)
            .unwrap()
            .unwrap()
            .cleanup_reconfirm_required
    );
}

#[tokio::test]
async fn review_38_cycle_parent() {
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

    let f_ok = stage.join("AutoOk.mkv");
    let f_hr = stage.join("AutoHrUnknown.mkv");
    let f_lib = stage.join("AutoLib.mkv");
    for f in [&f_ok, &f_hr, &f_lib] {
        std::fs::write(f, b"data").unwrap();
    }
    let t_ok = seed_boost_task(
        env.state.store().as_ref(),
        dl_id,
        site_id,
        "auto-ok",
        "1111aaaa11111111111111111111111111111111",
        BoostTaskState::Seeding,
        100,
        0,
        Some(false),
        None,
    );
    let t_hr = seed_boost_task(
        env.state.store().as_ref(),
        dl_id,
        site_id,
        "auto-hr",
        "2222aaaa11111111111111111111111111111111",
        BoostTaskState::Seeding,
        100,
        0,
        None,
        None,
    );
    let t_lib = seed_boost_task(
        env.state.store().as_ref(),
        dl_id,
        site_id,
        "auto-lib",
        "3333aaaa11111111111111111111111111111111",
        BoostTaskState::Seeding,
        100,
        0,
        Some(false),
        None,
    );
    seed_library_file_entry(env.state.store().as_ref(), &f_lib);
    for (tid, f) in [(&t_ok, &f_ok), (&t_hr, &f_hr), (&t_lib, &f_lib)] {
        let pjson = plugin_http_support::plugins_fixture::cleanup_plan_json_with_identities(
            &env.state.store(),
            tid,
            &stage,
            &[&stage],
            &[f],
        );
        env.state
            .store()
            .mark_boost_task_retained_with_paths(tid, 1, 100, Some(&pjson), 1_700_000_010)
            .unwrap();
    }

    save_boost_config(
        &env.state,
        json!({ "sites": [site_id.to_string()], "auto_cleanup_files": true, "dry_run": true }),
    );
    run_boost_cycle_cmd(&env, site_id, dl_id, true, "auto-dry").await;
    assert!(f_ok.exists(), "dry_run=true must not delete files");

    save_boost_config(
        &env.state,
        json!({ "sites": [site_id.to_string()], "auto_cleanup_files": true, "dry_run": false }),
    );
    let store = env.state.store();
    let db = rusqlite::Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_finish BEFORE UPDATE OF state ON boost_task_facts
        WHEN NEW.state='cleaned' BEGIN SELECT RAISE(ABORT,'fixture: completion unavailable'); END;",
    )
    .unwrap();
    let app = rusqlite::Connection::open(store.data_dir().join("app.db")).unwrap();
    app.execute_batch(
        "CREATE TRIGGER fail_parent BEFORE UPDATE OF state ON plugin_operations
        WHEN NEW.kind='boost.run' AND NEW.state='succeeded'
        BEGIN SELECT RAISE(ABORT,'fixture: parent unavailable'); END;",
    )
    .unwrap();
    let rev = env
        .state
        .store()
        .get_plugin(BOOST_PLUGIN_ID)
        .unwrap()
        .unwrap()
        .revision;
    let (st, _, b) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{BOOST_PLUGIN_ID}/commands"),
            Some(TOKEN),
            &[
                ("If-Match", &format!("\"{rev}\"")),
                ("Idempotency-Key", "auto-parent"),
            ],
            Some(json!({
                "kind": "boost.run",
                "payload": { "site_id": site_id.to_string(), "downloader_id": dl_id.to_string(), "dry_run": false }
            })),
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "body={b}");
    let id = b["data"]["operation_id"].as_str().unwrap().parse().unwrap();
    let op = domain::PluginOperationId::from_uuid(id);
    let _ = api::run_plugin_command_for_test(&env.state, op);
    assert!(!f_ok.exists());
    db.execute_batch("DROP TRIGGER fail_finish").unwrap();
    app.execute_batch("DROP TRIGGER fail_parent").unwrap();
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    api::reconcile_plugin_pending_for_test(&env.state).unwrap();
    let _ = api::run_plugin_reconcile_for_test(&env.state, op);
    assert_eq!(
        store
            .get_boost_task_fact(&t_ok)
            .unwrap()
            .unwrap()
            .retained_bytes,
        0
    );
    let parent = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert!(parent.state.is_terminal(), "{parent:?}");
}
