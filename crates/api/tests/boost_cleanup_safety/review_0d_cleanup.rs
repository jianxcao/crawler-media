use super::super::*;

#[tokio::test]
async fn review_0d_mixed_before_unlink() {
    let f = Retained::new(Layout::Split, false).await;
    let payload = f.confirmation().await;
    let store = f.env.state.store();
    let db = rusqlite::Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_finish BEFORE UPDATE OF state ON boost_task_facts
        WHEN NEW.state='cleaned' BEGIN SELECT RAISE(ABORT,'fixture: completion unavailable'); END;",
    )
    .unwrap();
    let (st, _, body) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/plugins/cm.boost/commands",
            Some(TOKEN),
            &[("idempotency-key", "r0d-mixed")],
            Some(json!({ "kind": "downloader.delete-files", "payload": payload })),
        ))
        .await;
    let op_acc = assert_ok(st, &body, StatusCode::ACCEPTED);
    let id: uuid::Uuid = op_acc["operation_id"].as_str().unwrap().parse().unwrap();
    let second = fs::canonicalize(&f.second).unwrap();
    fs::remove_file(&f.first).unwrap();
    api::run_plugin_command_for_test(&f.env.state, domain::PluginOperationId::from_uuid(id))
        .unwrap();
    let op = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert!(!f.first.exists() && !f.second.exists(), "{op:?}");
    assert!(f.fact().cleanup_progress_json.is_some());
    assert_eq!(
        op.state,
        store::plugins::PluginOperationState::Unknown,
        "{op:?}"
    );
    db.execute_batch("DROP TRIGGER fail_finish").unwrap();
    api::reconcile_plugin_pending_for_test(&f.env.state).unwrap();
    let _ =
        api::run_plugin_reconcile_for_test(&f.env.state, domain::PluginOperationId::from_uuid(id));
    assert_eq!(
        f.fact().retained_bytes,
        0,
        "pre-absent verified files must settle accounting: {op:?}"
    );
    let view = store.get_plugin_operation_admin(id).unwrap().unwrap();
    assert_eq!(
        view.operation.state,
        store::plugins::PluginOperationState::Succeeded
    );
    let receipt = view.result_json.expect("receipt required");
    assert_eq!(receipt["freed_bytes"], json!(8192));
    assert_eq!(
        receipt["deleted_paths"],
        json!([second]),
        "must not claim pre-absent files were unlinked: {receipt}"
    );
    let deleted_at = receipt["deleted_at"].as_i64().unwrap();
    let _ =
        api::run_plugin_reconcile_for_test(&f.env.state, domain::PluginOperationId::from_uuid(id));
    let replayed = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .result_json
        .unwrap();
    assert_eq!(replayed["deleted_paths"], json!([second]));
    assert_eq!(replayed["deleted_at"].as_i64().unwrap(), deleted_at);
}

