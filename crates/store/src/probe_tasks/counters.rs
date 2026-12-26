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
    let mut stmt =
        tx.prepare("SELECT stage, status, error FROM probe_job_units WHERE job_id = ?1")?;
    let units = stmt
        .query_map([job_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);
    if units.is_empty() {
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
    if units
        .iter()
        .any(|(_, status, _)| matches!(status.as_str(), "queued" | "running"))
    {
        return Ok(None);
    }
    if crate::probe_analysis::fail_incomplete_marker_refresh_in_tx(tx, job_id, now_ms)? {
        return Ok(Some("failed"));
    }
    if units
        .iter()
        .any(|(_, status, _)| matches!(status.as_str(), "failed" | "partial"))
    {
        tx.execute(
            "UPDATE probe_jobs
             SET status = 'failed',
                 finished_at_ms = COALESCE(finished_at_ms, ?2)
             WHERE id = ?1 AND status IN ('queued', 'running')",
            params![job_id, now_ms],
        )?;
        return Ok(Some("failed"));
    }
    if units.iter().all(|(_, status, _)| status == "cancelled") {
        tx.execute(
            "UPDATE probe_jobs
             SET status = 'cancelled',
                 finished_at_ms = COALESCE(finished_at_ms, ?2)
             WHERE id = ?1 AND status IN ('queued', 'running')",
            params![job_id, now_ms],
        )?;
        return Ok(Some("cancelled"));
    }
    let succeeded_units: Vec<_> = units
        .iter()
        .filter(|(_, status, _)| status == "succeeded")
        .collect();
    let all_silent_no_audio = !succeeded_units.is_empty()
        && succeeded_units.iter().all(|(stage, _, err)| {
            stage == "fingerprint" && err.as_deref() == Some("no_audio_track")
        });
    if all_silent_no_audio {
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
