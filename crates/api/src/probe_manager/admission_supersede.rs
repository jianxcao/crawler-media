use super::policy::ProbeRequestOrigin;
use super::{PauseQueueKind, ProbeManager, ProbeUnit};
use crate::probe_manager::single_season_opt;

impl ProbeManager {
    pub(super) fn try_supersede_paused_auto_fingerprint_for_metadata(
        &self,
        row: &domain::FileCoverage,
        kind: domain::MediaKind,
        source_version: &str,
        origin: ProbeRequestOrigin,
        reason: &str,
    ) -> Result<Option<String>, store::StoreError> {
        let explicit = matches!(
            origin,
            ProbeRequestOrigin::ManualRetry | ProbeRequestOrigin::ManualRefresh
        );
        let exempt_when_paused = explicit || origin == ProbeRequestOrigin::Playback;
        let ledger_id = row.file.file_id.to_string();
        let existing = self.seen.lock().get(&ledger_id).cloned();
        if existing
            .as_deref()
            .is_some_and(|jid| self.is_dispatch_paused_exempt(jid, &ledger_id))
        {
            return Ok(None);
        }
        let mut unit = ProbeUnit {
            row: row.clone(),
            kind,
            force_fingerprint: false,
            reuse_fingerprint_cache: true,
            overwrite_markers: false,
            reuse_media_info_cache: true,
            marker_refresh_id: None,
            job_id: None,
        };
        let job_id = uuid::Uuid::new_v4().to_string();
        let scope = format!("ledger:{ledger_id}");
        let spec = crate::store::ProbeJobUnitSpec {
            ledger_id: &ledger_id,
            kind: unit.kind.as_str(),
            force_fingerprint: false,
            reuse_fingerprint_cache: true,
            overwrite_markers: false,
            reuse_media_info_cache: true,
        };
        let now_ms = self.clock.lock().now_ms();
        let (created, cancelled) = self.store.library_write(|store| {
            if !self.can_replace_with_metadata(
                store,
                &ledger_id,
                source_version,
                explicit,
                origin,
            )? {
                return Ok((false, Vec::new()));
            }
            let exempt_jobs = self.paused_exempt_jobs_for_ledgers(std::slice::from_ref(&ledger_id));
            enum SupersedeErr {
                Conflict,
                Store(store::StoreError),
            }
            match store.with_write_tx(SupersedeErr::Store, |store| {
                let cancelled = store
                    .cancel_dormant_queued_units_for_ledgers_by_pause(
                        std::slice::from_ref(&ledger_id),
                        &exempt_jobs,
                        false,
                        true,
                        reason,
                    )
                    .map_err(SupersedeErr::Store)?;
                if cancelled.is_empty() {
                    return Err(SupersedeErr::Conflict);
                }
                let created = store
                    .create_probe_job_at_stage(
                        &job_id,
                        "media_probe",
                        &unit.row.file.media_id.to_string(),
                        single_season_opt(&unit.row),
                        &scope,
                        &[spec],
                        store::ProbeDispatchStage::Metadata,
                    )
                    .map_err(SupersedeErr::Store)?;
                if !created {
                    return Err(SupersedeErr::Conflict);
                }
                if explicit {
                    store
                        .mark_explicit_metadata_retry(&job_id)
                        .map_err(SupersedeErr::Store)?;
                }
                for (old, ledger) in &cancelled {
                    store
                        .transfer_scan_metadata_ack(old, &job_id, ledger)
                        .map_err(SupersedeErr::Store)?;
                }
                store
                    .defer_auto_fingerprint(row, now_ms)
                    .map_err(SupersedeErr::Store)?;
                Ok(cancelled)
            }) {
                Ok(cancelled) => Ok((true, cancelled)),
                Err(SupersedeErr::Conflict) => Ok((false, Vec::new())),
                Err(SupersedeErr::Store(err)) => Err(err),
            }
        })?;
        if !created {
            return Ok(None);
        }
        self.finish_superseding_cancelled_units(&cancelled);
        if exempt_when_paused {
            self.mark_job_paused_exempt(job_id.clone(), PauseQueueKind::Metadata);
        }
        unit.job_id = Some(job_id.clone());
        if (!exempt_when_paused && self.background_is_paused())
            || self.should_defer_remote_dispatch(&unit.row.file.path)
        {
            tracing::info!(
                ledger_id,
                job_id,
                "媒体队列或远程读取已暂停，替代探测保持排队"
            );
        } else if self.try_insert_seen(ledger_id.clone(), job_id.clone())
            && self.queue_metadata(unit).is_err()
        {
            self.remove_seen_if_job(&ledger_id, &job_id);
            self.wake.notify_waiters();
        }
        Ok(Some(job_id))
    }

    fn can_replace_with_metadata(
        &self,
        store: &store::LibraryConnection<'_>,
        ledger_id: &str,
        source_version: &str,
        explicit: bool,
        origin: ProbeRequestOrigin,
    ) -> Result<bool, store::StoreError> {
        if store.ledger_is_missing(ledger_id)? || !self.fingerprint_dispatch_paused() {
            return Ok(false);
        }
        let Some(active) = store.active_probe_unit_for_ledger(ledger_id)? else {
            return Ok(false);
        };
        let is_dormant_auto = active.status == "queued"
            && !active.overwrite_markers
            && store
                .get_probe_job(&active.job_id)?
                .is_some_and(|job| job.kind == "fingerprint_probe");
        if !is_dormant_auto {
            return Ok(false);
        }
        // A crash can requeue the older fingerprint unit after its metadata
        // failure was committed. Replacing it is a new metadata admission.
        self.metadata_retry_allowed(
            store,
            ledger_id,
            store::ProbeDispatchStage::Metadata,
            explicit,
            (
                Some(source_version),
                origin == ProbeRequestOrigin::BackgroundRetry,
            ),
        )
    }
}
