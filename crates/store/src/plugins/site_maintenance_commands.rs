//! Host-only Site command admission and per-attempt evidence.
use domain::SiteId;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    PluginClaimedCommand, PluginCommandClaim, PluginEffectObservation, PluginError,
    PluginGrantScope, PluginLifecycle, PluginOperation, PluginOperationState, PluginPendingCommand,
    operation_rows,
};
use crate::{
    App, ClaimSiteMaintenanceReceipt, SiteMaintenanceAction, SiteMaintenanceClaimResult,
    SiteMaintenanceReceipt, SiteMaintenanceState, Store, StoreError,
};

const HOST_SITE_COMMAND: &[u8] = b"\x00cm-site-maintenance-v1\n";

pub fn is_site_maintenance_command_kind(kind: &str) -> bool {
    matches!(
        kind,
        "site.maintenance" | "site.check-in" | "site.verify-session"
    )
}

#[derive(Deserialize)]
struct SiteCommandPayload {
    site_id: SiteId,
    action: Option<String>,
    provider_id: Option<String>,
    expected_site_revision: Option<i64>,
    expected_credential_epoch: Option<String>,
}

fn parse_payload(payload: &[u8]) -> Result<SiteCommandPayload, PluginError> {
    serde_json::from_slice(payload)
        .map_err(|_| PluginError::Invalid("invalid Site maintenance payload"))
}

fn covers_site(targets: &[PluginGrantScope], site_id: SiteId) -> bool {
    let site_key = PluginGrantScope::Site(site_id).target_key();
    targets
        .iter()
        .any(|target| *target == PluginGrantScope::Global || target.target_key() == site_key)
}

/// Called within command acceptance, after existing idempotency lookup and
/// before inserting any new operation. Client preconditions only narrow it.
pub(super) fn bind_site_command_payload(
    app: &App<'_>,
    targets: &[PluginGrantScope],
    payload: &[u8],
) -> Result<Vec<u8>, StoreError> {
    let requested = parse_payload(payload)?;
    if !covers_site(targets, requested.site_id) {
        return Err(PluginError::Denied.into());
    }
    let observed = app
        .observe_site(requested.site_id)?
        .ok_or(PluginError::NotFound)?;
    let epoch = observed.credential_epoch().storage_key();
    if requested
        .expected_site_revision
        .is_some_and(|revision| revision != observed.revision())
        || requested
            .expected_credential_epoch
            .as_deref()
            .is_some_and(|value| value != epoch)
    {
        return Err(PluginError::Conflict.into());
    }
    let mut json: serde_json::Value = serde_json::from_slice(payload)?;
    let obj = json
        .as_object_mut()
        .ok_or_else(|| PluginError::Invalid("Site maintenance payload must be an object"))?;
    obj.insert("expected_site_revision".into(), observed.revision().into());
    obj.insert("expected_credential_epoch".into(), epoch.into());
    let mut bytes = HOST_SITE_COMMAND.to_vec();
    serde_json::to_writer(&mut bytes, &json)?;
    if bytes.len() > 1_048_576 {
        return Err(PluginError::Invalid("Site maintenance payload too large").into());
    }
    Ok(bytes)
}

impl PluginClaimedCommand {
    pub fn bound_site_maintenance_payload(&self) -> Option<&[u8]> {
        if !self.is_runtime || !is_site_maintenance_command_kind(&self.operation.kind) {
            return None;
        }
        // Only the host can write this envelope. Raw caller JSON with fields
        // that happen to match a later observation is not proof of admission.
        self.payload
            .as_ref()?
            .as_bytes()
            .strip_prefix(HOST_SITE_COMMAND)
    }
}

// The host already persists operation intents in the app.db settings namespace.
// Keep both directions in the same transaction as the receipt. Only pending
// transitions use the reverse key: the business window can reuse a receipt ID.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct MaintenanceCommandOrigin {
    operation_id: Uuid,
    attempt: i64,
    generation: i64,
}

fn evidence_key(id: Uuid, attempt: i64) -> String {
    format!("plugin.op.site_maintenance.v1.{id}.{attempt}")
}

fn transition_key(id: &str, revision: i64) -> String {
    format!("plugin.op.site_receipt.v1.{id}.{revision}")
}

#[derive(Serialize, Deserialize)]
struct SiteReceiptEvidence {
    origin: MaintenanceCommandOrigin,
    site_id: SiteId,
    action: SiteMaintenanceAction,
    login: bool,
    receipt_id: String,
    claimed_revision: i64,
    revision: i64,
    plugin_id: String,
    provider_id: String,
    provider_generation: i64,
    credential_epoch: String,
    deduplicated: bool,
    state: SiteMaintenanceState,
    updated_at: i64,
}

