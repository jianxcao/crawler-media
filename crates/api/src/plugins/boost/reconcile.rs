use domain::PluginOperationId;
use serde_json::Value;
use store::download_operations::{
    BoostRunActionKind, BoostRunAttemptStatus, BoostRunEffectRecord, BoostRunEffectStatus,
    BoostTaskState, CleanupReceiptKind, CleanupReceiptStage, CycleAttempt, DownloadOperationState,
};
use store::plugins::PluginReconciliationOutcome;

use crate::download_service::plugin_command_delete::resolve_pending_delete_intent;
use crate::download_service::task_delete_boost::parse_delete_intent;
use crate::management::ApiState;

fn effect_resolved(state: &ApiState, effect: &BoostRunEffectRecord) -> Option<bool> {
    if matches!(
        effect.status,
        BoostRunEffectStatus::Settled
            | BoostRunEffectStatus::Failed
            | BoostRunEffectStatus::Skipped
    ) {
        return Some(true);
    }
    match effect.action_kind {
        BoostRunActionKind::AutoCleanup => resolve_auto_cleanup_effect(state, effect),
        BoostRunActionKind::SubmitDownload => resolve_submit_download_effect(state, effect),
        BoostRunActionKind::DeleteTask => resolve_delete_task_effect(state, effect),
    }
}

pub(super) fn cycle_effects_resolved(state: &ApiState, parent: CycleAttempt) -> bool {
    let loaded = match state.store.get_boost_run_attempt_with_effects(parent) {
        Ok(Some(pair)) => pair,
        Ok(None) => return false,
        Err(error) => {
            tracing::warn!(
                operation_id = %parent.operation_id,
                attempt = parent.attempt,
                %error,
                "failed to read boost run attempt effects"
            );
            return false;
        }
    };
    loaded
        .1
        .iter()
        .all(|effect| effect_resolved(state, effect) == Some(true))
}

fn resolve_auto_cleanup_effect(state: &ApiState, effect: &BoostRunEffectRecord) -> Option<bool> {
    let (Some(child_op), Some(child_attempt)) =
        (effect.child_operation_id.as_deref(), effect.child_attempt)
    else {
        return Some(true);
    };
    let receipt = state
        .store
        .get_boost_cleanup_receipt(child_op, child_attempt)
        .ok()?;
    let Some(rec) = receipt else {
        // Caller holds exclusive parent op guard so worker has exited.
        // Missing receipt proves delete never entered.
        return Some(true);
    };
    if rec.kind != CleanupReceiptKind::Delete {
        return Some(false);
    }
    match rec.stage {
        CleanupReceiptStage::Settled
        | CleanupReceiptStage::NoEffect
        | CleanupReceiptStage::Partial => Some(true),
        CleanupReceiptStage::Preparing
        | CleanupReceiptStage::Prepared
        | CleanupReceiptStage::Entering
        | CleanupReceiptStage::Deleting
        | CleanupReceiptStage::AbsenceVerified => Some(false),
    }
}

fn resolve_submit_download_effect(state: &ApiState, effect: &BoostRunEffectRecord) -> Option<bool> {
    let Some(child_op) = effect.child_operation_id.as_deref() else {
        return Some(true);
    };
    let op = state.store.get_download_operation(child_op).ok()?;
    let Some(rec) = op else {
        return Some(true);
    };
    match rec.state {
        DownloadOperationState::Submitted
        | DownloadOperationState::Rejected
        | DownloadOperationState::Failed
        | DownloadOperationState::Deferred => Some(true),
        DownloadOperationState::Intent
        | DownloadOperationState::Reserved
        | DownloadOperationState::Submitting
        | DownloadOperationState::Unknown => Some(false),
    }
}

fn resolve_delete_task_effect(state: &ApiState, effect: &BoostRunEffectRecord) -> Option<bool> {
    let Some(task_id) = effect.target_ref.as_deref() else {
        return Some(true);
    };
    let tf = state.store.get_boost_task_fact(task_id).ok()?;
    let Some(fact) = tf else {
        return Some(true);
    };
    if matches!(
        fact.state,
        BoostTaskState::RetainedOnly | BoostTaskState::CleanupPlanned | BoostTaskState::Cleaned
    ) {
        return Some(true);
    }
    match parse_delete_intent(&fact) {
        Some((meta, intent)) if intent.status == "pending" => {
            Some(resolve_pending_delete_intent(state, &fact, meta, intent, None).is_some())
        }
        Some((_, intent))
            if intent.status == "completed" || intent.status == "awaiting_file_removal" =>
        {
            Some(true)
        }
        _ => Some(true),
    }
}

/// Reconcile an interrupted `boost.run` parent operation exclusively from
/// durable attempt completion state and child effect evidence.
/// Never re-dispatches actions or double-frees accounting.
pub(crate) fn reconcile_boost_run(
    state: &ApiState,
    id: PluginOperationId,
    attempt: i64,
) -> Option<(PluginReconciliationOutcome, Option<Value>)> {
    let key = CycleAttempt {
        operation_id: id,
        attempt,
    };
    let loaded = state.store.get_boost_run_attempt_with_effects(key).ok()?;
    let Some((record, effects)) = loaded else {
        return Some((PluginReconciliationOutcome::ConfirmedNoEffect, None));
    };
    let mut had_pending_delete = false;
    for effect in &effects {
        if effect.action_kind == BoostRunActionKind::DeleteTask
            && effect.status == BoostRunEffectStatus::Pending
        {
            had_pending_delete = true;
        }
        if effect_resolved(state, effect) != Some(true) {
            return None;
        }
    }
    if had_pending_delete {
        return Some((PluginReconciliationOutcome::Failed, None));
    }
    match record.status {
        BoostRunAttemptStatus::Completed => {
            let result = record
                .result_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
            Some((PluginReconciliationOutcome::Succeeded, result))
        }
        BoostRunAttemptStatus::Running | BoostRunAttemptStatus::Failed => {
            Some((PluginReconciliationOutcome::Failed, None))
        }
    }
}
