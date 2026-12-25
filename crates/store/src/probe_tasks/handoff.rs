//! Atomic metadata-to-fingerprint probe handoff preserving retry context only.
use super::{FINGERPRINT_HANDOFF_CANCEL_PREFIX, now_ms, optional};
use crate::StoreError;
use rusqlite::{OptionalExtension, params};

impl crate::LibraryConnection<'_> {
    pub fn complete_media_probe_and_enqueue_fingerprint(
        &self,
        job_id: &str,
        ledger_id: &str,
        fingerprint_job_id: &str,
    ) -> Result<bool, StoreError> {
        let tx = crate::write_tx(self.library)?;
        let unit_row: Option<(bool, bool, Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT u.force_fingerprint, u.overwrite_markers, u.error, u.analysis_context_json
                 FROM probe_job_units u
                 JOIN probe_jobs j ON j.id = u.job_id
                 WHERE u.job_id = ?1 AND u.file_id = ?2
                   AND u.status = 'running' AND u.stage = 'metadata'
                   AND j.kind = 'media_probe' AND j.total = 1
                   AND j.status IN ('queued', 'running')
                   AND EXISTS (SELECT 1 FROM library_files WHERE file_id = ?2 AND missing_at IS NULL)",
                params![job_id, ledger_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let Some((force_fp, overwrite, unit_error, analysis_context_json)) = unit_row else {
            return Ok(false);
        };
        let now = now_ms();
        if let Some(reason) = unit_error
            .as_deref()
            .and_then(|err| err.strip_prefix(FINGERPRINT_HANDOFF_CANCEL_PREFIX))
        {
            // A replacement reserved only to finish ordinary metadata
            // succeeds without capture; an explicit request remains cancelled.
            let (status, succeeded, error) = if force_fp && overwrite {
                ("cancelled", 0, Some(reason))
            } else {
                ("succeeded", 1, None)
            };
            tx.execute(
                "UPDATE probe_job_units SET status = ?3, error = ?4
                 WHERE job_id = ?1 AND file_id = ?2",
                params![job_id, ledger_id, status, error],
            )?;
            tx.execute(
                "UPDATE probe_jobs
                 SET status = ?3, completed = 1, succeeded = ?4,
                     finished_at_ms = ?2, error = COALESCE(error, ?5)
                 WHERE id = ?1",
                params![job_id, now, status, succeeded, error],
            )?;
            tx.commit()?;
            return Ok(false);
        }
        tx.execute(
            "UPDATE probe_job_units SET status = 'succeeded'
             WHERE job_id = ?1 AND file_id = ?2",
            params![job_id, ledger_id],
        )?;
        tx.execute(
            "UPDATE probe_jobs SET status = 'succeeded', completed = 1, succeeded = 1,
                    finished_at_ms = ?2 WHERE id = ?1",
            params![job_id, now],
        )?;
        let automatic = !(force_fp && overwrite);
        if !optional::file_accepts_optional_work(&tx, ledger_id, automatic)? {
            tx.commit()?;
            return Ok(false);
        }
        let child_context = carried_retry_context(analysis_context_json.as_deref())?;
        tx.execute(
            "INSERT INTO probe_jobs (id, kind, media_id, season, scope_key, status, total, created_at_ms, explicit_fingerprint_retry)
             SELECT ?2, 'fingerprint_probe', media_id, season, scope_key, 'queued', 1, ?3, explicit_fingerprint_retry
             FROM probe_jobs WHERE id = ?1",
            params![job_id, fingerprint_job_id, now],
        )?;
        tx.execute(
            "INSERT INTO probe_job_units (job_id, file_id, kind, force_fingerprint,
                 reuse_fingerprint_cache, overwrite_markers, status, reuse_media_info_cache, stage,
                 file_revision, source_version, sampling_plan_json, analysis_context_json)
             SELECT ?3, file_id, kind, 1, reuse_fingerprint_cache, overwrite_markers,
                    'queued', reuse_media_info_cache, 'fingerprint',
                    file_revision, source_version, sampling_plan_json, ?4
             FROM probe_job_units WHERE job_id = ?1 AND file_id = ?2",
            params![job_id, ledger_id, fingerprint_job_id, child_context],
        )?;
        tx.commit()?;
        Ok(true)
    }
}

/// Carry only active retry lease and selected audio track across the metadata-to-fingerprint
/// handoff. Never copy ack flags, retirement markers, or analysis claim fields.
fn carried_retry_context(raw: Option<&str>) -> Result<Option<String>, StoreError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Ok(None);
    };
    let Some(obj) = value.as_object() else {
        return Ok(None);
    };
    let mut carried = serde_json::Map::new();
    for field in ["retry_lease", "selected_audio_index"] {
        if let Some(item) = obj.get(field).filter(|v| !v.is_null()) {
            carried.insert(field.to_string(), item.clone());
        }
    }
    if carried.is_empty() {
        Ok(None)
    } else {
        Ok(Some(serde_json::to_string(&carried)?))
    }
}
