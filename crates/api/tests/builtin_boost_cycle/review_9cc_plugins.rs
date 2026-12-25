use super::review_38_plugins::{preview_token, seed_retained, setup_env, submit_delete};
use super::*;

async fn setup_reconfirmed_entering(
    env: &HttpEnv,
    site_id: domain::SiteId,
    dl_id: domain::DownloaderId,
    stage: &std::path::Path,
    tag: &str,
    hash: &str,
) -> (String, std::path::PathBuf, std::path::PathBuf, uuid::Uuid) {
    let f1 = stage.join(format!("{tag}-1.mkv"));
    let f2 = stage.join(format!("{tag}-2.mkv"));
    std::fs::write(&f1, b"aaa").unwrap();
    std::fs::write(&f2, b"bbb").unwrap();
    let store = env.state.store();
    let (t_part, _) = seed_retained(&store, dl_id, site_id, stage, tag, hash, &[&f1, &f2]);
    save_boost_config(
        &env.state,
        json!({ "sites": [site_id.to_string()], "auto_cleanup_files": true, "dry_run": false }),
    );
    let db = rusqlite::Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    db.execute_batch(&format!(
        "CREATE TRIGGER stop_one_{tag} BEFORE UPDATE OF stage ON boost_cleanup_receipts
        WHEN NEW.task_fact_id='{t_part}' AND NEW.stage='deleting' AND json_array_length(NEW.deleted_paths_json)=1
        BEGIN SELECT RAISE(ABORT,'fixture: progress unavailable'); END;"
    ))
    .unwrap();
    run_boost_cycle_cmd(env, site_id, dl_id, false, &format!("{tag}-first")).await;
    db.execute_batch(&format!("DROP TRIGGER stop_one_{tag}"))
        .unwrap();
    assert_ne!(f1.exists(), f2.exists());
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    api::reconcile_plugin_pending_for_test(&env.state).unwrap();
    db.execute(
        "UPDATE boost_task_facts SET cleanup_plan_expires_at=1 WHERE task_fact_id=?1",
        [&t_part],
    )
    .unwrap();
    let (stale_h, stale_r, stale_t) = preview_token(env, &t_part, &format!("{tag}-prep-1")).await;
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
    let (new_h, new_r, new_t) = preview_token(env, &t_part, &format!("{tag}-prep-2")).await;
    let (st_stale, _) =
        submit_delete(env, &format!("{tag}-stale"), &stale_h, stale_r, &stale_t).await;
    assert!(
        st_stale.is_client_error(),
        "stale token must fail: {st_stale}"
    );
    let (st_ok, ok_body) =
        submit_delete(env, &format!("{tag}-confirm"), &new_h, new_r, &new_t).await;
    assert_eq!(st_ok, StatusCode::ACCEPTED, "confirm={ok_body}");
    let del_id: uuid::Uuid = ok_body["data"]["operation_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    db.execute_batch(&format!(
        "CREATE TRIGGER fail_enter_{tag} BEFORE UPDATE OF stage ON boost_cleanup_receipts
        WHEN NEW.operation_id='{del_id}' AND NEW.stage IN ('deleting','no_effect')
        BEGIN SELECT RAISE(ABORT,'fixture: write unavailable'); END;"
    ))
    .unwrap();
    api::run_plugin_command_for_test(&env.state, domain::PluginOperationId::from_uuid(del_id))
        .unwrap();
    db.execute_batch(&format!("DROP TRIGGER fail_enter_{tag}"))
        .unwrap();
    (t_part, f1, f2, del_id)
}

