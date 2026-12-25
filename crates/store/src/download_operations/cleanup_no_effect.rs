use std::collections::HashSet;

use rusqlite::params;
use serde_json::Value;

use super::boost_facts::fetch_tf_by_id;
use super::cleanup_receipts::{
    BoostCleanupReceiptRecord, CleanupReceiptKind, CleanupReceiptStage, fetch_cleanup_receipt,
};
use super::validate_non_empty;
use crate::plugins::PluginError;
use crate::{Store, StoreError};

fn prior_deleted_set(plan_json: Option<&str>) -> HashSet<String> {
    let Some(raw) = plan_json else {
        return HashSet::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return HashSet::new();
    };
    val.get("prior_deleted_paths")
        .and_then(|v| serde_json::from_value::<HashSet<String>>(v.clone()).ok())
        .unwrap_or_default()
}

fn has_new_deleted_paths(deleted_json: &str, prior: &HashSet<String>) -> Result<bool, StoreError> {
    let list: Vec<String> = serde_json::from_str(deleted_json)
        .map_err(|_| PluginError::Invalid("invalid deleted_paths_json"))?;
    Ok(list.iter().any(|p| !prior.contains(p)))
}

fn progress_matches_receipt(
    raw: &str,
    rec: &BoostCleanupReceiptRecord,
    plan_handle: &str,
    plan_rev: i64,
) -> Option<Vec<String>> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let matches = val.get("operation_id").and_then(Value::as_str)
        == Some(rec.operation_id.as_str())
        && val.get("attempt").and_then(Value::as_i64) == Some(rec.attempt)
        && val.get("plan_handle").and_then(Value::as_str) == Some(plan_handle)
        && val.get("plan_revision").and_then(Value::as_i64) == Some(plan_rev);
    if !matches {
        return None;
    }
    val.get("deleted_paths")
        .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
        .or(Some(Vec::new()))
}

fn progress_has_start_or_deleted(
    raw: &str,
    rec: &BoostCleanupReceiptRecord,
    plan_handle: &str,
    plan_rev: i64,
) -> Option<bool> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let matches = val.get("operation_id").and_then(Value::as_str)
        == Some(rec.operation_id.as_str())
        && val.get("attempt").and_then(Value::as_i64) == Some(rec.attempt)
        && val.get("plan_handle").and_then(Value::as_str) == Some(plan_handle)
        && val.get("plan_revision").and_then(Value::as_i64) == Some(plan_rev);
    if !matches {
        return None;
    }
    let started = val.get("started").and_then(Value::as_bool) == Some(true);
    let absent = val.get("absence_verified").and_then(Value::as_bool) == Some(true);
    let has_deleted = val
        .get("deleted_paths")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    Some(started || absent || has_deleted)
}

fn check_no_effect_evidence(
    tx: &rusqlite::Connection,
    current: &BoostCleanupReceiptRecord,
    plan_handle: &str,
    plan_rev: i64,
    unstarted_entering: bool,
) -> Result<(), StoreError> {
    if unstarted_entering && (current.stage != CleanupReceiptStage::Entering || current.started) {
        return Err(PluginError::Conflict.into());
    }
    let tf = fetch_tf_by_id(tx, &current.task_fact_id)?;
    let prior = prior_deleted_set(tf.as_ref().and_then(|t| t.cleanup_plan_json.as_deref()));
    if unstarted_entering {
        let recorded: Vec<String> = serde_json::from_str(&current.deleted_paths_json)
            .map_err(|_| PluginError::Invalid("invalid deleted_paths_json"))?;
        if !recorded.is_empty() {
            return Err(PluginError::Conflict.into());
        }
        if let Some(ref tf_row) = tf
            && let Some(ref raw_prog) = tf_row.cleanup_progress_json
            && progress_has_start_or_deleted(raw_prog, current, plan_handle, plan_rev) == Some(true)
        {
            return Err(PluginError::Conflict.into());
        }
        return Ok(());
    }
    if has_new_deleted_paths(&current.deleted_paths_json, &prior)? {
        return Err(PluginError::Conflict.into());
    }
    if let Some(ref tf_row) = tf
        && let Some(ref raw_prog) = tf_row.cleanup_progress_json
        && let Some(prog_deleted) =
            progress_matches_receipt(raw_prog, current, plan_handle, plan_rev)
        && prog_deleted.iter().any(|p| !prior.contains(p))
    {
        return Err(PluginError::Conflict.into());
    }
    Ok(())
}

