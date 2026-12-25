#[path = "task_ops_run.rs"]
mod run;

use std::collections::HashMap;
use std::str::FromStr;

use domain::{JobDefId, PluginTaskBindingId};
use store::plugins::{
    AcceptPluginOperation, PluginCommandCause, PluginLifecycle, PluginRecord, PluginSubject,
    PluginTaskDefinition,
};
use uuid::Uuid;

use self::run::{
    ValidatedRun, begin_and_claim_run_task, dispatch_task_run_blocking, extract_task_targets,
    map_jobs_read_error, receipt_visible_to_grants, replay_task_run, task_admin_view,
};
pub(super) use self::run::{reconcile_task_run, validate_task_declared_and_input_sync};
use super::config_ops::run_app_write_tx;
use super::idempotency::{OpBegin, load_app_operation_admin_view};
use super::lifecycle_ops::{check_management_replay, load_operation_admin_view};
use super::op_settlement::complete_non_staged_app_op;
use super::reauth::now_unix;
use super::service::{PluginService, run_app_read, run_app_write, run_blocking};
use super::tasks::sync_task_binding_with_handles;
use super::types::{
    OperationAdminView, PagedView, PluginServiceError, PluginTaskRestorePrecondition, RunTaskInput,
    TaskAdminView, TaskReceiptView, UpdateTaskInput, format_rfc3339,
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

fn validate_task_update_interval(interval_secs: Option<i64>) -> Result<(), PluginServiceError> {
    if let Some(secs) = interval_secs
        && !(PLUGIN_TASK_MIN_INTERVAL_SECS..=PLUGIN_TASK_MAX_INTERVAL_SECS).contains(&secs)
    {
        return Err(PluginServiceError::invalid(
            "plugin.invalid_input",
            format!(
                "task interval_secs must be between {PLUGIN_TASK_MIN_INTERVAL_SECS} and {PLUGIN_TASK_MAX_INTERVAL_SECS}"
            ),
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_task_update_in_app(
    app: &store::App<'_>,
    pid: &str,
    tid: &str,
    expected_hash: &str,
    pure_disable: Option<Uuid>,
    input: UpdateTaskInput,
    restore_precondition: Option<PluginTaskRestorePrecondition>,
    ui_source: Option<&super::ui_ops::UiTaskSource>,
) -> Result<OpBegin<(store::plugins::PluginTaskBinding, Uuid)>, PluginServiceError> {
    let p = app
        .get_plugin(pid)?
        .ok_or_else(|| PluginServiceError::not_found("plugin.missing", "plugin not found"))?;
    let accepted = app.accept_plugin_operation(&AcceptPluginOperation {
        plugin_id: Some(pid.to_string()),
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
    require_restore_precondition(app, &p, tid, restore_precondition)?;
    let current_binding = app.get_plugin_task_binding(pid, tid)?;
    let def = if let Some(binding_id) = pure_disable {
        let Some(current) =
            current_binding.filter(|b| b.binding_id == binding_id && is_pure_disable(b, &input))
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
    if let Some(src) = ui_source {
        let targets = extract_task_targets(&def.public_config);
        super::ui_ops::require_ui_task_grant_in_app(app, &p, src, &targets)?;
    }
    let claim =
        app.claim_plugin_command(op_id, accepted.operation.revision, None, 0, now_unix())?;
    let binding = app.save_plugin_task_binding(&p, tid, input.expected_revision, &def)?;
    complete_non_staged_app_op(app, &claim, true, "task-updated")?;
    Ok(OpBegin::Proceed((binding, op_id)))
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
        self.update_task_with_restore_precondition(state, plugin_id, task_id, input, None, None)
            .await
    }

    pub(crate) async fn update_task_with_restore_precondition(
        &self,
        state: &ApiState,
        plugin_id: &str,
        task_id: &str,
        input: UpdateTaskInput,
        restore_precondition: Option<PluginTaskRestorePrecondition>,
        ui_source: Option<super::ui_ops::UiTaskSource>,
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
        validate_task_update_interval(input.interval_secs)?;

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
            apply_task_update_in_app(
                app,
                &pid,
                &tid,
                &expected_hash,
                pure_disable,
                input,
                restore_precondition,
                ui_source.as_ref(),
            )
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
        self.run_task_with_source(state, plugin_id, task_id, input, None)
            .await
    }

    pub(crate) async fn run_task_with_source(
        &self,
        state: &ApiState,
        plugin_id: &str,
        task_id: &str,
        input: RunTaskInput,
        ui_source: Option<super::ui_ops::UiTaskSource>,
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
            match begin_and_claim_run_task(&worker, &run, input, ui_source.as_ref())? {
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
        self.list_task_receipts_with_source(state, plugin_id, task_id, cursor, limit, None)
            .await
    }

    pub(crate) async fn list_task_receipts_with_source(
        &self,
        state: &ApiState,
        plugin_id: &str,
        task_id: &str,
        cursor: Option<Uuid>,
        limit: Option<usize>,
        ui_source: Option<super::ui_ops::UiTaskSource>,
    ) -> Result<PagedView<TaskReceiptView>, PluginServiceError> {
        let pid = plugin_id.to_string();
        let tid = task_id.to_string();
        let page_limit = limit.unwrap_or(50).clamp(1, 200);
        run_app_read(state, move |store| {
            let p = store.get_plugin(&pid)?.ok_or_else(|| {
                PluginServiceError::not_found("plugin.missing", "plugin not found")
            })?;
            let filter_grants = match ui_source {
                Some(ref src) => Some(super::ui_ops::require_ui_task_receipts_grants(
                    store, &p, src,
                )?),
                None => None,
            };
            let (raw_items, next_cursor) = if let Some(ref grants) = filter_grants {
                let mut collected = Vec::with_capacity(page_limit + 1);
                let mut cur = cursor;
                loop {
                    let batch =
                        store.list_plugin_task_receipts(&pid, &tid, cur, Some(page_limit))?;
                    let batch_cursor = batch.next_cursor.as_deref().and_then(|s| s.parse().ok());
                    for item in batch.items {
                        if receipt_visible_to_grants(grants, &tid, &item.targets) {
                            collected.push(item);
                            if collected.len() > page_limit {
                                break;
                            }
                        }
                    }
                    if collected.len() > page_limit || batch_cursor.is_none() || batch_cursor == cur
                    {
                        break;
                    }
                    cur = batch_cursor;
                }
                let has_more = collected.len() > page_limit;
                if has_more {
                    collected.truncate(page_limit);
                }
                let next = has_more
                    .then(|| collected.last().map(|r| r.operation_id.to_string()))
                    .flatten();
                (collected, next)
            } else {
                let page = store.list_plugin_task_receipts(&pid, &tid, cursor, limit)?;
                (page.items, page.next_cursor)
            };
            Ok(PagedView {
                items: raw_items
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
                next_cursor,
            })
        })
        .await
    }
}
