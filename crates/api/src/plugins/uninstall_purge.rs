//! Two-phase uninstall flow when `remove_private_data == true`.
//!
//! Ensures the staged operation stays in `Running / uninstall-purge-pending` until
//! the plugin's private data directory is actually purged under its directory lease,
//! preventing premature `Succeeded` / `private_data_removed: true` reports on failure.

use store::StoreError;
use store::plugins::{
    PluginCommandClaim, PluginError, PluginLifecycle, PluginOperationState, StagedPluginIntent,
};

use super::idempotency::{
    ResumeIdempotencyCtx, load_app_operation_admin_view, settle_resume_idempotency_in_app,
};
use super::process::ProcessPluginState;
use super::process::directory_lease::{remove_dir_strict, try_claim_directory};
use super::reauth::now_unix;
use super::service::run_foreground_app_tx;
use super::staging::gc_unreferenced_artifacts_with_store;
use super::types::{OperationAdminView, PluginServiceError};
use crate::management::ApiState;

pub(super) const UNINSTALL_PURGE_PHASE: &str = "uninstall-purge-pending";

pub(super) fn purge_dir_sync(state: &ApiState, plugin_id: &str) -> Result<(), String> {
    let status = state.plugins.process_supervisor().status(plugin_id).state;
    if status != ProcessPluginState::Stopped {
        return Err(format!(
            "process plugin `{plugin_id}` is still {status:?}; refusing private data purge"
        ));
    }
    let host_data_dir = state.store.data_dir();
    let _lease = try_claim_directory(host_data_dir, plugin_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "plugin data dir locked by another instance".to_string())?;
    let dir = super::process::plugin_data_dir(host_data_dir, plugin_id);
    remove_dir_strict(&dir).map_err(|e| e.to_string())
}

fn finalize_uninstall_after_purge(
    state: &ApiState,
    claim: &PluginCommandClaim,
    pid: &str,
    expected_generation: i64,
    expected_package_hash: &str,
    now: i64,
    foreground: bool,
    resume_ctx: Option<&ResumeIdempotencyCtx>,
) -> Result<(bool, Option<OperationAdminView>), PluginServiceError> {
    let op_id = claim.operation_id();
    let tx_out = run_foreground_app_tx(state, foreground, |app| {
        let current = app.get_plugin(pid)?;
        if let Some(plugin) = current.as_ref()
            && (plugin.generation != expected_generation
                || plugin.package_hash != expected_package_hash
                || !matches!(
                    plugin.lifecycle,
                    PluginLifecycle::Disabled | PluginLifecycle::InstalledDisabled
                )
                || plugin.desired_enabled
                || plugin.active_operation_id != Some(op_id))
        {
            app.complete_pending_uninstall_purge_operation(
                claim,
                pid,
                expected_generation,
                expected_package_hash,
                PluginOperationState::Failed,
                "recovery-aborted",
                Some("plugin state or generation changed before private data purge"),
                now,
            )?;
            settle_resume_idempotency_in_app(app, op_id, resume_ctx)?;
            return Ok(None);
        }
        let prev_gen = current
            .as_ref()
            .map_or(expected_generation, |p| p.generation);
        let (_, removed) = match app.complete_pending_uninstall_purge_operation(
            claim,
            pid,
            expected_generation,
            expected_package_hash,
            PluginOperationState::Succeeded,
            "uninstalled",
            None,
            now,
        ) {
            Ok(out) => out,
            Err(StoreError::Plugin(PluginError::NotDrained)) => {
                app.complete_pending_uninstall_purge_operation(
                    claim,
                    pid,
                    expected_generation,
                    expected_package_hash,
                    PluginOperationState::Failed,
                    "recovery-aborted",
                    Some("not-drained"),
                    now,
                )?;
                settle_resume_idempotency_in_app(app, op_id, resume_ctx)?;
                return Ok(None);
            }
            Err(err) => return Err(err.into()),
        };
        settle_resume_idempotency_in_app(app, op_id, resume_ctx)?;
        let view = if foreground {
            Some(load_app_operation_admin_view(app, op_id)?)
        } else {
            None
        };
        Ok(Some((removed, prev_gen, view)))
    })?;
    let Some((removed_bindings, prev_gen, view)) = tx_out else {
        return Ok((false, None));
    };
    super::reconcile::cleanup_plugin_tasks(
        state,
        removed_bindings.iter().map(|binding| binding.binding_id),
    );
    state.plugins.cache().evict_plugin(pid);
    state
        .plugins
        .in_flight()
        .on_uninstall(pid, prev_gen.saturating_add(1));
    let _ = super::registry_sync::sync_registry_snapshot(state, true);
    let _ = gc_unreferenced_artifacts_with_store(&state.store, state.plugins.staging_pins());
    Ok((true, view))
}

