use domain::DownloaderId;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use super::boost_facts::{fetch_tf_by_id, fetch_tf_by_plan};
use super::types::{
    BoostTaskFactRecord, BoostTaskState, CleanupAdmission, PrepareBoostCleanupPlanInput,
};
use super::validate_non_empty;
use crate::plugins::PluginError;
use crate::{Store, StoreError};

pub use super::cleanup_types::{CleanupReceiptKind, CleanupReceiptOrigin, CleanupReceiptStage};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoostCleanupReceiptRecord {
    pub operation_id: String,
    pub attempt: i64,
    pub kind: CleanupReceiptKind,
    pub origin: CleanupReceiptOrigin,
    pub plugin_id: String,
    pub task_fact_id: String,
    pub downloader_id: DownloaderId,
    pub plan_handle: Option<String>,
    pub plan_revision: Option<i64>,
    pub plan_expires_at: Option<i64>,
    pub stage: CleanupReceiptStage,
    pub started: bool,
    pub absence_verified: bool,
    pub confirmed_manual: bool,
    pub paths_json: String,
    pub file_identities_json: Option<String>,
    pub deleted_paths_json: String,
    pub retained_bytes_before: i64,
    pub result_json: Option<String>,
    pub review_due_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug)]
pub struct UpsertCleanupReceiptInput<'a> {
    pub operation_id: &'a str,
    pub attempt: i64,
    pub kind: CleanupReceiptKind,
    pub origin: CleanupReceiptOrigin,
    pub plugin_id: &'a str,
    pub task_fact_id: &'a str,
    pub downloader_id: DownloaderId,
    pub plan_handle: Option<&'a str>,
    pub plan_revision: Option<i64>,
    pub plan_expires_at: Option<i64>,
    pub stage: CleanupReceiptStage,
    pub started: bool,
    pub absence_verified: bool,
    pub confirmed_manual: bool,
    pub paths_json: &'a str,
    pub file_identities_json: Option<&'a str>,
    pub deleted_paths_json: &'a str,
    pub retained_bytes_before: i64,
    pub result_json: Option<&'a str>,
    pub review_due_at: Option<i64>,
    pub now_utc: i64,
}

#[derive(Clone, Debug)]
pub struct PrepareReceiptMeta<'a> {
    pub operation_id: &'a str,
    pub attempt: i64,
    pub origin: CleanupReceiptOrigin,
    pub paths_json: &'a str,
}

#[derive(Clone, Debug)]
pub struct CleanupProgressWrite<'a> {
    pub operation_id: &'a str,
    pub attempt: i64,
    pub origin: CleanupReceiptOrigin,
    pub admission: CleanupAdmission,
    pub plan_handle: &'a str,
    pub plan_revision: i64,
    pub stage: CleanupReceiptStage,
    pub started: bool,
    pub absence_verified: bool,
    pub progress_json: &'a str,
    pub paths_json: &'a str,
    pub file_identities_json: Option<&'a str>,
    pub deleted_paths_json: &'a str,
    pub retained_bytes_before: i64,
    pub review_due_at: Option<i64>,
    pub now_utc: i64,
}

#[derive(Clone, Debug)]
pub struct CleanupSettleReceiptInput<'a> {
    pub operation_id: &'a str,
    pub attempt: i64,
    pub origin: CleanupReceiptOrigin,
    pub admission: CleanupAdmission,
    pub deleted_paths: &'a [String],
    pub paths_json: &'a str,
    pub file_identities_json: Option<&'a str>,
    pub proof: &'a str,
}

pub(super) const RECEIPT_COLS: &str =
    "operation_id, attempt, kind, origin, plugin_id, task_fact_id, downloader_id,
    plan_handle, plan_revision, plan_expires_at, stage, started, absence_verified,
    confirmed_manual, paths_json, file_identities_json, deleted_paths_json,
    retained_bytes_before, result_json, review_due_at, created_at, updated_at";

