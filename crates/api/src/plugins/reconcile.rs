use domain::{PluginOperationId, SiteId};
use store::plugins::{
    PluginError, PluginGrantScope, PluginLifecycle, PluginLifecycleObservation, PluginOperation,
    PluginOperationState, PluginPendingCommand, PluginReconciliationObservation,
    PluginReconciliationOutcome,
};
use store::{
    SiteMaintenanceAction, SiteMaintenanceReceipt, SiteMaintenanceReceiptFilter,
    SiteMaintenanceState, StoreError,
};

use super::commands::{needs_reconcile, project_command_job, project_reconcile_job};
use super::errors::PluginServiceError;
use super::lifecycle_ops::{has_active_plugin_job, sync_all_plugin_tasks};
use super::recovery::settle_interrupted_lifecycle_operation;
use super::tasks::{is_plugin_active_for_binding, sync_task_binding};
use crate::jobs_writer::JobsMutationError;
use crate::management::ApiState;

const PAGE_SIZE: usize = 64;

const FLOOR_PREFIX: &str = "plugin.generation_floor.";

pub fn recover_startup(state: &ApiState) -> Result<(), PluginServiceError> {
    seed_in_flight_generation_floors(state)?;
    super::recovery::recover_all_staged_operations(state)?;
    seed_in_flight_generation_floors(state)?;
    recover_task_syncs(state, false)?;
    recover_task_syncs(state, true)?;
    interrupt_running_commands(state)?;
    let _ =
        crate::download_service::reconcile_pending_operations(state, crate::job_loop::unix_now());
    reconcile_pending(state, crate::job_loop::unix_now())?;
    super::registry_sync::sync_registry_snapshot(state, false)?;
    Ok(())
}

fn seed_in_flight_generation_floors(state: &ApiState) -> Result<(), PluginServiceError> {
    for key in state.store.list_setting_keys_with_prefix(FLOOR_PREFIX)? {
        if let Some(pid) = key.strip_prefix(FLOOR_PREFIX)
            && !pid.is_empty()
            && let Some(raw) = state.store.get_setting(&key)?
            && let Ok(floor) = raw.parse::<i64>()
            && floor > 0
        {
            state.plugins.in_flight().close_dispatch(pid, floor);
        }
    }
    for plugin in super::PluginService::list_all_plugins(&state.store, None)? {
        let min_open = if plugin.lifecycle == PluginLifecycle::Enabled && plugin.desired_enabled {
            plugin.generation
        } else {
            plugin.generation.saturating_add(1)
        };
        state
            .plugins
            .in_flight()
            .close_dispatch(&plugin.plugin_id, min_open);
    }
    Ok(())
}

fn recover_task_syncs(state: &ApiState, active_only: bool) -> Result<(), PluginServiceError> {
    let mut after = None;
    loop {
        let batch = state
            .store
            .pending_plugin_task_sync(after, Some(PAGE_SIZE))?;
        let next_after = batch.last().map(|b| b.binding_id);
        let len = batch.len();
        for binding in batch {
            let active = is_plugin_active_for_binding(state, &binding)?;
            if active == active_only {
                sync_task_binding(state, &binding)?;
            }
        }
        if len < PAGE_SIZE || next_after == after {
            break;
        }
        after = next_after;
    }
    Ok(())
}

fn interrupt_running_commands(state: &ApiState) -> Result<(), PluginServiceError> {
    let mut after = None;
    loop {
        let batch = state
            .store
            .unresolved_plugin_commands(after, Some(PAGE_SIZE))?;
        let next_after = batch.last().map(|p| p.operation.operation_id);
        let len = batch.len();
        for pending in batch {
            if pending.operation.state != PluginOperationState::Running
                || pending.operation.generation.is_none()
            {
                continue;
            }
            match state.store.record_plugin_command_interruption(
                pending.operation.operation_id,
                pending.operation.revision,
                pending.operation.generation,
                pending.attempt,
            ) {
                Ok(_)
                | Err(StoreError::Plugin(
                    PluginError::Conflict | PluginError::EffectDispositionRequired,
                )) => {}
                Err(error) => return Err(error.into()),
            }
        }
        if len < PAGE_SIZE || next_after == after {
            break;
        }
        after = next_after;
    }
    Ok(())
}