impl SiteReceiptEvidence {
    fn new(
        origin: MaintenanceCommandOrigin,
        receipt: &SiteMaintenanceReceipt,
        login: bool,
        deduplicated: bool,
    ) -> Self {
        Self {
            origin,
            site_id: receipt.site_id,
            action: receipt.action,
            login,
            receipt_id: receipt.receipt_id.clone(),
            claimed_revision: receipt.revision,
            revision: receipt.revision,
            plugin_id: receipt.plugin_id.clone(),
            provider_id: receipt.provider_id.clone(),
            provider_generation: receipt.generation,
            credential_epoch: receipt.credential_epoch.clone(),
            deduplicated,
            state: receipt.state,
            updated_at: receipt.updated_at,
        }
    }

    fn save(&self, app: &App<'_>) -> Result<(), StoreError> {
        let key = evidence_key(self.origin.operation_id, self.origin.attempt);
        app.put_setting(&key, &serde_json::to_string(self)?)?;
        if matches!(
            self.state,
            SiteMaintenanceState::Pending | SiteMaintenanceState::Unknown
        ) {
            let reverse = transition_key(&self.receipt_id, self.revision);
            if app.get_setting(&reverse)?.is_some() {
                return Err(PluginError::Conflict.into());
            }
            app.put_setting(&reverse, &serde_json::to_string(&self.origin)?)?;
        }
        Ok(())
    }

    fn matches_transition(&self, receipt: &SiteMaintenanceReceipt, revision: i64) -> bool {
        !self.deduplicated
            && self.receipt_id == receipt.receipt_id
            && self.revision == revision
            && revision.checked_add(1) == Some(receipt.revision)
            && self.site_id == receipt.site_id
            && self.action == receipt.action
            && self.plugin_id == receipt.plugin_id
            && self.provider_id == receipt.provider_id
            && self.provider_generation == receipt.generation
            && self.credential_epoch == receipt.credential_epoch
            && match self.state {
                SiteMaintenanceState::Pending => self.claimed_revision == revision,
                SiteMaintenanceState::Unknown => {
                    self.claimed_revision.checked_add(1) == Some(revision)
                }
                _ => false,
            }
    }

    fn result(&self) -> Result<Vec<u8>, StoreError> {
        let mut result = serde_json::json!({
            "receipt_id": self.receipt_id,
            "action": self.action.as_str(),
            "state": self.state.as_str(),
            "deduplicated": self.deduplicated,
        });
        if self.login {
            result["site_id"] = self.site_id.to_string().into();
            result["action"] = "login".into();
            result["ok"] = true.into();
        }
        Ok(serde_json::to_vec(&result)?)
    }
}

fn evidence(
    app: &App<'_>,
    id: Uuid,
    attempt: i64,
) -> Result<Option<SiteReceiptEvidence>, StoreError> {
    let raw = app.get_setting(&evidence_key(id, attempt))?;
    Ok(raw.as_deref().map(serde_json::from_str).transpose()?)
}

pub(crate) fn record_site_receipt_transition(
    app: &App<'_>,
    receipt: &SiteMaintenanceReceipt,
    previous_revision: i64,
) -> Result<(), StoreError> {
    let reverse = transition_key(&receipt.receipt_id, previous_revision);
    let Some(raw) = app.get_setting(&reverse)? else {
        return Ok(()); // Scheduled / foreground action, or already reconciled.
    };
    let origin: MaintenanceCommandOrigin = serde_json::from_str(&raw)?;
    let mut proof =
        evidence(app, origin.operation_id, origin.attempt)?.ok_or(PluginError::Conflict)?;
    if proof.origin != origin || !proof.matches_transition(receipt, previous_revision) {
        return Err(PluginError::Conflict.into());
    }
    app.delete_setting(&reverse)?;
    proof.revision = receipt.revision;
    proof.state = receipt.state;
    proof.updated_at = receipt.updated_at;
    proof.save(app)
}

pub(super) fn clear_site_evidence(app: &App<'_>, id: Uuid, attempt: i64) -> Result<(), StoreError> {
    let Some(proof) = evidence(app, id, attempt)? else {
        return Ok(());
    };
    if matches!(
        proof.state,
        SiteMaintenanceState::Pending | SiteMaintenanceState::Unknown
    ) {
        let reverse = transition_key(&proof.receipt_id, proof.revision);
        if app.get_setting(&reverse)? == Some(serde_json::to_string(&proof.origin)?) {
            app.delete_setting(&reverse)?;
        }
    }
    app.delete_setting(&evidence_key(id, attempt))?;
    Ok(())
}

