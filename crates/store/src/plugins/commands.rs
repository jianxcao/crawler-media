use super::operation_rows::{self, Command};
use super::*;
use crate::{App, Store, StoreError};
use rusqlite::params;

pub(crate) const MAX_COMMAND_RESULT_BYTES: usize = 1_048_576;

pub(super) fn is_local_schedule_command_kind(kind: &str) -> bool {
    matches!(kind, "schedule.set" | "schedule.disable")
}

pub(super) fn is_uncommitted_local_schedule(op: &PluginOperation, cmd: &Command) -> bool {
    op.state == PluginOperationState::Running
        && cmd.class == "runtime"
        && cmd.effect == PluginEffectObservation::NoEffect
        && is_local_schedule_command_kind(&op.kind)
}

pub(super) fn is_interrupted_readonly_search(
    app: &App<'_>,
    op: &PluginOperation,
    cmd: &Command,
) -> Result<bool, StoreError> {
    if cmd.class != "runtime"
        || op.kind != "indexer.search"
        || cmd.effect != PluginEffectObservation::NoEffect
    {
        return Ok(false);
    }
    let has_result: bool = app.app.query_row(
        "SELECT EXISTS(SELECT 1 FROM plugin_operation_results WHERE operation_id=?1)",
        params![op.operation_id.to_string()],
        |r| r.get(0),
    )?;
    Ok(!has_result)
}

pub(super) fn validate_command(
    app: &App<'_>,
    op: &PluginOperation,
    command: &Command,
) -> Result<(), StoreError> {
    if let Some(scope) = &command.scope {
        let binding = super::authority::Binding {
            plugin_id: op.plugin_id.clone().ok_or(PluginError::Denied)?,
            hash: command.hash.clone().ok_or(PluginError::Denied)?,
            generation: command.authority_generation.ok_or(PluginError::Denied)?,
            revision: command.expected_revision.ok_or(PluginError::Denied)?,
            scope: scope.clone(),
        };
        let runtime = command.class == "runtime";
        if runtime && op.generation != Some(binding.generation) {
            return Err(PluginError::StaleAuthority.into());
        }
        if runtime {
            super::command_authority::validate_targets(app, &binding, &op.kind, &command.targets)?;
        } else {
            super::authority::validate_config(app, &binding)?;
        }
    } else if command.class == "runtime" {
        return Err(PluginError::Denied.into());
    }
    Ok(())
}

pub(super) fn claimed_unchecked(
    app: &App<'_>,
    claim: &PluginCommandClaim,
) -> Result<(PluginOperation, Command), StoreError> {
    let op = operation_rows::get(app, claim.operation_id)?.ok_or(PluginError::NotFound)?;
    let cmd = operation_rows::command(app, claim.operation_id)?;
    if op.revision != claim.revision
        || op.generation != claim.generation
        || op.state != PluginOperationState::Running
        || cmd.revision != claim.command_revision
        || cmd.attempt != claim.attempt
        || cmd.nonce.as_deref() != Some(claim.nonce.to_string().as_str())
    {
        return Err(PluginError::Conflict.into());
    }
    Ok((op, cmd))
}

pub(super) fn claimed(
    app: &App<'_>,
    claim: &PluginCommandClaim,
) -> Result<(PluginOperation, Command), StoreError> {
    let (op, cmd) = claimed_unchecked(app, claim)?;
    validate_command(app, &op, &cmd)?;
    Ok((op, cmd))
}

