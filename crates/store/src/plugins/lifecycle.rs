use super::*;
use crate::{App, Store, StoreError};
use rusqlite::params;

#[derive(Clone, Debug, PartialEq)]
pub struct UninstalledPlugin {
    pub plugin_id: String,
    pub removed_task_bindings: Vec<PluginTaskBinding>,
    pub unreferenced_package_hashes: Vec<String>,
    pub private_data_removed: bool,
}

pub(super) fn check_activation_policy(
    app: &App<'_>,
    version: &PluginVersionMetadata,
) -> Result<bool, StoreError> {
    super::ui_trust::ensure_unique_manifest_remote_name(
        app,
        &version.plugin_id,
        &version.manifest_json,
    )?;
    let dev_mode = super::developer_mode::is_enabled(app)?;
    match version.package_source.as_str() {
        "development" if dev_mode => Ok(dev_mode),
        "builtin" | "local" | "repository" => Ok(dev_mode),
        _ => Err(PluginError::Denied.into()),
    }
}

fn validate_enable_operation(
    app: &App<'_>,
    id: &str,
    operation: uuid::Uuid,
) -> Result<(), StoreError> {
    if super::staged_operations::load_intent(app, operation)?.is_some() {
        return Err(PluginError::Conflict.into());
    }
    if let Some(owner) = super::operation_rows::get(app, operation)? {
        let command = super::operation_rows::command(app, operation)?;
        if owner.plugin_id.as_deref() != Some(id)
            || owner.generation.is_some()
            || command.class != "management"
            || owner.state.is_terminal()
        {
            return Err(PluginError::Conflict.into());
        }
        if owner.state == PluginOperationState::Unknown
            || command.effect == PluginEffectObservation::Unknown
        {
            return Err(PluginError::UnknownEffect.into());
        }
        if command.effect == PluginEffectObservation::Confirmed {
            return Err(PluginError::EffectDispositionRequired.into());
        }
    }
    Ok(())
}

