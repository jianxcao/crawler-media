//! Atomically retire probe units that no longer refer to the admitted file.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, params};

use super::{StoreError, counters, fingerprint_control::cancel_stage_state_for_unit, now_ms};

#[derive(Clone, Copy)]
pub(crate) enum ProbeFileChange {
    SourceReplaced,
    CoverageChanged,
    MediaChanged,
    SourceMissing,
}

impl ProbeFileChange {
    fn reason(self) -> &'static str {
        match self {
            Self::SourceReplaced => "source changed",
            Self::CoverageChanged => "coverage changed",
            Self::MediaChanged => "media changed",
            Self::SourceMissing => "source missing",
        }
    }

    /// An explicit batch is bound to the versions and coverage it admitted.
    /// Temporary absence permits recomputing the surviving subset; changing
    /// a persisted target's identity instead invalidates the admitted batch.
    pub(crate) fn invalidates_refresh(self) -> bool {
        !matches!(self, Self::SourceMissing)
    }

    pub(crate) fn changes_assignment(self) -> bool {
        matches!(self, Self::CoverageChanged | Self::MediaChanged)
    }
}

/// Retire every stale unit before handing off reconciliation; recompute each
/// affected job just once even when a merge moves many files in one batch.
pub(crate) fn retire_stale_probe_units(
    tx: &Connection,
    units: Vec<(String, String)>,
    change: ProbeFileChange,
) -> Result<(), StoreError> {
    if units.is_empty() {
        return Ok(());
    }
    let reason = change.reason();
    let now = now_ms();
    let jobs = units
        .iter()
        .map(|(job, _)| job.clone())
        .collect::<BTreeSet<_>>();
    let replaced_files = if matches!(change, ProbeFileChange::SourceReplaced) {
        units.iter().map(|(_, file)| file.clone()).collect()
    } else {
        BTreeSet::new()
    };
    let mut targets = units.into_iter().collect::<BTreeSet<_>>();
    let refreshes = if change.invalidates_refresh() {
        expand_invalidated_refreshes(tx, &jobs, &mut targets)?
    } else {
        BTreeSet::new()
    };
    let mut analyses = Vec::new();
    let mut cancel = tx.prepare(
        "UPDATE probe_job_units SET status='cancelled', error=?3, analysis_claim_token=NULL
         WHERE job_id=?1 AND file_id=?2 AND status IN ('queued','running') RETURNING stage",
    )?;
    for (job, file) in &targets {
        let stage: Option<String> = cancel
            .query_row(params![job, file, reason], |row| row.get(0))
            .optional()?;
        if let Some(stage) = stage {
            cancel_stage_state_for_unit(tx, file, job, reason, now)?;
            if stage == "analysis" {
                analyses.push((job, file));
            } else if stage == "metadata" {
                // The changed source has its own publication policy. A sibling
                // cancelled with its refresh still owes the original metadata.
                let refresh_sibling = matches!(change, ProbeFileChange::SourceReplaced)
                    && !replaced_files.contains(file);
                if change.changes_assignment() || refresh_sibling {
                    requeue_metadata(tx, file, job, now)?;
                }
            }
        }
    }
    for (job, file) in analyses {
        crate::probe_analysis::transfer_reconciliation(tx, job, file)?;
    }
    for job in jobs {
        if refreshes.contains(&job) {
            counters::reconcile_counts_in_transaction(tx, &job)?;
            tx.execute(
                "UPDATE probe_jobs SET status='cancelled', error=?2, finished_at_ms=?3
                 WHERE id=?1 AND status IN ('queued','running')",
                params![job, reason, now],
            )?;
        } else {
            crate::ledger_cleanup::probe_unit_retirement::resync_probe_job(tx, &job)?;
        }
    }
    Ok(())
}

fn requeue_metadata(tx: &Connection, file: &str, job: &str, now: i64) -> Result<(), StoreError> {
    // The scan can already have acknowledged the old job. Its unique job ID
    // forms a new receipt even if the clock is frozen and the earlier
    // obligation row was consumed before another reassignment.
    tx.execute(
        "INSERT INTO file_probe_obligations (file_id, created_at_ms, reason)
         SELECT f.file_id, ?2, ?3 FROM library_files f
         JOIN libraries l ON l.library_id = f.library_id
         JOIN library_roots r ON r.root_id = f.root_id AND r.enabled = 1
         WHERE f.file_id = ?1 AND f.presence_state = 'present' AND f.missing_at IS NULL
           AND f.publication_state = 'published' AND l.lifecycle_state = 'ready'
           AND NOT EXISTS (SELECT 1 FROM library_removals rm WHERE rm.library_id = f.library_id)
         ON CONFLICT (file_id) DO UPDATE
         SET created_at_ms = MAX(excluded.created_at_ms, file_probe_obligations.created_at_ms + 1),
             reason = excluded.reason",
        params![file, now, format!("metadata_handoff:{job}")],
    )?;
    Ok(())
}

fn expand_invalidated_refreshes(
    tx: &Connection,
    jobs: &BTreeSet<String>,
    targets: &mut BTreeSet<(String, String)>,
) -> Result<BTreeSet<String>, StoreError> {
    let mut refreshes = BTreeSet::new();
    let mut kind = tx.prepare("SELECT kind FROM probe_jobs WHERE id=?1")?;
    let mut active = tx.prepare(
        "SELECT file_id FROM probe_job_units
         WHERE job_id=?1 AND status IN ('queued','running')",
    )?;
    for job in jobs {
        if kind.query_row([job], |row| row.get::<_, String>(0))? == "marker_refresh" {
            refreshes.insert(job.clone());
            let siblings = active.query_map([job], |row| Ok((job.clone(), row.get(0)?)))?;
            for target in siblings {
                targets.insert(target?);
            }
        }
    }
    Ok(refreshes)
}
