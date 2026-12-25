use super::*;
use crate::{App, SiteObservation, Store, StoreError};
use domain::SiteId;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

// Before binding existed, admin requests could persist unrecognized JSON
// fields. A non-JSON marker distinguishes host-authored payloads at rollout
// without changing the App schema or trusting any legacy JSON field.
const INDEXER_SEARCH_PAYLOAD_V1: &[u8] = b"\0cm-indexer-search-v1\n";

pub fn encode_plugin_indexer_search_payload(
    payload: &serde_json::Value,
) -> Result<Vec<u8>, StoreError> {
    let mut bytes = INDEXER_SEARCH_PAYLOAD_V1.to_vec();
    serde_json::to_writer(&mut bytes, payload)?;
    Ok(bytes)
}

pub fn plugin_indexer_search_payload_json(payload: &[u8]) -> Option<&[u8]> {
    payload.strip_prefix(INDEXER_SEARCH_PAYLOAD_V1)
}

/// The authoritative site configuration selected by a host indexer.search command.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginIndexerSearchSiteBinding {
    pub site_id: SiteId,
    pub revision: i64,
    pub credential_epoch: String,
}

impl PluginIndexerSearchSiteBinding {
    pub fn from_observation(observed: &SiteObservation) -> Self {
        Self {
            site_id: observed.site().id,
            revision: observed.revision(),
            credential_epoch: observed.credential_epoch().storage_key().to_owned(),
        }
    }

    pub fn matches(&self, observed: &SiteObservation) -> bool {
        observed.site().enabled
            && self.site_id == observed.site().id
            && self.revision == observed.revision()
            && self.credential_epoch == observed.credential_epoch().storage_key()
    }
}

pub enum PluginIndexerSearchCache {
    Missing,
    WrongSubject,
    StaleGeneration,
    NotReady,
    Unsuccessful,
    SiteReadDenied,
    StaleSite,
    Ready(serde_json::Value),
}

/// Host-captured identity and revision of a plugin task binding at schedule command admission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScheduleBindingSnapshot {
    pub binding_id: Option<Uuid>,
    pub definition_revision: i64,
}

#[derive(Deserialize)]
struct ScheduleSetAdmissionPayload {
    task_id: String,
    expected_revision: Option<i64>,
}

#[derive(Deserialize)]
struct ScheduleDisableAdmissionPayload {
    handle: String,
    revision: i64,
}

/// Called inside the command admission transaction after idempotency replay.
/// Ignores any caller-supplied binding_id or host snapshot fields.
pub(super) fn bind_schedule_snapshot(
    app: &App<'_>,
    plugin_id: &str,
    kind: &str,
    payload: &[u8],
) -> Result<ScheduleBindingSnapshot, StoreError> {
    if kind == "schedule.disable" {
        let req: ScheduleDisableAdmissionPayload = serde_json::from_slice(payload)
            .map_err(|_| PluginError::Invalid("invalid schedule.disable payload"))?;
        if req.handle.trim().is_empty() || req.handle.len() > 256 {
            return Err(PluginError::Invalid("invalid schedule.disable payload").into());
        }
        let binding = match Uuid::parse_str(&req.handle) {
            Ok(id) => app.get_plugin_task_binding_by_id(id)?,
            Err(_) => app.get_plugin_task_binding(plugin_id, &req.handle)?,
        }
        .filter(|binding| binding.plugin_id == plugin_id)
        .ok_or(PluginError::NotFound)?;
        if binding.definition_revision != req.revision {
            return Err(PluginError::Conflict.into());
        }
        return Ok(ScheduleBindingSnapshot {
            binding_id: Some(binding.binding_id),
            definition_revision: binding.definition_revision,
        });
    }
    let req: ScheduleSetAdmissionPayload = serde_json::from_slice(payload)
        .map_err(|_| PluginError::Invalid("invalid schedule.set payload"))?;
    if req.task_id.trim().is_empty() || req.task_id.len() > 256 {
        return Err(PluginError::Invalid("invalid schedule.set payload").into());
    }
    let snapshot = match app.get_plugin_task_binding(plugin_id, &req.task_id)? {
        Some(binding) => ScheduleBindingSnapshot {
            binding_id: Some(binding.binding_id),
            definition_revision: binding.definition_revision,
        },
        None => ScheduleBindingSnapshot {
            binding_id: None,
            definition_revision: 0,
        },
    };
    if req
        .expected_revision
        .is_some_and(|rev| rev != snapshot.definition_revision)
    {
        return Err(PluginError::Conflict.into());
    }
    Ok(snapshot)
}

