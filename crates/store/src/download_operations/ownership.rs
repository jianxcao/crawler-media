use domain::DownloaderId;
use rusqlite::{Connection, OptionalExtension, params};

use super::types::*;
use super::{parse_opt_id, parse_ts_id_cursor, validate_non_empty};
use crate::maps::parse_id;
use crate::plugins::{PluginError, PluginPage, paging};
use crate::{Store, StoreError};

pub(super) const OWN_COLS: &str = "downloader_id, ownership_tag, info_hash, operation_id, subscribe_id, plugin_id, subject, site_id, enclosure, ownership_state, provenance_kind, verified_bytes, bytes_digest, endpoint_fingerprint, session_id, task_instance_id, revision, created_at, updated_at";

pub(super) fn map_ownership(row: &rusqlite::Row<'_>) -> rusqlite::Result<DownloadOwnershipRecord> {
    let state_raw: String = row.get(9)?;
    let prov_raw: String = row.get(10)?;
    Ok(DownloadOwnershipRecord {
        downloader_id: parse_id(row.get(0)?, 0)?,
        ownership_tag: row.get(1)?,
        info_hash: row.get(2)?,
        operation_id: row.get(3)?,
        subscribe_id: parse_opt_id(row.get(4)?)?,
        plugin_id: row.get(5)?,
        subject: row.get(6)?,
        site_id: parse_opt_id(row.get(7)?)?,
        enclosure: row.get(8)?,
        ownership_state: state_raw
            .parse()
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        provenance_kind: prov_raw
            .parse()
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        verified_bytes: row.get(11)?,
        bytes_digest: row.get(12)?,
        endpoint_fingerprint: row.get(13)?,
        session_id: row.get(14)?,
        task_instance_id: row.get(15)?,
        revision: row.get(16)?,
        created_at: row.get(17)?,
        updated_at: row.get(18)?,
    })
}

fn fetch_ownership(
    conn: &Connection,
    downloader_id: DownloaderId,
    ownership_tag: &str,
) -> Result<Option<DownloadOwnershipRecord>, StoreError> {
    conn.query_row(
        &format!(
            "SELECT {OWN_COLS} FROM download_ownership WHERE downloader_id = ?1 AND ownership_tag = ?2"
        ),
        params![downloader_id.to_string(), ownership_tag],
        map_ownership,
    )
    .optional()
    .map_err(Into::into)
}

fn normalize_opt_hash(raw: Option<&str>) -> Result<Option<String>, StoreError> {
    match raw {
        None => Ok(None),
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Err(PluginError::Invalid("info_hash must not be empty").into());
            }
            Ok(Some(trimmed.to_ascii_lowercase()))
        }
    }
}

fn resolve_ownership_provenance(
    existing: Option<&DownloadOwnershipRecord>,
    requested: DownloadProvenanceKind,
) -> DownloadProvenanceKind {
    match existing {
        Some(prev)
            if matches!(
                prev.provenance_kind,
                DownloadProvenanceKind::ExistingForeign | DownloadProvenanceKind::BrokenExisting
            ) =>
        {
            prev.provenance_kind
        }
        Some(prev) if prev.ownership_state == DownloadOwnershipState::Foreign => {
            DownloadProvenanceKind::ExistingForeign
        }
        Some(prev) if prev.ownership_state == DownloadOwnershipState::Broken => {
            DownloadProvenanceKind::BrokenExisting
        }
        _ => requested,
    }
}

fn ensure_owner_compatible(
    existing: Option<&DownloadOwnershipRecord>,
    input: &RecordDownloadOwnershipInput,
) -> Result<(), StoreError> {
    let Some(prev) = existing else {
        return Ok(());
    };
    let same_op_delete = input.ownership_state == DownloadOwnershipState::Deleted
        && prev.operation_id == input.operation_id;
    let plugin_mismatch =
        !(same_op_delete && input.plugin_id.is_none()) && prev.plugin_id != input.plugin_id;
    let subscribe_mismatch = !(same_op_delete && input.subscribe_id.is_none())
        && prev.subscribe_id != input.subscribe_id;
    if plugin_mismatch || subscribe_mismatch {
        return Err(PluginError::Conflict.into());
    }
    Ok(())
}

fn norm_non_empty(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|v| !v.is_empty())
}

