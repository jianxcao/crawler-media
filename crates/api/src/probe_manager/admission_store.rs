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

pub(super) struct AutoFingerprintGuard<'a> {
    pub expected: &'a domain::FileCoverage,
    pub obligation: Option<&'a store::AutoFingerprintObligation>,
}

#[derive(Clone, Copy)]
pub(in crate::probe_manager) struct RetryLeaseGuard<'a> {
    pub key: &'a store::ProbeStageKey,
    pub lease_until_ms: i64,
    pub retry_fingerprint: bool,
    pub claim_token: &'a str,
}

#[derive(Clone, Copy)]
pub(in crate::probe_manager) struct CaptureRetryGuard<'a> {
    pub context_key: &'a str,
    pub stages: &'a [store::ProbeStage],
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::probe_manager) enum RetryDisposition {
    #[default]
    Continue,
    RetireCovered,
    FailExhausted,
    FailOutsideDuration,
}

#[derive(Default)]
pub(super) struct AdmissionGuards<'a> {
    pub auto: Option<AutoFingerprintGuard<'a>>,
    pub retry_lease: Option<RetryLeaseGuard<'a>>,
    pub reconciled_target: Option<&'a store::ProbeRetryTarget>,
    pub retry_disposition: RetryDisposition,
    pub covered_evidence: Option<&'a store::CoveredStageEvidence>,
    pub retry_failure_reason: Option<&'a str>,
    pub capture_retry_guard: Option<CaptureRetryGuard<'a>>,
    pub scan_fingerprint_obligation: Option<&'a store::ScanProbeObligation>,
    pub explicit_fingerprint_retry: bool,
    pub sampling_plan_json: Option<&'a str>,
    pub origin_job_id: Option<&'a str>,
    pub selected_audio_index: Option<u32>,
}

struct SingleUnitTxSpec<'a> {
    unit: &'a ProbeUnit,
    job_id: &'a str,
    kind: &'a str,
    ledger_id: &'a str,
    scope: &'a str,
    spec: &'a crate::store::ProbeJobUnitSpec<'a>,
    initial_stage: store::ProbeDispatchStage,
    explicit_metadata_retry: bool,
    explicit_fingerprint_retry: bool,
    sampling_plan_json: Option<&'a str>,
    origin_job_id: Option<&'a str>,
    retry_lease: Option<RetryLeaseGuard<'a>>,
    reconciled_target: Option<&'a store::ProbeRetryTarget>,
    retry_disposition: RetryDisposition,
    covered_evidence: Option<&'a store::CoveredStageEvidence>,
    retry_failure_reason: Option<&'a str>,
    selected_audio_index: Option<u32>,
    now_ms: i64,
}

enum SingleTxErr {
    Rejected,
    Store(store::StoreError),
}

struct SupersedeSpec<'a> {
    unit: &'a ProbeUnit,
    job_id: &'a str,
    kind: &'a str,
    ledger_id: &'a str,
    scope: &'a str,
    spec: &'a crate::store::ProbeJobUnitSpec<'a>,
    initial_stage: store::ProbeDispatchStage,
    explicit_metadata_retry: bool,
    explicit_fingerprint_retry: bool,
    sampling_plan_json: Option<&'a str>,
    origin_job_id: Option<&'a str>,
    retry_lease: Option<RetryLeaseGuard<'a>>,
    selected_audio_index: Option<u32>,
    exempt_jobs: &'a std::collections::HashSet<String>,
    include_metadata: bool,
    include_fingerprint: bool,
    now_ms: i64,
}

