//! Retire a diagnostic's assignment without changing its source or history.

use rusqlite::{Connection, params};

use super::StoreError;

fn retire_marker_targets(
    tx: &Connection,
    predicate: &str,
    identity: &str,
) -> Result<(), StoreError> {
    // Use the existing version index. All same-version units are retired
    // together before another unit can be admitted. Future units do not
    // inherit this irreversible bit; even A -> B -> A cannot revive A.
    // A non-analysis unit may have no context: the object then has only
    // the tombstone. Neither its outcome nor any typed context is removed.
    tx.execute(
        &format!(
            "UPDATE probe_job_units
             SET analysis_context_json = json_set(
                 COALESCE(analysis_context_json, '{{}}'), '$.marker_target_retired', 1)
             WHERE (file_id, file_revision, source_version) IN (
                 SELECT file_id, file_revision, source_version FROM library_files WHERE {predicate})
               AND json_extract(analysis_context_json, '$.marker_target_retired') IS NULL"
        ),
        params![identity],
    )?;
    tx.execute(
        &format!(
            "DELETE FROM reference_recovery_cursors WHERE kind IN (
                 SELECT 'probe.deferred:'||file_id FROM library_files WHERE {predicate})"
        ),
        params![identity],
    )?;
    Ok(())
}

pub(crate) fn retire_marker_targets_for_file(
    tx: &Connection,
    file_id: &str,
) -> Result<(), StoreError> {
    retire_marker_targets(tx, "file_id = ?1", file_id)
}

pub(crate) fn retire_marker_targets_for_media(
    tx: &Connection,
    media_id: &str,
) -> Result<(), StoreError> {
    retire_marker_targets(tx, "media_id = ?1", media_id)
}

impl crate::LibraryConnection<'_> {
    /// Only the original, still-current target of an active season batch may
    /// take part in reusing its dispatch authority.
    pub fn current_marker_refresh_units(
        &self,
        job_id: &str,
    ) -> Result<Vec<super::ProbeJobUnit>, StoreError> {
        let mut rows = self.library.prepare(
            "SELECT u.job_id, u.file_id, u.kind, u.force_fingerprint, u.reuse_fingerprint_cache,
                    u.overwrite_markers, u.status, u.error, u.sampling_plan_json,
                    u.detection_outcome_json, u.reuse_media_info_cache, u.stage
             FROM probe_job_units u JOIN library_files f ON f.file_id = u.file_id
             WHERE u.job_id = ?1
               AND u.file_revision = f.file_revision AND u.source_version = f.source_version
               AND f.presence_state = 'present' AND f.publication_state = 'published'
               AND json_extract(u.analysis_context_json, '$.marker_target_retired') IS NULL
             ORDER BY u.file_id",
        )?;
        rows.query_map([job_id], super::fingerprint_control::map_probe_unit_row)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(Into::into)
    }
}
