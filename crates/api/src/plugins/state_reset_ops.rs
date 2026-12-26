use store::StoreError;
use store::plugins::{
    AcceptStagedPluginOperation, PluginCommandCause, PluginError, PluginLifecycle,
    PluginOperationState, PluginSubject, StagedPluginIntent, StagedPluginOpKind,
};
use uuid::Uuid;

use super::config_ops::run_app_write_tx;
use super::idempotency::{
    OpBegin, is_consent_stale_err, is_reauth_invalid_err, load_app_operation_admin_view,
};
use super::lifecycle_ops::{check_management_replay, check_management_replay_after_write};
use super::reauth::{ConsentPayload, digest_scopes, now_unix};
use super::service::{PluginService, run_app_read};
use super::types::{
    ExecuteStateResetInput, OperationAdminView, PluginServiceError, PrepareStateResetInput,
    ReauthPurpose, StateResetPreparationView,
};
use crate::management::ApiState;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResetExtent {
    SelectedScopes,
    AllManagedState,
    AllIncludingProcessData,
}

fn classify_reset_extent(
    scopes: &[store::plugins::PluginSecurityScope],
    remove_private_data: bool,
    is_process_plugin: bool,
) -> Result<ResetExtent, PluginServiceError> {
    if !scopes.is_empty() {
        if remove_private_data {
            return Err(PluginServiceError::invalid(
                "plugin.invalid_input",
                "remove_private_data cannot be used with scoped state reset",
            ));
        }
        return Ok(ResetExtent::SelectedScopes);
    }
    if remove_private_data {
        if !is_process_plugin {
            return Err(PluginServiceError::invalid(
                "plugin.invalid_input",
                "remove_private_data only applies to process plugins",
            ));
        }
        return Ok(ResetExtent::AllIncludingProcessData);
    }
    Ok(ResetExtent::AllManagedState)
}

fn is_process_version(version: Option<&store::plugins::PluginVersionMetadata>) -> bool {
    version
        .and_then(|v| super::process::lifecycle::parse_manifest(v).ok())
        .is_some_and(|m| m.runtime == plugin_package::PluginRuntime::Process)
}

impl PluginService {
    pub async fn prepare_state_reset(
        &self,
        state: &ApiState,
        actor_user_id: domain::UserId,
        plugin_id: &str,
        input: PrepareStateResetInput,
    ) -> Result<StateResetPreparationView, PluginServiceError> {
        let pid = plugin_id.to_string();
        let scopes = input.security_scopes.clone();
        let remove_private_data = input.remove_private_data;
        let (plugin, preview, _extent) = run_app_read(state, move |store| {
            let p = store.get_plugin(&pid)?.ok_or_else(|| {
                PluginServiceError::not_found("plugin.missing", "plugin not found")
            })?;
            let version = store.get_plugin_version(&pid, &p.package_hash)?;
            let extent = classify_reset_extent(
                &scopes,
                remove_private_data,
                is_process_version(version.as_ref()),
            )?;
            let scope_opt = (!scopes.is_empty()).then_some(scopes.as_slice());
            let preview = store.preview_plugin_state_reset(&pid, scope_opt)?;
            Ok((p, preview, extent))
        })
        .await?;

        let scopes_digest = digest_scopes(&input.security_scopes)?;
        let preparation_id = Uuid::new_v4();
        let (consent_token, expires_at) = self.consent().mint(
            actor_user_id,
            preparation_id,
            ConsentPayload::StateReset {
                plugin_id: plugin_id.to_string(),
                base_revision: plugin.revision,
                state_revision: preview.state_revision,
                scopes_digest,
                remove_private_data: input.remove_private_data,
            },
        );
        Ok(StateResetPreparationView {
            preparation_id,
            plugin_id: plugin_id.to_string(),
            base_revision: plugin.revision,
            kv_entries: preview.kv_entries,
            blob_entries: preview.blob_entries,
            kv_bytes: preview.kv_bytes,
            blob_bytes: preview.blob_bytes,
            state_revision: preview.state_revision,
            remove_private_data: input.remove_private_data,
            consent_token,
            expires_at,
        })
    }