pub fn reconcile_pending(state: &ApiState, now: i64) -> Result<(), PluginServiceError> {
    if !state.instance_writable() || state.write_gate.is_closed() {
        return Ok(());
    }
    reconcile_drain_effects(state, now)?;
    reconcile_enabling_plugins_step(state)?;
    reconcile_draining_plugins_step(state)?;
    Ok(())
}

pub(crate) fn reconcile_drain_effects(
    state: &ApiState,
    now: i64,
) -> Result<(), PluginServiceError> {
    if !state.instance_writable() || state.write_gate.is_closed() {
        return Ok(());
    }
    let _ = crate::download_service::reconcile_pending_operations(state, now);
    reconcile_task_step(state)?;
    reconcile_pending_commands_step(state)?;
    reconcile_unresolved_step(state)?;
    Ok(())
}

fn reconcile_enabling_plugins_step(state: &ApiState) -> Result<(), PluginServiceError> {
    let items =
        super::PluginService::list_all_plugins(&state.store, Some(PluginLifecycle::Enabling))?;
    let mut any_finalized = false;
    for plugin in items {
        let Some(op_id) = plugin.active_operation_id else {
            continue;
        };
        if state.plugins.is_op_active_in_process(op_id) {
            continue;
        }
        let obs = PluginLifecycleObservation {
            plugin_id: plugin.plugin_id.clone(),
            operation_id: op_id,
            revision: plugin.revision,
            generation: plugin.generation,
            workers_exited: true,
            unknown_effects_reconciled: true,
            validation_succeeded: false,
        };
        let finalized = state.store.app_write(|app| {
            if state.plugins.is_op_active_in_process(op_id) {
                return Ok(false);
            }
            match app.finalize_plugin_lifecycle_checked(&obs, Some("lifecycle-interrupted")) {
                Ok(_) => Ok(true),
                Err(StoreError::Plugin(PluginError::Conflict | PluginError::NotDrained)) => {
                    Ok(false)
                }
                Err(err) => Err(err),
            }
        })?;
        if finalized {
            any_finalized = true;
            state
                .plugins
                .in_flight()
                .close_dispatch(&plugin.plugin_id, plugin.generation.saturating_add(1));
            let _ = sync_all_plugin_tasks(state, &plugin.plugin_id);
            let _ = settle_interrupted_lifecycle_operation(
                &state.store,
                op_id,
                false,
                "lifecycle-interrupted",
            );
        }
    }
    if any_finalized {
        let _ = super::registry_sync::sync_registry_snapshot(state, true);
    }
    Ok(())
}

