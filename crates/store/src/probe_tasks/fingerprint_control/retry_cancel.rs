//! Retire failed intro/outro retries and suppress pending scan fingerprint handoff.
use rusqlite::{Connection, params};

use super::{FingerprintCancelScope, StoreError};

/// Retire non-running failed intro/outro retry rows for the cancelled files.
/// Never touches succeeded, exhausted (`failure_count >= 5`), metadata, or active rows.
pub(super) fn retire_failed_retries_for_files<'a>(
    tx: &Connection,
    file_ids: impl IntoIterator<Item = &'a String>,
    now_ms: i64,
    reason: &str,
) -> Result<usize, StoreError> {
    let mut stmt = tx.prepare(
        "UPDATE probe_stage_state
         SET status = 'cancelled',
             dispatched_until_ms = NULL,
             dispatch_claim_token = NULL,
             next_retry_at_ms = NULL,
             retry_target_json = NULL,
             error_kind = 'cancelled',
             error = ?2,
             updated_at_ms = ?3
         WHERE file_id = ?1
           AND stage IN ('intro', 'outro')
           AND status = 'failed'
           AND active_job_id IS NULL
           AND failure_count < 5",
    )?;
    let mut clear_meta_stmt = tx.prepare(
        "UPDATE probe_stage_state
         SET retry_fingerprint = 0,
             dispatched_until_ms = NULL,
             dispatch_claim_token = NULL,
             updated_at_ms = ?2
         WHERE file_id = ?1
           AND stage = 'metadata'
           AND status = 'failed'
           AND active_job_id IS NULL
           AND retry_fingerprint = 1",
    )?;
    let mut total = 0usize;
    for file_id in file_ids {
        total += stmt.execute(params![file_id, reason, now_ms])?;
        clear_meta_stmt.execute(params![file_id, now_ms])?;
    }
    Ok(total)
}