    pub async fn execute_state_reset(
        &self,
        state: &ApiState,
        plugin_id: &str,
        input: ExecuteStateResetInput,
    ) -> Result<OperationAdminView, PluginServiceError> {
        if let Some(replayed) = check_management_replay(
            state,
            input.actor_user_id,
            Some(plugin_id),
            &input.idempotency_key,
            &input.request,
            "state-reset",
        )
        .await?
        {
            return Ok(replayed);
        }

        if let Err(err) = self
            .peek_reauth_token(
                state,
                input.actor_user_id,
                ReauthPurpose::PluginStateReset,
                &input.reauth_token,
            )
            .await
        {
            if is_reauth_invalid_err(&err)
                && let Some(replayed) = check_management_replay_after_write(
                    state,
                    input.actor_user_id,
                    Some(plugin_id),
                    &input.idempotency_key,
                    &input.request,
                    "state-reset",
                )
                .await?
            {
                return Ok(replayed);
            }
            return Err(err);
        }

        let remove_private_data = input.remove_private_data;
        let scopes_digest = digest_scopes(&input.security_scopes)?;
        let state_revision = match peek_state_reset_consent(
            self,
            plugin_id,
            &input,
            scopes_digest,
            remove_private_data,
        ) {
            Ok(sr) => sr,
            Err(err) => {
                if is_consent_stale_err(&err)
                    && let Some(replayed) = check_management_replay_after_write(
                        state,
                        input.actor_user_id,
                        Some(plugin_id),
                        &input.idempotency_key,
                        &input.request,
                        "state-reset",
                    )
                    .await?
                {
                    return Ok(replayed);
                }
                return Err(err);
            }
        };

        let extent = match precheck_state_reset(state, plugin_id, &input, state_revision).await {
            Ok(extent) => extent,
            Err(err) => {
                if matches!(
                    err,
                    PluginServiceError::Conflict { .. }
                        | PluginServiceError::Store(StoreError::Plugin(
                            PluginError::Conflict
                                | PluginError::NotDrained
                                | PluginError::OperationActive(_)
                        ))
                ) && let Some(replayed) = check_management_replay_after_write(
                    state,
                    input.actor_user_id,
                    Some(plugin_id),
                    &input.idempotency_key,
                    &input.request,
                    "state-reset",
                )
                .await?
                {
                    return Ok(replayed);
                }
                return Err(err);
            }
        };

        let op_lock = self.process_supervisor().plugin_op_lock(plugin_id);
        let _op_guard = if extent == ResetExtent::AllIncludingProcessData {
            Some(op_lock.lock().await)
        } else {
            None
        };
        let (view, pending_purge) = execute_state_reset_write(
            self,
            state,
            plugin_id,
            input,
            state_revision,
            scopes_digest,
            extent,
        )
        .await?;
        let Some((claim, expected_hash, result_json)) = pending_purge else {
            return Ok(view);
        };
        finalize_private_data_purge(state, plugin_id, claim, expected_hash, result_json).await
    }
}

pub(crate) async fn finalize_private_data_purge(
    state: &ApiState,
    plugin_id: &str,
    claim: store::plugins::PluginCommandClaim,
    expected_package_hash: String,
    final_result: serde_json::Value,
) -> Result<OperationAdminView, PluginServiceError> {
    let op_id = claim.operation_id();
    let expected_gen = final_result
        .get("plugin_generation")
        .and_then(serde_json::Value::as_i64)
        .ok_or_else(|| {
            PluginServiceError::invalid("plugin.invalid_state", "missing plugin_generation")
        })?;
    let pid_chk = plugin_id.to_string();
    let hash_chk = expected_package_hash.clone();
    let matches = run_app_read(state, move |store| {
        Ok(store.get_plugin(&pid_chk)?.is_some_and(|p| {
            p.generation == expected_gen
                && p.package_hash == hash_chk
                && !p.desired_enabled
                && p.active_operation_id == Some(op_id)
        }))
    })
    .await?;
    if !matches {
        return Err(PluginServiceError::conflict(
            "plugin.conflict",
            "plugin state changed before private data purge",
        ));
    }
    if let Err(err) =
        super::process::lifecycle::purge_process_plugin_data_dir(state, plugin_id).await
    {
        tracing::error!(plugin_id, %op_id, error = %err, "清理进程插件私有目录失败，保持操作未完成");
        return Err(PluginServiceError::conflict(
            "plugin.private_purge_failed",
            format!("failed to purge process plugin data dir: {err}"),
        ));
    }
    let pid_done = plugin_id.to_string();
    run_app_write_tx(state, move |app| {
        app.mark_pending_private_purge_dir_purged(
            op_id,
            &pid_done,
            expected_gen,
            &expected_package_hash,
        )?;
        app.complete_pending_private_purge_operation(
            &claim,
            &pid_done,
            expected_gen,
            &expected_package_hash,
            PluginOperationState::Succeeded,
            "reset",
            Some(&final_result),
            None,
            now_unix(),
        )?;
        load_app_operation_admin_view(app, op_id)
    })
    .await
}

