//! SQL on one explicitly borrowed database connection.
use super::*;

impl crate::SubscribeConnection<'_> {
    pub fn touch_pending_progress(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
        progress: f64,
        now: i64,
    ) -> Result<Option<i64>, StoreError> {
        let id = subscribe_id.to_string();
        self.subscribe.execute(
            "UPDATE pending_downloads SET last_progress = ?3, last_progress_at = ?4
             WHERE subscribe_id = ?1 AND enclosure = ?2 AND ?3 > COALESCE(last_progress, 0.0) + 1e-9",
            params![id, enclosure, progress, now],
        )?;
        Ok(self
            .subscribe
            .query_row(
                "SELECT COALESCE(last_progress_at, NULLIF(submitted_at, 0)) FROM pending_downloads
                 WHERE subscribe_id = ?1 AND enclosure = ?2",
                params![id, enclosure],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten())
    }

    pub fn mark_pending_stalled(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
    ) -> Result<(), StoreError> {
        self.subscribe.execute(
            "UPDATE pending_downloads SET state = 'stalled'
             WHERE subscribe_id = ?1 AND enclosure = ?2 AND state = 'active'",
            params![subscribe_id.to_string(), enclosure],
        )?;
        Ok(())
    }

    pub fn note_probe_wait(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
        operation_id: &str,
        now: i64,
    ) -> Result<Option<(i64, i64)>, StoreError> {
        Ok(self
            .subscribe
            .query_row(
                "UPDATE pending_downloads
             SET probe_wait_attempts = COALESCE(probe_wait_attempts, 0) + 1,
                 probe_wait_since = COALESCE(probe_wait_since, ?4)
             WHERE subscribe_id = ?1 AND enclosure = ?2 AND operation_id = ?3
               AND state = 'active' AND submitted_at > 0
             RETURNING probe_wait_attempts, probe_wait_since",
                params![subscribe_id.to_string(), enclosure, operation_id, now],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    pub fn set_pending_info_hash(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
        hash: &str,
    ) -> Result<(), StoreError> {
        self.subscribe.execute(
            "UPDATE pending_downloads SET info_hash = ?3 WHERE subscribe_id = ?1 AND enclosure = ?2",
            params![subscribe_id.to_string(), enclosure, hash.to_ascii_lowercase()],
        )?;
        Ok(())
    }

    pub fn load_pending_info_hashes(
        &self,
        subscribe_id: SubscribeId,
    ) -> Result<std::collections::HashMap<String, String>, StoreError> {
        let mut stmt = self.subscribe.prepare(
            "SELECT enclosure, info_hash FROM pending_downloads
             WHERE subscribe_id = ?1 AND state = 'active' AND info_hash IS NOT NULL",
        )?;
        let rows = stmt.query_map([subscribe_id.to_string()], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn pending_hash_for_removal(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
    ) -> Result<Option<String>, StoreError> {
        let hash: Option<String> = self
            .subscribe
            .query_row(
                "SELECT info_hash FROM pending_downloads
                 WHERE subscribe_id = ?1 AND enclosure = ?2
                   AND state IN ('active', 'imported') AND info_hash IS NOT NULL",
                params![subscribe_id.to_string(), enclosure],
                |row| row.get(0),
            )
            .optional()?;
        Ok(hash
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| !h.is_empty()))
    }

    pub fn set_pending_selective_for_operation(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
        operation_id: &str,
        missing: Option<&str>,
    ) -> Result<bool, StoreError> {
        Ok(self.subscribe.execute(
            "UPDATE pending_downloads SET selective_missing = ?4
             WHERE subscribe_id = ?1 AND enclosure = ?2 AND operation_id = ?3
               AND state = 'active' AND submitted_at > 0",
            params![subscribe_id.to_string(), enclosure, operation_id, missing],
        )? == 1)
    }

    pub fn load_pending_selective(
        &self,
        subscribe_id: SubscribeId,
    ) -> Result<HashMap<String, DeferredFileSelection>, StoreError> {
        let mut stmt = self.subscribe.prepare(
            "SELECT p.enclosure, p.operation_id, p.info_hash, p.selective_missing, p.title, d.downloader_id
             FROM pending_downloads p
             JOIN download_operations d ON d.operation_id = p.operation_id
             WHERE p.subscribe_id = ?1 AND p.state = 'active' AND p.submitted_at > 0
               AND p.selective_missing IS NOT NULL AND d.state = 'submitted'
               AND d.downloader_retired_at IS NULL AND d.info_hash = p.info_hash COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([subscribe_id.to_string()], |row| {
            Ok((
                row.get(0)?,
                DeferredFileSelection {
                    operation_id: row.get(1)?,
                    info_hash: row.get(2)?,
                    missing: row.get(3)?,
                    torrent_title: row.get(4)?,
                    downloader_id: crate::maps::parse_id(row.get(5)?, 5)?,
                },
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn pending_selection_evidence(
        &self,
        subscribe_id: SubscribeId,
        check: &PendingSelectionCheck<'_>,
    ) -> Result<Option<PendingSelectionEvidence>, StoreError> {
        self.subscribe
            .query_row(
                "SELECT d.endpoint_fingerprint, d.session_id, d.task_instance_id, d.ownership_tag
                 FROM pending_downloads p
                 JOIN download_operations d ON d.operation_id = p.operation_id
                 WHERE p.subscribe_id = ?1 AND p.enclosure = ?2 AND p.operation_id = ?3
                   AND p.state = 'active' AND p.submitted_at > 0 AND p.info_hash = ?4 COLLATE NOCASE
                   AND (?5 IS NULL OR p.selective_missing = ?5)
                   AND d.subscribe_id = p.subscribe_id AND d.enclosure = p.enclosure
                   AND d.state = 'submitted' AND d.info_hash = p.info_hash COLLATE NOCASE
                   AND d.downloader_id = ?6 AND d.downloader_retired_at IS NULL
                   AND json_extract(p.torrent_json, '$.downloader_id') = d.downloader_id",
                params![
                    subscribe_id.to_string(),
                    check.enclosure,
                    check.operation_id,
                    check.info_hash,
                    check.missing,
                    check.downloader_id.to_string(),
                ],
                |row| {
                    Ok(PendingSelectionEvidence {
                        endpoint: row.get(0)?,
                        session_id: row.get(1)?,
                        task_instance_id: row.get(2)?,
                        ownership_tag: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }
}