/// Foreground two-phase uninstall for `remove_private_data == true`.
/// Runs on a blocking worker after `process_supervisor.stop_plugin(pid)` has completed.
pub(super) fn execute_staged_uninstall_with_purge(
    state: &ApiState,
    claim: &mut PluginCommandClaim,
    pid: &str,
    drain_rev: i64,
) -> Result<OperationAdminView, PluginServiceError> {
    let op_id = claim.operation_id();
    let (expected_generation, expected_package_hash) = run_foreground_app_tx(state, true, |app| {
        app.begin_uninstall_private_purge(claim, pid, drain_rev, UNINSTALL_PURGE_PHASE, now_unix())
            .map_err(|err| match err {
                StoreError::Plugin(PluginError::NotFound) => {
                    PluginServiceError::not_found("plugin.missing", "plugin not found")
                }
                StoreError::Plugin(PluginError::NotDrained) => PluginServiceError::conflict(
                    "plugin.not_drained",
                    "plugin is currently enabling or draining",
                ),
                StoreError::Plugin(PluginError::Conflict) => PluginServiceError::conflict(
                    "plugin.conflict",
                    "uninstall operation conflict or cancelled",
                ),
                other => PluginServiceError::from(other),
            })
    })?;

    if let Err(err) = purge_dir_sync(state, pid) {
        tracing::error!(
            plugin_id = pid,
            %op_id,
            error = %err,
            "卸载前清理进程插件私有目录失败，保持操作未完成"
        );
        return Err(PluginServiceError::conflict(
            "plugin.private_purge_failed",
            format!("failed to purge process plugin data dir: {err}"),
        ));
    }
    run_foreground_app_tx(state, true, |app| {
        app.mark_pending_private_purge_dir_purged(
            op_id,
            pid,
            expected_generation,
            &expected_package_hash,
        )?;
        Ok(())
    })?;

    let (committed, view) = finalize_uninstall_after_purge(
        state,
        claim,
        pid,
        expected_generation,
        &expected_package_hash,
        now_unix(),
        true,
        None,
    )?;
    if !committed {
        return Err(PluginServiceError::conflict(
            "plugin.conflict",
            "plugin state changed before uninstall completed",
        ));
    }
    view.ok_or_else(|| PluginServiceError::Io("missing uninstall operation view".into()))
}

fn finalize_switch_purge_result(
    recorded: Option<serde_json::Value>,
    plugin: &store::plugins::PluginRecord,
    had_pending: bool,
) -> serde_json::Value {
    match recorded {
        Some(mut val) => {
            if let Some(obj) = val.as_object_mut()
                && had_pending
            {
                obj.insert("private_data_removed".into(), serde_json::Value::Bool(true));
                obj.remove("private_data_purge_pending");
            }
            val
        }
        None => serde_json::json!({
            "plugin_id": plugin.plugin_id,
            "package_hash": plugin.package_hash,
            "generation": plugin.generation,
            "plugin_generation": plugin.generation,
            "private_data_removed": had_pending,
            "recovered": true,
        }),
    }
}

fn switch_purge_matches(
    plugin: &store::plugins::PluginRecord,
    pending: &store::plugins::PendingPrivatePurge,
    op_id: uuid::Uuid,
) -> bool {
    matches!(pending.op_kind.as_str(), "upgrade" | "rollback")
        && plugin.plugin_id == pending.plugin_id
        && plugin.generation == pending.generation
        && plugin.package_hash == pending.package_hash
        && !plugin.desired_enabled
        && plugin.active_operation_id == Some(op_id)
}

