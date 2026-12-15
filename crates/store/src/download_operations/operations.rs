use rusqlite::{Connection, OptionalExtension, params};

use super::pending_settlement::{
    seed_submitting_pending_in_tx, settle_pending_for_operation_in_tx,
};
use super::types::*;
use super::{normalize_opt_hash_loose, parse_opt_id, parse_ts_id_cursor, validate_non_empty};
use crate::plugins::{PluginError, PluginPage, paging};
use crate::{Store, StoreError};

pub(super) const OP_COLS: &str = "operation_id, idempotency_key, source_kind, subscribe_id, plugin_id, subject, cause_id, site_id, downloader_id, endpoint_fingerprint, session_id, task_instance_id, submit_tags_json, requested_paused, enclosure, ownership_tag, info_hash, bytes_digest, verified_bytes, request_digest, state, outcome_code, error_message, revision, created_at, updated_at, submitted_at, reconciled_at, admit_receipt_json, attempt, downloader_retired_at";

pub(super) fn serialize_submit_tags(tags: Option<&[String]>) -> Result<Option<String>, StoreError> {
    match tags {
        None => Ok(None),
        Some(list) => serde_json::to_string(list)
            .map(Some)
            .map_err(|_| PluginError::Invalid("invalid submit_tags json").into()),
    }
}

pub(super) fn map_operation(row: &rusqlite::Row<'_>) -> rusqlite::Result<DownloadOperationRecord> {
    let state_raw: String = row.get(20)?;
    let state = state_raw
        .parse()
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    let submit_tags_raw: Option<String> = row.get(12)?;
    let submit_tags: Vec<String> = match submit_tags_raw {
        Some(raw) => serde_json::from_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?,
        None => Vec::new(),
    };
    let requested_paused_raw: Option<i64> = row.get(13)?;
    Ok(DownloadOperationRecord {
        operation_id: row.get(0)?,
        idempotency_key: row.get(1)?,
        attempt: row.get(29)?,
        source_kind: row.get(2)?,
        subscribe_id: parse_opt_id(row.get(3)?)?,
        plugin_id: row.get(4)?,
        subject: row.get(5)?,
        cause_id: row.get(6)?,
        site_id: parse_opt_id(row.get(7)?)?,
        downloader_id: parse_opt_id(row.get(8)?)?,
        endpoint_fingerprint: row.get(9)?,
        session_id: row.get(10)?,
        task_instance_id: row.get(11)?,
        submit_tags,
        requested_paused: requested_paused_raw.map(|v| v != 0),
        enclosure: row.get(14)?,
        ownership_tag: row.get(15)?,
        info_hash: row.get(16)?,
        bytes_digest: row.get(17)?,
        verified_bytes: row.get(18)?,
        request_digest: row.get(19)?,
        state,
        outcome_code: row.get(21)?,
        error_message: row.get(22)?,
        revision: row.get(23)?,
        created_at: row.get(24)?,
        updated_at: row.get(25)?,
        submitted_at: row.get(26)?,
        reconciled_at: row.get(27)?,
        downloader_retired_at: row.get(30)?,
        admit_receipt_json: row.get(28)?,
    })
}

pub(crate) fn fetch_operation_by_id(
    conn: &Connection,
    operation_id: &str,
) -> Result<Option<DownloadOperationRecord>, StoreError> {
    conn.query_row(
        &format!("SELECT {OP_COLS} FROM download_operations WHERE operation_id = ?1"),
        params![operation_id],
        map_operation,
    )
    .optional()
    .map_err(Into::into)
}

fn fetch_latest_by_idempotency(
    conn: &Connection,
    subject: &str,
    idempotency_key: &str,
) -> Result<Option<DownloadOperationRecord>, StoreError> {
    conn.query_row(
        &format!(
            "SELECT {OP_COLS} FROM download_operations
             WHERE subject = ?1 AND idempotency_key = ?2
             ORDER BY attempt DESC
             LIMIT 1"
        ),
        params![subject, idempotency_key],
        map_operation,
    )
    .optional()
    .map_err(Into::into)
}

fn operation_ownership_is_deleted_in_tx(
    tx: &Connection,
    op: &DownloadOperationRecord,
) -> Result<bool, StoreError> {
    let Some(dl_id) = op.downloader_id else {
        return Ok(false);
    };
    let deleted: bool = tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM download_ownership
             WHERE downloader_id = ?1
               AND ownership_tag = ?2
               AND operation_id = ?3
               AND ownership_state = 'deleted'
         )",
        params![dl_id.to_string(), op.ownership_tag, op.operation_id],
        |row| row.get(0),
    )?;
    Ok(deleted)
}