#[derive(Deserialize)]
struct SearchBindings {
    site_bindings: Vec<PluginIndexerSearchSiteBinding>,
}

fn load_indexer_search_bindings(
    app: &App<'_>,
    op_id: Uuid,
    scope: Option<&PluginSecurityScope>,
) -> Result<Option<Vec<PluginIndexerSearchSiteBinding>>, StoreError> {
    let Some(payload) = load_claim_payload(app.app, op_id, scope.cloned())? else {
        return Ok(None);
    };
    let Some(json) = plugin_indexer_search_payload_json(&payload.bytes) else {
        return Ok(None);
    };
    let Ok(SearchBindings { site_bindings }) = serde_json::from_slice(json) else {
        return Ok(None);
    };
    if site_bindings.is_empty() {
        return Ok(None);
    }
    Ok(Some(site_bindings))
}

/// Use only inside an existing App transaction. Legacy payloads without host
/// bindings are intentionally stale, never rebound to the current site.
pub(super) fn indexer_search_sites_current(
    app: &App<'_>,
    op_id: Uuid,
    scope: Option<&PluginSecurityScope>,
) -> Result<bool, StoreError> {
    let Some(site_bindings) = load_indexer_search_bindings(app, op_id, scope)? else {
        return Ok(false);
    };
    app.indexer_search_bindings_current(&site_bindings)
}

fn result(
    app: &App<'_>,
    subject: &PluginSubject,
    id: uuid::Uuid,
    binding: &super::authority::Binding,
) -> Result<Option<PluginScopedBytes>, StoreError> {
    let op = app
        .get_plugin_operation(subject, id)?
        .ok_or(PluginError::NotFound)?;
    if op.plugin_id.as_deref() != Some(binding.plugin_id.as_str()) {
        return Err(PluginError::Denied.into());
    }
    let bytes=app.app.query_row("SELECT result FROM plugin_operation_results WHERE operation_id=?1 AND security_scope=?2",params![id.to_string(),binding.scope.key()?],|r|r.get::<_,Vec<u8>>(0)).optional()?;
    Ok(bytes.map(|bytes| PluginScopedBytes {
        scope: binding.scope.clone(),
        bytes,
    }))
}

fn load_claim_payload(
    tx: &rusqlite::Connection,
    op_id: uuid::Uuid,
    scope: Option<PluginSecurityScope>,
) -> Result<Option<PluginScopedBytes>, StoreError> {
    let Some(scope) = scope else {
        return Ok(None);
    };
    tx.query_row(
        "SELECT payload FROM plugin_command_payloads WHERE operation_id=?1 AND security_scope=?2",
        params![op_id.to_string(), scope.key()?],
        |r| r.get::<_, Vec<u8>>(0),
    )
    .optional()?
    .map(|bytes| Ok(PluginScopedBytes { scope, bytes }))
    .transpose()
}

