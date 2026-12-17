use super::{
    build_state, build_task_package, enable_dev_mode, enable_plugin_ok, grant_kv_req, run_task_req,
    uninstall_plugin_ok, update_task_req, upload_and_install,
};

#[tokio::test]
async fn failed_task_and_grant_ops_leave_zero_unresolved_and_allow_uninstall() {
    let tmp = tempfile::tempdir().unwrap();
    let state = build_state(tmp.path());
    enable_dev_mode(&state).await;

    let pkg = build_task_package("org.example.atomops", "1.0.0", 1, false);
    let detail = upload_and_install(&state, pkg, None, vec![]).await;
    enable_plugin_ok(&state, &detail.id, detail.revision, "en-atom").await;
    let p_en = state
        .plugins()
        .get_plugin(&state, &detail.id)
        .await
        .unwrap();

    assert_eq!(
        run_task_req(&state, &detail.id, serde_json::json!({}), 1, "atom-rt-dis")
            .await
            .unwrap_err()
            .status_and_code()
            .0,
        409
    );
    assert_eq!(
        run_task_req(
            &state,
            &detail.id,
            serde_json::json!({"bad": 1}),
            1,
            "atom-rt-sch"
        )
        .await
        .unwrap_err()
        .status_and_code(),
        (400, "plugin.config_invalid")
    );
    assert_eq!(
        update_task_req(
            &state,
            &detail.id,
            serde_json::json!({"action": "ok"}),
            999,
            "atom-ut-1"
        )
        .await
        .unwrap_err()
        .status_and_code(),
        (409, "plugin.revision_conflict")
    );
    assert_eq!(
        update_task_req(
            &state,
            &detail.id,
            serde_json::json!({"unknown_key": true}),
            1,
            "atom-ut-2"
        )
        .await
        .unwrap_err()
        .status_and_code(),
        (400, "plugin.config_invalid")
    );
    assert_eq!(
        grant_kv_req(&state, &detail.id, p_en.revision, "atom-gr")
            .await
            .unwrap_err()
            .status_and_code(),
        (409, "plugin.not_drained")
    );

    let ops = state
        .store()
        .list_plugin_operations_admin(Some(&detail.id), None, None, Some(50))
        .unwrap();
    assert!(ops.items.iter().all(|o| o.state.is_terminal()));
    uninstall_plugin_ok(&state, &detail.id, p_en.revision, "atom-un").await;
}
