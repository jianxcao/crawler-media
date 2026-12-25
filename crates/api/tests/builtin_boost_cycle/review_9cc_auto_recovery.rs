use super::*;

struct AutoRecoveryFixture {
    env: HttpEnv,
    site_id: domain::SiteId,
    dl_id: domain::DownloaderId,
    t_ok: String,
    f_ok: std::path::PathBuf,
}

async fn setup_auto_recovery_fixture() -> AutoRecoveryFixture {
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
    let store = env.state.store();
    let t_ok = seed_boost_task(
        store.as_ref(),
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
        store.as_ref(),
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
        store.as_ref(),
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
    seed_library_file_entry(store.as_ref(), &f_lib);
    for (tid, f) in [(&t_ok, &f_ok), (&t_hr, &f_hr), (&t_lib, &f_lib)] {
        let pjson = plugin_http_support::plugins_fixture::cleanup_plan_json_with_identities(
            &store,
            tid,
            &stage,
            &[&stage],
            &[f],
        );
        store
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
    AutoRecoveryFixture {
        env,
        site_id,
        dl_id,
        t_ok,
        f_ok,
    }
}

async fn submit_boost_run_op(
    fx: &AutoRecoveryFixture,
    idem: &str,
) -> (uuid::Uuid, domain::PluginOperationId) {
    let rev = fx
        .env
        .state
        .store()
        .get_plugin(BOOST_PLUGIN_ID)
        .unwrap()
        .unwrap()
        .revision;
    let (st, _, b) = fx
        .env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{BOOST_PLUGIN_ID}/commands"),
            Some(TOKEN),
            &[
                ("If-Match", &format!("\"{rev}\"")),
                ("Idempotency-Key", idem),
            ],
            Some(json!({
                "kind": "boost.run",
                "payload": {
                    "site_id": fx.site_id.to_string(),
                    "downloader_id": fx.dl_id.to_string(),
                    "dry_run": false
                }
            })),
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "body={b}");
    let id = b["data"]["operation_id"].as_str().unwrap().parse().unwrap();
    (id, domain::PluginOperationId::from_uuid(id))
}

#[tokio::test]
async fn review_9cc_online_parent() {
    let fx = setup_auto_recovery_fixture().await;
    let store = fx.env.state.store();
    let app = rusqlite::Connection::open(store.data_dir().join("app.db")).unwrap();
    app.execute_batch(
        "CREATE TRIGGER fail_parent BEFORE UPDATE OF state ON plugin_operations
        WHEN NEW.kind='boost.run' AND NEW.state='succeeded'
        BEGIN SELECT RAISE(ABORT,'fixture: parent unavailable'); END;",
    )
    .unwrap();
    let (id, op) = submit_boost_run_op(&fx, "r9cc-online").await;
    let _ = api::run_plugin_command_for_test(&fx.env.state, op);
    assert!(!fx.f_ok.exists());
    app.execute_batch("DROP TRIGGER fail_parent").unwrap();

    // Active worker guard must prevent online recovery from preempting.
    let guard = api::try_acquire_staged_op_for_test(&fx.env.state, id).unwrap();
    api::reconcile_plugin_pending_for_test(&fx.env.state).unwrap();
    let still_running = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert_eq!(
        still_running.state,
        store::plugins::PluginOperationState::Running,
        "{still_running:?}"
    );
    drop(guard);

    api::reconcile_plugin_pending_for_test(&fx.env.state).unwrap();
    api::reconcile_plugin_pending_for_test(&fx.env.state).unwrap();
    let _ = api::run_plugin_reconcile_for_test(&fx.env.state, op);
    let tf = store.get_boost_task_fact(&fx.t_ok).unwrap().unwrap();
    assert_eq!(tf.retained_bytes, 0);
    let parent = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert!(parent.state.is_terminal(), "{parent:?}");
    let (st_get, _, body) = fx
        .env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugin-operations/{id}"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_eq!(st_get, StatusCode::OK, "body={body}");
    assert!(body["data"]["result"].is_object(), "body={body}");
}

#[tokio::test]
async fn review_9cc_pending_parent() {
    let fx = setup_auto_recovery_fixture().await;
    let store = fx.env.state.store();
    let db = rusqlite::Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_finish BEFORE UPDATE OF state ON boost_task_facts
        WHEN NEW.state='cleaned' BEGIN SELECT RAISE(ABORT,'fixture: completion unavailable'); END;",
    )
    .unwrap();
    let (id, op) = submit_boost_run_op(&fx, "r9cc-pending").await;
    let _ = api::run_plugin_command_for_test(&fx.env.state, op);
    assert!(!fx.f_ok.exists());
    let parent = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert_eq!(
        store
            .get_boost_task_fact(&fx.t_ok)
            .unwrap()
            .unwrap()
            .retained_bytes,
        100
    );
    assert!(!parent.state.is_terminal(), "{parent:?}");

    db.execute_batch("DROP TRIGGER fail_finish").unwrap();
    api::recover_plugin_startup_for_test(&fx.env.state).unwrap();
    api::reconcile_plugin_pending_for_test(&fx.env.state).unwrap();
    let _ = api::run_plugin_reconcile_for_test(&fx.env.state, op);
    let _ = api::run_plugin_reconcile_for_test(&fx.env.state, op);
    assert_eq!(
        store
            .get_boost_task_fact(&fx.t_ok)
            .unwrap()
            .unwrap()
            .retained_bytes,
        0
    );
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
async fn review_9cc_completed_write() {
    let fx = setup_auto_recovery_fixture().await;
    let store = fx.env.state.store();
    let db = rusqlite::Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_finish BEFORE UPDATE OF status ON boost_run_attempts
        WHEN NEW.status='completed' BEGIN SELECT RAISE(ABORT,'fixture: completion unavailable'); END;",
    )
    .unwrap();
    let (id, op) = submit_boost_run_op(&fx, "r9cc-complete-write").await;
    let _ = api::run_plugin_command_for_test(&fx.env.state, op);
    assert!(!fx.f_ok.exists());
    db.execute_batch("DROP TRIGGER fail_finish").unwrap();
    assert_eq!(
        store
            .get_boost_task_fact(&fx.t_ok)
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
    assert_ne!(
        parent.effect,
        store::plugins::PluginEffectObservation::NoEffect,
        "{parent:?}"
    );

    // Repeated recovery is idempotent and must not double-settle or spawn downloads.
    api::recover_plugin_startup_for_test(&fx.env.state).unwrap();
    api::reconcile_plugin_pending_for_test(&fx.env.state).unwrap();
    let _ = api::run_plugin_reconcile_for_test(&fx.env.state, op);
    let _ = api::run_plugin_reconcile_for_test(&fx.env.state, op);
    let after = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert_eq!(
        after.state,
        store::plugins::PluginOperationState::Failed,
        "{after:?}"
    );
    assert_eq!(
        after.effect,
        store::plugins::PluginEffectObservation::Confirmed,
        "{after:?}"
    );
    assert_eq!(
        store
            .get_boost_task_fact(&fx.t_ok)
            .unwrap()
            .unwrap()
            .retained_bytes,
        0
    );
}
