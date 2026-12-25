//! Preserve only required media information when optional work is cancelled.
use rusqlite::params;

use super::{FINGERPRINT_HANDOFF_CANCEL_PREFIX, StoreError};

const SCAN_ACK: &str = "$.scan_metadata_acknowledged";

/// Record which Metadata unit took over a scan's durable obligation.
/// The caller must have consumed that exact receipt in this transaction.
pub(crate) fn record_scan_metadata_ack(
    tx: &rusqlite::Connection,
    file_id: &str,
    job_id: Option<&str>,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE probe_job_units AS u
         SET analysis_context_json = json_set(COALESCE(analysis_context_json, '{}'), ?3, 1)
         WHERE u.file_id = ?1 AND (?2 IS NULL OR u.job_id = ?2)
           AND u.stage = 'metadata' AND u.status IN ('queued', 'running')
           AND json_extract(u.analysis_context_json, '$.marker_target_retired') IS NULL
           AND EXISTS (SELECT 1 FROM library_files f WHERE f.file_id = u.file_id
                       AND f.file_revision = u.file_revision AND f.source_version = u.source_version)
           AND EXISTS (SELECT 1 FROM probe_jobs j WHERE j.id = u.job_id
                       AND j.status IN ('queued', 'running')
                       AND j.kind IN ('marker_refresh', 'media_probe', 'fingerprint_probe'))",
        params![file_id, job_id, SCAN_ACK],
    )?;
    Ok(())
}

pub(in crate::probe_tasks) fn preserve_cancelled_queued_metadata(
    tx: &rusqlite::Connection,
    cancelled_job_id: &str,
    file_id: &str,
    reason: &str,
    now: i64,
) -> Result<(), StoreError> {
    let job_id = uuid::Uuid::new_v4().to_string();
    // Only the cancelled unit's exact ACK proves that ordinary work was owed.
    // Reserve its replacement here rather than re-arming automatic capture.
    let created = tx.execute(
        "INSERT INTO probe_jobs (id, kind, media_id, scope_key, status, total, created_at_ms)
         SELECT ?2, 'media_probe', f.media_id, 'metadata-handoff:' || f.file_id, 'queued', 1, ?3
         FROM library_files f
         JOIN libraries l USING (library_id)
         JOIN library_roots r ON r.root_id = f.root_id AND r.enabled = 1
         WHERE f.file_id = ?1 AND f.presence_state = 'present' AND f.missing_at IS NULL
           AND f.publication_state = 'published' AND l.lifecycle_state = 'ready'
           AND NOT EXISTS (SELECT 1 FROM library_removals rm WHERE rm.library_id = f.library_id)
           AND EXISTS (SELECT 1 FROM probe_job_units old
                       WHERE old.job_id = ?5 AND old.file_id = f.file_id
                         AND old.stage = 'metadata' AND old.status = 'cancelled'
                         AND old.file_revision = f.file_revision AND old.source_version = f.source_version
                         AND json_extract(old.analysis_context_json, '$.marker_target_retired') IS NULL
                         AND json_extract(old.analysis_context_json, ?6) = 1)
           AND NOT EXISTS (SELECT 1 FROM probe_job_units u
                           WHERE u.file_id = f.file_id AND u.status IN ('queued', 'running'))
           AND NOT EXISTS (SELECT 1 FROM file_details d WHERE d.file_id = f.file_id
                           AND d.source_revision = f.file_revision
                           AND d.source_version = f.source_version
                           AND d.tracks_version >= ?4 AND d.video_json IS NOT NULL
                           AND d.format_duration_ms > 0)",
        params![
            file_id,
            job_id,
            now,
            crate::library::CURRENT_TRACKS_VERSION,
            cancelled_job_id,
            SCAN_ACK,
        ],
    )?;
    if created == 0 {
        return Ok(());
    }
    tx.execute(
        "INSERT INTO probe_job_units (
             job_id, file_id, kind, reuse_fingerprint_cache, status, error,
             reuse_media_info_cache, stage, file_revision, source_version, analysis_context_json
         )
         SELECT ?2, file_id, kind, 1, 'queued', ?3, 1, 'metadata', file_revision, source_version,
                json_set('{}', ?4, 1)
         FROM library_files WHERE file_id = ?1",
        params![
            file_id,
            job_id,
            format!("{FINGERPRINT_HANDOFF_CANCEL_PREFIX}{reason}"),
            SCAN_ACK,
        ],
    )?;
    consume_scan_metadata_ack(tx, cancelled_job_id, file_id)
}

fn consume_scan_metadata_ack(
    tx: &rusqlite::Connection,
    job_id: &str,
    file_id: &str,
) -> Result<(), StoreError> {
    let removed = tx.execute(
        "UPDATE probe_job_units
         SET analysis_context_json = NULLIF(json_remove(analysis_context_json, ?3), '{}')
         WHERE job_id = ?1 AND file_id = ?2
           AND json_extract(analysis_context_json, ?3) = 1",
        params![job_id, file_id, SCAN_ACK],
    )?;
    if removed != 1 {
        return Err(StoreError::Protected(
            "superseded probe no longer owns the scan metadata acknowledgement".into(),
        ));
    }
    Ok(())
}

impl crate::LibraryConnection<'_> {
    /// Move an acknowledged scan to the Metadata unit reserved in the same
    /// transaction as the manual supersession. A non-Metadata successor or an
    /// older source/assignment must not inherit the obligation.
    pub fn transfer_scan_metadata_ack(
        &self,
        from: &str,
        to: &str,
        file_id: &str,
    ) -> Result<(), StoreError> {
        let tx = crate::write_tx(self.library)?;
        let transferred = tx.execute(
            "UPDATE probe_job_units AS next
             SET analysis_context_json = json_set(COALESCE(analysis_context_json, '{}'), ?4, 1)
             WHERE next.job_id = ?2 AND next.file_id = ?3 AND next.stage = 'metadata'
               AND next.status = 'queued'
               AND json_extract(next.analysis_context_json, '$.marker_target_retired') IS NULL
               AND EXISTS (
                   SELECT 1 FROM probe_job_units old
                   JOIN library_files f ON f.file_id = old.file_id
                   WHERE old.job_id = ?1 AND old.file_id = next.file_id
                     AND old.stage = 'metadata' AND old.status = 'cancelled'
                     AND old.error IN (
                         'superseded_by_manual_probe',
                         'superseded_by_playback_probe',
                         'superseded_by_metadata_probe'
                     )
                     AND old.file_revision = next.file_revision AND old.source_version = next.source_version
                     AND f.file_revision = next.file_revision AND f.source_version = next.source_version
                     AND json_extract(old.analysis_context_json, '$.marker_target_retired') IS NULL
                     AND json_extract(old.analysis_context_json, ?4) = 1
               )",
            params![from, to, file_id, SCAN_ACK],
        )?;
        if transferred != 0 {
            consume_scan_metadata_ack(&tx, from, file_id)?;
        }
        tx.commit()?;
        Ok(())
    }
}