fn has_valid_fresh_creation_proof(input: &RecordDownloadOwnershipInput) -> bool {
    if input.provenance_kind != DownloadProvenanceKind::CreatedFresh {
        return false;
    }
    match input.fresh_creation_proof.as_ref() {
        Some(FreshCreationProof::CreationReceipt {
            endpoint,
            session_id,
            task_instance_id,
        }) => {
            let (Some(ep), Some(sess), Some(inst)) = (
                norm_non_empty(Some(endpoint.as_str())),
                norm_non_empty(Some(session_id.as_str())),
                norm_non_empty(Some(task_instance_id.as_str())),
            ) else {
                return false;
            };
            norm_non_empty(input.endpoint_fingerprint.as_deref()) == Some(ep)
                && norm_non_empty(input.session_id.as_deref()) == Some(sess)
                && norm_non_empty(input.task_instance_id.as_deref()) == Some(inst)
        }
        Some(FreshCreationProof::RemoteUniqueTag { ownership_tag }) => {
            let Some(tag) = norm_non_empty(Some(ownership_tag.as_str())) else {
                return false;
            };
            tag == input.ownership_tag.trim()
        }
        None => false,
    }
}

pub(super) fn upsert_ownership_in_tx(
    tx: &Connection,
    input: &RecordDownloadOwnershipInput,
) -> Result<DownloadOwnershipRecord, StoreError> {
    validate_non_empty(&input.ownership_tag, "ownership_tag must not be empty")?;
    validate_non_empty(&input.operation_id, "operation_id must not be empty")?;
    validate_non_empty(&input.subject, "subject must not be empty")?;
    validate_non_empty(&input.enclosure, "enclosure must not be empty")?;
    if input.verified_bytes.is_some_and(|v| v < 0) {
        return Err(PluginError::Invalid("verified_bytes must be >= 0").into());
    }
    let normalized_hash = normalize_opt_hash(input.info_hash.as_deref())?;
    let dl_str = input.downloader_id.to_string();
    let existing = fetch_ownership(tx, input.downloader_id, &input.ownership_tag)?;
    ensure_owner_compatible(existing.as_ref(), input)?;
    if let Some(prev) = &existing
        && input.ownership_state == DownloadOwnershipState::Owned
        && (matches!(
            prev.ownership_state,
            DownloadOwnershipState::Foreign | DownloadOwnershipState::Broken
        ) || matches!(
            prev.provenance_kind,
            DownloadProvenanceKind::ExistingForeign | DownloadProvenanceKind::BrokenExisting
        ))
    {
        return Err(PluginError::Conflict.into());
    }
    if input.ownership_state == DownloadOwnershipState::Owned
        && !has_valid_fresh_creation_proof(input)
        && let Some(hash) = normalized_hash.as_deref()
    {
        let blocked: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM download_ownership
                 WHERE downloader_id = ?1 AND info_hash = ?2
                   AND ownership_tag != ?3 AND ownership_state IN ('foreign', 'broken')
                 LIMIT 1",
                params![dl_str, hash, input.ownership_tag],
                |r| r.get(0),
            )
            .optional()?;
        if blocked.is_some() {
            return Err(PluginError::Conflict.into());
        }
    }
    let effective_provenance =
        resolve_ownership_provenance(existing.as_ref(), input.provenance_kind);
    tx.execute(
        "INSERT INTO download_ownership (
            downloader_id, ownership_tag, info_hash, operation_id, subscribe_id,
            plugin_id, subject, site_id, enclosure, ownership_state,
            provenance_kind, verified_bytes, bytes_digest,
            endpoint_fingerprint, session_id, task_instance_id,
            revision, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?15, ?16, ?17, 1, ?14, ?14)
         ON CONFLICT(downloader_id, ownership_tag) DO UPDATE SET
            info_hash = COALESCE(excluded.info_hash, download_ownership.info_hash),
            operation_id = excluded.operation_id,
            subscribe_id = COALESCE(download_ownership.subscribe_id, excluded.subscribe_id),
            plugin_id = COALESCE(download_ownership.plugin_id, excluded.plugin_id),
            ownership_state = excluded.ownership_state,
            provenance_kind = CASE
                WHEN download_ownership.provenance_kind IN ('existing_foreign', 'broken_existing')
                    THEN download_ownership.provenance_kind
                ELSE excluded.provenance_kind
            END,
            verified_bytes = COALESCE(excluded.verified_bytes, download_ownership.verified_bytes),
            bytes_digest = COALESCE(excluded.bytes_digest, download_ownership.bytes_digest),
            endpoint_fingerprint = COALESCE(excluded.endpoint_fingerprint, download_ownership.endpoint_fingerprint),
            session_id = COALESCE(excluded.session_id, download_ownership.session_id),
            task_instance_id = COALESCE(excluded.task_instance_id, download_ownership.task_instance_id),
            revision = download_ownership.revision + 1,
            updated_at = excluded.updated_at",
        params![
            dl_str,
            input.ownership_tag,
            normalized_hash,
            input.operation_id,
            input.subscribe_id.map(|id| id.to_string()),
            input.plugin_id,
            input.subject,
            input.site_id.map(|id| id.to_string()),
            input.enclosure,
            input.ownership_state.as_str(),
            effective_provenance.as_str(),
            input.verified_bytes,
            input.bytes_digest,
            input.now_utc,
            input.endpoint_fingerprint,
            input.session_id,
            input.task_instance_id,
        ],
    )?;
    fetch_ownership(tx, input.downloader_id, &input.ownership_tag)?
        .ok_or_else(|| PluginError::NotFound.into())
}

