//! Standalone fingerprint/analysis queue summary and targeted cancellation.
use std::collections::BTreeSet;

use rusqlite::{OptionalExtension, params};

use super::{ProbeJob, ProbeJobUnit, Store, StoreError, counters, map_probe_job, now_ms};

#[path = "fingerprint_control/metadata_handoff.rs"]
mod metadata_handoff;
pub(super) use metadata_handoff::preserve_cancelled_queued_metadata;
pub(crate) use metadata_handoff::record_scan_metadata_ack;

pub(crate) const FINGERPRINT_HANDOFF_CANCEL_PREFIX: &str = "fingerprint_handoff_cancelled:";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FingerprintCancelScope {
    pub library_id: Option<String>,
    pub media_id: Option<String>,
    pub season: Option<u32>,
    pub file_id: Option<String>,
    pub include_running: bool,
}

impl FingerprintCancelScope {
    pub fn is_global(&self) -> bool {
        self.library_id.is_none()
            && self.media_id.is_none()
            && self.season.is_none()
            && self.file_id.is_none()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FingerprintCancelSummary {
    pub cancelled_units: usize,
    pub cancelled_file_ids: Vec<String>,
    pub cancelled_job_ids: Vec<String>,
    /// Exact `(job_id, file_id)` pairs updated to `cancelled` in this transaction
    /// (including cascading `marker_refresh` units).
    pub cancelled_unit_keys: Vec<(String, String)>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FingerprintQueueCounts {
    pub queued_fingerprint: usize,
    pub running_fingerprint: usize,
    pub queued_analysis: usize,
    pub running_analysis: usize,
}

impl Store {
    pub fn queued_analysis_unit_count(&self) -> Result<usize, StoreError> {
        self.with_library_read(|db| db.queued_analysis_unit_count())
    }

    pub fn fingerprint_queue_counts(&self) -> Result<FingerprintQueueCounts, StoreError> {
        self.with_library_read(|db| db.fingerprint_queue_counts())
    }

    pub fn cancel_fingerprint_probe_work(
        &self,
        scope: &FingerprintCancelScope,
        reason: &str,
    ) -> Result<FingerprintCancelSummary, StoreError> {
        self.with_library_write(|db| db.cancel_fingerprint_probe_work(scope, reason))
    }

    pub fn active_or_latest_marker_job_for_season(
        &self,
        library_id: domain::LibraryId,
        media_id: &str,
        season: u32,
    ) -> Result<Option<ProbeJob>, StoreError> {
        self.with_library_read(|db| {
            db.active_or_latest_marker_job_for_season(library_id, media_id, season)
        })
    }

    pub fn marker_job_in_library(
        &self,
        job_id: &str,
        library_id: domain::LibraryId,
    ) -> Result<Option<ProbeJob>, StoreError> {
        self.with_library_read(|db| db.marker_job_in_library(job_id, library_id))
    }

    pub fn latest_probe_unit_for_ledger(
        &self,
        ledger_id: &str,
    ) -> Result<Option<ProbeJobUnit>, StoreError> {
        self.with_library_read(|db| db.latest_probe_unit_for_ledger(ledger_id))
    }

    pub fn latest_probe_unit_for_ledger_version(
        &self,
        ledger_id: &str,
        version: &domain::FileVersion,
    ) -> Result<Option<ProbeJobUnit>, StoreError> {
        self.with_library_read(|db| db.latest_probe_unit_for_ledger_version(ledger_id, version))
    }
}

pub(super) fn map_probe_unit_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProbeJobUnit> {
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
}

impl crate::LibraryConnection<'_> {
    pub fn queued_analysis_unit_count(&self) -> Result<usize, StoreError> {
        Ok(self.fingerprint_queue_counts()?.queued_analysis)
    }

    pub fn fingerprint_queue_counts(&self) -> Result<FingerprintQueueCounts, StoreError> {
        let mut stmt = self.library.prepare(
            "SELECT u.stage, u.status, COUNT(*)
             FROM probe_job_units u
             JOIN probe_jobs j ON j.id = u.job_id
             JOIN library_files f ON f.file_id = u.file_id
             JOIN libraries l ON l.library_id = f.library_id
             WHERE u.stage IN ('fingerprint', 'analysis')
               AND u.status IN ('queued', 'running')
               AND j.status IN ('queued', 'running')
               AND f.missing_at IS NULL
               AND l.lifecycle_state = 'ready'
               AND NOT EXISTS (SELECT 1 FROM library_removals r WHERE r.library_id = l.library_id)
             GROUP BY u.stage, u.status",
        )?;
        let mut counts = FingerprintQueueCounts::default();
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?.max(0) as usize,
            ))
        })?;
        for row in rows {
            match row? {
                (stage, status, n) if stage == "fingerprint" && status == "queued" => {
                    counts.queued_fingerprint = n;
                }
                (stage, status, n) if stage == "fingerprint" && status == "running" => {
                    counts.running_fingerprint = n;
                }
                (stage, status, n) if stage == "analysis" && status == "queued" => {
                    counts.queued_analysis = n;
                }
                (stage, status, n) if stage == "analysis" && status == "running" => {
                    counts.running_analysis = n;
                }
                _ => {}
            }
        }
        Ok(counts)
    }

    pub fn active_or_latest_marker_job_for_season(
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
                 WHERE j.media_id = ?1
                   AND (
                       j.season = ?2
                       OR (
                           j.season IS NULL
                           AND EXISTS (
                               SELECT 1 FROM probe_job_units u
                               JOIN library_files f ON f.file_id = u.file_id
                               JOIN library_file_units fu ON fu.file_id = u.file_id
                               WHERE u.job_id = j.id
                                 AND f.library_id = ?3
                                 AND f.media_id = ?1
                                 AND (fu.season = ?2 OR (fu.season = -1 AND ?2 = 1))
                           )
                       )
                   )
                   AND (
                       j.kind IN ('marker_refresh', 'fingerprint_probe')
                       OR (
                           j.kind = 'media_probe'
                           AND EXISTS (
                               SELECT 1 FROM probe_job_units u
                               WHERE u.job_id = j.id
                                 AND (
                                     (j.status IN ('queued', 'running') AND u.force_fingerprint != 0)
                                     OR (j.status IN ('succeeded', 'partial', 'cancelled', 'failed')
                                         AND u.force_fingerprint != 0
                                         AND u.overwrite_markers != 0)
                                 )
                           )
                       )
                   )
                   AND EXISTS (SELECT 1 FROM probe_job_units u WHERE u.job_id = j.id)
                   AND NOT EXISTS (
                       SELECT 1 FROM probe_job_units u
                       LEFT JOIN library_files f ON f.file_id = u.file_id
                       WHERE u.job_id = j.id AND (f.library_id IS NULL OR f.library_id <> ?3)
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

    pub fn marker_job_in_library(
        &self,
        job_id: &str,
        library_id: domain::LibraryId,
    ) -> Result<Option<ProbeJob>, StoreError> {
        self.library
            .query_row(
                "SELECT j.id, j.kind, j.media_id, j.season, j.status, j.total, j.completed,
                        j.succeeded, j.failed, j.partial, j.error, j.created_at_ms,
                        j.started_at_ms, j.finished_at_ms
                 FROM probe_jobs j
                 WHERE j.id = ?1
                   AND EXISTS (SELECT 1 FROM probe_job_units u WHERE u.job_id = j.id)
                   AND NOT EXISTS (
                       SELECT 1 FROM probe_job_units u
                       LEFT JOIN library_files f ON f.file_id = u.file_id
                       WHERE u.job_id = j.id AND (f.library_id IS NULL OR f.library_id <> ?2)
                   )
                 LIMIT 1",
                params![job_id, library_id.to_string()],
                map_probe_job,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn latest_probe_unit_for_ledger(
        &self,
        ledger_id: &str,
    ) -> Result<Option<ProbeJobUnit>, StoreError> {
        self.library
            .query_row(
                "SELECT job_id, file_id, kind, force_fingerprint,
                        reuse_fingerprint_cache, overwrite_markers, status, error,
                        sampling_plan_json, detection_outcome_json, reuse_media_info_cache, stage
                 FROM probe_job_units
                 WHERE file_id = ?1
                 ORDER BY (force_fingerprint != 0 OR detection_outcome_json IS NOT NULL) DESC,
                          rowid DESC
                 LIMIT 1",
                [ledger_id],
                map_probe_unit_row,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn latest_probe_unit_for_ledger_version(
        &self,
        ledger_id: &str,
        version: &domain::FileVersion,
    ) -> Result<Option<ProbeJobUnit>, StoreError> {
        self.library
            .query_row(
                "SELECT u.job_id, u.file_id, u.kind, u.force_fingerprint,
                        u.reuse_fingerprint_cache, u.overwrite_markers, u.status, u.error,
                        u.sampling_plan_json, u.detection_outcome_json, u.reuse_media_info_cache, u.stage
                 FROM probe_job_units u
                 JOIN probe_jobs j ON j.id = u.job_id
                 WHERE u.file_id = ?1
                   AND u.file_revision = ?2
                   AND u.source_version = ?3
                   AND (
                       u.detection_outcome_json IS NULL
                       OR NOT json_valid(u.detection_outcome_json)
                       OR (
                           (json_extract(u.detection_outcome_json, '$.source_revision') IS NULL
                            OR json_extract(u.detection_outcome_json, '$.source_revision') = ?2)
                           AND (json_extract(u.detection_outcome_json, '$.source_version') IS NULL
                                OR json_extract(u.detection_outcome_json, '$.source_version') = ?3)
                       )
                   )
                   AND (
                       j.kind IN ('marker_refresh', 'fingerprint_probe')
                       OR u.stage IN ('fingerprint', 'analysis')
                       OR (u.status IN ('queued', 'running') AND u.force_fingerprint != 0)
                       OR (u.force_fingerprint != 0 AND u.overwrite_markers != 0)
                       OR (
                           u.detection_outcome_json IS NOT NULL
                           AND json_valid(u.detection_outcome_json)
                           AND json_extract(u.detection_outcome_json, '$.source_revision') = ?2
                           AND json_extract(u.detection_outcome_json, '$.source_version') = ?3
                       )
                   )
                 ORDER BY (u.status IN ('queued', 'running')) DESC,
                          u.rowid DESC
                 LIMIT 1",
                params![ledger_id, version.revision, version.source_version],
                map_probe_unit_row,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn cancel_fingerprint_probe_work(
        &self,
        scope: &FingerprintCancelScope,
        reason: &str,
    ) -> Result<FingerprintCancelSummary, StoreError> {
        let tx = crate::write_tx(self.library)?;
        let now = now_ms();
        let targets = select_fingerprint_targets(&tx, scope)?;
        let mut cancelled_file_ids = Vec::with_capacity(targets.len());
        let mut cancelled_unit_keys = Vec::with_capacity(targets.len());
        let mut seen_files = BTreeSet::new();
        let mut seen_units = BTreeSet::new();
        let mut pending_handoff_files = BTreeSet::new();
        let mut affected_jobs = BTreeSet::new();
        let mut analysis_targets = Vec::new();

        for target in &targets {
            if target.stage == "metadata" && target.status == "running" {
                let changed = mark_metadata_fingerprint_handoff_cancelled(
                    &tx,
                    &target.job_id,
                    &target.file_id,
                    reason,
                )?;
                if changed > 0 {
                    pending_handoff_files.insert(target.file_id.clone());
                    if target.job_kind == "marker_refresh" {
                        affected_jobs.insert(target.job_id.clone());
                    }
                }
                continue;
            }
            let changed = cancel_unit_row(
                &tx,
                &target.job_id,
                &target.file_id,
                scope.include_running,
                reason,
            )?;
            if changed > 0 {
                cancel_stage_state_for_unit(&tx, &target.file_id, &target.job_id, reason, now)?;
                if target.stage == "analysis" {
                    analysis_targets.push((target.job_id.clone(), target.file_id.clone()));
                } else if target.stage == "metadata" {
                    preserve_cancelled_queued_metadata(
                        &tx,
                        &target.job_id,
                        &target.file_id,
                        reason,
                        now,
                    )?;
                }
                affected_jobs.insert(target.job_id.clone());
                if seen_files.insert(target.file_id.clone()) {
                    cancelled_file_ids.push(target.file_id.clone());
                }
                let unit_key = (target.job_id.clone(), target.file_id.clone());
                if seen_units.insert(unit_key.clone()) {
                    cancelled_unit_keys.push(unit_key);
                }
            }
        }

        for (job_id, file_id) in analysis_targets {
            crate::probe_analysis::transfer_reconciliation_for_cancel_scope(
                &tx,
                &job_id,
                &file_id,
                scope.library_id.as_deref(),
            )?;
        }

        let mut cancelled_job_ids = Vec::new();
        for job_id in affected_jobs {
            reconcile_fingerprint_cancelled_job(
                &tx,
                &job_id,
                Some(scope),
                reason,
                now,
                &mut seen_files,
                &mut cancelled_file_ids,
                &mut seen_units,
                &mut cancelled_unit_keys,
                &mut pending_handoff_files,
            )?;
            cancelled_job_ids.push(job_id);
        }
        tx.commit()?;
        let mut all_affected = seen_files;
        all_affected.extend(pending_handoff_files);
        Ok(FingerprintCancelSummary {
            cancelled_units: all_affected.len(),
            cancelled_file_ids,
            cancelled_job_ids,
            cancelled_unit_keys,
        })
    }
}

struct CancelTarget {
    job_id: String,
    file_id: String,
    stage: String,
    status: String,
    job_kind: String,
}

fn mark_metadata_fingerprint_handoff_cancelled(
    tx: &rusqlite::Connection,
    job_id: &str,
    file_id: &str,
    reason: &str,
) -> Result<usize, StoreError> {
    let marker = format!("{FINGERPRINT_HANDOFF_CANCEL_PREFIX}{reason}");
    tx.execute(
        "UPDATE probe_job_units
         SET error = ?3
         WHERE job_id = ?1 AND file_id = ?2
           AND stage = 'metadata' AND status = 'running'
           AND (error IS NULL OR error NOT LIKE 'fingerprint_handoff_cancelled:%')",
        params![job_id, file_id, marker],
    )
    .map_err(Into::into)
}

pub(crate) fn finalize_cancelled_metadata_handoff_in_tx(
    tx: &rusqlite::Connection,
    job_id: &str,
    file_id: &str,
    reason: &str,
    now: i64,
) -> Result<(), StoreError> {
    cancel_stage_state_for_unit(tx, file_id, job_id, reason, now)?;
    let mut seen_files = BTreeSet::new();
    let mut cancelled_file_ids = Vec::new();
    let mut seen_units = BTreeSet::new();
    let mut cancelled_unit_keys = Vec::new();
    let mut pending_handoff_files = BTreeSet::new();
    reconcile_fingerprint_cancelled_job(
        tx,
        job_id,
        None,
        reason,
        now,
        &mut seen_files,
        &mut cancelled_file_ids,
        &mut seen_units,
        &mut cancelled_unit_keys,
        &mut pending_handoff_files,
    )
}

fn cancel_unit_row(
    tx: &rusqlite::Connection,
    job_id: &str,
    file_id: &str,
    include_running: bool,
    reason: &str,
) -> Result<usize, StoreError> {
    if include_running {
        tx.execute(
            "UPDATE probe_job_units
             SET status = 'cancelled', error = ?3, analysis_claim_token = NULL
             WHERE job_id = ?1 AND file_id = ?2 AND status IN ('queued', 'running')",
            params![job_id, file_id, reason],
        )
        .map_err(Into::into)
    } else {
        tx.execute(
            "UPDATE probe_job_units
             SET status = 'cancelled', error = ?3
             WHERE job_id = ?1 AND file_id = ?2 AND status = 'queued'",
            params![job_id, file_id, reason],
        )
        .map_err(Into::into)
    }
}

pub(super) fn cancel_stage_state_for_unit(
    tx: &rusqlite::Connection,
    file_id: &str,
    job_id: &str,
    reason: &str,
    now_ms: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE probe_stage_state
         SET status = 'cancelled',
             active_job_id = NULL,
             dispatched_until_ms = NULL,
             next_retry_at_ms = NULL,
             error_kind = 'cancelled',
             error = ?3,
             updated_at_ms = ?4
         WHERE file_id = ?1 AND active_job_id = ?2",
        params![file_id, job_id, reason, now_ms],
    )?;
    Ok(())
}

fn select_fingerprint_targets(
    tx: &rusqlite::Connection,
    scope: &FingerprintCancelScope,
) -> Result<Vec<CancelTarget>, StoreError> {
    let mut stmt = tx.prepare(
        "SELECT u.job_id, u.file_id, u.stage, u.status, j.kind, f.library_id, f.media_id, j.season
         FROM probe_job_units u
         JOIN probe_jobs j ON j.id = u.job_id
         JOIN library_files f ON f.file_id = u.file_id
         WHERE j.status IN ('queued', 'running')
           AND (
               (u.stage IN ('fingerprint', 'analysis')
                   AND (u.status = 'queued' OR (?1 != 0 AND u.status = 'running')))
               OR (u.stage = 'metadata' AND u.status = 'queued'
                   AND (j.kind = 'marker_refresh'
                        OR (j.kind = 'media_probe'
                            AND u.force_fingerprint <> 0
                            AND u.overwrite_markers <> 0)))
               OR (u.stage = 'metadata' AND u.status = 'running'
                   AND (u.error IS NULL OR u.error NOT LIKE 'fingerprint_handoff_cancelled:%')
                   AND (j.kind = 'marker_refresh'
                        OR (j.kind = 'media_probe'
                            AND u.force_fingerprint <> 0
                            AND u.overwrite_markers <> 0)))
           )",
    )?;
    let rows = stmt.query_map([i64::from(scope.include_running)], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, Option<i64>>(7)?,
        ))
    })?;
    let mut matched = Vec::new();
    for row in rows {
        let (job_id, file_id, stage, status, job_kind, lib_id, media_id, job_season) = row?;
        if !scope_matches_unit(tx, scope, &file_id, &lib_id, &media_id, job_season)? {
            continue;
        }
        matched.push(CancelTarget {
            job_id,
            file_id,
            stage,
            status,
            job_kind,
        });
    }
    Ok(matched)
}

fn scope_matches_unit(
    tx: &rusqlite::Connection,
    scope: &FingerprintCancelScope,
    file_id: &str,
    lib_id: &str,
    media_id: &str,
    job_season: Option<i64>,
) -> Result<bool, StoreError> {
    if let Some(target_lib) = scope.library_id.as_deref()
        && lib_id != target_lib
    {
        return Ok(false);
    }
    if let Some(target_media) = scope.media_id.as_deref()
        && media_id != target_media
    {
        return Ok(false);
    }
    if let Some(target_file) = scope.file_id.as_deref()
        && file_id != target_file
    {
        return Ok(false);
    }
    if let Some(target_season) = scope.season {
        let matches_season = job_season == Some(i64::from(target_season))
            || file_covers_season(tx, file_id, target_season)?;
        if !matches_season {
            return Ok(false);
        }
    }
    Ok(true)
}

fn scope_covers_all_active_job_units(
    tx: &rusqlite::Connection,
    job_id: &str,
    scope: &FingerprintCancelScope,
) -> Result<bool, StoreError> {
    if scope.is_global() {
        return Ok(true);
    }
    let active_units: Vec<(String, String, String, Option<i64>)> = {
        let mut stmt = tx.prepare(
            "SELECT u.file_id, f.library_id, f.media_id, j.season
             FROM probe_job_units u
             JOIN probe_jobs j ON j.id = u.job_id
             JOIN library_files f ON f.file_id = u.file_id
             WHERE u.job_id = ?1 AND u.status IN ('queued', 'running')",
        )?;
        stmt.query_map([job_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<Result<Vec<_>, _>>()?
    };
    for (file_id, lib_id, media_id, job_season) in active_units {
        if !scope_matches_unit(tx, scope, &file_id, &lib_id, &media_id, job_season)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn file_covers_season(
    tx: &rusqlite::Connection,
    file_id: &str,
    season: u32,
) -> Result<bool, StoreError> {
    tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM library_file_units
             WHERE file_id = ?1 AND (season = ?2 OR (season = -1 AND ?2 = 1))
         )",
        params![file_id, i64::from(season)],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

#[allow(clippy::too_many_arguments)]
fn cancel_remaining_marker_refresh_units(
    tx: &rusqlite::Connection,
    job_id: &str,
    reason: &str,
    now: i64,
    seen_files: &mut BTreeSet<String>,
    cancelled_file_ids: &mut Vec<String>,
    seen_units: &mut BTreeSet<(String, String)>,
    cancelled_unit_keys: &mut Vec<(String, String)>,
    pending_handoff_files: &mut BTreeSet<String>,
) -> Result<(), StoreError> {
    let remaining: Vec<(String, String, String)> = {
        let mut stmt = tx.prepare(
            "SELECT file_id, stage, status
             FROM probe_job_units
             WHERE job_id = ?1
               AND (
                   (stage IN ('fingerprint', 'analysis') AND status IN ('queued', 'running'))
                   OR (stage = 'metadata' AND status = 'queued')
                   OR (stage = 'metadata' AND status = 'running'
                       AND (error IS NULL OR error NOT LIKE 'fingerprint_handoff_cancelled:%'))
               )",
        )?;
        stmt.query_map([job_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?
    };
    let mut analysis_files = Vec::new();
    for (file_id, stage, status) in remaining {
        if stage == "metadata" && status == "running" {
            if mark_metadata_fingerprint_handoff_cancelled(tx, job_id, &file_id, reason)? > 0 {
                pending_handoff_files.insert(file_id);
            }
            continue;
        }
        let changed = cancel_unit_row(tx, job_id, &file_id, true, reason)?;
        if changed > 0 {
            cancel_stage_state_for_unit(tx, &file_id, job_id, reason, now)?;
            if stage == "analysis" {
                analysis_files.push(file_id.clone());
            } else if stage == "metadata" {
                preserve_cancelled_queued_metadata(tx, job_id, &file_id, reason, now)?;
            }
            let unit_key = (job_id.to_string(), file_id.clone());
            if seen_units.insert(unit_key.clone()) {
                cancelled_unit_keys.push(unit_key);
            }
            if seen_files.insert(file_id.clone()) {
                cancelled_file_ids.push(file_id);
            }
        }
    }
    for file_id in analysis_files {
        crate::probe_analysis::transfer_reconciliation(tx, job_id, &file_id)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn reconcile_fingerprint_cancelled_job(
    tx: &rusqlite::Connection,
    job_id: &str,
    scope: Option<&FingerprintCancelScope>,
    reason: &str,
    now: i64,
    seen_files: &mut BTreeSet<String>,
    cancelled_file_ids: &mut Vec<String>,
    seen_units: &mut BTreeSet<(String, String)>,
    cancelled_unit_keys: &mut Vec<(String, String)>,
    pending_handoff_files: &mut BTreeSet<String>,
) -> Result<(), StoreError> {
    if crate::probe_analysis::fail_incomplete_marker_refresh_in_tx(tx, job_id, now)? {
        return Ok(());
    }
    let kind: Option<String> = tx
        .query_row(
            "SELECT kind FROM probe_jobs WHERE id = ?1 AND status IN ('queued', 'running')",
            [job_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(kind) = kind else {
        return Ok(());
    };
    if kind == "marker_refresh"
        && let Some(scope) = scope.filter(|s| s.include_running)
        && scope_covers_all_active_job_units(tx, job_id, scope)?
    {
        cancel_remaining_marker_refresh_units(
            tx,
            job_id,
            reason,
            now,
            seen_files,
            cancelled_file_ids,
            seen_units,
            cancelled_unit_keys,
            pending_handoff_files,
        )?;
    }
    counters::reconcile_counts_in_transaction(tx, job_id)?;
    let row: Option<(usize, usize, usize, usize)> = tx
        .query_row(
            "SELECT total, completed, failed, partial
             FROM probe_jobs WHERE id = ?1 AND status IN ('queued', 'running')",
            [job_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((total, completed, failed, partial)) = row else {
        return Ok(());
    };
    if completed < total {
        return Ok(());
    }
    let cancelled: usize = tx.query_row(
        "SELECT COUNT(*) FROM probe_job_units WHERE job_id = ?1 AND status = 'cancelled'",
        [job_id],
        |row| row.get(0),
    )?;
    let terminal = if kind == "marker_refresh" && cancelled > 0 {
        Some("cancelled")
    } else {
        super::probe_job_terminal_status(&kind, total, completed, failed, partial, cancelled)
    };
    if let Some(terminal) = terminal {
        tx.execute(
            "UPDATE probe_jobs
             SET status = ?2,
                 finished_at_ms = COALESCE(finished_at_ms, ?3),
                 error = COALESCE(error, ?4)
             WHERE id = ?1 AND status IN ('queued', 'running')",
            params![job_id, terminal, now, reason],
        )?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "fingerprint_control_tests.rs"]
mod tests;