fn match_state_reset_consent(
    p: &ConsentPayload,
    plugin_id: &str,
    expected_revision: i64,
    scopes_digest: [u8; 32],
    remove_private_data: bool,
) -> Result<i64, PluginServiceError> {
    match p {
        ConsentPayload::StateReset {
            plugin_id: pid,
            base_revision,
            state_revision,
            scopes_digest: sd,
            remove_private_data: rpd,
        } if pid == plugin_id
            && *base_revision == expected_revision
            && *sd == scopes_digest
            && *rpd == remove_private_data =>
        {
            Ok(*state_revision)
        }
        _ => Err(PluginServiceError::conflict(
            "plugin.consent_stale",
            "state reset consent_token mismatch",
        )),
    }
}

fn peek_state_reset_consent(
    service: &PluginService,
    plugin_id: &str,
    input: &ExecuteStateResetInput,
    scopes_digest: [u8; 32],
    remove_private_data: bool,
) -> Result<i64, PluginServiceError> {
    service
        .consent()
        .peek(input.actor_user_id, None, &input.consent_token, |p| {
            match_state_reset_consent(
                p,
                plugin_id,
                input.expected_revision,
                scopes_digest,
                remove_private_data,
            )
        })
}

async fn precheck_state_reset(
    state: &ApiState,
    plugin_id: &str,
    input: &ExecuteStateResetInput,
    state_revision: i64,
) -> Result<ResetExtent, PluginServiceError> {
    let pid = plugin_id.to_string();
    let expected_rev = input.expected_revision;
    let scopes = input.security_scopes.clone();
    let remove_private_data = input.remove_private_data;
    run_app_read(state, move |store| {
        let p = store
            .get_plugin(&pid)?
            .ok_or_else(|| PluginServiceError::not_found("plugin.missing", "plugin not found"))?;
        if let Some(active) = p.active_operation_id {
            return Err(PluginServiceError::Store(
                PluginError::OperationActive(active).into(),
            ));
        }
        if p.revision != expected_rev || p.revision == i64::MAX {
            return Err(PluginServiceError::Store(PluginError::Conflict.into()));
        }
        if !matches!(
            p.lifecycle,
            PluginLifecycle::InstalledDisabled | PluginLifecycle::Disabled
        ) || p.desired_enabled
            || store.has_unresolved_plugin_operations(&pid)?
        {
            return Err(PluginServiceError::Store(PluginError::NotDrained.into()));
        }
        let version = store.get_plugin_version(&pid, &p.package_hash)?;
        let extent = classify_reset_extent(
            &scopes,
            remove_private_data,
            is_process_version(version.as_ref()),
        )?;
        let scope_opt = (!scopes.is_empty()).then_some(scopes.as_slice());
        let current_preview = store.preview_plugin_state_reset(&pid, scope_opt)?;
        if current_preview.state_revision != state_revision {
            return Err(PluginServiceError::conflict(
                "plugin.consent_stale",
                "plugin state changed since preparation",
            ));
        }
        Ok(extent)
    })
    .await
}

struct StateResetTxParams {
    pid: String,
    actor: domain::UserId,
    expected_rev: i64,
    scopes: Vec<store::plugins::PluginSecurityScope>,
    remove_private_data: bool,
    extent: ResetExtent,
    state_revision: i64,
    scopes_digest: [u8; 32],
    consent: std::sync::Arc<super::reauth::ConsentStore>,
    consent_tok: String,
    reauth: std::sync::Arc<super::reauth::ReauthService>,
    reauth_tok: String,
    idem: String,
    req: store::plugins::CanonicalPluginRequest,
}

