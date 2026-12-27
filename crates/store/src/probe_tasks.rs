pub(crate) mod counters;
#[path = "probe_tasks/diagnostics_batch.rs"]
mod diagnostics_batch;
#[path = "probe_tasks/fingerprint_control.rs"]
mod fingerprint_control;
mod handoff;
mod marker_targets;
mod optional;
#[path = "probe_tasks/queue_control.rs"]
mod queue_control;
mod retirement;

pub(crate) use counters::reconcile_counts_in_transaction;
pub use diagnostics_batch::{
    BatchMarkerDiagnostics, DIAGNOSTICS_BATCH_CHUNK, MarkerDiagnosticTarget,
};
pub(crate) use fingerprint_control::{
    FINGERPRINT_HANDOFF_CANCEL_PREFIX, cancel_stage_state_for_unit,
    finalize_cancelled_metadata_handoff_in_tx, record_scan_metadata_ack,
};
pub use fingerprint_control::{
    FingerprintCancelScope, FingerprintCancelSummary, FingerprintQueueCounts,
};
pub(crate) use marker_targets::{retire_marker_targets_for_file, retire_marker_targets_for_media};
pub use queue_control::{ProbeCancelSummary, ProbeLibraryQueueSummary, ProbeQueueSummary};
pub(crate) use retirement::{ProbeFileChange, retire_stale_probe_units};

use rusqlite::{OptionalExtension, params};

use super::{Store, StoreError};

#[derive(Clone, Debug)]
pub struct ProbeJob {
    pub id: String,
    pub kind: String,
    pub media_id: String,
    pub season: Option<u32>,
    pub status: String,
    pub total: usize,
    pub completed: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub partial: usize,
    pub error: Option<String>,
    pub created_at_ms: i64,
    pub started_at_ms: Option<i64>,
    pub finished_at_ms: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct ProbeJobUnit {
    pub job_id: String,
    pub ledger_id: String,
    pub kind: String,
    pub force_fingerprint: bool,
    pub reuse_fingerprint_cache: bool,
    pub overwrite_markers: bool,
    pub status: String,
    pub error: Option<String>,
    pub sampling_plan_json: Option<String>,
    pub detection_outcome_json: Option<String>,
    pub reuse_media_info_cache: bool,
    /// Bounded dispatch window this unit belongs to; persisted, never guessed.
    pub stage: super::ProbeDispatchStage,
}

pub struct ProbeJobUnitSpec<'a> {
    pub ledger_id: &'a str,
    pub kind: &'a str,
    pub force_fingerprint: bool,
    pub reuse_fingerprint_cache: bool,
    pub overwrite_markers: bool,
    pub reuse_media_info_cache: bool,
}

impl ProbeJobUnit {
    pub fn is_explicit_marker_detection(&self) -> bool {
        self.force_fingerprint && self.overwrite_markers
    }

    pub fn has_cancelled_fingerprint_handoff(&self) -> bool {
        self.stage == super::ProbeDispatchStage::Metadata
            && self
                .error
                .as_deref()
                .is_some_and(|e| e.starts_with(FINGERPRINT_HANDOFF_CANCEL_PREFIX))
    }

    /// Whether this durable unit can still satisfy an explicit marker detection request
    /// (i.e. it is active, targets explicit marker detection, and has not already had its
    /// post-metadata fingerprint handoff cancelled).
    pub fn can_satisfy_explicit_marker_request(&self) -> bool {
        self.is_explicit_marker_detection()
            && matches!(self.status.as_str(), "queued" | "running")
            && !self.has_cancelled_fingerprint_handoff()
    }
}

impl ProbeJobUnitSpec<'_> {
    pub fn is_explicit_marker_detection(&self) -> bool {
        self.force_fingerprint && self.overwrite_markers
    }
}

impl ProbeJob {
    pub fn is_active(&self) -> bool {
        self.status == "queued" || self.status == "running"
    }