/// Retire standalone non-running failed intro/outro retry rows matching `scope`,
/// even when no active job, deferred plan, or auto obligation exists.
/// Returns the `file_id`s of actually retired rows.
/// Never touches succeeded, exhausted (`failure_count >= 5`), metadata, or active rows.
pub(super) fn retire_failed_retries_for_scope(
    tx: &Connection,
    scope: &FingerprintCancelScope,
    now_ms: i64,
    reason: &str,
) -> Result<Vec<String>, StoreError> {
    let mut stmt = tx.prepare(
        "UPDATE probe_stage_state
         SET status = 'cancelled',
             dispatched_until_ms = NULL,
             dispatch_claim_token = NULL,
             next_retry_at_ms = NULL,
             retry_target_json = NULL,
             error_kind = 'cancelled',
             error = ?2,
             updated_at_ms = ?1
         WHERE stage IN ('intro', 'outro')
           AND status = 'failed'
           AND active_job_id IS NULL
           AND failure_count < 5
           AND file_id IN (
               SELECT f.file_id FROM library_files f
               WHERE (?3 IS NULL OR f.library_id = ?3)
                 AND (?4 IS NULL OR f.media_id = ?4)
                 AND (?5 IS NULL OR f.file_id = ?5)
                 AND (?6 IS NULL OR EXISTS (
                     SELECT 1 FROM library_file_units u
                     WHERE u.file_id = f.file_id
                       AND (u.season = ?6 OR (u.season = -1 AND ?6 = 1))
                 ))
           )
         RETURNING file_id",
    )?;
    let rows = stmt.query_map(
        params![
            now_ms,
            reason,
            scope.library_id,
            scope.media_id,
            scope.file_id,
            scope.season
        ],
        |row| row.get::<_, String>(0),
    )?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

/// Clear pending metadata-to-fingerprint handoffs matching `scope`, even when no
/// active job or auto obligation exists yet (e.g. a Detail job already failed).
pub(super) fn clear_metadata_handoffs_for_scope(
    tx: &Connection,
    scope: &FingerprintCancelScope,
    now_ms: i64,
) -> Result<usize, StoreError> {
    let changed = tx.execute(
        "UPDATE probe_stage_state
         SET retry_fingerprint = 0,
             dispatched_until_ms = NULL,
             dispatch_claim_token = NULL,
             updated_at_ms = ?1
         WHERE stage = 'metadata'
           AND status = 'failed'
           AND active_job_id IS NULL
           AND retry_fingerprint = 1
           AND file_id IN (
               SELECT f.file_id FROM library_files f
               WHERE (?2 IS NULL OR f.library_id = ?2)
                 AND (?3 IS NULL OR f.media_id = ?3)
                 AND (?4 IS NULL OR f.file_id = ?4)
                 AND (?5 IS NULL OR EXISTS (
                     SELECT 1 FROM library_file_units u
                     WHERE u.file_id = f.file_id
                       AND (u.season = ?5 OR (u.season = -1 AND ?5 = 1))
                 ))
           )",
        params![
            now_ms,
            scope.library_id,
            scope.media_id,
            scope.file_id,
            scope.season
        ],
    )?;
    Ok(changed)
}

/// Mark existing matching scan obligations so future dispatch only assesses metadata.
pub(super) fn mark_scan_obligations_fingerprint_cancelled(
    tx: &Connection,
    scope: &FingerprintCancelScope,
) -> Result<usize, StoreError> {
    let changed = tx.execute(
        "UPDATE file_probe_obligations
         SET fingerprint_cancelled = 1
         WHERE fingerprint_cancelled = 0
           AND file_id IN (
               SELECT f.file_id FROM library_files f
               WHERE (?1 IS NULL OR f.library_id = ?1)
                 AND (?2 IS NULL OR f.media_id = ?2)
                 AND (?3 IS NULL OR f.file_id = ?3)
                 AND (?4 IS NULL OR EXISTS (
                     SELECT 1 FROM library_file_units u
                     WHERE u.file_id = f.file_id
                       AND (u.season = ?4 OR (u.season = -1 AND ?4 = 1))
                 ))
           )",
        params![
            scope.library_id,
            scope.media_id,
            scope.file_id,
            scope.season
        ],
    )?;
    Ok(changed)
}

pub(super) fn cancel_stage_state_for_unit(
    tx: &Connection,
    file_id: &str,
    job_id: &str,
    reason: &str,
    now_ms: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE probe_stage_state
         SET status = 'cancelled',
             active_job_id = NULL,
             dispatched_until_ms = NULL,
             dispatch_claim_token = NULL,
             next_retry_at_ms = NULL,
             retry_target_json = NULL,
             error_kind = 'cancelled',
             error = ?3,
             updated_at_ms = ?4
         WHERE file_id = ?1 AND active_job_id = ?2",
        params![file_id, job_id, reason, now_ms],
    )?;
    let lease: Option<(Option<String>, Option<String>, Option<String>)> = tx
        .query_row(
            "SELECT
                 CASE WHEN json_valid(analysis_context_json) THEN json_extract(analysis_context_json, '$.retry_lease.context_key') END,
                 CASE WHEN json_valid(analysis_context_json) THEN json_extract(analysis_context_json, '$.retry_lease.stage') END,
                 CASE WHEN json_valid(analysis_context_json) THEN json_extract(analysis_context_json, '$.retry_lease.claim_token') END
             FROM probe_job_units
             WHERE job_id = ?1 AND file_id = ?2",
            params![job_id, file_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .ok();
    if let Some((Some(context_key), Some(stage), Some(claim_token))) = lease {
        tx.execute(
            "UPDATE probe_stage_state
             SET status = 'cancelled',
                 active_job_id = NULL,
                 dispatched_until_ms = NULL,
                 dispatch_claim_token = NULL,
                 next_retry_at_ms = NULL,
                 retry_target_json = NULL,
                 error_kind = 'cancelled',
                 error = ?5,
                 updated_at_ms = ?6
             WHERE file_id = ?1
               AND context_key = ?2
               AND stage = ?3
               AND status = 'failed'
               AND active_job_id IS NULL
               AND dispatch_claim_token = ?4",
            params![file_id, context_key, stage, claim_token, reason, now_ms],
        )?;
    }
    Ok(())
}