fn validate_accept_input(input: &AcceptDownloadOperationInput) -> Result<(), StoreError> {
    validate_non_empty(&input.operation_id, "operation_id must not be empty")?;
    validate_non_empty(&input.idempotency_key, "idempotency_key must not be empty")?;
    validate_non_empty(&input.source_kind, "source_kind must not be empty")?;
    validate_non_empty(&input.subject, "subject must not be empty")?;
    validate_non_empty(&input.cause_id, "cause_id must not be empty")?;
    validate_non_empty(&input.enclosure, "enclosure must not be empty")?;
    validate_non_empty(&input.ownership_tag, "ownership_tag must not be empty")?;
    validate_non_empty(&input.request_digest, "request_digest must not be empty")?;
    if input.verified_bytes.is_some_and(|v| v < 0) {
        return Err(PluginError::Invalid("verified_bytes must be >= 0").into());
    }
    Ok(())
}

fn insert_intent_operation(
    tx: &Connection,
    input: &AcceptDownloadOperationInput,
    attempt: i64,
    admit_receipt_json: Option<&str>,
) -> Result<DownloadOperationRecord, StoreError> {
    let norm_hash = normalize_opt_hash_loose(input.info_hash.as_deref());
    tx.execute(
        "INSERT INTO download_operations (
            operation_id, idempotency_key, attempt, source_kind, subscribe_id, plugin_id,
            subject, cause_id, site_id, downloader_id, endpoint_fingerprint,
            enclosure, ownership_tag, info_hash, bytes_digest, verified_bytes,
            request_digest, state, outcome_code, error_message,
            revision, created_at, updated_at, submitted_at, reconciled_at,
            admit_receipt_json
         ) VALUES (
            ?1, ?2, ?19, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
            ?16, 'intent', NULL, NULL, 1, ?17, ?17, NULL, NULL, ?18
         )",
        params![
            input.operation_id,
            input.idempotency_key,
            input.source_kind,
            input.subscribe_id.map(|id| id.to_string()),
            input.plugin_id,
            input.subject,
            input.cause_id,
            input.site_id.map(|id| id.to_string()),
            input.downloader_id.map(|id| id.to_string()),
            input.endpoint_fingerprint,
            input.enclosure,
            input.ownership_tag,
            norm_hash,
            input.bytes_digest,
            input.verified_bytes,
            input.request_digest,
            input.now_utc,
            admit_receipt_json,
            attempt,
        ],
    )?;
    fetch_operation_by_id(tx, &input.operation_id)?.ok_or_else(|| PluginError::NotFound.into())
}