pub(super) fn map_receipt(row: &rusqlite::Row<'_>) -> rusqlite::Result<BoostCleanupReceiptRecord> {
    let kind_raw: String = row.get(2)?;
    let origin_raw: String = row.get(3)?;
    let stage_raw: String = row.get(10)?;
    let dl_raw: String = row.get(6)?;
    let dl_id = dl_raw.parse().map_err(|_| rusqlite::Error::InvalidQuery)?;
    let kind = CleanupReceiptKind::parse(&kind_raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
    let origin =
        CleanupReceiptOrigin::parse(&origin_raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
    let stage =
        CleanupReceiptStage::parse(&stage_raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(BoostCleanupReceiptRecord {
        operation_id: row.get(0)?,
        attempt: row.get(1)?,
        kind,
        origin,
        plugin_id: row.get(4)?,
        task_fact_id: row.get(5)?,
        downloader_id: dl_id,
        plan_handle: row.get(7)?,
        plan_revision: row.get(8)?,
        plan_expires_at: row.get(9)?,
        stage,
        started: row.get::<_, i64>(11)? != 0,
        absence_verified: row.get::<_, i64>(12)? != 0,
        confirmed_manual: row.get::<_, i64>(13)? != 0,
        paths_json: row.get(14)?,
        file_identities_json: row.get(15)?,
        deleted_paths_json: row.get(16)?,
        retained_bytes_before: row.get(17)?,
        result_json: row.get(18)?,
        review_due_at: row.get(19)?,
        created_at: row.get(20)?,
        updated_at: row.get(21)?,
    })
}

pub fn build_file_operation_result(
    operation_id: &str,
    plan_handle: &str,
    task_fact_id: &str,
    downloader_id: DownloaderId,
    deleted_paths: &[String],
    freed_bytes: i64,
    deleted_at: i64,
    proof: &str,
) -> Value {
    json!({
        "kind": "FileOperation",
        "operation_id": operation_id,
        "plan_handle": plan_handle,
        "task_id": task_fact_id,
        "downloader_id": downloader_id.to_string(),
        "deleted_paths": deleted_paths,
        "freed_bytes": freed_bytes,
        "deleted_at": deleted_at,
        "proof": proof,
    })
}

pub(super) fn pending_cleanup_for_task(tx: &Connection, task_id: &str) -> Result<bool, StoreError> {
    let exists: bool = tx.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM boost_cleanup_receipts
            WHERE task_fact_id = ?1
              AND stage IN ('preparing','entering','deleting','absence_verified')
        )",
        params![task_id],
        |r| r.get(0),
    )?;
    Ok(exists)
}

pub(super) fn fetch_cleanup_receipt(
    conn: &Connection,
    operation_id: &str,
    attempt: i64,
) -> Result<Option<BoostCleanupReceiptRecord>, StoreError> {
    conn.query_row(
        &format!(
            "SELECT {RECEIPT_COLS} FROM boost_cleanup_receipts
             WHERE operation_id = ?1 AND attempt = ?2"
        ),
        params![operation_id, attempt],
        map_receipt,
    )
    .optional()
    .map_err(Into::into)
}

pub(super) fn upsert_cleanup_receipt_in_tx(
    tx: &Connection,
    input: &UpsertCleanupReceiptInput<'_>,
) -> Result<BoostCleanupReceiptRecord, StoreError> {
    validate_non_empty(input.operation_id, "operation_id must not be empty")?;
    if input.attempt < 1 {
        return Err(PluginError::Invalid("attempt must be >= 1").into());
    }
    if input.origin == CleanupReceiptOrigin::Auto
        && input.kind == CleanupReceiptKind::Delete
        && matches!(
            input.stage,
            CleanupReceiptStage::Entering
                | CleanupReceiptStage::Deleting
                | CleanupReceiptStage::AbsenceVerified
        )
        && input.review_due_at.is_none()
    {
        return Err(PluginError::Invalid("auto cleanup receipt requires review_due_at").into());
    }
    if let Some(existing) = fetch_cleanup_receipt(tx, input.operation_id, input.attempt)? {
        super::cleanup_auto::validate_receipt_transition(&existing, input)?;
    }
    tx.execute(
        "INSERT INTO boost_cleanup_receipts (
            operation_id, attempt, kind, origin, plugin_id, task_fact_id, downloader_id,
            plan_handle, plan_revision, plan_expires_at, stage, started, absence_verified,
            confirmed_manual, paths_json, file_identities_json, deleted_paths_json,
            retained_bytes_before, result_json, review_due_at, created_at, updated_at
        ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?21)
        ON CONFLICT(operation_id, attempt) DO UPDATE SET
            plan_handle = COALESCE(excluded.plan_handle, boost_cleanup_receipts.plan_handle),
            plan_revision = COALESCE(excluded.plan_revision, boost_cleanup_receipts.plan_revision),
            plan_expires_at = COALESCE(excluded.plan_expires_at, boost_cleanup_receipts.plan_expires_at),
            stage = excluded.stage,
            started = CASE WHEN excluded.started=1 OR boost_cleanup_receipts.started=1 THEN 1 ELSE 0 END,
            absence_verified = CASE WHEN excluded.absence_verified=1 OR boost_cleanup_receipts.absence_verified=1 THEN 1 ELSE 0 END,
            confirmed_manual = CASE WHEN excluded.confirmed_manual=1 OR boost_cleanup_receipts.confirmed_manual=1 THEN 1 ELSE 0 END,
            paths_json = excluded.paths_json,
            file_identities_json = COALESCE(excluded.file_identities_json, boost_cleanup_receipts.file_identities_json),
            deleted_paths_json = excluded.deleted_paths_json,
            retained_bytes_before = CASE WHEN boost_cleanup_receipts.retained_bytes_before > 0 THEN boost_cleanup_receipts.retained_bytes_before ELSE excluded.retained_bytes_before END,
            result_json = COALESCE(boost_cleanup_receipts.result_json, excluded.result_json),
            review_due_at = excluded.review_due_at,
            updated_at = excluded.updated_at",
        params![
            input.operation_id,
            input.attempt,
            input.kind.as_str(),
            input.origin.as_str(),
            input.plugin_id,
            input.task_fact_id,
            input.downloader_id.to_string(),
            input.plan_handle,
            input.plan_revision,
            input.plan_expires_at,
            input.stage.as_str(),
            i64::from(input.started),
            i64::from(input.absence_verified),
            i64::from(input.confirmed_manual),
            input.paths_json,
            input.file_identities_json,
            input.deleted_paths_json,
            input.retained_bytes_before.max(0),
            input.result_json,
            input.review_due_at,
            input.now_utc.max(0),
        ],
    )?;
    fetch_cleanup_receipt(tx, input.operation_id, input.attempt)?
        .ok_or_else(|| PluginError::NotFound.into())
}