impl App<'_> {
    /// Called from admission's App write transaction to reject a change racing
    /// handle verification. The search itself never runs in this transaction.
    pub fn indexer_search_bindings_current(
        &self,
        bindings: &[PluginIndexerSearchSiteBinding],
    ) -> Result<bool, StoreError> {
        for binding in bindings {
            let observed = self.observe_site(binding.site_id)?;
            if !observed.as_ref().is_some_and(|obs| binding.matches(obs)) {
                return Ok(false);
            }
        }
        Ok(!bindings.is_empty())
    }

    pub fn get_plugin_schedule_binding_snapshot(
        &self,
        operation_id: Uuid,
    ) -> Result<Option<ScheduleBindingSnapshot>, StoreError> {
        let row: Option<(Option<String>, i64)> = self
            .app
            .query_row(
                "SELECT binding_id, definition_revision FROM plugin_schedule_bindings WHERE operation_id=?1",
                [operation_id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        row.map(|(binding_id, definition_revision)| {
            Ok(ScheduleBindingSnapshot {
                binding_id: binding_id.as_deref().map(Uuid::parse_str).transpose()?,
                definition_revision,
            })
        })
        .transpose()
    }

    /// Read the result only for the current owner, generation, command grants,
    /// and observed sites, all in the same App read snapshot. The raw command
    /// payload and its site bindings never leave this read.
    pub fn get_plugin_indexer_search_cache(
        &self,
        subject: &PluginSubject,
        plugin_id: &str,
        generation: i64,
        id: Uuid,
    ) -> Result<PluginIndexerSearchCache, StoreError> {
        use PluginIndexerSearchCache as Cache;
        let _tx = crate::read_tx(self.app)?;
        let Some(op) = super::operation_rows::get(self, id)?
            .filter(|op| op.kind == "indexer.search" && op.plugin_id.as_deref() == Some(plugin_id))
        else {
            return Ok(Cache::Missing);
        };
        if self.get_plugin_operation(subject, id)?.is_none() {
            return Ok(Cache::WrongSubject);
        }
        if op.generation != Some(generation)
            || !self.get_plugin(plugin_id)?.is_some_and(|p| {
                p.generation == generation
                    && p.lifecycle == PluginLifecycle::Enabled
                    && p.desired_enabled
            })
        {
            return Ok(Cache::StaleGeneration);
        }
        if !op.state.is_terminal() {
            return Ok(Cache::NotReady);
        }
        if op.state != PluginOperationState::Succeeded {
            return Ok(Cache::Unsuccessful);
        }

        let cmd = super::operation_rows::command(self, id)?;
        let Some(scope) = cmd.scope.as_ref().filter(|_| cmd.class == "runtime") else {
            return Ok(Cache::StaleSite);
        };
        let Some(site_bindings) = load_indexer_search_bindings(self, id, Some(scope))? else {
            return Ok(Cache::StaleSite);
        };
        let read_site_grants: Vec<PluginGrant> = self
            .get_plugin_grants(plugin_id)?
            .into_iter()
            .filter(|g| g.capability == "read:sites")
            .collect();
        if !site_bindings.iter().all(|b| {
            let target = PluginCommandTarget::Site(b.site_id);
            read_site_grants
                .iter()
                .any(|g| super::authority::grant_scope_covers_command_target(&g.scope, &target))
        }) {
            return Ok(Cache::SiteReadDenied);
        }
        if !self.indexer_search_bindings_current(&site_bindings)? {
            return Ok(Cache::StaleSite);
        }
        super::commands::validate_command(self, &op, &cmd)?;
        let bytes: Option<Vec<u8>> = self.app.query_row(
            "SELECT result FROM plugin_operation_results WHERE operation_id=?1 AND security_scope=?2",
            params![id.to_string(), scope.key()?],
            |r| r.get(0),
        ).optional()?;
        let Some(json) = bytes.and_then(|raw| serde_json::from_slice(&raw).ok()) else {
            return Ok(Cache::Unsuccessful);
        };
        Ok(Cache::Ready(json))
    }

    pub fn inspect_claimed_plugin_command(
        &self,
        claim: &PluginCommandClaim,
    ) -> Result<PluginClaimedCommand, StoreError> {
        let tx = crate::read_tx(self.app)?;
        let (operation, command) = super::commands::claimed(self, claim)?;
        let (subject_raw, canonical_method): (String, String) = tx.query_row(
            "SELECT subject, canonical_method FROM plugin_operations WHERE operation_id=?1",
            params![claim.operation_id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let subject: PluginSubject = serde_json::from_str(&subject_raw)?;
        let payload = load_claim_payload(&tx, claim.operation_id, command.scope)?;
        tx.commit()?;
        Ok(PluginClaimedCommand {
            operation,
            is_runtime: command.class == "runtime",
            subject,
            canonical_method,
            targets: command.targets,
            cause: command.cause,
            payload,
        })
    }
    pub fn plugin_command_payload_for_reconcile(
        &self,
        id: uuid::Uuid,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let tx = crate::read_tx(self.app)?;
        let command = super::operation_rows::command(self, id)?;
        let value = load_claim_payload(&tx, id, command.scope)?;
        tx.commit()?;
        Ok(value.map(|b| b.as_bytes().to_vec()))
    }
    pub fn plugin_command_payload(
        &self,
        claim: &PluginCommandClaim,
    ) -> Result<Option<PluginScopedBytes>, StoreError> {
        let tx = crate::read_tx(self.app)?;
        let (_, command) = super::commands::claimed(self, claim)?;
        let value = load_claim_payload(&tx, claim.operation_id, command.scope)?;
        tx.commit()?;
        Ok(value)
    }
    pub fn plugin_operation_result(
        &self,
        authority: &PluginStateAuthority,
        subject: &PluginSubject,
        id: uuid::Uuid,
    ) -> Result<Option<PluginScopedBytes>, StoreError> {
        let tx = crate::read_tx(self.app)?;
        let op = self
            .get_plugin_operation(subject, id)?
            .ok_or(PluginError::NotFound)?;
        let command = super::operation_rows::command(self, id)?;
        if command.class != "runtime" {
            return Err(PluginError::Denied.into());
        }
        super::command_authority::validate_targets(self, &authority.0, &op.kind, &command.targets)?;
        let value = result(self, subject, id, &authority.0)?;
        tx.commit()?;
        Ok(value)
    }
    /// Host Admin export only; never map to WIT or ordinary operation JSON.
    pub fn export_plugin_config_operation_result(
        &self,
        authority: &PluginConfigAuthority,
        subject: &PluginSubject,
        id: uuid::Uuid,
    ) -> Result<Option<PluginScopedBytes>, StoreError> {
        let tx = crate::read_tx(self.app)?;
        super::authority::validate_config(self, &authority.0)?;
        if super::operation_rows::command(self, id)?.class != "management" {
            return Err(PluginError::Denied.into());
        }
        let value = result(self, subject, id, &authority.0)?;
        tx.commit()?;
        Ok(value)
    }
}
impl Store {
    pub fn get_plugin_schedule_binding_snapshot(
        &self,
        operation_id: Uuid,
    ) -> Result<Option<ScheduleBindingSnapshot>, StoreError> {
        self.with_app_read(|app| app.get_plugin_schedule_binding_snapshot(operation_id))
    }

    pub fn get_plugin_indexer_search_cache(
        &self,
        subject: &PluginSubject,
        plugin_id: &str,
        generation: i64,
        id: Uuid,
    ) -> Result<PluginIndexerSearchCache, StoreError> {
        self.with_app_read(|app| {
            app.get_plugin_indexer_search_cache(subject, plugin_id, generation, id)
        })
    }

    pub fn inspect_claimed_plugin_command(
        &self,
        claim: &PluginCommandClaim,
    ) -> Result<PluginClaimedCommand, StoreError> {
        self.with_app_read(|app| app.inspect_claimed_plugin_command(claim))
    }
    pub fn plugin_command_payload_for_reconcile(
        &self,
        id: uuid::Uuid,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        self.with_app_read(|app| app.plugin_command_payload_for_reconcile(id))
    }
    pub fn plugin_command_payload(
        &self,
        claim: &PluginCommandClaim,
    ) -> Result<Option<PluginScopedBytes>, StoreError> {
        self.with_app_read(|app| app.plugin_command_payload(claim))
    }
    pub fn plugin_operation_result(
        &self,
        a: &PluginStateAuthority,
        subject: &PluginSubject,
        id: uuid::Uuid,
    ) -> Result<Option<PluginScopedBytes>, StoreError> {
        self.with_app_read(|app| app.plugin_operation_result(a, subject, id))
    }
    pub fn export_plugin_config_operation_result(
        &self,
        a: &PluginConfigAuthority,
        subject: &PluginSubject,
        id: uuid::Uuid,
    ) -> Result<Option<PluginScopedBytes>, StoreError> {
        self.with_app_read(|app| app.export_plugin_config_operation_result(a, subject, id))
    }
}