pub(super) fn finalize_recovered_switch_purge(
    state: &ApiState,
    claim: &mut PluginCommandClaim,
    plugin: &store::plugins::PluginRecord,
    now: i64,
    foreground: bool,
    resume_ctx: Option<&ResumeIdempotencyCtx>,
) -> Result<(), PluginServiceError> {
    let op_id = claim.operation_id();
    let pending = state.store.get_pending_private_purge(op_id)?;
    let admin = state.store.get_plugin_operation_admin(op_id)?;
    let recorded_result = admin.as_ref().and_then(|a| a.result_json.clone());
    if let Some(ref p) = pending {
        if !switch_purge_matches(plugin, p, op_id) {
            return run_foreground_app_tx(state, foreground, |app| {
                app.complete_pending_private_purge_operation(
                    claim,
                    &p.plugin_id,
                    p.generation,
                    &p.package_hash,
                    PluginOperationState::Failed,
                    "recovery-aborted",
                    recorded_result.as_ref(),
                    Some("plugin state or generation changed before private data purge"),
                    now,
                )?;
                settle_resume_idempotency_in_app(app, op_id, resume_ctx)?;
                Ok(())
            });
        }
        if !p.dir_purged {
            if let Err(err) = purge_dir_sync(state, &plugin.plugin_id) {
                tracing::error!(plugin_id = %plugin.plugin_id, %op_id, error = %err,
                    "恢复升级重置清理进程插件私有目录失败，保持操作未完成");
                return Err(PluginServiceError::conflict(
                    "plugin.private_purge_failed",
                    err,
                ));
            }
            run_foreground_app_tx(state, foreground, |app| {
                app.mark_pending_private_purge_dir_purged(
                    op_id,
                    &p.plugin_id,
                    p.generation,
                    &p.package_hash,
                )?;
                Ok(())
            })?;
        }
        state.plugins.cache().evict_plugin(&plugin.plugin_id);
        state
            .plugins
            .in_flight()
            .close_dispatch(&plugin.plugin_id, plugin.generation.saturating_add(1));
        if p.needs_registry_sync {
            super::registry_sync::sync_registry_snapshot(state, true)?;
        }
        let result = finalize_switch_purge_result(recorded_result, plugin, true);
        return run_foreground_app_tx(state, foreground, |app| {
            let _ = super::recovery::best_effort_seed_tasks_for_plugin_in_app(app, plugin);
            app.complete_pending_private_purge_operation(
                claim,
                &p.plugin_id,
                p.generation,
                &p.package_hash,
                PluginOperationState::Succeeded,
                "switched",
                Some(&result),
                None,
                now,
            )?;
            settle_resume_idempotency_in_app(app, op_id, resume_ctx)?;
            Ok(())
        });
    }
    let result = finalize_switch_purge_result(recorded_result, plugin, false);
    run_foreground_app_tx(state, foreground, |app| {
        let _ = super::recovery::best_effort_seed_tasks_for_plugin_in_app(app, plugin);
        app.complete_staged_plugin_operation(
            claim,
            PluginOperationState::Succeeded,
            "switched",
            Some(&result),
            None,
            now,
        )?;
        settle_resume_idempotency_in_app(app, op_id, resume_ctx)?;
        Ok(())
    })?;
    state.plugins.cache().evict_plugin(&plugin.plugin_id);
    state
        .plugins
        .in_flight()
        .close_dispatch(&plugin.plugin_id, plugin.generation.saturating_add(1));
    let _ = super::registry_sync::sync_registry_snapshot(state, true);
    Ok(())
}