impl Store {
    pub fn get_boost_cleanup_receipt(
        &self,
        operation_id: &str,
        attempt: i64,
    ) -> Result<Option<BoostCleanupReceiptRecord>, StoreError> {
        validate_non_empty(operation_id, "operation_id must not be empty")?;
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let row = fetch_cleanup_receipt(&tx, operation_id, attempt)?;
            tx.commit()?;
            Ok(row)
        })
    }

    pub fn prepare_boost_cleanup_plan_with_receipt(
        &self,
        input: &PrepareBoostCleanupPlanInput,
        admission: CleanupAdmission,
        receipt: Option<&PrepareReceiptMeta<'_>>,
    ) -> Result<(BoostTaskFactRecord, Option<Value>), StoreError> {
        validate_non_empty(&input.task_fact_id, "task_fact_id must not be empty")?;
        validate_non_empty(
            &input.cleanup_plan_handle,
            "cleanup_plan_handle must not be empty",
        )?;
        validate_non_empty(
            &input.cleanup_plan_json,
            "cleanup_plan_json must not be empty",
        )?;
        if input.ttl_secs <= 0 || input.ttl_secs > 600 {
            return Err(PluginError::Invalid("cleanup plan ttl_secs must be in 1..=600").into());
        }
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let existing =
                fetch_tf_by_id(&tx, &input.task_fact_id)?.ok_or(PluginError::NotFound)?;
            if existing.revision != input.expected_revision {
                return Err(PluginError::Conflict.into());
            }
            if pending_cleanup_for_task(&tx, &input.task_fact_id)? {
                return Err(PluginError::Conflict.into());
            }
            if existing.state == BoostTaskState::CleanupPlanned {
                if existing
                    .cleanup_plan_expires_at
                    .is_none_or(|exp| exp >= input.now_utc)
                {
                    return Err(PluginError::Conflict.into());
                }
            } else if existing.state != BoostTaskState::RetainedOnly {
                return Err(PluginError::Denied.into());
            }
            if !existing.is_base_protection_eligible(input.now_utc)
                || (existing.cleanup_reconfirm_required && admission == CleanupAdmission::Automatic)
            {
                return Err(PluginError::Denied.into());
            }
            let expires_at = input
                .now_utc
                .checked_add(input.ttl_secs)
                .ok_or(PluginError::Invalid("cleanup expiry overflow"))?;
            let bound_paths =
                super::cleanup_auto::extract_prepare_paths(&input.cleanup_plan_json, receipt)?;
            let prepared_val = if let Some(ref paths) = bound_paths {
                let op_id = receipt.map_or(super::cleanup_auto::CLEANUP_ID_PLACEHOLDER, |m| {
                    m.operation_id
                });
                Some(super::cleanup_auto::validate_prepare_result_bounds(
                    &existing,
                    &input.cleanup_plan_handle,
                    existing.revision + 1,
                    Some(expires_at),
                    op_id,
                    paths,
                )?)
            } else {
                None
            };
            tx.execute(
                "UPDATE boost_task_facts
                 SET state = 'cleanup_planned', cleanup_plan_handle = ?3,
                     cleanup_plan_expires_at = ?4, cleanup_plan_json = ?5,
                     cleanup_progress_json = NULL,
                     revision = revision + 1, updated_at = ?6
                 WHERE task_fact_id = ?1 AND revision = ?2",
                params![
                    input.task_fact_id,
                    input.expected_revision,
                    input.cleanup_plan_handle,
                    expires_at,
                    input.cleanup_plan_json,
                    input.now_utc,
                ],
            )?;
            let updated = fetch_tf_by_id(&tx, &input.task_fact_id)?.ok_or(PluginError::NotFound)?;
            let result = if let (Some(meta), Some(val)) = (receipt, prepared_val) {
                let val_str = val.to_string();
                upsert_cleanup_receipt_in_tx(
                    &tx,
                    &UpsertCleanupReceiptInput {
                        operation_id: meta.operation_id,
                        attempt: meta.attempt,
                        kind: CleanupReceiptKind::Prepare,
                        origin: meta.origin,
                        plugin_id: &updated.plugin_id,
                        task_fact_id: &updated.task_fact_id,
                        downloader_id: updated.downloader_id,
                        plan_handle: Some(&input.cleanup_plan_handle),
                        plan_revision: Some(updated.revision),
                        plan_expires_at: updated.cleanup_plan_expires_at,
                        stage: CleanupReceiptStage::Prepared,
                        started: false,
                        absence_verified: false,
                        confirmed_manual: false,
                        paths_json: meta.paths_json,
                        file_identities_json: None,
                        deleted_paths_json: "[]",
                        retained_bytes_before: updated.retained_bytes,
                        result_json: Some(&val_str),
                        review_due_at: None,
                        now_utc: input.now_utc,
                    },
                )?;
                Some(val)
            } else {
                None
            };
            tx.commit()?;
            Ok((updated, result))
        })
    }

    pub fn record_reused_prepare_cleanup_receipt(
        &self,
        task_fact_id: &str,
        expected_revision: i64,
        plan_handle: &str,
        now_utc: i64,
        receipt: Option<&PrepareReceiptMeta<'_>>,
    ) -> Result<(BoostTaskFactRecord, Option<Value>), StoreError> {
        validate_non_empty(task_fact_id, "task_fact_id must not be empty")?;
        validate_non_empty(plan_handle, "plan_handle must not be empty")?;
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let existing = fetch_tf_by_id(&tx, task_fact_id)?.ok_or(PluginError::NotFound)?;
            if existing.revision != expected_revision
                || existing.state != BoostTaskState::CleanupPlanned
                || existing.cleanup_plan_handle.as_deref() != Some(plan_handle)
                || existing
                    .cleanup_plan_expires_at
                    .is_none_or(|exp| exp < now_utc)
            {
                return Err(PluginError::Conflict.into());
            }
            let result = if let Some(meta) = receipt {
                let paths = super::cleanup_auto::extract_prepare_paths("{}", Some(meta))?
                    .unwrap_or_default();
                let val = super::cleanup_auto::validate_prepare_result_bounds(
                    &existing,
                    plan_handle,
                    existing.revision,
                    existing.cleanup_plan_expires_at,
                    meta.operation_id,
                    &paths,
                )?;
                let val_str = val.to_string();
                upsert_cleanup_receipt_in_tx(
                    &tx,
                    &UpsertCleanupReceiptInput {
                        operation_id: meta.operation_id,
                        attempt: meta.attempt,
                        kind: CleanupReceiptKind::Prepare,
                        origin: meta.origin,
                        plugin_id: &existing.plugin_id,
                        task_fact_id: &existing.task_fact_id,
                        downloader_id: existing.downloader_id,
                        plan_handle: Some(plan_handle),
                        plan_revision: Some(existing.revision),
                        plan_expires_at: existing.cleanup_plan_expires_at,
                        stage: CleanupReceiptStage::Prepared,
                        started: false,
                        absence_verified: false,
                        confirmed_manual: false,
                        paths_json: meta.paths_json,
                        file_identities_json: None,
                        deleted_paths_json: "[]",
                        retained_bytes_before: existing.retained_bytes,
                        result_json: Some(&val_str),
                        review_due_at: None,
                        now_utc,
                    },
                )?;
                Some(val)
            } else {
                None
            };
            tx.commit()?;
            Ok((existing, result))
        })
    }

    pub fn record_boost_cleanup_progress_with_receipt(
        &self,
        input: &CleanupProgressWrite<'_>,
    ) -> Result<(), StoreError> {
        validate_non_empty(input.plan_handle, "cleanup_plan_handle must not be empty")?;
        serde_json::from_str::<Value>(input.progress_json)
            .map_err(|_| PluginError::Invalid("progress_json must be valid JSON"))?;
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let existing =
                fetch_tf_by_plan(&tx, input.plan_handle)?.ok_or(PluginError::NotFound)?;
            if existing.revision != input.plan_revision
                || existing.state != BoostTaskState::CleanupPlanned
            {
                return Err(PluginError::Conflict.into());
            }
            let is_partial = input.stage == CleanupReceiptStage::Partial;
            if !is_partial
                && existing.cleanup_reconfirm_required
                && input.admission != CleanupAdmission::ConfirmedManual
            {
                return Err(PluginError::Denied.into());
            }
            if super::cleanup_auto::other_executor_conflict(
                &tx,
                &existing.task_fact_id,
                input.plan_revision,
                input.operation_id,
                input.attempt,
                input.stage == CleanupReceiptStage::Entering,
            )? {
                return Err(PluginError::Conflict.into());
            }
            tx.execute(
                "UPDATE boost_task_facts
                 SET cleanup_progress_json = ?3,
                     cleanup_reconfirm_required = CASE WHEN ?5 = 1 THEN 1 ELSE cleanup_reconfirm_required END,
                     updated_at = ?4
                 WHERE task_fact_id = ?1 AND revision = ?2",
                params![
                    existing.task_fact_id,
                    input.plan_revision,
                    input.progress_json,
                    input.now_utc,
                    i64::from(is_partial),
                ],
            )?;
            upsert_cleanup_receipt_in_tx(
                &tx,
                &UpsertCleanupReceiptInput {
                    operation_id: input.operation_id,
                    attempt: input.attempt,
                    kind: CleanupReceiptKind::Delete,
                    origin: input.origin,
                    plugin_id: &existing.plugin_id,
                    task_fact_id: &existing.task_fact_id,
                    downloader_id: existing.downloader_id,
                    plan_handle: Some(input.plan_handle),
                    plan_revision: Some(input.plan_revision),
                    plan_expires_at: existing.cleanup_plan_expires_at,
                    stage: input.stage,
                    started: input.started,
                    absence_verified: input.absence_verified,
                    confirmed_manual: input.origin == CleanupReceiptOrigin::Manual
                        && input.admission == CleanupAdmission::ConfirmedManual,
                    paths_json: input.paths_json,
                    file_identities_json: input.file_identities_json,
                    deleted_paths_json: input.deleted_paths_json,
                    retained_bytes_before: input.retained_bytes_before,
                    result_json: None,
                    review_due_at: input.review_due_at,
                    now_utc: input.now_utc,
                },
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn complete_boost_cleanup_with_receipt(
        &self,
        cleanup_plan_handle: &str,
        expected_revision: i64,
        now_utc: i64,
        receipt: &CleanupSettleReceiptInput<'_>,
    ) -> Result<(BoostTaskFactRecord, Value), StoreError> {
        validate_non_empty(cleanup_plan_handle, "cleanup_plan_handle must not be empty")?;
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let existing =
                fetch_tf_by_plan(&tx, cleanup_plan_handle)?.ok_or(PluginError::NotFound)?;
            if existing.revision != expected_revision
                || existing.state != BoostTaskState::CleanupPlanned
                || existing
                    .cleanup_plan_expires_at
                    .is_none_or(|exp| exp < now_utc)
            {
                return Err(PluginError::Conflict.into());
            }
            if existing.cleanup_reconfirm_required
                && receipt.admission != CleanupAdmission::ConfirmedManual
            {
                return Err(PluginError::Denied.into());
            }
            let out = settle_cleanup_in_tx(
                &tx,
                &existing,
                cleanup_plan_handle,
                expected_revision,
                now_utc,
                receipt,
            )?;
            tx.commit()?;
            Ok(out)
        })
    }

    pub fn settle_boost_cleanup_reconciled_with_receipt(
        &self,
        cleanup_plan_handle: &str,
        expected_revision: i64,
        now_utc: i64,
        receipt: &CleanupSettleReceiptInput<'_>,
    ) -> Result<(BoostTaskFactRecord, Value), StoreError> {
        validate_non_empty(cleanup_plan_handle, "cleanup_plan_handle must not be empty")?;
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            if let Some(existing_rec) =
                fetch_cleanup_receipt(&tx, receipt.operation_id, receipt.attempt)?
                && existing_rec.stage == CleanupReceiptStage::Settled
                && let Some(ref raw_result) = existing_rec.result_json
            {
                if existing_rec.origin != receipt.origin
                    || existing_rec.plan_handle.as_deref() != Some(cleanup_plan_handle)
                {
                    return Err(PluginError::Conflict.into());
                }
                let tf = fetch_tf_by_id(&tx, &existing_rec.task_fact_id)?
                    .ok_or(PluginError::NotFound)?;
                let parsed: Value = serde_json::from_str(raw_result)?;
                tx.commit()?;
                return Ok((tf, parsed));
            }
            let existing =
                fetch_tf_by_plan(&tx, cleanup_plan_handle)?.ok_or(PluginError::NotFound)?;
            if existing.revision != expected_revision
                || existing.state != BoostTaskState::CleanupPlanned
            {
                return Err(PluginError::Conflict.into());
            }
            if existing.cleanup_reconfirm_required {
                let confirmed_prior =
                    fetch_cleanup_receipt(&tx, receipt.operation_id, receipt.attempt)?.is_some_and(
                        |r| {
                            let confirmed_entering = r.kind == CleanupReceiptKind::Delete
                                && r.stage == CleanupReceiptStage::Entering
                                && r.confirmed_manual
                                && !r.started
                                && !r.absence_verified
                                && receipt.deleted_paths.is_empty();
                            r.origin == CleanupReceiptOrigin::Manual
                                && (r.started || r.absence_verified || confirmed_entering)
                        },
                    );
                if !confirmed_prior {
                    return Err(PluginError::Denied.into());
                }
            }
            let out = settle_cleanup_in_tx(
                &tx,
                &existing,
                cleanup_plan_handle,
                expected_revision,
                now_utc,
                receipt,
            )?;
            tx.commit()?;
            Ok(out)
        })
    }
}

