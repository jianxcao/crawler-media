use std::collections::HashMap;
use std::str::FromStr;

use domain::{JobDefId, JobId, PluginOperationId, PluginTaskBindingId};
use plugin_package::{PluginManifest, validate_config_schema};
use store::LibraryReadError;
use store::plugins::{
    AcceptPluginOperation, PluginCommandCause, PluginError, PluginLifecycle, PluginOperationState,
    PluginPendingCommand, PluginRecord, PluginSubject, PluginTaskDefinition,
};
use uuid::Uuid;

use super::config_ops::{app_write_service, run_app_write_tx};
use super::idempotency::{OpBegin, load_app_operation_admin_view};
use super::lifecycle_ops::{check_management_replay, load_operation_admin_view};
use super::op_settlement::complete_non_staged_app_op;
use super::reauth::now_unix;
use super::service::{
    ActiveStagedOpGuard, PluginService, run_app_read, run_app_write, run_blocking,
};
use super::tasks::{enqueue_manual_task, sync_task_binding_with_handles};
use super::types::{
    OperationAdminView, PagedView, PluginServiceError, PluginTaskRestorePrecondition, RunTaskInput,
    TaskAdminView, TaskReceiptView, TaskScheduleView, UpdateTaskInput, format_rfc3339,
    map_package_err,
};
use crate::management::ApiState;

pub(super) const PLUGIN_TASK_MIN_INTERVAL_SECS: i64 = 60;
pub(super) const PLUGIN_TASK_MAX_INTERVAL_SECS: i64 = 86_400;

fn is_pure_disable(current: &store::plugins::PluginTaskBinding, input: &UpdateTaskInput) -> bool {
    current.definition.enabled
        && !input.enabled
        && current.definition.interval_secs == input.interval_secs
        && current.definition.public_config == input.config
        && current.definition_revision == input.expected_revision
}

fn require_restore_precondition(
    app: &store::App<'_>,
    plugin: &PluginRecord,
    task_id: &str,
    precondition: Option<PluginTaskRestorePrecondition>,
) -> Result<(), PluginServiceError> {
    let Some(expected) = precondition else {
        return Ok(());
    };
    if plugin.generation != expected.generation
        || !app
            .get_plugin_task_binding(&plugin.plugin_id, task_id)?
            .is_some_and(|binding| binding.binding_id == expected.binding_id)
    {
        return Err(PluginServiceError::conflict(
            "plugin.revision_conflict",
            "plugin activation or task binding changed during restore",
        ));
    }
    Ok(())
}

impl PluginService {
    pub async fn list_tasks(
        &self,
        state: &ApiState,
        plugin_id: &str,
        cursor: Option<String>,
        limit: Option<usize>,
    ) -> Result<PagedView<TaskAdminView>, PluginServiceError> {
        let pid = plugin_id.to_string();
        let page = run_app_read(state, move |store| {
            let _ = store.get_plugin(&pid)?.ok_or_else(|| {
                PluginServiceError::not_found("plugin.missing", "plugin not found")
            })?;
            Ok(store.list_plugin_task_bindings(&pid, cursor.as_deref(), limit)?)
        })
        .await?;

        let def_ids: Vec<JobDefId> = page
            .items
            .iter()
            .filter_map(|b| {
                b.job_def_id
                    .as_deref()
                    .and_then(|s| JobDefId::from_str(s).ok())
            })
            .collect();
        let binding_ids: Vec<_> = page
            .items
            .iter()
            .map(|b| PluginTaskBindingId::from_uuid(b.binding_id))
            .collect();
        let (children_by_def, last_jobs) = if binding_ids.is_empty() {
            (HashMap::new(), HashMap::new())
        } else {
            crate::jobs_readers::read_async(state.jobs_readers.clone(), move |queue| {
                let children = queue
                    .children_for_defs(&def_ids)?
                    .into_iter()
                    .map(|ch| (ch.def_id, ch))
                    .collect();
                Ok((children, queue.last_plugin_task_jobs(&binding_ids)?))
            })
            .await
            .map_err(map_jobs_read_error)?
        };

        let items = page
            .items
            .into_iter()
            .map(|b| task_admin_view(b, &children_by_def, &last_jobs))
            .collect();
        Ok(PagedView {
            items,
            next_cursor: page.next_cursor,
        })
    }

    pub async fn update_task(
        &self,
        state: &ApiState,
        plugin_id: &str,
        task_id: &str,
        input: UpdateTaskInput,
    ) -> Result<OperationAdminView, PluginServiceError> {
        self.update_task_with_restore_precondition(state, plugin_id, task_id, input, None)
            .await
    }

