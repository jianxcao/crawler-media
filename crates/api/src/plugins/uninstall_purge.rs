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
    expected_generation: Option<i64>,
    now: i64,
    foreground: bool,
    resume_ctx: Option<&ResumeIdempotencyCtx>,
) -> Result<(bool, Option<OperationAdminView>), PluginServiceError> {
    let op_id = claim.operation_id();
    let tx_out = run_foreground_app_tx(state, foreground, |app| {
        let mut removed = Vec::new();
        let mut prev_gen = 0i64;
        if let Some(plugin) = app.get_plugin(pid)? {
            if let Some(gen_expected) = expected_generation
                && plugin.generation != gen_expected
            {
                app.complete_staged_plugin_operation(
                    claim,
                    PluginOperationState::Failed,
                    "recovery-aborted",
                    None,
                    Some("plugin generation changed before private data purge"),
                    now,
                )?;
                settle_resume_idempotency_in_app(app, op_id, resume_ctx)?;
                return Ok(None);
            }
            if !matches!(
                plugin.lifecycle,
                PluginLifecycle::Disabled | PluginLifecycle::InstalledDisabled
            ) || plugin.desired_enabled
            {
                app.complete_staged_plugin_operation(
                    claim,
                    PluginOperationState::Failed,
                    "recovery-aborted",
                    None,
                    Some("not-drained"),
                    now,
                )?;
                settle_resume_idempotency_in_app(app, op_id, resume_ctx)?;
                return Ok(None);
            }
            prev_gen = plugin.generation;
            let res = match app.uninstall_plugin(pid, plugin.revision, Some(op_id), true) {
                Ok(r) => r,
                Err(StoreError::Plugin(PluginError::NotDrained)) => {
                    app.complete_staged_plugin_operation(
                        claim,
                        PluginOperationState::Failed,
                        "recovery-aborted",
                        None,
                        Some("not-drained"),
                        now,
                    )?;
                    settle_resume_idempotency_in_app(app, op_id, resume_ctx)?;
                    return Ok(None);
                }
                Err(err) => return Err(err.into()),
            };
            removed = res.removed_task_bindings;
        }
        let result = serde_json::json!({
            "plugin_id": pid,
            "private_data_removed": true,
            "removed_tasks": removed.len(),
        });
        app.complete_staged_plugin_operation(
            claim,
            PluginOperationState::Succeeded,
            "uninstalled",
            Some(&result),
            None,
            now,
        )?;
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
    let expected_generation = run_foreground_app_tx(state, true, |app| {
        let plugin = app
            .get_plugin(pid)?
            .ok_or_else(|| PluginServiceError::not_found("plugin.missing", "plugin not found"))?;
        if plugin.revision != drain_rev {
            return Err(PluginServiceError::conflict(
                "plugin.revision_conflict",
                "plugin revision mismatch",
            ));
        }
        if !matches!(
            plugin.lifecycle,
            PluginLifecycle::Disabled | PluginLifecycle::InstalledDisabled
        ) || plugin.desired_enabled
        {
            return Err(PluginServiceError::conflict(
                "plugin.not_drained",
                "plugin is currently enabling or draining",
            ));
        }
        let pending_meta = serde_json::json!({
            "plugin_id": pid,
            "plugin_generation": plugin.generation,
            "remove_private_data": true,
        });
        let meta_str = serde_json::to_string(&pending_meta)
            .map_err(|e| PluginServiceError::invalid("plugin.invalid_state", e.to_string()))?;
        app.put_setting(&format!("plugin_op.result.{op_id}"), &meta_str)?;
        app.advance_staged_plugin_phase(claim, UNINSTALL_PURGE_PHASE, None, now_unix())?;
        Ok(plugin.generation)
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

    let (committed, view) = finalize_uninstall_after_purge(
        state,
        claim,
        pid,
        Some(expected_generation),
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
    plugin.plugin_id == pending.plugin_id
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
    let admin = state.store.get_plugin_operation_admin(op_id)?;
    let recorded_gen = admin
        .as_ref()
        .and_then(|a| a.result_json.as_ref())
        .and_then(|r| r.get("plugin_generation"))
        .and_then(serde_json::Value::as_i64);
    let current = state.store.get_plugin(pid)?;
    let matches_current = match (current.as_ref(), recorded_gen) {
        (Some(plugin), Some(expected_gen)) => {
            plugin.generation == expected_gen
                && matches!(
                    plugin.lifecycle,
                    PluginLifecycle::Disabled | PluginLifecycle::InstalledDisabled
                )
                && !plugin.desired_enabled
        }
        (Some(plugin), None) => {
            matches!(
                plugin.lifecycle,
                PluginLifecycle::Disabled | PluginLifecycle::InstalledDisabled
            ) && !plugin.desired_enabled
        }
        (None, _) => true,
    };
    if !matches_current {
        return run_foreground_app_tx(state, foreground, |app| {
            app.complete_staged_plugin_operation(
                claim,
                PluginOperationState::Failed,
                "recovery-aborted",
                None,
                Some("plugin state or generation changed before private data purge"),
                now,
            )?;
            settle_resume_idempotency_in_app(app, op_id, resume_ctx)?;
            Ok(())
        });
    }
    let expected_gen = recorded_gen.or_else(|| current.as_ref().map(|p| p.generation));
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
    let _ = finalize_uninstall_after_purge(
        state,
        claim,
        pid,
        expected_gen,
        now,
        foreground,
        resume_ctx,
    )?;
    Ok(())
}
