//! Recheck policy at the durable Library-writer admission boundary.

use super::{ProbeManager, ProbeUnit};
use crate::probe_manager::single_season_opt;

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
        self.persist_single_unit_with_id_at_stage(
            unit,
            job_id,
            kind,
            store::ProbeDispatchStage::for_job_kind(kind),
            supersede_when_paused,
            explicit_metadata_retry,
            retry_admission,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn persist_single_unit_with_id_at_stage(
        &self,
        unit: &ProbeUnit,
        job_id: &str,
        kind: &str,
        initial_stage: store::ProbeDispatchStage,
        supersede_when_paused: bool,
        explicit_metadata_retry: bool,
        retry_admission: (Option<&str>, bool),
    ) -> Result<bool, store::StoreError> {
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
        // Presence may have changed after policy assessment. Keep this final check and
        // persistence under the same Store lock that presence writes take: a source
        // recorded missing must never gain probe work, whichever admission path asked.
        let (created, cancelled) = self.store.library_write(|store| {
            if store.ledger_is_missing(&ledger_id)? {
                tracing::info!(ledger_id, "源文件已标记缺失，拒绝创建探测任务");
                return Ok((false, Vec::new()));
            }
            if !self.metadata_retry_allowed(
                store,
                &ledger_id,
                initial_stage,
                explicit_metadata_retry,
                retry_admission,
            )? {
                return Ok((false, Vec::new()));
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
                return Ok((created, Vec::new()));
            }
            let exempt_jobs = self.paused_exempt_jobs_for_ledgers(std::slice::from_ref(&ledger_id));
            enum SingleTxErr {
                Conflict,
                Store(store::StoreError),
            }
            match store.with_write_tx(SingleTxErr::Store, |store| {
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
                Ok(cancelled)
            }) {
                Ok(cancelled) => Ok((true, cancelled)),
                Err(SingleTxErr::Conflict) => Ok((false, Vec::new())),
                Err(SingleTxErr::Store(err)) => Err(err),
            }
        })?;
        if !created {
            return Ok(false);
        }
        self.finish_superseding_cancelled_units(&cancelled);
        Ok(true)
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
