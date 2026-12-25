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
            let Some(expected) = self.can_replace_with_metadata(
                store,
                row,
                &ledger_id,
                source_version,
                explicit,
                origin,
            )?
            else {
                return Ok((false, Vec::new()));
            };
            let exempt_jobs = self.paused_exempt_jobs_for_ledgers(std::slice::from_ref(&ledger_id));
            execute_supersede_tx(
                store,
                &SupersedeArgs {
                    row,
                    unit: &unit,
                    expected: &expected,
                    ledger_id: &ledger_id,
                    job_id: &job_id,
                    scope: &scope,
                    spec: &spec,
                    source_version,
                    reason,
                    explicit,
                    exempt_jobs: &exempt_jobs,
                    now_ms,
                },
            )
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
        } else if origin == ProbeRequestOrigin::Playback
            && self.prefer_playback_metadata(store::ProbeDispatchId {
                job_id: job_id.clone(),
                ledger_id: ledger_id.clone(),
                stage: store::ProbeDispatchStage::Metadata,
            })
        {
            // The preferred lane wakes the receiver itself.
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
        row: &domain::FileCoverage,
        ledger_id: &str,
        source_version: &str,
        explicit: bool,
        origin: ProbeRequestOrigin,
    ) -> Result<Option<store::ProbeJobUnit>, store::StoreError> {
        if store.ledger_is_missing(ledger_id)? || !self.fingerprint_dispatch_paused() {
            return Ok(None);
        }
        let Some(live) = store.file_coverage_by_id(row.file.file_id)? else {
            return Ok(None);
        };
        if live.file.version != row.file.version
            || live.file.version.source_version != source_version
        {
            return Ok(None);
        }
        let Some(active) = store.active_probe_unit_for_ledger(ledger_id)? else {
            return Ok(None);
        };
        let is_dormant_auto = active.status == "queued"
            && !active.overwrite_markers
            && store
                .get_probe_job(&active.job_id)?
                .is_some_and(|job| job.kind == "fingerprint_probe");
        if !is_dormant_auto {
            return Ok(None);
        }
        // A crash can requeue the older fingerprint unit after its metadata
        // failure was committed. Replacing it is a new metadata admission.
        let allowed = self.metadata_retry_allowed(
            store,
            ledger_id,
            store::ProbeDispatchStage::Metadata,
            explicit,
            (
                Some(source_version),
                origin == ProbeRequestOrigin::BackgroundRetry,
            ),
        )?;
        Ok(allowed.then_some(active))
    }
}

struct SupersedeArgs<'a> {
    row: &'a domain::FileCoverage,
    unit: &'a ProbeUnit,
    expected: &'a store::ProbeJobUnit,
    ledger_id: &'a str,
    job_id: &'a str,
    scope: &'a str,
    spec: &'a crate::store::ProbeJobUnitSpec<'a>,
    source_version: &'a str,
    reason: &'a str,
    explicit: bool,
    exempt_jobs: &'a std::collections::HashSet<String>,
    now_ms: i64,
}

fn execute_supersede_tx(
    store: &store::LibraryConnection<'_>,
    args: &SupersedeArgs<'_>,
) -> Result<(bool, Vec<(String, String)>), store::StoreError> {
    enum SupersedeErr {
        Conflict,
        Store(store::StoreError),
    }
    let ledger_ids = [args.ledger_id.to_owned()];
    match store.with_write_tx(SupersedeErr::Store, |store| {
        if store
            .ledger_is_missing(args.ledger_id)
            .map_err(SupersedeErr::Store)?
        {
            return Err(SupersedeErr::Conflict);
        }
        let Some(live) = store
            .file_coverage_by_id(args.row.file.file_id)
            .map_err(SupersedeErr::Store)?
        else {
            return Err(SupersedeErr::Conflict);
        };
        if live.file.version != args.row.file.version
            || live.file.version.source_version != args.source_version
        {
            return Err(SupersedeErr::Conflict);
        }
        let Some(active) = store
            .active_probe_unit_for_ledger(args.ledger_id)
            .map_err(SupersedeErr::Store)?
        else {
            return Err(SupersedeErr::Conflict);
        };
        if active.job_id != args.expected.job_id
            || active.ledger_id != args.expected.ledger_id
            || active.status != "queued"
            || active.stage != args.expected.stage
            || active.overwrite_markers
            || args.exempt_jobs.contains(&active.job_id)
        {
            return Err(SupersedeErr::Conflict);
        }
        let preserve_capture = !active.has_cancelled_fingerprint_handoff();
        let cancelled = store
            .cancel_dormant_queued_units_for_ledgers_by_pause(
                &ledger_ids,
                args.exempt_jobs,
                false,
                true,
                args.reason,
            )
            .map_err(SupersedeErr::Store)?;
        if cancelled.is_empty() || !cancelled.iter().any(|(old, _)| old == &active.job_id) {
            return Err(SupersedeErr::Conflict);
        }
        let created = store
            .create_probe_job_at_stage(
                args.job_id,
                "media_probe",
                &args.unit.row.file.media_id.to_string(),
                single_season_opt(&args.unit.row),
                args.scope,
                std::slice::from_ref(args.spec),
                store::ProbeDispatchStage::Metadata,
            )
            .map_err(SupersedeErr::Store)?;
        if !created {
            return Err(SupersedeErr::Conflict);
        }
        if args.explicit {
            store
                .mark_explicit_metadata_retry(args.job_id)
                .map_err(SupersedeErr::Store)?;
        }
        for (old, ledger) in &cancelled {
            store
                .transfer_scan_metadata_ack(old, args.job_id, ledger)
                .map_err(SupersedeErr::Store)?;
        }
        if preserve_capture {
            store
                .defer_auto_fingerprint(args.row, args.now_ms)
                .map_err(SupersedeErr::Store)?;
        }
        Ok(cancelled)
    }) {
        Ok(cancelled) => Ok((true, cancelled)),
        Err(SupersedeErr::Conflict) => Ok((false, Vec::new())),
        Err(SupersedeErr::Store(err)) => Err(err),
    }
}
