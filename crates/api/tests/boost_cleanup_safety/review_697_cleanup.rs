use super::*;

#[tokio::test]
async fn review_697_recovered_receipt() {
    after_unlink(true, false).await;
}

#[tokio::test]
async fn review_697_replanned() {
    after_unlink(false, true).await;
}

pub(super) async fn after_unlink(check_receipt: bool, replan: bool) {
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
            &[("idempotency-key", "r697-after-unlink")],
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
    assert!(!f.first.exists() && !f.second.exists(), "{op:?}");
    assert!(f.fact().cleanup_progress_json.is_some());
    assert_eq!(
        op.state,
        store::plugins::PluginOperationState::Unknown,
        "{op:?}"
    );
    if replan {
        db.execute(
            "UPDATE boost_task_facts SET cleanup_plan_expires_at=1 WHERE task_fact_id=?1",
            [&f.task],
        )
        .unwrap();
        let (st, body) = send_boost_cmd(
            &f.env,
            TOKEN,
            "r697-replan",
            "downloader.prepare-cleanup",
            json!({ "task_ids": [f.task] }),
        )
        .await;
        if st == StatusCode::ACCEPTED {
            let next: uuid::Uuid = body["data"]["operation_id"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            api::run_plugin_command_for_test(
                &f.env.state,
                domain::PluginOperationId::from_uuid(next),
            )
            .unwrap();
            let next_op = store
                .get_plugin_operation_admin(next)
                .unwrap()
                .unwrap()
                .operation;
            assert_ne!(
                next_op.state,
                store::plugins::PluginOperationState::Succeeded,
                "unsettled cleanup plan must not be overwritten: {next_op:?}"
            );
        }
    }
    db.execute_batch("DROP TRIGGER fail_finish").unwrap();
    api::reconcile_plugin_pending_for_test(&f.env.state).unwrap();
    let _ =
        api::run_plugin_reconcile_for_test(&f.env.state, domain::PluginOperationId::from_uuid(id));
    assert_eq!(
        f.fact().retained_bytes,
        0,
        "files removed but accounting not settled: {op:?}"
    );
    let op_after = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert_eq!(
        op_after.state,
        store::plugins::PluginOperationState::Succeeded
    );
    if check_receipt {
        let receipt = store
            .get_plugin_operation_admin(id)
            .unwrap()
            .unwrap()
            .result_json;
        let receipt = receipt.expect("reconciled delete-files operation must persist result_json");
        assert_eq!(receipt["kind"], json!("FileOperation"));
        assert_eq!(receipt["freed_bytes"], json!(8192));
        assert_eq!(receipt["task_id"], json!(f.task));
        let deleted_at = receipt["deleted_at"].as_i64().unwrap();
        // Replaying reconciliation must not mutate deleted_at or double-deduct bytes.
        store
            .with_writer(store::Db::App, |c| {
                c.execute(
                    "UPDATE plugin_operations SET state='unknown', phase='replay-check' WHERE operation_id=?1",
                    [id.to_string()],
                )?;
                c.execute(
                    "UPDATE plugin_commands SET effect='unknown' WHERE operation_id=?1",
                    [id.to_string()],
                )?;
                Ok(())
            })
            .unwrap();
        let _ = api::run_plugin_reconcile_for_test(
            &f.env.state,
            domain::PluginOperationId::from_uuid(id),
        );
        let replayed = store
            .get_plugin_operation_admin(id)
            .unwrap()
            .unwrap()
            .result_json
            .unwrap();
        assert_eq!(replayed["freed_bytes"], json!(8192));
        assert_eq!(replayed["deleted_at"].as_i64().unwrap(), deleted_at);
        assert_eq!(f.fact().retained_bytes, 0);
    }
}

#[tokio::test]
async fn review_697_absent_before_unlink() {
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
            &[("idempotency-key", "r697-absent")],
            Some(json!({ "kind": "downloader.delete-files", "payload": payload })),
        ))
        .await;
    let op_acc = assert_ok(st, &body, StatusCode::ACCEPTED);
    let id: uuid::Uuid = op_acc["operation_id"].as_str().unwrap().parse().unwrap();
    fs::remove_file(&f.first).unwrap();
    fs::remove_file(&f.second).unwrap();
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
        receipt["deleted_paths"].as_array().unwrap().len(),
        0,
        "must not claim pre-absent files were unlinked: {receipt}"
    );
}

