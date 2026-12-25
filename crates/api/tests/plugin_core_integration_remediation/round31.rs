use super::*;
use domain::PluginOperationId;
use store::plugins::{PluginCommandClaim, PluginOperationState};
use store::{
    ClaimSiteMaintenanceReceipt, FinalizeSiteMaintenanceReceipt, ManualCredentialWrite,
    SiteMaintenanceAction, SiteMaintenanceClaimResult, SiteMaintenanceReceipt,
    SiteMaintenanceState,
};
use support::plugin_http_support::{build_state, plugins_fixture::install_cm_checkin};
use uuid::Uuid;

async fn submit(env: &HttpEnv, key: &str, kind: &str, payload: Value) -> (StatusCode, Value) {
    let rev = env.get_plugin_rev("cm.checkin").await;
    let (code, _, body) = env
        .send(req_json(
            "POST",
            "/api/v1/plugins/cm.checkin/commands",
            Some(TOKEN),
            &[
                ("If-Match", &format!("\"{rev}\"")),
                ("Idempotency-Key", key),
            ],
            Some(json!({"kind": kind, "payload": payload})),
        ))
        .await;
    (code, body)
}

async fn accepted(env: &HttpEnv, key: &str, kind: &str, payload: Value) -> Uuid {
    let (code, body) = submit(env, key, kind, payload).await;
    let op = assert_ok(code, &body, StatusCode::ACCEPTED);
    op["operation_id"].as_str().unwrap().parse().unwrap()
}

async fn accept_verify(env: &HttpEnv, key: &str, site: SiteId) -> Uuid {
    accepted(env, key, "site.verify-session", json!({"site_id":site})).await
}

async fn site_handle(env: &HttpEnv, id: SiteId) -> Value {
    let p = env.state.store().get_plugin("cm.checkin").unwrap().unwrap();
    let (code, _, body) = env
        .send(req_json(
            "POST",
            "/api/v1/plugins/cm.checkin/ui/query",
            Some(TOKEN),
            &[
                ("x-plugin-package", &p.package_hash),
                ("x-plugin-generation", &p.generation.to_string()),
            ],
            Some(json!({"name":"handles.resolve","input":{"kind":"site","id":id}})),
        ))
        .await;
    assert_ok(code, &body, StatusCode::OK)["handle"].clone()
}

fn claim(store: &Store, id: Uuid) -> PluginCommandClaim {
    let op = store.plugin_command_status(id).unwrap().unwrap();
    store
        .claim_plugin_command(
            id,
            op.operation.revision,
            op.operation.generation,
            op.attempt,
            store::unix_now(),
        )
        .unwrap()
}

fn interrupt(store: &Store, claim: &PluginCommandClaim) {
    store
        .record_plugin_command_interruption(
            claim.operation_id(),
            claim.revision(),
            claim.generation(),
            claim.attempt(),
        )
        .unwrap();
}

fn site_request(
    store: &Store,
    id: SiteId,
    action: SiteMaintenanceAction,
) -> ClaimSiteMaintenanceReceipt {
    let now = store::unix_now();
    let epoch = store
        .observe_site(id)
        .unwrap()
        .unwrap()
        .credential_epoch()
        .storage_key()
        .to_string();
    let window = api::maintenance_window::compute_window("UTC", now).unwrap();
    ClaimSiteMaintenanceReceipt {
        site_id: id,
        action,
        window_key: window.window_key,
        timezone: window.timezone,
        window_start_utc: window.window_start_utc,
        window_end_utc: window.window_end_utc,
        now_utc: now,
        plugin_id: "local.test".into(),
        provider_id: "fixture".into(),
        generation: 1,
        credential_epoch: epoch,
    }
}

fn claimed(result: SiteMaintenanceClaimResult) -> SiteMaintenanceReceipt {
    let SiteMaintenanceClaimResult::Claimed(receipt) = result else {
        panic!("expected a fresh receipt, got {result:?}");
    };
    receipt
}

fn claim_receipt(
    store: &Store,
    req: &ClaimSiteMaintenanceReceipt,
    command: &PluginCommandClaim,
) -> SiteMaintenanceReceipt {
    claimed(
        store
            .claim_site_maintenance_for_command(req, command)
            .unwrap(),
    )
}