impl App<'_> {
    pub fn plugin_command_status(
        &self,
        id: uuid::Uuid,
    ) -> Result<Option<PluginPendingCommand>, StoreError> {
        let tx = crate::read_tx(self.app)?;
        let Some(operation) = operation_rows::get(self, id)? else {
            tx.commit()?;
            return Ok(None);
        };
        let command = operation_rows::command(self, id)?;
        let cursor = PluginCommandCursor {
            next_run_at: operation.next_run_at.unwrap_or(0),
            operation_id: id,
        };
        tx.commit()?;
        Ok(Some(PluginPendingCommand {
            operation,
            command_revision: command.revision,
            attempt: command.attempt,
            targets: command.targets,
            cursor,
        }))
    }
    pub fn reject_stale_plugin_command(
        &self,
        id: uuid::Uuid,
        revision: i64,
        generation: Option<i64>,
        attempt: i64,
        now: i64,
    ) -> Result<PluginOperation, StoreError> {
        let tx = crate::write_tx(self.app)?;
        let op = operation_rows::get(self, id)?.ok_or(PluginError::NotFound)?;
        let cmd = operation_rows::command(self, id)?;
        if op.revision != revision
            || op.generation != generation
            || cmd.attempt != attempt
            || !matches!(
                op.state,
                PluginOperationState::Queued | PluginOperationState::Deferred
            )
            || cmd.effect != PluginEffectObservation::NoEffect
            || revision == i64::MAX
            || cmd.revision == i64::MAX
        {
            return Err(PluginError::Conflict.into());
        }
        match validate_command(self, &op, &cmd) {
            Err(StoreError::Plugin(PluginError::StaleAuthority | PluginError::Denied)) => {}
            Ok(()) => return Err(PluginError::Conflict.into()),
            Err(other) => return Err(other),
        }
        tx.execute("UPDATE plugin_operations SET state='rejected',phase='authority-rejected',revision=revision+1,next_run_at=NULL,updated_at=?2 WHERE operation_id=?1", params![id.to_string(), now])?;
        tx.execute("UPDATE plugin_commands SET revision=revision+1,claim_nonce=NULL,effect='none' WHERE operation_id=?1", params![id.to_string()])?;
        if op.kind == "downloader.delete-files" {
            super::operations::release_cleanup_plan_reservation_in_tx(&tx, id)?;
        }
        let updated = operation_rows::get(self, id)?.ok_or(PluginError::NotFound)?;
        tx.commit()?;
        Ok(updated)
    }
    /// Host startup/reconciliation discovery includes running and unknown effects.
    pub fn unresolved_plugin_commands(
        &self,
        after: Option<uuid::Uuid>,
        count: Option<usize>,
    ) -> Result<Vec<PluginPendingCommand>, StoreError> {
        let tx = crate::read_tx(self.app)?;
        let mut stmt=tx.prepare("SELECT operation_id FROM plugin_operations WHERE state NOT IN ('succeeded','rejected','failed','cancelled') AND operation_id>?1 ORDER BY operation_id LIMIT ?2")?;
        let ids = stmt
            .query_map(
                params![
                    after.map(|id| id.to_string()).unwrap_or_default(),
                    super::paging::limit(count) as i64
                ],
                |r| r.get::<_, String>(0),
            )?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        let mut result = Vec::with_capacity(ids.len());
        for id in ids {
            let id = uuid::Uuid::parse_str(&id)?;
            let operation = operation_rows::get(self, id)?.ok_or(PluginError::NotFound)?;
            let command = operation_rows::command(self, id)?;
            let cursor = PluginCommandCursor {
                next_run_at: operation.next_run_at.unwrap_or(0),
                operation_id: id,
            };
            result.push(PluginPendingCommand {
                operation,
                command_revision: command.revision,
                attempt: command.attempt,
                targets: command.targets,
                cursor,
            });
        }
        tx.commit()?;
        Ok(result)
    }
    pub fn pending_plugin_commands(
        &self,
        after: Option<&PluginCommandCursor>,
        count: Option<usize>,
        now: i64,
    ) -> Result<Vec<PluginPendingCommand>, StoreError> {
        let tx = crate::read_tx(self.app)?;
        let mut stmt=tx.prepare("SELECT operation_id FROM plugin_operations WHERE state IN ('queued','deferred') AND COALESCE(next_run_at,0)<=?1 AND (COALESCE(next_run_at,0),operation_id)>(?2,?3) ORDER BY COALESCE(next_run_at,0),operation_id LIMIT ?4")?;
        let ids = stmt
            .query_map(
                params![
                    now,
                    after.map_or(-1, |c| c.next_run_at),
                    after
                        .map(|c| c.operation_id.to_string())
                        .unwrap_or_default(),
                    super::paging::limit(count) as i64
                ],
                |r| r.get::<_, String>(0),
            )?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        let mut result = Vec::with_capacity(ids.len());
        for id in ids {
            let id = uuid::Uuid::parse_str(&id)?;
            let operation = operation_rows::get(self, id)?.ok_or(PluginError::NotFound)?;
            let cmd = operation_rows::command(self, id)?;
            let cursor = PluginCommandCursor {
                next_run_at: operation.next_run_at.unwrap_or(0),
                operation_id: id,
            };
            result.push(PluginPendingCommand {
                operation,
                command_revision: cmd.revision,
                attempt: cmd.attempt,
                targets: cmd.targets,
                cursor,
            });
        }
        tx.commit()?;
        Ok(result)
    }
    pub fn claim_plugin_command(
        &self,
        id: uuid::Uuid,
        revision: i64,
        generation: Option<i64>,
        attempt: i64,
        now: i64,
    ) -> Result<PluginCommandClaim, StoreError> {
        let tx = crate::write_tx(self.app)?;
        let op = operation_rows::get(self, id)?.ok_or(PluginError::NotFound)?;
        let cmd = operation_rows::command(self, id)?;
        if op.revision != revision || op.generation != generation || cmd.attempt != attempt {
            return Err(PluginError::Conflict.into());
        }
        if cmd.effect == PluginEffectObservation::Confirmed {
            return Err(PluginError::EffectDispositionRequired.into());
        }
        if cmd.effect == PluginEffectObservation::Unknown {
            return Err(PluginError::UnknownEffect.into());
        }
        if !matches!(
            op.state,
            PluginOperationState::Queued | PluginOperationState::Deferred
        ) || op.next_run_at.is_some_and(|at| at > now)
            || revision == i64::MAX
            || attempt == i64::MAX
            || cmd.revision == i64::MAX
        {
            return Err(PluginError::Conflict.into());
        }
        validate_command(self, &op, &cmd)?;
        let nonce = uuid::Uuid::new_v4();
        tx.execute("UPDATE plugin_operations SET state='running',revision=revision+1,updated_at=?2,next_run_at=NULL WHERE operation_id=?1",params![id.to_string(),now])?;
        tx.execute("UPDATE plugin_commands SET revision=revision+1,attempt=attempt+1,claim_nonce=?2 WHERE operation_id=?1",params![id.to_string(),nonce.to_string()])?;
        tx.commit()?;
        Ok(PluginCommandClaim {
            operation_id: id,
            revision: revision + 1,
            command_revision: cmd.revision + 1,
            attempt: attempt + 1,
            generation,
            nonce,
        })
    }
    pub fn record_plugin_command_outcome(
        &self,
        claim: &PluginCommandClaim,
        outcome: &PluginCommandOutcome,
    ) -> Result<PluginOperation, StoreError> {
        validate_outcome(outcome)?;
        let tx = crate::write_tx(self.app)?;
        let stale_reject = outcome.state == PluginOperationState::Rejected
            && outcome.effect == PluginEffectObservation::NoEffect
            && outcome.result.is_none();
        let (op, cmd) = claimed_unchecked(self, claim)?;
        let search_result = op.kind == "indexer.search"
            && cmd.class == "runtime"
            && (outcome.state == PluginOperationState::Succeeded || outcome.result.is_some());
        let mut scope_lost = false;
        if !stale_reject && let Err(error) = validate_command(self, &op, &cmd) {
            match error {
                StoreError::Plugin(PluginError::StaleAuthority | PluginError::Denied)
                    if search_result =>
                {
                    scope_lost = true
                }
                other => return Err(other),
            }
        }
        if cmd.effect != PluginEffectObservation::NoEffect {
            return Err(PluginError::EffectDispositionRequired.into());
        }
        if op.revision == i64::MAX || cmd.revision == i64::MAX {
            return Err(PluginError::Conflict.into());
        }
        // Scope or site can change between the last provider read and publication.
        // A discarded search has no write to reconcile. Never replay it on drain.
        let stale_search;
        let outcome = if scope_lost
            || (search_result
                && !super::operation_payloads::indexer_search_sites_current(
                    self,
                    op.operation_id,
                    cmd.scope.as_ref(),
                )?) {
            stale_search = PluginCommandOutcome {
                state: PluginOperationState::Failed,
                phase: "stale-site-binding".into(),
                next_run_at: None,
                result: None,
                effect: PluginEffectObservation::NoEffect,
            };
            &stale_search
        } else {
            outcome
        };
        if let Some(bytes) = &outcome.result {
            if let Some(scope) = &cmd.scope {
                let key = scope.key()?;
                tx.execute("INSERT INTO plugin_operation_results VALUES (?1,?2,?3) ON CONFLICT(operation_id) DO UPDATE SET security_scope=excluded.security_scope,result=excluded.result",params![op.operation_id.to_string(),key,bytes])?;
            } else if cmd.class == "management" {
                let json: serde_json::Value = serde_json::from_slice(bytes)?;
                self.put_setting(
                    &super::staged_operations::result_key(op.operation_id),
                    &serde_json::to_string(&json)?,
                )?;
            } else {
                return Err(PluginError::Denied.into());
            }
        }
        let updated = apply_outcome_rows_in_tx(self, &tx, &op, &cmd, outcome)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Atomically commit a local `schedule.set` or `schedule.disable` command
    /// together with its task binding update and success receipt in one App tx.
    pub fn commit_schedule_command(
        &self,
        claim: &PluginCommandClaim,
        plugin: &PluginRecord,
        task_id: &str,
        definition: &PluginTaskDefinition,
    ) -> Result<(PluginOperation, PluginTaskBinding), StoreError> {
        let tx = crate::write_tx(self.app)?;
        let (op, cmd) = claimed(self, claim)?;
        if cmd.class != "runtime"
            || !is_local_schedule_command_kind(&op.kind)
            || op.plugin_id.as_deref() != Some(plugin.plugin_id.as_str())
        {
            return Err(PluginError::Denied.into());
        }
        if cmd.effect != PluginEffectObservation::NoEffect {
            return Err(PluginError::EffectDispositionRequired.into());
        }
        if op.revision == i64::MAX || cmd.revision == i64::MAX {
            return Err(PluginError::Conflict.into());
        }
        let snapshot = self
            .get_plugin_schedule_binding_snapshot(op.operation_id)?
            .ok_or(PluginError::Conflict)?;
        if op.kind == "schedule.disable" {
            let binding_id = snapshot.binding_id.ok_or(PluginError::Conflict)?;
            let existing = self
                .get_plugin_task_binding_by_id(binding_id)?
                .filter(|b| {
                    b.plugin_id == plugin.plugin_id
                        && b.task_id == task_id
                        && b.definition_revision == snapshot.definition_revision
                })
                .ok_or(PluginError::Conflict)?;
            if definition.enabled || existing.definition.interval_secs != definition.interval_secs {
                return Err(PluginError::Invalid("invalid schedule.disable definition").into());
            }
        } else {
            let existing = self.get_plugin_task_binding(&plugin.plugin_id, task_id)?;
            if existing.as_ref().map(|b| b.binding_id) != snapshot.binding_id
                || existing.as_ref().map_or(0, |b| b.definition_revision)
                    != snapshot.definition_revision
            {
                return Err(PluginError::Conflict.into());
            }
        }
        let saved = super::tasks::save_task_binding_in_tx(
            self,
            &tx,
            plugin,
            task_id,
            snapshot.definition_revision,
            definition,
        )?;
        let receipt = if op.kind == "schedule.disable" {
            serde_json::json!({
                "binding_id": saved.binding_id,
                "task_id": saved.task_id,
                "definition_revision": saved.definition_revision,
                "enabled": false,
            })
        } else {
            serde_json::json!({
                "binding_id": saved.binding_id,
                "task_id": saved.task_id,
                "definition_revision": saved.definition_revision,
                "enabled": saved.definition.enabled,
                "interval_secs": saved.definition.interval_secs,
            })
        };
        let bytes = serde_json::to_vec(&receipt)?;
        let outcome = PluginCommandOutcome {
            state: PluginOperationState::Succeeded,
            phase: "completed".into(),
            next_run_at: None,
            result: Some(bytes),
            effect: PluginEffectObservation::Confirmed,
        };
        validate_outcome(&outcome)?;
        let scope = cmd.scope.as_ref().ok_or(PluginError::Denied)?;
        tx.execute(
            "INSERT INTO plugin_operation_results VALUES (?1,?2,?3) ON CONFLICT(operation_id) DO UPDATE SET security_scope=excluded.security_scope,result=excluded.result",
            params![op.operation_id.to_string(), scope.key()?, outcome.result.as_deref().unwrap_or_default()],
        )?;
        let updated = apply_outcome_rows_in_tx(self, &tx, &op, &cmd, &outcome)?;
        tx.commit()?;
        Ok((updated, saved))
    }
}