#[tokio::test]
async fn review_697_cancel_during_preflight() {
    let f = Retained::new(Layout::Split, false).await;
    let payload = f.confirmation().await;
    let store = f.env.state.store();
    let (st, _, body) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/plugins/cm.boost/commands",
            Some(TOKEN),
            &[("idempotency-key", "r697-cancel-preflight")],
            Some(json!({ "kind": "downloader.delete-files", "payload": payload })),
        ))
        .await;
    let op_acc = assert_ok(st, &body, StatusCode::ACCEPTED);
    let id: uuid::Uuid = op_acc["operation_id"].as_str().unwrap().parse().unwrap();
    let gate = f.first.parent().unwrap();
    fs::write(gate.join("suspend"), b"").unwrap();
    let state = f.env.state.clone();
    let op = domain::PluginOperationId::from_uuid(id);
    let runner = std::thread::spawn(move || api::run_plugin_command_for_test(&state, op));
    let start = std::time::Instant::now();
    while !gate.join("waiting").exists() && start.elapsed().as_secs() < 3 {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(gate.join("waiting").exists());
    let rev = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation
        .revision;
    store
        .cancel_plugin_operation_admin(id, rev, api::job_loop::unix_now())
        .unwrap();
    let _ = api::run_plugin_reconcile_for_test(&f.env.state, op);
    let during = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert_eq!(
        during.state,
        store::plugins::PluginOperationState::Unknown,
        "reconcile must defer while worker guard is held: {during:?}"
    );
    fs::remove_file(gate.join("suspend")).unwrap();
    let result = runner.join().unwrap();
    let after = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert!(
        f.first.exists() && f.second.exists(),
        "first={}, second={}, during={during:?}, after={after:?}, result={result:?}",
        f.first.exists(),
        f.second.exists()
    );
    assert_eq!(fs::read(&f.first).unwrap(), BYTES);
    assert_eq!(fs::read(&f.second).unwrap(), BYTES);
    assert_eq!(f.fact().state, BoostTaskState::CleanupPlanned);
    assert_eq!(f.fact().retained_bytes, 8192);
    // Once the worker exits, reconciliation settles as Cancelled/NoEffect and releases reservation.
    let _ = api::run_plugin_reconcile_for_test(&f.env.state, op);
    let final_op = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert_eq!(
        final_op.state,
        store::plugins::PluginOperationState::Cancelled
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
    assert_eq!(
        reserved, 0,
        "Cancelled/NoEffect must release plan reservation"
    );
}

#[tokio::test]
async fn review_697_interrupted_prepare() {
    let f = Retained::new(Layout::Split, false).await;
    let payload = json!({ "task_ids": [f.task] });
    let store = f.env.state.store();
    let (st, _, body) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/plugins/cm.boost/commands",
            Some(TOKEN),
            &[("idempotency-key", "r697-int-prep")],
            Some(json!({ "kind": "downloader.prepare-cleanup", "payload": payload })),
        ))
        .await;
    let op_acc = assert_ok(st, &body, StatusCode::ACCEPTED);
    let id: uuid::Uuid = op_acc["operation_id"].as_str().unwrap().parse().unwrap();
    store
        .claim_plugin_command(
            id,
            op_acc["revision"].as_i64().unwrap(),
            op_acc["generation"].as_i64(),
            0,
            api::job_loop::unix_now(),
        )
        .unwrap();
    api::recover_plugin_startup_for_test(&f.env.state).unwrap();
    for _ in 0..2 {
        let _ = api::run_plugin_reconcile_for_test(
            &f.env.state,
            domain::PluginOperationId::from_uuid(id),
        );
    }
    f.assert_retained(8192);
    let op = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert!(op.state.is_terminal(), "{op:?}");
    assert_eq!(op.state, store::plugins::PluginOperationState::Cancelled);
}

#[tokio::test]
async fn review_697_interrupted_prepare_after_commit() {
    let f = Retained::new(Layout::Split, false).await;
    let payload = json!({ "task_ids": [f.task] });
    let store = f.env.state.store();
    let (st, _, body) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/plugins/cm.boost/commands",
            Some(TOKEN),
            &[("idempotency-key", "r697-int-prep-commit")],
            Some(json!({ "kind": "downloader.prepare-cleanup", "payload": payload })),
        ))
        .await;
    let op_acc = assert_ok(st, &body, StatusCode::ACCEPTED);
    let id: uuid::Uuid = op_acc["operation_id"].as_str().unwrap().parse().unwrap();
    api::run_plugin_command_for_test(&f.env.state, domain::PluginOperationId::from_uuid(id))
        .unwrap();
    let orig_result = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .result_json
        .expect("prepare result");
    let expected_handle = orig_result["plan_handle"].as_str().unwrap().to_string();
    // Simulate crash after Subscribe committed plan+receipt but before App wrote Succeeded+result.
    store
        .with_writer(store::Db::App, |c| {
            c.execute(
                "UPDATE plugin_operations SET state='unknown', phase='worker-interrupted' WHERE operation_id=?1",
                [id.to_string()],
            )?;
            c.execute(
                "UPDATE plugin_commands SET effect='unknown' WHERE operation_id=?1",
                [id.to_string()],
            )?;
            c.execute(
                "DELETE FROM plugin_operation_results WHERE operation_id=?1",
                [id.to_string()],
            )?;
            Ok(())
        })
        .unwrap();
    let _ =
        api::run_plugin_reconcile_for_test(&f.env.state, domain::PluginOperationId::from_uuid(id));
    let view = store.get_plugin_operation_admin(id).unwrap().unwrap();
    assert_eq!(
        view.operation.state,
        store::plugins::PluginOperationState::Succeeded
    );
    let recovered = view.result_json.expect("recovered prepare result");
    assert_eq!(recovered["plan_handle"], json!(expected_handle));
}