fn reconcile_draining_plugins_step(state: &ApiState) -> Result<(), PluginServiceError> {
    let items =
        super::PluginService::list_all_plugins(&state.store, Some(PluginLifecycle::Draining))?;
    let any_draining = !items.is_empty();
    let mut any_finalized = false;
    for plugin in items {
        let Some(op_id) = plugin.active_operation_id else {
            continue;
        };
        let admin = state.store.get_plugin_operation_admin(op_id)?;
        if admin
            .as_ref()
            .is_some_and(|a| a.operation.state == PluginOperationState::Running)
            && state.plugins.is_op_active_in_process(op_id)
        {
            continue;
        }
        let in_flight_idle = state.plugins.in_flight().active_count(&plugin.plugin_id) == 0;
        let runtime_idle = state
            .plugins
            .maybe_runtime()
            .is_none_or(|rt| rt.active_plugin_count(&plugin.plugin_id) == 0);
        let jobs_idle = !has_active_plugin_job(state, &plugin.plugin_id);
        if !in_flight_idle || !runtime_idle || !jobs_idle {
            continue;
        }
        if let Some(ref admin_op) = admin
            && admin_op.intent.is_some()
        {
            if state.plugins.is_op_active_in_process(op_id)
                || super::idempotency::has_active_resume_claim(&state.store, op_id)
            {
                continue;
            }
            let Some(_guard) = state.plugins.try_acquire_staged_op(op_id) else {
                continue;
            };
            if super::idempotency::has_active_resume_claim(&state.store, op_id) {
                continue;
            }
            super::recovery::recover_one_staged_operation(state, admin_op)?;
            any_finalized = true;
            continue;
        }
        let obs = PluginLifecycleObservation {
            plugin_id: plugin.plugin_id.clone(),
            operation_id: op_id,
            revision: plugin.revision,
            generation: plugin.generation,
            workers_exited: true,
            unknown_effects_reconciled: true,
            validation_succeeded: true,
        };
        let finalized_admin = state.store.app_write(|app| {
            let cur_admin = app.get_plugin_operation_admin(op_id)?;
            if cur_admin
                .as_ref()
                .is_some_and(|a| a.operation.state == PluginOperationState::Running)
                && state.plugins.is_op_active_in_process(op_id)
            {
                return Ok(None);
            }
            match app.finalize_plugin_lifecycle_checked(&obs, None) {
                Ok(_) => Ok(Some(cur_admin)),
                Err(StoreError::Plugin(PluginError::Conflict | PluginError::NotDrained)) => {
                    Ok(None)
                }
                Err(err) => Err(err),
            }
        })?;
        if let Some(cur_admin) = finalized_admin {
            any_finalized = true;
            state
                .plugins
                .in_flight()
                .close_dispatch(&plugin.plugin_id, plugin.generation.saturating_add(1));
            let _ = sync_all_plugin_tasks(state, &plugin.plugin_id);
            if cur_admin.is_some_and(|a| a.intent.is_some()) {
                let _ = super::op_settlement::settle_failed_staged_operation_mode(
                    state,
                    op_id,
                    "recovery-aborted",
                    false,
                );
            } else {
                let _ =
                    settle_interrupted_lifecycle_operation(&state.store, op_id, true, "disabled");
            }
        }
    }
    if any_draining || any_finalized {
        let _ = super::registry_sync::sync_registry_snapshot(state, true);
    }
    Ok(())
}

fn reconcile_task_step(state: &ApiState) -> Result<(), PluginServiceError> {
    let after = *state.plugins.tasks_cursor().lock();
    let mut batch = state
        .store
        .pending_plugin_task_sync(after, Some(PAGE_SIZE))?;
    if batch.is_empty() && after.is_some() {
        batch = state
            .store
            .pending_plugin_task_sync(None, Some(PAGE_SIZE))?;
    }
    *state.plugins.tasks_cursor().lock() = batch.last().map(|b| b.binding_id);
    for binding in batch {
        if let Err(error) = sync_task_binding(state, &binding) {
            if matches!(error, PluginServiceError::Store(StoreError::WriteBusy)) {
                return Err(error);
            }
            tracing::error!(binding_id = %binding.binding_id, %error, "Plugin task sync remains pending");
        }
    }
    Ok(())
}

fn reconcile_pending_commands_step(state: &ApiState) -> Result<(), PluginServiceError> {
    let after = state.plugins.commands_cursor().lock().clone();
    let mut batch =
        state
            .store
            .pending_plugin_commands(after.as_ref(), Some(PAGE_SIZE), i64::MAX)?;
    if batch.is_empty() && after.is_some() {
        batch = state
            .store
            .pending_plugin_commands(None, Some(PAGE_SIZE), i64::MAX)?;
    }
    *state.plugins.commands_cursor().lock() = batch.last().map(|item| item.cursor.clone());
    for item in batch {
        if item.operation.generation.is_none() {
            continue;
        }
        if let Err(error) = project_command_job(state, &item.operation) {
            if matches!(error, PluginServiceError::Store(StoreError::WriteBusy)) {
                return Err(error);
            }
            tracing::error!(operation_id = %item.operation.operation_id, %error, "Plugin command projection remains pending");
        }
    }
    Ok(())
}