    pub(crate) async fn update_task_with_restore_precondition(
        &self,
        state: &ApiState,
        plugin_id: &str,
        task_id: &str,
        input: UpdateTaskInput,
        restore_precondition: Option<PluginTaskRestorePrecondition>,
    ) -> Result<OperationAdminView, PluginServiceError> {
        if let Some(replayed) = check_management_replay(
            state,
            input.actor_user_id,
            Some(plugin_id),
            &input.idempotency_key,
            &input.request,
            "task-update",
        )
        .await?
        {
            return Ok(replayed);
        }
        if let Some(secs) = input.interval_secs
            && !(PLUGIN_TASK_MIN_INTERVAL_SECS..=PLUGIN_TASK_MAX_INTERVAL_SECS).contains(&secs)
        {
            return Err(PluginServiceError::invalid(
                "plugin.invalid_input",
                format!(
                    "task interval_secs must be between {PLUGIN_TASK_MIN_INTERVAL_SECS} and {PLUGIN_TASK_MAX_INTERVAL_SECS}"
                ),
            ));
        }

        let pid_read = plugin_id.to_string();
        let tid_read = task_id.to_string();
        let (ver, initial_binding) = run_app_read(state, move |store| {
            let p = store.get_plugin(&pid_read)?.ok_or_else(|| {
                PluginServiceError::not_found("plugin.missing", "plugin not found")
            })?;
            let ver = store
                .get_plugin_version(&pid_read, &p.package_hash)?
                .ok_or_else(|| {
                    PluginServiceError::not_found("plugin.missing", "plugin version missing")
                })?;
            let binding = store.get_plugin_task_binding(&pid_read, &tid_read)?;
            Ok((ver, binding))
        })
        .await?;

        let pure_disable = initial_binding
            .as_ref()
            .filter(|b| is_pure_disable(b, &input))
            .map(|b| b.binding_id);
        if pure_disable.is_none() {
            let data_dir = state.store.data_dir().to_path_buf();
            let ver_val = ver.clone();
            let tid_val = task_id.to_string();
            let cfg_val = input.config.clone();
            run_blocking(move || {
                validate_task_declared_and_input_sync(
                    &data_dir, &ver_val, &tid_val, &cfg_val, false,
                )
            })
            .await?;
        }

        let pid = plugin_id.to_string();
        let tid = task_id.to_string();
        let expected_hash = ver.package_hash;
        let (binding, op_id) = match run_app_write_tx(state, move |app| {
            let p = app.get_plugin(&pid)?.ok_or_else(|| {
                PluginServiceError::not_found("plugin.missing", "plugin not found")
            })?;
            let accepted = app.accept_plugin_operation(&AcceptPluginOperation {
                plugin_id: Some(pid.clone()),
                subject: PluginSubject::User(input.actor_user_id),
                idempotency_key: input.idempotency_key.clone(),
                request: input.request.clone(),
                kind: "task-update".into(),
                expected_revision: Some(p.revision),
                expected_generation: None,
                cause: PluginCommandCause::root(format!("task-update:{pid}:{tid}")),
            })?;
            let op_id = accepted.operation.operation_id;
            if accepted.replayed {
                return Ok(OpBegin::Replayed(Box::new(load_app_operation_admin_view(
                    app, op_id,
                )?)));
            }
            if p.package_hash != expected_hash {
                return Err(PluginServiceError::conflict(
                    "plugin.revision_conflict",
                    "plugin package changed",
                ));
            }
            require_restore_precondition(app, &p, &tid, restore_precondition)?;
            let def = if let Some(binding_id) = pure_disable {
                let current = app.get_plugin_task_binding(&pid, &tid)?;
                let Some(current) =
                    current.filter(|b| b.binding_id == binding_id && is_pure_disable(b, &input))
                else {
                    return Err(PluginServiceError::conflict(
                        "plugin.revision_conflict",
                        "task changed before disable",
                    ));
                };
                let mut next = current.definition;
                next.enabled = false;
                next
            } else {
                PluginTaskDefinition {
                    enabled: input.enabled,
                    interval_secs: input.interval_secs,
                    public_config: input.config,
                }
            };
            let claim =
                app.claim_plugin_command(op_id, accepted.operation.revision, None, 0, now_unix())?;
            let binding = app.save_plugin_task_binding(&p, &tid, input.expected_revision, &def)?;
            complete_non_staged_app_op(app, &claim, true, "task-updated")?;
            Ok(OpBegin::Proceed((binding, op_id)))
        })
        .await?
        {
            OpBegin::Replayed(view) => return Ok(*view),
            OpBegin::Proceed(pair) => pair,
        };

        let s = state.clone();
        run_blocking(move || {
            let _ = sync_task_binding_with_handles(&s.store, &s.jobs, &binding);
            load_operation_admin_view(&s.store, op_id)
        })
        .await
    }

