//! Retry-lease ownership, selected audio persistence, and finite invalid-plan termination.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnitRetryLease {
    pub context_key: String,
    pub stage: ProbeStage,
    pub claim_token: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanSyncOutcome {
    Synced,
    Stale,
    OwnershipLost,
}

impl Store {
    pub fn probe_unit_selected_audio(
        &self,
        job_id: &str,
        ledger_id: &str,
    ) -> Result<Option<u32>, StoreError> {
        self.with_library_read(|db| db.probe_unit_selected_audio(job_id, ledger_id))
    }

    pub fn probe_unit_retry_lease(
        &self,
        job_id: &str,
        ledger_id: &str,
    ) -> Result<Option<UnitRetryLease>, StoreError> {
        self.with_library_read(|db| db.probe_unit_retry_lease(job_id, ledger_id))
    }
}

impl crate::LibraryConnection<'_> {
    pub fn probe_unit_retry_lease(
        &self,
        job_id: &str,
        ledger_id: &str,
    ) -> Result<Option<UnitRetryLease>, StoreError> {
        let row: Option<(Option<String>, Option<String>, Option<String>)> = self
            .library
            .query_row(
                "SELECT
                     CASE WHEN json_valid(analysis_context_json) THEN json_extract(analysis_context_json, '$.retry_lease.context_key') END,
                     CASE WHEN json_valid(analysis_context_json) THEN json_extract(analysis_context_json, '$.retry_lease.stage') END,
                     CASE WHEN json_valid(analysis_context_json) THEN json_extract(analysis_context_json, '$.retry_lease.claim_token') END
                 FROM probe_job_units
                 WHERE job_id = ?1 AND file_id = ?2",
                params![job_id, ledger_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((Some(context_key), Some(stage_str), Some(claim_token))) = row else {
            return Ok(None);
        };
        let Some(stage) = ProbeStage::from_str(&stage_str) else {
            return Ok(None);
        };
        Ok(Some(UnitRetryLease {
            context_key,
            stage,
            claim_token,
        }))
    }

    /// Atomically persist a reconciled sampling plan and its matching leased retry target.
    /// Rejects stale writes when duration, unit ownership, lease token, or prior target moved.
    #[allow(clippy::too_many_arguments)]
    pub fn sync_reconciled_unit_plan_and_target(
        &self,
        job_id: &str,
        ledger_id: &str,
        source_version: &str,
        expected_metadata_duration_ms: Option<i64>,
        expected_plan_json: &str,
        next_plan_json: &str,
        expected_lease: Option<&UnitRetryLease>,
        expected_target: Option<&ProbeRetryTarget>,
        next_target: Option<&ProbeRetryTarget>,
        terminal_reason: Option<&str>,
        now_ms: i64,
    ) -> Result<PlanSyncOutcome, StoreError> {
        let tx = crate::write_tx(self.library)?;
        if let Some(outcome) = check_sync_preconditions(
            self,
            &tx,
            job_id,
            ledger_id,
            source_version,
            expected_metadata_duration_ms,
            expected_plan_json,
            expected_lease,
        )? {
            return Ok(outcome);
        }
        if let Some(lease) = expected_lease
            && !sync_leased_retry_target(
                &tx,
                job_id,
                ledger_id,
                lease,
                expected_target,
                next_target,
                terminal_reason,
                now_ms,
            )?
        {
            return Ok(PlanSyncOutcome::Stale);
        }
        let updated = tx.execute(
            "UPDATE probe_job_units SET sampling_plan_json = ?3
             WHERE job_id = ?1 AND file_id = ?2 AND stage = 'fingerprint'
               AND status IN ('queued', 'running') AND sampling_plan_json = ?4",
            params![job_id, ledger_id, next_plan_json, expected_plan_json],
        )?;
        if updated != 1 {
            return Ok(PlanSyncOutcome::Stale);
        }
        tx.commit()?;
        Ok(PlanSyncOutcome::Synced)
    }

    pub fn record_unit_retry_lease(
        &self,
        job_id: &str,
        ledger_id: &str,
        context_key: &str,
        stage: ProbeStage,
        claim_token: &str,
    ) -> Result<(), StoreError> {
        self.library.execute(
            "UPDATE probe_job_units
             SET analysis_context_json = json_set(
                 COALESCE(CASE WHEN json_valid(analysis_context_json) THEN analysis_context_json END, '{}'),
                 '$.retry_lease',
                 json_object('context_key', ?3, 'stage', ?4, 'claim_token', ?5)
             )
             WHERE job_id = ?1 AND file_id = ?2",
            params![job_id, ledger_id, context_key, stage.as_str(), claim_token],
        )?;
        Ok(())
    }

    pub fn record_unit_selected_audio(
        &self,
        job_id: &str,
        ledger_id: &str,
        selected_audio_index: u32,
    ) -> Result<(), StoreError> {
        self.library.execute(
            "UPDATE probe_job_units
             SET analysis_context_json = json_set(
                 COALESCE(CASE WHEN json_valid(analysis_context_json) THEN analysis_context_json END, '{}'),
                 '$.selected_audio_index',
                 ?3
             )
             WHERE job_id = ?1 AND file_id = ?2",
            params![job_id, ledger_id, i64::from(selected_audio_index)],
        )?;
        Ok(())
    }

    pub fn probe_unit_selected_audio(
        &self,
        job_id: &str,
        ledger_id: &str,
    ) -> Result<Option<u32>, StoreError> {
        let value: Option<i64> = self
            .library
            .query_row(
                "SELECT CASE WHEN json_valid(analysis_context_json)
                         THEN json_extract(analysis_context_json, '$.selected_audio_index')
                        END
                 FROM probe_job_units
                 WHERE job_id = ?1 AND file_id = ?2",
                params![job_id, ledger_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(value.and_then(|v| u32::try_from(v).ok()))
    }

    pub fn inherit_prior_fingerprint_attempts(
        &self,
        previous_job: &str,
        file_id: &str,
        raw_plan_json: &str,
    ) -> Result<String, StoreError> {
        crate::probe_analysis::deferred::inherit_prior_attempts(
            self.library,
            previous_job,
            file_id,
            raw_plan_json,
        )
    }

    pub fn cancel_probe_stage_for_unit_or_lease(
        &self,
        job_id: &str,
        ledger_id: &str,
        reason: &str,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let tx = crate::write_tx(self.library)?;
        crate::probe_tasks::cancel_stage_state_for_unit(&tx, ledger_id, job_id, reason, now_ms)?;
        tx.commit()?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn mark_leased_due_probe_stage_not_applicable(
        &self,
        key: &ProbeStageKey,
        lease_until_ms: i64,
        retry_fingerprint: bool,
        dispatch_claim_token: &str,
        error_kind: &str,
        error: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        Ok(self.library.execute(
            "UPDATE probe_stage_state
             SET status = 'not_applicable',
                 next_retry_at_ms = NULL,
                 active_job_id = NULL,
                 dispatched_until_ms = NULL,
                 dispatch_claim_token = NULL,
                 retry_target_json = NULL,
                 error_kind = ?5,
                 error = ?6,
                 updated_at_ms = ?7
             WHERE file_id = ?1
               AND context_key = ?2
               AND stage = ?3
               AND status = 'failed'
               AND active_job_id IS NULL
               AND dispatched_until_ms = ?4
               AND retry_fingerprint = ?8
               AND dispatch_claim_token = ?9",
            params![
                key.ledger_id,
                key.context_key,
                key.stage.as_str(),
                lease_until_ms,
                error_kind,
                error,
                now_ms,
                retry_fingerprint,
                dispatch_claim_token,
            ],
        )? > 0)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn defer_leased_due_probe_stage(
        &self,
        key: &ProbeStageKey,
        lease_until_ms: i64,
        retry_fingerprint: bool,
        dispatch_claim_token: &str,
        next_retry_at_ms: i64,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        Ok(self.library.execute(
            "UPDATE probe_stage_state
             SET next_retry_at_ms = ?5,
                 active_job_id = NULL,
                 dispatched_until_ms = NULL,
                 dispatch_claim_token = NULL,
                 updated_at_ms = ?6
             WHERE file_id = ?1
               AND context_key = ?2
               AND stage = ?3
               AND status = 'failed'
               AND active_job_id IS NULL
               AND dispatched_until_ms = ?4
               AND retry_fingerprint = ?7
               AND dispatch_claim_token = ?8",
            params![
                key.ledger_id,
                key.context_key,
                key.stage.as_str(),
                lease_until_ms,
                next_retry_at_ms,
                now_ms,
                retry_fingerprint,
                dispatch_claim_token,
            ],
        )? > 0)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn fail_leased_due_probe_stage(
        &self,
        key: &ProbeStageKey,
        lease_until_ms: i64,
        retry_fingerprint: bool,
        dispatch_claim_token: &str,
        error_kind: &str,
        error: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        Ok(self.library.execute(
            "UPDATE probe_stage_state
             SET status = 'failed',
                 failure_count = 5,
                 next_retry_at_ms = NULL,
                 active_job_id = NULL,
                 dispatched_until_ms = NULL,
                 dispatch_claim_token = NULL,
                 retry_target_json = NULL,
                 error_kind = ?5,
                 error = ?6,
                 updated_at_ms = ?7
             WHERE file_id = ?1
               AND context_key = ?2
               AND stage = ?3
               AND status = 'failed'
               AND active_job_id IS NULL
               AND dispatched_until_ms = ?4
               AND retry_fingerprint = ?8
               AND dispatch_claim_token = ?9",
            params![
                key.ledger_id,
                key.context_key,
                key.stage.as_str(),
                lease_until_ms,
                error_kind,
                error,
                now_ms,
                retry_fingerprint,
                dispatch_claim_token,
            ],
        )? > 0)
    }

    pub fn fail_probe_stage_for_unit_or_lease(
        &self,
        job_id: &str,
        ledger_id: &str,
        error_kind: &str,
        error: &str,
        now_ms: i64,
    ) -> Result<usize, StoreError> {
        let tx = crate::write_tx(self.library)?;
        let mut updated = tx.execute(
            "UPDATE probe_stage_state
             SET status = 'failed',
                 failure_count = 5,
                 next_retry_at_ms = NULL,
                 active_job_id = NULL,
                 dispatched_until_ms = NULL,
                 dispatch_claim_token = NULL,
                 retry_target_json = NULL,
                 error_kind = ?3,
                 error = ?4,
                 updated_at_ms = ?5
             WHERE file_id = ?1 AND active_job_id = ?2",
            params![ledger_id, job_id, error_kind, error, now_ms],
        )?;
        let lease: Option<(Option<String>, Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT
                     CASE WHEN json_valid(analysis_context_json) THEN json_extract(analysis_context_json, '$.retry_lease.context_key') END,
                     CASE WHEN json_valid(analysis_context_json) THEN json_extract(analysis_context_json, '$.retry_lease.stage') END,
                     CASE WHEN json_valid(analysis_context_json) THEN json_extract(analysis_context_json, '$.retry_lease.claim_token') END
                 FROM probe_job_units
                 WHERE job_id = ?1 AND file_id = ?2",
                params![job_id, ledger_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((Some(context_key), Some(stage), Some(claim_token))) = lease {
            updated += tx.execute(
                "UPDATE probe_stage_state
                 SET status = 'failed',
                     failure_count = 5,
                     next_retry_at_ms = NULL,
                     active_job_id = NULL,
                     dispatched_until_ms = NULL,
                     dispatch_claim_token = NULL,
                     retry_target_json = NULL,
                     error_kind = ?5,
                     error = ?6,
                     updated_at_ms = ?7
                 WHERE file_id = ?1
                   AND context_key = ?2
                   AND stage = ?3
                   AND status = 'failed'
                   AND active_job_id IS NULL
                   AND dispatch_claim_token = ?4",
                params![
                    ledger_id,
                    context_key,
                    stage,
                    claim_token,
                    error_kind,
                    error,
                    now_ms,
                ],
            )?;
        }
        tx.commit()?;
        Ok(updated)
    }
}

#[allow(clippy::too_many_arguments)]
fn check_sync_preconditions(
    conn: &crate::LibraryConnection<'_>,
    tx: &rusqlite::Connection,
    job_id: &str,
    ledger_id: &str,
    source_version: &str,
    expected_metadata_duration_ms: Option<i64>,
    expected_plan_json: &str,
    expected_lease: Option<&UnitRetryLease>,
) -> Result<Option<PlanSyncOutcome>, StoreError> {
    let unit_row: Option<(
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = tx
        .query_row(
            "SELECT u.sampling_plan_json,
                    CASE WHEN json_valid(u.analysis_context_json) THEN json_extract(u.analysis_context_json, '$.retry_lease.context_key') END,
                    CASE WHEN json_valid(u.analysis_context_json) THEN json_extract(u.analysis_context_json, '$.retry_lease.stage') END,
                    CASE WHEN json_valid(u.analysis_context_json) THEN json_extract(u.analysis_context_json, '$.retry_lease.claim_token') END
             FROM probe_job_units u
             JOIN probe_jobs j ON j.id = u.job_id
             WHERE u.job_id = ?1 AND u.file_id = ?2
               AND u.stage = 'fingerprint'
               AND u.status IN ('queued', 'running')
               AND j.status IN ('queued', 'running')",
            params![job_id, ledger_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((current_plan, ctx_key, stage_str, claim_token)) = unit_row else {
        return Ok(Some(PlanSyncOutcome::OwnershipLost));
    };
    if current_plan.as_deref() != Some(expected_plan_json) {
        return Ok(Some(PlanSyncOutcome::Stale));
    }
    let live_lease = match (ctx_key, stage_str, claim_token) {
        (Some(context_key), Some(stage_str), Some(claim_token)) => ProbeStage::from_str(&stage_str)
            .map(|stage| UnitRetryLease {
                context_key,
                stage,
                claim_token,
            }),
        _ => None,
    };
    if live_lease.as_ref() != expected_lease {
        return Ok(Some(PlanSyncOutcome::Stale));
    }
    let live_duration = conn
        .get_media_info_cache_version(ledger_id)?
        .filter(|m| m.source_version == source_version)
        .and_then(|m| m.format_duration_ms)
        .filter(|&d| d > 0);
    Ok((live_duration != expected_metadata_duration_ms).then_some(PlanSyncOutcome::Stale))
}

#[allow(clippy::too_many_arguments)]
fn sync_leased_retry_target(
    tx: &rusqlite::Connection,
    job_id: &str,
    ledger_id: &str,
    lease: &UnitRetryLease,
    expected_target: Option<&ProbeRetryTarget>,
    next_target: Option<&ProbeRetryTarget>,
    terminal_reason: Option<&str>,
    now_ms: i64,
) -> Result<bool, StoreError> {
    let stage_row: Option<(
        String,
        Option<String>,
        Option<String>,
        bool,
        Option<String>,
    )> = tx
        .query_row(
            "SELECT status, active_job_id, dispatch_claim_token, retry_fingerprint, retry_target_json
             FROM probe_stage_state
             WHERE file_id = ?1 AND context_key = ?2 AND stage = ?3",
            params![ledger_id, lease.context_key, lease.stage.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? != 0, r.get(4)?)),
        )
        .optional()?;
    match stage_row {
        Some((status, active_job, token, retry_fp, raw_target))
            if status == "failed"
                && active_job.is_none()
                && token.as_deref() == Some(lease.claim_token.as_str()) =>
        {
            let parsed = parse_retry_target(raw_target.clone(), 4).map_err(StoreError::from)?;
            if parsed.as_ref() != expected_target {
                return Ok(false);
            }
            let (Some(raw_orig), Some(_)) = (raw_target.as_deref(), expected_target) else {
                return Ok(true);
            };
            let updated = if let Some(next) = next_target {
                let next_json = serde_json::to_string(next)?;
                tx.execute(
                    "UPDATE probe_stage_state
                     SET retry_target_json = ?5
                     WHERE file_id = ?1 AND context_key = ?2 AND stage = ?3
                       AND status = 'failed' AND active_job_id IS NULL
                       AND dispatch_claim_token = ?4
                       AND retry_target_json = ?6",
                    params![
                        ledger_id,
                        lease.context_key,
                        lease.stage.as_str(),
                        lease.claim_token,
                        next_json,
                        raw_orig,
                    ],
                )?
            } else if let Some(reason) = terminal_reason {
                tx.execute(
                    "UPDATE probe_stage_state
                     SET status = 'failed', failure_count = 5,
                         next_retry_at_ms = NULL, active_job_id = NULL,
                         dispatched_until_ms = NULL, dispatch_claim_token = NULL,
                         retry_target_json = NULL, error_kind = 'window_outside_duration',
                         error = ?5, updated_at_ms = ?6
                     WHERE file_id = ?1 AND context_key = ?2 AND stage = ?3
                       AND status = 'failed' AND active_job_id IS NULL
                       AND dispatch_claim_token = ?4
                       AND retry_fingerprint = ?7
                       AND retry_target_json = ?8",
                    params![
                        ledger_id,
                        lease.context_key,
                        lease.stage.as_str(),
                        lease.claim_token,
                        reason,
                        now_ms,
                        retry_fp,
                        raw_orig,
                    ],
                )?
            } else {
                1
            };
            Ok(updated == 1)
        }
        Some((_, active_job, _, _, _)) if active_job.as_deref() == Some(job_id) => Ok(true),
        _ => Ok(expected_target.is_none()),
    }
}