#[tokio::test]
async fn review_697_replace_after_intent() {
    let f = Retained::new(Layout::Split, false).await;
    let payload = f.confirmation().await;
    let store = f.env.state.store();
    let (st, _, body) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/plugins/cm.boost/commands",
            Some(TOKEN),
            &[("idempotency-key", "r697-replace-intent")],
            Some(json!({ "kind": "downloader.delete-files", "payload": payload })),
        ))
        .await;
    let op_acc = assert_ok(st, &body, StatusCode::ACCEPTED);
    let id: uuid::Uuid = op_acc["operation_id"].as_str().unwrap().parse().unwrap();
    let first_path = f.first.clone();
    let tmp_path = f.first.with_extension("replacement-tmp");
    let replacement = vec![9u8; BYTES.len()];
    let replacement_clone = replacement.clone();
    let replaced = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let replaced_flag = replaced.clone();
    f.env
        .state
        .plugins()
        .set_cleanup_intent_hook_for_test(Some(std::sync::Arc::new(move |handle| {
            let _ = handle;
            if !replaced_flag.swap(true, Ordering::SeqCst) {
                fs::write(&tmp_path, &replacement_clone).unwrap();
                fs::rename(&tmp_path, &first_path).unwrap();
            }
        })));
    api::run_plugin_command_for_test(&f.env.state, domain::PluginOperationId::from_uuid(id))
        .unwrap();
    f.env.state.plugins().set_cleanup_intent_hook_for_test(None);
    assert!(replaced.load(Ordering::SeqCst));
    assert_eq!(fs::read(&f.first).unwrap(), replacement);
    assert_eq!(fs::read(&f.second).unwrap(), BYTES);
    assert_eq!(f.fact().state, BoostTaskState::CleanupPlanned);
    assert_eq!(f.fact().retained_bytes, 8192);
    let _ =
        api::run_plugin_reconcile_for_test(&f.env.state, domain::PluginOperationId::from_uuid(id));
    assert_eq!(fs::read(&f.first).unwrap(), replacement);
    assert_eq!(fs::read(&f.second).unwrap(), BYTES);
    assert_eq!(f.fact().state, BoostTaskState::CleanupPlanned);
    assert_eq!(f.fact().retained_bytes, 8192);
    let op_after = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert_eq!(op_after.state, store::plugins::PluginOperationState::Failed);
    let reserved: i64 = store
        .with_read(store::Db::App, |c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM plugin_cleanup_plan_reservations WHERE operation_id=?1",
                [id.to_string()],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(reserved, 1, "Failed/Confirmed must keep plan reservation");
    let prog: Value =
        serde_json::from_str(f.fact().cleanup_progress_json.as_deref().unwrap()).unwrap();
    assert!(
        prog["deleted_paths"].as_array().unwrap().is_empty(),
        "replacement file must not be recorded as deleted: {prog}"
    );
}

#[tokio::test]
async fn review_5ee_cleanup_post_clean_replay() {
    let f = Retained::new(Layout::Split, false).await;
    let payload = f.confirmation().await;
    let store = f.env.state.store();
    let op = f.confirm(payload).await;
    assert_eq!(op["state"], "succeeded", "{op}");
    assert_eq!(f.fact().retained_bytes, 0);
    // Simulate crash leaving App op Unknown while Subscribe row is already cleaned.
    let id: uuid::Uuid = op["operation_id"].as_str().unwrap().parse().unwrap();
    store
        .with_writer(store::Db::App, |c| {
            c.execute(
                "UPDATE plugin_operations SET state='unknown', phase='cleanup-settlement-pending' WHERE operation_id=?1",
                [id.to_string()],
            )?;
            c.execute(
                "UPDATE plugin_commands SET effect='unknown' WHERE operation_id=?1",
                [id.to_string()],
            )?;
            Ok(())
        })
        .unwrap();
    let _ =
        api::run_plugin_reconcile_for_test(&f.env.state, domain::PluginOperationId::from_uuid(id));
    let op_after = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert_eq!(
        op_after.state,
        store::plugins::PluginOperationState::Succeeded
    );
    assert_eq!(f.fact().retained_bytes, 0);
}

#[path = "review_0d_cleanup.rs"]
mod review_0d_cleanup;
