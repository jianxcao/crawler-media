use domain::DownloaderId;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

use super::cleanup_receipts::{
    BoostCleanupReceiptRecord, CleanupReceiptStage, PrepareReceiptMeta, RECEIPT_COLS,
    UpsertCleanupReceiptInput, build_file_operation_result, map_receipt,
};
use super::types::BoostTaskFactRecord;
use crate::plugins::PluginError;
use crate::{Store, StoreError};

/// Backoff applied when an automatic cleanup receipt cannot be observed yet
/// (for example when its storage root is temporarily unavailable).
pub const AUTO_CLEANUP_REVIEW_BACKOFF_SECS: i64 = 60;

/// Fixed 36-byte UUID placeholder used to reserve operation/plan ID length
/// when prechecking worst-case cleanup result serialization size.
pub const CLEANUP_ID_PLACEHOLDER: &str = "00000000-0000-0000-0000-000000000000";

pub fn check_cleanup_result_size(value: &Value) -> Result<(), StoreError> {
    if serde_json::to_vec(value)?.len() > crate::plugins::MAX_COMMAND_RESULT_BYTES {
        return Err(PluginError::Invalid("cleanup result too large").into());
    }
    Ok(())
}

pub fn check_delete_result_upper_bound(
    operation_id: &str,
    plan_handle: &str,
    task_fact_id: &str,
    downloader_id: DownloaderId,
    paths: &[String],
    retained_bytes: i64,
) -> Result<(), StoreError> {
    let worst = build_file_operation_result(
        operation_id,
        plan_handle,
        task_fact_id,
        downloader_id,
        paths,
        retained_bytes.max(0),
        i64::MAX,
        "host-fs-verified",
    );
    check_cleanup_result_size(&worst)
}

pub fn check_prepare_result_upper_bound(
    plan_handle: &str,
    task_fact_id: &str,
    plan_revision: i64,
    expires_at: Option<i64>,
    paths: &[String],
) -> Result<Value, StoreError> {
    let val = json!({
        "plan_handle": plan_handle,
        "task_id": task_fact_id,
        "revision": plan_revision,
        "expires_at": expires_at,
        "paths": paths,
    });
    check_cleanup_result_size(&val)?;
    Ok(val)
}

pub(super) fn validate_prepare_result_bounds(
    tf: &BoostTaskFactRecord,
    plan_handle: &str,
    plan_revision: i64,
    expires_at: Option<i64>,
    operation_id: &str,
    paths: &[String],
) -> Result<Value, StoreError> {
    let val = check_prepare_result_upper_bound(
        plan_handle,
        &tf.task_fact_id,
        plan_revision,
        expires_at,
        paths,
    )?;
    check_delete_result_upper_bound(
        operation_id,
        plan_handle,
        &tf.task_fact_id,
        tf.downloader_id,
        paths,
        tf.retained_bytes,
    )?;
    Ok(val)
}

pub(super) fn extract_prepare_paths(
    plan_json: &str,
    receipt: Option<&PrepareReceiptMeta<'_>>,
) -> Result<Option<Vec<String>>, StoreError> {
    if let Some(meta) = receipt {
        let paths: Vec<String> = serde_json::from_str(meta.paths_json)
            .map_err(|_| PluginError::Invalid("paths_json must be a JSON string array"))?;
        return Ok(Some(paths));
    }
    let val: Value = serde_json::from_str(plan_json)
        .map_err(|_| PluginError::Invalid("cleanup_plan_json must be valid JSON"))?;
    let Some(raw_paths) = val.get("paths") else {
        return Ok(None);
    };
    let paths: Vec<String> = serde_json::from_value(raw_paths.clone())
        .map_err(|_| PluginError::Invalid("cleanup_plan_json paths must be a JSON string array"))?;
    Ok(Some(paths))
}

pub(super) fn other_executor_conflict(
    tx: &Connection,
    task_fact_id: &str,
    plan_revision: i64,
    operation_id: &str,
    attempt: i64,
    entering: bool,
) -> Result<bool, StoreError> {
    let sql = if entering {
        "SELECT EXISTS(
            SELECT 1 FROM boost_cleanup_receipts
            WHERE task_fact_id = ?1 AND plan_revision = ?2
              AND stage IN ('entering','deleting','absence_verified','partial','settled')
              AND NOT (operation_id = ?3 AND attempt = ?4)
        )"
    } else {
        "SELECT EXISTS(
            SELECT 1 FROM boost_cleanup_receipts
            WHERE task_fact_id = ?1 AND plan_revision = ?2
              AND stage IN ('entering','deleting','absence_verified')
              AND NOT (operation_id = ?3 AND attempt = ?4)
        )"
    };
    Ok(tx.query_row(
        sql,
        params![task_fact_id, plan_revision, operation_id, attempt],
        |r| r.get(0),
    )?)
}