impl ProbeManager {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn persist_single_unit_with_guards(
        &self,
        unit: &ProbeUnit,
        job_id: &str,
        kind: &str,
        supersede_when_paused: bool,
        explicit_metadata_retry: bool,
        retry_admission: (Option<&str>, bool),
        guards: AdmissionGuards<'_>,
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
                guards,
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
        guards: AdmissionGuards<'_>,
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
            let explicit_fp = guards.explicit_fingerprint_retry;
            let sampling_plan_json = guards.sampling_plan_json;
            let origin_job_id = guards.origin_job_id;
            let retry_lease = guards.retry_lease;
            let reconciled_target = guards.reconciled_target;
            let retry_disposition = guards.retry_disposition;
            let covered_evidence = guards.covered_evidence;
            let retry_failure_reason = guards.retry_failure_reason;
            let selected_audio_index = guards.selected_audio_index;
            if let Some(rejected) = self.check_admission_writer_guards(
                store,
                &ledger_id,
                initial_stage,
                explicit_metadata_retry,
                retry_admission,
                now_ms,
                guards,
            )? {
                return Ok((rejected, Vec::new()));
            }
            let include_metadata = self.background_is_paused();
            let include_fingerprint = self.fingerprint_dispatch_paused();
            if !(supersede_when_paused && (include_metadata || include_fingerprint)) {
                let outcome = persist_single_tx(
                    store,
                    &SingleUnitTxSpec {
                        unit,
                        job_id,
                        kind,
                        ledger_id: &ledger_id,
                        scope: &scope,
                        spec: &spec,
                        initial_stage,
                        explicit_metadata_retry,
                        explicit_fingerprint_retry: explicit_fp,
                        sampling_plan_json,
                        origin_job_id,
                        retry_lease,
                        reconciled_target,
                        retry_disposition,
                        covered_evidence,
                        retry_failure_reason,
                        selected_audio_index,
                        now_ms,
                    },
                )?;
                return Ok((outcome, Vec::new()));
            }
            let exempt_jobs = self.paused_exempt_jobs_for_ledgers(std::slice::from_ref(&ledger_id));
            persist_superseding_tx(
                store,
                &SupersedeSpec {
                    unit,
                    job_id,
                    kind,
                    ledger_id: &ledger_id,
                    scope: &scope,
                    spec: &spec,
                    initial_stage,
                    explicit_metadata_retry,
                    explicit_fingerprint_retry: explicit_fp,
                    sampling_plan_json,
                    origin_job_id,
                    retry_lease,
                    selected_audio_index,
                    exempt_jobs: &exempt_jobs,
                    include_metadata,
                    include_fingerprint,
                    now_ms,
                },
            )
        })?;
        if outcome != PersistOutcome::Created {
            return Ok(outcome);
        }
        self.finish_superseding_cancelled_units(&cancelled);
        Ok(PersistOutcome::Created)
    }

    #[allow(clippy::too_many_arguments)]
    fn check_admission_writer_guards(
        &self,
        store: &store::LibraryConnection<'_>,
        ledger_id: &str,
        initial_stage: store::ProbeDispatchStage,
        explicit_metadata_retry: bool,
        retry_admission: (Option<&str>, bool),
        now_ms: i64,
        guards: AdmissionGuards<'_>,
    ) -> Result<Option<PersistOutcome>, store::StoreError> {
        if store.ledger_is_missing(ledger_id)? {
            tracing::info!(ledger_id, "源文件已标记缺失，拒绝创建探测任务");
            return Ok(Some(PersistOutcome::Missing));
        }
        if let Some(guard) = guards.auto {
            if let Some(obligation) = guard.obligation
                && !store.auto_fingerprint_obligation_current(obligation)?
            {
                return Ok(Some(PersistOutcome::Missing));
            }
            match check_auto_fingerprint_writer_guard(store, guard.expected)? {
                PersistOutcome::Created => {}
                other => return Ok(Some(other)),
            }
        }
        if let Some(lease) = guards.retry_lease
            && !store.has_leased_due_probe_stage(
                lease.key,
                lease.lease_until_ms,
                lease.retry_fingerprint,
                lease.claim_token,
            )?
        {
            return Ok(Some(PersistOutcome::Rejected));
        }
        if !guards.explicit_fingerprint_retry
            && guards.retry_lease.is_none()
            && let Some(cg) = guards.capture_retry_guard
            && !capture_retry_allowed(store, ledger_id, cg, now_ms)?
        {
            return Ok(Some(PersistOutcome::Rejected));
        }
        if let Some(ob) = guards.scan_fingerprint_obligation
            && !store.scan_probe_obligation_allows_fingerprint(ob)?
        {
            return Ok(Some(PersistOutcome::Rejected));
        }
        if !self.metadata_retry_allowed(
            store,
            ledger_id,
            initial_stage,
            explicit_metadata_retry,
            retry_admission,
        )? {
            return Ok(Some(PersistOutcome::Rejected));
        }
        Ok(None)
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

fn capture_retry_allowed(
    store: &store::LibraryConnection<'_>,
    ledger_id: &str,
    guard: CaptureRetryGuard<'_>,
    now_ms: i64,
) -> Result<bool, store::StoreError> {
    if guard.stages.is_empty() {
        return Ok(true);
    }
    let mut intro_gate = None;
    let mut outro_gate = None;
    let mut gates = Vec::with_capacity(guard.stages.len());
    for stage in guard.stages {
        let key = store::ProbeStageKey {
            ledger_id: ledger_id.to_owned(),
            context_key: guard.context_key.to_owned(),
            stage: *stage,
        };
        let gate = match store.get_probe_stage(&key)? {
            Some(state) => super::policy::capture_stage_gate(&state, now_ms, false),
            None => super::policy::StageGate::Runnable,
        };
        match stage {
            store::ProbeStage::Intro => intro_gate = Some(gate),
            store::ProbeStage::Outro => outro_gate = Some(gate),
            store::ProbeStage::Metadata => {}
        }
        gates.push(gate);
    }
    Ok(matches!(
        super::policy::reduce_stage_gates(gates),
        super::policy::StageGate::Runnable
    ) && !super::policy::runnable_capture_kinds(intro_gate, outro_gate).is_empty())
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
    if active.status != "queued"
        || active.overwrite_markers
        || active.has_cancelled_fingerprint_handoff()
        || exempt_jobs.contains(&active.job_id)
    {
        return Ok(None);
    }
    let is_auto = store
        .get_probe_job(&active.job_id)?
        .is_some_and(|job| job.kind == "fingerprint_probe");
    Ok(is_auto.then_some(active.job_id))
}

#[allow(clippy::too_many_arguments)]
fn mark_created_job_flags(
    store: &store::LibraryConnection<'_>,
    job_id: &str,
    ledger_id: &str,
    explicit_metadata_retry: bool,
    explicit_fingerprint_retry: bool,
    sampling_plan_json: Option<&str>,
    origin_job_id: Option<&str>,
    retry_lease: Option<RetryLeaseGuard<'_>>,
    selected_audio_index: Option<u32>,
) -> Result<(), store::StoreError> {
    if explicit_metadata_retry {
        store.mark_explicit_metadata_retry(job_id)?;
    }
    if explicit_fingerprint_retry {
        store.mark_explicit_fingerprint_retry(job_id)?;
    }
    if let Some(lease) = retry_lease {
        store.record_unit_retry_lease(
            job_id,
            ledger_id,
            &lease.key.context_key,
            lease.key.stage,
            lease.claim_token,
        )?;
    }
    if let Some(audio_index) = selected_audio_index {
        store.record_unit_selected_audio(job_id, ledger_id, audio_index)?;
    }
    if let Some(plan_json) = sampling_plan_json {
        let carried = if let Some(prev_job) = origin_job_id {
            store.inherit_prior_fingerprint_attempts(prev_job, ledger_id, plan_json)?
        } else {
            plan_json.to_string()
        };
        store.put_probe_sampling_plan(job_id, ledger_id, &carried)?;
    }
    Ok(())
}

fn persist_single_tx(
    store: &store::LibraryConnection<'_>,
    args: &SingleUnitTxSpec<'_>,
) -> Result<PersistOutcome, store::StoreError> {
    let res = store.with_write_tx(SingleTxErr::Store, |store| {
        let created = store
            .create_probe_job_at_stage(
                args.job_id,
                args.kind,
                &args.unit.row.file.media_id.to_string(),
                single_season_opt(&args.unit.row),
                args.scope,
                std::slice::from_ref(args.spec),
                args.initial_stage,
            )
            .map_err(SingleTxErr::Store)?;
        if !created {
            return Err(SingleTxErr::Rejected);
        }
        apply_retry_disposition_tx(store, args)?;
        let unit_retry_lease = match args.retry_disposition {
            RetryDisposition::Continue => args.retry_lease,
            RetryDisposition::RetireCovered
            | RetryDisposition::FailExhausted
            | RetryDisposition::FailOutsideDuration => None,
        };
        mark_created_job_flags(
            store,
            args.job_id,
            args.ledger_id,
            args.explicit_metadata_retry,
            args.explicit_fingerprint_retry,
            args.sampling_plan_json,
            args.origin_job_id,
            unit_retry_lease,
            args.selected_audio_index,
        )
        .map_err(SingleTxErr::Store)?;
        Ok(())
    });
    match res {
        Ok(()) => Ok(PersistOutcome::Created),
        Err(SingleTxErr::Rejected) => Ok(PersistOutcome::Rejected),
        Err(SingleTxErr::Store(err)) => Err(err),
    }
}

fn apply_retry_disposition_tx(
    store: &store::LibraryConnection<'_>,
    args: &SingleUnitTxSpec<'_>,
) -> Result<(), SingleTxErr> {
    match args.retry_disposition {
        RetryDisposition::RetireCovered => {
            let Some(lease) = args.retry_lease else {
                return Err(SingleTxErr::Rejected);
            };
            if let Some(evidence) = args.covered_evidence
                && !store
                    .covered_evidence_still_current(&lease.key.ledger_id, evidence)
                    .map_err(SingleTxErr::Store)?
            {
                return Err(SingleTxErr::Rejected);
            }
            if !store
                .finish_due_probe_stage_claim(
                    lease.key,
                    lease.lease_until_ms,
                    lease.retry_fingerprint,
                    lease.claim_token,
                    true,
                )
                .map_err(SingleTxErr::Store)?
            {
                return Err(SingleTxErr::Rejected);
            }
        }
        RetryDisposition::FailExhausted => {
            let Some(lease) = args.retry_lease else {
                return Err(SingleTxErr::Rejected);
            };
            let reason = args
                .retry_failure_reason
                .unwrap_or("adaptive attempt budget exhausted");
            if !store
                .fail_leased_due_probe_stage(
                    lease.key,
                    lease.lease_until_ms,
                    lease.retry_fingerprint,
                    lease.claim_token,
                    "sampling_limit",
                    reason,
                    args.now_ms,
                )
                .map_err(SingleTxErr::Store)?
            {
                return Err(SingleTxErr::Rejected);
            }
        }
        RetryDisposition::FailOutsideDuration => {
            let lease = args.retry_lease.ok_or(SingleTxErr::Rejected)?;
            let reason = args.retry_failure_reason.ok_or(SingleTxErr::Rejected)?;
            if lease.lease_until_ms <= args.now_ms
                || !store
                    .fail_leased_due_probe_stage(
                        lease.key,
                        lease.lease_until_ms,
                        lease.retry_fingerprint,
                        lease.claim_token,
                        "window_outside_duration",
                        reason,
                        args.now_ms,
                    )
                    .map_err(SingleTxErr::Store)?
            {
                return Err(SingleTxErr::Rejected);
            }
        }
        RetryDisposition::Continue => {
            if let (Some(lease), Some(target)) = (args.retry_lease, args.reconciled_target)
                && !store
                    .replace_leased_retry_target(
                        lease.key,
                        lease.lease_until_ms,
                        lease.retry_fingerprint,
                        lease.claim_token,
                        target,
                    )
                    .map_err(SingleTxErr::Store)?
            {
                return Err(SingleTxErr::Rejected);
            }
        }
    }
    Ok(())
}

fn persist_superseding_tx(
    store: &store::LibraryConnection<'_>,
    args: &SupersedeSpec<'_>,
) -> Result<(PersistOutcome, Vec<(String, String)>), store::StoreError> {
    enum SingleTxErr {
        Conflict,
        Store(store::StoreError),
    }
    match store.with_write_tx(SingleTxErr::Store, |store| {
        let dormant_auto_job = if !args.unit.force_fingerprint {
            find_dormant_auto_fingerprint_job(store, args.ledger_id, args.exempt_jobs)
                .map_err(SingleTxErr::Store)?
        } else {
            None
        };
        let cancelled = store
            .cancel_dormant_queued_units_for_ledgers_by_pause(
                std::slice::from_ref(&args.ledger_id.to_owned()),
                args.exempt_jobs,
                args.include_metadata,
                args.include_fingerprint,
                "superseded_by_manual_probe",
            )
            .map_err(SingleTxErr::Store)?;
        let created = store
            .create_probe_job_at_stage(
                args.job_id,
                args.kind,
                &args.unit.row.file.media_id.to_string(),
                single_season_opt(&args.unit.row),
                args.scope,
                std::slice::from_ref(args.spec),
                args.initial_stage,
            )
            .map_err(SingleTxErr::Store)?;
        if !created {
            return Err(SingleTxErr::Conflict);
        }
        mark_created_job_flags(
            store,
            args.job_id,
            args.ledger_id,
            args.explicit_metadata_retry,
            args.explicit_fingerprint_retry,
            args.sampling_plan_json,
            args.origin_job_id,
            args.retry_lease,
            args.selected_audio_index,
        )
        .map_err(SingleTxErr::Store)?;
        for (old, ledger) in &cancelled {
            store
                .transfer_scan_metadata_ack(old, args.job_id, ledger)
                .map_err(SingleTxErr::Store)?;
        }
        if let Some(auto_job) = dormant_auto_job
            && cancelled.iter().any(|(old, _)| old == &auto_job)
        {
            store
                .defer_auto_fingerprint(&args.unit.row, args.now_ms)
                .map_err(SingleTxErr::Store)?;
        }
        Ok(cancelled)
    }) {
        Ok(cancelled) => Ok((PersistOutcome::Created, cancelled)),
        Err(SingleTxErr::Conflict) => Ok((PersistOutcome::Rejected, Vec::new())),
        Err(SingleTxErr::Store(err)) => Err(err),
    }
}