type StateResetTxOutcome = (
    OperationAdminView,
    Option<(
        store::plugins::PluginCommandClaim,
        String,
        serde_json::Value,
    )>,
);

fn verify_and_consume_reset_tokens(
    app: &store::App<'_>,
    p: &StateResetTxParams,
) -> Result<(), PluginServiceError> {
    p.consent.peek(p.actor, None, &p.consent_tok, |payload| {
        match_state_reset_consent(
            payload,
            &p.pid,
            p.expected_rev,
            p.scopes_digest,
            p.remove_private_data,
        )
        .map(|_| ())
    })?;
    p.reauth
        .consume_in_app_tx(app, p.actor, ReauthPurpose::PluginStateReset, &p.reauth_tok)?;
    let _ = p
        .consent
        .peek_consume(p.actor, None, &p.consent_tok, |payload| {
            match_state_reset_consent(
                payload,
                &p.pid,
                p.expected_rev,
                p.scopes_digest,
                p.remove_private_data,
            )
            .map(|_| ())
        })?;
    Ok(())
}

fn finalize_state_reset_in_app(
    app: &store::App<'_>,
    claim: &mut store::plugins::PluginCommandClaim,
    op_id: Uuid,
    pid: &str,
    generation: i64,
    package_hash: &str,
    reset: store::plugins::PluginStateResetResult,
    extent: ResetExtent,
) -> Result<StateResetTxOutcome, PluginServiceError> {
    let final_result = serde_json::json!({
        "plugin_id": pid,
        "deleted_kv_rows": reset.deleted_kv_rows,
        "deleted_blob_rows": reset.deleted_blob_rows,
        "plugin_generation": generation,
        "remove_private_data": extent == ResetExtent::AllIncludingProcessData,
        "private_data_removed": extent == ResetExtent::AllIncludingProcessData,
    });
    if extent == ResetExtent::AllIncludingProcessData {
        let pending_result = serde_json::json!({
            "plugin_id": pid,
            "deleted_kv_rows": reset.deleted_kv_rows,
            "deleted_blob_rows": reset.deleted_blob_rows,
            "plugin_generation": generation,
            "remove_private_data": true,
            "private_data_removed": false,
            "private_data_purge_pending": true,
        });
        let result_str = serde_json::to_string(&pending_result)
            .map_err(|e| PluginServiceError::invalid("plugin.invalid_state", e.to_string()))?;
        app.put_setting(&format!("plugin_op.result.{op_id}"), &result_str)?;
        app.record_pending_private_purge(&store::plugins::PendingPrivatePurge {
            operation_id: op_id,
            plugin_id: pid.to_string(),
            op_kind: "state-reset".to_string(),
            generation,
            package_hash: package_hash.to_string(),
            dir_purged: false,
            needs_registry_sync: false,
        })?;
        app.advance_staged_plugin_phase(claim, "purging_private_data", None, now_unix())?;
        Ok((
            load_app_operation_admin_view(app, op_id)?,
            Some((claim.clone(), package_hash.to_string(), final_result)),
        ))
    } else {
        app.complete_staged_plugin_operation(
            claim,
            PluginOperationState::Succeeded,
            "reset",
            Some(&final_result),
            None,
            now_unix(),
        )?;
        Ok((load_app_operation_admin_view(app, op_id)?, None))
    }
}