impl Store {
    pub fn record_download_ownership(
        &self,
        input: &RecordDownloadOwnershipInput,
    ) -> Result<DownloadOwnershipRecord, StoreError> {
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let record = upsert_ownership_in_tx(&tx, input)?;
            tx.commit()?;
            Ok(record)
        })
    }

    /// Revision-checked ownership update for rollback and replay verification:
    /// refuses to overwrite if the row's revision changed since the caller read it.
    pub fn compare_and_record_download_ownership(
        &self,
        expected_revision: i64,
        input: &RecordDownloadOwnershipInput,
    ) -> Result<DownloadOwnershipRecord, StoreError> {
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let existing = fetch_ownership(&tx, input.downloader_id, &input.ownership_tag)?
                .ok_or(PluginError::NotFound)?;
            if existing.revision != expected_revision {
                return Err(PluginError::Conflict.into());
            }
            let record = upsert_ownership_in_tx(&tx, input)?;
            tx.commit()?;
            Ok(record)
        })
    }

    /// Insert a `Deleted` ownership tombstone for a piggybacked `Submitted` operation
    /// captured before remote deletion, ONLY if the operation still matches its
    /// pre-delete revision/state/downloader/hash/tag and still has no ownership row.
    pub fn tombstone_piggybacked_operation_if_unowned(
        &self,
        expected_op_revision: i64,
        expected_hash: &str,
        input: &RecordDownloadOwnershipInput,
    ) -> Result<bool, StoreError> {
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let Some(op) = super::operations::fetch_operation_by_id(&tx, &input.operation_id)?
            else {
                tx.commit()?;
                return Ok(false);
            };
            let matches_op = op.revision == expected_op_revision
                && op.state == DownloadOperationState::Submitted
                && op.downloader_id == Some(input.downloader_id)
                && op.ownership_tag == input.ownership_tag
                && op.downloader_retired_at.is_none()
                && op
                    .info_hash
                    .as_deref()
                    .is_some_and(|h| h.trim().eq_ignore_ascii_case(expected_hash));
            if !matches_op {
                tx.commit()?;
                return Ok(false);
            }
            if fetch_ownership(&tx, input.downloader_id, &input.ownership_tag)?.is_some() {
                tx.commit()?;
                return Ok(false);
            }
            upsert_ownership_in_tx(&tx, input)?;
            tx.commit()?;
            Ok(true)
        })
    }

    /// Atomically inspect operation + existing ownership and persist `Unproven`
    /// rollback intent inside a single short `Db::Subscribe` write transaction,
    /// without touching the `Db::Subscribe` reader pool (which may be saturated
    /// when a `ReadBusy` failure triggered rollback).
    pub fn stage_untracked_delivery_rollback_intent(
        &self,
        input: &StageRollbackIntentInput,
    ) -> Result<StageRollbackIntentOutcome, StoreError> {
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let op_opt = if let Some(op_id) = input
                .operation_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                super::operations::fetch_operation_by_id(&tx, op_id)?
            } else if let (Some(dl_id), Some(hash)) = (
                input.fallback_downloader_id,
                super::normalize_opt_hash_loose(input.info_hash.as_deref()),
            ) {
                tx.query_row(
                    &format!(
                        "SELECT {} FROM download_operations
                         WHERE downloader_id = ?1 AND info_hash = ?2
                         ORDER BY updated_at DESC, rowid DESC LIMIT 1",
                        super::operations::OP_COLS
                    ),
                    params![dl_id.to_string(), hash],
                    super::operations::map_operation,
                )
                .optional()?
            } else {
                None
            };
            let Some(op) = op_opt else {
                tx.commit()?;
                return Ok(StageRollbackIntentOutcome::NoOperation);
            };
            let Some(rec_dl_id) = op.downloader_id.or(input.fallback_downloader_id) else {
                tx.commit()?;
                return Ok(StageRollbackIntentOutcome::NoOperation);
            };
            if let Some(existing) = fetch_ownership(&tx, rec_dl_id, &op.ownership_tag)?
                && existing.operation_id != op.operation_id
            {
                tx.commit()?;
                return Ok(StageRollbackIntentOutcome::SkipOwnedByOtherOp);
            }
            let effective_hash = input
                .info_hash
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| op.info_hash.clone());
            let record_in = RecordDownloadOwnershipInput {
                downloader_id: rec_dl_id,
                ownership_tag: op.ownership_tag.clone(),
                info_hash: effective_hash,
                operation_id: op.operation_id.clone(),
                subscribe_id: op.subscribe_id,
                plugin_id: op.plugin_id.clone(),
                subject: op.subject.clone(),
                site_id: op.site_id,
                enclosure: op.enclosure.clone(),
                ownership_state: DownloadOwnershipState::Unproven,
                provenance_kind: DownloadProvenanceKind::CreatedFresh,
                verified_bytes: op.verified_bytes,
                bytes_digest: op.bytes_digest.clone(),
                endpoint_fingerprint: input
                    .endpoint_fingerprint
                    .clone()
                    .or_else(|| op.endpoint_fingerprint.clone()),
                session_id: input.session_id.clone().or_else(|| op.session_id.clone()),
                task_instance_id: input
                    .task_instance_id
                    .clone()
                    .or_else(|| op.task_instance_id.clone()),
                fresh_creation_proof: None,
                now_utc: input.now_utc,
            };
            let staged = upsert_ownership_in_tx(&tx, &record_in)?;
            tx.commit()?;
            Ok(StageRollbackIntentOutcome::Staged {
                operation: Box::new(op),
                downloader_id: rec_dl_id,
                staged_revision: staged.revision,
            })
        })
    }

    pub fn get_download_ownership(
        &self,
        downloader_id: DownloaderId,
        ownership_tag: &str,
    ) -> Result<Option<DownloadOwnershipRecord>, StoreError> {
        validate_non_empty(ownership_tag, "ownership_tag must not be empty")?;
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let row = fetch_ownership(&tx, downloader_id, ownership_tag)?;
            tx.commit()?;
            Ok(row)
        })
    }

    pub fn find_download_ownership_by_hash(
        &self,
        downloader_id: DownloaderId,
        info_hash: &str,
    ) -> Result<Vec<DownloadOwnershipRecord>, StoreError> {
        validate_non_empty(info_hash, "info_hash must not be empty")?;
        let normalized_hash = info_hash.trim().to_ascii_lowercase();
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let mut stmt = tx.prepare(&format!(
                "SELECT {OWN_COLS} FROM download_ownership
                 WHERE downloader_id = ?1 AND info_hash = ?2
                 ORDER BY CASE WHEN provenance_kind IN ('created_fresh', 'reconciled_operation') THEN 0 ELSE 1 END,
                          updated_at DESC, ownership_tag ASC"
            ))?;
            let rows = stmt
                .query_map(
                    params![downloader_id.to_string(), normalized_hash],
                    map_ownership,
                )?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            tx.commit()?;
            Ok(rows)
        })
    }

    pub fn list_download_ownership(
        &self,
        plugin_id: Option<&str>,
        downloader_id: Option<DownloaderId>,
        state: Option<DownloadOwnershipState>,
        after: Option<&str>,
        limit: Option<usize>,
    ) -> Result<PluginPage<DownloadOwnershipRecord>, StoreError> {
        let cap = paging::api_limit(limit);
        let cursor = parse_ts_id_cursor(after)?;
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let mut stmt = tx.prepare(&format!(
                "SELECT {OWN_COLS} FROM download_ownership
                 WHERE (?1 IS NULL OR plugin_id = ?1)
                   AND (?2 IS NULL OR downloader_id = ?2)
                   AND (?3 IS NULL OR ownership_state = ?3)
                   AND (?4 IS NULL OR updated_at < ?4 OR (updated_at = ?4 AND ownership_tag > ?5))
                 ORDER BY updated_at DESC, ownership_tag ASC
                 LIMIT ?6"
            ))?;
            let items = stmt
                .query_map(
                    params![
                        plugin_id,
                        downloader_id.map(|id| id.to_string()),
                        state.map(DownloadOwnershipState::as_str),
                        cursor.as_ref().map(|(ts, _)| *ts),
                        cursor.as_ref().map(|(_, tag)| tag.as_str()),
                        (cap + 1) as i64,
                    ],
                    map_ownership,
                )?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            tx.commit()?;
            Ok(paging::paginate(items, cap, |r| {
                format!("{}:{}", r.updated_at, r.ownership_tag)
            }))
        })
    }
}