    pub fn elapsed_ms(&self, now_ms: i64) -> u64 {
        let end = self.finished_at_ms.unwrap_or(now_ms);
        let start = self.started_at_ms.unwrap_or(self.created_at_ms);
        end.saturating_sub(start).max(0) as u64
    }
}

impl Store {
    pub fn pin_probe_job_sampling_plan(&self, job_id: &str, plan: &str) -> Result<(), StoreError> {
        let _: serde_json::Value = serde_json::from_str(plan)?;
        self.with_library_write(|db| {
            db.library.execute(
                "UPDATE probe_job_units SET sampling_plan_json=?2
                WHERE job_id=?1 AND sampling_plan_json IS NULL AND status IN ('queued','running')",
                rusqlite::params![job_id, plan],
            )?;
            Ok(())
        })
    }
    pub fn probe_jobs_for_file_since(
        &self,
        file: &str,
        since_ms: i64,
        after: Option<(i64, String)>,
        limit: usize,
    ) -> Result<Vec<ProbeJob>, StoreError> {
        self.with_library_read(|db| {
            let (time, id) = after.unwrap_or((since_ms, String::new()));
            let mut statement = db.library.prepare(
                "SELECT j.id FROM probe_job_units u JOIN probe_jobs j ON j.id=u.job_id
                WHERE u.file_id=?1 AND j.created_at_ms>=?2 AND (j.created_at_ms,j.id)>(?3,?4)
                ORDER BY j.created_at_ms,j.id LIMIT ?5",
            )?;
            let ids = statement
                .query_map(
                    rusqlite::params![file, since_ms, time, id, limit.min(16) as i64],
                    |row| row.get::<_, String>(0),
                )?
                .collect::<Result<Vec<_>, _>>()?;
            ids.iter()
                .map(|id| {
                    db.get_probe_job(id)?
                        .ok_or_else(|| StoreError::Missing("probe job disappeared".into()))
                })
                .collect()
        })
    }
    /// Reserve episode marker jobs, then publish their pure in-memory dispatch
    /// hints after commit but before the metadata handoff can take this writer.
    /// The publisher must not do I/O or re-enter Store.
    pub fn reserve_episode_marker_batch<T, E>(
        &self,
        map_store_error: impl FnOnce(StoreError) -> E,
        reserve: impl FnOnce(&crate::LibraryConnection<'_>) -> Result<T, E>,
        publish_dispatch_hints: impl FnOnce(&T),
    ) -> Result<T, E> {
        self.with_writer(crate::Db::Library, |conn| {
            let tx = crate::write_tx(conn)?;
            let result = reserve(&self.library_connection(&tx));
            if let Ok(ref committed) = result {
                tx.commit()?;
                publish_dispatch_hints(committed);
            }
            Ok(result)
        })
        .map_err(map_store_error)?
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
        self.with_library_write(|db| {
            db.create_probe_job(id, kind, media_id, season, scope_key, units)
        })
    }
    /// Requeue interrupted units and reconcile counters without loading work.
    ///
    /// Startup must not materialize every pending unit: the bounded dispatch
    /// windows decide what runs next, and the SQL here only repairs durable
    /// status/counters for active jobs.
    pub fn reset_running_probe_units(&self) -> Result<(), StoreError> {
        self.with_library_write(|db| db.reset_running_probe_units())
    }

    /// Active jobs of one kind with their units. Marker refreshes are rare
    /// enough to inspect whole; this is not used for ordinary backlog jobs.
    pub fn active_probe_jobs_by_kind(
        &self,
        kind: &str,
    ) -> Result<Vec<(ProbeJob, Vec<ProbeJobUnit>)>, StoreError> {
        self.with_library_read(|db| db.active_probe_jobs_by_kind(kind))
    }

    /// Active non-marker jobs whose units are all terminal.
    pub fn active_completed_probe_jobs(&self, limit: usize) -> Result<Vec<ProbeJob>, StoreError> {
        self.with_library_read(|db| db.active_completed_probe_jobs(limit))
    }

    /// A bounded window of active unit references for removed-library repair.
    pub fn active_probe_unit_refs(
        &self,
        limit: usize,
    ) -> Result<Vec<(String, String)>, StoreError> {
        self.with_library_read(|db| db.active_probe_unit_refs(limit))
    }

    pub fn recover_probe_jobs(&self) -> Result<Vec<(ProbeJob, Vec<ProbeJobUnit>)>, StoreError> {
        self.with_library_write(|db| db.recover_probe_jobs())
    }

    pub fn probe_job_units(&self, job_id: &str) -> Result<Vec<ProbeJobUnit>, StoreError> {
        self.with_library_read(|db| db.probe_job_units(job_id))
    }

    /// Claim exactly the queued dispatch stage observed by this worker.
    /// Analysis ownership uses `claim_probe_analysis` and its claim token.
    pub fn start_probe_unit(
        &self,
        job_id: &str,
        ledger_id: &str,
        stage: crate::ProbeDispatchStage,
    ) -> Result<bool, StoreError> {
        self.with_library_write(|db| db.start_probe_unit(job_id, ledger_id, stage))
    }

    /// Requeue only the interrupted unit while its job is still active.
    pub fn retry_probe_unit(&self, job_id: &str, ledger_id: &str) -> Result<bool, StoreError> {
        self.with_library_write(|db| db.retry_probe_unit(job_id, ledger_id))
    }

    /// Complete metadata and persist its successor as one durable transition.
    pub fn complete_media_probe_and_enqueue_fingerprint(
        &self,
        job_id: &str,
        ledger_id: &str,
        fingerprint_job_id: &str,
    ) -> Result<bool, StoreError> {
        self.with_library_write(|db| {
            db.complete_media_probe_and_enqueue_fingerprint(job_id, ledger_id, fingerprint_job_id)
        })
    }

    pub fn put_probe_sampling_plan(
        &self,
        job_id: &str,
        ledger_id: &str,
        sampling_plan_json: &str,
    ) -> Result<bool, StoreError> {
        self.with_library_write(|db| {
            db.put_probe_sampling_plan(job_id, ledger_id, sampling_plan_json)
        })
    }

    pub fn put_probe_detection_outcome(
        &self,
        job_id: &str,
        ledger_id: &str,
        detection_outcome_json: &str,
    ) -> Result<bool, StoreError> {
        self.with_library_write(|db| {
            db.put_probe_detection_outcome(job_id, ledger_id, detection_outcome_json)
        })
    }

    pub fn finish_probe_unit(
        &self,
        job_id: &str,
        ledger_id: &str,
        succeeded: bool,
        error: Option<&str>,
    ) -> Result<(ProbeJob, bool, bool), StoreError> {
        self.with_library_write(|db| db.finish_probe_unit(job_id, ledger_id, succeeded, error))
    }

    pub fn cancel_probe_unit(
        &self,
        job_id: &str,
        ledger_id: &str,
        reason: &str,
    ) -> Result<(ProbeJob, bool, bool), StoreError> {
        self.with_library_write(|db| db.cancel_probe_unit(job_id, ledger_id, reason))
    }

    /// Cancel an atomic refresh, terminalizing pending units and releasing the scope together.
    pub fn cancel_probe_job(&self, job_id: &str, reason: &str) -> Result<(), StoreError> {
        self.with_library_write(|db| db.cancel_probe_job(job_id, reason))
    }

    pub fn finish_probe_unit_with_status(
        &self,
        job_id: &str,
        ledger_id: &str,
        status: &str,
        _error_kind: Option<&str>,
        error: Option<&str>,
    ) -> Result<(ProbeJob, bool, bool), StoreError> {
        self.with_library_write(|db| {
            db.finish_probe_unit_with_status(job_id, ledger_id, status, _error_kind, error)
        })
    }

    pub fn finish_probe_unit_with_status_and_vm_steps(
        &self,
        job_id: &str,
        ledger_id: &str,
        status: &str,
        error_kind: Option<&str>,
        error: Option<&str>,
    ) -> Result<(ProbeJob, bool, bool, i64), StoreError> {
        self.with_library_write(|db| {
            db.finish_probe_unit_with_status_and_vm_steps(
                job_id, ledger_id, status, error_kind, error,
            )
        })
    }

    pub fn reconcile_probe_job_counts(&self, job_id: &str) -> Result<ProbeJob, StoreError> {
        self.with_library_write(|db| db.reconcile_probe_job_counts(job_id))
    }

    /// Re-aggregate active `marker_refresh` jobs whose units all reached terminal states
    /// (e.g. silent `no_audio_track` jobs interrupted before terminalization).
    pub fn reconcile_terminal_marker_refresh_jobs(
        &self,
        limit: usize,
    ) -> Result<Vec<ProbeJob>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let ids = self.with_library_read(|db| db.terminal_marker_refresh_candidates(limit))?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.with_library_write(|db| {
            let tx = crate::write_tx(db.library)?;
            let now = now_ms();
            let mut finalized = Vec::new();
            for id in ids {
                let still_active: bool = tx.query_row(
                    "SELECT EXISTS(
                         SELECT 1 FROM probe_jobs
                         WHERE id = ?1 AND kind = 'marker_refresh'
                           AND status IN ('queued', 'running')
                     )",
                    [&id],
                    |r| r.get(0),
                )?;
                if !still_active {
                    continue;
                }
                counters::reconcile_counts_in_transaction(&tx, &id)?;
                if counters::aggregate_marker_refresh_terminal_in_tx(&tx, &id, now)?.is_some()
                    && let Some(job) = db.get_probe_job(&id)?
                {
                    finalized.push(job);
                }
            }
            tx.commit()?;
            Ok(finalized)
        })
    }

    pub fn finish_probe_job(
        &self,
        job_id: &str,
        succeeded: bool,
        error: Option<&str>,
    ) -> Result<(), StoreError> {
        self.with_library_write(|db| db.finish_probe_job(job_id, succeeded, error))
    }

    /// Terminalize a fully completed job when startup cannot read its refreshed state.
    /// The completion predicate prevents this recovery fallback from failing pending work.
    pub fn fail_completed_probe_job(&self, job_id: &str, error: &str) -> Result<bool, StoreError> {
        self.with_library_write(|db| db.fail_completed_probe_job(job_id, error))
    }

    pub fn get_probe_job(&self, id: &str) -> Result<Option<ProbeJob>, StoreError> {
        self.with_library_read(|db| db.get_probe_job(id))
    }

    pub fn latest_probe_job_for_scope(
        &self,
        scope_key: &str,
    ) -> Result<Option<ProbeJob>, StoreError> {
        self.with_library_read(|db| db.latest_probe_job_for_scope(scope_key))
    }

    pub fn latest_marker_refresh_for_season(
        &self,
        media_id: &str,
        season: u32,
    ) -> Result<Option<ProbeJob>, StoreError> {
        self.with_library_read(|db| db.latest_marker_refresh_for_season(media_id, season))
    }

    pub fn latest_marker_refresh_for_library_season(
        &self,
        library_id: domain::LibraryId,
        media_id: &str,
        season: u32,
    ) -> Result<Option<ProbeJob>, StoreError> {
        self.with_library_read(|db| {
            db.latest_marker_refresh_for_library_season(library_id, media_id, season)
        })
    }

    pub fn active_probe_job_for_scope(
        &self,
        scope_key: &str,
    ) -> Result<Option<ProbeJob>, StoreError> {
        self.with_library_read(|db| db.active_probe_job_for_scope(scope_key))
    }

    pub fn is_probe_queued(&self, ledger_id: &str) -> Result<bool, StoreError> {
        self.with_library_read(|db| db.is_probe_queued(ledger_id))
    }

    /// File ids that currently have a queued or running probe unit.
    ///
    /// One round-trip for the detail / files pages: callers must run this on a
    /// reader (or inside `store_read`), never by taking the writer lock per file.
    pub fn probe_queued_among(
        &self,
        file_ids: &[domain::LedgerId],
    ) -> Result<std::collections::HashSet<domain::LedgerId>, StoreError> {
        self.with_library_read(|db| db.probe_queued_among(file_ids))
    }

    /// Whether this exact unit still belongs to an active job.
    pub fn is_probe_unit_active(&self, job_id: &str, ledger_id: &str) -> Result<bool, StoreError> {
        self.with_library_read(|db| db.is_probe_unit_active(job_id, ledger_id))
    }

    /// 这个台账行是否**曾经**被排入 probe（不区分当前状态）。
    ///
    /// `is_probe_queued` 只反映"此刻是否仍在队列里"，探测 worker 可能在调用方
    /// 观察之前就把它跑完；需要断言"扫描确实登记了探测"时用这个，避免把调度
    /// 时序当成业务结果。
    pub fn probe_unit_recorded_for_ledger(&self, ledger_id: &str) -> Result<bool, StoreError> {
        self.with_library_read(|db| db.probe_unit_recorded_for_ledger(ledger_id))
    }

    /// Job of the most recent probe unit for this file, in any state.
    pub fn latest_probe_job_for_ledger(
        &self,
        ledger_id: &str,
    ) -> Result<Option<String>, StoreError> {
        self.with_library_read(|db| db.latest_probe_job_for_ledger(ledger_id))
    }

    pub fn active_probe_unit_for_ledger(
        &self,
        ledger_id: &str,
    ) -> Result<Option<ProbeJobUnit>, StoreError> {
        self.with_library_read(|db| db.active_probe_unit_for_ledger(ledger_id))
    }
}