pub(super) fn validate_receipt_transition(
    existing: &BoostCleanupReceiptRecord,
    input: &UpsertCleanupReceiptInput<'_>,
) -> Result<(), StoreError> {
    if existing.origin != input.origin
        || existing.kind != input.kind
        || existing.task_fact_id != input.task_fact_id
        || existing.downloader_id != input.downloader_id
    {
        return Err(PluginError::Conflict.into());
    }
    if existing.plan_handle.is_some()
        && input.plan_handle.is_some()
        && existing.plan_handle.as_deref() != input.plan_handle
    {
        return Err(PluginError::Conflict.into());
    }
    if existing.plan_revision.is_some()
        && input.plan_revision.is_some()
        && existing.plan_revision != input.plan_revision
    {
        return Err(PluginError::Conflict.into());
    }
    if existing.stage == CleanupReceiptStage::Settled && input.stage != CleanupReceiptStage::Settled
    {
        return Err(PluginError::Conflict.into());
    }
    if existing.stage == CleanupReceiptStage::NoEffect
        && input.stage != CleanupReceiptStage::NoEffect
    {
        return Err(PluginError::Conflict.into());
    }
    if existing.stage == CleanupReceiptStage::Partial
        && matches!(
            input.stage,
            CleanupReceiptStage::Entering
                | CleanupReceiptStage::Deleting
                | CleanupReceiptStage::NoEffect
        )
    {
        return Err(PluginError::Conflict.into());
    }
    Ok(())
}

impl Store {
    pub fn due_auto_cleanup_receipts(
        &self,
        now: i64,
        limit: usize,
    ) -> Result<Vec<BoostCleanupReceiptRecord>, StoreError> {
        self.due_auto_cleanup_receipts_after(now, None, limit)
    }

    pub fn due_auto_cleanup_receipts_after(
        &self,
        now: i64,
        after: Option<(i64, &str, i64)>,
        limit: usize,
    ) -> Result<Vec<BoostCleanupReceiptRecord>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let lim = i64::try_from(limit.min(500)).unwrap_or(500);
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let rows = if let Some((after_due, after_op, after_attempt)) = after {
                let mut stmt = tx.prepare(&format!(
                    "SELECT {RECEIPT_COLS} FROM boost_cleanup_receipts
                     WHERE origin = 'auto'
                       AND stage IN ('entering','deleting','absence_verified')
                       AND review_due_at IS NOT NULL
                       AND review_due_at <= ?1
                       AND (review_due_at, operation_id, attempt) > (?2, ?3, ?4)
                     ORDER BY review_due_at, operation_id, attempt
                     LIMIT ?5"
                ))?;
                stmt.query_map(
                    params![now, after_due, after_op, after_attempt, lim],
                    map_receipt,
                )?
                .collect::<Result<Vec<_>, _>>()?
            } else {
                let mut stmt = tx.prepare(&format!(
                    "SELECT {RECEIPT_COLS} FROM boost_cleanup_receipts
                     WHERE origin = 'auto'
                       AND stage IN ('entering','deleting','absence_verified')
                       AND review_due_at IS NOT NULL
                       AND review_due_at <= ?1
                     ORDER BY review_due_at, operation_id, attempt
                     LIMIT ?2"
                ))?;
                stmt.query_map(params![now, lim], map_receipt)?
                    .collect::<Result<Vec<_>, _>>()?
            };
            tx.commit()?;
            Ok(rows)
        })
    }

    pub fn defer_auto_cleanup_receipt_review(
        &self,
        expected: &BoostCleanupReceiptRecord,
        next_due_at: i64,
        now: i64,
    ) -> Result<bool, StoreError> {
        let plan_handle = expected
            .plan_handle
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or(PluginError::Invalid("missing plan_handle"))?;
        let plan_rev = expected
            .plan_revision
            .filter(|&r| r > 0)
            .ok_or(PluginError::Invalid("missing plan_revision"))?;
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let changed = tx.execute(
                "UPDATE boost_cleanup_receipts
                 SET review_due_at = ?6, updated_at = ?7
                 WHERE operation_id = ?1 AND attempt = ?2 AND task_fact_id = ?3
                   AND plan_handle = ?4 AND plan_revision = ?5
                   AND origin = 'auto' AND kind = 'delete'
                   AND stage IN ('entering','deleting','absence_verified')",
                params![
                    expected.operation_id,
                    expected.attempt,
                    expected.task_fact_id,
                    plan_handle,
                    plan_rev,
                    next_due_at.max(0),
                    now.max(0),
                ],
            )?;
            tx.commit()?;
            Ok(changed > 0)
        })
    }
}
