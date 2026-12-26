use std::collections::HashMap;

use domain::UserId;
use store::StoreError;
use store::plugins::{
    AcceptPluginOperation, AcceptStagedPluginOperation, CanonicalPluginRequest, PluginCommandCause,
    PluginCommandClaim, PluginError, PluginLifecycle, PluginLifecycleObservation,
    PluginOperationState, PluginRecord, PluginSubject, StagedPluginIntent, StagedPluginOpKind,
};
use uuid::Uuid;

use super::config_ops::{effective_public_config, run_app_write_tx};
use super::idempotency::{OpBegin, load_app_operation_admin_view};
use super::lifecycle_drain::drain_claimed_management_op_sync;
use super::op_settlement::complete_non_staged_app_op;
pub(crate) use super::op_settlement::{
    check_management_replay, check_management_replay_after_write, complete_non_staged_op,
    load_operation_admin_view, op_to_admin_view,
};
use super::reauth::now_unix;
use super::service::{PluginService, run_app_read, run_blocking, run_foreground_app_tx};
use super::staging::gc_unreferenced_artifacts_with_store;
use super::tasks::sync_task_binding_with_handles;
use super::types::{
    DisablePluginInput, EnablePluginInput, OperationAdminView, PluginServiceError,
    PluginTaskRevision, UninstallPluginInput,
};
use super::wasm_runner::validate_installed_components;
use crate::management::ApiState;

// This runs on the App writer in the same transaction as the guarded mutation. It must
// match the complete binding set (including disabled tasks), not just the
// caller's previously enabled subset. Pagination bounds each SQLite query.
pub(super) fn matches_task_snapshot(
    app: &store::App<'_>,
    plugin_id: &str,
    expected: &[PluginTaskRevision],
) -> Result<bool, StoreError> {
    let mut remaining: HashMap<_, _> = expected
        .iter()
        .map(|row| {
            (
                row.task_id.as_str(),
                (row.binding_id, row.definition_revision),
            )
        })
        .collect();
    if remaining.len() != expected.len() {
        return Ok(false);
    }
    let mut cursor: Option<String> = None;
    loop {
        let page = app.list_plugin_task_bindings(plugin_id, cursor.as_deref(), Some(200))?;
        for binding in page.items {
            if remaining.remove(binding.task_id.as_str())
                != Some((binding.binding_id, binding.definition_revision))
            {
                return Ok(false);
            }
        }
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => return Ok(remaining.is_empty()),
        }
    }
}

pub(crate) fn sync_all_plugin_tasks(
    state: &ApiState,
    plugin_id: &str,
) -> Result<(), PluginServiceError> {
    let mut after: Option<String> = None;
    loop {
        let page = state
            .store
            .list_plugin_task_bindings(plugin_id, after.as_deref(), Some(200))?;
        for binding in &page.items {
            sync_task_binding_with_handles(&state.store, &state.jobs, binding)?;
        }
        match page.next_cursor {
            Some(next) if Some(&next) != after.as_ref() => after = Some(next),
            _ => break,
        }
    }
    Ok(())
}

pub(crate) fn has_active_plugin_job(state: &ApiState, plugin_id: &str) -> bool {
    let binding_ids: Vec<Uuid> = {
        let attempts = state.active_job_attempts.lock();
        attempts
            .values()
            .filter_map(|job| match job.scope {
                jobs::JobScope::PluginTask(bid) => Some(bid.as_uuid()),
                _ => None,
            })
            .collect()
    };
    binding_ids.into_iter().any(|bid| {
        state
            .store
            .get_plugin_task_binding_by_id(bid)
            .ok()
            .flatten()
            .is_some_and(|b| b.plugin_id == plugin_id)
    })
}

