use std::collections::HashMap;
use std::str::FromStr;

use domain::{JobDefId, JobId, PluginOperationId, PluginTaskBindingId};
use plugin_package::{PluginManifest, validate_config_schema};
use store::LibraryReadError;
use store::plugins::{
    AcceptPluginOperation, PluginCommandCause, PluginError, PluginGrant, PluginGrantScope,
    PluginLifecycle, PluginOperationState, PluginPendingCommand, PluginSubject,
    PluginTaskDefinition,
};
use uuid::Uuid;

use crate::management::ApiState;
use crate::plugins::config_ops::app_write_service;
use crate::plugins::idempotency::{OpBegin, load_app_operation_admin_view};
use crate::plugins::lifecycle_ops::load_operation_admin_view;
use crate::plugins::reauth::now_unix;
use crate::plugins::service::ActiveStagedOpGuard;
use crate::plugins::tasks::enqueue_manual_task;
use crate::plugins::types::{
    OperationAdminView, PluginServiceError, RunTaskInput, TaskAdminView, TaskScheduleView,
    format_rfc3339, map_package_err,
};

pub(super) struct ValidatedRun {
    pub(super) plugin_id: String,
    pub(super) task_id: String,
    pub(super) package_hash: String,
    pub(super) generation: i64,
    pub(super) binding_snapshot: Option<(Uuid, i64)>,
    pub(super) input: serde_json::Value,
}

pub(super) struct ActiveRun {
    pub(super) binding: store::plugins::PluginTaskBinding,
    pub(super) operation_id: Uuid,
    pub(super) _guard: ActiveStagedOpGuard,
}

/// Extract business object scopes (`Site` / `Downloader`) referenced by a task
/// config or run input. Unparseable non-empty identifiers stay as exact object
/// scopes so only a `Global` grant can authorize them.
pub(super) fn extract_task_targets(value: &serde_json::Value) -> Vec<PluginGrantScope> {
    let mut targets = Vec::new();
    let Some(obj) = value.as_object() else {
        return targets;
    };
    if let Some(raw) = obj
        .get("site_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match crate::plugins::ports::parse_site_scope_id(raw) {
            Some(sid) => targets.push(PluginGrantScope::Site(sid)),
            None => targets.push(PluginGrantScope::Object {
                kind: "site".into(),
                id: raw.to_string(),
            }),
        }
    }
    if let Some(arr) = obj.get("sites").and_then(|v| v.as_array()) {
        for item in arr {
            let Some(raw) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            match crate::plugins::ports::parse_site_scope_id(raw) {
                Some(sid) => targets.push(PluginGrantScope::Site(sid)),
                None => targets.push(PluginGrantScope::Object {
                    kind: "site".into(),
                    id: raw.to_string(),
                }),
            }
        }
    }
    if let Some(raw) = obj
        .get("downloader_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match crate::plugins::ports::parse_downloader_scope_id(raw) {
            Some(did) => targets.push(PluginGrantScope::Object {
                kind: "downloader".into(),
                id: did.to_string(),
            }),
            None => targets.push(PluginGrantScope::Object {
                kind: "downloader".into(),
                id: raw.to_string(),
            }),
        }
    }
    targets
}

pub(super) fn receipt_visible_to_grants(
    grants: &[PluginGrant],
    task_id: &str,
    receipt_targets: &[PluginGrantScope],
) -> bool {
    let task_cap = format!("task:run:{task_id}");
    crate::plugins::ui_ops::grants_cover_targets(grants, &task_cap, receipt_targets)
        || crate::plugins::ui_ops::grants_cover_targets(grants, "read:history", receipt_targets)
}