impl App<'_> {
    pub fn begin_plugin_lifecycle(
        &self,
        id: &str,
        revision: i64,
        operation: uuid::Uuid,
        enabled: bool,
    ) -> Result<PluginRecord, StoreError> {
        let tx = crate::write_tx(self.app)?;
        let p = super::config::current(self, id, revision)?;
        let mut staged_drain = false;
        if let Some(owner) = super::operation_rows::get(self, operation)? {
            let command = super::operation_rows::command(self, operation)?;
            if owner.plugin_id.as_deref() != Some(id)
                || owner.generation.is_some()
                || command.class != "management"
                || owner.state.is_terminal()
            {
                return Err(PluginError::Conflict.into());
            }
            if owner.state == PluginOperationState::Unknown
                || command.effect == PluginEffectObservation::Unknown
            {
                return Err(PluginError::UnknownEffect.into());
            }
            if command.effect == PluginEffectObservation::Confirmed {
                return Err(PluginError::EffectDispositionRequired.into());
            }
            if !enabled
                && p.active_operation_id == Some(operation)
                && super::staged_operations::load_intent(self, operation)?
                    .is_some_and(|i| i.target_plugin_id == id)
                && matches!(owner.kind.as_str(), "upgrade" | "rollback" | "uninstall")
            {
                staged_drain = true;
            }
        }
        if p.active_operation_id.is_some() && !staged_drain {
            return Err(PluginError::Conflict.into());
        }
        if enabled {
            super::config::drained(&p)?;
        } else if p.lifecycle != PluginLifecycle::Enabled {
            return Err(PluginError::Conflict.into());
        }
        let lifecycle = if enabled { "enabling" } else { "draining" };
        tx.execute("UPDATE plugins SET lifecycle=?2,desired_enabled=?3,revision=revision+1,generation=generation+1,active_operation_id=?4,failure_reason=NULL WHERE plugin_id=?1",params![id,lifecycle,enabled,operation.to_string()])?;
        if !enabled {
            super::operations::cancel_pending(self, id)?;
            super::tasks::disable(self, id, p.generation + 1)?;
        }
        let updated = self.get_plugin(id)?.ok_or(PluginError::NotFound)?;
        tx.commit()?;
        Ok(updated)
    }
    pub fn finalize_plugin_lifecycle(
        &self,
        observed: &PluginLifecycleObservation,
    ) -> Result<PluginRecord, StoreError> {
        let tx = crate::write_tx(self.app)?;
        let p = super::config::current(self, &observed.plugin_id, observed.revision)?;
        if p.generation != observed.generation
            || p.active_operation_id != Some(observed.operation_id)
            || !matches!(
                p.lifecycle,
                PluginLifecycle::Enabling | PluginLifecycle::Draining
            )
        {
            return Err(PluginError::Conflict.into());
        }
        let staged = super::staged_operations::load_intent(self, observed.operation_id)?.is_some();
        if staged && p.desired_enabled {
            return Err(PluginError::Conflict.into());
        }
        let unresolved = if staged {
            super::operations::has_unresolved_excluding(
                self,
                &p.plugin_id,
                Some(observed.operation_id),
            )?
        } else {
            super::operations::has_unresolved(self, &p.plugin_id)?
        };
        if !observed.workers_exited || !observed.unknown_effects_reconciled || unresolved {
            return Err(PluginError::NotDrained.into());
        }
        let op_active = staged
            && super::operation_rows::get(self, observed.operation_id)?
                .is_some_and(|op| !op.state.is_terminal());
        let enabled = p.desired_enabled && observed.validation_succeeded;
        let reason =
            (p.desired_enabled && !observed.validation_succeeded).then_some("validation-rejected");
        let next_active_op = (op_active && !enabled).then(|| observed.operation_id.to_string());
        tx.execute("UPDATE plugins SET lifecycle=?2,desired_enabled=?3,revision=revision+1,active_operation_id=?4,failure_reason=?5 WHERE plugin_id=?1",params![p.plugin_id,if enabled {"enabled"} else {"disabled"},enabled,next_active_op,reason])?;
        if staged && !op_active {
            super::staged_operations::release_locks(self, observed.operation_id)?;
        }
        let updated = self
            .get_plugin(&p.plugin_id)?
            .ok_or(PluginError::NotFound)?;
        tx.commit()?;
        Ok(updated)
    }

    pub fn begin_plugin_enable_checked(
        &self,
        id: &str,
        revision: i64,
        operation: uuid::Uuid,
    ) -> Result<PluginActivationSnapshot, StoreError> {
        let tx = crate::write_tx(self.app)?;
        let p = super::config::current(self, id, revision)?;
        validate_enable_operation(self, id, operation)?;
        if let Some(active) = p.active_operation_id
            && active != operation
        {
            return Err(PluginError::OperationActive(active).into());
        }
        if !matches!(
            p.lifecycle,
            PluginLifecycle::InstalledDisabled | PluginLifecycle::Disabled
        ) || p.desired_enabled
        {
            return Err(PluginError::NotDrained.into());
        }
        let version = self
            .get_plugin_version(id, &p.package_hash)?
            .ok_or(PluginError::NotFound)?;
        let developer_mode_enabled = check_activation_policy(self, &version)?;
        tx.execute(
            "UPDATE plugins SET lifecycle='enabling',desired_enabled=1,revision=revision+1,generation=generation+1,active_operation_id=?2,failure_reason=NULL WHERE plugin_id=?1",
            params![id, operation.to_string()],
        )?;
        let plugin = self.get_plugin(id)?.ok_or(PluginError::NotFound)?;
        let config = self.get_plugin_config(id)?;
        let grants = self.get_plugin_grants(id)?;
        tx.commit()?;
        Ok(PluginActivationSnapshot {
            plugin,
            version,
            config,
            grants,
            developer_mode_enabled,
        })
    }

    pub fn finalize_plugin_lifecycle_checked(
        &self,
        observed: &PluginLifecycleObservation,
        failure_reason: Option<&str>,
    ) -> Result<PluginRecord, StoreError> {
        let tx = crate::write_tx(self.app)?;
        let p = super::config::current(self, &observed.plugin_id, observed.revision)?;
        if p.generation != observed.generation
            || p.active_operation_id != Some(observed.operation_id)
            || !matches!(
                p.lifecycle,
                PluginLifecycle::Enabling | PluginLifecycle::Draining
            )
        {
            return Err(PluginError::Conflict.into());
        }
        let staged = super::staged_operations::load_intent(self, observed.operation_id)?.is_some();
        if staged && p.desired_enabled {
            return Err(PluginError::Conflict.into());
        }
        let unresolved = if staged {
            super::operations::has_unresolved_excluding(
                self,
                &p.plugin_id,
                Some(observed.operation_id),
            )?
        } else {
            super::operations::has_unresolved(self, &p.plugin_id)?
        };
        if !observed.workers_exited || !observed.unknown_effects_reconciled || unresolved {
            return Err(PluginError::NotDrained.into());
        }
        let op_active = staged
            && super::operation_rows::get(self, observed.operation_id)?
                .is_some_and(|op| !op.state.is_terminal());
        let (enabled, reason): (bool, Option<&str>) = if p.desired_enabled {
            if !observed.validation_succeeded {
                (false, Some(failure_reason.unwrap_or("validation-rejected")))
            } else {
                let version = self
                    .get_plugin_version(&p.plugin_id, &p.package_hash)?
                    .ok_or(PluginError::NotFound)?;
                match check_activation_policy(self, &version) {
                    Ok(_) => (true, None),
                    Err(_) => (
                        false,
                        Some(failure_reason.unwrap_or(
                            if version.package_source == "development"
                                && !super::developer_mode::is_enabled(self)?
                            {
                                "developer-mode-disabled"
                            } else {
                                "validation-rejected"
                            },
                        )),
                    ),
                }
            }
        } else {
            (false, failure_reason)
        };
        let next_active_op = (op_active && !enabled).then(|| observed.operation_id.to_string());
        tx.execute(
            "UPDATE plugins SET lifecycle=?2,desired_enabled=?3,revision=revision+1,active_operation_id=?4,failure_reason=?5 WHERE plugin_id=?1",
            params![
                p.plugin_id,
                if enabled { "enabled" } else { "disabled" },
                enabled,
                next_active_op,
                reason
            ],
        )?;
        if staged && !op_active {
            super::staged_operations::release_locks(self, observed.operation_id)?;
        }
        let updated = self
            .get_plugin(&p.plugin_id)?
            .ok_or(PluginError::NotFound)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Recover the exact active App-only lifecycle transition and its operation
    /// together. Staged operations still own their separate package transition.
    pub fn finalize_interrupted_plugin_lifecycle(
        &self,
        observed: &PluginLifecycleObservation,
        failure_reason: Option<&str>,
    ) -> Result<PluginRecord, StoreError> {
        let tx = crate::write_tx(self.app)?;
        let updated = self.finalize_plugin_lifecycle_checked(observed, failure_reason)?;
        if let Some(op) = super::operation_rows::get(self, observed.operation_id)?
            && !op.state.is_terminal()
            && super::staged_operations::load_intent(self, op.operation_id)?.is_none()
        {
            let cmd = super::operation_rows::command(self, op.operation_id)?;
            let (state, phase) = match op.kind.as_str() {
                "enable" => (
                    PluginOperationState::Failed,
                    failure_reason.unwrap_or("lifecycle-interrupted"),
                ),
                "disable" => (PluginOperationState::Succeeded, "disabled"),
                "revoke-permissions" => (PluginOperationState::Succeeded, "revoked"),
                _ => return Err(PluginError::Conflict.into()),
            };
            if op.plugin_id.as_deref() != Some(observed.plugin_id.as_str())
                || op.generation.is_some()
                || op.revision == i64::MAX
                || updated.lifecycle != PluginLifecycle::Disabled
                || cmd.class != "management"
                || cmd.scope.is_some()
                || cmd.effect != PluginEffectObservation::NoEffect
                || !super::commands::valid_phase(phase)
            {
                return Err(PluginError::Conflict.into());
            }
            super::reconciliation::update(self, op.operation_id, state, phase, "none")?;
        }
        tx.commit()?;
        Ok(updated)
    }

    pub fn list_active_development_plugins(&self) -> Result<Vec<PluginRecord>, StoreError> {
        let tx = crate::read_tx(self.app)?;
        let mut stmt = tx.prepare(&format!(
            "SELECT {} FROM plugins p JOIN plugin_versions v ON v.plugin_id=p.plugin_id AND v.package_hash=p.active_package_hash WHERE p.lifecycle IN ('enabling','enabled') AND v.package_source='development' ORDER BY p.plugin_id",
            super::records::COLUMNS
                .split(',')
                .map(|c| format!("p.{c}"))
                .collect::<Vec<_>>()
                .join(",")
        ))?;
        let items = stmt
            .query_map([], super::records::plugin_row)?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        tx.commit()?;
        Ok(items)
    }

    pub fn uninstall_plugin(
        &self,
        id: &str,
        revision: i64,
        operation: Option<uuid::Uuid>,
        remove_private_data: bool,
    ) -> Result<UninstalledPlugin, StoreError> {
        let tx = crate::write_tx(self.app)?;
        let out = uninstall_plugin_in_tx(self, &tx, id, revision, operation, remove_private_data)?;
        tx.commit()?;
        Ok(out)
    }

    /// Atomically verify uninstall ownership, deletion authorization, and plugin state,
    /// record the pending private purge, persist operation result metadata, and advance
    /// the staged operation phase in a single App transaction.
    pub fn begin_uninstall_private_purge(
        &self,
        claim: &mut PluginCommandClaim,
        plugin_id: &str,
        drain_rev: i64,
        phase: &str,
        now: i64,
    ) -> Result<(i64, String), StoreError> {
        if !super::commands::valid_phase(phase) {
            return Err(PluginError::Invalid("invalid phase").into());
        }
        let tx = crate::write_tx(self.app)?;
        let (op, cmd) = super::commands::claimed_unchecked(self, claim)?;
        if cmd.class != "management"
            || op.phase == "cancel-requested"
            || op.revision == i64::MAX
            || cmd.revision == i64::MAX
        {
            return Err(PluginError::Conflict.into());
        }
        let intent = super::staged_operations::load_intent(self, op.operation_id)?
            .ok_or(PluginError::Conflict)?;
        if intent.target_plugin_id != plugin_id || intent.state_policy.as_deref() != Some("remove")
        {
            return Err(PluginError::Conflict.into());
        }
        let plugin = self.get_plugin(plugin_id)?.ok_or(PluginError::NotFound)?;
        if plugin.revision != drain_rev {
            return Err(PluginError::Conflict.into());
        }
        if plugin.active_operation_id != Some(op.operation_id)
            || !matches!(
                plugin.lifecycle,
                PluginLifecycle::Disabled | PluginLifecycle::InstalledDisabled
            )
            || plugin.desired_enabled
        {
            return Err(PluginError::NotDrained.into());
        }
        let meta = serde_json::json!({
            "plugin_id": plugin_id,
            "plugin_generation": plugin.generation,
            "package_hash": plugin.package_hash,
            "remove_private_data": true,
        });
        let meta_str = serde_json::to_string(&meta)?;
        self.put_setting(
            &super::staged_operations::result_key(op.operation_id),
            &meta_str,
        )?;
        let op_id_str = op.operation_id.to_string();
        tx.execute(
            "INSERT INTO plugin_pending_private_purges
               (operation_id, plugin_id, op_kind, generation, package_hash, dir_purged, needs_registry_sync)
             VALUES (?1, ?2, 'uninstall', ?3, ?4, 0, 1)
             ON CONFLICT(operation_id) DO UPDATE SET
               plugin_id = excluded.plugin_id,
               op_kind = excluded.op_kind,
               generation = excluded.generation,
               package_hash = excluded.package_hash,
               dir_purged = excluded.dir_purged,
               needs_registry_sync = excluded.needs_registry_sync",
            params![op_id_str, plugin_id, plugin.generation, plugin.package_hash],
        )?;
        tx.execute(
            "UPDATE plugin_operations SET phase=?2, revision=revision+1, updated_at=?3 WHERE operation_id=?1",
            params![op_id_str, phase, now],
        )?;
        tx.execute(
            "UPDATE plugin_commands SET revision=revision+1 WHERE operation_id=?1",
            [&op_id_str],
        )?;
        tx.commit()?;
        claim.revision += 1;
        claim.command_revision += 1;
        Ok((plugin.generation, plugin.package_hash))
    }
}