fn apply_outcome_rows_in_tx(
    app: &App<'_>,
    tx: &rusqlite::Connection,
    op: &PluginOperation,
    cmd: &Command,
    outcome: &PluginCommandOutcome,
) -> Result<PluginOperation, StoreError> {
    let effect = match outcome.effect {
        PluginEffectObservation::NoEffect => "none",
        PluginEffectObservation::Confirmed => "confirmed",
        PluginEffectObservation::Unknown => "unknown",
    };
    let disposition = outcome.effect == PluginEffectObservation::Confirmed
        && outcome.state == PluginOperationState::Deferred;
    let state = if disposition {
        PluginOperationState::Blocked
    } else {
        outcome.state
    };
    let phase = if disposition {
        "effect-disposition-required"
    } else {
        &outcome.phase
    };
    let next_run_at = if disposition {
        None
    } else {
        outcome.next_run_at
    };
    tx.execute("UPDATE plugin_operations SET state=?2,phase=?3,revision=revision+1,next_run_at=?4,updated_at=?5 WHERE operation_id=?1",params![op.operation_id.to_string(),operation_rows::state_name(state),phase,next_run_at,crate::unix_now()])?;
    tx.execute(
        "UPDATE plugin_commands SET revision=revision+1,claim_nonce=NULL,effect=?2 WHERE operation_id=?1",
        params![op.operation_id.to_string(), effect],
    )?;
    if super::is_site_maintenance_command_kind(&op.kind)
        && (state.is_terminal() || outcome.effect == PluginEffectObservation::NoEffect)
    {
        super::site_maintenance_commands::clear_site_evidence(app, op.operation_id, cmd.attempt)?;
    }
    if op.kind == "downloader.delete-files"
        && outcome.effect == PluginEffectObservation::NoEffect
        && state.is_terminal()
    {
        super::operations::release_cleanup_plan_reservation_in_tx(tx, op.operation_id)?;
    }
    operation_rows::get(app, op.operation_id)?.ok_or_else(|| PluginError::NotFound.into())
}

