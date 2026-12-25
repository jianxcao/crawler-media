use rusqlite::{Connection, params};

use super::super::types::*;
use super::super::{normalize_opt_hash_loose, validate_non_empty};
use super::fetch_operation_by_id;
use crate::plugins::PluginError;
use crate::{Store, StoreError};

fn validate_reconcile_input(input: &ReconcileDownloadOperationInput) -> Result<(), StoreError> {
    validate_non_empty(&input.operation_id, "operation_id must not be empty")?;
    if !matches!(
        input.resolved_state,
        DownloadOperationState::Submitted
            | DownloadOperationState::Rejected
            | DownloadOperationState::Failed
    ) {
        return Err(
            PluginError::Invalid("resolved_state must be submitted, rejected, or failed").into(),
        );
    }
    Ok(())
}

fn validate_qbit_reuse_receipt(
    existing: &DownloadOperationRecord,
    input: &ReconcileDownloadOperationInput,
    norm_hash: Option<&str>,
    qbit_reused_owner: Option<&str>,
) -> Result<(), StoreError> {
    if let Some(tag) = qbit_reused_owner
        && (existing.state != DownloadOperationState::Submitting
            || input.resolved_state != DownloadOperationState::Submitted
            || input.outcome_code.as_deref() != Some("existing_owned")
            || existing.subscribe_id.is_none()
            || !input.settle_subscribe_pending
            || input.ownership.is_some()
            || norm_hash.is_none()
            || norm_hash != existing.info_hash.as_deref()
            || !existing
                .endpoint_fingerprint
                .as_deref()
                .is_some_and(|ep| ep.starts_with("qbittorrent|"))
            || tag == existing.ownership_tag
            || !tag.strip_prefix("cm-op:").is_some_and(|id| !id.is_empty()))
    {
        return Err(PluginError::Invalid("invalid qBittorrent reuse receipt").into());
    }
    Ok(())
}

fn apply_reconcile_update_in_tx(
    tx: &Connection,
    input: &ReconcileDownloadOperationInput,
    norm_hash: Option<&str>,
    submitted_at: Option<i64>,
    qbit_reused_owner: Option<&str>,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE download_operations
         SET state = ?3,
             info_hash = COALESCE(?4, info_hash),
             session_id = COALESCE(?9, session_id),
             task_instance_id = COALESCE(?10, task_instance_id),
             admit_receipt_json = CASE WHEN ?11 IS NULL THEN admit_receipt_json
                 ELSE json_set(COALESCE(admit_receipt_json, '{}'), '$.qbit_reused_owner_v1', ?11)
             END,
             outcome_code = COALESCE(?5, outcome_code),
             error_message = COALESCE(?6, error_message),
             submitted_at = ?7,
             reconciled_at = ?8,
             revision = revision + 1,
             updated_at = ?8
         WHERE operation_id = ?1 AND revision = ?2",
        params![
            input.operation_id,
            input.expected_revision,
            input.resolved_state.as_str(),
            norm_hash,
            input.outcome_code,
            input.error_message,
            submitted_at,
            input.now_utc,
            input.session_id,
            input.task_instance_id,
            qbit_reused_owner,
        ],
    )?;
    Ok(())
}

fn settle_reconcile_side_effects_in_tx(
    tx: &Connection,
    existing: &DownloadOperationRecord,
    input: &ReconcileDownloadOperationInput,
    norm_hash: Option<&str>,
    submitted_at: Option<i64>,
    outbox: Option<&crate::plugin_events::EmitOutboxEventInput>,
) -> Result<(), StoreError> {
    if let Some(ownership) = &input.ownership {
        super::super::ownership::upsert_ownership_in_tx(tx, ownership)?;
    }
    if input.settle_subscribe_pending
        && let Some(sub_id) = existing.subscribe_id
    {
        let eff_hash = norm_hash.or(existing.info_hash.as_deref());
        let eff_ts = submitted_at
            .filter(|&t| t > 0)
            .unwrap_or_else(|| input.now_utc.max(1));
        super::super::pending_settlement::settle_pending_for_operation_in_tx(
            tx,
            sub_id,
            existing,
            input.resolved_state,
            input.outcome_code.as_deref(),
            existing.downloader_id,
            eff_hash,
            eff_ts,
        )?;
    }
    super::super::boost::reconcile_reservation_in_tx(
        tx,
        &input.operation_id,
        input.resolved_state,
        input.boost_task_fact.as_ref(),
        input.now_utc,
    )?;
    if let Some(ev) = outbox {
        crate::plugin_events::emit_outbox_event_in_tx(tx, ev)?;
    }
    Ok(())
}

pub(super) fn reconcile_download_operation_with_qbit_reuse(
    store: &Store,
    input: &ReconcileDownloadOperationInput,
    outbox: Option<&crate::plugin_events::EmitOutboxEventInput>,
    qbit_reused_owner: Option<&str>,
) -> Result<DownloadOperationRecord, StoreError> {
    validate_reconcile_input(input)?;
    store.with_writer(crate::Db::Subscribe, |conn| {
        let tx = crate::write_tx(conn)?;
        let existing =
            fetch_operation_by_id(&tx, &input.operation_id)?.ok_or(PluginError::NotFound)?;
        if !matches!(
            existing.state,
            DownloadOperationState::Submitting | DownloadOperationState::Unknown
        ) {
            return Err(PluginError::Conflict.into());
        }
        if existing.revision != input.expected_revision {
            return Err(PluginError::Conflict.into());
        }
        let submitted_at = if input.resolved_state == DownloadOperationState::Submitted {
            Some(existing.submitted_at.unwrap_or(input.now_utc))
        } else {
            existing.submitted_at
        };
        let norm_hash = normalize_opt_hash_loose(input.info_hash.as_deref());
        validate_qbit_reuse_receipt(&existing, input, norm_hash.as_deref(), qbit_reused_owner)?;
        apply_reconcile_update_in_tx(
            &tx,
            input,
            norm_hash.as_deref(),
            submitted_at,
            qbit_reused_owner,
        )?;
        settle_reconcile_side_effects_in_tx(
            &tx,
            &existing,
            input,
            norm_hash.as_deref(),
            submitted_at,
            outbox,
        )?;
        let updated =
            fetch_operation_by_id(&tx, &input.operation_id)?.ok_or(PluginError::NotFound)?;
        tx.commit()?;
        Ok(updated)
    })
}
