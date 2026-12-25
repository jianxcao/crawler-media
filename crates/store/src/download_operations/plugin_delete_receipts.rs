use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;

use super::boost_facts::{fetch_tf_by_id, json_has_delete_intent_status};
use super::types::{BoostProtectionState, BoostTaskFactRecord, BoostTaskState};
use super::validate_non_empty;
use crate::plugins::PluginError;
use crate::{Store, StoreError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteIntentOrigin {
    Plugin,
    Http,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginDeleteTaskReceiptStatus {
    Pending,
    Settled,
    NoEffect,
}

impl PluginDeleteTaskReceiptStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Settled => "settled",
            Self::NoEffect => "no_effect",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, &'static str> {
        match raw {
            "pending" => Ok(Self::Pending),
            "settled" => Ok(Self::Settled),
            "no_effect" => Ok(Self::NoEffect),
            _ => Err("invalid plugin delete task receipt status"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginDeleteTaskReceiptRecord {
    pub operation_id: String,
    pub attempt: i64,
    pub plugin_id: String,
    pub generation: i64,
    pub task_fact_id: String,
    pub staged_revision: i64,
    pub intent_json: String,
    pub status: PluginDeleteTaskReceiptStatus,
    pub result_json: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug)]
pub struct StagePluginDeleteReceiptInput<'a> {
    pub operation_id: &'a str,
    pub attempt: i64,
    pub plugin_id: &'a str,
    pub generation: i64,
    pub task_fact_id: &'a str,
    pub expected_revision: i64,
    pub delete_intent_json: &'a str,
    pub now_utc: i64,
}

#[derive(Clone, Debug)]
pub struct SettlePluginDeleteReceiptInput<'a> {
    pub operation_id: &'a str,
    pub attempt: i64,
    pub task_fact_id: &'a str,
    pub expected_revision: i64,
    pub retained_bytes: i64,
    pub finalized_json: &'a str,
    pub clear_hold_protection: bool,
    pub now_utc: i64,
}

const RECEIPT_COLS: &str = "operation_id, attempt, plugin_id, generation, task_fact_id,
    staged_revision, intent_json, status, result_json, created_at, updated_at";

fn map_receipt(row: &rusqlite::Row<'_>) -> rusqlite::Result<PluginDeleteTaskReceiptRecord> {
    let status_raw: String = row.get(7)?;
    let status = PluginDeleteTaskReceiptStatus::parse(&status_raw)
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(PluginDeleteTaskReceiptRecord {
        operation_id: row.get(0)?,
        attempt: row.get(1)?,
        plugin_id: row.get(2)?,
        generation: row.get(3)?,
        task_fact_id: row.get(4)?,
        staged_revision: row.get(5)?,
        intent_json: row.get(6)?,
        status,
        result_json: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

fn fetch_receipt_in_tx(
    conn: &Connection,
    operation_id: &str,
    attempt: i64,
) -> Result<Option<PluginDeleteTaskReceiptRecord>, StoreError> {
    conn.query_row(
        &format!(
            "SELECT {RECEIPT_COLS} FROM plugin_delete_task_receipts
             WHERE operation_id = ?1 AND attempt = ?2"
        ),
        params![operation_id, attempt],
        map_receipt,
    )
    .optional()
    .map_err(Into::into)
}

pub(super) fn validate_delete_intent_json(delete_intent_json: &str) -> Result<(), StoreError> {
    let parsed: serde_json::Value = serde_json::from_str(delete_intent_json)
        .map_err(|_| PluginError::Invalid("delete_intent_json must be valid JSON"))?;
    if parsed
        .get("delete_intent")
        .and_then(|v| v.get("status"))
        .and_then(|v| v.as_str())
        != Some("pending")
    {
        return Err(
            PluginError::Invalid("delete_intent_json must have pending delete_intent").into(),
        );
    }
    Ok(())
}

pub(super) fn validate_finalized_retained_json(finalized_json: &str) -> Result<String, StoreError> {
    let parsed: serde_json::Value = serde_json::from_str(finalized_json)
        .map_err(|_| PluginError::Invalid("finalized_json must be valid JSON"))?;
    let target_status = parsed
        .get("delete_intent")
        .and_then(|v| v.get("status"))
        .and_then(|v| v.as_str());
    match target_status {
        Some(status @ ("completed" | "awaiting_file_removal")) => Ok(status.to_string()),
        _ => Err(PluginError::Invalid(
            "finalized_json must have completed or awaiting_file_removal delete_intent",
        )
        .into()),
    }
}

pub(super) fn should_clear_hold_protection(
    existing: &BoostTaskFactRecord,
    clear_hold_protection: bool,
    now_utc: i64,
) -> bool {
    clear_hold_protection
        && existing.state == BoostTaskState::Downloading
        && existing.hr_active == Some(false)
        && !existing.hr_until.is_some_and(|u| u > now_utc)
        && ((existing.protection_state == BoostProtectionState::Protected
            && existing.protection_reason.as_deref() == Some("hold-active"))
            || (existing.protection_state == BoostProtectionState::Eligible
                && existing.hold_until.is_some()))
}

pub(super) fn has_open_receipt(tx: &Connection, task_id: &str) -> Result<bool, StoreError> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM plugin_delete_task_receipts
         WHERE task_fact_id = ?1 AND status = 'pending')",
        [task_id],
        |row| row.get(0),
    )?)
}