#[tokio::test]
async fn review_0d_cancel_after_intent() {
    let f = Retained::new(Layout::Split, false).await;
    let payload = f.confirmation().await;
    let store = f.env.state.store();
    let (st, _, body) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/plugins/cm.boost/commands",
            Some(TOKEN),
            &[("idempotency-key", "r0d-cancel-intent")],
            Some(json!({ "kind": "downloader.delete-files", "payload": payload })),
        ))
        .await;
    let op_acc = assert_ok(st, &body, StatusCode::ACCEPTED);
    let id: uuid::Uuid = op_acc["operation_id"].as_str().unwrap().parse().unwrap();

    let hook_store = store.clone();
    f.env
        .state
        .plugins()
        .set_cleanup_intent_hook_for_test(Some(std::sync::Arc::new(move |_| {
            let rev = hook_store
                .get_plugin_operation_admin(id)
                .unwrap()
                .unwrap()
                .operation
                .revision;
            hook_store
                .cancel_plugin_operation_admin(id, rev, api::job_loop::unix_now())
                .unwrap();
        })));
    let op = domain::PluginOperationId::from_uuid(id);
    let _ = api::run_plugin_command_for_test(&f.env.state, op);
    f.env.state.plugins().set_cleanup_intent_hook_for_test(None);
    for _ in 0..2 {
        let _ = api::run_plugin_reconcile_for_test(&f.env.state, op);
    }
    let view = store.get_plugin_operation_admin(id).unwrap().unwrap();
    assert_eq!(
        view.operation.state,
        store::plugins::PluginOperationState::Cancelled
    );
    assert_eq!(fs::read(&f.first).unwrap(), BYTES);
    assert_eq!(fs::read(&f.second).unwrap(), BYTES);
    assert_eq!(f.fact().state, BoostTaskState::CleanupPlanned);
    assert_eq!(f.fact().retained_bytes, 8192);
    let rec = store
        .get_boost_cleanup_receipt(&id.to_string(), 1)
        .unwrap()
        .unwrap();
    assert_eq!(
        rec.stage,
        store::download_operations::CleanupReceiptStage::NoEffect
    );
    assert!(f.fact().cleanup_progress_json.is_none());
    let db = rusqlite::Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    db.execute(
        "UPDATE boost_task_facts SET cleanup_plan_expires_at=1 WHERE task_fact_id=?1",
        [&f.task],
    )
    .unwrap();
    let (st, body) = send_boost_cmd(
        &f.env,
        TOKEN,
        "r0d-new-plan",
        "downloader.prepare-cleanup",
        json!({ "task_ids": [f.task] }),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let next: uuid::Uuid = body["data"]["operation_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let _ =
        api::run_plugin_command_for_test(&f.env.state, domain::PluginOperationId::from_uuid(next));
    let next_op = store
        .get_plugin_operation_admin(next)
        .unwrap()
        .unwrap()
        .operation;
    assert_eq!(
        next_op.state,
        store::plugins::PluginOperationState::Succeeded,
        "{next_op:?}"
    );
}

#[tokio::test]
async fn review_0d_no_effect_write_failure_keeps_unknown() {
    let f = Retained::new(Layout::Split, false).await;
    let payload = f.confirmation().await;
    let store = f.env.state.store();
    let (st, _, body) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/plugins/cm.boost/commands",
            Some(TOKEN),
            &[("idempotency-key", "r0d-no-effect-fail")],
            Some(json!({ "kind": "downloader.delete-files", "payload": payload })),
        ))
        .await;
    let op_acc = assert_ok(st, &body, StatusCode::ACCEPTED);
    let id: uuid::Uuid = op_acc["operation_id"].as_str().unwrap().parse().unwrap();

    let hook_store = store.clone();
    f.env
        .state
        .plugins()
        .set_cleanup_intent_hook_for_test(Some(std::sync::Arc::new(move |_| {
            let rev = hook_store
                .get_plugin_operation_admin(id)
                .unwrap()
                .unwrap()
                .operation
                .revision;
            hook_store
                .cancel_plugin_operation_admin(id, rev, api::job_loop::unix_now())
                .unwrap();
        })));
    let op = domain::PluginOperationId::from_uuid(id);
    let _ = api::run_plugin_command_for_test(&f.env.state, op);
    f.env.state.plugins().set_cleanup_intent_hook_for_test(None);

    let db = rusqlite::Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_no_effect BEFORE UPDATE OF stage ON boost_cleanup_receipts
         WHEN NEW.stage='no_effect'
         BEGIN SELECT RAISE(ABORT,'fixture: no_effect unavailable'); END;",
    )
    .unwrap();
    let _ = api::run_plugin_reconcile_for_test(&f.env.state, op);
    let mid = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert_eq!(
        mid.state,
        store::plugins::PluginOperationState::Unknown,
        "App must keep Unknown when no_effect receipt write fails: {mid:?}"
    );
    let reserved: i64 = store
        .with_read(store::Db::App, |c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM plugin_cleanup_plan_reservations WHERE operation_id=?1",
                [id.to_string()],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(reserved, 1);

    db.execute_batch("DROP TRIGGER fail_no_effect").unwrap();
    let _ = api::run_plugin_reconcile_for_test(&f.env.state, op);
    let done = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert_eq!(done.state, store::plugins::PluginOperationState::Cancelled);
    assert_eq!(fs::read(&f.first).unwrap(), BYTES);
    assert_eq!(fs::read(&f.second).unwrap(), BYTES);
}