fn reconcile_unresolved_step(state: &ApiState) -> Result<(), PluginServiceError> {
    let after = *state.plugins.unresolved_cursor().lock();
    let mut batch = state
        .store
        .unresolved_plugin_commands(after, Some(PAGE_SIZE))?;
    if batch.is_empty() && after.is_some() {
        batch = state
            .store
            .unresolved_plugin_commands(None, Some(PAGE_SIZE))?;
    }
    *state.plugins.unresolved_cursor().lock() =
        batch.last().map(|item| item.operation.operation_id);
    for item in batch {
        if !needs_reconcile(&item.operation) {
            continue;
        }
        if is_site_maintenance_kind(&item.operation.kind)
            && is_plugin_draining(state, item.operation.plugin_id.as_deref())
            && matches!(
                reconcile_operation(
                    state,
                    PluginOperationId::from_uuid(item.operation.operation_id),
                ),
                Ok(Some(ref op)) if op.state.is_terminal()
            )
        {
            continue;
        }
        if let Err(error) = project_reconcile_job(state, &item.operation) {
            if matches!(error, PluginServiceError::Store(StoreError::WriteBusy)) {
                return Err(error);
            }
            tracing::error!(operation_id = %item.operation.operation_id, %error, "Plugin reconcile projection remains pending");
        }
    }
    Ok(())
}

pub(crate) fn reconcile_pending_in_loop(
    state: &ApiState,
    now: i64,
) -> Result<(), JobsMutationError> {
    match reconcile_pending(state, now) {
        Ok(()) => Ok(()),
        Err(PluginServiceError::Store(e)) => Err(JobsMutationError::Acquire(e)),
        Err(PluginServiceError::Jobs(e)) => Err(JobsMutationError::Queue(e)),
        Err(other) => Err(JobsMutationError::Queue(jobs::JobError::Identity(
            other.to_string(),
        ))),
    }
}

const SITE_MAINT_PENDING_GRACE_SECS: i64 = 60;

fn is_site_maintenance_kind(kind: &str) -> bool {
    matches!(
        kind,
        "site.maintenance" | "site.check-in" | "site.verify-session"
    )
}

fn is_plugin_draining(state: &ApiState, plugin_id: Option<&str>) -> bool {
    plugin_id
        .and_then(|pid| state.store.get_plugin(pid).ok().flatten())
        .is_some_and(|p| p.lifecycle == PluginLifecycle::Draining)
}

fn site_scope_ids(targets: &[PluginGrantScope]) -> Vec<SiteId> {
    targets
        .iter()
        .filter_map(|scope| match scope {
            PluginGrantScope::Site(id) => Some(*id),
            PluginGrantScope::Object { kind, id } if kind.trim() == "site" => {
                id.trim().parse::<SiteId>().ok()
            }
            _ => None,
        })
        .collect()
}