pub(super) fn begin_and_claim_run_task(
    state: &ApiState,
    run: &ValidatedRun,
    input: RunTaskInput,
    ui_source: Option<&crate::plugins::ui_ops::UiTaskSource>,
) -> Result<OpBegin<ActiveRun>, PluginServiceError> {
    let pid = &run.plugin_id;
    let tid = &run.task_id;
    app_write_service(&state.store, |app| {
        let p = app
            .get_plugin(pid)?
            .ok_or_else(|| PluginServiceError::not_found("plugin.missing", "plugin not found"))?;
        let accepted = app.accept_plugin_operation(&AcceptPluginOperation {
            plugin_id: Some(pid.clone()),
            subject: PluginSubject::User(input.actor_user_id),
            idempotency_key: input.idempotency_key,
            request: input.request,
            kind: "task-run".into(),
            expected_revision: Some(p.revision),
            expected_generation: None,
            cause: PluginCommandCause::root(format!("task-run:{pid}:{tid}")),
        })?;
        let op_id = accepted.operation.operation_id;
        if accepted.replayed {
            return Ok(OpBegin::Replayed(Box::new(load_app_operation_admin_view(
                app, op_id,
            )?)));
        }
        if p.package_hash != run.package_hash || p.generation != run.generation {
            return Err(PluginServiceError::conflict(
                "plugin.revision_conflict",
                "plugin package or generation changed",
            ));
        }
        if p.lifecycle != PluginLifecycle::Enabled || !p.desired_enabled {
            return Err(PluginServiceError::conflict(
                "plugin.not_enabled",
                "plugin must be enabled to run tasks",
            ));
        }
        if let Some(src) = ui_source {
            let targets = extract_task_targets(&run.input);
            crate::plugins::ui_ops::require_ui_task_grant_in_app(app, &p, src, &targets)?;
        }
        let binding = app.get_plugin_task_binding(pid, tid)?;
        if binding.as_ref().map_or(0, |b| b.definition_revision) != input.expected_revision
            || binding
                .as_ref()
                .map(|b| (b.binding_id, b.definition_revision))
                != run.binding_snapshot
        {
            return Err(PluginServiceError::conflict(
                "plugin.revision_conflict",
                "task definition revision mismatch",
            ));
        }
        let binding = match binding {
            Some(binding) if !binding.definition.enabled || binding.generation != p.generation => {
                return Err(PluginServiceError::conflict(
                    "plugin.conflict",
                    "task must be enabled before running",
                ));
            }
            Some(binding) => binding,
            // A first run needs an identity, not a timer. Keep the override
            // out of public_config and leave periodic scheduling opt-in.
            None => app.save_plugin_task_binding(
                &p,
                tid,
                0,
                &PluginTaskDefinition {
                    enabled: true,
                    interval_secs: None,
                    public_config: serde_json::json!({}),
                },
            )?,
        };
        app.claim_plugin_command(op_id, accepted.operation.revision, None, 0, now_unix())?;
        // Let a live local dispatcher finish. The Jobs slot, not this guard,
        // orders closure vs. dispatch across processes.
        let guard = state.plugins.try_acquire_staged_op(op_id).ok_or_else(|| {
            PluginServiceError::conflict("plugin.conflict", "task dispatch already active")
        })?;
        Ok(OpBegin::Proceed(ActiveRun {
            binding,
            operation_id: op_id,
            _guard: guard,
        }))
    })
}

pub(super) fn task_admin_view(
    b: store::plugins::PluginTaskBinding,
    children_by_def: &HashMap<JobDefId, jobs::JobChildren>,
    last_jobs: &HashMap<PluginTaskBindingId, JobId>,
) -> TaskAdminView {
    let def_id = b
        .job_def_id
        .as_deref()
        .and_then(|s| JobDefId::from_str(s).ok());
    let children = def_id.and_then(|id| children_by_def.get(&id));
    let next_run_after = if !b.definition.enabled || b.definition.interval_secs.is_none() {
        None
    } else {
        children.and_then(|ch| {
            ch.live
                .as_ref()
                .map(|j| format_rfc3339(j.run_after))
                .or_else(|| {
                    ch.last
                        .as_ref()
                        .and_then(|j| j.finished_at)
                        .and_then(|fin| {
                            b.definition
                                .interval_secs
                                .map(|s| format_rfc3339(fin.saturating_add(s)))
                        })
                })
        })
    };
    let last_job = last_jobs
        .get(&PluginTaskBindingId::from_uuid(b.binding_id))
        .map(ToString::to_string);
    TaskAdminView {
        projection_pending: b.projection_pending(),
        id: b.task_id,
        binding_id: b.binding_id,
        plugin_id: b.plugin_id,
        definition_revision: b.definition_revision,
        enabled: b.definition.enabled,
        schedule: TaskScheduleView {
            interval_secs: b.definition.interval_secs,
        },
        config: b.definition.public_config,
        last_job,
        next_run_after,
        ownership_summary: "plugin".into(),
    }
}

