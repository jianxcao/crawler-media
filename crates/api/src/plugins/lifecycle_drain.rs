use std::time::{Duration, Instant};

use store::plugins::{PluginCommandClaim, PluginLifecycleObservation, PluginRecord};
use uuid::Uuid;

use super::lifecycle_ops::{has_active_plugin_job, sync_all_plugin_tasks};
use super::op_settlement::{complete_non_staged_app_op, settle_drain_failure};
use super::reauth::now_unix;
use super::service::{PluginService, run_foreground_app_tx};
use super::types::PluginServiceError;
use crate::management::ApiState;

const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn drain_plugin_sync_mode(
    service: &PluginService,
    state: &ApiState,
    plugin_id: &str,
    op_id: Uuid,
    draining_plugin: &PluginRecord,
    failure_reason: Option<&str>,
    foreground: bool,
) -> Result<PluginRecord, PluginServiceError> {
    let observation = wait_for_plugin_drain(service, state, plugin_id, op_id, draining_plugin)?;
    let finalized = run_foreground_app_tx(state, foreground, |app| {
        Ok(app.finalize_plugin_lifecycle_checked(&observation, failure_reason)?)
    })?;
    sync_all_plugin_tasks(state, plugin_id)?;
    Ok(finalized)
}

pub(super) fn drain_claimed_management_op_sync(
    state: &ApiState,
    draining_plugin: &PluginRecord,
    claim: &PluginCommandClaim,
    failure_reason: Option<&str>,
    success_phase: &str,
) -> Result<PluginRecord, PluginServiceError> {
    let plugin_id = draining_plugin.plugin_id.as_str();
    let observation = match wait_for_plugin_drain(
        &state.plugins,
        state,
        plugin_id,
        claim.operation_id(),
        draining_plugin,
    ) {
        Ok(observation) => observation,
        Err(error) => {
            settle_drain_failure(state, claim, &error);
            return Err(error);
        }
    };
    // If either the lifecycle CAS or the exact claim's acknowledgement fails,
    // App rolls back both. Recovery can still see the drain's active owner.
    let finalized = run_foreground_app_tx(state, true, |app| {
        let plugin = app.finalize_plugin_lifecycle_checked(&observation, failure_reason)?;
        complete_non_staged_app_op(app, claim, true, success_phase)?;
        Ok(plugin)
    })?;
    if let Err(error) = sync_all_plugin_tasks(state, plugin_id) {
        tracing::warn!(%plugin_id, %error, "Disabled plugin task projection remains pending");
    }
    Ok(finalized)
}

fn wait_for_plugin_drain(
    service: &PluginService,
    state: &ApiState,
    plugin_id: &str,
    op_id: Uuid,
    draining_plugin: &PluginRecord,
) -> Result<PluginLifecycleObservation, PluginServiceError> {
    service
        .in_flight()
        .close_dispatch(plugin_id, draining_plugin.generation.saturating_add(1));
    let _ = super::registry_sync::sync_registry_snapshot(state, true);
    sync_all_plugin_tasks(state, plugin_id)?;

    let deadline = Instant::now() + DRAIN_TIMEOUT;
    let in_flight_ok = service.in_flight().wait_drained(
        plugin_id,
        deadline.saturating_duration_since(Instant::now()),
    );
    let runtime_ok = service.maybe_runtime().is_none_or(|rt| {
        rt.wait_plugin_drained(
            plugin_id,
            deadline.saturating_duration_since(Instant::now()),
        )
    });

    while Instant::now() < deadline && has_active_plugin_job(state, plugin_id) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let jobs_ok = !has_active_plugin_job(state, plugin_id);

    let _ = super::reconcile::reconcile_drain_effects(state, now_unix());
    let unresolved = state
        .store
        .unresolved_plugin_commands(None, Some(200))?
        .into_iter()
        .any(|p| {
            p.operation.plugin_id.as_deref() == Some(plugin_id) && p.operation.operation_id != op_id
        });

    if !(in_flight_ok && runtime_ok && jobs_ok) || unresolved {
        return Err(PluginServiceError::conflict(
            "plugin.not_drained",
            "plugin still has active workers or unresolved effects",
        ));
    }
    Ok(PluginLifecycleObservation {
        plugin_id: plugin_id.to_string(),
        operation_id: op_id,
        revision: draining_plugin.revision,
        generation: draining_plugin.generation,
        workers_exited: true,
        unknown_effects_reconciled: true,
        validation_succeeded: true,
    })
}
