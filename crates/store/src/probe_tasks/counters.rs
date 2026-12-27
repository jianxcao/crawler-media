use rusqlite::{OptionalExtension, params};

use super::super::{ProbeJob, Store, StoreError};
use super::{now_ms, probe_job_terminal_status};

#[derive(Clone, Copy, Debug, Default)]
struct ProbeCounts {
    completed: usize,
    succeeded: usize,
    failed: usize,
    partial: usize,
}

impl ProbeCounts {
    fn for_status(status: &str) -> Self {
        let mut counts = Self {
            completed: 1,
            ..Self::default()
        };
        match status {
            "succeeded" => counts.succeeded = 1,
            "failed" => counts.failed = 1,
            "partial" => counts.partial = 1,
            "cancelled" => {}
            _ => counts.completed = 0,
        }
        counts
    }
}

impl Store {}

pub(crate) fn reconcile_counts_in_transaction(
    tx: &rusqlite::Connection,
    job_id: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE probe_jobs SET
             completed=(SELECT COUNT(*) FROM probe_job_units WHERE job_id=?1 AND status IN ('succeeded','failed','cancelled','partial')),
             succeeded=(SELECT COUNT(*) FROM probe_job_units WHERE job_id=?1 AND status='succeeded'),
             failed=(SELECT COUNT(*) FROM probe_job_units WHERE job_id=?1 AND status='failed'),
             partial=(SELECT COUNT(*) FROM probe_job_units WHERE job_id=?1 AND status='partial')
         WHERE id=?1",
        [job_id],
    )?;
    Ok(())
}

/// Atomically evaluate whether an active `marker_refresh` job can terminalize inside
/// the caller's Library write transaction (without waiting for durable analysis when
/// every surviving successful unit is a confirmed silent `no_audio_track` fingerprint).
pub(crate) fn aggregate_marker_refresh_terminal_in_tx(
    tx: &rusqlite::Connection,
    job_id: &str,
    now_ms: i64,
) -> Result<Option<&'static str>, StoreError> {
    let active: Option<String> = tx
        .query_row(
            "SELECT kind FROM probe_jobs
             WHERE id = ?1 AND status IN ('queued', 'running')",
            [job_id],
            |row| row.get(0),
        )
        .optional()?;
    if active.as_deref() != Some("marker_refresh") {
        return Ok(None);
    }
    let (total_units, incomplete, failed_or_partial, cancelled, succeeded, silent_succeeded): (
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
    ) = tx.query_row(
        "SELECT
             COUNT(*),
             COALESCE(SUM(CASE WHEN status IN ('queued', 'running') THEN 1 ELSE 0 END), 0),
             COALESCE(SUM(CASE WHEN status IN ('failed', 'partial') THEN 1 ELSE 0 END), 0),
             COALESCE(SUM(CASE WHEN status = 'cancelled' THEN 1 ELSE 0 END), 0),
             COALESCE(SUM(CASE WHEN status = 'succeeded' THEN 1 ELSE 0 END), 0),
             COALESCE(SUM(CASE WHEN status = 'succeeded' AND stage = 'fingerprint' AND error = 'no_audio_track' THEN 1 ELSE 0 END), 0)
         FROM probe_job_units WHERE job_id = ?1",
        [job_id],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        },
    )?;
    if total_units == 0 {
        tx.execute(
            "UPDATE probe_jobs
             SET status = 'cancelled',
                 error = COALESCE(error, 'file_deleted'),
                 finished_at_ms = COALESCE(finished_at_ms, ?2)
             WHERE id = ?1 AND status IN ('queued', 'running')",
            params![job_id, now_ms],
        )?;
        return Ok(Some("cancelled"));
    }
    if incomplete > 0 {
        return Ok(None);
    }
    if crate::probe_analysis::fail_incomplete_marker_refresh_in_tx(tx, job_id, now_ms)? {
        return Ok(Some("failed"));
    }
    if failed_or_partial > 0 {
        tx.execute(
            "UPDATE probe_jobs
             SET status = 'failed',
                 finished_at_ms = COALESCE(finished_at_ms, ?2)
             WHERE id = ?1 AND status IN ('queued', 'running')",
            params![job_id, now_ms],
        )?;
        return Ok(Some("failed"));
    }
    if cancelled == total_units {
        tx.execute(
            "UPDATE probe_jobs
             SET status = 'cancelled',
                 finished_at_ms = COALESCE(finished_at_ms, ?2)
             WHERE id = ?1 AND status IN ('queued', 'running')",
            params![job_id, now_ms],
        )?;
        return Ok(Some("cancelled"));
    }
    if succeeded > 0 && silent_succeeded == succeeded {
        let updated = tx.execute(
            "UPDATE probe_jobs
             SET status = 'succeeded',
                 finished_at_ms = COALESCE(finished_at_ms, ?2)
             WHERE id = ?1 AND status IN ('queued', 'running')",
            params![job_id, now_ms],
        )?;
        if updated == 1 {
            return Ok(Some("succeeded"));
        }
    }
    Ok(None)
}

#[path = "counters/connection.rs"]
mod connection;
