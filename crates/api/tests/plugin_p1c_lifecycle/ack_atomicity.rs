use super::*;

const ID: &str = "org.example.atomic-management";

async fn installed(state: &api::ApiState, grants: Vec<PluginGrant>) -> PluginDetailView {
    enable_dev_mode(state).await;
    upload_and_install(
        state,
        build_task_package(ID, "1.0.0", 1, false),
        None,
        grants,
    )
    .await
}

fn fail_management_ack(state: &api::ApiState) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(state.store().sqlite_path()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER interrupt_management_ack BEFORE UPDATE OF state ON plugin_operations
         WHEN OLD.kind IN ('disable','revoke-permissions') AND NEW.state IN ('succeeded','failed')
         BEGIN SELECT RAISE(ABORT, 'fixture: operation outcome write failed'); END;",
    )
    .unwrap();
    db
}

fn resume_ack(db: rusqlite::Connection) {
    db.execute_batch("DROP TRIGGER interrupt_management_ack")
        .unwrap();
}

fn kv_grant() -> PluginGrant {
    PluginGrant {
        capability: "kv".into(),
        scope: PluginGrantScope::Global,
        sensitive: false,
    }
}

#[tokio::test]
async fn disable_keeps_its_drain_recoverable_if_foreground_ack_fails() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let state = build_state(tmp.path());
    let plugin = installed(&state, vec![]).await;
    enable_plugin_ok(&state, ID, plugin.revision, "enable").await;
    let before = state.store().get_plugin(ID).unwrap().unwrap();
    let (idempotency_key, request) = req_ctx("POST", "/plugins/atomic/disable", "disable", 15);
    let input = DisablePluginInput {
        actor_user_id: admin_id(),
        reason: None,
        expected_revision: before.revision,
        idempotency_key,
        request,
    };

    let db = fail_management_ack(&state);
    assert!(
        state
            .plugins()
            .disable_plugin(&state, ID, input.clone())
            .await
            .is_err()
    );
    let pending = state
        .plugins()
        .disable_plugin(&state, ID, input.clone())
        .await
        .unwrap();
    let plugin = state.store().get_plugin(ID).unwrap().unwrap();
    assert_eq!(plugin.lifecycle, PluginLifecycle::Draining);
    assert_eq!(plugin.active_operation_id, Some(pending.operation_id));
    assert_eq!(pending.state, PluginOperationState::Running);

    resume_ack(db);
    reconcile_pending(&state, store::unix_now()).unwrap();
    let finished = state
        .plugins()
        .disable_plugin(&state, ID, input)
        .await
        .unwrap();
    assert_eq!(finished.operation_id, pending.operation_id);
    assert_eq!(finished.state, PluginOperationState::Succeeded);
    let plugin = state.store().get_plugin(ID).unwrap().unwrap();
    assert_eq!(plugin.lifecycle, PluginLifecycle::Disabled);
    assert_eq!(plugin.active_operation_id, None);
    enable_plugin_ok(&state, ID, plugin.revision, "enable-again").await;
}

#[tokio::test]
async fn background_and_startup_finish_the_same_revoke_without_losing_its_ack() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let state = build_state(tmp.path());
    let grant = kv_grant();
    let plugin = installed(&state, vec![grant.clone()]).await;
    enable_plugin_ok(&state, ID, plugin.revision, "enable").await;
    let before = state.store().get_plugin(ID).unwrap().unwrap();
    let (idempotency_key, request) = req_ctx("POST", "/plugins/atomic/revoke", "revoke", 19);
    let accepted = state
        .store()
        .accept_plugin_operation(&AcceptPluginOperation {
            plugin_id: Some(ID.into()),
            subject: PluginSubject::User(admin_id()),
            idempotency_key,
            request,
            kind: "revoke-permissions".into(),
            expected_revision: Some(before.revision),
            expected_generation: None,
            cause: PluginCommandCause::root("test-revoke"),
        })
        .unwrap();
    let op = accepted.operation;
    let db = fail_management_ack(&state);
    state
        .store()
        .revoke_plugin_permissions(
            ID,
            &before.package_hash,
            before.revision,
            &[grant],
            Some(op.operation_id),
        )
        .unwrap();
    state
        .store()
        .claim_plugin_command(op.operation_id, op.revision, None, 0, store::unix_now())
        .unwrap();

    // Revocation is already effective, but clearing the drain and acknowledging
    // the exact operation must either both commit or both be retried.
    let _ = reconcile_pending(&state, store::unix_now());
    let current = state.store().get_plugin(ID).unwrap().unwrap();
    assert!(state.store().get_plugin_grants(ID).unwrap().is_empty());
    assert_eq!(current.lifecycle, PluginLifecycle::Draining);
    assert_eq!(current.active_operation_id, Some(op.operation_id));
    drop(state);
    let reopened = build_state(tmp.path());
    let _ = recover_startup(&reopened);
    let current = reopened.store().get_plugin(ID).unwrap().unwrap();
    assert_eq!(current.lifecycle, PluginLifecycle::Draining);
    assert_eq!(current.active_operation_id, Some(op.operation_id));

    resume_ack(db);
    recover_startup(&reopened).unwrap();
    assert_eq!(
        reopened.store().get_plugin(ID).unwrap().unwrap().lifecycle,
        PluginLifecycle::Disabled
    );
    let finished = reopened
        .store()
        .get_plugin_operation_admin(op.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(finished.operation.state, PluginOperationState::Succeeded);
    assert_eq!(finished.operation.phase, "revoked");
}

#[tokio::test]
async fn already_disabled_revoke_commits_grants_and_ack_together() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let state = build_state(tmp.path());
    let grant = kv_grant();
    let plugin = installed(&state, vec![grant.clone()]).await;
    let (idempotency_key, request) = req_ctx("POST", "/plugins/atomic/revoke", "revoke", 20);
    let input = RevokePermissionsInput {
        actor_user_id: admin_id(),
        grants: vec![grant.clone()],
        reason: "remove access".into(),
        expected_revision: plugin.revision,
        idempotency_key,
        request,
    };

    let db = fail_management_ack(&state);
    assert!(
        state
            .plugins()
            .revoke_permissions(&state, ID, input.clone())
            .await
            .is_err()
    );
    assert_eq!(state.store().get_plugin_grants(ID).unwrap(), vec![grant]);
    let unchanged = state.store().get_plugin(ID).unwrap().unwrap();
    assert_eq!(unchanged.revision, plugin.revision);

    resume_ack(db);
    let finished = state
        .plugins()
        .revoke_permissions(&state, ID, input)
        .await
        .unwrap();
    assert_eq!(finished.state, PluginOperationState::Succeeded);
    assert!(state.store().get_plugin_grants(ID).unwrap().is_empty());
}