#[tokio::test]
async fn review_9cc_reconfirm_absent() {
    let (env, site_id, dl_id, stage) = setup_env();
    let store = env.state.store();
    let (t_part, f1, f2, del_id) = setup_reconfirmed_entering(
        &env,
        site_id,
        dl_id,
        &stage,
        "reconfok",
        "7777aaaa11111111111111111111111111111111",
    )
    .await;
    assert_ne!(f1.exists(), f2.exists());
    let remaining = if f1.exists() { &f1 } else { &f2 };
    std::fs::remove_file(remaining).unwrap();
    for _ in 0..2 {
        api::recover_plugin_startup_for_test(&env.state).unwrap();
        api::reconcile_plugin_pending_for_test(&env.state).unwrap();
        let _ = api::run_plugin_reconcile_for_test(
            &env.state,
            domain::PluginOperationId::from_uuid(del_id),
        );
    }
    let op = store
        .get_plugin_operation_admin(del_id)
        .unwrap()
        .unwrap()
        .operation;
    assert!(op.state.is_terminal(), "{op:?}");
    let done = store.get_boost_task_fact(&t_part).unwrap().unwrap();
    assert_eq!(done.retained_bytes, 0);
    assert!(!done.cleanup_reconfirm_required);
    let rec = store
        .get_boost_cleanup_receipt(&del_id.to_string(), 1)
        .unwrap()
        .unwrap();
    let res: serde_json::Value = serde_json::from_str(rec.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(
        res["deleted_paths"],
        json!([]),
        "external removal must not populate deleted_paths: {res}"
    );
    assert_eq!(
        res["freed_bytes"],
        json!(100),
        "freed_bytes must not double-count: {res}"
    );

    // Wrong-attempt control cannot borrow confirmation from attempt 1.
    assert!(
        store
            .settle_boost_cleanup_reconciled_with_receipt(
                rec.plan_handle.as_deref().unwrap(),
                rec.plan_revision.unwrap(),
                api::job_loop::unix_now(),
                &store::download_operations::CleanupSettleReceiptInput {
                    operation_id: &del_id.to_string(),
                    attempt: 2,
                    origin: store::download_operations::CleanupReceiptOrigin::Manual,
                    admission: store::download_operations::CleanupAdmission::ManualPreview,
                    deleted_paths: &[],
                    paths_json: &rec.paths_json,
                    file_identities_json: rec.file_identities_json.as_deref(),
                    proof: "host-fs-verified",
                },
            )
            .is_err()
    );
}

#[tokio::test]
async fn review_9cc_reconfirm_absent_controls() {
    let (env, site_id, dl_id, stage) = setup_env();
    let store = env.state.store();
    let (t_part, f1, f2, del_id) = setup_reconfirmed_entering(
        &env,
        site_id,
        dl_id,
        &stage,
        "reconfctl",
        "7777bbbb11111111111111111111111111111111",
    )
    .await;
    let remaining = if f1.exists() { &f1 } else { &f2 };
    std::fs::remove_file(remaining).unwrap();
    std::fs::write(remaining, b"replaced-bytes!").unwrap();
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    api::reconcile_plugin_pending_for_test(&env.state).unwrap();
    let _ = api::run_plugin_reconcile_for_test(
        &env.state,
        domain::PluginOperationId::from_uuid(del_id),
    );
    let op = store
        .get_plugin_operation_admin(del_id)
        .unwrap()
        .unwrap()
        .operation;
    assert!(
        !op.state.is_terminal(),
        "replaced path must stay unknown: {op:?}"
    );
    let tf = store.get_boost_task_fact(&t_part).unwrap().unwrap();
    assert_eq!(tf.retained_bytes, 100);
    assert!(tf.cleanup_reconfirm_required);

    let (env2, site_id2, dl_id2, stage2) = setup_env();
    let store2 = env2.state.store();
    let (t_p2, pf1, pf2, del_id_2) = setup_reconfirmed_entering(
        &env2,
        site_id2,
        dl_id2,
        &stage2,
        "reconfpart",
        "7777cccc11111111111111111111111111111111",
    )
    .await;
    let rem_p2 = if pf1.exists() { &pf1 } else { &pf2 };
    assert!(rem_p2.exists());
    let rec2 = store2
        .get_boost_cleanup_receipt(&del_id_2.to_string(), 1)
        .unwrap()
        .unwrap();
    assert!(
        store2
            .settle_boost_cleanup_reconciled_with_receipt(
                rec2.plan_handle.as_deref().unwrap(),
                rec2.plan_revision.unwrap(),
                api::job_loop::unix_now(),
                &store::download_operations::CleanupSettleReceiptInput {
                    operation_id: &del_id_2.to_string(),
                    attempt: 1,
                    origin: store::download_operations::CleanupReceiptOrigin::Auto,
                    admission: store::download_operations::CleanupAdmission::Automatic,
                    deleted_paths: &[],
                    paths_json: &rec2.paths_json,
                    file_identities_json: rec2.file_identities_json.as_deref(),
                    proof: "host-fs-verified",
                },
            )
            .is_err()
    );
    let tf2 = store2.get_boost_task_fact(&t_p2).unwrap().unwrap();
    assert_eq!(tf2.retained_bytes, 100);
    assert!(tf2.cleanup_reconfirm_required);
}

async fn seed_parent_with_submit_child(
    env: &HttpEnv,
    site_id: domain::SiteId,
    dl_id: domain::DownloaderId,
    idem: &str,
    next_state: store::download_operations::DownloadOperationState,
) -> (uuid::Uuid, domain::PluginOperationId) {
    use store::download_operations::{
        AcceptDownloadOperationInput, BoostRunActionKind, CycleAttempt,
        TransitionDownloadOperationInput,
    };
    let store = env.state.store();
    let rev = store.get_plugin(BOOST_PLUGIN_ID).unwrap().unwrap().revision;
    let (st, _, b) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{BOOST_PLUGIN_ID}/commands"),
            Some(TOKEN),
            &[("If-Match", &format!("\"{rev}\"")), ("Idempotency-Key", idem)],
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
    store
        .record_boost_run_effect_intent(
            parent,
            BoostRunActionKind::SubmitDownload,
            Some((&child_op, 1)),
            Some("candidate"),
            now,
        )
        .unwrap();
    let child = store
        .accept_download_operation(&AcceptDownloadOperationInput {
            operation_id: child_op.clone(),
            idempotency_key: format!("boost-cycle:{child_op}"),
            source_kind: "boost".into(),
            subscribe_id: None,
            plugin_id: Some(BOOST_PLUGIN_ID.into()),
            subject: BOOST_PLUGIN_ID.into(),
            cause_id: "cause".into(),
            site_id: Some(site_id),
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            enclosure: format!("https://example.invalid/{idem}"),
            ownership_tag: format!("cm-op:{child_op}"),
            info_hash: None,
            bytes_digest: None,
            verified_bytes: None,
            request_digest: "test".into(),
            now_utc: now,
        })
        .unwrap()
        .operation;
    let steps = match next_state {
        store::download_operations::DownloadOperationState::Submitting => vec![
            store::download_operations::DownloadOperationState::Reserved,
            store::download_operations::DownloadOperationState::Submitting,
        ],
        store::download_operations::DownloadOperationState::Unknown => vec![
            store::download_operations::DownloadOperationState::Reserved,
            store::download_operations::DownloadOperationState::Submitting,
            store::download_operations::DownloadOperationState::Unknown,
        ],
        other => vec![other],
    };
    let mut cur = child;
    for st_next in steps {
        cur = store
            .transition_download_operation(&TransitionDownloadOperationInput {
                operation_id: cur.operation_id,
                expected_revision: cur.revision,
                next_state: st_next,
                downloader_id: Some(dl_id),
                endpoint_fingerprint: None,
                session_id: None,
                task_instance_id: None,
                submit_tags: None,
                requested_paused: None,
                info_hash: None,
                bytes_digest: None,
                verified_bytes: None,
                outcome_code: Some("test_state".into()),
                error_message: Some("test".into()),
                submitted_at: None,
                now_utc: now,
            })
            .unwrap();
    }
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
    (parent_uuid, parent_op)
}

#[tokio::test]
async fn review_9cc_deferred_submit() {
    use store::download_operations::DownloadOperationState;
    let (env, site_id, dl_id, _) = setup_env();
    let store = env.state.store();
    let (parent_uuid, parent_op) = seed_parent_with_submit_child(
        &env,
        site_id,
        dl_id,
        "r9cc-deferred",
        DownloadOperationState::Deferred,
    )
    .await;
    let _ = api::run_plugin_reconcile_for_test(&env.state, parent_op);
    let op = store
        .get_plugin_operation_admin(parent_uuid)
        .unwrap()
        .unwrap()
        .operation;
    assert!(op.state.is_terminal(), "{op:?}");
    let (st_get, _, body) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugin-operations/{parent_uuid}"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_eq!(st_get, StatusCode::OK, "body={body}");
    assert_eq!(body["data"]["result"]["added"], json!(0), "body={body}");

    for (idem, st) in [
        ("r9cc-submitting", DownloadOperationState::Submitting),
        ("r9cc-unknown", DownloadOperationState::Unknown),
    ] {
        let (p_uuid, p_op) = seed_parent_with_submit_child(&env, site_id, dl_id, idem, st).await;
        let _ = api::run_plugin_reconcile_for_test(&env.state, p_op);
        let op = store
            .get_plugin_operation_admin(p_uuid)
            .unwrap()
            .unwrap()
            .operation;
        assert!(
            !op.state.is_terminal(),
            "{idem} must stay unresolved: {op:?}"
        );
    }
}
