//! Recheck policy at the durable Library-writer admission boundary.

use super::admission_auto::same_auto_source;
use super::{ProbeManager, ProbeUnit};
use crate::probe_manager::single_season_opt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PersistOutcome {
    Created,
    Missing,
    Rejected,
}

impl ProbeManager {
    pub(super) fn persist_single_unit_with_id(
        &self,
        unit: &ProbeUnit,
        job_id: &str,
        kind: &str,
        supersede_when_paused: bool,
        explicit_metadata_retry: bool,
        retry_admission: (Option<&str>, bool),
    ) -> Result<bool, store::StoreError> {
        Ok(matches!(
            self.persist_single_unit_outcome_at_stage(
                unit,
                job_id,
                kind,
                store::ProbeDispatchStage::for_job_kind(kind),
                supersede_when_paused,
                explicit_metadata_retry,
                retry_admission,
                None,
            )?,
            PersistOutcome::Created
        ))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn persist_single_unit_outcome_at_stage(
        &self,
        unit: &ProbeUnit,
        job_id: &str,
        kind: &str,
        initial_stage: store::ProbeDispatchStage,
        supersede_when_paused: bool,
        explicit_metadata_retry: bool,
        retry_admission: (Option<&str>, bool),
        auto_guard: Option<&domain::FileCoverage>,
    ) -> Result<PersistOutcome, store::StoreError> {
        let ledger_id = unit.row.file.file_id.to_string();
        let scope = format!("ledger:{ledger_id}");
        let spec = crate::store::ProbeJobUnitSpec {
            ledger_id: &ledger_id,
            kind: unit.kind.as_str(),
            force_fingerprint: unit.force_fingerprint,
            reuse_fingerprint_cache: unit.reuse_fingerprint_cache,
            overwrite_markers: unit.overwrite_markers,
            reuse_media_info_cache: unit.reuse_media_info_cache,
        };
        let now_ms = self.clock.lock().now_ms();
        // Presence may have changed after policy assessment. Keep this final check and
        // persistence under the same Store lock that presence writes take: a source
        // recorded missing must never gain probe work, whichever admission path asked.
        let (outcome, cancelled) = self.store.library_write(|store| {
            if store.ledger_is_missing(&ledger_id)? {
                tracing::info!(ledger_id, "源文件已标记缺失，拒绝创建探测任务");
                return Ok((PersistOutcome::Missing, Vec::new()));
            }
            if let Some(expected) = auto_guard {
                match check_auto_fingerprint_writer_guard(store, expected)? {
                    PersistOutcome::Created => {}
                    other => return Ok((other, Vec::new())),
                }
            }
            if !self.metadata_retry_allowed(
                store,
                &ledger_id,
                initial_stage,
                explicit_metadata_retry,
                retry_admission,
            )? {
                return Ok((PersistOutcome::Rejected, Vec::new()));
            }
            let include_metadata = self.background_is_paused();
            let include_fingerprint = self.fingerprint_dispatch_paused();
            let paused = supersede_when_paused && (include_metadata || include_fingerprint);
            if !paused {
                let created = store.create_probe_job_at_stage(
                    job_id,
                    kind,
                    &unit.row.file.media_id.to_string(),
                    single_season_opt(&unit.row),
                    &scope,
                    &[spec],
                    initial_stage,
                )?;
                if created && explicit_metadata_retry {
                    store.mark_explicit_metadata_retry(job_id)?;
                }
                return Ok((
                    if created {
                        PersistOutcome::Created
                    } else {
                        PersistOutcome::Rejected
                    },
                    Vec::new(),
                ));
            }
            let exempt_jobs = self.paused_exempt_jobs_for_ledgers(std::slice::from_ref(&ledger_id));
            enum SingleTxErr {
                Conflict,
                Store(store::StoreError),
            }
            match store.with_write_tx(SingleTxErr::Store, |store| {
                let dormant_auto_job = if !unit.force_fingerprint {
                    find_dormant_auto_fingerprint_job(store, &ledger_id, &exempt_jobs)
                        .map_err(SingleTxErr::Store)?
                } else {
                    None
                };
                let cancelled = store
                    .cancel_dormant_queued_units_for_ledgers_by_pause(
                        std::slice::from_ref(&ledger_id),
                        &exempt_jobs,
                        include_metadata,
                        include_fingerprint,
                        "superseded_by_manual_probe",
                    )
                    .map_err(SingleTxErr::Store)?;
                let created = store
                    .create_probe_job_at_stage(
                        job_id,
                        kind,
                        &unit.row.file.media_id.to_string(),
                        single_season_opt(&unit.row),
                        &scope,
                        &[spec],
                        initial_stage,
                    )
                    .map_err(SingleTxErr::Store)?;
                if !created {
                    return Err(SingleTxErr::Conflict);
                }
                if explicit_metadata_retry {
                    store
                        .mark_explicit_metadata_retry(job_id)
                        .map_err(SingleTxErr::Store)?;
                }
                for (old, ledger) in &cancelled {
                    store
                        .transfer_scan_metadata_ack(old, job_id, ledger)
                        .map_err(SingleTxErr::Store)?;
                }
                if let Some(auto_job) = dormant_auto_job
                    && cancelled.iter().any(|(old, _)| old == &auto_job)
                {
                    store
                        .defer_auto_fingerprint(&unit.row, now_ms)
                        .map_err(SingleTxErr::Store)?;
                }
                Ok(cancelled)
            }) {
                Ok(cancelled) => Ok((PersistOutcome::Created, cancelled)),
                Err(SingleTxErr::Conflict) => Ok((PersistOutcome::Rejected, Vec::new())),
                Err(SingleTxErr::Store(err)) => Err(err),
            }
        })?;
        if outcome != PersistOutcome::Created {
            return Ok(outcome);
        }
        self.finish_superseding_cancelled_units(&cancelled);
        Ok(PersistOutcome::Created)
    }

    pub(super) fn metadata_retry_allowed(
        &self,
        store: &store::LibraryConnection<'_>,
        ledger_id: &str,
        initial_stage: store::ProbeDispatchStage,
        explicit_metadata_retry: bool,
        (assessed_source, due_retry): (Option<&str>, bool),
    ) -> Result<bool, store::StoreError> {
        if due_retry
            && match initial_stage {
                store::ProbeDispatchStage::Fingerprint => self.fingerprint_dispatch_paused(),
                _ => self.background_is_paused(),
            }
        {
            return Ok(false);
        }
        let Some(source) = assessed_source.filter(|_| !explicit_metadata_retry) else {
            return Ok(true);
        };
        let key = store::ProbeStageKey {
            ledger_id: ledger_id.to_owned(),
            context_key: source.to_owned(),
            stage: store::ProbeStage::Metadata,
        };
        let now_ms = self.clock.lock().now_ms();
        Ok(!store.get_probe_stage(&key)?.is_some_and(|stage| {
            stage.status == store::ProbeStageStatus::Failed
                && (stage.failure_count >= 5
                    || stage.next_retry_at_ms.is_some_and(|due| due > now_ms))
        }))
    }
}

fn check_auto_fingerprint_writer_guard(
    store: &store::LibraryConnection<'_>,
    expected: &domain::FileCoverage,
) -> Result<PersistOutcome, store::StoreError> {
    let library_id = expected.file.library_id.to_string();
    if !store.library_accepts_work(&library_id)? {
        return Ok(PersistOutcome::Missing);
    }
    let Some(lib) = store.get_library(&library_id)? else {
        return Ok(PersistOutcome::Missing);
    };
    if lib.kind != domain::MediaKind::Tv || !lib.detect_intros || !lib.enable_fingerprint {
        return Ok(PersistOutcome::Missing);
    }
    let Some(live) = store.file_coverage_by_id(expected.file.file_id)? else {
        return Ok(PersistOutcome::Missing);
    };
    if !same_auto_source(&expected.file, &live) {
        return Ok(PersistOutcome::Missing);
    }
    if !store
        .get_media(expected.file.media_id)?
        .is_some_and(|media| media.kind == domain::MediaKind::Tv)
    {
        return Ok(PersistOutcome::Missing);
    }
    if store.library_lifecycle_state(&library_id)? != "ready" {
        return Ok(PersistOutcome::Rejected);
    }
    Ok(PersistOutcome::Created)
}

fn find_dormant_auto_fingerprint_job(
    store: &store::LibraryConnection<'_>,
    ledger_id: &str,
    exempt_jobs: &std::collections::HashSet<String>,
) -> Result<Option<String>, store::StoreError> {
    let Some(active) = store.active_probe_unit_for_ledger(ledger_id)? else {
        return Ok(None);
    };
    if active.status != "queued" || active.overwrite_markers || exempt_jobs.contains(&active.job_id)
    {
        return Ok(None);
    }
    let is_auto = store
        .get_probe_job(&active.job_id)?
        .is_some_and(|job| job.kind == "fingerprint_probe");
    Ok(is_auto.then_some(active.job_id))
}