impl Store {
    /// Idempotently finalize a delete cleanup receipt with verified no side effects.
    /// Rejects downgrades from `settled`, `partial`, or `absence_verified` and clears
    /// `boost_task_facts.cleanup_progress_json` only when it belongs to this attempt.
    /// Returns `Ok(true)` if transitioned now, or `Ok(false)` if already `no_effect`.
    pub fn finish_cleanup_no_effect(
        &self,
        expected: &BoostCleanupReceiptRecord,
        now: i64,
    ) -> Result<bool, StoreError> {
        validate_non_empty(&expected.operation_id, "operation_id must not be empty")?;
        validate_non_empty(&expected.task_fact_id, "task_fact_id must not be empty")?;
        if expected.kind != CleanupReceiptKind::Delete || expected.attempt < 1 {
            return Err(PluginError::Invalid("expected delete cleanup receipt").into());
        }
        let plan_handle = expected
            .plan_handle
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or(PluginError::Invalid("missing plan_handle"))?;
        let plan_rev = expected
            .plan_revision
            .filter(|&r| r > 0)
            .ok_or(PluginError::Invalid("missing plan_revision"))?;
        let unstarted_entering =
            expected.stage == CleanupReceiptStage::Entering && !expected.started;

        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let current = fetch_cleanup_receipt(&tx, &expected.operation_id, expected.attempt)?
                .ok_or(PluginError::NotFound)?;
            if current.kind != CleanupReceiptKind::Delete
                || current.origin != expected.origin
                || current.task_fact_id != expected.task_fact_id
                || current.downloader_id != expected.downloader_id
                || current.plan_handle.as_deref() != Some(plan_handle)
                || current.plan_revision != Some(plan_rev)
            {
                return Err(PluginError::Conflict.into());
            }
            if current.stage == CleanupReceiptStage::NoEffect && !current.absence_verified {
                clear_matching_progress(&tx, &current, plan_handle, plan_rev, now)?;
                tx.commit()?;
                return Ok(false);
            }
            if current.absence_verified
                || !matches!(
                    current.stage,
                    CleanupReceiptStage::Entering | CleanupReceiptStage::Deleting
                )
            {
                return Err(PluginError::Conflict.into());
            }
            check_no_effect_evidence(&tx, &current, plan_handle, plan_rev, unstarted_entering)?;

            let update_sql = if unstarted_entering {
                "UPDATE boost_cleanup_receipts
                 SET stage = 'no_effect', review_due_at = NULL, updated_at = ?6
                 WHERE operation_id = ?1 AND attempt = ?2 AND task_fact_id = ?3
                   AND plan_handle = ?4 AND plan_revision = ?5
                   AND kind = 'delete'
                   AND stage = 'entering' AND started = 0 AND absence_verified = 0"
            } else {
                "UPDATE boost_cleanup_receipts
                 SET stage = 'no_effect', review_due_at = NULL, updated_at = ?6
                 WHERE operation_id = ?1 AND attempt = ?2 AND task_fact_id = ?3
                   AND plan_handle = ?4 AND plan_revision = ?5
                   AND kind = 'delete'
                   AND stage IN ('entering','deleting')
                   AND absence_verified = 0"
            };
            let changed = tx.execute(
                update_sql,
                params![
                    current.operation_id,
                    current.attempt,
                    current.task_fact_id,
                    plan_handle,
                    plan_rev,
                    now.max(0),
                ],
            )?;
            if changed == 0 {
                let recheck = fetch_cleanup_receipt(&tx, &expected.operation_id, expected.attempt)?;
                if let Some(ref r) = recheck
                    && r.stage == CleanupReceiptStage::NoEffect
                    && !r.absence_verified
                    && r.origin == expected.origin
                    && r.task_fact_id == expected.task_fact_id
                    && r.plan_handle.as_deref() == Some(plan_handle)
                    && r.plan_revision == Some(plan_rev)
                {
                    clear_matching_progress(&tx, r, plan_handle, plan_rev, now)?;
                    tx.commit()?;
                    return Ok(false);
                }
                return Err(PluginError::Conflict.into());
            }

            clear_matching_progress(&tx, &current, plan_handle, plan_rev, now)?;
            tx.commit()?;
            Ok(true)
        })
    }
}

fn clear_matching_progress(
    tx: &rusqlite::Connection,
    rec: &BoostCleanupReceiptRecord,
    plan_handle: &str,
    plan_rev: i64,
    now: i64,
) -> Result<(), StoreError> {
    let Some(tf) = fetch_tf_by_id(tx, &rec.task_fact_id)? else {
        return Ok(());
    };
    let Some(ref raw_prog) = tf.cleanup_progress_json else {
        return Ok(());
    };
    if progress_matches_receipt(raw_prog, rec, plan_handle, plan_rev).is_none() {
        return Ok(());
    }
    tx.execute(
        "UPDATE boost_task_facts
         SET cleanup_progress_json = NULL, updated_at = ?3
         WHERE task_fact_id = ?1 AND revision = ?2
           AND cleanup_progress_json = ?4",
        params![tf.task_fact_id, tf.revision, now.max(0), raw_prog],
    )?;
    Ok(())
}