fn finalize(store: &Store, receipt: &SiteMaintenanceReceipt, state: SiteMaintenanceState) {
    store
        .finalize_site_maintenance_receipt(&FinalizeSiteMaintenanceReceipt {
            receipt_id: receipt.receipt_id.clone(),
            expected_revision: receipt.revision,
            state,
            outcome: None,
            evidence: None,
            now_utc: store::unix_now(),
        })
        .unwrap();
}

#[tokio::test]
async fn round31_site_changed_freezes_requested_version_on_admission() {
    let (env, _, _) = build_remediation_env(None);
    let site_id = env.insert_site("Versioned command");
    install_cm_checkin(&env, true, false, false, true).await;
    let store = env.state.store();
    let observed = store.observe_site(site_id).unwrap().unwrap();
    let handle = site_handle(&env, site_id).await;
    for (kind, payload) in [
        ("site.check-in", json!({"site_id":site_id})),
        (
            "site.maintenance",
            json!({"site_handle":handle,"action":"check-in"}),
        ),
        ("site.verify-session", json!({"site_id":site_id})),
    ] {
        let op_id = accepted(&env, kind, kind, payload).await;
        let command = claim(&store, op_id);
        let inspected = store.inspect_claimed_plugin_command(&command).unwrap();
        let stored: Value =
            serde_json::from_slice(inspected.bound_site_maintenance_payload().unwrap()).unwrap();
        assert_eq!(stored["site_id"], site_id.to_string());
        assert_eq!(stored["expected_site_revision"], observed.revision());
        assert_eq!(
            stored["expected_credential_epoch"],
            observed.credential_epoch().storage_key()
        );
    }
}

#[tokio::test]
async fn round31_site_receipt_identity_unclaimed_needs_own_evidence() {
    let (env, _, _) = build_remediation_env(None);
    let site_id = env.insert_site("Verify");
    install_cm_checkin(&env, false, false, false, false).await;
    let store = env.state.store();
    let req = site_request(&store, site_id, SiteMaintenanceAction::VerifySession);
    let old = claimed(store.claim_site_maintenance_receipt(&req).unwrap());
    finalize(&store, &old, SiteMaintenanceState::Completed);
    let id = accept_verify(&env, "new-verify", site_id).await;
    interrupt(&store, &claim(&store, id));
    let recovered =
        api::plugins::reconcile_operation(&env.state, PluginOperationId::from_uuid(id)).unwrap();
    assert!(
        recovered.is_none(),
        "a prior verification is not evidence for this operation: {recovered:?}"
    );
    let pending = store.plugin_command_status(id).unwrap().unwrap();
    assert_eq!(pending.operation.state, PluginOperationState::Unknown);
    // A generic host observation cannot substitute for this attempt's proof.
    let assumed = store::plugins::PluginReconciliationObservation {
        operation_id: id,
        revision: pending.operation.revision,
        generation: pending.operation.generation,
        attempt: pending.attempt,
        outcome: store::plugins::PluginReconciliationOutcome::Succeeded,
        result: None,
    };
    assert!(matches!(
        store.reconcile_plugin_command(&assumed),
        Err(store::StoreError::Plugin(
            store::plugins::PluginError::UnknownEffect
        ))
    ));
}

async fn site_action(env: &HttpEnv, id: SiteId, key: &str, payload: Value) -> (StatusCode, Value) {
    let rev = env
        .state
        .store()
        .observe_site(id)
        .unwrap()
        .unwrap()
        .revision();
    let (code, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/sites/{id}/plugin-actions"),
            Some(TOKEN),
            &[
                ("If-Match", &format!("\"{rev}\"")),
                ("Idempotency-Key", key),
            ],
            Some(payload),
        ))
        .await;
    (code, body)
}

