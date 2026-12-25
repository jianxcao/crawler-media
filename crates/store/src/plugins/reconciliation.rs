use super::operation_rows;
use super::*;
use crate::{App, Store, StoreError};
use rusqlite::params;

pub(super) fn update(
    app: &App<'_>,
    id: uuid::Uuid,
    state: PluginOperationState,
    phase: &str,
    effect: &str,
) -> Result<PluginOperation, StoreError> {
    if operation_rows::command(app, id)?.revision == i64::MAX {
        return Err(PluginError::Conflict.into());
    }
    app.app.execute("UPDATE plugin_operations SET state=?2,phase=?3,revision=revision+1,next_run_at=NULL,updated_at=?4 WHERE operation_id=?1",params![id.to_string(),operation_rows::state_name(state),phase,crate::unix_now()])?;
    app.app.execute("UPDATE plugin_commands SET revision=revision+1,claim_nonce=NULL,effect=?2 WHERE operation_id=?1",params![id.to_string(),effect])?;
    operation_rows::get(app, id)?.ok_or_else(|| PluginError::NotFound.into())
}

impl App<'_> {
    pub fn cancel_plugin_operation(
        &self,
        subject: &PluginSubject,
        id: uuid::Uuid,
        revision: i64,
    ) -> Result<PluginOperation, StoreError> {
        let tx = crate::write_tx(self.app)?;
        let op = self
            .get_plugin_operation(subject, id)?
            .ok_or(PluginError::NotFound)?;
        if op.revision != revision || revision == i64::MAX {
            return Err(PluginError::Conflict.into());
        }
        if op.state == PluginOperationState::Unknown {
            return Err(PluginError::UnknownEffect.into());
        }
        if op.state.is_terminal() {
            return Err(PluginError::Conflict.into());
        }
        let command = operation_rows::command(self, id)?;
        if command.effect == PluginEffectObservation::Confirmed {
            return Err(PluginError::EffectDispositionRequired.into());
        }
        if command.effect == PluginEffectObservation::Unknown {
            return Err(PluginError::UnknownEffect.into());
        }
        if super::staged_operations::is_active_lifecycle_op(self, &op)? {
            return Err(PluginError::Conflict.into());
        }
        let running = op.state == PluginOperationState::Running;
        let safe_cancel = super::commands::is_uncommitted_local_schedule(&op, &command)
            || super::commands::is_interrupted_readonly_search(self, &op, &command)?;
        let uncertain = running && !safe_cancel;
        let state = if uncertain {
            PluginOperationState::Unknown
        } else {
            PluginOperationState::Cancelled
        };
        let result = update(
            self,
            id,
            state,
            "cancel-requested",
            if uncertain { "unknown" } else { "none" },
        )?;
        if op.kind == "downloader.delete-files" && state == PluginOperationState::Cancelled {
            super::operations::release_cleanup_plan_reservation_in_tx(&tx, id)?;
        }
        if !running && super::staged_operations::load_intent(self, id)?.is_some() {
            super::staged_operations::release_locks(self, id)?;
        }
        tx.commit()?;
        Ok(result)
    }
    pub fn resume_plugin_command(
        &self,
        subject: &PluginSubject,
        id: uuid::Uuid,
        revision: i64,
    ) -> Result<PluginOperation, StoreError> {
        let tx = crate::write_tx(self.app)?;
        let op = self
            .get_plugin_operation(subject, id)?
            .ok_or(PluginError::NotFound)?;
        if op.state == PluginOperationState::Unknown {
            return Err(PluginError::UnknownEffect.into());
        }
        if op.revision != revision || revision == i64::MAX {
            return Err(PluginError::Conflict.into());
        }
        let cmd = operation_rows::command(self, id)?;
        if cmd.effect == PluginEffectObservation::Confirmed {
            return Err(PluginError::EffectDispositionRequired.into());
        }
        if cmd.effect == PluginEffectObservation::Unknown {
            return Err(PluginError::UnknownEffect.into());
        }
        if !matches!(
            op.state,
            PluginOperationState::Blocked | PluginOperationState::Waiting
        ) {
            return Err(PluginError::Conflict.into());
        }
        super::commands::validate_command(self, &op, &cmd)?;
        let result = update(self, id, PluginOperationState::Queued, "resumed", "none")?;
        tx.commit()?;
        Ok(result)
    }
    /// Host recovery records loss of a running worker as uncertainty, never retry.
    pub fn record_plugin_command_interruption(
        &self,
        id: uuid::Uuid,
        revision: i64,
        generation: Option<i64>,
        attempt: i64,
    ) -> Result<PluginOperation, StoreError> {
        let tx = crate::write_tx(self.app)?;
        let op = operation_rows::get(self, id)?.ok_or(PluginError::NotFound)?;
        let cmd = operation_rows::command(self, id)?;
        if op.revision != revision
            || op.generation != generation
            || cmd.attempt != attempt
            || op.state != PluginOperationState::Running
            || revision == i64::MAX
        {
            return Err(PluginError::Conflict.into());
        }
        if cmd.effect == PluginEffectObservation::Confirmed {
            return Err(PluginError::EffectDispositionRequired.into());
        }
        let (state, effect) = if super::commands::is_uncommitted_local_schedule(&op, &cmd)
            || super::commands::is_interrupted_readonly_search(self, &op, &cmd)?
        {
            (PluginOperationState::Cancelled, "none")
        } else {
            (PluginOperationState::Unknown, "unknown")
        };
        let result = update(self, id, state, "worker-interrupted", effect)?;
        tx.commit()?;
        Ok(result)
    }
    /// Settle the host's dispatch only, not execution of the resulting task.
    /// The caller has a durable Jobs receipt or has closed the dispatch slot
    /// in Jobs, which prevents a late enqueue even from a different process.
    pub fn settle_plugin_task_dispatch(
        &self,
        observed: &PluginPendingCommand,
        dispatch: Option<(domain::PluginTaskBindingId, domain::JobId)>,
    ) -> Result<PluginOperation, StoreError> {
        let tx = crate::write_tx(self.app)?;
        let id = observed.operation.operation_id;
        let op = operation_rows::get(self, id)?.ok_or(PluginError::NotFound)?;
        let cmd = operation_rows::command(self, id)?;
        if op.kind != "task-run"
            || op.generation.is_some()
            || cmd.class != "management"
            || cmd.scope.is_some()
            || op.revision != observed.operation.revision
            || op.revision == i64::MAX
            || cmd.revision != observed.command_revision
            || cmd.attempt != observed.attempt
            || !matches!(
                (op.state, cmd.effect),
                (
                    PluginOperationState::Running,
                    PluginEffectObservation::NoEffect
                ) | (
                    PluginOperationState::Unknown,
                    PluginEffectObservation::Unknown
                )
            )
        {
            return Err(PluginError::Conflict.into());
        }
        let (state, phase) = if let Some((binding_id, job_id)) = dispatch {
            let result = serde_json::json!({ "binding_id": binding_id, "job_id": job_id });
            self.put_setting(
                &super::staged_operations::result_key(id),
                &result.to_string(),
            )?;
            (PluginOperationState::Succeeded, "dispatched")
        } else if matches!(op.phase.as_str(), "cancel-requested" | "authority-closed") {
            (PluginOperationState::Cancelled, "cancelled")
        } else {
            (PluginOperationState::Failed, "dispatch-failed")
        };
        let result = update(self, id, state, phase, "none")?;
        tx.commit()?;
        Ok(result)
    }

    /// Host effect reconciliation only. It may settle an old generation while draining.
    pub fn reconcile_plugin_command(
        &self,
        observed: &PluginReconciliationObservation,
    ) -> Result<PluginOperation, StoreError> {
        let tx = crate::write_tx(self.app)?;
        let op = operation_rows::get(self, observed.operation_id)?.ok_or(PluginError::NotFound)?;
        let cmd = operation_rows::command(self, observed.operation_id)?;
        if op.revision != observed.revision
            || op.generation != observed.generation
            || cmd.attempt != observed.attempt
            || op.revision == i64::MAX
        {
            return Err(PluginError::Conflict.into());
        }
        let unknown = op.state == PluginOperationState::Unknown
            && cmd.effect == PluginEffectObservation::Unknown;
        let confirmed = cmd.effect == PluginEffectObservation::Confirmed
            && matches!(
                op.state,
                PluginOperationState::Waiting
                    | PluginOperationState::Blocked
                    | PluginOperationState::Deferred
            );
        if !unknown && !confirmed {
            return Err(PluginError::Conflict.into());
        }
        // Site commands require their own receipt proof and scoped result in
        // the same transaction; a generic adapter disposition is insufficient.
        if cmd.class == "runtime" && super::is_site_maintenance_command_kind(&op.kind) {
            return Err(PluginError::UnknownEffect.into());
        }
        if confirmed && observed.outcome == PluginReconciliationOutcome::ConfirmedNoEffect {
            return Err(PluginError::EffectDispositionRequired.into());
        }
        let (state, effect) = match observed.outcome {
            PluginReconciliationOutcome::Succeeded => {
                (PluginOperationState::Succeeded, "confirmed")
            }
            PluginReconciliationOutcome::Failed => (PluginOperationState::Failed, "confirmed"),
            PluginReconciliationOutcome::ConfirmedNoEffect => {
                (PluginOperationState::Cancelled, "none")
            }
        };
        if observed.outcome == PluginReconciliationOutcome::Succeeded
            && let Some(ref value) = observed.result
        {
            let bytes = serde_json::to_vec(value)?;
            if bytes.len() > MAX_COMMAND_RESULT_BYTES {
                return Err(PluginError::Invalid("reconciliation result too large").into());
            }
            if let Some(scope) = &cmd.scope {
                let key = scope.key()?;
                tx.execute(
                    "INSERT INTO plugin_operation_results VALUES (?1,?2,?3) ON CONFLICT(operation_id) DO UPDATE SET security_scope=excluded.security_scope,result=excluded.result",
                    params![observed.operation_id.to_string(), key, bytes],
                )?;
            } else if cmd.class == "management" {
                self.put_setting(
                    &super::staged_operations::result_key(observed.operation_id),
                    &serde_json::to_string(value)?,
                )?;
            } else {
                return Err(PluginError::Denied.into());
            }
        }
        let result = update(self, observed.operation_id, state, "reconciled", effect)?;
        if op.kind == "downloader.delete-files"
            && observed.outcome == PluginReconciliationOutcome::ConfirmedNoEffect
        {
            super::operations::release_cleanup_plan_reservation_in_tx(&tx, observed.operation_id)?;
        }
        if super::staged_operations::load_intent(self, observed.operation_id)?.is_some() {
            super::staged_operations::release_locks(self, observed.operation_id)?;
        }
        tx.commit()?;
        Ok(result)
    }
}
impl Store {
    pub fn cancel_plugin_operation(
        &self,
        s: &PluginSubject,
        id: uuid::Uuid,
        revision: i64,
    ) -> Result<PluginOperation, StoreError> {
        self.with_app(|app| app.cancel_plugin_operation(s, id, revision))
    }
    pub fn resume_plugin_command(
        &self,
        s: &PluginSubject,
        id: uuid::Uuid,
        revision: i64,
    ) -> Result<PluginOperation, StoreError> {
        self.with_app(|app| app.resume_plugin_command(s, id, revision))
    }
    pub fn record_plugin_command_interruption(
        &self,
        id: uuid::Uuid,
        revision: i64,
        generation: Option<i64>,
        attempt: i64,
    ) -> Result<PluginOperation, StoreError> {
        self.with_app(|app| {
            app.record_plugin_command_interruption(id, revision, generation, attempt)
        })
    }
    pub fn reconcile_plugin_command(
        &self,
        o: &PluginReconciliationObservation,
    ) -> Result<PluginOperation, StoreError> {
        self.with_app(|app| app.reconcile_plugin_command(o))
    }
}