pub(super) fn dispatch_task_run_blocking(
    state: &ApiState,
    reservation: crate::JobsReservation<'_>,
    active: &ActiveRun,
    run: ValidatedRun,
) -> Result<OperationAdminView, PluginServiceError> {
    let id = active.operation_id;
    let binding = &active.binding;
    let result = enqueue_manual_task(&reservation, id, binding, run.input);
    drop(reservation);
    let dispatch = match result {
        Ok((job_id, projected)) => {
            if let Some(def_id) = projected {
                crate::plugins::tasks::acknowledge_projection(&state.store, binding, Some(def_id))?;
            }
            Some((PluginTaskBindingId::from_uuid(binding.binding_id), job_id))
        }
        Err(PluginServiceError::Jobs(jobs::JobError::PluginTaskDispatchClosed)) => None,
        Err(PluginServiceError::Jobs(jobs::JobError::Conflict(_))) => {
            let dispatch = prove_task_dispatch(state, id)?;
            if let Some(pending) = state.store.plugin_command_status(id)? {
                settle_task_run(state, &pending, dispatch)?;
            }
            return Err(PluginServiceError::conflict(
                "plugin.revision_conflict",
                "task changed during dispatch",
            ));
        }
        // An ambiguous failure is not proof of no dispatch. Leave the op for
        // replay or reconciliation, which orders it against the Jobs writer.
        Err(err) => return Err(err),
    };
    if let Some(pending) = state.store.plugin_command_status(id)?
        && !pending.operation.state.is_terminal()
    {
        settle_task_run(state, &pending, dispatch)?;
    }
    load_operation_admin_view(&state.store, id)
}

fn prove_task_dispatch(
    state: &ApiState,
    id: Uuid,
) -> Result<Option<(PluginTaskBindingId, JobId)>, PluginServiceError> {
    let id = PluginOperationId::from_uuid(id);
    // An existing receipt is immutable. An empty reader snapshot is not proof
    // of absence: a stale lease holder can still commit to Jobs.
    if let Some(dispatch) =
        crate::jobs_readers::read(&state.jobs_readers, |q| q.plugin_manual_dispatch(id))
            .map_err(map_jobs_read_error)?
    {
        return Ok(Some(dispatch));
    }
    state
        .jobs
        .acquire()?
        .close_plugin_manual_dispatch(id)
        .map_err(|err| match err {
            jobs::JobError::Sqlite(rusqlite::Error::SqliteFailure(code, _))
                if matches!(
                    code.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) =>
            {
                store::StoreError::WriteBusy.into()
            }
            other => other.into(),
        })
}

pub(super) fn replay_task_run(
    state: &ApiState,
    view: OperationAdminView,
) -> Result<OperationAdminView, PluginServiceError> {
    if view.state.is_terminal() {
        return Ok(view);
    }
    if let Some(pending) = state.store.plugin_command_status(view.operation_id)? {
        reconcile_task_run(state, &pending)?;
    }
    load_operation_admin_view(&state.store, view.operation_id)
}

/// Task dispatch has no external effect to probe: its receipt is committed
/// atomically with the one-shot Job. Never re-enqueue on a missing ack.
pub(in crate::plugins) fn reconcile_task_run(
    state: &ApiState,
    pending: &PluginPendingCommand,
) -> Result<bool, PluginServiceError> {
    let op = &pending.operation;
    if op.kind != "task-run"
        || op.generation.is_some()
        || !matches!(
            op.state,
            PluginOperationState::Running | PluginOperationState::Unknown
        )
    {
        return Ok(false);
    }
    let Some(_guard) = state.plugins.try_acquire_staged_op(op.operation_id) else {
        return Ok(true);
    };
    let dispatch = prove_task_dispatch(state, op.operation_id)?;
    settle_task_run(state, pending, dispatch)?;
    Ok(true)
}