    pub async fn run_task(
        &self,
        state: &ApiState,
        plugin_id: &str,
        task_id: &str,
        input: RunTaskInput,
    ) -> Result<OperationAdminView, PluginServiceError> {
        if let Some(replayed) = check_management_replay(
            state,
            input.actor_user_id,
            Some(plugin_id),
            &input.idempotency_key,
            &input.request,
            "task-run",
        )
        .await?
        {
            if replayed.state.is_terminal() {
                return Ok(replayed);
            }
            let worker = state.clone();
            return run_app_write(state, move |_| replay_task_run(&worker, replayed)).await;
        }

        let pid_read = plugin_id.to_string();
        let tid_read = task_id.to_string();
        let (ver, existing_binding, generation) = run_app_read(state, move |store| {
            let p = store.get_plugin(&pid_read)?.ok_or_else(|| {
                PluginServiceError::not_found("plugin.missing", "plugin not found")
            })?;
            if p.lifecycle != PluginLifecycle::Enabled || !p.desired_enabled {
                return Err(PluginServiceError::conflict(
                    "plugin.not_enabled",
                    "plugin must be enabled to run tasks",
                ));
            }
            let ver = store
                .get_plugin_version(&pid_read, &p.package_hash)?
                .ok_or_else(|| {
                    PluginServiceError::not_found("plugin.missing", "plugin version missing")
                })?;
            let binding = store.get_plugin_task_binding(&pid_read, &tid_read)?;
            Ok((ver, binding, p.generation))
        })
        .await?;

        let has_override =
            !input.input.is_null() && !input.input.as_object().is_some_and(|m| m.is_empty());
        let effective_input = if has_override {
            input.input.clone()
        } else {
            existing_binding.as_ref().map_or_else(
                || serde_json::json!({}),
                |b| b.definition.public_config.clone(),
            )
        };
        let data_dir = state.store.data_dir().to_path_buf();
        let tid = task_id.to_string();
        let run = run_blocking(move || {
            validate_task_declared_and_input_sync(&data_dir, &ver, &tid, &effective_input, false)?;
            Ok(ValidatedRun {
                plugin_id: ver.plugin_id,
                task_id: tid,
                package_hash: ver.package_hash,
                generation,
                binding_snapshot: existing_binding.map(|b| (b.binding_id, b.definition_revision)),
                input: effective_input,
            })
        })
        .await?;

        let worker = state.clone();
        run_app_write(state, move |_| {
            // Reserve admission before accepting the operation. The app and Jobs
            // writers are acquired separately and only for their own commits.
            let reservation = worker.jobs.reserve()?;
            match begin_and_claim_run_task(&worker, &run, input)? {
                OpBegin::Replayed(view) => {
                    drop(reservation);
                    replay_task_run(&worker, *view)
                }
                OpBegin::Proceed(active) => {
                    dispatch_task_run_blocking(&worker, reservation, &active, run)
                }
            }
        })
        .await
    }

    pub async fn list_task_receipts(
        &self,
        state: &ApiState,
        plugin_id: &str,
        task_id: &str,
        cursor: Option<Uuid>,
        limit: Option<usize>,
    ) -> Result<PagedView<TaskReceiptView>, PluginServiceError> {
        let pid = plugin_id.to_string();
        let tid = task_id.to_string();
        run_app_read(state, move |store| {
            let _ = store.get_plugin(&pid)?.ok_or_else(|| {
                PluginServiceError::not_found("plugin.missing", "plugin not found")
            })?;
            let page = store.list_plugin_task_receipts(&pid, &tid, cursor, limit)?;
            Ok(PagedView {
                items: page
                    .items
                    .into_iter()
                    .map(|r| TaskReceiptView {
                        command_id: r.operation_id,
                        operation_id: r.operation_id,
                        job_id: r.job_id.map(|id| id.to_string()),
                        scope: r.targets,
                        generation: r.generation,
                        state: r.state,
                        phase: r.phase,
                        effect: super::admin_ops::effect_label(r.effect),
                        evidence: None,
                        observed_at: format_rfc3339(r.updated_at),
                    })
                    .collect(),
                next_cursor: page.next_cursor,
            })
        })
        .await
    }
}

struct ValidatedRun {
    plugin_id: String,
    task_id: String,
    package_hash: String,
    generation: i64,
    binding_snapshot: Option<(Uuid, i64)>,
    input: serde_json::Value,
}

struct ActiveRun {
    binding: store::plugins::PluginTaskBinding,
    operation_id: Uuid,
    _guard: ActiveStagedOpGuard,
}

fn begin_and_claim_run_task(
    state: &ApiState,
    run: &ValidatedRun,
    input: RunTaskInput,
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

fn task_admin_view(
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

fn dispatch_task_run_blocking(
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
                super::tasks::acknowledge_projection(&state.store, binding, Some(def_id))?;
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

fn replay_task_run(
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
pub(super) fn reconcile_task_run(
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

fn map_jobs_read_error(err: LibraryReadError) -> PluginServiceError {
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

pub(super) fn validate_task_declared_and_input_sync(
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
    let schema_path = super::staging::safe_rel_path(&root, &task_decl.input_schema)?;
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