fn map_probe_job(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProbeJob> {
    Ok(ProbeJob {
        id: row.get(0)?,
        kind: row.get(1)?,
        media_id: row.get(2)?,
        season: row.get::<_, Option<i64>>(3)?.map(|v| v as u32),
        status: row.get(4)?,
        total: row.get::<_, i64>(5)? as usize,
        completed: row.get::<_, i64>(6)? as usize,
        succeeded: row.get::<_, i64>(7)? as usize,
        failed: row.get::<_, i64>(8)? as usize,
        partial: row.get::<_, i64>(9)? as usize,
        error: row.get(10)?,
        created_at_ms: row.get(11)?,
        started_at_ms: row.get(12)?,
        finished_at_ms: row.get(13)?,
    })
}

fn is_constraint(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(code, _)
            if code.code == rusqlite::ErrorCode::ConstraintViolation
    )
}

/// Terminal status a probe job takes once every remaining unit is terminal.
///
/// `None` means the job must stay active. Every kind terminalizes as soon as
/// its last unit finishes, except `marker_refresh`, which only becomes
/// `succeeded` together with its marker results inside
/// `complete_marker_refresh` — unless a unit already failed.
///
/// Both the normal unit-completion path and ledger-retirement resync share this
/// decision so the two cannot disagree about when a job is done.
pub(crate) fn probe_job_terminal_status(
    kind: &str,
    total: usize,
    completed: usize,
    failed: usize,
    partial: usize,
    cancelled: usize,
) -> Option<&'static str> {
    if completed < total {
        return None;
    }
    if failed > 0 {
        return Some("failed");
    }
    match kind {
        "marker_refresh" if partial > 0 => Some("failed"),
        "marker_refresh" if cancelled < total => None,
        _ if cancelled > 0 => Some("cancelled"),
        _ if partial > 0 => Some("partial"),
        _ => Some("succeeded"),
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

#[path = "probe_tasks/connection.rs"]
mod connection;