fn finalize_enable_in_store(
    app: &store::App<'_>,
    plugin_id: &str,
    snapshot: &store::plugins::PluginActivationSnapshot,
    claim: &PluginCommandClaim,
    succeeded: bool,
    phase: &str,
    fail_reason: Option<&str>,
) -> Result<bool, PluginServiceError> {
    let (mut succeeded, mut phase, mut fail_reason) = (succeeded, phase, fail_reason);
    if succeeded {
        let latest_cfg = app.get_plugin_config(plugin_id)?;
        if let Err((reason, _)) =
            effective_public_config(app, &snapshot.version, latest_cfg.as_ref())
        {
            succeeded = false;
            phase = reason;
            fail_reason = Some(reason);
        }
    }
    let op_id = claim.operation_id();
    match app.finalize_plugin_lifecycle_checked(
        &PluginLifecycleObservation {
            plugin_id: plugin_id.to_string(),
            operation_id: op_id,
            revision: snapshot.plugin.revision,
            generation: snapshot.plugin.generation,
            workers_exited: true,
            unknown_effects_reconciled: true,
            validation_succeeded: succeeded,
        },
        fail_reason,
    ) {
        Ok(finalized) => {
            let policy_rejected = succeeded && finalized.lifecycle != PluginLifecycle::Enabled;
            let final_ok = succeeded && !policy_rejected;
            let final_phase = if policy_rejected {
                finalized
                    .failure_reason
                    .as_deref()
                    .unwrap_or("activation-policy-denied")
            } else {
                phase
            };
            complete_non_staged_app_op(app, claim, final_ok, final_phase)?;
            Ok(final_ok)
        }
        Err(StoreError::Plugin(PluginError::Conflict)) => {
            if let Some(admin) = app.get_plugin_operation_admin(op_id)?
                && !admin.operation.state.is_terminal()
            {
                let _ = complete_non_staged_app_op(app, claim, false, "aborted");
            }
            Ok(false)
        }
        Err(err) => Err(err.into()),
    }
}

async fn load_plugin_for_uninstall(
    state: &ApiState,
    plugin_id: &str,
    input: &UninstallPluginInput,
) -> Result<Result<PluginRecord, OperationAdminView>, PluginServiceError> {
    let pid_read = plugin_id.to_string();
    let current = match run_app_read(state, move |store| {
        store
            .get_plugin(&pid_read)?
            .ok_or_else(|| PluginServiceError::not_found("plugin.missing", "plugin not found"))
    })
    .await
    {
        Ok(p) => p,
        Err(err) => {
            if let Some(replayed) = check_management_replay_after_write(
                state,
                input.actor_user_id,
                Some(plugin_id),
                &input.idempotency_key,
                &input.request,
                "uninstall",
            )
            .await?
            {
                return Ok(Err(replayed));
            }
            return Err(err);
        }
    };
    if current.revision != input.expected_revision {
        if let Some(replayed) = check_management_replay_after_write(
            state,
            input.actor_user_id,
            Some(plugin_id),
            &input.idempotency_key,
            &input.request,
            "uninstall",
        )
        .await?
        {
            return Ok(Err(replayed));
        }
        return Err(PluginServiceError::conflict(
            "plugin.revision_conflict",
            "plugin revision mismatch",
        ));
    }
    Ok(Ok(current))
}

async fn begin_staged_uninstall_claim(
    state: &ApiState,
    plugin_id: &str,
    input: &UninstallPluginInput,
    drain_rev: i64,
) -> Result<
    OpBegin<(
        PluginCommandClaim,
        Option<super::service::ActiveStagedOpGuard>,
    )>,
    PluginServiceError,
> {
    let pid = plugin_id.to_string();
    let actor = input.actor_user_id;
    let idem = input.idempotency_key.clone();
    let req = input.request.clone();
    let state_policy = if input.remove_private_data {
        "remove"
    } else {
        "preserve"
    }
    .to_string();
    let st_guard = state.clone();
    run_app_write_tx(state, move |app| {
        let accepted = app.begin_staged_plugin_operation(&AcceptStagedPluginOperation {
            subject: PluginSubject::User(actor),
            idempotency_key: idem,
            request: req,
            op_kind: StagedPluginOpKind::Uninstall,
            expected_revision: drain_rev,
            intent: StagedPluginIntent {
                target_plugin_id: pid.clone(),
                package_hash: None,
                version: None,
                artifact_path: None,
                state_policy: Some(state_policy),
                target_config_digest: None,
                grants: Vec::new(),
            },
            cause: PluginCommandCause::root(format!("uninstall:{pid}")),
        })?;
        if accepted.replayed {
            return Ok(OpBegin::Replayed(Box::new(load_app_operation_admin_view(
                app,
                accepted.operation.operation_id,
            )?)));
        }
        let claim = app.claim_staged_plugin_operation(
            accepted.operation.operation_id,
            accepted.operation.revision,
            0,
            now_unix(),
        )?;
        let guard = st_guard.plugins.try_acquire_staged_op(claim.operation_id());
        Ok(OpBegin::Proceed((claim, guard)))
    })
    .await
}

