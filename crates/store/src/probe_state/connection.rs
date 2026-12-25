//! SQL on one explicitly borrowed database connection.
use super::*;

impl crate::LibraryConnection<'_> {
    pub fn get_probe_stage(
        &self,
        key: &ProbeStageKey,
    ) -> Result<Option<ProbeStageState>, StoreError> {
        let mut stmt = self.library.prepare(
            "SELECT status, failure_count, next_retry_at_ms, error_kind, error, active_job_id, retry_fingerprint, dispatch_claim_token, retry_target_json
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
                    let retry_fingerprint: bool = row.get::<_, i64>(6)? != 0;
                    let dispatch_claim_token: Option<String> = row.get(7)?;
                    let retry_target = parse_retry_target(row.get(8)?, 8)?;
                    Ok(ProbeStageState {
                        key: key.clone(),
                        status,
                        failure_count,
                        next_retry_at_ms,
                        error_kind,
                        error,
                        active_job_id,
                        retry_fingerprint,
                        dispatch_claim_token,
                        retry_target,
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
        let claimed =
            claim_probe_stage_tx(&tx, key, job_id, now_ms, false, CaptureIntent::Ordinary)?;
        if claimed.is_claimed() {
            tx.commit()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Capture work has already passed request admission. Same-job re-entry is
    /// allowed so an active unit can take multiple samples; only jobs marked
    /// `explicit_fingerprint_retry` may bypass backoff or exhaustion.
    pub fn claim_admitted_capture_stage(
        &self,
        key: &ProbeStageKey,
        job_id: &str,
        now_ms: i64,
    ) -> Result<CaptureStageClaim, StoreError> {
        if key.stage == ProbeStage::Metadata {
            return Ok(CaptureStageClaim::OwnershipLost);
        }
        let tx = crate::write_tx(self.library)?;
        let unit_state: Option<(bool, bool, Option<String>)> = tx
            .query_row(
                "SELECT j.explicit_fingerprint_retry,
                        CASE WHEN json_valid(u.analysis_context_json)
                             THEN json_extract(u.analysis_context_json, '$.retry_lease') IS NOT NULL
                             ELSE 0 END,
                        CASE WHEN json_valid(s.retry_target_json)
                             THEN json_extract(s.retry_target_json, '$.origin_job_id')
                             ELSE NULL END
                 FROM probe_job_units u
                 JOIN probe_jobs j ON j.id = u.job_id
                 LEFT JOIN probe_stage_state s
                   ON s.file_id = u.file_id AND s.context_key = ?3 AND s.stage = ?4
                 WHERE u.job_id = ?1 AND u.file_id = ?2 AND u.stage = 'fingerprint'
                   AND u.status = 'running' AND j.status IN ('queued', 'running')",
                params![job_id, key.ledger_id, key.context_key, key.stage.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((explicit, has_retry_lease, origin_job_id)) = unit_state else {
            return Ok(CaptureStageClaim::OwnershipLost);
        };
        let intent = if !explicit {
            CaptureIntent::Ordinary
        } else if has_retry_lease || origin_job_id.as_deref() == Some(job_id) {
            CaptureIntent::ResumeTarget
        } else {
            CaptureIntent::FreshExplicit
        };
        let claimed = claim_probe_stage_tx(&tx, key, job_id, now_ms, true, intent)?;
        if claimed.is_claimed() {
            tx.commit()?;
        }
        Ok(claimed)
    }

    /// Read-only pre-IO check: returns why any applicable capture stage cannot
    /// run right now without mutating `active_job_id`, `status`, or failure rows.
    pub fn capture_stage_block(
        &self,
        job_id: &str,
        ledger_id: &str,
        context_key: &str,
        stages: &[ProbeStage],
        now_ms: i64,
    ) -> Result<Option<CaptureStageClaim>, StoreError> {
        if job_id == "direct" {
            return Ok(None);
        }
        let explicit: Option<bool> = self
            .library
            .query_row(
                "SELECT j.explicit_fingerprint_retry FROM probe_job_units u JOIN probe_jobs j ON j.id=u.job_id
                 WHERE u.job_id=?1 AND u.file_id=?2 AND u.stage='fingerprint' AND u.status='running'
                   AND j.status IN ('queued','running')",
                params![job_id, ledger_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(explicit) = explicit else {
            return Ok(Some(CaptureStageClaim::OwnershipLost));
        };
        if explicit {
            return Ok(None);
        }
        for &stage in stages {
            if stage == ProbeStage::Metadata {
                continue;
            }
            let row: Option<(
                String,
                Option<String>,
                Option<i64>,
                u32,
                Option<String>,
                Option<String>,
            )> = self
                .library
                .query_row(
                    "SELECT status, active_job_id, next_retry_at_ms, failure_count, error_kind, retry_target_json
                     FROM probe_stage_state
                     WHERE file_id = ?1 AND context_key = ?2 AND stage = ?3",
                    params![ledger_id, context_key, stage.as_str()],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                        ))
                    },
                )
                .optional()?;
            let Some((
                status,
                active_job,
                next_retry,
                failure_count,
                error_kind,
                retry_target_json,
            )) = row
            else {
                continue;
            };
            if active_job.as_deref() == Some(job_id) && status == "running" {
                continue;
            }
            if active_job.is_some() || status == "running" {
                return Ok(Some(CaptureStageClaim::OwnershipLost));
            }
            if stage_is_exhausted(
                stage,
                &status,
                failure_count,
                error_kind.as_deref(),
                retry_target_json.as_deref(),
            ) {
                return Ok(Some(CaptureStageClaim::Exhausted));
            }
            if status == "failed" && next_retry.is_some_and(|due| due > now_ms) {
                return Ok(Some(CaptureStageClaim::Deferred));
            }
        }
        Ok(None)
    }

    pub fn mark_explicit_metadata_retry(&self, job_id: &str) -> Result<(), StoreError> {
        self.library.execute(
            "UPDATE probe_jobs SET explicit_metadata_retry = 1 WHERE id = ?1",
            [job_id],
        )?;
        Ok(())
    }

    pub fn mark_explicit_fingerprint_retry(&self, job_id: &str) -> Result<(), StoreError> {
        self.library.execute(
            "UPDATE probe_jobs SET explicit_fingerprint_retry = 1 WHERE id = ?1",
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
        let intent = if explicit {
            CaptureIntent::ResumeTarget
        } else {
            CaptureIntent::Ordinary
        };
        let claimed = claim_probe_stage_tx(&tx, key, job_id, now_ms, explicit, intent)?;
        if claimed.is_claimed() {
            tx.commit()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn finish_probe_stage(
        &self,
        key: &ProbeStageKey,
        job_id: &str,
        completion: &ProbeStageCompletion,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        self.finish_probe_stage_with_target(key, job_id, completion, None, None, now_ms)
    }

    pub fn finish_probe_stage_with_target(
        &self,
        key: &ProbeStageKey,
        job_id: &str,
        completion: &ProbeStageCompletion,
        retry_target: Option<&ProbeRetryTarget>,
        completed_window: Option<(i64, i64)>,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let tx = crate::write_tx(self.library)?;
        if matches!(completion, ProbeStageCompletion::Succeeded)
            && let Some(window) = completed_window
            && let Some(preserved) =
                preserve_uncovered_retry_target(&tx, key, job_id, window, now_ms)?
        {
            if preserved {
                tx.commit()?;
            }
            return Ok(preserved);
        }
        let target_json = match (completion, retry_target) {
            (ProbeStageCompletion::Failed { .. }, Some(target)) => {
                Some(serde_json::to_string(target)?)
            }
            _ => None,
        };
        let (status, err_kind, err_msg, next_retry, inc_fail) =
            resolve_stage_completion(&tx, key, completion, now_ms)?;
        let updated = if inc_fail {
            let retry_fingerprint = metadata_retry_fingerprint_flag(&tx, key, job_id)?;
            tx.execute(
                "UPDATE probe_stage_state
                 SET status = ?4,
                     failure_count = failure_count + 1,
                     next_retry_at_ms = ?5,
                     error_kind = ?6,
                     error = ?7,
                     active_job_id = NULL,
                     dispatched_until_ms = NULL,
                     dispatch_claim_token = NULL,
                     updated_at_ms = ?8,
                     retry_fingerprint = ?10,
                     retry_target_json = ?11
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
                    retry_fingerprint,
                    target_json,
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
                     dispatch_claim_token = NULL,
                     updated_at_ms = ?8,
                     retry_fingerprint = 0,
                     retry_target_json = NULL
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
        let mut rows = select_due_probe_stages(&tx, now_ms, limit, metadata, fingerprint, after)?;
        {
            let mut lease = tx.prepare_cached(
                "UPDATE probe_stage_state
                 SET dispatched_until_ms = ?4, dispatch_claim_token = ?5
                 WHERE file_id = ?1 AND context_key = ?2 AND stage = ?3",
            )?;
            for row in &mut rows {
                let token = uuid::Uuid::new_v4().to_string();
                lease.execute(params![
                    row.key.ledger_id,
                    row.key.context_key,
                    row.key.stage.as_str(),
                    now_ms.saturating_add(lease_ms),
                    &token,
                ])?;
                row.dispatch_claim_token = Some(token);
            }
        }
        tx.commit()?;
        Ok(rows)
    }

    pub fn has_leased_due_probe_stage(
        &self,
        key: &ProbeStageKey,
        lease_until_ms: i64,
        retry_fingerprint: bool,
        dispatch_claim_token: &str,
    ) -> Result<bool, StoreError> {
        self.library
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM probe_stage_state
                 WHERE file_id = ?1 AND context_key = ?2 AND stage = ?3
                   AND status = 'failed' AND active_job_id IS NULL
                   AND next_retry_at_ms IS NOT NULL
                   AND dispatched_until_ms = ?4
                   AND retry_fingerprint = ?5
                   AND dispatch_claim_token = ?6)",
                params![
                    key.ledger_id,
                    key.context_key,
                    key.stage.as_str(),
                    lease_until_ms,
                    retry_fingerprint,
                    dispatch_claim_token,
                ],
                |row| row.get(0),
            )
            .map_err(Into::into)
    }

    pub fn replace_leased_retry_target(
        &self,
        key: &ProbeStageKey,
        lease_until_ms: i64,
        retry_fingerprint: bool,
        dispatch_claim_token: &str,
        target: &ProbeRetryTarget,
    ) -> Result<bool, StoreError> {
        let target_json = serde_json::to_string(target)?;
        Ok(self.library.execute(
            "UPDATE probe_stage_state
             SET retry_target_json = ?7
             WHERE file_id = ?1 AND context_key = ?2 AND stage = ?3
               AND status = 'failed' AND active_job_id IS NULL
               AND next_retry_at_ms IS NOT NULL
               AND dispatched_until_ms = ?4
               AND retry_fingerprint = ?5
               AND dispatch_claim_token = ?6",
            params![
                key.ledger_id,
                key.context_key,
                key.stage.as_str(),
                lease_until_ms,
                retry_fingerprint,
                dispatch_claim_token,
                target_json,
            ],
        )? > 0)
    }

    pub fn finish_due_probe_stage_claim(
        &self,
        key: &ProbeStageKey,
        lease_until_ms: i64,
        retry_fingerprint: bool,
        dispatch_claim_token: &str,
        retire: bool,
    ) -> Result<bool, StoreError> {
        let sql = if retire {
            "DELETE FROM probe_stage_state WHERE file_id = ?1 AND context_key = ?2
             AND stage = ?3 AND dispatched_until_ms = ?4 AND retry_fingerprint = ?5
             AND dispatch_claim_token = ?6 AND status = 'failed' AND active_job_id IS NULL"
        } else {
            "UPDATE probe_stage_state SET dispatched_until_ms = NULL, dispatch_claim_token = NULL
             WHERE file_id = ?1 AND context_key = ?2 AND stage = ?3
             AND dispatched_until_ms = ?4 AND retry_fingerprint = ?5
             AND dispatch_claim_token = ?6 AND status = 'failed' AND active_job_id IS NULL"
        };
        Ok(self.library.execute(
            sql,
            params![
                key.ledger_id,
                key.context_key,
                key.stage.as_str(),
                lease_until_ms,
                retry_fingerprint,
                dispatch_claim_token,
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

fn preserve_uncovered_retry_target(
    tx: &rusqlite::Connection,
    key: &ProbeStageKey,
    job_id: &str,
    (start_ms, end_ms): (i64, i64),
    now_ms: i64,
) -> Result<Option<bool>, StoreError> {
    let existing: Option<(Option<String>, Option<i64>, Option<String>, u32)> = tx
        .query_row(
            "SELECT retry_target_json, next_retry_at_ms, error_kind, failure_count
             FROM probe_stage_state
             WHERE file_id = ?1 AND context_key = ?2 AND stage = ?3 AND active_job_id = ?4",
            params![key.ledger_id, key.context_key, key.stage.as_str(), job_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((Some(raw), next_retry, error_kind, failure_count)) = existing else {
        return Ok(None);
    };
    if error_kind.as_deref() == Some("cancelled")
        || failure_count == 0
        || (next_retry.is_none() && failure_count < 5)
    {
        return Ok(None);
    }
    let pending: ProbeRetryTarget = serde_json::from_str(&raw)?;
    if pending.covered_by(start_ms, end_ms) {
        return Ok(None);
    }
    let updated = tx.execute(
        "UPDATE probe_stage_state
         SET status = 'failed',
             next_retry_at_ms = ?5,
             active_job_id = NULL,
             dispatched_until_ms = NULL,
             dispatch_claim_token = NULL,
             updated_at_ms = ?6,
             retry_fingerprint = 0
         WHERE file_id = ?1 AND context_key = ?2 AND stage = ?3 AND active_job_id = ?4",
        params![
            key.ledger_id,
            key.context_key,
            key.stage.as_str(),
            job_id,
            next_retry,
            now_ms,
        ],
    )?;
    Ok(Some(updated > 0))
}

fn resolve_stage_completion(
    tx: &rusqlite::Connection,
    key: &ProbeStageKey,
    completion: &ProbeStageCompletion,
    now_ms: i64,
) -> Result<
    (
        ProbeStageStatus,
        Option<String>,
        Option<String>,
        Option<i64>,
        bool,
    ),
    StoreError,
> {
    match completion {
        ProbeStageCompletion::Succeeded => {
            Ok((ProbeStageStatus::Succeeded, None, None, None, false))
        }
        ProbeStageCompletion::NotApplicable { error_kind, error } => Ok((
            ProbeStageStatus::NotApplicable,
            error_kind.clone(),
            error.clone(),
            None,
            false,
        )),
        ProbeStageCompletion::Cancelled { reason } => Ok((
            ProbeStageStatus::Cancelled,
            Some("cancelled".to_string()),
            Some(reason.clone()),
            None,
            false,
        )),
        ProbeStageCompletion::Failed { error_kind, error } => {
            let current_fail: u32 = tx
                .query_row(
                    "SELECT failure_count FROM probe_stage_state WHERE file_id = ?1 AND context_key = ?2 AND stage = ?3",
                    params![key.ledger_id, key.context_key, key.stage.as_str()],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0);
            let next_retry = retry_delay_ms(current_fail + 1).map(|d| now_ms + d);
            Ok((
                ProbeStageStatus::Failed,
                Some(error_kind.clone()),
                Some(error.clone()),
                next_retry,
                true,
            ))
        }
    }
}

fn metadata_retry_fingerprint_flag(
    tx: &rusqlite::Connection,
    key: &ProbeStageKey,
    job_id: &str,
) -> Result<bool, StoreError> {
    if key.stage != ProbeStage::Metadata {
        return Ok(false);
    }
    Ok(tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM probe_job_units u
             JOIN probe_jobs j ON j.id = u.job_id
             JOIN library_files f ON f.file_id = u.file_id
             WHERE u.job_id = ?1
               AND u.file_id = ?2
               AND u.stage = 'metadata'
               AND u.status IN ('queued', 'running')
               AND j.status IN ('queued', 'running')
               AND u.file_revision = f.file_revision
               AND u.source_version = f.source_version
               AND f.source_version = ?3
               AND (u.error IS NULL OR instr(u.error, ?4) <> 1)
               AND (
                   u.force_fingerprint != 0
                   OR j.kind IN ('marker_refresh', 'fingerprint_probe')
                   OR EXISTS(
                       SELECT 1 FROM probe_stage_state s
                       JOIN media m ON m.media_id = f.media_id
                       JOIN libraries l ON l.library_id = f.library_id
                       JOIN library_roots r ON r.root_id = f.root_id AND r.enabled = 1
                       WHERE s.file_id = f.file_id
                         AND s.context_key = ?3
                         AND s.stage = 'metadata'
                         AND s.retry_fingerprint = 1
                         AND f.kind = 'tv' AND m.kind = 'tv'
                         AND f.missing_at IS NULL
                         AND f.presence_state = 'present'
                         AND f.publication_state = 'published'
                         AND (SELECT COUNT(*) FROM library_file_units lu WHERE lu.file_id = f.file_id) = 1
                         AND l.lifecycle_state = 'ready'
                         AND l.detect_intros = 1
                         AND l.enable_fingerprint = 1
                         AND NOT EXISTS (SELECT 1 FROM library_removals rm WHERE rm.library_id = f.library_id)
                   )
               )
         )",
        params![
            job_id,
            key.ledger_id,
            key.context_key,
            crate::probe_tasks::FINGERPRINT_HANDOFF_CANCEL_PREFIX,
        ],
        |r| r.get(0),
    )?)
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
        "SELECT file_id, context_key, stage, status, failure_count, next_retry_at_ms, error_kind, error, active_job_id, retry_fingerprint, dispatch_claim_token, retry_target_json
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