fn settle_cleanup_in_tx(
    tx: &Connection,
    existing: &BoostTaskFactRecord,
    cleanup_plan_handle: &str,
    expected_revision: i64,
    now_utc: i64,
    receipt: &CleanupSettleReceiptInput<'_>,
) -> Result<(BoostTaskFactRecord, Value), StoreError> {
    let prior_receipt = fetch_cleanup_receipt(tx, receipt.operation_id, receipt.attempt)?;
    if let Some(ref prior) = prior_receipt
        && (prior.origin != receipt.origin
            || prior.task_fact_id != existing.task_fact_id
            || prior.plan_handle.as_deref() != Some(cleanup_plan_handle)
            || prior.plan_revision != Some(expected_revision))
    {
        return Err(PluginError::Conflict.into());
    }
    let freed_bytes = prior_receipt
        .as_ref()
        .filter(|r| r.retained_bytes_before > 0)
        .map_or(existing.retained_bytes, |r| r.retained_bytes_before);
    let result = build_file_operation_result(
        receipt.operation_id,
        cleanup_plan_handle,
        &existing.task_fact_id,
        existing.downloader_id,
        receipt.deleted_paths,
        freed_bytes,
        now_utc,
        receipt.proof,
    );
    super::cleanup_auto::check_cleanup_result_size(&result)?;
    let result_str = result.to_string();
    let deleted_json = serde_json::to_string(receipt.deleted_paths)?;
    tx.execute(
        "UPDATE boost_task_facts
         SET state = 'cleaned', occupied_bytes = 0, retained_bytes = 0,
             cleanup_progress_json = NULL,
             cleanup_reconfirm_required = 0,
             revision = revision + 1, updated_at = ?3
         WHERE task_fact_id = ?1 AND revision = ?2",
        params![existing.task_fact_id, expected_revision, now_utc],
    )?;
    upsert_cleanup_receipt_in_tx(
        tx,
        &UpsertCleanupReceiptInput {
            operation_id: receipt.operation_id,
            attempt: receipt.attempt,
            kind: CleanupReceiptKind::Delete,
            origin: prior_receipt.as_ref().map_or(receipt.origin, |r| r.origin),
            plugin_id: &existing.plugin_id,
            task_fact_id: &existing.task_fact_id,
            downloader_id: existing.downloader_id,
            plan_handle: Some(cleanup_plan_handle),
            plan_revision: Some(expected_revision),
            plan_expires_at: existing.cleanup_plan_expires_at,
            stage: CleanupReceiptStage::Settled,
            started: prior_receipt.as_ref().is_some_and(|r| r.started),
            absence_verified: prior_receipt.as_ref().is_some_and(|r| r.absence_verified),
            confirmed_manual: prior_receipt.as_ref().is_some_and(|r| r.confirmed_manual),
            paths_json: receipt.paths_json,
            file_identities_json: receipt.file_identities_json,
            deleted_paths_json: &deleted_json,
            retained_bytes_before: freed_bytes,
            result_json: Some(&result_str),
            review_due_at: None,
            now_utc,
        },
    )?;
    let updated = fetch_tf_by_id(tx, &existing.task_fact_id)?.ok_or(PluginError::NotFound)?;
    Ok((updated, result))
}