fn validate_receipt_target(
    app: &App<'_>,
    cmd: &PluginClaimedCommand,
    input: &ClaimSiteMaintenanceReceipt,
) -> Result<bool, StoreError> {
    let payload = cmd
        .bound_site_maintenance_payload()
        .ok_or(PluginError::StaleAuthority)?;
    let bound = parse_payload(payload)?;
    let action = match cmd.operation.kind.as_str() {
        "site.check-in" => "check-in",
        "site.verify-session" => "verify-session",
        _ => bound.action.as_deref().unwrap_or("check-in"),
    };
    let expected_action = match action {
        "check-in" | "checkin" => SiteMaintenanceAction::CheckIn,
        "verify" | "verify-session" | "login" => SiteMaintenanceAction::VerifySession,
        _ => return Err(PluginError::StaleAuthority.into()),
    };
    let site = app
        .observe_site(bound.site_id)?
        .ok_or(PluginError::StaleAuthority)?;
    let epoch = site.credential_epoch().storage_key();
    if input.site_id != bound.site_id
        || input.action != expected_action
        || !covers_site(&cmd.targets, bound.site_id)
        || bound.provider_id.is_some_and(|id| id != input.provider_id)
        || !site.site().enabled
        || bound.expected_site_revision != Some(site.revision())
        || bound.expected_credential_epoch.as_deref() != Some(epoch)
        || input.credential_epoch != epoch
    {
        return Err(PluginError::StaleAuthority.into());
    }
    Ok(action == "login")
}

enum SiteSettlement {
    Completed(SiteReceiptEvidence),
    Failed,
    Unconfirmed,
}