#[tokio::test]
async fn round31_site_native_roundtrip() {
    let srv = SigninStubServer::start("hda-test-key");
    let (env, _, _) = build_remediation_env(None);
    let url = format!("http://{}", srv.addr);
    let native = |name, key| insert_test_site(&env, name, &url, "hdarea", None, key);
    let id = native("Native", Some("hda-test-key"));
    let (code, _, body) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/sites/{id}/plugin-status"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let provider = &assert_ok(code, &body, StatusCode::OK)["maintenance_provider"];
    assert_eq!(provider["plugin_id"], "native.api");
    assert_eq!(provider["provider_id"], "hdarea");
    for (idx, payload) in [
        json!({"action":"check-in", "provider_id":provider["provider_id"]}),
        json!({"action":"check-in"}),
    ]
    .into_iter()
    .enumerate()
    {
        let key = format!("native-{idx}");
        let (code, body) = site_action(&env, id, &key, payload.clone()).await;
        let op = assert_ok(code, &body, StatusCode::ACCEPTED);
        let done = poll_op(&env, op["operation_id"].as_str().unwrap()).await;
        assert_eq!(done["state"], "succeeded", "{done}");
        assert_eq!(done["result"]["deduplicated"], idx == 1);
        let (code, replay) = site_action(&env, id, &key, payload).await;
        let original = assert_ok(code, &replay, StatusCode::ACCEPTED);
        assert_eq!(original["operation_id"], op["operation_id"]);
    }
    let (code, conflict) = site_action(&env, id, "native-0", json!({"action":"check-in"})).await;
    assert_err(
        code,
        &conflict,
        StatusCode::CONFLICT,
        "plugin.idempotency_conflict",
    );
    // Old queued raw JSON lacks a host admission seal. Even syntactically
    // matching preconditions cannot prove what was bound on admission.
    let payload = json!({"action":"check-in"});
    let (code, body) = site_action(&env, id, "unbound", payload.clone()).await;
    let op = assert_ok(code, &body, StatusCode::ACCEPTED);
    let unbound = op["operation_id"].as_str().unwrap();
    let store = env.state.store();
    let obs = store.observe_site(id).unwrap().unwrap();
    let old = serde_json::to_vec(&json!({"site_id":id, "action":"check-in",
        "expected_site_revision":obs.revision(),
        "expected_credential_epoch":obs.credential_epoch().storage_key()}))
    .unwrap();
    let fixture = rusqlite::Connection::open(store.sqlite_path()).unwrap();
    assert_eq!(
        fixture
            .execute(
                "UPDATE plugin_command_payloads SET payload=?1 WHERE operation_id=?2",
                rusqlite::params![old, unbound]
            )
            .unwrap(),
        1
    );
    let (code, replay) = site_action(&env, id, "unbound", payload).await;
    assert_eq!(
        assert_ok(code, &replay, StatusCode::ACCEPTED)["operation_id"],
        unbound
    );
    assert_eq!(poll_op(&env, unbound).await["state"], "rejected");
    let no_key = native("MissingKey", None);
    for (idx, (sid, payload)) in [
        (
            id,
            json!({"action":"verify-session","provider_id":"hdarea"}),
        ),
        (id, json!({"action":"check-in","provider_id":"unknown"})),
        (no_key, json!({"action":"check-in","provider_id":"hdarea"})),
    ]
    .into_iter()
    .enumerate()
    {
        let (code, body) = site_action(&env, sid, &format!("bad-{idx}"), payload).await;
        assert_err(
            code,
            &body,
            StatusCode::BAD_REQUEST,
            "site.maintenance_unsupported",
        );
    }
    assert_eq!(srv.hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn round31_site_changed_after_acceptance_does_not_rebind_or_rewrite_replay() {
    let (env, _, _) = build_remediation_env(None);
    install_cm_checkin(&env, true, false, false, true).await;
    let store = env.state.store();
    for (idx, (with_handle, reset_account)) in
        [(false, true), (true, false), (false, false), (true, true)]
            .into_iter()
            .enumerate()
    {
        let id = insert_test_site(
            &env,
            &format!("Bound-{idx}"),
            "http://127.0.0.1:9/",
            "hdarea",
            None,
            Some("fake"),
        );
        let payload = if with_handle {
            json!({"site_handle": site_handle(&env, id).await, "action":"check-in"})
        } else {
            json!({"site_id":id, "action":"check-in"})
        };
        let key = format!("bind-{idx}");
        let operation = accepted(&env, &key, "site.maintenance", payload.clone()).await;
        let mut changed = store.get_site(id).unwrap().unwrap();
        let intent = if reset_account {
            changed.api_key = Some("another-inert-key".into());
            ManualCredentialWrite::Replace
        } else {
            changed.url = "http://127.0.0.1:9/reconfigured/".into();
            ManualCredentialWrite::Unchanged
        };
        assert!(store.save_site(&changed, intent).unwrap());
        assert_eq!(
            accepted(&env, &key, "site.maintenance", payload).await,
            operation
        );
        let op = poll_op(&env, &operation.to_string()).await;
        assert_eq!(op["state"], "rejected", "{op}");
        assert_eq!(op["phase"], "site-changed", "{op}");
        assert!(
            store
                .list_site_maintenance_receipts(
                    &store::SiteMaintenanceReceiptFilter {
                        site_id: Some(id),
                        ..Default::default()
                    },
                    None,
                    Some(1),
                )
                .unwrap()
                .items
                .is_empty()
        );
        for (kind, stale) in [
            (
                "site.maintenance",
                json!({"site_id":id, "expected_site_revision":0}),
            ),
            (
                "site.verify-session",
                json!({"site_id":id, "expected_credential_epoch":"stale"}),
            ),
        ] {
            let (code, _) = submit(&env, &format!("stale-{idx}-{kind}"), kind, stale).await;
            assert_eq!(code, StatusCode::CONFLICT);
        }
    }
}

fn reopen(env: HttpEnv) -> HttpEnv {
    let HttpEnv {
        _dir, state, app, ..
    } = env;
    drop((app, state));
    let state = build_state(_dir.path());
    HttpEnv {
        _dir,
        app: router(state.clone()),
        state,
        member_token: String::new(),
    }
}

fn reconcile(env: &HttpEnv, op: Uuid) -> Option<PluginOperationState> {
    api::plugins::reconcile_operation(&env.state, PluginOperationId::from_uuid(op))
        .unwrap()
        .map(|op| op.state)
}

#[tokio::test]
async fn round31_site_receipt_identity_keeps_each_verification_across_reuse_and_reopen() {
    let (env, _, _) = build_remediation_env(None);
    let site = env.insert_site("Reused row");
    install_cm_checkin(&env, false, false, false, false).await;
    let store = env.state.store();
    let req = site_request(&store, site, SiteMaintenanceAction::VerifySession);
    let op = accept_verify(&env, "interrupted-verify", site).await;
    let command = claim(&store, op);
    let first = claim_receipt(&store, &req, &command);
    interrupt(&store, &command);
    assert_eq!(reconcile(&env, op), None, "pending is not proof of success");
    finalize(&store, &first, SiteMaintenanceState::Completed);
    let later_op = accepted(
        &env,
        "next-verify",
        "site.maintenance",
        json!({"site_id":site,"action":"verify"}),
    )
    .await;
    let later = claim(&store, later_op);
    let second = claim_receipt(&store, &req, &later);
    assert_eq!(first.receipt_id, second.receipt_id);
    assert_ne!(first.revision, second.revision);
    finalize(&store, &second, SiteMaintenanceState::Failed);
    let old = accept_verify(&env, "uncertain-verify", site).await;
    let third = claim(&store, old);
    let unknown = claim_receipt(&store, &req, &third);
    finalize(&store, &unknown, SiteMaintenanceState::Unknown);
    interrupt(&store, &third);
    let fourth = claimed(store.claim_site_maintenance_receipt(&req).unwrap());
    assert_eq!(first.receipt_id, fourth.receipt_id);
    finalize(&store, &fourth, SiteMaintenanceState::Completed);
    // The Unknown revision can no longer be resolved manually after reuse.
    // It may fail closed but must never borrow the newer verification result.
    let pending = store.plugin_command_status(old).unwrap().unwrap();
    assert_eq!(
        store
            .reconcile_site_maintenance_command(&pending, store::unix_now() + 120)
            .unwrap()
            .map(|op| op.state),
        Some(PluginOperationState::Failed)
    );
    drop(store);
    let env = reopen(env);
    api::plugins::recover_startup(&env.state).unwrap();
    assert_eq!(reconcile(&env, op), Some(PluginOperationState::Succeeded));
    let result = env
        .state
        .store()
        .get_plugin_operation_admin(op)
        .unwrap()
        .unwrap()
        .result_json
        .unwrap();
    assert_eq!(result["receipt_id"], first.receipt_id);
    assert_eq!(result["action"], "verify-session");
    assert_eq!(result["deduplicated"], false);
    assert_eq!(
        reconcile(&env, later_op),
        Some(PluginOperationState::Failed)
    );
    assert_eq!(reconcile(&env, op), Some(PluginOperationState::Succeeded));
}

#[tokio::test]
async fn round31_site_receipt_identity_only_current_attempt_can_settle() {
    use store::plugins::{PluginCommandOutcome, PluginEffectObservation};
    let (env, _, _) = build_remediation_env(None);
    let site = env.insert_site("Retry generation");
    install_cm_checkin(&env, false, false, false, false).await;
    let store = env.state.store();
    let req = site_request(&store, site, SiteMaintenanceAction::VerifySession);
    let op = accept_verify(&env, "two-attempts", site).await;
    let first = claim(&store, op);
    let receipt = claim_receipt(&store, &req, &first);
    finalize(&store, &receipt, SiteMaintenanceState::Failed);
    store
        .record_plugin_command_outcome(
            &first,
            &PluginCommandOutcome {
                state: PluginOperationState::Deferred,
                phase: "wait".into(),
                next_run_at: Some(0),
                result: None,
                effect: PluginEffectObservation::NoEffect,
            },
        )
        .unwrap();
    let next = claim(&store, op);
    assert!(next.attempt() > first.attempt());
    assert!(
        store
            .claim_site_maintenance_for_command(&req, &first)
            .is_err()
    );
    interrupt(&store, &next);
    let different = claimed(store.claim_site_maintenance_receipt(&req).unwrap());
    finalize(&store, &different, SiteMaintenanceState::Completed);
    assert_eq!(reconcile(&env, op), None);
}

#[tokio::test]
async fn round31_site_receipt_identity_exact_checkin_and_dedup_settle_on_drain() {
    let (env, _, _) = build_remediation_env(None);
    let site = env.insert_site("Check-in on drain");
    install_cm_checkin(&env, false, false, false, false).await;
    let store = env.state.store();
    let req = site_request(&store, site, SiteMaintenanceAction::CheckIn);
    let payload = json!({"site_id":site});
    let op = accepted(&env, "check-in", "site.check-in", payload.clone()).await;
    let command = claim(&store, op);
    let got = claim_receipt(&store, &req, &command);
    finalize(&store, &got, SiteMaintenanceState::Completed);
    let dedup = accepted(&env, "dedup", "site.check-in", payload.clone()).await;
    let second = claim(&store, dedup);
    assert!(matches!(
        store
            .claim_site_maintenance_for_command(&req, &second)
            .unwrap(),
        SiteMaintenanceClaimResult::AlreadyCompleted(_),
    ));
    let absent = accepted(&env, "uncertain", "site.check-in", payload).await;
    let _claimed_without_receipt = claim(&store, absent);
    let p = store.get_plugin("cm.checkin").unwrap().unwrap();
    store
        .begin_plugin_lifecycle("cm.checkin", p.revision, Uuid::new_v4(), false)
        .unwrap();
    api::plugins::reconcile_pending(&env.state, store::unix_now()).unwrap();
    for (id, is_dedup) in [(op, false), (dedup, true)] {
        let admin = store.get_plugin_operation_admin(id).unwrap().unwrap();
        assert_eq!(admin.operation.state, PluginOperationState::Succeeded);
        let result = admin.result_json.unwrap();
        assert_eq!(result["receipt_id"], got.receipt_id);
        assert_eq!(result["deduplicated"], is_dedup);
    }
    assert_eq!(reconcile(&env, absent), Some(PluginOperationState::Failed));
    assert_eq!(
        store.get_plugin("cm.checkin").unwrap().unwrap().lifecycle,
        store::plugins::PluginLifecycle::Disabled
    );
}

#[tokio::test]
async fn round31_site_receipt_identity_unknown_waits_for_explicit_resolution() {
    let (env, _, _) = build_remediation_env(None);
    let site = env.insert_site("Admin resolution");
    install_cm_checkin(&env, false, false, false, false).await;
    let store = env.state.store();
    let id = accepted(&env, "uncertain", "site.check-in", json!({"site_id":site})).await;
    let claim = claim(&store, id);
    let request = site_request(&store, site, SiteMaintenanceAction::CheckIn);
    let receipt = claim_receipt(&store, &request, &claim);
    finalize(&store, &receipt, SiteMaintenanceState::Unknown);
    interrupt(&store, &claim);
    let pending = store.plugin_command_status(id).unwrap().unwrap();
    assert_eq!(
        store
            .reconcile_site_maintenance_command(&pending, store::unix_now() + 120)
            .unwrap(),
        None
    );
    let unresolved = store
        .get_site_maintenance_receipt(&receipt.receipt_id)
        .unwrap()
        .unwrap();
    store
        .resolve_site_maintenance_receipt(&store::ResolveSiteMaintenanceReceipt {
            receipt_id: receipt.receipt_id,
            expected_revision: unresolved.revision,
            resolved_state: SiteMaintenanceState::Completed,
            outcome: None,
            evidence: None,
            now_utc: store::unix_now(),
        })
        .unwrap();
    assert_eq!(reconcile(&env, id), Some(PluginOperationState::Succeeded));
    let settled = store.get_plugin_operation_admin(id).unwrap().unwrap();
    assert!(
        store
            .reconcile_site_maintenance_command(&pending, store::unix_now() + 120)
            .is_err()
    );
    assert_eq!(
        store
            .get_plugin_operation_admin(id)
            .unwrap()
            .unwrap()
            .result_json,
        settled.result_json
    );
}

#[tokio::test]
async fn round31_site_changed_handle_and_raw_binding_cover_revision_and_recreated_site() {
    let (env, _, _) = build_remediation_env(None);
    install_cm_checkin(&env, true, false, false, true).await;
    let store = env.state.store();
    for recreate in [false, true] {
        let id = env.insert_site(&format!("Stale {recreate}"));
        let handle = site_handle(&env, id).await;
        let binding = store.observe_site(id).unwrap().unwrap();
        for (label, payload) in [
            (
                "revision",
                json!({"site_handle": handle, "expected_site_revision": 0}),
            ),
            (
                "epoch",
                json!({"site_handle": handle, "expected_credential_epoch": "old"}),
            ),
        ] {
            let (code, body) = submit(
                &env,
                &format!("precondition-{label}-{recreate}"),
                "site.check-in",
                payload,
            )
            .await;
            assert_err(code, &body, StatusCode::CONFLICT, "plugin.site_changed");
        }
        let op = accepted(
            &env,
            &format!("bind-before-{recreate}"),
            "site.verify-session",
            json!({"site_id":id}),
        )
        .await;
        let mut site = binding.site().clone();
        site.name.push_str(" changed");
        if recreate {
            assert!(store.delete_site(id).unwrap());
            store.insert_site(&site).unwrap();
        } else {
            assert!(
                store
                    .save_site(&site, ManualCredentialWrite::Unchanged)
                    .unwrap()
            );
        }
        let current = store.observe_site(id).unwrap().unwrap();
        assert_eq!(current.revision() == binding.revision(), recreate);
        assert_eq!(
            current.credential_epoch() == binding.credential_epoch(),
            !recreate
        );
        let rejected = poll_op(&env, &op.to_string()).await;
        assert_eq!(rejected["phase"], "site-changed", "{rejected}");
        let (code, body) = submit(
            &env,
            &format!("bind-after-{recreate}"),
            "site.check-in",
            json!({"site_handle": handle}),
        )
        .await;
        assert_err(code, &body, StatusCode::CONFLICT, "plugin.stale_handle");
    }
}

#[tokio::test]
async fn round31_site_changed_guest_invocation_keeps_the_original_account() {
    use plugin_api::{CommandAction, CommandRequest, GuestRole};
    let (env, _, _) = build_remediation_env(None);
    let id = env.insert_site("Guest target");
    install_cm_checkin(&env, false, false, false, false).await;
    let store = env.state.store();
    let plugin = store.get_plugin("cm.checkin").unwrap().unwrap();
    let ports = env.state.plugins().host_ports();
    for by_epoch in [true, false] {
        let obs = store.observe_site(id).unwrap().unwrap();
        let mut invocation = plugin_host::Invocation::new("cm.checkin", Duration::from_secs(20));
        invocation.role = GuestRole::Task;
        invocation.generation = u64::try_from(plugin.generation).unwrap();
        invocation.site_id = Some(id.to_string());
        if by_epoch {
            invocation.credential_epoch = Some(obs.credential_epoch().storage_key().to_string());
        } else {
            invocation.site_revision = Some(obs.revision());
        }
        let _guard = ports.begin_invocation(&invocation).unwrap();
        let dispatch = |key: &str| {
            ports.commands_submit(
                &invocation,
                CommandRequest {
                    action: CommandAction::SiteMaintenance {
                        site_handle: id.to_string(),
                        action: plugin_api::MaintenanceAction::CheckIn,
                    },
                    idempotency_key: format!("{key}-{by_epoch}"),
                    expected_revision: None,
                },
            )
        };
        let first = dispatch("guest-checkin").unwrap();
        let mut changed = obs.site().clone();
        let intent = if by_epoch {
            changed.cookie = Some("id=fixture".into());
            ManualCredentialWrite::Replace
        } else {
            changed.name.push_str(" renamed");
            ManualCredentialWrite::Unchanged
        };
        assert!(store.save_site(&changed, intent).unwrap());
        assert_eq!(dispatch("guest-checkin").unwrap(), first);
        assert!(dispatch("new-after-change").is_err());
        let done = poll_op(&env, &first).await;
        assert_eq!(done["phase"], "site-changed", "{done}");
    }
}

#[tokio::test]
async fn round31_site_receipt_identity_retries_atomic_claim_finalize_and_recovery() {
    let (env, _, _) = build_remediation_env(None);
    let site = env.insert_site("Transaction rollback");
    install_cm_checkin(&env, false, false, false, false).await;
    let store = env.state.store();
    let request = site_request(&store, site, SiteMaintenanceAction::CheckIn);
    let id = accepted(&env, "atomic", "site.check-in", json!({"site_id":site})).await;
    let command = claim(&store, id);
    let db = rusqlite::Connection::open(store.sqlite_path()).unwrap();
    let fail_association = || {
        db.execute_batch(
            "CREATE TRIGGER fail_association BEFORE INSERT ON settings
         WHEN NEW.key LIKE 'plugin.op.site_maintenance.%'
         BEGIN SELECT RAISE(ABORT, 'fixture: cannot persist proof'); END;",
        )
        .unwrap()
    };
    fail_association();
    assert!(
        store
            .claim_site_maintenance_for_command(&request, &command)
            .is_err()
    );
    db.execute_batch("DROP TRIGGER fail_association").unwrap();
    let receipt = claim_receipt(&store, &request, &command);
    fail_association();
    assert!(
        store
            .finalize_site_maintenance_receipt(&FinalizeSiteMaintenanceReceipt {
                receipt_id: receipt.receipt_id.clone(),
                expected_revision: receipt.revision,
                state: SiteMaintenanceState::Completed,
                outcome: None,
                evidence: None,
                now_utc: store::unix_now(),
            })
            .is_err()
    );
    let current = store
        .get_site_maintenance_receipt(&receipt.receipt_id)
        .unwrap()
        .unwrap();
    assert_eq!(current, receipt);
    db.execute_batch("DROP TRIGGER fail_association").unwrap();
    assert_eq!(reconcile(&env, id), None, "a pending claim is not a result");
    let pending = store.plugin_command_status(id).unwrap().unwrap();
    assert_eq!(pending.operation.state, PluginOperationState::Running);
    finalize(&store, &receipt, SiteMaintenanceState::Completed);
    // Simulate losing the command outcome write without restarting the server.
    // The operation remains Running; only its own durable receipt can settle it.
    db.execute_batch(
        "CREATE TRIGGER fail_settlement BEFORE UPDATE OF state ON plugin_operations
         WHEN OLD.kind='site.check-in' AND NEW.state='succeeded'
         BEGIN SELECT RAISE(ABORT, 'fixture: operation outcome unavailable'); END;",
    )
    .unwrap();
    assert!(
        api::plugins::reconcile_operation(&env.state, PluginOperationId::from_uuid(id)).is_err()
    );
    let still_pending = store.get_plugin_operation_admin(id).unwrap().unwrap();
    assert_eq!(still_pending.operation.state, PluginOperationState::Running);
    assert!(still_pending.result_json.is_none());
    db.execute_batch("DROP TRIGGER fail_settlement").unwrap();
    api::plugins::reconcile_pending(&env.state, store::unix_now()).unwrap();
    let settled = store.get_plugin_operation_admin(id).unwrap().unwrap();
    assert_eq!(settled.operation.state, PluginOperationState::Succeeded);
    let result = settled.result_json.unwrap();
    assert_eq!(result["receipt_id"], receipt.receipt_id);
}