fn commit_state_reset_in_app(
    app: &store::App<'_>,
    p: StateResetTxParams,
) -> Result<OpBegin<StateResetTxOutcome>, PluginServiceError> {
    if let Some(op) = app.get_plugin_operation_by_idempotency(
        &PluginSubject::User(p.actor),
        Some(&p.pid),
        &p.idem,
        &p.req,
        "state-reset",
    )? {
        return Ok(OpBegin::Replayed(Box::new(load_app_operation_admin_view(
            app,
            op.operation_id,
        )?)));
    }
    let plugin = app
        .get_plugin(&p.pid)?
        .ok_or_else(|| PluginServiceError::not_found("plugin.missing", "plugin not found"))?;
    let version = app.get_plugin_version(&p.pid, &plugin.package_hash)?;
    let extent = classify_reset_extent(
        &p.scopes,
        p.remove_private_data,
        is_process_version(version.as_ref()),
    )?;
    if extent != p.extent {
        return Err(PluginServiceError::conflict(
            "plugin.consent_stale",
            "plugin runtime changed since preparation",
        ));
    }
    let state_policy = if extent == ResetExtent::AllIncludingProcessData {
        "reset-with-private-dir"
    } else {
        "reset"
    };
    let accepted = app.begin_staged_plugin_operation(&AcceptStagedPluginOperation {
        subject: PluginSubject::User(p.actor),
        idempotency_key: p.idem.clone(),
        request: p.req.clone(),
        op_kind: StagedPluginOpKind::StateReset,
        expected_revision: p.expected_rev,
        intent: StagedPluginIntent {
            target_plugin_id: p.pid.clone(),
            package_hash: None,
            version: None,
            artifact_path: None,
            state_policy: Some(state_policy.into()),
            target_config_digest: None,
            grants: Vec::new(),
        },
        cause: PluginCommandCause::root(format!("state-reset:{}", p.pid)),
    })?;
    let op_id = accepted.operation.operation_id;
    if accepted.replayed {
        return Ok(OpBegin::Replayed(Box::new(load_app_operation_admin_view(
            app, op_id,
        )?)));
    }
    let scope_opt = (!p.scopes.is_empty()).then_some(p.scopes.as_slice());
    let current_preview = app.preview_plugin_state_reset(&p.pid, scope_opt)?;
    if current_preview.state_revision != p.state_revision {
        return Err(PluginServiceError::conflict(
            "plugin.consent_stale",
            "plugin state changed since preparation",
        ));
    }
    let mut claim =
        app.claim_staged_plugin_operation(op_id, accepted.operation.revision, 0, now_unix())?;
    let reset = app.reset_plugin_state(&p.pid, p.expected_rev, Some(op_id), scope_opt)?;
    verify_and_consume_reset_tokens(app, &p)?;
    finalize_state_reset_in_app(
        app,
        &mut claim,
        op_id,
        &p.pid,
        plugin.generation,
        &plugin.package_hash,
        reset,
        extent,
    )
    .map(OpBegin::Proceed)
}

fn is_replayable_state_reset_err(err: &PluginServiceError) -> bool {
    is_consent_stale_err(err)
        || is_reauth_invalid_err(err)
        || matches!(
            err,
            PluginServiceError::Conflict { .. }
                | PluginServiceError::Store(StoreError::Plugin(
                    PluginError::Conflict
                        | PluginError::NotDrained
                        | PluginError::OperationActive(_)
                ))
        )
}

fn abort_state_reset_purge(
    state: &ApiState,
    claim: &mut store::plugins::PluginCommandClaim,
    pending: Option<&store::plugins::PendingPrivatePurge>,
    recorded_result: Option<&serde_json::Value>,
    now: i64,
    foreground: bool,
    resume_ctx: Option<&super::idempotency::ResumeIdempotencyCtx>,
) -> Result<(), PluginServiceError> {
    let op_id = claim.operation_id();
    super::service::run_foreground_app_tx(state, foreground, |app| {
        if let Some(pending) = pending {
            app.complete_pending_private_purge_operation(
                claim,
                &pending.plugin_id,
                pending.generation,
                &pending.package_hash,
                PluginOperationState::Failed,
                "recovery-aborted",
                recorded_result,
                Some("plugin state or generation changed before private data purge"),
                now,
            )?;
        } else {
            app.complete_staged_plugin_operation(
                claim,
                PluginOperationState::Failed,
                "recovery-aborted",
                recorded_result,
                Some("plugin generation changed before private data purge"),
                now,
            )?;
        }
        super::idempotency::settle_resume_idempotency_in_app(app, op_id, resume_ctx)?;
        Ok(())
    })
}