fn load_command_payload_json(
    state: &ApiState,
    operation_id: uuid::Uuid,
) -> Option<serde_json::Value> {
    use rusqlite::{OptionalExtension, params};
    let bytes: Option<Vec<u8>> = state
        .store
        .with_read(store::Db::App, |conn| {
            conn.query_row(
                "SELECT payload FROM plugin_command_payloads WHERE operation_id = ?1",
                params![operation_id.to_string()],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
        })
        .ok()
        .flatten();
    bytes.and_then(|raw| serde_json::from_slice(&raw).ok())
}

fn resolve_site_maintenance_target(
    op_kind: &str,
    targets: &[PluginGrantScope],
    payload: Option<&serde_json::Value>,
) -> Option<(SiteId, SiteMaintenanceAction)> {
    let payload_site_id = payload
        .and_then(|v| v.get("site_id"))
        .and_then(|v| v.as_str())
        .and_then(|s| s.trim().parse::<SiteId>().ok());
    let target_site_ids = site_scope_ids(targets);
    let site_id = match payload_site_id {
        Some(sid) => {
            if !target_site_ids.is_empty() && !target_site_ids.contains(&sid) {
                return None;
            }
            sid
        }
        None if target_site_ids.len() == 1 => target_site_ids[0],
        None => return None,
    };
    let action = match op_kind {
        "site.check-in" => SiteMaintenanceAction::CheckIn,
        "site.verify-session" => SiteMaintenanceAction::VerifySession,
        "site.maintenance" => {
            let raw_action = payload
                .and_then(|v| v.get("action"))
                .and_then(|v| v.as_str())?
                .trim()
                .to_ascii_lowercase();
            match raw_action.as_str() {
                "checkin" | "check-in" => SiteMaintenanceAction::CheckIn,
                "verify" | "verify-session" => SiteMaintenanceAction::VerifySession,
                _ => return None,
            }
        }
        _ => return None,
    };
    Some((site_id, action))
}

fn match_receipts_in_window<'a>(
    receipts: &'a [SiteMaintenanceReceipt],
    site_id: SiteId,
    action: SiteMaintenanceAction,
    op: &PluginOperation,
) -> Vec<&'a SiteMaintenanceReceipt> {
    let by_created: Vec<&SiteMaintenanceReceipt> = receipts
        .iter()
        .filter(|r| {
            r.site_id == site_id
                && r.action == action
                && r.window_start_utc <= op.created_at
                && op.created_at < r.window_end_utc
        })
        .collect();
    if !by_created.is_empty() {
        return by_created;
    }
    receipts
        .iter()
        .filter(|r| {
            r.site_id == site_id
                && r.action == action
                && r.window_start_utc <= op.updated_at
                && op.updated_at < r.window_end_utc
        })
        .collect()
}

fn reconcile_site_maintenance_command(
    state: &ApiState,
    pending: &PluginPendingCommand,
) -> Option<PluginReconciliationOutcome> {
    let op = &pending.operation;
    if !is_site_maintenance_kind(&op.kind) {
        return None;
    }
    let now = crate::job_loop::unix_now();
    let draining = is_plugin_draining(state, op.plugin_id.as_deref());
    let payload = load_command_payload_json(state, op.operation_id);
    let Some((site_id, action)) =
        resolve_site_maintenance_target(&op.kind, &pending.targets, payload.as_ref())
    else {
        if !draining && now.saturating_sub(op.updated_at) < SITE_MAINT_PENDING_GRACE_SECS {
            return None;
        }
        tracing::info!(
            operation_id = %op.operation_id,
            kind = %op.kind,
            phase = %op.phase,
            "reconciled-unconfirmed: converging site maintenance operation without receipt target to Failed"
        );
        return Some(PluginReconciliationOutcome::Failed);
    };
    let filter = SiteMaintenanceReceiptFilter {
        site_id: Some(site_id),
        action: Some(action),
        state: None,
    };
    let receipts = state
        .store
        .list_site_maintenance_receipts(&filter, None, Some(20))
        .ok()
        .map(|page| page.items)
        .unwrap_or_default();
    let matching = match_receipts_in_window(&receipts, site_id, action, op);
    if matching
        .iter()
        .any(|r| r.state == SiteMaintenanceState::Completed)
    {
        return Some(PluginReconciliationOutcome::Succeeded);
    }
    if matching
        .iter()
        .any(|r| r.state == SiteMaintenanceState::Failed)
    {
        return Some(PluginReconciliationOutcome::Failed);
    }
    if matching
        .iter()
        .any(|r| r.state == SiteMaintenanceState::Unknown)
    {
        if !draining {
            return None;
        }
        tracing::info!(
            operation_id = %op.operation_id,
            kind = %op.kind,
            phase = %op.phase,
            "reconciled-unconfirmed: converging Unknown site maintenance receipt to Failed during plugin drain"
        );
        return Some(PluginReconciliationOutcome::Failed);
    }
    let has_fresh_pending = matching.iter().any(|r| {
        r.state == SiteMaintenanceState::Pending
            && now.saturating_sub(r.updated_at) < SITE_MAINT_PENDING_GRACE_SECS
    });
    let within_missing_grace =
        matching.is_empty() && now.saturating_sub(op.updated_at) < SITE_MAINT_PENDING_GRACE_SECS;
    if (has_fresh_pending || within_missing_grace) && !draining {
        return None;
    }
    tracing::info!(
        operation_id = %op.operation_id,
        kind = %op.kind,
        phase = %op.phase,
        "reconciled-unconfirmed: converging unconfirmed site maintenance operation to Failed"
    );
    Some(PluginReconciliationOutcome::Failed)
}

