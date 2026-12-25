use domain::PluginOperationId;
use rusqlite::{Connection, OptionalExtension, params};

use super::validate_non_empty;
use crate::plugins::PluginError;
use crate::{Store, StoreError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CycleAttempt {
    pub operation_id: PluginOperationId,
    pub attempt: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoostRunAttemptStatus {
    Running,
    Completed,
    Failed,
}

impl BoostRunAttemptStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "running" => Ok(Self::Running),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            _ => Err(PluginError::Invalid("invalid boost run attempt status").into()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoostRunActionKind {
    DeleteTask,
    AutoCleanup,
    SubmitDownload,
}

impl BoostRunActionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DeleteTask => "delete_task",
            Self::AutoCleanup => "auto_cleanup",
            Self::SubmitDownload => "submit_download",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "delete_task" => Ok(Self::DeleteTask),
            "auto_cleanup" => Ok(Self::AutoCleanup),
            "submit_download" => Ok(Self::SubmitDownload),
            _ => Err(PluginError::Invalid("invalid boost run action kind").into()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoostRunEffectStatus {
    Pending,
    Settled,
    Failed,
    Skipped,
}

impl BoostRunEffectStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Settled => "settled",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "pending" => Ok(Self::Pending),
            "settled" => Ok(Self::Settled),
            "failed" => Ok(Self::Failed),
            "skipped" => Ok(Self::Skipped),
            _ => Err(PluginError::Invalid("invalid boost run effect status").into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoostRunAttemptRecord {
    pub operation_id: String,
    pub attempt: i64,
    pub status: BoostRunAttemptStatus,
    pub result_json: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoostRunEffectRecord {
    pub parent_operation_id: String,
    pub parent_attempt: i64,
    pub seq: i64,
    pub action_kind: BoostRunActionKind,
    pub child_operation_id: Option<String>,
    pub child_attempt: Option<i64>,
    pub target_ref: Option<String>,
    pub status: BoostRunEffectStatus,
    pub detail_json: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

const ATTEMPT_COLS: &str = "operation_id, attempt, status, result_json, created_at, updated_at";
const EFFECT_COLS: &str = "parent_operation_id, parent_attempt, seq, action_kind, child_operation_id, child_attempt, target_ref, status, detail_json, created_at, updated_at";

fn map_attempt(row: &rusqlite::Row<'_>) -> rusqlite::Result<BoostRunAttemptRecord> {
    let status_raw: String = row.get(2)?;
    let status =
        BoostRunAttemptStatus::parse(&status_raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(BoostRunAttemptRecord {
        operation_id: row.get(0)?,
        attempt: row.get(1)?,
        status,
        result_json: row.get(3)?,
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
    })
}

fn map_effect(row: &rusqlite::Row<'_>) -> rusqlite::Result<BoostRunEffectRecord> {
    let action_raw: String = row.get(3)?;
    let status_raw: String = row.get(7)?;
    let action_kind =
        BoostRunActionKind::parse(&action_raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
    let status =
        BoostRunEffectStatus::parse(&status_raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(BoostRunEffectRecord {
        parent_operation_id: row.get(0)?,
        parent_attempt: row.get(1)?,
        seq: row.get(2)?,
        action_kind,
        child_operation_id: row.get(4)?,
        child_attempt: row.get(5)?,
        target_ref: row.get(6)?,
        status,
        detail_json: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

fn fetch_attempt(
    conn: &Connection,
    operation_id: &str,
    attempt: i64,
) -> Result<Option<BoostRunAttemptRecord>, StoreError> {
    conn.query_row(
        &format!(
            "SELECT {ATTEMPT_COLS} FROM boost_run_attempts
             WHERE operation_id = ?1 AND attempt = ?2"
        ),
        params![operation_id, attempt],
        map_attempt,
    )
    .optional()
    .map_err(Into::into)
}

fn validate_attempt_key(operation_id: &str, attempt: i64) -> Result<(), StoreError> {
    validate_non_empty(operation_id, "operation_id must not be empty")?;
    if attempt < 1 {
        return Err(PluginError::Invalid("attempt must be >= 1").into());
    }
    Ok(())
}

impl Store {
    pub fn start_boost_run_attempt(
        &self,
        parent: CycleAttempt,
        now_utc: i64,
    ) -> Result<BoostRunAttemptRecord, StoreError> {
        let op_id = parent.operation_id.to_string();
        validate_attempt_key(&op_id, parent.attempt)?;
        let now = now_utc.max(0);
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            if let Some(existing) = fetch_attempt(&tx, &op_id, parent.attempt)? {
                if existing.status != BoostRunAttemptStatus::Running {
                    return Err(PluginError::Conflict.into());
                }
                tx.commit()?;
                return Ok(existing);
            }
            tx.execute(
                "INSERT INTO boost_run_attempts (operation_id, attempt, status, result_json, created_at, updated_at)
                 VALUES (?1, ?2, 'running', NULL, ?3, ?3)",
                params![op_id, parent.attempt, now],
            )?;
            let created =
                fetch_attempt(&tx, &op_id, parent.attempt)?.ok_or(PluginError::NotFound)?;
            tx.commit()?;
            Ok(created)
        })
    }

    pub fn record_boost_run_effect_intent(
        &self,
        parent: CycleAttempt,
        action_kind: BoostRunActionKind,
        child: Option<(&str, i64)>,
        target_ref: Option<&str>,
        now_utc: i64,
    ) -> Result<i64, StoreError> {
        let parent_op = parent.operation_id.to_string();
        validate_attempt_key(&parent_op, parent.attempt)?;
        if let Some((cid, c_att)) = child {
            validate_attempt_key(cid, c_att)?;
        }
        let target = target_ref.filter(|s| !s.trim().is_empty());
        let now = now_utc.max(0);
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let attempt =
                fetch_attempt(&tx, &parent_op, parent.attempt)?.ok_or(PluginError::NotFound)?;
            if attempt.status != BoostRunAttemptStatus::Running {
                return Err(PluginError::Conflict.into());
            }
            let seq: i64 = tx.query_row(
                "SELECT COALESCE(MAX(seq), 0) + 1 FROM boost_run_effects
                 WHERE parent_operation_id = ?1 AND parent_attempt = ?2",
                params![parent_op, parent.attempt],
                |r| r.get(0),
            )?;
            tx.execute(
                "INSERT INTO boost_run_effects (
                    parent_operation_id, parent_attempt, seq, action_kind,
                    child_operation_id, child_attempt, target_ref, status, detail_json,
                    created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', NULL, ?8, ?8)",
                params![
                    parent_op,
                    parent.attempt,
                    seq,
                    action_kind.as_str(),
                    child.map(|(cid, _)| cid),
                    child.map(|(_, c_att)| c_att),
                    target,
                    now,
                ],
            )?;
            tx.commit()?;
            Ok(seq)
        })
    }

    pub fn update_boost_run_effect_status(
        &self,
        parent: CycleAttempt,
        seq: i64,
        status: BoostRunEffectStatus,
        detail_json: Option<&str>,
        now_utc: i64,
    ) -> Result<(), StoreError> {
        let parent_op = parent.operation_id.to_string();
        validate_attempt_key(&parent_op, parent.attempt)?;
        if seq < 1 {
            return Err(PluginError::Invalid("seq must be >= 1").into());
        }
        if let Some(raw) = detail_json {
            serde_json::from_str::<serde_json::Value>(raw)
                .map_err(|_| PluginError::Invalid("detail_json must be valid JSON"))?;
        }
        let now = now_utc.max(0);
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let changed = tx.execute(
                "UPDATE boost_run_effects
                 SET status = ?4, detail_json = COALESCE(?5, detail_json), updated_at = ?6
                 WHERE parent_operation_id = ?1 AND parent_attempt = ?2 AND seq = ?3",
                params![
                    parent_op,
                    parent.attempt,
                    seq,
                    status.as_str(),
                    detail_json,
                    now,
                ],
            )?;
            if changed == 0 {
                return Err(PluginError::NotFound.into());
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn complete_boost_run_attempt(
        &self,
        parent: CycleAttempt,
        result_json: &str,
        now_utc: i64,
    ) -> Result<(), StoreError> {
        let op_id = parent.operation_id.to_string();
        validate_attempt_key(&op_id, parent.attempt)?;
        let parsed: serde_json::Value = serde_json::from_str(result_json)
            .map_err(|_| PluginError::Invalid("result_json must be valid JSON"))?;
        if !parsed.is_object() {
            return Err(PluginError::Invalid("result_json must be a JSON object").into());
        }
        let now = now_utc.max(0);
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let changed = tx.execute(
                "UPDATE boost_run_attempts
                 SET status = 'completed', result_json = ?3, updated_at = ?4
                 WHERE operation_id = ?1 AND attempt = ?2 AND status = 'running'",
                params![op_id, parent.attempt, result_json, now],
            )?;
            if changed == 0 {
                let Some(existing) = fetch_attempt(&tx, &op_id, parent.attempt)? else {
                    return Err(PluginError::NotFound.into());
                };
                if existing.status != BoostRunAttemptStatus::Completed {
                    return Err(PluginError::Conflict.into());
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn fail_boost_run_attempt(
        &self,
        parent: CycleAttempt,
        now_utc: i64,
    ) -> Result<(), StoreError> {
        let op_id = parent.operation_id.to_string();
        validate_attempt_key(&op_id, parent.attempt)?;
        let now = now_utc.max(0);
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            tx.execute(
                "UPDATE boost_run_attempts
                 SET status = 'failed', updated_at = ?3
                 WHERE operation_id = ?1 AND attempt = ?2 AND status = 'running'",
                params![op_id, parent.attempt, now],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn get_boost_run_attempt_with_effects(
        &self,
        parent: CycleAttempt,
    ) -> Result<Option<(BoostRunAttemptRecord, Vec<BoostRunEffectRecord>)>, StoreError> {
        let op_id = parent.operation_id.to_string();
        validate_attempt_key(&op_id, parent.attempt)?;
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let Some(attempt) = fetch_attempt(&tx, &op_id, parent.attempt)? else {
                tx.commit()?;
                return Ok(None);
            };
            let mut stmt = tx.prepare(&format!(
                "SELECT {EFFECT_COLS} FROM boost_run_effects
                 WHERE parent_operation_id = ?1 AND parent_attempt = ?2
                 ORDER BY seq ASC"
            ))?;
            let effects = stmt
                .query_map(params![op_id, parent.attempt], map_effect)?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            tx.commit()?;
            Ok(Some((attempt, effects)))
        })
    }
}