pub(super) fn recover_staged_state_reset_purge(
    state: &ApiState,
    claim: &mut store::plugins::PluginCommandClaim,
    _intent: &store::plugins::StagedPluginIntent,
    now: i64,
    foreground: bool,
    resume_ctx: Option<&super::idempotency::ResumeIdempotencyCtx>,
) -> Result<(), PluginServiceError> {
    let op_id = claim.operation_id();
    let admin = state.store.get_plugin_operation_admin(op_id)?;
    let recorded_result = admin.as_ref().and_then(|a| a.result_json.clone());
    let Some(pending) = state.store.get_pending_private_purge(op_id)? else {
        tracing::error!(%op_id, "恢复独立状态重置时缺少待清理私有目录记录，中止操作");
        return abort_state_reset_purge(
            state,
            claim,
            None,
            recorded_result.as_ref(),
            now,
            foreground,
            resume_ctx,
        );
    };

    let current_plugin = state.store.get_plugin(&pending.plugin_id)?;
    let matches_target = current_plugin.as_ref().is_some_and(|p| {
        p.generation == pending.generation
            && p.package_hash == pending.package_hash
            && !p.desired_enabled
            && p.active_operation_id == Some(op_id)
    });
    if !matches_target {
        return abort_state_reset_purge(
            state,
            claim,
            Some(&pending),
            recorded_result.as_ref(),
            now,
            foreground,
            resume_ctx,
        );
    }
    if !pending.dir_purged {
        if let Err(err) = super::uninstall_purge::purge_dir_sync(state, &pending.plugin_id) {
            tracing::error!(plugin_id = %pending.plugin_id, %op_id, error = %err, "恢复清理进程插件私有目录失败，保持操作未完成");
            return Err(PluginServiceError::conflict(
                "plugin.private_purge_failed",
                err,
            ));
        }
        super::service::run_foreground_app_tx(state, foreground, |app| {
            app.mark_pending_private_purge_dir_purged(
                op_id,
                &pending.plugin_id,
                pending.generation,
                &pending.package_hash,
            )?;
            Ok(())
        })?;
    }
    let mut final_result = recorded_result.unwrap_or_else(|| {
        serde_json::json!({
            "plugin_id": pending.plugin_id,
            "plugin_generation": pending.generation,
            "remove_private_data": true,
        })
    });
    if let Some(obj) = final_result.as_object_mut() {
        obj.insert("private_data_removed".into(), serde_json::Value::Bool(true));
        obj.remove("private_data_purge_pending");
    }
    super::service::run_foreground_app_tx(state, foreground, |app| {
        app.complete_pending_private_purge_operation(
            claim,
            &pending.plugin_id,
            pending.generation,
            &pending.package_hash,
            PluginOperationState::Succeeded,
            "reset",
            Some(&final_result),
            None,
            now,
        )?;
        super::idempotency::settle_resume_idempotency_in_app(app, op_id, resume_ctx)?;
        Ok(())
    })
}

async fn execute_state_reset_write(
    service: &PluginService,
    state: &ApiState,
    plugin_id: &str,
    input: ExecuteStateResetInput,
    state_revision: i64,
    scopes_digest: [u8; 32],
    extent: ResetExtent,
) -> Result<StateResetTxOutcome, PluginServiceError> {
    let actor = input.actor_user_id;
    let idem_retry = input.idempotency_key.clone();
    let req_retry = input.request.clone();
    let params = StateResetTxParams {
        pid: plugin_id.to_string(),
        actor,
        expected_rev: input.expected_revision,
        scopes: input.security_scopes,
        remove_private_data: input.remove_private_data,
        extent,
        state_revision,
        scopes_digest,
        consent: service.consent().clone(),
        consent_tok: input.consent_token,
        reauth: service.reauth().clone(),
        reauth_tok: input.reauth_token,
        idem: input.idempotency_key,
        req: input.request,
    };
    let write_res =
        run_app_write_tx(state, move |app| commit_state_reset_in_app(app, params)).await;
    match write_res {
        Ok(OpBegin::Replayed(v)) => Ok((*v, None)),
        Ok(OpBegin::Proceed(v)) => Ok(v),
        Err(err) => {
            if is_replayable_state_reset_err(&err)
                && let Some(replayed) = check_management_replay_after_write(
                    state,
                    actor,
                    Some(plugin_id),
                    &idem_retry,
                    &req_retry,
                    "state-reset",
                )
                .await?
            {
                return Ok((replayed, None));
            }
            Err(err)
        }
    }
}