fn try_prepare_paths(
    store: &store::Store,
    task: &str,
    expected_revision: i64,
    op_id: &str,
    handle: &str,
    paths: &[String],
    now: i64,
) -> Result<
    (
        store::download_operations::BoostTaskFactRecord,
        Option<Value>,
    ),
    store::StoreError,
> {
    use store::download_operations::{
        CleanupAdmission, CleanupReceiptOrigin, PrepareBoostCleanupPlanInput, PrepareReceiptMeta,
    };
    let paths_json = serde_json::to_string(paths).unwrap();
    store.prepare_boost_cleanup_plan_with_receipt(
        &PrepareBoostCleanupPlanInput {
            task_fact_id: task.to_string(),
            expected_revision,
            cleanup_plan_handle: handle.to_string(),
            cleanup_plan_json: json!({ "paths": paths }).to_string(),
            ttl_secs: 600,
            now_utc: now,
        },
        CleanupAdmission::ManualPreview,
        Some(&PrepareReceiptMeta {
            operation_id: op_id,
            attempt: 1,
            origin: CleanupReceiptOrigin::Manual,
            paths_json: &paths_json,
        }),
    )
}

#[tokio::test]
async fn review_0d_result_size() {
    use store::download_operations::build_file_operation_result;
    const MAX_BYTES: usize = 1_048_576;
    let f = Retained::new(Layout::Split, false).await;
    let store = f.env.state.store();
    let fact = f.fact();
    let now = api::job_loop::unix_now();

    // 1. Large batch of 4500 long paths must be rejected without mutating plan state.
    let paths: Vec<String> = (0..4500)
        .map(|n| format!("/tmp/{n:04}-{}.mkv", "x".repeat(230)))
        .collect();
    let op_id = uuid::Uuid::new_v4().to_string();
    let plan_handle = uuid::Uuid::new_v4().to_string();
    assert!(
        try_prepare_paths(
            &store,
            &f.task,
            fact.revision,
            &op_id,
            &plan_handle,
            &paths,
            now
        )
        .is_err(),
        "oversized cleanup plan must be rejected"
    );
    let after = f.fact();
    assert_eq!(after.revision, fact.revision);
    assert_eq!(after.cleanup_plan_handle, fact.cleanup_plan_handle);
    f.assert_retained(8192);

    // 2. JSON-escaped chars (quotes, backslashes, multibyte) count encoded bytes.
    let escaped_paths: Vec<String> = (0..4200)
        .map(|n| format!("/tmp/{n:04}-\"a\\b-电影-{}.mkv", "z".repeat(220)))
        .collect();
    assert!(
        try_prepare_paths(
            &store,
            &f.task,
            fact.revision,
            &op_id,
            &uuid::Uuid::new_v4().to_string(),
            &escaped_paths,
            now
        )
        .is_err(),
        "escaped/multibyte oversized cleanup plan must be rejected"
    );

    // 3. Exact upper-bound test: MAX_BYTES allowed, MAX_BYTES + 1 rejected with no side effects.
    let db = rusqlite::Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    db.execute(
        "UPDATE boost_task_facts SET cleanup_plan_expires_at=1 WHERE task_fact_id=?1",
        [&f.task],
    )
    .unwrap();
    let boundary_op = uuid::Uuid::new_v4().to_string();
    let boundary_handle = uuid::Uuid::new_v4().to_string();
    let probe = build_file_operation_result(
        &boundary_op,
        &boundary_handle,
        &f.task,
        fact.downloader_id,
        &["/".to_string()],
        fact.retained_bytes,
        i64::MAX,
        "host-fs-verified",
    );
    let overhead = serde_json::to_vec(&probe).unwrap().len() - 1;
    let exact_paths = vec!["a".repeat(MAX_BYTES - overhead)];
    let over_paths = vec!["a".repeat(MAX_BYTES - overhead + 1)];
    let fact_before = f.fact();
    assert!(
        try_prepare_paths(
            &store,
            &f.task,
            fact_before.revision,
            &boundary_op,
            &boundary_handle,
            &over_paths,
            now
        )
        .is_err(),
        "MAX_BYTES + 1 must be rejected"
    );
    assert_eq!(f.fact().revision, fact_before.revision);

    let exact_ok = try_prepare_paths(
        &store,
        &f.task,
        fact_before.revision,
        &boundary_op,
        &boundary_handle,
        &exact_paths,
        now,
    )
    .expect("exact MAX_BYTES must be accepted");
    let prepare_val = exact_ok.1.expect("prepare result");
    assert!(serde_json::to_vec(&prepare_val).unwrap().len() <= MAX_BYTES);
}