fn ensure_pending_uninstall_purge(
    state: &ApiState,
    claim: &mut PluginCommandClaim,
    pid: &str,
    now: i64,
    foreground: bool,
    resume_ctx: Option<&ResumeIdempotencyCtx>,
) -> Result<Option<store::plugins::PendingPrivatePurge>, PluginServiceError> {
    let op_id = claim.operation_id();
    if let Some(pending) = state.store.get_pending_private_purge(op_id)? {
        return Ok(Some(pending));
    }
    let Some(plugin) = state.store.get_plugin(pid)? else {
        let result = serde_json::json!({
            "plugin_id": pid,
            "private_data_removed": true,
            "removed_tasks": 0,
        });
        run_foreground_app_tx(state, foreground, |app| {
            app.complete_staged_plugin_operation(
                claim,
                PluginOperationState::Succeeded,
                "uninstalled",
                Some(&result),
                None,
                now,
            )?;
            settle_resume_idempotency_in_app(app, op_id, resume_ctx)?;
            Ok(())
        })?;
        return Ok(None);
    };
    let can_begin = plugin.active_operation_id == Some(op_id)
        && matches!(
            plugin.lifecycle,
            PluginLifecycle::Disabled | PluginLifecycle::InstalledDisabled
        )
        && !plugin.desired_enabled;
    if !can_begin {
        run_foreground_app_tx(state, foreground, |app| {
            app.complete_staged_plugin_operation(
                claim,
                PluginOperationState::Failed,
                "recovery-aborted",
                None,
                Some("plugin state changed before private data purge"),
                now,
            )?;
            settle_resume_idempotency_in_app(app, op_id, resume_ctx)?;
            Ok(())
        })?;
        return Ok(None);
    }
    let (generation, package_hash) = run_foreground_app_tx(state, foreground, |app| {
        app.begin_uninstall_private_purge(claim, pid, plugin.revision, UNINSTALL_PURGE_PHASE, now)
            .map_err(PluginServiceError::from)
    })?;
    Ok(Some(store::plugins::PendingPrivatePurge {
        operation_id: op_id,
        plugin_id: pid.to_string(),
        op_kind: "uninstall".into(),
        generation,
        package_hash,
        dir_purged: false,
        needs_registry_sync: true,
    }))
}

/// Recovery path for staged uninstall operations with `remove_private_data == true`
/// or phase `uninstall-purge-pending`.
pub(super) fn recover_staged_uninstall_with_purge(
    state: &ApiState,
    claim: &mut PluginCommandClaim,
    intent: &StagedPluginIntent,
    now: i64,
    foreground: bool,
    resume_ctx: Option<&ResumeIdempotencyCtx>,
) -> Result<(), PluginServiceError> {
    let op_id = claim.operation_id();
    let pid = &intent.target_plugin_id;
    let Some(pending) =
        ensure_pending_uninstall_purge(state, claim, pid, now, foreground, resume_ctx)?
    else {
        return Ok(());
    };
    let current = state.store.get_plugin(pid)?;
    let matches_current = pending.op_kind == "uninstall"
        && pending.plugin_id == *pid
        && match current.as_ref() {
            Some(plugin) => {
                plugin.generation == pending.generation
                    && plugin.package_hash == pending.package_hash
                    && matches!(
                        plugin.lifecycle,
                        PluginLifecycle::Disabled | PluginLifecycle::InstalledDisabled
                    )
                    && !plugin.desired_enabled
                    && plugin.active_operation_id == Some(op_id)
            }
            None => true,
        };
    if !matches_current {
        return run_foreground_app_tx(state, foreground, |app| {
            app.complete_pending_uninstall_purge_operation(
                claim,
                &pending.plugin_id,
                pending.generation,
                &pending.package_hash,
                PluginOperationState::Failed,
                "recovery-aborted",
                Some("plugin state or generation changed before private data purge"),
                now,
            )?;
            settle_resume_idempotency_in_app(app, op_id, resume_ctx)?;
            Ok(())
        });
    }
    if !pending.dir_purged {
        if let Err(err) = purge_dir_sync(state, pid) {
            tracing::error!(
                plugin_id = %pid,
                %op_id,
                error = %err,
                "恢复卸载时清理进程插件私有目录失败，保持操作未完成"
            );
            return Err(PluginServiceError::conflict(
                "plugin.private_purge_failed",
                format!("failed to purge process plugin data dir: {err}"),
            ));
        }
        run_foreground_app_tx(state, foreground, |app| {
            app.mark_pending_private_purge_dir_purged(
                op_id,
                &pending.plugin_id,
                pending.generation,
                &pending.package_hash,
            )?;
            Ok(())
        })?;
    }
    let _ = finalize_uninstall_after_purge(
        state,
        claim,
        &pending.plugin_id,
        pending.generation,
        &pending.package_hash,
        now,
        foreground,
        resume_ctx,
    )?;
    Ok(())
}
