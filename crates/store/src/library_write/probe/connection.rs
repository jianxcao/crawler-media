//! SQL on one explicitly borrowed database connection.
use super::*;

impl crate::LibraryConnection<'_> {
    pub fn get_file_version(&self, file_id: LedgerId) -> Result<Option<FileVersion>, StoreError> {
        self.library
            .query_row(
                SELECT_FILE_VERSION,
                params![file_id.to_string()],
                map_version,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn publish_probe_result(
        &self,
        file_id: LedgerId,
        p: &ProbePublication<'_>,
        _now_ms: i64,
    ) -> Result<bool, StoreError> {
        let tx = crate::write_tx(self.library)?;
        if !self.publish_probe_result_tx(&tx, file_id, p)? {
            return Ok(false);
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn publish_probe_result_for_unit(
        &self,
        job_id: Option<&str>,
        row: &domain::FileCoverage,
        p: &ProbePublication<'_>,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let tx = crate::write_tx(self.library)?;
        let id = row.file.file_id.to_string();
        let (metadata_only, handoff_cancelled) = if let Some(job_id) = job_id {
            let unit_row: Option<(String, bool, Option<String>)> = tx
                .query_row(
                    "SELECT j.kind, u.force_fingerprint, u.error
                     FROM probe_job_units u
                     JOIN probe_jobs j ON j.id = u.job_id
                     JOIN library_files f ON f.file_id = u.file_id
                     WHERE u.job_id = ?1 AND u.file_id = ?2
                       AND u.stage = 'metadata' AND u.status = 'running'
                       AND j.status IN ('queued', 'running')
                       AND u.file_revision = f.file_revision
                       AND u.source_version = f.source_version
                       AND f.file_revision = ?3 AND f.source_version = ?4",
                    params![job_id, id, p.expected.revision, p.expected.source_version],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((kind, force_fp, error)) = unit_row else {
                return Ok(false);
            };
            let cancelled = error.as_deref().is_some_and(|e| {
                e.starts_with(crate::probe_tasks::FINGERPRINT_HANDOFF_CANCEL_PREFIX)
            });
            let meta_only = cancelled
                || (!force_fp && !matches!(kind.as_str(), "marker_refresh" | "fingerprint_probe"));
            (meta_only, cancelled)
        } else {
            (false, false)
        };
        if !self.publish_probe_result_tx(&tx, row.file.file_id, p)? {
            return Ok(false);
        }
        let pending_fingerprint: bool = tx
            .query_row(
                "SELECT retry_fingerprint FROM probe_stage_state
                 WHERE file_id = ?1 AND context_key = ?2 AND stage = 'metadata'",
                params![id, p.expected.source_version],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(false);
        if metadata_only && !handoff_cancelled && pending_fingerprint {
            crate::auto_fingerprint::arm_auto_fingerprint_on(&tx, row, now_ms, true)?;
        }
        tx.execute(
            "DELETE FROM probe_stage_state
             WHERE file_id = ?1 AND context_key = ?2 AND stage = 'metadata'",
            params![id, p.expected.source_version],
        )?;
        tx.commit()?;
        Ok(true)
    }

    fn publish_probe_result_tx(
        &self,
        tx: &rusqlite::Connection,
        file_id: LedgerId,
        p: &ProbePublication<'_>,
    ) -> Result<bool, StoreError> {
        let id = file_id.to_string();
        let Some((library_id, media_id)) = file_owner_tx(tx, &id)? else {
            return Ok(false);
        };
        if current_version_tx(tx, &id)? != Some(p.expected.clone()) {
            return Ok(false);
        }
        crate::library_write::ensure_library_writable(tx, &library_id.to_string())?;
        crate::library_write::ensure_media_writable(tx, media_id)?;
        let before = read_file_summary_facts(tx, &id)?;
        let previous_duration: Option<i64> = tx.query_row(
            "SELECT duration_ms FROM library_files WHERE file_id=?1",
            params![id],
            |row| row.get(0),
        )?;
        write_quality_tx(tx, &id, p)?;
        if p.duration_ms
            .is_some_and(|duration| Some(duration) != previous_duration)
        {
            tx.execute(
                "DELETE FROM file_markers WHERE file_id=?1 AND source='theintrodb'",
                params![id],
            )?;
        }
        if let Some(details) = p.details {
            let merged = merge_details_tx(tx, &id, p.expected, details)?;
            upsert_file_details(tx, &id, &merged)?;
        }
        self.ensure_chapter_frames_for_updates(&[(id.clone(), Vec::new())])?;
        // A probe changes only this file's quality columns and cold details; its
        // coverage is untouched. Reduce from this file's before/after facts so one
        // probe never re-reads every other file of the Media (review L2).
        let after = read_file_summary_facts(tx, &id)?
            .ok_or_else(|| StoreError::Missing(format!("file {id}")))?;
        match before {
            Some(before) if before.published || after.published => {
                let units = read_file_units(tx, &id)?;
                reduce_library_media_incremental(
                    tx,
                    library_id,
                    media_id,
                    &ChangedFile {
                        before: Some(&before),
                        before_units: &units,
                        after: &after,
                        after_units: &units,
                    },
                )?;
            }
            Some(_) => {}
            None => reduce_library_media(tx, library_id, media_id)?,
        }
        Ok(true)
    }
}