fn validate_enabling_snapshot_sync(
    service_state: &ApiState,
    validation_host: &plugin_host::PluginHost,
    pid: &str,
    actor: UserId,
    snapshot: store::plugins::PluginActivationSnapshot,
) -> (
    store::plugins::PluginActivationSnapshot,
    Result<(), (&'static str, String)>,
) {
    let cfg = match effective_public_config(
        service_state.store.as_ref(),
        &snapshot.version,
        snapshot.config.as_ref(),
    ) {
        Ok(cfg) => cfg,
        Err((reason, msg)) => return (snapshot, Err((reason, msg))),
    };
    let res = validate_installed_components(
        service_state,
        validation_host,
        pid,
        &snapshot.version,
        actor,
        Some(cfg),
    )
    .map_err(|e| ("validation-rejected", e.to_string()))
    .and_then(|()| {
        super::registry_sync::validate_enabling_plugin_providers(
            service_state,
            &snapshot.plugin,
            &snapshot.version,
        )
        .map_err(|e| ("registry-collision", e))
    });
    (snapshot, res)
}

impl PluginService {
    pub async fn enable_plugin(
        &self,
        state: &ApiState,
        plugin_id: &str,
        input: EnablePluginInput,
    ) -> Result<OperationAdminView, PluginServiceError> {
        if let Some(replayed) = check_management_replay(
            state,
            input.actor_user_id,
            Some(plugin_id),
            &input.idempotency_key,
            &input.request,
            "enable",
        )
        .await?
        {
            return Ok(replayed);
        }

        let pid_check = plugin_id.to_string();
        run_app_read(state, move |store| {
            if let Some(plugin) = store.get_plugin(&pid_check)?
                && let Some(version) =
                    store.get_plugin_version(&plugin.plugin_id, &plugin.package_hash)?
            {
                super::process::lifecycle::check_process_trust_for_enable(
                    store,
                    &plugin.plugin_id,
                    &version,
                )?;
            }
            Ok(())
        })
        .await?;

        let pid = plugin_id.to_string();
        let expected_rev = input.expected_revision;
        let actor = input.actor_user_id;
        let idem = input.idempotency_key.clone();
        let req = input.request.clone();
        let st_guard = state.clone();
        let (snapshot, claim, _op_guard) = match run_app_write_tx(state, move |app| {
            let accepted = app.accept_plugin_operation(&AcceptPluginOperation {
                plugin_id: Some(pid.clone()),
                subject: PluginSubject::User(actor),
                idempotency_key: idem,
                request: req,
                kind: "enable".into(),
                expected_revision: Some(expected_rev),
                expected_generation: None,
                cause: PluginCommandCause::root(format!("enable:{pid}")),
            })?;
            let op_id = accepted.operation.operation_id;
            if accepted.replayed {
                return Ok(OpBegin::Replayed(Box::new(load_app_operation_admin_view(
                    app, op_id,
                )?)));
            }
            let snapshot = app.begin_plugin_enable_checked(&pid, expected_rev, op_id)?;
            let claim =
                app.claim_plugin_command(op_id, accepted.operation.revision, None, 0, now_unix())?;
            let guard = st_guard.plugins.try_acquire_staged_op(op_id);
            Ok(OpBegin::Proceed((snapshot, claim, guard)))
        })
        .await?
        {
            OpBegin::Replayed(view) => return Ok(*view),
            OpBegin::Proceed(triple) => triple,
        };

        let service_state = state.clone();
        let pid = plugin_id.to_string();
        let validation_host = self
            .validation_host()
            .map_err(|e| PluginServiceError::invalid("plugin.invalid_component", e.to_string()))?
            .clone();
        let (view, activated) = finalize_plugin_enable_blocking(
            service_state,
            validation_host,
            pid,
            actor,
            snapshot,
            claim,
            _op_guard,
        )
        .await?;
        if activated
            && state.instance_writable()
            && let Err(err) =
                super::process::lifecycle::ensure_process_plugin_started(state, plugin_id).await
        {
            tracing::warn!(plugin_id, error = %err, "failed to start process plugin after enable");
        }
        Ok(view)
    }

    pub async fn disable_plugin(
        &self,
        state: &ApiState,
        plugin_id: &str,
        input: DisablePluginInput,
    ) -> Result<OperationAdminView, PluginServiceError> {
        self.disable_plugin_with_task_snapshot(state, plugin_id, input, None)
            .await
    }

    pub(crate) async fn disable_plugin_with_task_snapshot(
        &self,
        state: &ApiState,
        plugin_id: &str,
        input: DisablePluginInput,
        expected_tasks: Option<Vec<PluginTaskRevision>>,
    ) -> Result<OperationAdminView, PluginServiceError> {
        if let Some(replayed) = check_management_replay(
            state,
            input.actor_user_id,
            Some(plugin_id),
            &input.idempotency_key,
            &input.request,
            "disable",
        )
        .await?
        {
            return Ok(replayed);
        }

        let pid_read = plugin_id.to_string();
        let current = run_app_read(state, move |store| {
            store
                .get_plugin(&pid_read)?
                .ok_or_else(|| PluginServiceError::not_found("plugin.missing", "plugin not found"))
        })
        .await?;
        if current.revision != input.expected_revision
            || current.lifecycle != PluginLifecycle::Enabled
        {
            if let Some(replayed) = check_management_replay_after_write(
                state,
                input.actor_user_id,
                Some(plugin_id),
                &input.idempotency_key,
                &input.request,
                "disable",
            )
            .await?
            {
                return Ok(replayed);
            }
            return Err(if current.revision != input.expected_revision {
                PluginServiceError::conflict("plugin.revision_conflict", "plugin revision mismatch")
            } else {
                PluginServiceError::conflict("plugin.conflict", "plugin is not enabled")
            });
        }

        let pid = plugin_id.to_string();
        let expected_rev = input.expected_revision;
        let actor = input.actor_user_id;
        let idem = input.idempotency_key.clone();
        let req = input.request.clone();
        let st_guard = state.clone();
        let (draining, claim, _op_guard) = match run_app_write_tx(state, move |app| {
            let accepted = app.accept_plugin_operation(&AcceptPluginOperation {
                plugin_id: Some(pid.clone()),
                subject: PluginSubject::User(actor),
                idempotency_key: idem,
                request: req,
                kind: "disable".into(),
                expected_revision: Some(expected_rev),
                expected_generation: None,
                cause: PluginCommandCause::root(format!("disable:{pid}")),
            })?;
            let op_id = accepted.operation.operation_id;
            if accepted.replayed {
                return Ok(OpBegin::Replayed(Box::new(load_app_operation_admin_view(
                    app, op_id,
                )?)));
            }
            if let Some(expected) = expected_tasks
                && !matches_task_snapshot(app, &pid, &expected)?
            {
                return Err(PluginServiceError::conflict(
                    "plugin.revision_conflict",
                    "plugin task definitions changed before disable",
                ));
            }
            let draining = app.begin_plugin_lifecycle(&pid, expected_rev, op_id, false)?;
            let claim =
                app.claim_plugin_command(op_id, accepted.operation.revision, None, 0, now_unix())?;
            let guard = st_guard.plugins.try_acquire_staged_op(op_id);
            Ok(OpBegin::Proceed((draining, claim, guard)))
        })
        .await?
        {
            OpBegin::Replayed(view) => return Ok(*view),
            OpBegin::Proceed(triple) => triple,
        };
        if draining.lifecycle == PluginLifecycle::Draining {
            self.in_flight()
                .close_dispatch(plugin_id, draining.generation);
        }
        super::process::lifecycle::stop_process_plugin_strict(self, plugin_id).await?;

        let s = state.clone();
        let reason = input.reason.clone();
        let op_id = claim.operation_id();
        run_blocking(move || {
            let _guard = _op_guard;
            drain_claimed_management_op_sync(&s, &draining, &claim, reason.as_deref(), "disabled")?;
            super::registry_sync::sync_registry_snapshot(&s, true)?;
            load_operation_admin_view(&s.store, op_id)
        })
        .await
    }

    pub async fn uninstall_plugin(
        &self,
        state: &ApiState,
        plugin_id: &str,
        input: UninstallPluginInput,
    ) -> Result<OperationAdminView, PluginServiceError> {
        if let Some(replayed) = check_management_replay(
            state,
            input.actor_user_id,
            Some(plugin_id),
            &input.idempotency_key,
            &input.request,
            "uninstall",
        )
        .await?
        {
            return Ok(replayed);
        }

        let current = match load_plugin_for_uninstall(state, plugin_id, &input).await? {
            Ok(p) => p,
            Err(replayed) => return Ok(replayed),
        };
        let drain_rev = match ensure_drained_for_uninstall(
            self,
            state,
            plugin_id,
            &current,
            input.actor_user_id,
        )
        .await
        {
            Ok(rev) => rev,
            Err(err) => {
                if let Some(replayed) = check_management_replay_after_write(
                    state,
                    input.actor_user_id,
                    Some(plugin_id),
                    &input.idempotency_key,
                    &input.request,
                    "uninstall",
                )
                .await?
                {
                    return Ok(replayed);
                }
                return Err(err);
            }
        };

        let op_lock = self.process_supervisor().plugin_op_lock(plugin_id);
        let _plugin_op_guard = if input.remove_private_data {
            Some(op_lock.lock_owned().await)
        } else {
            None
        };
        let (mut claim, _active_op_guard) =
            match begin_staged_uninstall_claim(state, plugin_id, &input, drain_rev).await? {
                OpBegin::Replayed(view) => return Ok(*view),
                OpBegin::Proceed(pair) => pair,
            };
        if input.remove_private_data {
            self.process_supervisor()
                .stop_plugin(plugin_id)
                .await
                .map_err(|err| {
                    PluginServiceError::conflict("plugin.process_stop_failed", err.to_string())
                })?;
        }
        let op_id = claim.operation_id();
        let s = state.clone();
        let pid = plugin_id.to_string();
        let remove_private = input.remove_private_data;
        run_blocking(move || {
            let _guard = _active_op_guard;
            let _plock = _plugin_op_guard;
            let res = if remove_private {
                super::uninstall_purge::execute_staged_uninstall_with_purge(
                    &s, &mut claim, &pid, drain_rev,
                )
            } else {
                execute_staged_uninstall(&s, &claim, &pid, drain_rev)
            };
            if res.as_ref().is_err_and(|e| {
                !super::recovery::is_transient_or_admission_err(e)
                    && !matches!(
                        e,
                        PluginServiceError::Conflict {
                            code: "plugin.private_purge_failed",
                            ..
                        }
                    )
            }) && !s.store.has_pending_private_purge(op_id).unwrap_or(false)
            {
                let _ = super::op_settlement::settle_failed_staged_operation_mode(
                    &s,
                    op_id,
                    "uninstall-failed",
                    true,
                );
            }
            res
        })
        .await
    }
}

async fn finalize_plugin_enable_blocking(
    service_state: ApiState,
    validation_host: plugin_host::PluginHost,
    pid: String,
    actor: UserId,
    snapshot: store::plugins::PluginActivationSnapshot,
    claim: PluginCommandClaim,
    _op_guard: Option<super::service::ActiveStagedOpGuard>,
) -> Result<(OperationAdminView, bool), PluginServiceError> {
    let op_id = claim.operation_id();
    run_blocking(move || {
        let _guard = _op_guard;
        let (snapshot, res) =
            validate_enabling_snapshot_sync(&service_state, &validation_host, &pid, actor, snapshot);
        let (succeeded, phase, fail_reason) = match &res {
            Ok(()) => (true, "enabled", None),
            Err((reason, _)) => (false, *reason, Some(*reason)),
        };
        let enabling_gen = snapshot.plugin.generation;
        let activated = run_foreground_app_tx(&service_state, true, |app| {
            finalize_enable_in_store(app, &pid, &snapshot, &claim, succeeded, phase, fail_reason)
        })?;
        if activated {
            service_state
                .plugins
                .in_flight()
                .seed_generation_floor(&pid, enabling_gen);
            let _ = sync_all_plugin_tasks(&service_state, &pid);
            if let Err(err) = super::registry_sync::sync_registry_snapshot(&service_state, true) {
                tracing::error!(plugin_id = %pid, error = %err, "Failed to publish RegistrySnapshot after plugin enable");
            }
        } else {
            service_state
                .plugins
                .in_flight()
                .close_dispatch(&pid, enabling_gen.saturating_add(1));
        }
        Ok((
            load_operation_admin_view(&service_state.store, op_id)?,
            activated,
        ))
    })
    .await
}

async fn ensure_drained_for_uninstall(
    service: &PluginService,
    state: &ApiState,
    plugin_id: &str,
    current: &PluginRecord,
    actor: UserId,
) -> Result<i64, PluginServiceError> {
    if current.lifecycle == PluginLifecycle::Enabled {
        let pid = plugin_id.to_string();
        let rev = current.revision;
        let st_guard = state.clone();
        let (draining, claim, _op_guard) = run_app_write_tx(state, move |app| {
            let accepted = app.accept_plugin_operation(&AcceptPluginOperation {
                plugin_id: Some(pid.clone()),
                subject: PluginSubject::User(actor),
                idempotency_key: format!("uninstall-drain:{pid}:{rev}:{}", Uuid::new_v4()),
                request: CanonicalPluginRequest {
                    method: "POST".into(),
                    path: format!("/plugins/{pid}/disable"),
                    body_digest: [0; 32],
                },
                kind: "disable".into(),
                expected_revision: Some(rev),
                expected_generation: None,
                cause: PluginCommandCause::root(format!("uninstall-drain:{pid}")),
            })?;
            let op_id = accepted.operation.operation_id;
            let draining = app.begin_plugin_lifecycle(&pid, rev, op_id, false)?;
            let claim =
                app.claim_plugin_command(op_id, accepted.operation.revision, None, 0, now_unix())?;
            let guard = st_guard.plugins.try_acquire_staged_op(op_id);
            Ok((draining, claim, guard))
        })
        .await?;
        if draining.lifecycle == PluginLifecycle::Draining {
            service
                .in_flight()
                .close_dispatch(plugin_id, draining.generation);
        }
        let op_lock = service.process_supervisor().plugin_op_lock(plugin_id);
        let _plugin_op_guard = op_lock.lock_owned().await;
        service
            .process_supervisor()
            .stop_plugin(plugin_id)
            .await
            .map_err(|err| {
                PluginServiceError::conflict("plugin.process_stop_failed", err.to_string())
            })?;
        let s = state.clone();
        let drained = run_blocking(move || {
            let _guard = _op_guard;
            let res = drain_claimed_management_op_sync(&s, &draining, &claim, None, "disabled")?;
            super::registry_sync::sync_registry_snapshot(&s, true)?;
            Ok(res)
        })
        .await?;
        Ok(drained.revision)
    } else if matches!(
        current.lifecycle,
        PluginLifecycle::InstalledDisabled | PluginLifecycle::Disabled
    ) && !current.desired_enabled
    {
        Ok(current.revision)
    } else {
        Err(PluginServiceError::conflict(
            "plugin.not_drained",
            "plugin is currently enabling or draining",
        ))
    }
}

fn execute_staged_uninstall(
    s: &ApiState,
    claim: &PluginCommandClaim,
    pid: &str,
    drain_rev: i64,
) -> Result<OperationAdminView, PluginServiceError> {
    let op_id = claim.operation_id();
    let (uninstalled, prev_gen, view) = super::service::run_foreground_app_tx(s, true, |app| {
        let prev_gen = app.get_plugin(pid)?.map_or(0, |p| p.generation);
        let uninstalled = app.uninstall_plugin(pid, drain_rev, Some(op_id), false)?;
        let result = serde_json::json!({
            "plugin_id": pid,
            "private_data_removed": false,
            "removed_tasks": uninstalled.removed_task_bindings.len(),
        });
        app.complete_staged_plugin_operation(
            claim,
            PluginOperationState::Succeeded,
            "uninstalled",
            Some(&result),
            None,
            now_unix(),
        )?;
        let view = load_app_operation_admin_view(app, op_id)?;
        Ok((uninstalled, prev_gen, view))
    })?;
    super::reconcile::cleanup_plugin_tasks(
        s,
        uninstalled
            .removed_task_bindings
            .iter()
            .map(|binding| binding.binding_id),
    );
    s.plugins.cache().evict_plugin(pid);
    s.plugins
        .in_flight()
        .on_uninstall(pid, prev_gen.saturating_add(1));
    let _ = super::registry_sync::sync_registry_snapshot(s, true);
    let _ = gc_unreferenced_artifacts_with_store(&s.store, s.plugins.staging_pins());
    Ok(view)
}