pub(super) fn pending_receipts_match_task(
    tx: &Connection,
    task_id: &str,
    expected_rev: i64,
    expected_plan_json: &str,
) -> Result<bool, StoreError> {
    let (total, matched): (i64, i64) = tx.query_row(
        "SELECT COUNT(*),
                COALESCE(SUM(CASE WHEN staged_revision = ?2 AND intent_json = ?3 THEN 1 ELSE 0 END), 0)
         FROM plugin_delete_task_receipts
         WHERE task_fact_id = ?1 AND status = 'pending'",
        params![task_id, expected_rev, expected_plan_json],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(total > 0 && total == matched)
}

pub(super) fn stage_delete_intent_in_tx(
    tx: &Connection,
    task_fact_id: &str,
    expected_revision: i64,
    delete_intent_json: &str,
    origin: DeleteIntentOrigin,
    now_utc: i64,
) -> Result<BoostTaskFactRecord, StoreError> {
    let existing = fetch_tf_by_id(tx, task_fact_id)?.ok_or(PluginError::NotFound)?;
    if existing.revision != expected_revision
        || !matches!(
            existing.state,
            BoostTaskState::Downloading | BoostTaskState::Seeding | BoostTaskState::Paused
        )
    {
        return Err(PluginError::Conflict.into());
    }
    let plugin = matches!(origin, DeleteIntentOrigin::Plugin);
    if has_open_receipt(tx, task_fact_id)?
        || (plugin
            && json_has_delete_intent_status(existing.cleanup_plan_json.as_deref(), "pending"))
    {
        return Err(PluginError::Conflict.into());
    }
    if !plugin && existing.cleanup_plan_json.as_deref() == Some(delete_intent_json) {
        return Ok(existing);
    }
    tx.execute(
        "UPDATE boost_task_facts
         SET cleanup_plan_json = ?3, revision = revision + 1, updated_at = ?4
         WHERE task_fact_id = ?1 AND revision = ?2",
        params![task_fact_id, expected_revision, delete_intent_json, now_utc],
    )?;
    fetch_tf_by_id(tx, task_fact_id)?.ok_or_else(|| PluginError::NotFound.into())
}

fn update_retained_and_ownership_in_tx(
    tx: &Connection,
    existing: &BoostTaskFactRecord,
    retained_bytes: i64,
    retained_paths_json: Option<&str>,
    clear_hold_protection: bool,
    update_ownership: bool,
    now_utc: i64,
) -> Result<BoostTaskFactRecord, StoreError> {
    if should_clear_hold_protection(existing, clear_hold_protection, now_utc) {
        tx.execute(
            "UPDATE boost_task_facts
             SET state = 'retained_only', occupied_bytes = 0, retained_bytes = ?3,
                 hold_until = NULL, protection_state = 'eligible', protection_reason = NULL,
                 cleanup_plan_json = COALESCE(?4, cleanup_plan_json),
                 revision = revision + 1, updated_at = ?5
             WHERE task_fact_id = ?1 AND revision = ?2",
            params![
                existing.task_fact_id,
                existing.revision,
                retained_bytes,
                retained_paths_json,
                now_utc
            ],
        )?;
    } else {
        tx.execute(
            "UPDATE boost_task_facts
             SET state = 'retained_only', occupied_bytes = 0, retained_bytes = ?3,
                 cleanup_plan_json = COALESCE(?4, cleanup_plan_json),
                 revision = revision + 1, updated_at = ?5
             WHERE task_fact_id = ?1 AND revision = ?2",
            params![
                existing.task_fact_id,
                existing.revision,
                retained_bytes,
                retained_paths_json,
                now_utc
            ],
        )?;
    }
    if update_ownership {
        tx.execute(
            "UPDATE download_ownership
             SET ownership_state = 'deleted', revision = revision + 1, updated_at = ?3
             WHERE downloader_id = ?1 AND ownership_tag = ?2",
            params![
                existing.downloader_id.to_string(),
                existing.ownership_tag,
                now_utc
            ],
        )?;
    }
    fetch_tf_by_id(tx, &existing.task_fact_id)?.ok_or_else(|| PluginError::NotFound.into())
}

pub(super) fn mark_retained_in_tx(
    tx: &Connection,
    task_fact_id: &str,
    expected_revision: i64,
    retained_bytes: i64,
    retained_paths_json: Option<&str>,
    clear_hold_protection: bool,
    now_utc: i64,
) -> Result<BoostTaskFactRecord, StoreError> {
    let existing = fetch_tf_by_id(tx, task_fact_id)?.ok_or(PluginError::NotFound)?;
    if existing.revision != expected_revision
        || !matches!(
            existing.state,
            BoostTaskState::Downloading | BoostTaskState::Seeding | BoostTaskState::Paused
        )
    {
        return Err(PluginError::Conflict.into());
    }
    let updated = update_retained_and_ownership_in_tx(
        tx,
        &existing,
        retained_bytes,
        retained_paths_json,
        clear_hold_protection,
        true,
        now_utc,
    )?;
    settle_matching_pending_receipts_in_tx(tx, &updated, existing.revision, now_utc)?;
    Ok(updated)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn finalize_retained_from_intent_in_tx(
    tx: &Connection,
    task_fact_id: &str,
    expected_revision: Option<i64>,
    retained_bytes: i64,
    finalized_json: &str,
    target_status: &str,
    clear_hold_protection: bool,
    now_utc: i64,
) -> Result<BoostTaskFactRecord, StoreError> {
    let existing = fetch_tf_by_id(tx, task_fact_id)?.ok_or(PluginError::NotFound)?;
    if existing.state == BoostTaskState::RetainedOnly
        && json_has_delete_intent_status(existing.cleanup_plan_json.as_deref(), "completed")
    {
        return Ok(existing);
    }
    let from_active_pending =
        matches!(
            existing.state,
            BoostTaskState::Downloading | BoostTaskState::Seeding | BoostTaskState::Paused
        ) && json_has_delete_intent_status(existing.cleanup_plan_json.as_deref(), "pending");
    let close_awaiting_retained = existing.state == BoostTaskState::RetainedOnly
        && target_status == "completed"
        && json_has_delete_intent_status(
            existing.cleanup_plan_json.as_deref(),
            "awaiting_file_removal",
        );
    if (!from_active_pending && !close_awaiting_retained)
        || expected_revision.is_some_and(|rev| existing.revision != rev)
    {
        return Err(PluginError::Conflict.into());
    }
    let eff_retained = if close_awaiting_retained {
        existing.retained_bytes
    } else {
        retained_bytes
    };
    let updated = update_retained_and_ownership_in_tx(
        tx,
        &existing,
        eff_retained,
        Some(finalized_json),
        from_active_pending && clear_hold_protection,
        from_active_pending,
        now_utc,
    )?;
    if from_active_pending && target_status == "completed" {
        settle_matching_pending_receipts_in_tx(tx, &updated, existing.revision, now_utc)?;
    }
    Ok(updated)
}

pub(super) fn build_delete_task_result_json(updated: &BoostTaskFactRecord) -> String {
    json!({
        "task_id": updated.task_fact_id,
        "downloader_id": updated.downloader_id.to_string(),
        "info_hash": updated.info_hash,
        "retained_bytes": updated.retained_bytes,
        "revision": updated.revision,
    })
    .to_string()
}

pub(super) fn settle_matching_pending_receipts_in_tx(
    tx: &Connection,
    updated: &BoostTaskFactRecord,
    staged_revision: i64,
    now_utc: i64,
) -> Result<String, StoreError> {
    let result_json = build_delete_task_result_json(updated);
    tx.execute(
        "UPDATE plugin_delete_task_receipts
         SET status = 'settled', result_json = ?3, updated_at = ?4
         WHERE task_fact_id = ?1 AND staged_revision = ?2 AND status = 'pending'",
        params![updated.task_fact_id, staged_revision, result_json, now_utc],
    )?;
    Ok(result_json)
}

fn validate_settle_input(input: &SettlePluginDeleteReceiptInput<'_>) -> Result<(), StoreError> {
    validate_non_empty(input.operation_id, "operation_id must not be empty")?;
    validate_non_empty(input.task_fact_id, "task_fact_id must not be empty")?;
    if input.attempt < 1 {
        return Err(PluginError::Invalid("attempt must be >= 1").into());
    }
    if input.retained_bytes < 0 {
        return Err(PluginError::Invalid("retained_bytes must be >= 0").into());
    }
    Ok(())
}

impl Store {
    /// Atomically stage a boost delete intent on `boost_task_facts` and insert a
    /// pending standalone `plugin_delete_task_receipts` row in one `subscribe.db`
    /// transaction. Fails closed before any downloader RPC is issued.
    pub fn stage_boost_task_delete_intent_with_receipt(
        &self,
        input: &StagePluginDeleteReceiptInput<'_>,
    ) -> Result<BoostTaskFactRecord, StoreError> {
        validate_non_empty(input.operation_id, "operation_id must not be empty")?;
        validate_non_empty(input.plugin_id, "plugin_id must not be empty")?;
        validate_non_empty(input.task_fact_id, "task_fact_id must not be empty")?;
        if input.attempt < 1 || input.generation < 1 {
            return Err(PluginError::Invalid("attempt and generation must be >= 1").into());
        }
        validate_delete_intent_json(input.delete_intent_json)?;
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let updated = stage_delete_intent_in_tx(
                &tx,
                input.task_fact_id,
                input.expected_revision,
                input.delete_intent_json,
                DeleteIntentOrigin::Plugin,
                input.now_utc,
            )?;
            tx.execute(
                "INSERT INTO plugin_delete_task_receipts (
                    operation_id, attempt, plugin_id, generation, task_fact_id,
                    staged_revision, intent_json, status, result_json, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', NULL, ?8, ?8)",
                params![
                    input.operation_id,
                    input.attempt,
                    input.plugin_id,
                    input.generation,
                    input.task_fact_id,
                    updated.revision,
                    input.delete_intent_json,
                    input.now_utc,
                ],
            )?;
            tx.commit()?;
            Ok(updated)
        })
    }

    /// Atomically transition a staged active boost task to `retained_only` and settle
    /// its matching pending standalone receipt (plus any other pending receipt on the
    /// same `(task_fact_id, staged_revision)`).
    pub fn mark_boost_task_retained_with_receipt(
        &self,
        input: &SettlePluginDeleteReceiptInput<'_>,
    ) -> Result<BoostTaskFactRecord, StoreError> {
        validate_settle_input(input)?;
        validate_finalized_retained_json(input.finalized_json)?;
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let receipt = fetch_receipt_in_tx(&tx, input.operation_id, input.attempt)?
                .ok_or(PluginError::NotFound)?;
            if receipt.status != PluginDeleteTaskReceiptStatus::Pending
                || receipt.task_fact_id != input.task_fact_id
                || receipt.staged_revision != input.expected_revision
            {
                return Err(PluginError::Conflict.into());
            }
            let updated = mark_retained_in_tx(
                &tx,
                input.task_fact_id,
                input.expected_revision,
                input.retained_bytes,
                Some(input.finalized_json),
                input.clear_hold_protection,
                input.now_utc,
            )?;
            tx.commit()?;
            Ok(updated)
        })
    }

    /// Atomically finalize a pending staged delete intent into `retained_only` during
    /// standalone command reconciliation, or replay the already-settled receipt JSON.
    pub fn finalize_boost_task_retained_from_intent_with_receipt(
        &self,
        input: &SettlePluginDeleteReceiptInput<'_>,
    ) -> Result<(BoostTaskFactRecord, String), StoreError> {
        validate_settle_input(input)?;
        let target_status = validate_finalized_retained_json(input.finalized_json)?;
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let receipt = fetch_receipt_in_tx(&tx, input.operation_id, input.attempt)?
                .ok_or(PluginError::NotFound)?;
            if receipt.status == PluginDeleteTaskReceiptStatus::Settled {
                let result_json = receipt
                    .result_json
                    .ok_or(PluginError::Invalid("settled receipt missing result_json"))?;
                let tf =
                    fetch_tf_by_id(&tx, &receipt.task_fact_id)?.ok_or(PluginError::NotFound)?;
                tx.commit()?;
                return Ok((tf, result_json));
            }
            if receipt.status != PluginDeleteTaskReceiptStatus::Pending
                || receipt.task_fact_id != input.task_fact_id
                || receipt.staged_revision != input.expected_revision
            {
                return Err(PluginError::Conflict.into());
            }
            let updated = finalize_retained_from_intent_in_tx(
                &tx,
                input.task_fact_id,
                Some(input.expected_revision),
                input.retained_bytes,
                input.finalized_json,
                &target_status,
                input.clear_hold_protection,
                input.now_utc,
            )?;
            let result_json = build_delete_task_result_json(&updated);
            tx.execute(
                "UPDATE plugin_delete_task_receipts
                 SET status = 'settled', result_json = ?3, updated_at = ?4
                 WHERE operation_id = ?1 AND attempt = ?2 AND status = 'pending'",
                params![
                    input.operation_id,
                    input.attempt,
                    result_json,
                    input.now_utc
                ],
            )?;
            tx.commit()?;
            Ok((updated, result_json))
        })
    }

    pub fn get_plugin_delete_task_receipt(
        &self,
        operation_id: &str,
        attempt: i64,
    ) -> Result<Option<PluginDeleteTaskReceiptRecord>, StoreError> {
        validate_non_empty(operation_id, "operation_id must not be empty")?;
        if attempt < 1 {
            return Err(PluginError::Invalid("attempt must be >= 1").into());
        }
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let row = fetch_receipt_in_tx(&tx, operation_id, attempt)?;
            tx.commit()?;
            Ok(row)
        })
    }

    /// Atomically revert a staged unsent boost delete intent (e.g. Transmission
    /// rejected a stale pinned session before transmitting the RPC) and mark the
    /// matching standalone receipt as `no_effect`. Replays succeed idempotently
    /// when the same receipt is already `no_effect`.
    pub fn abort_unsent_boost_delete(
        &self,
        fact: &BoostTaskFactRecord,
        receipt: Option<(&str, i64)>,
        previous_plan: Option<&str>,
        now_utc: i64,
    ) -> Result<(), StoreError> {
        validate_non_empty(&fact.task_fact_id, "task_fact_id must not be empty")?;
        let Some(staged_plan) = fact.cleanup_plan_json.as_deref() else {
            return Err(PluginError::Invalid("fact missing staged cleanup_plan_json").into());
        };
        validate_delete_intent_json(staged_plan)?;
        if let Some((op_id, attempt)) = receipt {
            validate_non_empty(op_id, "operation_id must not be empty")?;
            if attempt < 1 {
                return Err(PluginError::Invalid("attempt must be >= 1").into());
            }
        }
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            if let Some((op_id, attempt)) = receipt {
                let rec = fetch_receipt_in_tx(&tx, op_id, attempt)?.ok_or(PluginError::NotFound)?;
                let matches_fact = rec.task_fact_id == fact.task_fact_id
                    && rec.staged_revision == fact.revision
                    && rec.intent_json == staged_plan;
                if rec.status == PluginDeleteTaskReceiptStatus::NoEffect && matches_fact {
                    tx.commit()?;
                    return Ok(());
                }
                if rec.status != PluginDeleteTaskReceiptStatus::Pending || !matches_fact {
                    return Err(PluginError::Conflict.into());
                }
            } else if has_open_receipt(&tx, &fact.task_fact_id)? {
                return Err(PluginError::Conflict.into());
            }
            let fact_changed = tx.execute(
                "UPDATE boost_task_facts
                 SET cleanup_plan_json = ?4, revision = revision + 1, updated_at = ?5
                 WHERE task_fact_id = ?1 AND revision = ?2 AND cleanup_plan_json IS ?3
                   AND state IN ('downloading','seeding','paused')",
                params![
                    fact.task_fact_id,
                    fact.revision,
                    fact.cleanup_plan_json.as_deref(),
                    previous_plan,
                    now_utc,
                ],
            )?;
            if fact_changed != 1 {
                return Err(PluginError::Conflict.into());
            }
            if let Some((op_id, attempt)) = receipt {
                let receipt_changed = tx.execute(
                    "UPDATE plugin_delete_task_receipts
                     SET status = 'no_effect', updated_at = ?6
                     WHERE operation_id = ?1 AND attempt = ?2 AND task_fact_id = ?3
                       AND staged_revision = ?4 AND intent_json = ?5 AND status = 'pending'",
                    params![
                        op_id,
                        attempt,
                        fact.task_fact_id,
                        fact.revision,
                        staged_plan,
                        now_utc,
                    ],
                )?;
                if receipt_changed != 1 {
                    return Err(PluginError::Conflict.into());
                }
            }
            tx.commit()?;
            Ok(())
        })
    }
}
