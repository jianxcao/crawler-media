use domain::DownloaderId;
use downloader::{DownloadOpContext, DownloadOutcome, DownloadSubmitError, FrozenDownloadPlan};
use hooks::{HookStepStatus, HookTrace};
use store::{
    DownloadOperationState, RecordSubscribeDeferInput, StoreError, SubscribeDeferState,
    TransitionDownloadOperationInput, plugins::PluginError,
};
use uuid::Uuid;

use super::helpers::{map_store_error, replay_outcome};
use crate::management::ApiState;

fn trace_plugin_id(
    traces: &[HookTrace],
    statuses: &[HookStepStatus],
    fallback: Option<&str>,
) -> Option<String> {
    traces
        .iter()
        .rev()
        .flat_map(|t| t.steps.iter().rev())
        .find(|s| statuses.contains(&s.status))
        .map(|s| s.plugin_id.clone())
        .or_else(|| fallback.map(str::to_string))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn record_gate_reject(
    state: &ApiState,
    plan: &FrozenDownloadPlan,
    op: &DownloadOpContext,
    traces: &[HookTrace],
    dl_id: DownloaderId,
    endpoint_fingerprint: &Option<String>,
    request_digest: String,
    reason: String,
    now: i64,
) -> Result<DownloadOutcome, DownloadSubmitError> {
    let attr_plugin_id = trace_plugin_id(
        traces,
        &[HookStepStatus::Rejected, HookStepStatus::Error],
        op.plugin_id.as_deref(),
    );
    let ownership_tag = format!("cm-op:{}", op.operation_id);
    let (accepted, _in_flight) = super::accept_intent_op(
        state,
        plan,
        op,
        attr_plugin_id,
        dl_id,
        endpoint_fingerprint,
        &ownership_tag,
        request_digest,
        None,
        now,
    )?;
    if accepted.replayed
        && let Some(outcome) = replay_outcome(&accepted.operation)
    {
        return Ok(outcome);
    }
    if accepted.operation.state == DownloadOperationState::Intent {
        state
            .store
            .transition_download_operation(&TransitionDownloadOperationInput {
                operation_id: accepted.operation.operation_id,
                expected_revision: accepted.operation.revision,
                next_state: DownloadOperationState::Rejected,
                downloader_id: Some(dl_id),
                endpoint_fingerprint: endpoint_fingerprint.clone(),
                session_id: None,
                task_instance_id: None,
                submit_tags: None,
                requested_paused: None,
                info_hash: None,
                bytes_digest: None,
                verified_bytes: None,
                outcome_code: Some("gate_rejected".to_string()),
                error_message: Some(reason.clone()),
                submitted_at: None,
                now_utc: now,
            })
            .map_err(map_store_error)?;
    }
    Ok(DownloadOutcome::Rejected {
        operation_id: op.operation_id,
        reason,
        broken_task_hash: None,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn record_gate_defer(
    state: &ApiState,
    plan: &FrozenDownloadPlan,
    op: &DownloadOpContext,
    traces: &[HookTrace],
    subscribe_binding: Option<&store::SubscribePolicyBinding>,
    dl_id: DownloaderId,
    endpoint_fingerprint: &Option<String>,
    request_digest: String,
    until_ms: u64,
    reason: String,
    now: i64,
) -> Result<DownloadOutcome, DownloadSubmitError> {
    let wait_secs = i64::try_from((until_ms / 1000).max(1)).unwrap_or(60);
    let until_unix = now.saturating_add(wait_secs);
    let clean_reason = hooks::sanitize_reason(&reason);
    let attr_plugin_id = trace_plugin_id(
        traces,
        &[HookStepStatus::Deferred, HookStepStatus::Error],
        op.plugin_id.as_deref(),
    );
    let ownership_tag = format!("cm-op:{}", op.operation_id);
    let (accepted, _in_flight) = super::accept_intent_op(
        state,
        plan,
        op,
        attr_plugin_id.clone(),
        dl_id,
        endpoint_fingerprint,
        &ownership_tag,
        request_digest,
        None,
        now,
    )?;
    if accepted.replayed
        && let Some(outcome) = replay_outcome(&accepted.operation)
    {
        return Ok(outcome);
    }

    let mut cap_rejected = false;
    if let Some(binding) = subscribe_binding {
        match state
            .store
            .record_subscribe_defer(&RecordSubscribeDeferInput {
                defer_id: Uuid::new_v4().to_string(),
                subscribe_id: binding.subscribe_id,
                subscribe_generation: binding.jobs_sync_generation.clone(),
                policy_revision: binding.policy_revision,
                enclosure: plan.torrent.enclosure.clone(),
                info_hash: None,
                plugin_id: attr_plugin_id,
                hook_id: "download.before".to_string(),
                reason: clean_reason.clone(),
                next_retry_at: until_unix,
                now_utc: now,
            }) {
            Ok(rec) if rec.state == SubscribeDeferState::Rejected => cap_rejected = true,
            Err(StoreError::Plugin(PluginError::Denied)) => cap_rejected = true,
            Ok(_) | Err(StoreError::Plugin(PluginError::StaleAuthority)) => {}
            Err(err) => {
                tracing::warn!(%err, subscribe_id = %binding.subscribe_id, "record_subscribe_defer failed");
            }
        }
    }

    if accepted.operation.state == DownloadOperationState::Intent {
        let (next_state, outcome_code) = if cap_rejected {
            (DownloadOperationState::Rejected, "gate_defer_rejected")
        } else {
            (DownloadOperationState::Deferred, "gate_deferred")
        };
        state
            .store
            .transition_download_operation(&TransitionDownloadOperationInput {
                operation_id: accepted.operation.operation_id,
                expected_revision: accepted.operation.revision,
                next_state,
                downloader_id: Some(dl_id),
                endpoint_fingerprint: endpoint_fingerprint.clone(),
                session_id: None,
                task_instance_id: None,
                submit_tags: None,
                requested_paused: None,
                info_hash: None,
                bytes_digest: None,
                verified_bytes: None,
                outcome_code: Some(outcome_code.to_string()),
                error_message: Some(clean_reason.clone()),
                submitted_at: None,
                now_utc: now,
            })
            .map_err(map_store_error)?;
    }

    if cap_rejected {
        Ok(DownloadOutcome::Rejected {
            operation_id: op.operation_id,
            reason: clean_reason,
            broken_task_hash: None,
        })
    } else {
        Ok(DownloadOutcome::Deferred {
            operation_id: op.operation_id,
            until_unix,
            reason: clean_reason,
        })
    }
}
