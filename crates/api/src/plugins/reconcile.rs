use domain::PluginOperationId;
use store::StoreError;
use store::plugins::{
    PluginError, PluginLifecycle, PluginLifecycleObservation, PluginOperation,
    PluginOperationState, PluginPendingCommand, PluginReconciliationObservation,
    is_site_maintenance_command_kind as is_site_maintenance_kind,
};

use super::commands::{needs_reconcile, project_command_job, project_reconcile_job};
use super::errors::PluginServiceError;
use super::lifecycle_ops::{has_active_plugin_job, sync_all_plugin_tasks};
use super::tasks::{is_plugin_active_for_binding, sync_task_binding};
use crate::jobs_writer::JobsMutationError;
use crate::management::ApiState;

const PAGE_SIZE: usize = 64;

const FLOOR_PREFIX: &str = "plugin.generation_floor.";

pub fn recover_startup(state: &ApiState) -> Result<(), PluginServiceError> {
    seed_in_flight_generation_floors(state)?;
    interrupt_running_commands(state)?;
    super::recovery::recover_all_staged_operations(state)?;
    seed_in_flight_generation_floors(state)?;
    recover_task_syncs(state, false)?;
    recover_task_syncs(state, true)?;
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
            state.plugins.in_flight().seed_generation_floor(pid, floor);
        }
    }
    for plugin in super::PluginService::list_all_plugins(&state.store, None)? {
        // App still denies dispatch while Enabling, but its exact generation
        // must remain available if a live validation completes successfully.
        let min_open = if matches!(
            plugin.lifecycle,
            PluginLifecycle::Enabled | PluginLifecycle::Enabling
        ) && plugin.desired_enabled
        {
            plugin.generation
        } else {
            plugin.generation.saturating_add(1)
        };
        state
            .plugins
            .in_flight()
            .seed_generation_floor(&plugin.plugin_id, min_open);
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

fn reconcile_task_run_in_scan(
    state: &ApiState,
    pending: &PluginPendingCommand,
) -> Result<bool, PluginServiceError> {
    match super::task_ops::reconcile_task_run(state, pending) {
        Err(error) if super::recovery::is_transient_or_admission_err(&error) => {
            // A busy Jobs writer is expected at takeover. Leave this dispatch
            // unresolved for the next tick without skipping other startup work.
            tracing::warn!(
                operation_id = %pending.operation.operation_id,
                %error,
                "Plugin task dispatch reconciliation deferred"
            );
            Ok(true)
        }
        result => result,
    }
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
            if reconcile_task_run_in_scan(state, &pending)? {
                continue;
            }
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
    crate::download_service::plugin_command_cleanup::reconcile_auto_cleanup_receipts(state, now);
    if let Err(error) = reconcile_task_cleanup_step(state) {
        tracing::warn!(%error, "Could not read pending plugin task cleanup");
    }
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
        let finalized = match state.store.app_write(|app| {
            if state.plugins.is_op_active_in_process(op_id) {
                return Ok(false);
            }
            app.finalize_interrupted_plugin_lifecycle(&obs, Some("lifecycle-interrupted"))?;
            Ok(true)
        }) {
            Ok(finalized) => finalized,
            Err(StoreError::Plugin(PluginError::Conflict | PluginError::NotDrained)) => false,
            Err(error) => return Err(error.into()),
        };
        if finalized {
            any_finalized = true;
            state
                .plugins
                .in_flight()
                .close_dispatch(&plugin.plugin_id, plugin.generation.saturating_add(1));
            let _ = sync_all_plugin_tasks(state, &plugin.plugin_id);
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
    let mut any_finalized = false;
    for plugin in &items {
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
            any_finalized |= state
                .store
                .get_plugin(&plugin.plugin_id)?
                .is_none_or(|current| {
                    current.lifecycle != PluginLifecycle::Draining
                        || current.active_operation_id != Some(op_id)
                });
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
        let finalized = match state.store.app_write(|app| {
            let cur_admin = app.get_plugin_operation_admin(op_id)?;
            if cur_admin.as_ref().is_some_and(|a| a.intent.is_some())
                || (cur_admin
                    .as_ref()
                    .is_some_and(|a| a.operation.state == PluginOperationState::Running)
                    && state.plugins.is_op_active_in_process(op_id))
            {
                return Ok(false);
            }
            app.finalize_interrupted_plugin_lifecycle(&obs, None)?;
            Ok(true)
        }) {
            Ok(finalized) => finalized,
            Err(StoreError::Plugin(PluginError::Conflict | PluginError::NotDrained)) => false,
            Err(error) => return Err(error.into()),
        };
        if finalized {
            any_finalized = true;
            state
                .plugins
                .in_flight()
                .close_dispatch(&plugin.plugin_id, plugin.generation.saturating_add(1));
            let _ = sync_all_plugin_tasks(state, &plugin.plugin_id);
        }
    }
    let sync = if any_finalized {
        super::registry_sync::sync_registry_snapshot(state, true)
    } else if !items.is_empty() {
        let draining_ids: Vec<_> = items.iter().map(|p| p.plugin_id.as_str()).collect();
        super::registry_sync::sync_registry_for_draining_plugins(state, &draining_ids)
    } else {
        Ok(())
    };
    if let Err(error) = sync {
        tracing::warn!(%error, "could not publish registry after draining plugins");
    }
    Ok(())
}

fn reconcile_task_cleanup_step(state: &ApiState) -> Result<(), StoreError> {
    let after = *state.plugins.task_cleanup_cursor().lock();
    let mut batch = state.store.pending_plugin_task_cleanup(after, PAGE_SIZE)?;
    if batch.is_empty() && after.is_some() {
        batch = state.store.pending_plugin_task_cleanup(None, PAGE_SIZE)?;
    }
    *state.plugins.task_cleanup_cursor().lock() = batch.last().copied();
    cleanup_plugin_tasks(state, batch);
    Ok(())
}

/// A missing Jobs definition also satisfies the obligation: a previous attempt
/// may have committed deletion and crashed before its App acknowledgement.
pub(super) fn cleanup_plugin_tasks(state: &ApiState, ids: impl IntoIterator<Item = uuid::Uuid>) {
    let mut ids = ids.into_iter().peekable();
    if ids.peek().is_none() || !state.instance_writable() || state.write_gate.is_closed() {
        return;
    }
    let confirmed = {
        let queue = match state.jobs.acquire() {
            Ok(queue) => queue,
            Err(error) => {
                tracing::warn!(%error, "Plugin task cleanup awaits Jobs admission");
                return;
            }
        };
        let mut confirmed = Vec::new();
        for binding in ids {
            let id = domain::PluginTaskBindingId::from_uuid(binding);
            match queue.delete_def(jobs::JobIdentity::plugin_task(id)) {
                Ok(_) => confirmed.push(binding),
                Err(error) => {
                    tracing::warn!(binding_id = %binding, %error, "Plugin task cleanup remains pending")
                }
            }
        }
        confirmed
    };
    if !confirmed.is_empty()
        && let Err(error) = super::service::run_foreground_app_tx(state, false, |app| {
            for &binding in &confirmed {
                app.acknowledge_plugin_task_cleanup(binding)?;
            }
            Ok(())
        })
    {
        tracing::warn!(%error, "Plugin task cleanup acknowledgement remains pending");
    }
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
        if reconcile_task_run_in_scan(state, &item)? {
            continue;
        }
        if item.operation.state == PluginOperationState::Running
            && is_guarded_effect_command(&item.operation.kind)
        {
            if let Err(error) = recover_running_guarded_command(state, &item) {
                if matches!(error, PluginServiceError::Store(StoreError::WriteBusy)) {
                    return Err(error);
                }
                tracing::warn!(
                    operation_id = %item.operation.operation_id,
                    %error,
                    "Running guarded command recovery remains pending"
                );
            }
            continue;
        }
        // An outcome write can fail after the receipt commits. Recover only
        // the proven result; never project a replacement execution.
        if item.operation.state == PluginOperationState::Running
            && is_site_maintenance_kind(&item.operation.kind)
        {
            // Errors are logged by the helper; the next scan can retry.
            let _ = reconcile_site_maintenance_command(state, &item);
            continue;
        }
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

fn is_guarded_effect_command(kind: &str) -> bool {
    matches!(
        kind,
        "downloader.delete-task"
            | "downloader.prepare-cleanup"
            | "downloader.delete-files"
            | "boost.run"
    )
}

fn recover_running_guarded_command(
    state: &ApiState,
    pending: &PluginPendingCommand,
) -> Result<(), PluginServiceError> {
    let op_id = pending.operation.operation_id;
    let should_reconcile = {
        let Some(_active) = state.plugins.try_acquire_staged_op(op_id) else {
            return Ok(());
        };
        let Some(fresh) = state.store.plugin_command_status(op_id)? else {
            return Ok(());
        };
        if fresh.operation.state != PluginOperationState::Running
            || fresh.operation.generation.is_none()
            || fresh.operation.generation != pending.operation.generation
            || fresh.operation.revision != pending.operation.revision
            || fresh.attempt != pending.attempt
            || !is_guarded_effect_command(&fresh.operation.kind)
        {
            return Ok(());
        }
        match state.store.record_plugin_command_interruption(
            fresh.operation.operation_id,
            fresh.operation.revision,
            fresh.operation.generation,
            fresh.attempt,
        ) {
            Ok(_) => true,
            Err(StoreError::Plugin(
                PluginError::Conflict | PluginError::EffectDispositionRequired,
            )) => false,
            Err(error) => return Err(error.into()),
        }
    };
    if should_reconcile {
        let _ = reconcile_operation(state, PluginOperationId::from_uuid(op_id));
    }
    Ok(())
}

fn is_plugin_draining(state: &ApiState, plugin_id: Option<&str>) -> bool {
    let Some(pid) = plugin_id else { return false };
    match state.store.get_plugin(pid) {
        Ok(plugin) => plugin.is_some_and(|p| p.lifecycle == PluginLifecycle::Draining),
        Err(error) => {
            tracing::error!(plugin_id = pid, %error, "Site command drain check remains pending");
            false
        }
    }
}

fn reconcile_site_maintenance_command(
    state: &ApiState,
    pending: &PluginPendingCommand,
) -> Result<Option<PluginOperation>, String> {
    let id = pending.operation.operation_id;
    let Some(_active) = state.plugins.try_acquire_staged_op(id) else {
        return Ok(None);
    };
    match state
        .store
        .reconcile_site_maintenance_command(pending, crate::job_loop::unix_now())
    {
        Ok(result) => Ok(result),
        Err(StoreError::Plugin(PluginError::Conflict)) => state
            .store
            .plugin_command_status(id)
            .map(|p| p.map(|x| x.operation))
            .map_err(|e| e.to_string()),
        Err(error) => {
            tracing::error!(operation_id = %id, %error, "Site command reconciliation remains pending");
            Err(error.to_string())
        }
    }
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
    if super::task_ops::reconcile_task_run(state, &pending).map_err(|e| e.to_string())? {
        return state
            .store
            .plugin_command_status(op_id.as_uuid())
            .map_err(|e| e.to_string())
            .map(|p| p.map(|x| x.operation));
    }
    if pending.operation.state == PluginOperationState::Running
        && is_site_maintenance_kind(&pending.operation.kind)
    {
        return reconcile_site_maintenance_command(state, &pending);
    }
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
    if is_site_maintenance_kind(&pending.operation.kind) {
        return reconcile_site_maintenance_command(state, &pending);
    }
    let is_guarded_kind = is_guarded_effect_command(&pending.operation.kind);
    let _active_guard = if is_guarded_kind {
        let Some(active) = state.plugins.try_acquire_staged_op(op_id.as_uuid()) else {
            return Ok(None);
        };
        Some(active)
    } else {
        None
    };
    let pending = if is_guarded_kind {
        let fresh = state
            .store
            .plugin_command_status(op_id.as_uuid())
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("plugin operation {op_id} not found"))?;
        if fresh.operation.state.is_terminal() || !needs_reconcile(&fresh.operation) {
            return Ok(Some(fresh.operation));
        }
        fresh
    } else {
        pending
    };
    let resolution = state
        .plugins
        .effects()
        .reconcile(op_id, &pending.operation.kind, pending.attempt)
        .map(|outcome| (outcome, None))
        .or_else(|| {
            (pending.operation.kind == "boost.run")
                .then(|| {
                    super::boost::reconcile::reconcile_boost_run(state, op_id, pending.attempt)
                })
                .flatten()
        })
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
        });
    let Some((outcome, result)) = resolution else {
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
            result,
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