fn settle_task_run(
    state: &ApiState,
    pending: &PluginPendingCommand,
    dispatch: Option<(PluginTaskBindingId, JobId)>,
) -> Result<(), PluginServiceError> {
    match state
        .store
        .app_write(|app| app.settle_plugin_task_dispatch(pending, dispatch))
    {
        Ok(_) | Err(store::StoreError::Plugin(PluginError::Conflict)) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

pub(super) fn map_jobs_read_error(err: LibraryReadError) -> PluginServiceError {
    match err {
        LibraryReadError::Busy
        | LibraryReadError::Deadline
        | LibraryReadError::Cancelled
        | LibraryReadError::Closed => PluginServiceError::Busy {
            code: "runtime.busy",
            message: "jobs reader busy".into(),
        },
        LibraryReadError::Store(e) => PluginServiceError::Store(e),
        other => PluginServiceError::Io(other.to_string()),
    }
}

pub(in crate::plugins) fn validate_task_declared_and_input_sync(
    data_dir: &std::path::Path,
    version: &store::plugins::PluginVersionMetadata,
    task_id: &str,
    input: &serde_json::Value,
    allow_null: bool,
) -> Result<(), PluginServiceError> {
    if version.manifest_json == "{}" {
        return Ok(());
    }
    let manifest: PluginManifest = serde_json::from_str(&version.manifest_json)
        .map_err(|e| PluginServiceError::Io(e.to_string()))?;
    let task_decl = manifest
        .components
        .iter()
        .flat_map(|c| c.tasks.iter())
        .find(|t| t.id == task_id)
        .ok_or_else(|| {
            PluginServiceError::not_found(
                "plugin.task_missing",
                format!("task `{task_id}` not declared"),
            )
        })?;
    if allow_null && input.is_null() {
        return Ok(());
    }
    if version.package_source == "builtin" {
        let json_val: serde_json::Value =
            serde_json::from_str(&task_decl.input_schema).map_err(|e| {
                PluginServiceError::invalid(
                    "plugin.invalid_package",
                    format!("task `{task_id}` inline input schema invalid JSON: {e}"),
                )
            })?;
        let schema = validate_config_schema(&json_val).map_err(map_package_err)?;
        schema
            .validate_values(input, false)
            .map_err(|fields| PluginServiceError::config_invalid("invalid task input", fields))?;
        return Ok(());
    }
    let base = std::path::Path::new(&version.artifact_path);
    let root = if base.is_absolute() {
        base.to_path_buf()
    } else {
        data_dir.join(base)
    };
    if version.artifact_path.trim().is_empty() || !root.is_dir() {
        return Err(PluginServiceError::invalid(
            "plugin.invalid_package",
            "installed task package directory unavailable",
        ));
    }
    let schema_path = crate::plugins::staging::safe_rel_path(&root, &task_decl.input_schema)?;
    let raw = std::fs::read(&schema_path).map_err(|e| {
        tracing::warn!(
            task_id,
            schema_path = %schema_path.display(),
            error = %e,
            "task input schema file unreadable"
        );
        PluginServiceError::invalid(
            "plugin.invalid_package",
            format!(
                "task `{task_id}` input schema `{}` unavailable",
                task_decl.input_schema
            ),
        )
    })?;
    let json_val: serde_json::Value = serde_json::from_slice(&raw).map_err(|e| {
        PluginServiceError::invalid(
            "plugin.invalid_package",
            format!(
                "task `{task_id}` input schema `{}` invalid JSON: {e}",
                task_decl.input_schema
            ),
        )
    })?;
    let schema = validate_config_schema(&json_val).map_err(map_package_err)?;
    schema
        .validate_values(input, false)
        .map_err(|fields| PluginServiceError::config_invalid("invalid task input", fields))?;
    Ok(())
}