impl Store {
    fn accept_download_operation_inner(
        &self,
        input: &AcceptDownloadOperationInput,
        retry_failed_or_deferred: bool,
        retry_after_operation_id: Option<&str>,
        admit_receipt_json: Option<&str>,
    ) -> Result<AcceptedDownloadOperation, StoreError> {
        validate_accept_input(input)?;
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let next_attempt = if let Some(existing) =
                fetch_latest_by_idempotency(&tx, &input.subject, &input.idempotency_key)?
            {
                if existing.request_digest != input.request_digest {
                    return Err(PluginError::IdempotencyConflict.into());
                }
                let can_retry_failed_or_deferred = retry_failed_or_deferred
                    && matches!(
                        existing.state,
                        DownloadOperationState::Failed | DownloadOperationState::Deferred
                    );
                let can_retry_rolled_back = retry_failed_or_deferred
                    && retry_after_operation_id == Some(existing.operation_id.as_str())
                    && existing.state == DownloadOperationState::Submitted
                    && existing.downloader_retired_at.is_none()
                    && operation_ownership_is_deleted_in_tx(&tx, &existing)?;
                if can_retry_failed_or_deferred || can_retry_rolled_back {
                    existing
                        .attempt
                        .checked_add(1)
                        .ok_or(PluginError::Invalid("download operation attempt overflow"))?
                } else {
                    tx.commit()?;
                    return Ok(AcceptedDownloadOperation {
                        operation: existing,
                        replayed: true,
                    });
                }
            } else {
                0
            };
            let created = insert_intent_operation(&tx, input, next_attempt, admit_receipt_json)?;
            tx.commit()?;
            Ok(AcceptedDownloadOperation {
                operation: created,
                replayed: false,
            })
        })
    }

    pub fn accept_download_operation(
        &self,
        input: &AcceptDownloadOperationInput,
    ) -> Result<AcceptedDownloadOperation, StoreError> {
        self.accept_download_operation_inner(input, false, None, None)
    }

    pub fn accept_or_retry_download_operation(
        &self,
        input: &AcceptDownloadOperationInput,
    ) -> Result<AcceptedDownloadOperation, StoreError> {
        self.accept_download_operation_inner(input, true, None, None)
    }

    pub fn accept_or_retry_download_operation_after(
        &self,
        input: &AcceptDownloadOperationInput,
        retry_after_operation_id: Option<&str>,
        admit_receipt_json: Option<&str>,
    ) -> Result<AcceptedDownloadOperation, StoreError> {
        self.accept_download_operation_inner(
            input,
            true,
            retry_after_operation_id,
            admit_receipt_json,
        )
    }

    pub fn get_download_operation(
        &self,
        operation_id: &str,
    ) -> Result<Option<DownloadOperationRecord>, StoreError> {
        validate_non_empty(operation_id, "operation_id must not be empty")?;
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let row = fetch_operation_by_id(&tx, operation_id)?;
            tx.commit()?;
            Ok(row)
        })
    }

    pub fn get_download_operation_by_idempotency(
        &self,
        subject: &str,
        idempotency_key: &str,
    ) -> Result<Option<DownloadOperationRecord>, StoreError> {
        validate_non_empty(subject, "subject must not be empty")?;
        validate_non_empty(idempotency_key, "idempotency_key must not be empty")?;
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let row = fetch_latest_by_idempotency(&tx, subject, idempotency_key)?;
            tx.commit()?;
            Ok(row)
        })
    }

    pub fn list_download_operations(
        &self,
        filter: &DownloadOperationFilter,
        after: Option<&str>,
        limit: Option<usize>,
    ) -> Result<PluginPage<DownloadOperationRecord>, StoreError> {
        let cap = paging::api_limit(limit);
        let cursor = parse_ts_id_cursor(after)?;
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let mut stmt = tx.prepare(&format!(
                "SELECT {OP_COLS} FROM download_operations
                 WHERE (?1 IS NULL OR subscribe_id = ?1)
                   AND (?2 IS NULL OR plugin_id = ?2)
                   AND (?3 IS NULL OR site_id = ?3)
                   AND (?4 IS NULL OR downloader_id = ?4)
                   AND (?5 IS NULL OR state = ?5)
                   AND (?6 IS NULL OR updated_at < ?6 OR (updated_at = ?6 AND operation_id > ?7))
                 ORDER BY updated_at DESC, operation_id ASC
                 LIMIT ?8"
            ))?;
            let items = stmt
                .query_map(
                    params![
                        filter.subscribe_id.map(|id| id.to_string()),
                        filter.plugin_id,
                        filter.site_id.map(|id| id.to_string()),
                        filter.downloader_id.map(|id| id.to_string()),
                        filter.state.map(DownloadOperationState::as_str),
                        cursor.as_ref().map(|(ts, _)| *ts),
                        cursor.as_ref().map(|(_, id)| id.as_str()),
                        (cap + 1) as i64,
                    ],
                    map_operation,
                )?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            tx.commit()?;
            Ok(paging::paginate(items, cap, |r| {
                format!("{}:{}", r.updated_at, r.operation_id)
            }))
        })
    }

    pub fn list_unresolved_download_operations(
        &self,
        after: Option<&str>,
        limit: Option<usize>,
    ) -> Result<PluginPage<DownloadOperationRecord>, StoreError> {
        let cap = paging::api_limit(limit);
        let cursor = parse_ts_id_cursor(after)?;
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let mut stmt = tx.prepare(&format!(
                "SELECT {OP_COLS} FROM download_operations
                 WHERE state IN ('intent','reserved','submitting','unknown')
                   AND (?1 IS NULL OR updated_at > ?1 OR (updated_at = ?1 AND operation_id > ?2))
                 ORDER BY updated_at ASC, operation_id ASC
                 LIMIT ?3"
            ))?;
            let items = stmt
                .query_map(
                    params![
                        cursor.as_ref().map(|(ts, _)| *ts),
                        cursor.as_ref().map(|(_, id)| id.as_str()),
                        (cap + 1) as i64,
                    ],
                    map_operation,
                )?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            tx.commit()?;
            Ok(paging::paginate(items, cap, |r| {
                format!("{}:{}", r.updated_at, r.operation_id)
            }))
        })
    }

    /// Keyset-paginated lookup of `Submitting` or `Unknown` download operations for
    /// one downloader before config retirement, backed by partial index
    /// `download_operations_dl_state_op_idx`.
    pub fn list_pre_delete_operations_by_state(
        &self,
        downloader_id: domain::DownloaderId,
        state: DownloadOperationState,
        after: Option<&str>,
        limit: Option<usize>,
    ) -> Result<PluginPage<DownloadOperationRecord>, StoreError> {
        if !matches!(
            state,
            DownloadOperationState::Submitting | DownloadOperationState::Unknown
        ) {
            return Err(PluginError::Invalid(
                "pre-delete lookup only accepts submitting or unknown state",
            )
            .into());
        }
        let cap = paging::api_limit(limit);
        if let Some(cursor) = after {
            validate_non_empty(cursor, "invalid cursor")?;
        }
        let dl_str = downloader_id.to_string();
        let state_str = state.as_str();
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let items = if let Some(cursor) = after {
                let mut stmt = tx.prepare(&format!(
                    "SELECT {OP_COLS} FROM download_operations
                     WHERE downloader_id = ?1
                       AND state = ?2
                       AND state IN ('submitting','unknown')
                       AND operation_id > ?3
                     ORDER BY operation_id ASC
                     LIMIT ?4"
                ))?;
                let rows = stmt
                    .query_map(
                        params![dl_str, state_str, cursor, (cap + 1) as i64],
                        map_operation,
                    )?
                    .collect::<Result<Vec<_>, _>>()?;
                drop(stmt);
                rows
            } else {
                let mut stmt = tx.prepare(&format!(
                    "SELECT {OP_COLS} FROM download_operations
                     WHERE downloader_id = ?1
                       AND state = ?2
                       AND state IN ('submitting','unknown')
                     ORDER BY operation_id ASC
                     LIMIT ?3"
                ))?;
                let rows = stmt
                    .query_map(params![dl_str, state_str, (cap + 1) as i64], map_operation)?
                    .collect::<Result<Vec<_>, _>>()?;
                drop(stmt);
                rows
            };
            tx.commit()?;
            Ok(paging::paginate(items, cap, |r| r.operation_id.clone()))
        })
    }

    pub fn transition_download_operation(
        &self,
        input: &TransitionDownloadOperationInput,
    ) -> Result<DownloadOperationRecord, StoreError> {
        self.transition_download_operation_with_pending(input, None, None)
    }

    pub fn transition_download_operation_with_outbox(
        &self,
        input: &TransitionDownloadOperationInput,
        outbox: Option<&crate::plugin_events::EmitOutboxEventInput>,
    ) -> Result<DownloadOperationRecord, StoreError> {
        self.transition_download_operation_with_pending(input, None, outbox)
    }

    pub fn transition_download_operation_with_pending(
        &self,
        input: &TransitionDownloadOperationInput,
        pending: Option<&SubmittingPendingSeed>,
        outbox: Option<&crate::plugin_events::EmitOutboxEventInput>,
    ) -> Result<DownloadOperationRecord, StoreError> {
        validate_non_empty(&input.operation_id, "operation_id must not be empty")?;
        if input.expected_revision <= 0 {
            return Err(PluginError::Invalid("expected_revision must be > 0").into());
        }
        if input.verified_bytes.is_some_and(|v| v < 0) {
            return Err(PluginError::Invalid("verified_bytes must be >= 0").into());
        }
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let existing =
                fetch_operation_by_id(&tx, &input.operation_id)?.ok_or(PluginError::NotFound)?;
            if existing.state == DownloadOperationState::Unknown {
                return Err(PluginError::UnknownEffect.into());
            }
            let valid_transition = matches!(
                (existing.state, input.next_state),
                (
                    DownloadOperationState::Intent,
                    DownloadOperationState::Reserved
                        | DownloadOperationState::Submitting
                        | DownloadOperationState::Rejected
                        | DownloadOperationState::Deferred
                        | DownloadOperationState::Failed
                ) | (
                    DownloadOperationState::Reserved,
                    DownloadOperationState::Submitting
                        | DownloadOperationState::Rejected
                        | DownloadOperationState::Deferred
                        | DownloadOperationState::Failed
                ) | (
                    DownloadOperationState::Submitting,
                    DownloadOperationState::Submitted
                        | DownloadOperationState::Rejected
                        | DownloadOperationState::Deferred
                        | DownloadOperationState::Failed
                        | DownloadOperationState::Unknown
                )
            );
            if !valid_transition || existing.revision != input.expected_revision {
                return Err(PluginError::Conflict.into());
            }
            let effective_dl = input.downloader_id.or(existing.downloader_id);
            if matches!(
                input.next_state,
                DownloadOperationState::Submitting
                    | DownloadOperationState::Submitted
                    | DownloadOperationState::Unknown
            ) && effective_dl.is_none()
            {
                return Err(PluginError::Invalid("downloader_id required before submit").into());
            }
            let submit_tags_json = serialize_submit_tags(input.submit_tags.as_deref())?;
            let requested_paused = input.requested_paused.map(i64::from);
            let norm_hash = normalize_opt_hash_loose(input.info_hash.as_deref());
            tx.execute(
                "UPDATE download_operations
                 SET state = ?3,
                     downloader_id = COALESCE(?4, downloader_id),
                     endpoint_fingerprint = COALESCE(?5, endpoint_fingerprint),
                     session_id = COALESCE(?13, session_id),
                     task_instance_id = COALESCE(?14, task_instance_id),
                     submit_tags_json = COALESCE(?15, submit_tags_json),
                     requested_paused = COALESCE(?16, requested_paused),
                     info_hash = COALESCE(?6, info_hash),
                     bytes_digest = COALESCE(?7, bytes_digest),
                     verified_bytes = COALESCE(?8, verified_bytes),
                     outcome_code = COALESCE(?9, outcome_code),
                     error_message = COALESCE(?10, error_message),
                     submitted_at = COALESCE(?11, submitted_at),
                     revision = revision + 1,
                     updated_at = ?12
                 WHERE operation_id = ?1 AND revision = ?2",
                params![
                    input.operation_id,
                    input.expected_revision,
                    input.next_state.as_str(),
                    input.downloader_id.map(|id| id.to_string()),
                    input.endpoint_fingerprint,
                    norm_hash,
                    input.bytes_digest,
                    input.verified_bytes,
                    input.outcome_code,
                    input.error_message,
                    input.submitted_at,
                    input.now_utc,
                    input.session_id,
                    input.task_instance_id,
                    submit_tags_json,
                    requested_paused,
                ],
            )?;
            if input.next_state == DownloadOperationState::Submitting
                && let Some(seed) = pending
            {
                seed_submitting_pending_in_tx(&tx, seed, &existing)?;
            }
            if matches!(
                input.next_state,
                DownloadOperationState::Submitted
                    | DownloadOperationState::Failed
                    | DownloadOperationState::Rejected
                    | DownloadOperationState::Deferred
            ) && let Some(sub_id) = existing.subscribe_id
            {
                let eff_hash = norm_hash.as_deref().or(existing.info_hash.as_deref());
                let eff_ts = input
                    .submitted_at
                    .or(existing.submitted_at)
                    .filter(|&t| t > 0)
                    .unwrap_or_else(|| input.now_utc.max(1));
                settle_pending_for_operation_in_tx(
                    &tx,
                    sub_id,
                    &existing,
                    input.next_state,
                    input.outcome_code.as_deref(),
                    effective_dl,
                    eff_hash,
                    eff_ts,
                )?;
            }
            if let Some(ev) = outbox {
                crate::plugin_events::emit_outbox_event_in_tx(&tx, ev)?;
            }
            let updated =
                fetch_operation_by_id(&tx, &input.operation_id)?.ok_or(PluginError::NotFound)?;
            tx.commit()?;
            Ok(updated)
        })
    }

    pub fn reconcile_download_operation(
        &self,
        input: &ReconcileDownloadOperationInput,
    ) -> Result<DownloadOperationRecord, StoreError> {
        self.reconcile_download_operation_with_outbox(input, None)
    }

    pub fn reconcile_download_operation_with_outbox(
        &self,
        input: &ReconcileDownloadOperationInput,
        outbox: Option<&crate::plugin_events::EmitOutboxEventInput>,
    ) -> Result<DownloadOperationRecord, StoreError> {
        self.reconcile_download_operation_with_qbit_reuse(input, outbox, None)
    }

    /// Settle a synchronous reuse receipt alongside the operation and pending
    /// projection. The optional field extends the existing receipt object,
    /// leaving admission fields and all ownership records unchanged.
    pub fn reconcile_download_operation_with_qbit_reuse(
        &self,
        input: &ReconcileDownloadOperationInput,
        outbox: Option<&crate::plugin_events::EmitOutboxEventInput>,
        qbit_reused_owner: Option<&str>,
    ) -> Result<DownloadOperationRecord, StoreError> {
        validate_non_empty(&input.operation_id, "operation_id must not be empty")?;
        if !matches!(
            input.resolved_state,
            DownloadOperationState::Submitted
                | DownloadOperationState::Rejected
                | DownloadOperationState::Failed
        ) {
            return Err(PluginError::Invalid(
                "resolved_state must be submitted, rejected, or failed",
            )
            .into());
        }
        self.with_writer(crate::Db::Subscribe, |conn| {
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
            if let Some(tag) = qbit_reused_owner
                && (existing.state != DownloadOperationState::Submitting
                    || input.resolved_state != DownloadOperationState::Submitted
                    || input.outcome_code.as_deref() != Some("existing_owned")
                    || existing.subscribe_id.is_none()
                    || !input.settle_subscribe_pending
                    || input.ownership.is_some()
                    || norm_hash.is_none()
                    || norm_hash != existing.info_hash
                    || !existing.endpoint_fingerprint.as_deref().is_some_and(|ep| {
                        ep.starts_with("qbittorrent|")
                    })
                    || tag == existing.ownership_tag
                    || !tag.strip_prefix("cm-op:").is_some_and(|id| !id.is_empty()))
            {
                return Err(PluginError::Invalid("invalid qBittorrent reuse receipt").into());
            }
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
            if let Some(ownership) = &input.ownership {
                super::ownership::upsert_ownership_in_tx(&tx, ownership)?;
            }
            if input.settle_subscribe_pending
                && let Some(sub_id) = existing.subscribe_id
            {
                let eff_hash = norm_hash.as_deref().or(existing.info_hash.as_deref());
                let eff_ts = submitted_at
                    .filter(|&t| t > 0)
                    .unwrap_or_else(|| input.now_utc.max(1));
                settle_pending_for_operation_in_tx(
                    &tx,
                    sub_id,
                    &existing,
                    input.resolved_state,
                    input.outcome_code.as_deref(),
                    existing.downloader_id,
                    eff_hash,
                    eff_ts,
                )?;
            }
            super::boost::reconcile_reservation_in_tx(
                &tx,
                &input.operation_id,
                input.resolved_state,
                input.boost_task_fact.as_ref(),
                input.now_utc,
            )?;
            if let Some(ev) = outbox {
                crate::plugin_events::emit_outbox_event_in_tx(&tx, ev)?;
            }
            let updated =
                fetch_operation_by_id(&tx, &input.operation_id)?.ok_or(PluginError::NotFound)?;
            tx.commit()?;
            Ok(updated)
        })
    }

    /// Reclaim an orphaned `Intent` operation whose executor died before reaching
    /// `Submitting`. Transitions the operation to `Failed` by CAS on `(state='intent', revision)`,
    /// releases its own unconfirmed `pending_downloads` row, and releases any provisional
    /// boost reservation owned by this operation.
    pub fn reclaim_orphaned_intent_operation(
        &self,
        operation_id: &str,
        expected_revision: i64,
        now_utc: i64,
    ) -> Result<bool, StoreError> {
        validate_non_empty(operation_id, "operation_id must not be empty")?;
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let Some(existing) = fetch_operation_by_id(&tx, operation_id)? else {
                tx.commit()?;
                return Ok(false);
            };
            if existing.state != DownloadOperationState::Intent
                || existing.revision != expected_revision
            {
                tx.commit()?;
                return Ok(false);
            }
            let changed = tx.execute(
                "UPDATE download_operations
                 SET state = 'failed',
                     outcome_code = 'reclaimed_orphaned_intent',
                     error_message = 'orphaned download intent reclaimed on startup',
                     reconciled_at = ?3,
                     revision = revision + 1,
                     updated_at = ?3
                 WHERE operation_id = ?1 AND revision = ?2 AND state = 'intent'",
                params![operation_id, expected_revision, now_utc],
            )?;
            if changed != 1 {
                tx.commit()?;
                return Ok(false);
            }
            if let Some(sub_id) = existing.subscribe_id {
                settle_pending_for_operation_in_tx(
                    &tx,
                    sub_id,
                    &existing,
                    DownloadOperationState::Failed,
                    None,
                    existing.downloader_id,
                    None,
                    now_utc,
                )?;
            }
            tx.execute(
                "UPDATE boost_reservations
                 SET stage = 'released', revision = revision + 1, updated_at = ?2
                 WHERE operation_id = ?1 AND stage = 'provisional'",
                params![operation_id, now_utc],
            )?;
            tx.commit()?;
            Ok(true)
        })
    }
}