#[tokio::test]
async fn review_38_entering_drift() {
    let f = Retained::new(Layout::Split, false).await;
    let payload = f.confirmation().await;
    let store = f.env.state.store();
    let db = rusqlite::Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_finish BEFORE UPDATE OF stage ON boost_cleanup_receipts
        WHEN NEW.stage IN ('deleting','no_effect') BEGIN SELECT RAISE(ABORT,'fixture: completion unavailable'); END;",
    )
    .unwrap();
    let (st, _, body) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/plugins/cm.boost/commands",
            Some(TOKEN),
            &[("idempotency-key", "r38-entering")],
            Some(json!({ "kind": "downloader.delete-files", "payload": payload })),
        ))
        .await;
    let op_acc = assert_ok(st, &body, StatusCode::ACCEPTED);
    let id: uuid::Uuid = op_acc["operation_id"].as_str().unwrap().parse().unwrap();
    api::run_plugin_command_for_test(&f.env.state, domain::PluginOperationId::from_uuid(id))
        .unwrap();
    let op = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert!(f.first.exists() && f.second.exists(), "{op:?}");
    assert!(f.fact().cleanup_progress_json.is_some());
    assert_eq!(
        op.state,
        store::plugins::PluginOperationState::Unknown,
        "{op:?}"
    );
    db.execute_batch("DROP TRIGGER fail_finish").unwrap();
    fs::remove_file(&f.first).unwrap();
    api::reconcile_plugin_pending_for_test(&f.env.state).unwrap();
    let _ =
        api::run_plugin_reconcile_for_test(&f.env.state, domain::PluginOperationId::from_uuid(id));
    assert_eq!(fs::read(&f.second).unwrap(), BYTES);
    assert_eq!(f.fact().retained_bytes, 8192);
    let after = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert_eq!(
        after.state,
        store::plugins::PluginOperationState::Cancelled,
        "{after:?}"
    );
    // Re-prepare after plan expiry must not be blocked by the cancelled old receipt.
    db.execute(
        "UPDATE boost_task_facts SET cleanup_plan_expires_at=1 WHERE task_fact_id=?1",
        [&f.task],
    )
    .unwrap();
    let (st_p, _, body_p) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/plugins/cm.boost/commands",
            Some(TOKEN),
            &[("idempotency-key", "r38-entering-reprep")],
            Some(json!({ "kind": "downloader.prepare-cleanup", "payload": { "task_ids": [f.task] } })),
        ))
        .await;
    let re_acc = assert_ok(st_p, &body_p, StatusCode::ACCEPTED);
    let re_id: uuid::Uuid = re_acc["operation_id"].as_str().unwrap().parse().unwrap();
    api::run_plugin_command_for_test(&f.env.state, domain::PluginOperationId::from_uuid(re_id))
        .unwrap();
    let re_op = store
        .get_plugin_operation_admin(re_id)
        .unwrap()
        .unwrap()
        .operation;
    assert_eq!(
        re_op.state,
        store::plugins::PluginOperationState::Succeeded,
        "re-prepare after cancelled entering drift must succeed: {re_op:?}"
    );
}