pub(super) fn uninstall_plugin_in_tx(
    app: &App<'_>,
    tx: &rusqlite::Connection,
    id: &str,
    revision: i64,
    operation: Option<uuid::Uuid>,
    remove_private_data: bool,
) -> Result<UninstalledPlugin, StoreError> {
    let p = super::config::current(app, id, revision)?;
    if !matches!(
        p.lifecycle,
        PluginLifecycle::InstalledDisabled | PluginLifecycle::Disabled
    ) || p.desired_enabled
    {
        return Err(PluginError::NotDrained.into());
    }
    if let Some(active) = p.active_operation_id {
        if operation != Some(active) {
            return Err(if operation.is_some() {
                PluginError::OperationActive(active).into()
            } else {
                PluginError::NotDrained.into()
            });
        }
    } else if operation.is_some() {
        return Err(PluginError::Conflict.into());
    }
    if super::operations::has_unresolved(app, id)? {
        return Err(PluginError::NotDrained.into());
    }
    let mut stmt = tx.prepare(&format!(
        "SELECT {} FROM plugin_task_bindings WHERE plugin_id=?1 ORDER BY binding_id",
        super::tasks::COLUMNS
    ))?;
    let removed_task_bindings = stmt
        .query_map([id], super::tasks::row)?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);

    let mut hstmt = tx.prepare("SELECT package_hash FROM plugin_versions WHERE plugin_id=?1")?;
    let mut candidates: std::collections::BTreeSet<String> = hstmt
        .query_map([id], |r| r.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    drop(hstmt);
    candidates.insert(p.package_hash);

    // The App transaction owns uninstall; Jobs cleanup is acknowledged
    // only after the exact binding's definition has been removed there.
    tx.execute(
        "INSERT INTO plugin_task_cleanup(binding_id)
         SELECT binding_id FROM plugin_task_bindings WHERE plugin_id=?1",
        [id],
    )?;
    for table in [
        "plugin_grants",
        "plugin_task_bindings",
        "plugin_configs",
        "plugin_ui_trust",
        "plugin_process_trust",
        "plugin_action_receipts",
        "plugin_versions",
    ] {
        tx.execute(&format!("DELETE FROM {table} WHERE plugin_id=?1"), [id])?;
    }
    if remove_private_data {
        for table in ["plugin_kv", "plugin_blobs", "plugin_quota"] {
            tx.execute(&format!("DELETE FROM {table} WHERE plugin_id=?1"), [id])?;
        }
        let plugin_scope = serde_json::to_string(&Some(id))?;
        for table in [
            "plugin_command_payloads",
            "plugin_operation_results",
            "plugin_schedule_bindings",
        ] {
            tx.execute(
                &format!(
                    "DELETE FROM {table} WHERE operation_id IN \
                     (SELECT operation_id FROM plugin_operations WHERE plugin_id=?1 OR plugin_scope=?2)"
                ),
                params![id, plugin_scope],
            )?;
        }
    }
    tx.execute(
        "UPDATE plugin_operations SET plugin_id=NULL WHERE plugin_id=?1",
        [id],
    )?;
    let floor_key = super::records::generation_floor_key(id);
    let prev_floor = super::records::load_generation_floor(app, id)?;
    let next_floor = prev_floor.max(p.generation.saturating_add(1));
    app.put_setting(&floor_key, &next_floor.to_string())?;
    tx.execute("DELETE FROM plugins WHERE plugin_id=?1", [id])?;

    let referenced = app.referenced_plugin_package_hashes()?;
    let unreferenced_package_hashes = candidates
        .into_iter()
        .filter(|h| !referenced.contains(h))
        .collect();
    Ok(UninstalledPlugin {
        plugin_id: id.into(),
        removed_task_bindings,
        unreferenced_package_hashes,
        private_data_removed: remove_private_data,
    })
}
impl Store {
    pub fn begin_plugin_lifecycle(
        &self,
        id: &str,
        revision: i64,
        operation: uuid::Uuid,
        enabled: bool,
    ) -> Result<PluginRecord, StoreError> {
        self.with_app(|app| app.begin_plugin_lifecycle(id, revision, operation, enabled))
    }
    pub fn finalize_plugin_lifecycle(
        &self,
        observed: &PluginLifecycleObservation,
    ) -> Result<PluginRecord, StoreError> {
        self.with_app(|app| app.finalize_plugin_lifecycle(observed))
    }
    pub fn begin_plugin_enable_checked(
        &self,
        id: &str,
        revision: i64,
        operation: uuid::Uuid,
    ) -> Result<PluginActivationSnapshot, StoreError> {
        self.with_app(|app| app.begin_plugin_enable_checked(id, revision, operation))
    }
    pub fn finalize_plugin_lifecycle_checked(
        &self,
        observed: &PluginLifecycleObservation,
        failure_reason: Option<&str>,
    ) -> Result<PluginRecord, StoreError> {
        self.with_app(|app| app.finalize_plugin_lifecycle_checked(observed, failure_reason))
    }
    pub fn list_active_development_plugins(&self) -> Result<Vec<PluginRecord>, StoreError> {
        self.with_app_read(|app| app.list_active_development_plugins())
    }
    pub fn uninstall_plugin(
        &self,
        id: &str,
        revision: i64,
        operation: Option<uuid::Uuid>,
        remove_private_data: bool,
    ) -> Result<UninstalledPlugin, StoreError> {
        self.with_app(|app| app.uninstall_plugin(id, revision, operation, remove_private_data))
    }
}
