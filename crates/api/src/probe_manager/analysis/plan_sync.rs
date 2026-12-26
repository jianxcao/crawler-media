//! Reconcile persisted capture plans and sync leased retry targets outside writer locks.
use super::capture::CapturePlan;
use super::plan_reconcile::{
    reconcile_plan_for_duration, reconciled_retry_target, stage_segment_kind,
};
use super::{ProbeManager, metadata_duration};
use crate::ScrapeStoreExt;

const MAX_SYNC_ATTEMPTS: usize = 3;

pub(in crate::probe_manager) fn prepare_plan(
    manager: &ProbeManager,
    work: &super::super::probe::FingerprintWork,
) -> Result<CapturePlan, store::StoreError> {
    let unit = &work.unit;
    let ledger_id = unit.row.file.file_id.to_string();
    if let Some(job_id) = &unit.job_id {
        for attempt in 0..MAX_SYNC_ATTEMPTS {
            let Some(plan_json) = manager
                .store
                .active_probe_unit_for_ledger(&ledger_id)?
                .filter(|u| u.job_id == *job_id)
                .and_then(|u| u.sampling_plan_json)
            else {
                break;
            };
            let meta_duration = metadata_duration(manager, &unit.row)?;
            let duration = meta_duration.or(work.media_duration_ms);
            let reconciled = reconcile_plan_for_duration(
                &manager.store,
                &unit.row,
                &plan_json,
                duration,
                Some(job_id.as_str()),
            )?;
            if !reconciled.changed {
                return Ok(reconciled.plan);
            }
            let encoded = serde_json::to_string(&reconciled.plan)?;
            let lease = manager.store.probe_unit_retry_lease(job_id, &ledger_id)?;
            let (orig_target, next_target, terminal_reason) = compute_target_sync(
                manager,
                &ledger_id,
                lease.as_ref(),
                &reconciled.plan,
                &encoded,
            )?;
            let now = manager.clock.lock().now_ms();
            let outcome = manager.store.library_write(|db| {
                db.sync_reconciled_unit_plan_and_target(
                    job_id,
                    &ledger_id,
                    &unit.row.file.version.source_version,
                    meta_duration,
                    &plan_json,
                    &encoded,
                    lease.as_ref(),
                    orig_target.as_ref(),
                    next_target.as_ref(),
                    terminal_reason.as_deref(),
                    now,
                )
            })?;
            match outcome {
                store::PlanSyncOutcome::Synced => return Ok(reconciled.plan),
                store::PlanSyncOutcome::OwnershipLost => {
                    return Err(store::StoreError::Protected(
                        "capture plan ownership lost during reconciliation".into(),
                    ));
                }
                store::PlanSyncOutcome::Stale if attempt + 1 < MAX_SYNC_ATTEMPTS => continue,
                store::PlanSyncOutcome::Stale => {
                    return Err(store::StoreError::Protected(
                        "capture plan changed concurrently during reconciliation".into(),
                    ));
                }
            }
        }
    }
    initialize_new_plan(manager, work)
}

fn compute_target_sync(
    manager: &ProbeManager,
    ledger_id: &str,
    lease: Option<&store::UnitRetryLease>,
    plan: &CapturePlan,
    encoded_plan: &str,
) -> Result<
    (
        Option<store::ProbeRetryTarget>,
        Option<store::ProbeRetryTarget>,
        Option<String>,
    ),
    store::StoreError,
> {
    let Some(lease) = lease else {
        return Ok((None, None, None));
    };
    let key = store::ProbeStageKey {
        ledger_id: ledger_id.to_owned(),
        context_key: lease.context_key.clone(),
        stage: lease.stage,
    };
    let Some(stage_state) = manager.store.get_probe_stage(&key)?.filter(|s| {
        s.status == store::ProbeStageStatus::Failed
            && s.active_job_id.is_none()
            && s.dispatch_claim_token.as_deref() == Some(lease.claim_token.as_str())
    }) else {
        return Ok((None, None, None));
    };
    let Some(orig_target) = stage_state.retry_target else {
        return Ok((None, None, None));
    };
    let next_target = reconciled_retry_target(&orig_target, lease.stage, plan, encoded_plan);
    let terminal_reason = if next_target.is_none() {
        stage_segment_kind(lease.stage)
            .and_then(|kind| plan.searches.iter().find(|s| s.kind == kind))
            .and_then(|s| s.terminal_reason.clone())
            .or_else(|| Some("window_outside_duration".into()))
    } else {
        None
    };
    Ok((Some(orig_target), next_target, terminal_reason))
}

fn initialize_new_plan(
    manager: &ProbeManager,
    work: &super::super::probe::FingerprintWork,
) -> Result<CapturePlan, store::StoreError> {
    let config = manager.store.get_scrape_config()?;
    let adaptive = config.effective.fingerprint_sampling_mode == "adaptive";
    let default_policy = marker::SamplingPolicy::default();
    let refresh_job_id = match work.unit.job_id.as_deref() {
        Some(id)
            if manager
                .store
                .get_probe_job(id)?
                .is_some_and(|job| job.kind == "marker_refresh") =>
        {
            Some(id.to_owned())
        }
        _ => None,
    };
    let plan = CapturePlan {
        searches: vec![],
        selected_samples: vec![],
        policy: marker::SamplingPolicy {
            full_window_duration_secs: if adaptive {
                default_policy.full_window_duration_secs
            } else {
                work.duration_secs
            },
            max_windows_per_kind: if adaptive { 3 } else { 2 },
            ..default_policy
        },
        sampling_mode: config.effective.fingerprint_sampling_mode,
        refresh_job_id,
    };
    plan.validate(work.media_duration_ms)?;
    if let Some(id) = &work.unit.job_id {
        manager
            .store
            .pin_probe_job_sampling_plan(id, &serde_json::to_string(&plan)?)?;
    }
    Ok(plan)
}