#[tokio::test]
async fn review_38_deleting_drift() {
    let f = Retained::new(Layout::Split, false).await;
    let payload = f.confirmation().await;
    let store = f.env.state.store();
    let db = rusqlite::Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_after_start BEFORE UPDATE OF stage ON boost_cleanup_receipts
        WHEN NEW.stage = 'deleting' AND json_array_length(NEW.deleted_paths_json) = 1
        BEGIN SELECT RAISE(ABORT,'fixture: progress unavailable'); END;",
    )
    .unwrap();
    let (st, _, body) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/plugins/cm.boost/commands",
            Some(TOKEN),
            &[("idempotency-key", "r38-deleting")],
            Some(json!({ "kind": "downloader.delete-files", "payload": payload })),
        ))
        .await;
    let op_acc = assert_ok(st, &body, StatusCode::ACCEPTED);
    let id: uuid::Uuid = op_acc["operation_id"].as_str().unwrap().parse().unwrap();
    let op_id = domain::PluginOperationId::from_uuid(id);
    let _ = api::run_plugin_command_for_test(&f.env.state, op_id);
    db.execute_batch("DROP TRIGGER fail_after_start").unwrap();
    assert_ne!(f.first.exists(), f.second.exists());
    let rec = store
        .get_boost_cleanup_receipt(&op_id.to_string(), 1)
        .unwrap()
        .unwrap();
    assert!(rec.started);
    api::recover_plugin_startup_for_test(&f.env.state).unwrap();
    api::reconcile_plugin_pending_for_test(&f.env.state).unwrap();
    let _ = api::run_plugin_reconcile_for_test(&f.env.state, op_id);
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
    let rec_after = store
        .get_boost_cleanup_receipt(&op_id.to_string(), 1)
        .unwrap()
        .unwrap();
    assert_eq!(
        rec_after.stage,
        store::download_operations::CleanupReceiptStage::Partial
    );
    assert!(f.fact().cleanup_reconfirm_required);
    assert_eq!(f.fact().retained_bytes, 8192);
}

#[tokio::test]
async fn review_38_app_gap() {
    let f = Retained::new(Layout::Split, false).await;
    let payload = f.confirmation().await;
    let store = f.env.state.store();
    let db = rusqlite::Connection::open(store.data_dir().join("app.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_finish BEFORE UPDATE OF state ON plugin_operations
        WHEN NEW.state='succeeded' AND NEW.kind='downloader.delete-files' BEGIN SELECT RAISE(ABORT,'fixture: completion unavailable'); END;",
    )
    .unwrap();
    let (st, _, body) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/plugins/cm.boost/commands",
            Some(TOKEN),
            &[("idempotency-key", "r38-app-gap")],
            Some(json!({ "kind": "downloader.delete-files", "payload": payload })),
        ))
        .await;
    let op_acc = assert_ok(st, &body, StatusCode::ACCEPTED);
    let id: uuid::Uuid = op_acc["operation_id"].as_str().unwrap().parse().unwrap();
    let op = domain::PluginOperationId::from_uuid(id);
    let _ = api::run_plugin_command_for_test(&f.env.state, op);
    assert!(!f.first.exists() && !f.second.exists());
    assert_eq!(f.fact().retained_bytes, 0);
    db.execute_batch("DROP TRIGGER fail_finish").unwrap();
    api::reconcile_plugin_pending_for_test(&f.env.state).unwrap();
    let _ = api::run_plugin_reconcile_for_test(&f.env.state, op);
    let view = store.get_plugin_operation_admin(id).unwrap().unwrap();
    assert_eq!(
        view.operation.state,
        store::plugins::PluginOperationState::Succeeded
    );
    assert_eq!(view.result_json.unwrap()["freed_bytes"], json!(8192));
}

