//! SQL on one explicitly borrowed database connection.
use super::*;

impl crate::LibraryConnection<'_> {
    /// A skipped explicit request has no dispatch units. Its terminal receipt
    /// preserves the admission decision without replacing a file's latest work.
    pub fn record_media_info_refresh_skip(
        &self,
        id: &str,
        media_id: &str,
        scope_key: &str,
    ) -> Result<(), StoreError> {
        self.library.execute(
            "INSERT INTO probe_jobs (
                 id, kind, media_id, scope_key, status, total, error,
                 created_at_ms, finished_at_ms
             ) VALUES (?1, 'media_probe', ?2, ?3, 'cancelled', 0,
                 'media_info_already_running', ?4, ?4)
             ON CONFLICT(id) DO NOTHING",
            params![id, media_id, scope_key, now_ms()],
        )?;
        Ok(())
    }

    pub fn create_probe_job(
        &self,
        id: &str,
        kind: &str,
        media_id: &str,
        season: Option<u32>,
        scope_key: &str,
        units: &[ProbeJobUnitSpec<'_>],
    ) -> Result<bool, StoreError> {
        self.create_probe_job_at_stage(
            id,
            kind,
            media_id,
            season,
            scope_key,
            units,
            super::super::ProbeDispatchStage::for_job_kind(kind),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_probe_job_at_stage(
        &self,
        id: &str,
        kind: &str,
        media_id: &str,
        season: Option<u32>,
        scope_key: &str,
        units: &[ProbeJobUnitSpec<'_>],
        initial_stage: super::super::ProbeDispatchStage,
    ) -> Result<bool, StoreError> {
        if units.is_empty() {
            return Ok(false);
        }
        let tx = crate::write_tx(self.library)?;
        // The caller may already own the outer transaction. A rejected unit
        // must undo this reservation without discarding unrelated outer writes.
        tx.execute_batch("SAVEPOINT probe_job_reservation")?;
        let created = (|| -> Result<bool, StoreError> {
            if matches!(kind, "fingerprint_probe" | "marker_refresh") {
                for unit in units {
                    let automatic =
                        kind == "fingerprint_probe" && !unit.is_explicit_marker_detection();
                    if !optional::file_accepts_optional_work(&tx, unit.ledger_id, automatic)? {
                        return Ok(false);
                    }
                }
            }
            let inserted = tx.execute(
                "INSERT INTO probe_jobs (
                     id, kind, media_id, season, scope_key, status, total, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 'queued', ?6, ?7)",
                params![
                    id,
                    kind,
                    media_id,
                    season.map(i64::from),
                    scope_key,
                    units.len(),
                    now_ms()
                ],
            );
            if let Err(error) = inserted {
                if is_constraint(&error) {
                    return Ok(false);
                }
                return Err(error.into());
            }
            for unit in units {
                let file_version: Option<(i64, String)> = tx
                    .query_row(
                        "SELECT file_revision, source_version FROM library_files
                         WHERE file_id = ?1 AND (?2 <> 'marker_refresh' OR media_id = ?3)",
                        params![unit.ledger_id, kind, media_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                let (file_revision, source_version) = match file_version {
                    Some((rev, sv)) => (Some(rev), Some(sv)),
                    None if kind == "marker_refresh" => return Ok(false),
                    None => (None, None),
                };
                if let Err(error) = tx.execute(
                    "INSERT INTO probe_job_units (
                         job_id, file_id, kind, force_fingerprint,
                         reuse_fingerprint_cache, overwrite_markers, status,
                         reuse_media_info_cache, stage, file_revision, source_version
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'queued', ?7, ?8, ?9, ?10)",
                    params![
                        id,
                        unit.ledger_id,
                        unit.kind,
                        unit.force_fingerprint,
                        unit.reuse_fingerprint_cache,
                        unit.overwrite_markers,
                        unit.reuse_media_info_cache,
                        initial_stage.as_str(),
                        file_revision,
                        source_version,
                    ],
                ) {
                    if is_constraint(&error) {
                        return Ok(false);
                    }
                    return Err(error.into());
                }
                crate::probe_analysis::deferred::forget(&tx, unit.ledger_id)?;
            }
            Ok(true)
        })();
        if !matches!(created, Ok(true)) {
            tx.execute_batch("ROLLBACK TO probe_job_reservation; RELEASE probe_job_reservation")?;
            return created;
        }
        tx.execute_batch("RELEASE probe_job_reservation")?;
        tx.commit()?;
        Ok(true)
    }

    pub fn reset_running_probe_units(&self) -> Result<(), StoreError> {
        let tx = crate::write_tx(self.library)?;
        tx.execute(
            "UPDATE probe_job_units SET status = 'queued', analysis_claim_token = NULL
             WHERE status = 'running' AND job_id IN (
                 SELECT id FROM probe_jobs WHERE status IN ('queued', 'running')
             )",
            [],
        )?;
        tx.execute(
            "UPDATE probe_jobs SET status = 'queued'
             WHERE status = 'running' AND EXISTS (
                 SELECT 1 FROM probe_job_units
                 WHERE job_id = probe_jobs.id AND status = 'queued'
             )",
            [],
        )?;
        tx.execute(
            "UPDATE probe_jobs SET
                 completed=(SELECT COUNT(*) FROM probe_job_units WHERE job_id=probe_jobs.id
                     AND status IN ('succeeded','failed','cancelled','partial')),
                 succeeded=(SELECT COUNT(*) FROM probe_job_units WHERE job_id=probe_jobs.id
                     AND status='succeeded'),
                 failed=(SELECT COUNT(*) FROM probe_job_units WHERE job_id=probe_jobs.id
                     AND status='failed'),
                 partial=(SELECT COUNT(*) FROM probe_job_units WHERE job_id=probe_jobs.id
                     AND status='partial')
             WHERE status IN ('queued','running')",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn active_probe_jobs_by_kind(
        &self,
        kind: &str,
    ) -> Result<Vec<(ProbeJob, Vec<ProbeJobUnit>)>, StoreError> {
        let mut statement = self.library.prepare(
            "SELECT id, kind, media_id, season, status, total, completed, succeeded,
                    failed, partial, error, created_at_ms, started_at_ms, finished_at_ms
             FROM probe_jobs WHERE status IN ('queued', 'running') AND kind = ?1
             ORDER BY created_at_ms, id",
        )?;
        let jobs = statement
            .query_map([kind], map_probe_job)?
            .collect::<Result<Vec<_>, _>>()?;
        jobs.into_iter()
            .map(|job| {
                let units = self.probe_job_units(&job.id)?;
                Ok((job, units))
            })
            .collect()
    }

    pub fn active_completed_probe_jobs(&self, limit: usize) -> Result<Vec<ProbeJob>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut statement = self.library.prepare(
            "SELECT id, kind, media_id, season, status, total, completed, succeeded,
                    failed, partial, error, created_at_ms, started_at_ms, finished_at_ms
             FROM probe_jobs
             WHERE status IN ('queued', 'running') AND completed >= total
               AND kind != 'marker_refresh'
             ORDER BY created_at_ms, id LIMIT ?1",
        )?;
        let jobs = statement
            .query_map([limit as i64], map_probe_job)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(jobs)
    }

    pub fn active_probe_unit_refs(
        &self,
        limit: usize,
    ) -> Result<Vec<(String, String)>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        // `job_id` order is the order the queued-unit index already has, and — unlike
        // `rowid` — it survives the table becoming `WITHOUT ROWID`. Recovery takes the first
        // page of whichever queued units come back; it is a repair sweep, not a FIFO queue.
        let mut statement = self.library.prepare(
            "SELECT u.job_id, u.file_id
             FROM probe_job_units u
             JOIN probe_jobs j ON j.id = u.job_id
             WHERE u.status = 'queued' AND j.status IN ('queued', 'running')
             ORDER BY u.job_id LIMIT ?1",
        )?;
        let rows = statement.query_map([limit as i64], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn recover_probe_jobs(&self) -> Result<Vec<(ProbeJob, Vec<ProbeJobUnit>)>, StoreError> {
        // Reconcile the counters of every active job once (D2 contract), but
        // never requeue a running unit: drain and retry assessment must observe
        // the job the live worker is finishing, not reset it back to queued.
        {
            let tx = crate::write_tx(self.library)?;
            let ids: Vec<String> = {
                let mut statement = tx.prepare(
                    "SELECT id FROM probe_jobs WHERE status IN ('queued', 'running')
                     ORDER BY created_at_ms, id",
                )?;
                statement
                    .query_map([], |row| row.get(0))?
                    .collect::<Result<Vec<_>, _>>()?
            };
            for id in &ids {
                counters::reconcile_counts_in_transaction(&tx, id)?;
            }
            tx.commit()?;
        }
        let mut statement = self.library.prepare(
            "SELECT id, kind, media_id, season, status, total, completed, succeeded,
                    failed, partial, error, created_at_ms, started_at_ms, finished_at_ms
             FROM probe_jobs WHERE status IN ('queued', 'running')
             ORDER BY created_at_ms, id",
        )?;
        let jobs = statement
            .query_map([], map_probe_job)?
            .collect::<Result<Vec<_>, _>>()?;
        jobs.into_iter()
            .map(|job| {
                let units = self.probe_job_units(&job.id)?;
                Ok((job, units))
            })
            .collect()
    }

    pub fn probe_job_units(&self, job_id: &str) -> Result<Vec<ProbeJobUnit>, StoreError> {
        let mut statement = self.library.prepare(
            // `file_id` is the second key column, so this order comes straight from the
            // primary-key index; `rowid` would sort the job's units instead.
            "SELECT job_id, file_id, kind, force_fingerprint,
                    reuse_fingerprint_cache, overwrite_markers, status, error,
                    sampling_plan_json, detection_outcome_json, reuse_media_info_cache, stage
             FROM probe_job_units WHERE job_id = ?1 ORDER BY file_id",
        )?;
        let rows = statement.query_map([job_id], |row| {
            Ok(ProbeJobUnit {
                job_id: row.get(0)?,
                ledger_id: row.get(1)?,
                kind: row.get(2)?,
                force_fingerprint: row.get(3)?,
                reuse_fingerprint_cache: row.get(4)?,
                overwrite_markers: row.get(5)?,
                status: row.get(6)?,
                error: row.get(7)?,
                sampling_plan_json: row.get(8)?,
                detection_outcome_json: row.get(9)?,
                reuse_media_info_cache: row.get::<_, i64>(10).unwrap_or(0) != 0,
                stage: row
                    .get::<_, String>(11)
                    .ok()
                    .and_then(|value| super::super::ProbeDispatchStage::from_str(&value))
                    .unwrap_or(super::super::ProbeDispatchStage::Metadata),
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn start_probe_unit(
        &self,
        job_id: &str,
        ledger_id: &str,
        stage: crate::ProbeDispatchStage,
    ) -> Result<bool, StoreError> {
        if stage == crate::ProbeDispatchStage::Analysis {
            return Ok(false);
        }
        let tx = crate::write_tx(self.library)?;
        let changed = tx.execute(
            "UPDATE probe_job_units SET status = 'running'
             WHERE job_id = ?1 AND file_id = ?2 AND stage = ?3 AND status = 'queued'
             AND EXISTS (SELECT 1 FROM probe_jobs WHERE id = ?1 AND status IN ('queued', 'running'))",
            params![job_id, ledger_id, stage.as_str()],
        )?;
        if changed > 0 {
            tx.execute(
                "UPDATE probe_jobs SET status = 'running',
                     started_at_ms = COALESCE(started_at_ms, ?2)
                 WHERE id = ?1 AND status IN ('queued', 'running')",
                params![job_id, now_ms()],
            )?;
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn retry_probe_unit(&self, job_id: &str, ledger_id: &str) -> Result<bool, StoreError> {
        let changed = self.library.execute(
            "UPDATE probe_job_units SET status = 'queued'
             WHERE job_id = ?1 AND file_id = ?2 AND status = 'running'
             AND EXISTS (SELECT 1 FROM probe_jobs WHERE id = ?1 AND status IN ('queued', 'running'))",
            params![job_id, ledger_id],
        )?;
        Ok(changed > 0)
    }

    pub fn complete_media_probe_and_enqueue_fingerprint(
        &self,
        job_id: &str,
        ledger_id: &str,
        fingerprint_job_id: &str,
    ) -> Result<bool, StoreError> {
        let tx = crate::write_tx(self.library)?;
        let unit_row: Option<(bool, bool, Option<String>)> = tx
            .query_row(
                "SELECT u.force_fingerprint, u.overwrite_markers, u.error
                 FROM probe_job_units u
                 JOIN probe_jobs j ON j.id = u.job_id
                 WHERE u.job_id = ?1 AND u.file_id = ?2
                   AND u.status = 'running' AND u.stage = 'metadata'
                   AND j.kind = 'media_probe' AND j.total = 1
                   AND j.status IN ('queued', 'running')
                   AND EXISTS (SELECT 1 FROM library_files WHERE file_id = ?2 AND missing_at IS NULL)",
                params![job_id, ledger_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((force_fp, overwrite, unit_error)) = unit_row else {
            return Ok(false);
        };
        let now = now_ms();
        if let Some(reason) = unit_error
            .as_deref()
            .and_then(|err| err.strip_prefix(super::FINGERPRINT_HANDOFF_CANCEL_PREFIX))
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
        tx.execute(
            "INSERT INTO probe_jobs (id, kind, media_id, season, scope_key, status, total, created_at_ms)
             SELECT ?2, 'fingerprint_probe', media_id, season, scope_key, 'queued', 1, ?3
             FROM probe_jobs WHERE id = ?1",
            params![job_id, fingerprint_job_id, now],
        )?;
        tx.execute(
            "INSERT INTO probe_job_units (job_id, file_id, kind, force_fingerprint,
                 reuse_fingerprint_cache, overwrite_markers, status, reuse_media_info_cache, stage,
                 file_revision, source_version)
             SELECT ?3, file_id, kind, 1, reuse_fingerprint_cache, overwrite_markers,
                    'queued', reuse_media_info_cache, 'fingerprint',
                    file_revision, source_version
             FROM probe_job_units WHERE job_id = ?1 AND file_id = ?2",
            params![job_id, ledger_id, fingerprint_job_id],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn put_probe_sampling_plan(
        &self,
        job_id: &str,
        ledger_id: &str,
        sampling_plan_json: &str,
    ) -> Result<bool, StoreError> {
        let changed = self.library.execute(
            "UPDATE probe_job_units SET sampling_plan_json = ?3
             WHERE job_id = ?1 AND file_id = ?2 AND status IN ('queued','running')",
            params![job_id, ledger_id, sampling_plan_json],
        )?;
        Ok(changed > 0)
    }

    pub fn put_probe_detection_outcome(
        &self,
        job_id: &str,
        ledger_id: &str,
        detection_outcome_json: &str,
    ) -> Result<bool, StoreError> {
        let changed = self.library.execute(
            "UPDATE probe_job_units SET detection_outcome_json = ?3
             WHERE job_id = ?1 AND file_id = ?2 AND status IN ('queued','running')",
            params![job_id, ledger_id, detection_outcome_json],
        )?;
        Ok(changed > 0)
    }

    pub fn finish_probe_unit(
        &self,
        job_id: &str,
        ledger_id: &str,
        succeeded: bool,
        error: Option<&str>,
    ) -> Result<(ProbeJob, bool, bool), StoreError> {
        let status = if succeeded { "succeeded" } else { "failed" };
        self.finish_probe_unit_with_status(job_id, ledger_id, status, None, error)
    }

    pub fn cancel_probe_unit(
        &self,
        job_id: &str,
        ledger_id: &str,
        reason: &str,
    ) -> Result<(ProbeJob, bool, bool), StoreError> {
        self.finish_probe_unit_with_status(
            job_id,
            ledger_id,
            "cancelled",
            Some("cancelled"),
            Some(reason),
        )
    }

    pub fn cancel_probe_job(&self, job_id: &str, reason: &str) -> Result<(), StoreError> {
        let tx = crate::write_tx(self.library)?;
        let now = now_ms();
        let cancelled = tx
            .prepare(
                "UPDATE probe_job_units SET status='cancelled', error=?2, analysis_claim_token=NULL
                 WHERE job_id=?1 AND status IN ('queued','running')
                 AND EXISTS (SELECT 1 FROM probe_jobs WHERE id=?1 AND status IN ('queued','running'))
                 RETURNING file_id",
            )?
            .query_map(params![job_id, reason], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        for file in cancelled {
            fingerprint_control::cancel_stage_state_for_unit(&tx, &file, job_id, reason, now)?;
        }
        tx.execute(
            "UPDATE probe_jobs SET status = 'cancelled', error = ?2, finished_at_ms = ?3
             WHERE id = ?1 AND status IN ('queued', 'running')",
            params![job_id, reason, now],
        )?;
        counters::reconcile_counts_in_transaction(&tx, job_id)?;
        let files = tx
            .prepare("SELECT file_id FROM probe_job_units WHERE job_id=?1 AND stage='analysis'")?
            .query_map([job_id], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        for file in files {
            crate::probe_analysis::transfer_reconciliation(&tx, job_id, &file)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn finish_probe_unit_with_status(
        &self,
        job_id: &str,
        ledger_id: &str,
        status: &str,
        _error_kind: Option<&str>,
        error: Option<&str>,
    ) -> Result<(ProbeJob, bool, bool), StoreError> {
        let (job, changed, all_done, _) =
            self.finish_probe_transition(job_id, ledger_id, status, error)?;
        Ok((job, changed, all_done))
    }

    pub fn finish_probe_unit_with_status_and_vm_steps(
        &self,
        job_id: &str,
        ledger_id: &str,
        status: &str,
        error_kind: Option<&str>,
        error: Option<&str>,
    ) -> Result<(ProbeJob, bool, bool, i64), StoreError> {
        let _ = error_kind;
        self.finish_probe_transition(job_id, ledger_id, status, error)
    }

    pub fn reconcile_probe_job_counts(&self, job_id: &str) -> Result<ProbeJob, StoreError> {
        self.reconcile_job_counts(job_id)
    }

    pub fn finish_probe_job(
        &self,
        job_id: &str,
        succeeded: bool,
        error: Option<&str>,
    ) -> Result<(), StoreError> {
        self.library.execute(
            "UPDATE probe_jobs SET status = ?2, error = COALESCE(?3, error), finished_at_ms = ?4
             WHERE id = ?1 AND status IN ('queued', 'running')",
            params![
                job_id,
                if succeeded { "succeeded" } else { "failed" },
                error,
                now_ms()
            ],
        )?;
        Ok(())
    }

    pub fn fail_completed_probe_job(&self, job_id: &str, error: &str) -> Result<bool, StoreError> {
        let changed = self.library.execute(
            "UPDATE probe_jobs SET status = 'failed', error = COALESCE(error, ?2),
                    finished_at_ms = ?3
             WHERE id = ?1 AND status IN ('queued', 'running') AND completed = total",
            params![job_id, error, now_ms()],
        )?;
        Ok(changed > 0)
    }

    pub fn get_probe_job(&self, id: &str) -> Result<Option<ProbeJob>, StoreError> {
        self.library
            .query_row(
                "SELECT id, kind, media_id, season, status, total, completed, succeeded,
                        failed, partial, error, created_at_ms, started_at_ms, finished_at_ms
                 FROM probe_jobs WHERE id = ?1",
                [id],
                map_probe_job,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn latest_probe_job_for_scope(
        &self,
        scope_key: &str,
    ) -> Result<Option<ProbeJob>, StoreError> {
        self.library
            .query_row(
                "SELECT id, kind, media_id, season, status, total, completed, succeeded,
                        failed, partial, error, created_at_ms, started_at_ms, finished_at_ms
                 FROM probe_jobs WHERE scope_key = ?1 ORDER BY created_at_ms DESC, rowid DESC LIMIT 1",
                [scope_key],
                map_probe_job,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn latest_marker_refresh_for_season(
        &self,
        media_id: &str,
        season: u32,
    ) -> Result<Option<ProbeJob>, StoreError> {
        self.library
            .query_row(
                "SELECT id, kind, media_id, season, status, total, completed, succeeded,
                        failed, partial, error, created_at_ms, started_at_ms, finished_at_ms
                 FROM probe_jobs
                 WHERE kind = 'marker_refresh' AND media_id = ?1
                   AND (season = ?2 OR season IS NULL)
                 ORDER BY created_at_ms DESC, rowid DESC LIMIT 1",
                params![media_id, season],
                map_probe_job,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn latest_marker_refresh_for_library_season(
        &self,
        library_id: domain::LibraryId,
        media_id: &str,
        season: u32,
    ) -> Result<Option<ProbeJob>, StoreError> {
        self.library
            .query_row(
                "SELECT j.id, j.kind, j.media_id, j.season, j.status, j.total, j.completed,
                        j.succeeded, j.failed, j.partial, j.error, j.created_at_ms,
                        j.started_at_ms, j.finished_at_ms
                 FROM probe_jobs j
                 WHERE j.kind = 'marker_refresh'
                   AND j.media_id = ?1
                   AND EXISTS (SELECT 1 FROM probe_job_units u WHERE u.job_id = j.id)
                   AND NOT EXISTS (
                       SELECT 1 FROM probe_job_units u
                       LEFT JOIN library_files f ON f.file_id = u.file_id
                       WHERE u.job_id = j.id AND (f.library_id IS NULL OR f.library_id <> ?3)
                   )
                   AND (
                       j.season = ?2
                       OR (
                           j.season IS NULL
                           AND EXISTS (
                               SELECT 1 FROM probe_job_units u
                               JOIN library_file_units fu ON fu.file_id = u.file_id
                               WHERE u.job_id = j.id
                                 AND (fu.season = ?2 OR (fu.season = -1 AND ?2 = 1))
                           )
                       )
                   )
                 ORDER BY (j.status IN ('queued', 'running')) DESC,
                          j.created_at_ms DESC, j.rowid DESC
                 LIMIT 1",
                params![media_id, season, library_id.to_string()],
                map_probe_job,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn active_probe_job_for_scope(
        &self,
        scope_key: &str,
    ) -> Result<Option<ProbeJob>, StoreError> {
        let Some(job) = self.latest_probe_job_for_scope(scope_key)? else {
            return Ok(None);
        };
        Ok(job.is_active().then_some(job))
    }

    pub fn is_probe_queued(&self, ledger_id: &str) -> Result<bool, StoreError> {
        let active = self.library.query_row(
            "SELECT EXISTS(SELECT 1 FROM probe_job_units
             WHERE file_id = ?1 AND status IN ('queued', 'running'))",
            [ledger_id],
            |row| row.get(0),
        )?;
        Ok(active)
    }

    pub fn probe_queued_among(
        &self,
        file_ids: &[domain::LedgerId],
    ) -> Result<std::collections::HashSet<domain::LedgerId>, StoreError> {
        let mut queued = std::collections::HashSet::new();
        if file_ids.is_empty() {
            return Ok(queued);
        }
        const CHUNK: usize = 400;
        for chunk in file_ids.chunks(CHUNK) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT DISTINCT file_id FROM probe_job_units
                 WHERE status IN ('queued', 'running')
                   AND file_id IN ({placeholders})"
            );
            let mut stmt = self.library.prepare(&sql)?;
            let rows = stmt.query_map(
                rusqlite::params_from_iter(chunk.iter().map(domain::LedgerId::to_string)),
                |row| row.get::<_, String>(0),
            )?;
            for row in rows {
                let id = row?;
                if let Ok(ledger_id) = id.parse::<domain::LedgerId>() {
                    queued.insert(ledger_id);
                }
            }
        }
        Ok(queued)
    }

    pub fn is_probe_unit_active(&self, job_id: &str, ledger_id: &str) -> Result<bool, StoreError> {
        self.library
            .query_row(
                "SELECT EXISTS(
                SELECT 1 FROM probe_job_units u JOIN probe_jobs j ON j.id = u.job_id
                WHERE u.job_id = ?1 AND u.file_id = ?2
                  AND u.status IN ('queued', 'running')
                  AND j.status IN ('queued', 'running')
            )",
                params![job_id, ledger_id],
                |row| row.get(0),
            )
            .map_err(Into::into)
    }

    pub fn probe_unit_recorded_for_ledger(&self, ledger_id: &str) -> Result<bool, StoreError> {
        let recorded = self.library.query_row(
            "SELECT EXISTS(SELECT 1 FROM probe_job_units WHERE file_id = ?1)",
            [ledger_id],
            |row| row.get(0),
        )?;
        Ok(recorded)
    }

    pub fn latest_probe_job_for_ledger(
        &self,
        ledger_id: &str,
    ) -> Result<Option<String>, StoreError> {
        self.library
            .query_row(
                "SELECT job_id FROM probe_job_units WHERE file_id = ?1 ORDER BY rowid DESC LIMIT 1",
                [ledger_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn active_probe_unit_for_ledger(
        &self,
        ledger_id: &str,
    ) -> Result<Option<ProbeJobUnit>, StoreError> {
        self.library
            .query_row(
                "SELECT job_id, file_id, kind, force_fingerprint,
                        reuse_fingerprint_cache, overwrite_markers, status, error,
                        sampling_plan_json, detection_outcome_json, reuse_media_info_cache, stage
                 FROM probe_job_units WHERE file_id = ?1 AND status IN ('queued', 'running')
                 ORDER BY rowid DESC LIMIT 1",
                [ledger_id],
                |row| {
                    Ok(ProbeJobUnit {
                        job_id: row.get(0)?,
                        ledger_id: row.get(1)?,
                        kind: row.get(2)?,
                        force_fingerprint: row.get(3)?,
                        reuse_fingerprint_cache: row.get(4)?,
                        overwrite_markers: row.get(5)?,
                        status: row.get(6)?,
                        error: row.get(7)?,
                        sampling_plan_json: row.get(8)?,
                        detection_outcome_json: row.get(9)?,
                        reuse_media_info_cache: row.get::<_, i64>(10).unwrap_or(0) != 0,
                        stage: row
                            .get::<_, String>(11)
                            .ok()
                            .and_then(|value| super::super::ProbeDispatchStage::from_str(&value))
                            .unwrap_or(super::super::ProbeDispatchStage::Metadata),
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }
}
