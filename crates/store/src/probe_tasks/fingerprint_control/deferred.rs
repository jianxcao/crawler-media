//! Revoke only the unstarted part of a completed episode's adaptive plan.
use super::{FingerprintCancelScope, StoreError};
use rusqlite::{Connection, params};

pub(super) fn cancel_deferred(
    tx: &Connection,
    scope: &FingerprintCancelScope,
) -> Result<Vec<String>, StoreError> {
    // Before recovery finishes there may also be plans without pointers.
    let source = if crate::probe_analysis::deferred::recovery::complete(tx)? {
        "reference_recovery_cursors p JOIN library_files f
             ON f.file_id=substr(p.kind,length('probe.deferred:')+1)
             AND p.kind>'probe.deferred:' AND p.kind<'probe.deferred;'"
    } else {
        "library_files f"
    };
    let mut pending = tx.prepare(&format!(
        "SELECT u.job_id, u.file_id, u.sampling_plan_json
         FROM {source}
         JOIN probe_job_units u ON u.rowid = (
            SELECT u2.rowid FROM probe_job_units u2
            JOIN probe_jobs j2 ON j2.id = u2.job_id
            WHERE u2.file_id=f.file_id
              AND u2.file_revision=f.file_revision AND u2.source_version=f.source_version
              AND NOT (j2.kind='media_probe' AND u2.force_fingerprint=0 AND u2.overwrite_markers=0)
            ORDER BY u2.rowid DESC LIMIT 1)
         WHERE (?1 IS NULL OR f.library_id=?1) AND (?2 IS NULL OR f.media_id=?2)
           AND (?3 IS NULL OR f.file_id=?3)
           AND (?4 IS NULL OR EXISTS (
               SELECT 1 FROM library_file_units c WHERE c.file_id=f.file_id AND c.season=?4))
           AND u.status IN ('succeeded','partial') AND u.stage='analysis'
           AND u.sampling_plan_json IS NOT NULL AND u.analysis_context_json IS NOT NULL
           AND json_extract(u.analysis_context_json,'$.marker_target_retired') IS NULL",
    ))?;
    let rows = pending.query_map(
        params![
            scope.library_id,
            scope.media_id,
            scope.file_id,
            scope.season
        ],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        },
    )?;
    let mut targets = Vec::new();
    for row in rows {
        let (job, file, plan) = row?;
        if let Some(cleared) = crate::probe_analysis::deferred::cleared_plan(&plan)? {
            targets.push((job, file, cleared));
        }
    }
    let mut cancelled = Vec::new();
    for (job, file, plan) in targets {
        tx.execute(
            "UPDATE probe_job_units SET sampling_plan_json=?3 WHERE job_id=?1 AND file_id=?2",
            params![job, file, plan],
        )?;
        crate::probe_analysis::deferred::forget(tx, &file)?;
        cancelled.push(file);
    }
    Ok(cancelled)
}