pub(super) fn valid_phase(phase: &str) -> bool {
    !phase.is_empty()
        && phase.len() <= 128
        && phase
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_:./".contains(&b))
}

fn validate_outcome(outcome: &PluginCommandOutcome) -> Result<(), StoreError> {
    let invalid_state = matches!(
        outcome.state,
        PluginOperationState::Queued | PluginOperationState::Running
    );
    let unknown = (outcome.effect == PluginEffectObservation::Unknown)
        != (outcome.state == PluginOperationState::Unknown);
    let unsafe_cancel = outcome.state == PluginOperationState::Cancelled
        && outcome.effect != PluginEffectObservation::NoEffect;
    if invalid_state
        || unknown
        || unsafe_cancel
        || (outcome.state == PluginOperationState::Deferred) != outcome.next_run_at.is_some()
        || outcome.next_run_at.is_some_and(|t| t < 0)
        || !valid_phase(&outcome.phase)
        || outcome
            .result
            .as_ref()
            .is_some_and(|b| b.len() > MAX_COMMAND_RESULT_BYTES)
    {
        return Err(PluginError::Invalid("invalid command outcome").into());
    }
    Ok(())
}

impl Store {
    pub fn plugin_command_status(
        &self,
        id: uuid::Uuid,
    ) -> Result<Option<PluginPendingCommand>, StoreError> {
        self.with_app_read(|app| app.plugin_command_status(id))
    }
    pub fn verify_plugin_command_claim(
        &self,
        claim: &PluginCommandClaim,
    ) -> Result<(), StoreError> {
        self.with_app_read(|app| claimed_unchecked(app, claim).map(|_| ()))
    }
    pub fn reject_stale_plugin_command(
        &self,
        id: uuid::Uuid,
        revision: i64,
        generation: Option<i64>,
        attempt: i64,
        now: i64,
    ) -> Result<PluginOperation, StoreError> {
        self.with_app(|app| app.reject_stale_plugin_command(id, revision, generation, attempt, now))
    }
    pub fn unresolved_plugin_commands(
        &self,
        after: Option<uuid::Uuid>,
        count: Option<usize>,
    ) -> Result<Vec<PluginPendingCommand>, StoreError> {
        self.with_app_read(|app| app.unresolved_plugin_commands(after, count))
    }
    pub fn pending_plugin_commands(
        &self,
        after: Option<&PluginCommandCursor>,
        count: Option<usize>,
        now: i64,
    ) -> Result<Vec<PluginPendingCommand>, StoreError> {
        self.with_app_read(|app| app.pending_plugin_commands(after, count, now))
    }
    pub fn claim_plugin_command(
        &self,
        id: uuid::Uuid,
        revision: i64,
        generation: Option<i64>,
        attempt: i64,
        now: i64,
    ) -> Result<PluginCommandClaim, StoreError> {
        self.with_app(|app| app.claim_plugin_command(id, revision, generation, attempt, now))
    }
    pub fn record_plugin_command_outcome(
        &self,
        claim: &PluginCommandClaim,
        outcome: &PluginCommandOutcome,
    ) -> Result<PluginOperation, StoreError> {
        self.with_app(|app| app.record_plugin_command_outcome(claim, outcome))
    }
    pub fn commit_schedule_command(
        &self,
        claim: &PluginCommandClaim,
        plugin: &PluginRecord,
        task_id: &str,
        definition: &PluginTaskDefinition,
    ) -> Result<(PluginOperation, PluginTaskBinding), StoreError> {
        self.with_app(|app| app.commit_schedule_command(claim, plugin, task_id, definition))
    }
}