#[tokio::test]
async fn review_38_running_cleanup_busy() {
    let f = Retained::new(Layout::Split, false).await;
    let payload = f.confirmation().await;
    let store = f.env.state.store();
    let db = rusqlite::Connection::open(store.data_dir().join("app.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_del_finish BEFORE UPDATE OF state ON plugin_operations
        WHEN NEW.state='succeeded' AND NEW.kind='downloader.delete-files' BEGIN SELECT RAISE(ABORT,'fixture: completion unavailable'); END;",
    )
    .unwrap();
    let (st, _, body) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/plugins/cm.boost/commands",
            Some(TOKEN),
            &[("idempotency-key", "r38-busy")],
            Some(json!({ "kind": "downloader.delete-files", "payload": payload })),
        ))
        .await;
    let op_acc = assert_ok(st, &body, StatusCode::ACCEPTED);
    let id: uuid::Uuid = op_acc["operation_id"].as_str().unwrap().parse().unwrap();
    let op = domain::PluginOperationId::from_uuid(id);
    let _ = api::run_plugin_command_for_test(&f.env.state, op);
    db.execute_batch("DROP TRIGGER fail_del_finish").unwrap();
    // While the execution guard is held, online scan MUST leave the operation Running.
    let guard = api::try_acquire_staged_op_for_test(&f.env.state, id).expect("guard free");
    api::reconcile_plugin_pending_for_test(&f.env.state).unwrap();
    let during = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert_eq!(during.state, store::plugins::PluginOperationState::Running);
    drop(guard);
    // After release, repeated online scans converge identically.
    api::reconcile_plugin_pending_for_test(&f.env.state).unwrap();
    let after1 = store.get_plugin_operation_admin(id).unwrap().unwrap();
    assert_eq!(
        after1.operation.state,
        store::plugins::PluginOperationState::Succeeded
    );
    api::reconcile_plugin_pending_for_test(&f.env.state).unwrap();
    let after2 = store.get_plugin_operation_admin(id).unwrap().unwrap();
    assert_eq!(
        after2.operation.state,
        store::plugins::PluginOperationState::Succeeded
    );
    assert_eq!(after2.result_json.unwrap()["freed_bytes"], json!(8192));

    // Cover prepare-cleanup write failure leaving Running as well.
    let f2 = Retained::new(Layout::Split, false).await;
    let store2 = f2.env.state.store();
    let db2 = rusqlite::Connection::open(store2.data_dir().join("app.db")).unwrap();
    db2.execute_batch(
        "CREATE TRIGGER fail_prep_finish BEFORE UPDATE OF state ON plugin_operations
        WHEN NEW.state='succeeded' AND NEW.kind='downloader.prepare-cleanup' BEGIN SELECT RAISE(ABORT,'fixture: completion unavailable'); END;",
    )
    .unwrap();
    let (st_p, _, body_p) = f2
        .env
        .send(req_json(
            "POST",
            "/api/v1/plugins/cm.boost/commands",
            Some(TOKEN),
            &[("idempotency-key", "r38-prep-busy")],
            Some(json!({ "kind": "downloader.prepare-cleanup", "payload": { "task_ids": [f2.task] } })),
        ))
        .await;
    let prep_acc = assert_ok(st_p, &body_p, StatusCode::ACCEPTED);
    let prep_id: uuid::Uuid = prep_acc["operation_id"].as_str().unwrap().parse().unwrap();
    let prep_op = domain::PluginOperationId::from_uuid(prep_id);
    let _ = api::run_plugin_command_for_test(&f2.env.state, prep_op);
    assert_eq!(
        store2
            .get_plugin_operation_admin(prep_id)
            .unwrap()
            .unwrap()
            .operation
            .state,
        store::plugins::PluginOperationState::Running
    );
    db2.execute_batch("DROP TRIGGER fail_prep_finish").unwrap();
    api::reconcile_plugin_pending_for_test(&f2.env.state).unwrap();
    let prep_done = store2.get_plugin_operation_admin(prep_id).unwrap().unwrap();
    assert_eq!(
        prep_done.operation.state,
        store::plugins::PluginOperationState::Succeeded
    );
    assert!(prep_done.result_json.unwrap()["plan_handle"].is_string());
}