pub fn reconcile_operation(
    state: &ApiState,
    op_id: PluginOperationId,
) -> Result<Option<PluginOperation>, String> {
    let pending = state
        .store
        .plugin_command_status(op_id.as_uuid())
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("plugin operation {op_id} not found"))?;
    if pending.operation.state.is_terminal() || !needs_reconcile(&pending.operation) {
        return Ok(Some(pending.operation));
    }
    if pending.operation.state == PluginOperationState::Unknown
        && pending.operation.phase == "cancel-requested"
        && let Some(admin) = state
            .store
            .get_plugin_operation_admin(op_id.as_uuid())
            .map_err(|e| e.to_string())?
        && admin.intent.is_some()
    {
        super::recovery::reconcile_cancel_requested_staged_op(state, &admin)
            .map_err(|e| e.to_string())?;
        return state
            .store
            .plugin_command_status(op_id.as_uuid())
            .map_err(|e| e.to_string())
            .map(|p| p.map(|x| x.operation));
    }
    let outcome = state
        .plugins
        .effects()
        .reconcile(op_id, &pending.operation.kind, pending.attempt)
        .or_else(|| {
            matches!(
                pending.operation.kind.as_str(),
                "downloader.add"
                    | "downloader.control"
                    | "downloader.delete-task"
                    | "downloader.prepare-cleanup"
                    | "downloader.delete-files"
            )
            .then(|| {
                crate::download_service::reconcile_plugin_command_step(
                    state,
                    op_id,
                    &pending.operation.kind,
                    pending.attempt,
                    &pending.targets,
                )
            })
            .flatten()
        })
        .or_else(|| reconcile_site_maintenance_command(state, &pending));
    let Some(outcome) = outcome else {
        return Ok(None);
    };
    match state
        .store
        .reconcile_plugin_command(&PluginReconciliationObservation {
            operation_id: op_id.as_uuid(),
            revision: pending.operation.revision,
            generation: pending.operation.generation,
            attempt: pending.attempt,
            outcome,
        }) {
        Ok(updated) => Ok(Some(updated)),
        Err(StoreError::Plugin(PluginError::Conflict)) => Ok(state
            .store
            .plugin_command_status(op_id.as_uuid())
            .map_err(|e| e.to_string())?
            .map(|p| p.operation)),
        Err(error) => Err(error.to_string()),
    }
}

pub fn run_reconcile_job(state: &ApiState, job: &jobs::Job) -> Result<(), String> {
    let jobs::JobScope::PluginOperation(op_id) = job.scope else {
        return Err("PluginReconcile requires PluginOperation scope".into());
    };
    match reconcile_operation(state, op_id)? {
        Some(_) => Ok(()),
        None => Err(format!(
            "plugin operation {op_id} effect remains unknown; awaiting reconciliation"
        )),
    }
}
