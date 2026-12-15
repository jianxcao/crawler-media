use rusqlite::params;

use crate::{Store, StoreError};

impl Store {
    /// Persist the switches and retire affected optional work atomically.
    pub fn set_library_intro_settings(
        &self,
        id: &str,
        detect_intros: bool,
        enable_fingerprint: bool,
    ) -> Result<(), StoreError> {
        self.with_library_write(|db| {
            db.set_library_intro_settings(id, detect_intros, enable_fingerprint)
        })
    }
}

pub(super) fn file_accepts_optional_work(
    tx: &rusqlite::Connection,
    file_id: &str,
    automatic: bool,
) -> Result<bool, StoreError> {
    Ok(tx.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM library_files f JOIN libraries l ON l.library_id=f.library_id
             WHERE f.file_id=?1 AND f.missing_at IS NULL
               AND (?2=0 OR (l.detect_intros=1 AND l.enable_fingerprint=1))
               AND NOT EXISTS (SELECT 1 FROM library_removals r WHERE r.library_id=l.library_id)
         )",
        params![file_id, automatic],
        |row| row.get(0),
    )?)
}

fn cancel_optional_library_work(tx: &rusqlite::Connection, id: &str) -> Result<(), StoreError> {
    let now = super::now_ms();
    let reason = "optional_detection_disabled";
    let targets = tx.prepare(
        "UPDATE probe_job_units SET status='cancelled', error=?2, analysis_claim_token=NULL
         WHERE file_id IN (SELECT file_id FROM library_files WHERE library_id=?1)
           AND job_id IN (SELECT id FROM probe_jobs
               WHERE kind IN ('fingerprint_probe','marker_refresh') AND status IN ('queued','running'))
           AND (status IN ('queued','running')
               OR (status IN ('succeeded','partial') AND job_id IN (
                   SELECT id FROM probe_jobs WHERE kind='marker_refresh')))
         RETURNING job_id, file_id, stage",
    )?
    .query_map(params![id, reason], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
    })?
    .collect::<Result<Vec<_>, _>>()?;
    let mut jobs = std::collections::BTreeSet::new();
    for (job, file, stage) in targets {
        super::fingerprint_control::cancel_stage_state_for_unit(tx, &file, &job, reason, now)?;
        if stage == "analysis" {
            crate::probe_analysis::transfer_reconciliation(tx, &job, &file)?;
        } else if stage == "metadata" {
            super::fingerprint_control::preserve_cancelled_queued_metadata(
                tx, &job, &file, reason, now,
            )?;
        }
        jobs.insert(job);
    }
    for job in jobs {
        super::counters::reconcile_counts_in_transaction(tx, &job)?;
        tx.execute(
            "UPDATE probe_jobs SET status='cancelled', error=?3, finished_at_ms=?2
             WHERE id=?1 AND status IN ('queued','running')
               AND NOT EXISTS (SELECT 1 FROM probe_job_units
                   WHERE job_id=?1 AND status IN ('queued','running'))",
            params![job, now, reason],
        )?;
    }
    Ok(())
}

#[path = "optional/connection.rs"]
mod connection;

#[cfg(test)]
#[path = "audit_round1_probe_tests.rs"]
mod audit_round1_probe_tests;
