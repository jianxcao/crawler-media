use std::str::FromStr;

use domain::DownloaderId;
use downloader::{DownloadOpContext, DownloadSubmitError, FrozenDownloadPlan};
use hooks::{Gate, HookTrace};
use store::{AcceptedDownloadOperation, DownloadOperationRecord, DownloadOperationState};

use super::SubmitSyncReceipt;
use super::gate::{record_gate_defer, record_gate_reject};
use super::helpers::{
    PersistedManualReceipt, encode_manual_receipt, map_store_error, replay_outcome,
};
use super::source::{
    self, PreparedSubmissionPayload, SubmissionFence, check_submission_fence,
    fetch_and_prepare_payload_at,
};
use crate::management::{ApiState, InFlightDownloadOpGuard};

fn empty_submit_receipt(outcome: downloader::DownloadOutcome) -> SubmitSyncReceipt {
    SubmitSyncReceipt {
        outcome,
        rollback_context: None,
        in_flight_guard: None,
        replayed: false,
        replayed_in_flight: false,
        replayed_retired: false,
        admit_receipt_json: None,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn evaluate_before_gate(
    state: &ApiState,
    plan: &FrozenDownloadPlan,
    op: &DownloadOpContext,
    fence: Option<&SubmissionFence>,
    gate: Gate,
    db_traces: &[HookTrace],
    subscribe_binding: Option<&store::SubscribePolicyBinding>,
    frozen_dl_id: DownloaderId,
    endpoint_fingerprint: &Option<String>,
    request_digest: String,
    now: i64,
) -> Result<Option<SubmitSyncReceipt>, DownloadSubmitError> {
    match gate {
        Gate::Reject(reason) => record_gate_reject(
            state,
            plan,
            op,
            db_traces,
            frozen_dl_id,
            endpoint_fingerprint,
            request_digest,
            reason,
            now,
        )
        .map(|outcome| Some(empty_submit_receipt(outcome))),
        Gate::Defer { until_ms, reason } => {
            check_submission_fence(state, plan, fence)?;
            record_gate_defer(
                state,
                plan,
                op,
                db_traces,
                subscribe_binding,
                frozen_dl_id,
                endpoint_fingerprint,
                request_digest,
                until_ms,
                reason,
                now,
            )
            .map(|outcome| Some(empty_submit_receipt(outcome)))
        }
        Gate::Allow | Gate::Abstain => Ok(None),
    }
}

pub(super) fn build_persisted_receipt(
    admit_receipt_json: Option<&str>,
    plan: &FrozenDownloadPlan,
) -> Result<Option<String>, DownloadSubmitError> {
    match admit_receipt_json {
        Some(raw) => Ok(Some(raw.to_string())),
        None if plan.purpose == downloader::SubmissionPurpose::Manual
            && plan.subscribe_id.is_some() =>
        {
            Ok(Some(
                encode_manual_receipt(&PersistedManualReceipt {
                    score: plan.score.unwrap_or(0),
                    torrent: plan.torrent.clone(),
                })
                .map_err(|e| DownloadSubmitError::Storage(e.to_string()))?,
            ))
        }
        None => Ok(None),
    }
}

pub(super) fn acquire_downloader_delivery_guard(
    state: &ApiState,
    plan: &FrozenDownloadPlan,
    frozen_dl_id: DownloaderId,
) -> Result<Option<crate::management::DownloaderDeliveryGuard>, DownloadSubmitError> {
    if frozen_dl_id.as_uuid().is_nil() {
        return Ok(None);
    }
    let guard = state
        .try_enter_downloader_delivery(frozen_dl_id)
        .ok_or_else(|| DownloadSubmitError::Busy("target downloader is being deleted".into()))?;
    let row = state
        .store
        .get_downloader(frozen_dl_id)
        .map_err(map_store_error)?
        .ok_or_else(|| {
            DownloadSubmitError::Downloader(downloader::DownloaderError::Message(
                "下载器不存在".into(),
            ))
        })?;
    let explicit_manual = plan.purpose == downloader::SubmissionPurpose::Manual
        && plan.downloader_id == Some(frozen_dl_id);
    if !row.enabled && !explicit_manual {
        return Err(DownloadSubmitError::Downloader(
            downloader::DownloaderError::Message("下载器已停用".into()),
        ));
    }
    Ok(Some(guard))
}

pub(super) fn unwrap_or_replay(
    accepted: AcceptedDownloadOperation,
) -> Result<DownloadOperationRecord, SubmitSyncReceipt> {
    if accepted.replayed
        && let Some(outcome) = replay_outcome(&accepted.operation)
    {
        let replayed_in_flight = matches!(
            accepted.operation.state,
            DownloadOperationState::Intent
                | DownloadOperationState::Reserved
                | DownloadOperationState::Submitting
        );
        return Err(SubmitSyncReceipt {
            outcome,
            rollback_context: None,
            in_flight_guard: None,
            replayed: true,
            replayed_in_flight,
            replayed_retired: accepted.operation.downloader_retired_at.is_some(),
            admit_receipt_json: accepted.operation.admit_receipt_json,
        });
    }
    Ok(accepted.operation)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_payload_and_check_fence(
    state: &ApiState,
    plan: &FrozenDownloadPlan,
    fence: Option<&SubmissionFence>,
    site: Option<&domain::Site>,
    current_op: &DownloadOperationRecord,
    frozen_dl_id: DownloaderId,
    endpoint_fingerprint: &Option<String>,
    expected_generation: Option<u64>,
    now: i64,
) -> Result<PreparedSubmissionPayload, DownloadSubmitError> {
    let prepared = fetch_and_prepare_payload_at(
        state,
        plan,
        site,
        current_op,
        frozen_dl_id,
        endpoint_fingerprint.clone(),
        expected_generation,
        now,
    )?;
    if let Err(err) = check_submission_fence(state, plan, fence) {
        source::fail_intent_operation(
            state,
            current_op,
            frozen_dl_id,
            endpoint_fingerprint.clone(),
            "cancelled",
            err.to_string(),
            now,
        );
        return Err(err);
    }
    Ok(prepared)
}

pub(super) fn resolve_frozen_downloader_id(
    final_downloader_id: &str,
    initial_dl_id: DownloaderId,
) -> DownloaderId {
    DownloaderId::from_str(final_downloader_id).unwrap_or(initial_dl_id)
}

pub(super) fn attach_delivery_guard(
    state: &ApiState,
    op_in_flight: Option<InFlightDownloadOpGuard>,
    operation_id: &str,
    dl_delivery_guard: Option<crate::management::DownloaderDeliveryGuard>,
) -> InFlightDownloadOpGuard {
    op_in_flight
        .unwrap_or_else(|| state.enter_download_op_in_flight(operation_id.to_owned()))
        .with_downloader_guard(dl_delivery_guard)
}
