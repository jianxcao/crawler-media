use std::time::Duration;

use axum::http::StatusCode;
use serde_json::json;
use store::plugins::{
    AcceptStagedPluginOperation, PluginCommandCause, PluginOperationState, PluginSubject,
    StagedPluginIntent, StagedPluginOpKind,
};

use crate::support::plugin_http_support::{HttpEnv, admin_id, assert_ok, pkg};
use crate::{http_canon_req, send_write};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slice_d_r5_item3c_prepare_upgrade_inflight_wal_commit_replays_via_after_write() {
    let env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    let store = env.state.store();

    let pid = "org.example.r5-wal-up";
    let z1 = pkg::build_task_package_custom(pid, "1.0.0", 1, false, None, false, &["kv"]);
    let z2 = pkg::build_task_package_custom(pid, "1.1.0", 1, false, None, false, &["kv"]);
    let srev = pkg::schema_rev(false, None);
    let rev1 = env.install_pkg(&z1, json!([])).await["revision"]
        .as_i64()
        .unwrap();
    let up2 = env.upload_pkg(&z2, "r5-wal-z2").await;
    let uid2 = up2["upload_id"].as_str().unwrap().to_string();
    let hash2 = up2["hash"].as_str().unwrap().to_string();

    let updated = store
        .save_plugin_config(pid, rev1, &srev, &json!({ "mode": "ok" }))
        .unwrap();
    let rev2 = updated.revision;

    let idem = "r5-wal-up-idem";
    let body = json!({
        "version": "1.1.0",
        "upload_id": uid2,
        "state_policy": "preserve",
        "target_config": { "schema_revision": srev, "values": { "mode": "ok" } }
    });
    let creq = http_canon_req("POST", &format!("/plugins/{pid}/upgrades/prepare"), &body);

    let store_bg = store.clone();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let bg = std::thread::spawn(move || {
        store_bg
            .app_write(|app| {
                let acc = app.begin_staged_plugin_operation(&AcceptStagedPluginOperation {
                    subject: PluginSubject::User(admin_id()),
                    idempotency_key: idem.into(),
                    request: creq,
                    op_kind: StagedPluginOpKind::UpgradePrepare,
                    expected_revision: rev2,
                    intent: StagedPluginIntent {
                        target_plugin_id: pid.into(),
                        package_hash: Some(hash2),
                        version: Some("1.1.0".into()),
                        artifact_path: None,
                        state_policy: Some("preserve".into()),
                        target_config_digest: Some("sha256:00".into()),
                        grants: Vec::new(),
                    },
                    cause: PluginCommandCause::root(format!("upgrade-prepare:{pid}")),
                })?;
                let op_id = acc.operation.operation_id;
                let claim = app.claim_staged_plugin_operation(
                    op_id,
                    acc.operation.revision,
                    0,
                    1_700_000_000,
                )?;
                app.complete_staged_plugin_operation(
                    &claim,
                    PluginOperationState::Succeeded,
                    "prepared",
                    Some(&json!({ "plugin_id": pid })),
                    None,
                    1_700_000_001,
                )?;
                let _ = entered_tx.send(op_id);
                std::thread::sleep(Duration::from_millis(60));
                Ok(())
            })
            .unwrap();
    });
    let expected_op = entered_rx.recv().unwrap();

    let (st_pu, b_pu) = send_write(
        &env,
        "POST",
        format!("/api/v1/plugins/{pid}/upgrades/prepare"),
        rev1,
        idem,
        body,
    )
    .await;
    bg.join().unwrap();
    let replayed = assert_ok(st_pu, &b_pu, StatusCode::ACCEPTED);
    assert_eq!(replayed["operation_id"], expected_op.to_string());
}