impl App<'_> {
    fn claim_site_maintenance_for_command(
        &self,
        input: &ClaimSiteMaintenanceReceipt,
        claim: &PluginCommandClaim,
    ) -> Result<SiteMaintenanceClaimResult, StoreError> {
        let tx = crate::write_tx(self.app)?;
        let command = self.inspect_claimed_plugin_command(claim)?;
        let login = validate_receipt_target(self, &command, input)?;
        let origin = MaintenanceCommandOrigin {
            operation_id: claim.operation_id(),
            attempt: claim.attempt(),
            generation: claim.generation().ok_or(PluginError::StaleAuthority)?,
        };
        if self
            .get_setting(&evidence_key(origin.operation_id, origin.attempt))?
            .is_some()
        {
            return Err(PluginError::Conflict.into());
        }

        let result = self.claim_site_maintenance_receipt(input)?;
        let proof = match &result {
            SiteMaintenanceClaimResult::Claimed(receipt) => {
                Some(SiteReceiptEvidence::new(origin, receipt, login, false))
            }
            SiteMaintenanceClaimResult::AlreadyCompleted(receipt) => {
                Some(SiteReceiptEvidence::new(origin, receipt, login, true))
            }
            SiteMaintenanceClaimResult::BlockedUnknown(_)
            | SiteMaintenanceClaimResult::InFlight(_) => None,
        };
        if let Some(proof) = proof {
            proof.save(self)?;
        }
        tx.commit()?;
        Ok(result)
    }

    fn site_settlement(
        &self,
        pending: &PluginPendingCommand,
        now: i64,
    ) -> Result<Option<SiteSettlement>, StoreError> {
        const GRACE_SECS: i64 = 60;
        let op = &pending.operation;
        let proof = evidence(self, op.operation_id, pending.attempt)?;
        let mut since = op.updated_at;
        let mut unknown = false;
        if let Some(proof) = proof {
            if proof.origin.operation_id != op.operation_id
                || proof.origin.attempt != pending.attempt
                || Some(proof.origin.generation) != op.generation
                || !covers_site(&pending.targets, proof.site_id)
            {
                return Err(
                    PluginError::Invalid("inconsistent Site command receipt association").into(),
                );
            }
            match proof.state {
                SiteMaintenanceState::Completed => {
                    return Ok(Some(SiteSettlement::Completed(proof)));
                }
                SiteMaintenanceState::Failed => return Ok(Some(SiteSettlement::Failed)),
                SiteMaintenanceState::Unknown => {
                    // Only an extant Unknown revision can still be resolved
                    // by an admin. A reused verification row or deleted Site
                    // must neither lend us a result nor block us forever.
                    unknown = self.app.query_row(
                        "SELECT EXISTS(SELECT 1 FROM site_maintenance_receipts
                         WHERE receipt_id=?1 AND revision=?2 AND state='unknown')",
                        params![proof.receipt_id, proof.revision],
                        |row| row.get(0),
                    )?;
                    since = proof.updated_at;
                }
                SiteMaintenanceState::Pending => since = proof.updated_at,
            }
        }
        // Live recovery can only finish a Running claim from an exact
        // terminal receipt above. Timeouts cannot take ownership of a worker.
        if op.state == PluginOperationState::Running {
            return Ok(None);
        }
        // A volatile request could have been sent without a durable response.
        // Never infer success or dispatch again to fill this gap.
        let draining = match op.plugin_id.as_deref() {
            Some(pid) => self
                .get_plugin(pid)?
                .is_some_and(|p| p.lifecycle == PluginLifecycle::Draining),
            None => false,
        };
        if draining || (!unknown && now.saturating_sub(since) >= GRACE_SECS) {
            return Ok(Some(SiteSettlement::Unconfirmed));
        }
        Ok(None)
    }

    fn reconcile_site_maintenance_command(
        &self,
        observed: &PluginPendingCommand,
        now: i64,
    ) -> Result<Option<PluginOperation>, StoreError> {
        let tx = crate::write_tx(self.app)?;
        let id = observed.operation.operation_id;
        let op = operation_rows::get(self, id)?.ok_or(PluginError::NotFound)?;
        let cmd = operation_rows::command(self, id)?;
        if op != observed.operation
            || op.revision == i64::MAX
            || cmd.revision != observed.command_revision
            || cmd.attempt != observed.attempt
            || cmd.authority_generation != op.generation
            || cmd.targets != observed.targets
        {
            return Err(PluginError::Conflict.into());
        }
        let uncertain = op.state == PluginOperationState::Unknown
            && cmd.effect == PluginEffectObservation::Unknown;
        let confirmed = cmd.effect == PluginEffectObservation::Confirmed
            && matches!(
                op.state,
                PluginOperationState::Waiting
                    | PluginOperationState::Blocked
                    | PluginOperationState::Deferred
            );
        let running = op.state == PluginOperationState::Running
            && cmd.effect == PluginEffectObservation::NoEffect
            && cmd.nonce.is_some();
        let interrupted = cmd.nonce.is_none() && (uncertain || confirmed);
        if cmd.class != "runtime"
            || !is_site_maintenance_command_kind(&op.kind)
            || !(running || interrupted)
        {
            return Ok(None);
        }
        let scope = cmd.scope.as_ref().ok_or(PluginError::Denied)?;
        let Some(settlement) = self.site_settlement(observed, now)? else {
            return Ok(None);
        };
        let state = if let SiteSettlement::Completed(proof) = &settlement {
            match scope.validate(self, false) {
                Ok(()) => {
                    tx.execute(
                        "INSERT INTO plugin_operation_results (operation_id, security_scope, result)
                         VALUES (?1,?2,?3) ON CONFLICT(operation_id) DO UPDATE
                         SET security_scope=excluded.security_scope,result=excluded.result",
                        params![id.to_string(),scope.key()?,proof.result()?],
                    )?;
                }
                // Settle the actual effect without resurrecting retired scope data.
                Err(StoreError::Plugin(PluginError::StaleAuthority)) => (),
                Err(error) => return Err(error),
            }
            PluginOperationState::Succeeded
        } else {
            PluginOperationState::Failed
        };
        let settled = super::reconciliation::update(self, id, state, "reconciled", "confirmed")?;
        clear_site_evidence(self, id, cmd.attempt)?;
        tx.commit()?;
        if matches!(settlement, SiteSettlement::Unconfirmed) {
            tracing::info!(operation_id = %id, attempt = cmd.attempt,
                "reconciled-unconfirmed: closing unconfirmed Site maintenance operation as Failed");
        }
        Ok(Some(settled))
    }
}

impl Store {
    pub fn claim_site_maintenance_for_command(
        &self,
        input: &ClaimSiteMaintenanceReceipt,
        claim: &PluginCommandClaim,
    ) -> Result<SiteMaintenanceClaimResult, StoreError> {
        self.with_app(|app| app.claim_site_maintenance_for_command(input, claim))
    }

    pub fn reconcile_site_maintenance_command(
        &self,
        observed: &PluginPendingCommand,
        now: i64,
    ) -> Result<Option<PluginOperation>, StoreError> {
        // Waiting for an unresolved receipt must not monopolize the writer.
        if self
            .with_app_read(|app| app.site_settlement(observed, now))?
            .is_none()
        {
            return Ok(None);
        }
        self.with_app(|app| app.reconcile_site_maintenance_command(observed, now))
    }
}
