//! SQL on one explicitly borrowed database connection.
use super::*;

impl crate::LibraryConnection<'_> {
    pub fn get_probe_stage(
        &self,
        key: &ProbeStageKey,
    ) -> Result<Option<ProbeStageState>, StoreError> {
        let mut stmt = self.library.prepare(
            "SELECT status, failure_count, next_retry_at_ms, error_kind, error, active_job_id
             FROM probe_stage_state
             WHERE file_id = ?1 AND context_key = ?2 AND stage = ?3",
        )?;
        let row = stmt
            .query_row(
                params![key.ledger_id, key.context_key, key.stage.as_str()],
                |row| {
                    let status_str: String = row.get(0)?;
                    let status = ProbeStageStatus::from_str(&status_str)
                        .unwrap_or(ProbeStageStatus::Pending);
                    let failure_count: u32 = row.get(1)?;
                    let next_retry_at_ms: Option<i64> = row.get(2)?;
                    let error_kind: Option<String> = row.get(3)?;
                    let error: Option<String> = row.get(4)?;
                    let active_job_id: Option<String> = row.get(5)?;
                    Ok(ProbeStageState {
                        key: key.clone(),
                        status,
                        failure_count,
                        next_retry_at_ms,
                        error_kind,
                        error,
                        active_job_id,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn claim_probe_stage(
        &self,
        key: &ProbeStageKey,
        job_id: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let tx = crate::write_tx(self.library)?;
        let claimed = claim_probe_stage_tx(&tx, key, job_id, now_ms, false)?;
        if claimed {
            tx.commit()?;
        }
        Ok(claimed)
    }

    /// Capture work has already passed request admission. An explicit retry can
    /// own its receipt before the ordinary retry deadline, but cannot steal an
    /// active stage or use another file's durable unit as admission.
    pub fn claim_admitted_capture_stage(
        &self,
        key: &ProbeStageKey,
        job_id: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        if key.stage == ProbeStage::Metadata {
            return Ok(false);
        }
        let tx = crate::write_tx(self.library)?;
        let admitted: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM probe_job_units u JOIN probe_jobs j ON j.id=u.job_id
             WHERE u.job_id=?1 AND u.file_id=?2 AND u.stage='fingerprint' AND u.status='running'
               AND j.status IN ('queued','running'))",
            params![job_id, key.ledger_id],
            |row| row.get(0),
        )?;
        if !admitted {
            return Ok(false);
        }
        let claimed = claim_probe_stage_tx(&tx, key, job_id, now_ms, true)?;
        if claimed {
            tx.commit()?;
        }
        Ok(claimed)
    }

    pub fn mark_explicit_metadata_retry(&self, job_id: &str) -> Result<(), StoreError> {
        self.library.execute(
            "UPDATE probe_jobs SET explicit_metadata_retry = 1 WHERE id = ?1",
            [job_id],
        )?;
        Ok(())
    }

    pub fn claim_metadata_failure(
        &self,
        key: &ProbeStageKey,
        job_id: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let tx = crate::write_tx(self.library)?;
        let explicit: Option<bool> = tx.query_row(
            "SELECT j.explicit_metadata_retry FROM probe_jobs j JOIN probe_job_units u ON u.job_id = j.id
             JOIN library_files f ON f.file_id = u.file_id
             WHERE j.id = ?1 AND u.file_id = ?2 AND u.stage = 'metadata' AND u.status = 'running'
               AND j.status IN ('queued', 'running') AND u.file_revision = f.file_revision
               AND u.source_version = f.source_version AND f.source_version = ?3",
            params![job_id, key.ledger_id, key.context_key], |row| row.get(0),
        ).optional()?;
        let Some(explicit) = explicit else {
            return Ok(false);
        };
        if !explicit
            && self.get_probe_stage(key)?.is_some_and(|stage| {
                stage.status == ProbeStageStatus::Failed && stage.failure_count >= 5
            })
        {
            return Ok(false);
        }
        let claimed = claim_probe_stage_tx(&tx, key, job_id, now_ms, explicit)?;
        if claimed {
            tx.commit()?;
        }
        Ok(claimed)
    }

    pub fn finish_probe_stage(
        &self,
        key: &ProbeStageKey,
        job_id: &str,
        completion: &ProbeStageCompletion,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let tx = crate::write_tx(self.library)?;
        let (status, err_kind, err_msg, next_retry, inc_fail) = match completion {
            ProbeStageCompletion::Succeeded => {
                (ProbeStageStatus::Succeeded, None, None, None, false)
            }
            ProbeStageCompletion::NotApplicable => {
                (ProbeStageStatus::NotApplicable, None, None, None, false)
            }
            ProbeStageCompletion::Cancelled { reason } => (
                ProbeStageStatus::Cancelled,
                Some("cancelled".to_string()),
                Some(reason.clone()),
                None,
                false,
            ),
            ProbeStageCompletion::Failed { error_kind, error } => {
                let current_fail: u32 = tx.query_row(
                    "SELECT failure_count FROM probe_stage_state WHERE file_id = ?1 AND context_key = ?2 AND stage = ?3",
                    params![key.ledger_id, key.context_key, key.stage.as_str()],
                    |r| r.get(0),
                ).optional()?.unwrap_or(0);
                let new_fail = current_fail + 1;
                let delay = retry_delay_ms(new_fail);
                let next_retry = delay.map(|d| now_ms + d);
                (
                    ProbeStageStatus::Failed,
                    Some(error_kind.clone()),
                    Some(error.clone()),
                    next_retry,
                    true,
                )
            }
        };

        let updated = if inc_fail {
            tx.execute(
                "UPDATE probe_stage_state
                 SET status = ?4,
                     failure_count = failure_count + 1,
                     next_retry_at_ms = ?5,
                     error_kind = ?6,
                     error = ?7,
                     active_job_id = NULL,
                     dispatched_until_ms = NULL,
                     updated_at_ms = ?8
                 WHERE file_id = ?1 AND context_key = ?2 AND stage = ?3 AND active_job_id = ?9",
                params![
                    key.ledger_id,
                    key.context_key,
                    key.stage.as_str(),
                    status.as_str(),
                    next_retry,
                    err_kind,
                    err_msg,
                    now_ms,
                    job_id,
                ],
            )?
        } else {
            tx.execute(
                "UPDATE probe_stage_state
                 SET status = ?4,
                     next_retry_at_ms = ?5,
                     error_kind = ?6,
                     error = ?7,
                     active_job_id = NULL,
                     dispatched_until_ms = NULL,
                     updated_at_ms = ?8
                 WHERE file_id = ?1 AND context_key = ?2 AND stage = ?3 AND active_job_id = ?9",
                params![
                    key.ledger_id,
                    key.context_key,
                    key.stage.as_str(),
                    status.as_str(),
                    next_retry,
                    err_kind,
                    err_msg,
                    now_ms,
                    job_id,
                ],
            )?
        };

        if updated > 0 {
            tx.commit()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn claim_due_probe_stages(
        &self,
        now_ms: i64,
        lease_ms: i64,
        limit: usize,
    ) -> Result<Vec<ProbeStageState>, StoreError> {
        self.claim_due_probe_stages_for_queues(now_ms, lease_ms, limit, true, true, None)
    }

    pub fn claim_due_probe_stages_for_queues(
        &self,
        now_ms: i64,
        lease_ms: i64,
        limit: usize,
        metadata: bool,
        fingerprint: bool,
        after: Option<&ProbeRetryCursor>,
    ) -> Result<Vec<ProbeStageState>, StoreError> {
        if limit == 0 || (!metadata && !fingerprint) {
            return Ok(Vec::new());
        }
        let tx = crate::write_tx(self.library)?;
        let rows = select_due_probe_stages(&tx, now_ms, limit, metadata, fingerprint, after)?;
        {
            let mut lease = tx.prepare_cached(
                "UPDATE probe_stage_state SET dispatched_until_ms = ?4
                 WHERE file_id = ?1 AND context_key = ?2 AND stage = ?3",
            )?;
            for row in &rows {
                lease.execute(params![
                    row.key.ledger_id,
                    row.key.context_key,
                    row.key.stage.as_str(),
                    now_ms.saturating_add(lease_ms)
                ])?;
            }
        }
        tx.commit()?;
        Ok(rows)
    }

    pub fn finish_due_probe_stage_claim(
        &self,
        key: &ProbeStageKey,
        lease_until_ms: i64,
        retire: bool,
    ) -> Result<bool, StoreError> {
        let sql = if retire {
            "DELETE FROM probe_stage_state WHERE file_id = ?1 AND context_key = ?2
             AND stage = ?3 AND dispatched_until_ms = ?4 AND status = 'failed' AND active_job_id IS NULL"
        } else {
            "UPDATE probe_stage_state SET dispatched_until_ms = NULL WHERE file_id = ?1 AND context_key = ?2
             AND stage = ?3 AND dispatched_until_ms = ?4 AND status = 'failed' AND active_job_id IS NULL"
        };
        Ok(self.library.execute(
            sql,
            params![
                key.ledger_id,
                key.context_key,
                key.stage.as_str(),
                lease_until_ms
            ],
        )? > 0)
    }

    pub fn retire_probe_stage(&self, key: &ProbeStageKey) -> Result<bool, StoreError> {
        Ok(self.library.execute(
            "DELETE FROM probe_stage_state WHERE file_id = ?1 AND context_key = ?2 AND stage = ?3",
            params![key.ledger_id, key.context_key, key.stage.as_str()],
        )? > 0)
    }

    pub fn adopt_probe_context(
        &self,
        ledger_id: &str,
        context_key: &str,
    ) -> Result<usize, StoreError> {
        Ok(self.library.execute(
            "DELETE FROM probe_stage_state WHERE file_id = ?1 AND context_key <> ?2",
            params![ledger_id, context_key],
        )?)
    }

    pub fn season_comparison_digest(
        &self,
        media_id: &str,
        season: u32,
    ) -> Result<Option<String>, StoreError> {
        self.library
            .query_row(
                "SELECT comparison_digest FROM probe_season_comparison_history
                 WHERE media_id = ?1 AND season = ?2",
                params![media_id, season],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn save_season_comparison_digest(
        &self,
        media_id: &str,
        season: u32,
        digest: &str,
        published_at_ms: i64,
    ) -> Result<(), StoreError> {
        self.library.execute(
            "INSERT INTO probe_season_comparison_history (
                 media_id, season, comparison_digest, published_at_ms
             ) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(media_id, season) DO UPDATE SET
               comparison_digest = excluded.comparison_digest,
               published_at_ms = excluded.published_at_ms",
            params![media_id, season, digest, published_at_ms],
        )?;
        Ok(())
    }
}

fn select_due_probe_stages(
    tx: &rusqlite::Connection,
    now_ms: i64,
    limit: usize,
    metadata: bool,
    fingerprint: bool,
    after: Option<&ProbeRetryCursor>,
) -> Result<Vec<ProbeStageState>, StoreError> {
    // Keep the indexable tuple bound out of an OR expression: when resuming,
    // SQLite can seek the new page rather than walking the blocked prefix.
    let cursor = if after.is_some() {
        "AND (next_retry_at_ms, file_id, context_key, stage) > (?5, ?6, ?7, ?8)"
    } else {
        ""
    };
    let mut stmt = tx.prepare_cached(&format!(
        "SELECT file_id, context_key, stage, status, failure_count, next_retry_at_ms, error_kind, error, active_job_id
         FROM probe_stage_state
         WHERE status = 'failed' AND next_retry_at_ms IS NOT NULL AND active_job_id IS NULL
           AND next_retry_at_ms <= ?1
           AND ((?3 AND stage = 'metadata') OR (?4 AND stage IN ('intro', 'outro')))
           AND (dispatched_until_ms IS NULL OR dispatched_until_ms <= ?1)
           {cursor}
         ORDER BY next_retry_at_ms, file_id, context_key, stage
         LIMIT ?2",
    ))?;
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut rows = match after {
        None => stmt.query(params![now_ms, limit, metadata, fingerprint])?,
        Some(after) => stmt.query(params![
            now_ms,
            limit,
            metadata,
            fingerprint,
            after.next_retry_at_ms,
            after.key.ledger_id,
            after.key.context_key,
            after.key.stage.as_str(),
        ])?,
    };
    let mut selected = Vec::new();
    while let Some(row) = rows.next()? {
        selected.push(stage_row(row)?);
    }
    Ok(selected)
}
