use std::collections::HashSet;

use domain::PluginOperationId;
use serde_json::{Value, json};
use store::download_operations::{
    BoostProtectionSets, BoostProtectionState, BoostTaskFactRecord, BoostTaskState,
    DeleteIntentOrigin, DownloadOwnershipRecord, PluginDeleteTaskReceiptStatus,
    SettlePluginDeleteReceiptInput, StagePluginDeleteReceiptInput,
};
use store::plugins::PluginReconciliationOutcome;

use super::client_matches_expected_endpoint;
use super::delete_manifest::{build_staged_delete_intent_json, verified_matches_intent_instance};
use super::plugin_command_ops::{
    check_protection_eligible_with_hold, load_delete_task_context, sanitize_phase,
};
use super::plugin_command_verify::{
    VerifiedRemoteTarget, check_cleanup_ownership, verify_remote_boost_target,
};
use super::task_delete_boost::{
    DeleteTaskIntent, build_delete_manifest, build_intent_json_with_status, parse_delete_intent,
    settle_deleted_boost_fact_from_intent,
};
use crate::delivery;
use crate::job_loop::unix_now;
use crate::management::ApiState;
use crate::plugins::boost::cycle_sync::{
    live_snapshot_matches_ownership, mark_externally_deleted_ownership,
};
use crate::plugins::{ExternalEffectStep, PluginEffectContext};

pub(crate) fn has_pending_delete_intent(tf: &BoostTaskFactRecord) -> bool {
    parse_delete_intent(tf).is_some_and(|(_, intent)| {
        intent.status == "pending"
            || (tf.state == BoostTaskState::RetainedOnly
                && intent.delete_files
                && intent.status == "awaiting_file_removal")
    })
}

fn rejected(phase: impl Into<String>) -> ExternalEffectStep {
    ExternalEffectStep::Rejected {
        phase: phase.into(),
    }
}

fn failed(phase: impl Into<String>) -> ExternalEffectStep {
    ExternalEffectStep::Failed {
        phase: phase.into(),
    }
}

fn stage_delete_intent_for_execution(
    state: &ApiState,
    ctx: Option<&PluginEffectContext<'_>>,
    tf: &BoostTaskFactRecord,
    staged_json: &str,
    now: i64,
) -> Result<BoostTaskFactRecord, ExternalEffectStep> {
    if let Some(ctx) = ctx {
        let Some(generation) = ctx.generation.filter(|&g| g >= 1) else {
            return Err(failed("missing-generation"));
        };
        let Some(plugin_id) = ctx.plugin_id.filter(|s| !s.trim().is_empty()) else {
            return Err(failed("missing-plugin-id"));
        };
        let op_id = ctx.operation_id.to_string();
        state
            .store
            .stage_boost_task_delete_intent_with_receipt(&StagePluginDeleteReceiptInput {
                operation_id: &op_id,
                attempt: ctx.attempt,
                plugin_id,
                generation,
                task_fact_id: &tf.task_fact_id,
                expected_revision: tf.revision,
                delete_intent_json: staged_json,
                now_utc: now,
            })
            .map_err(|err| failed(sanitize_phase("stage-delete-intent-failed", err)))
    } else {
        state
            .store
            .stage_boost_task_delete_intent(
                &tf.task_fact_id,
                tf.revision,
                staged_json,
                DeleteIntentOrigin::Plugin,
                now,
            )
            .map_err(|err| failed(sanitize_phase("stage-delete-intent-failed", err)))
    }
}

fn settle_delete_intent_for_execution(
    state: &ApiState,
    ctx: Option<&PluginEffectContext<'_>>,
    staged_tf: &BoostTaskFactRecord,
    finalized_json: &str,
    clear_hold_protection: bool,
    now: i64,
) -> Result<BoostTaskFactRecord, store::StoreError> {
    let retained_bytes = staged_tf.occupied_bytes.max(0);
    if let Some(ctx) = ctx {
        let op_id = ctx.operation_id.to_string();
        state
            .store
            .mark_boost_task_retained_with_receipt(&SettlePluginDeleteReceiptInput {
                operation_id: &op_id,
                attempt: ctx.attempt,
                task_fact_id: &staged_tf.task_fact_id,
                expected_revision: staged_tf.revision,
                retained_bytes,
                finalized_json,
                clear_hold_protection,
                now_utc: now,
            })
    } else {
        state.store.mark_boost_task_retained_with_options(
            &staged_tf.task_fact_id,
            staged_tf.revision,
            retained_bytes,
            Some(finalized_json),
            clear_hold_protection,
            now,
        )
    }
}

pub(super) fn execute_delete_task_inner(
    state: &ApiState,
    ctx: Option<&PluginEffectContext<'_>>,
    plugin_id: &str,
    targets: &[store::plugins::PluginGrantScope],
    raw: &[u8],
    now: i64,
    bypass_hold_active: bool,
) -> ExternalEffectStep {
    let (tf, own, protections, dl_row) =
        match load_delete_task_context(state, plugin_id, targets, raw) {
            Ok(ctx) => ctx,
            Err(step) => return step,
        };
    if let Err(phase) = check_protection_eligible_with_hold(
        &tf,
        &[],
        &protections,
        &HashSet::new(),
        now,
        false,
        bypass_hold_active,
    ) {
        return rejected(phase);
    }
    let Ok(client) = delivery::frozen_client_for_store_id(
        &state.store,
        &state.downloader,
        Some(tf.downloader_id),
    ) else {
        return failed("downloader-unavailable");
    };
    let path_maps = client
        .path_maps()
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            dl_row
                .as_ref()
                .map(|row| row.path_maps.clone())
                .unwrap_or_default()
        });
    execute_staged_delete_task(
        state,
        ctx,
        client.as_ref(),
        &tf,
        &own,
        &protections,
        &path_maps,
        now,
        bypass_hold_active,
    )
}

#[allow(clippy::too_many_arguments)]
fn prepare_staged_delete_json(
    client: &dyn downloader::Downloader,
    tf: &BoostTaskFactRecord,
    own: &DownloadOwnershipRecord,
    protections: &BoostProtectionSets,
    path_maps: &[downloader::PathMap],
    now: i64,
    bypass_hold_active: bool,
) -> Result<(VerifiedRemoteTarget, String, bool), ExternalEffectStep> {
    let verified = verify_remote_boost_target(client, tf, own)?;
    let fset = match verified.task_files(client, &tf.info_hash) {
        Ok(Some(fset)) => fset,
        Ok(None) => return Err(rejected("downloader-task-missing")),
        Err(err) => return Err(failed(sanitize_phase("downloader-task-files-failed", err))),
    };
    if let Err(phase) = check_cleanup_ownership(&fset, &tf.ownership_tag, client.supports_labels())
    {
        return Err(rejected(phase));
    }
    let manifest = build_delete_manifest(&fset, path_maps);
    if let Err(phase) = check_protection_eligible_with_hold(
        tf,
        &manifest.paths,
        protections,
        &HashSet::new(),
        now,
        false,
        bypass_hold_active,
    ) {
        return Err(rejected(phase));
    }
    let can_bypass_hold = bypass_hold_active && tf.state == BoostTaskState::Downloading;
    let clear_hold_protection = can_bypass_hold
        && tf.hr_active == Some(false)
        && ((tf.protection_state == BoostProtectionState::Protected
            && tf.protection_reason.as_deref() == Some("hold-active"))
            || tf.hold_until.is_some_and(|u| u > now));
    let staged_json = build_staged_delete_intent_json(
        tf,
        own,
        &verified,
        client.endpoint().as_deref(),
        false,
        clear_hold_protection,
        manifest,
    );
    Ok((verified, staged_json, clear_hold_protection))
}

#[allow(clippy::too_many_arguments)]
fn perform_remote_boost_delete(
    state: &ApiState,
    ctx: Option<&PluginEffectContext<'_>>,
    client: &dyn downloader::Downloader,
    tf: &BoostTaskFactRecord,
    staged_tf: &BoostTaskFactRecord,
    verified: &VerifiedRemoteTarget,
    previous_plan: Option<&str>,
    now: i64,
) -> Result<(), ExternalEffectStep> {
    let del_res = match verified
        .task_instance_id()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(instance_id) => {
            client.delete_task_instance(&tf.info_hash, instance_id, verified.session_id(), false)
        }
        None => client.delete_task(&tf.info_hash, false),
    };
    let Err(err) = del_res else {
        return Ok(());
    };
    if matches!(err, downloader::DownloaderError::PinnedSessionRejected) {
        let op_id_owned = ctx.map(|c| c.operation_id.to_string());
        let receipt = ctx
            .zip(op_id_owned.as_deref())
            .map(|(c, op_id)| (op_id, c.attempt));
        return Err(
            match state
                .store
                .abort_unsent_boost_delete(staged_tf, receipt, previous_plan, now)
            {
                Ok(()) => rejected("downloader-session-changed"),
                Err(abort_err) => {
                    tracing::warn!(
                        task_fact_id = %staged_tf.task_fact_id,
                        error = %abort_err,
                        "failed to abort unsent boost delete after pinned session rejection"
                    );
                    ExternalEffectStep::Unknown {
                        phase: sanitize_phase("abort-unsent-delete-failed", abort_err),
                    }
                }
            },
        );
    }
    Err(ExternalEffectStep::Unknown {
        phase: sanitize_phase("downloader-delete-task-failed", err),
    })
}

fn finalize_staged_delete_outcome(
    state: &ApiState,
    ctx: Option<&PluginEffectContext<'_>>,
    staged_tf: &BoostTaskFactRecord,
    staged_json: String,
    clear_hold_protection: bool,
    now: i64,
) -> ExternalEffectStep {
    let (finalized_json, staged_clear_hold) = parse_delete_intent(staged_tf)
        .map(|(meta, intent)| {
            let clear = intent.clear_hold_protection;
            (
                build_intent_json_with_status(meta, intent, "completed"),
                clear,
            )
        })
        .unwrap_or((staged_json, clear_hold_protection));
    match settle_delete_intent_for_execution(
        state,
        ctx,
        staged_tf,
        &finalized_json,
        staged_clear_hold,
        now,
    ) {
        Ok(updated) => ExternalEffectStep::Succeeded {
            result: serde_json::to_vec(&json!({
                "task_id": updated.task_fact_id,
                "downloader_id": updated.downloader_id.to_string(),
                "info_hash": updated.info_hash,
                "retained_bytes": updated.retained_bytes,
                "revision": updated.revision,
            }))
            .ok(),
        },
        Err(err) => ExternalEffectStep::Unknown {
            phase: sanitize_phase("mark-retained-failed", err),
        },
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn execute_staged_delete_task(
    state: &ApiState,
    ctx: Option<&PluginEffectContext<'_>>,
    client: &dyn downloader::Downloader,
    tf: &BoostTaskFactRecord,
    own: &DownloadOwnershipRecord,
    protections: &BoostProtectionSets,
    path_maps: &[downloader::PathMap],
    now: i64,
    bypass_hold_active: bool,
) -> ExternalEffectStep {
    let (verified, staged_json, clear_hold_protection) = match prepare_staged_delete_json(
        client,
        tf,
        own,
        protections,
        path_maps,
        now,
        bypass_hold_active,
    ) {
        Ok(vals) => vals,
        Err(step) => return step,
    };
    let previous_plan = tf.cleanup_plan_json.clone();
    let staged_tf = match stage_delete_intent_for_execution(state, ctx, tf, &staged_json, now) {
        Ok(updated) => updated,
        Err(step) => return step,
    };
    if let Err(step) = perform_remote_boost_delete(
        state,
        ctx,
        client,
        tf,
        &staged_tf,
        &verified,
        previous_plan.as_deref(),
        now,
    ) {
        return step;
    }
    finalize_staged_delete_outcome(
        state,
        ctx,
        &staged_tf,
        staged_json,
        clear_hold_protection,
        now,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeleteObservation {
    Absent,
    Present,
    Uncertain,
}

pub(crate) fn observe_pending_delete(
    client: &dyn downloader::Downloader,
    fact: &BoostTaskFactRecord,
    own: Option<&DownloadOwnershipRecord>,
    intent: &DeleteTaskIntent,
    snapshots: Option<&[downloader::TaskSnapshot]>,
) -> DeleteObservation {
    if intent.ownership_tag != fact.ownership_tag
        || !intent.info_hash.eq_ignore_ascii_case(&fact.info_hash)
    {
        return DeleteObservation::Uncertain;
    }
    if !client_matches_expected_endpoint(client, intent.endpoint_fingerprint.as_deref())
        || !client_matches_expected_endpoint(
            client,
            own.and_then(|o| o.endpoint_fingerprint.as_deref()),
        )
    {
        return DeleteObservation::Uncertain;
    }
    let Some(rows) = snapshots else {
        return DeleteObservation::Uncertain;
    };
    if let Some(live) = rows
        .iter()
        .find(|s| s.info_hash.eq_ignore_ascii_case(&fact.info_hash))
    {
        if !live_snapshot_matches_ownership(client, client.supports_labels(), fact, own, live) {
            return DeleteObservation::Uncertain;
        }
        let has_pinned_intent = intent
            .task_instance_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || intent
                .session_id
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
        if has_pinned_intent {
            let Ok(query) = client.query_task_status(&fact.info_hash, &fact.ownership_tag) else {
                return DeleteObservation::Uncertain;
            };
            if !query.exists {
                return DeleteObservation::Uncertain;
            }
            let verified =
                VerifiedRemoteTarget::from_observed(query.task_instance_id, query.session_id);
            if !verified_matches_intent_instance(&verified, intent) {
                return DeleteObservation::Uncertain;
            }
        }
        return DeleteObservation::Present;
    }
    match client.query_task_status(&fact.info_hash, &fact.ownership_tag) {
        Ok(status) if !status.exists => DeleteObservation::Absent,
        Ok(_) | Err(_) => DeleteObservation::Uncertain,
    }
}

pub(crate) fn resolve_pending_delete_intent(
    state: &ApiState,
    fact: &BoostTaskFactRecord,
    meta: Value,
    intent: DeleteTaskIntent,
    standalone: Option<(&str, i64, i64)>,
) -> Option<(BoostTaskFactRecord, Option<Value>)> {
    let own = match state
        .store
        .get_download_ownership(fact.downloader_id, &fact.ownership_tag)
    {
        Ok(own) => own,
        Err(error) => {
            tracing::warn!(
                task_fact_id = %fact.task_fact_id,
                %error,
                "failed to load ownership record during pending delete reconciliation"
            );
            return None;
        }
    };
    if standalone.is_some() {
        let own_rec = own.as_ref()?;
        if own_rec.downloader_id != fact.downloader_id
            || own_rec.plugin_id.as_deref() != Some(fact.plugin_id.as_str())
            || !own_rec
                .info_hash
                .as_deref()
                .is_some_and(|h| h.eq_ignore_ascii_case(&fact.info_hash))
        {
            return None;
        }
    }
    let client = delivery::frozen_client_for_store_id(
        &state.store,
        &state.downloader,
        Some(fact.downloader_id),
    )
    .ok()?;
    let snaps = client.task_snapshots().ok();
    match observe_pending_delete(
        client.as_ref(),
        fact,
        own.as_ref(),
        &intent,
        snaps.as_deref(),
    ) {
        DeleteObservation::Absent => {}
        DeleteObservation::Present => return None,
        DeleteObservation::Uncertain => {
            tracing::warn!(
                task_fact_id = %fact.task_fact_id,
                info_hash = %fact.info_hash,
                "pending boost delete intent observation uncertain; keeping unresolved"
            );
            return None;
        }
    }
    let now = unix_now();
    if let Some((op_id, attempt, staged_rev)) = standalone {
        let clear_hold_protection = intent.clear_hold_protection;
        let retained_bytes = intent.expected_retained_bytes.max(0);
        let finalized_json = build_intent_json_with_status(meta, intent, "completed");
        match state
            .store
            .finalize_boost_task_retained_from_intent_with_receipt(
                &SettlePluginDeleteReceiptInput {
                    operation_id: op_id,
                    attempt,
                    task_fact_id: &fact.task_fact_id,
                    expected_revision: staged_rev,
                    retained_bytes,
                    finalized_json: &finalized_json,
                    clear_hold_protection,
                    now_utc: now,
                },
            ) {
            Ok((after, result_json)) => {
                let result_val = serde_json::from_str::<Value>(&result_json).ok();
                Some((after, result_val))
            }
            Err(error) => {
                tracing::warn!(
                    operation_id = %op_id,
                    attempt,
                    task_fact_id = %fact.task_fact_id,
                    %error,
                    "failed to settle standalone delete receipt during reconciliation"
                );
                None
            }
        }
    } else {
        let effective_delete_files = intent.delete_files;
        match settle_deleted_boost_fact_from_intent(
            &state.store,
            fact,
            meta,
            intent,
            effective_delete_files,
            now,
        ) {
            Ok(after) => {
                if after.state == BoostTaskState::Cleaned {
                    mark_externally_deleted_ownership(state, fact, now);
                }
                Some((after, None))
            }
            Err(error) => {
                tracing::warn!(
                    task_fact_id = %fact.task_fact_id,
                    info_hash = %fact.info_hash,
                    %error,
                    "failed to settle pending boost delete intent during reconciliation"
                );
                None
            }
        }
    }
}

fn parse_intent_from_raw_json(raw: &str) -> Option<DeleteTaskIntent> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let intent_val = val.get("delete_intent")?.clone();
    serde_json::from_value(intent_val).ok()
}

pub(crate) fn reconcile_delete_task_command(
    state: &ApiState,
    id: PluginOperationId,
    attempt: i64,
) -> Option<(PluginReconciliationOutcome, Option<Value>)> {
    let op_id_str = id.to_string();
    let receipt = state
        .store
        .get_plugin_delete_task_receipt(&op_id_str, attempt)
        .ok()?;
    let Some(receipt) = receipt else {
        return Some((PluginReconciliationOutcome::ConfirmedNoEffect, None));
    };
    match receipt.status {
        PluginDeleteTaskReceiptStatus::Settled => {
            let result = receipt
                .result_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
            return Some((PluginReconciliationOutcome::Succeeded, result));
        }
        PluginDeleteTaskReceiptStatus::NoEffect => {
            return Some((PluginReconciliationOutcome::ConfirmedNoEffect, None));
        }
        PluginDeleteTaskReceiptStatus::Pending => {}
    }
    if let Ok(Some(cmd)) = state.store.plugin_command_status(id.as_uuid())
        && (cmd.attempt != attempt
            || cmd
                .operation
                .generation
                .is_some_and(|g| g != receipt.generation))
    {
        return None;
    }
    let fact = state
        .store
        .get_boost_task_fact(&receipt.task_fact_id)
        .ok()??;
    if fact.plugin_id != receipt.plugin_id
        || fact.revision != receipt.staged_revision
        || !matches!(
            fact.state,
            BoostTaskState::Downloading | BoostTaskState::Seeding | BoostTaskState::Paused
        )
    {
        return None;
    }
    let (meta, intent) = parse_delete_intent(&fact)?;
    if intent.status != "pending" {
        return None;
    }
    let receipt_intent = parse_intent_from_raw_json(&receipt.intent_json)?;
    if receipt_intent != intent {
        return None;
    }
    let (_, result) = resolve_pending_delete_intent(
        state,
        &fact,
        meta,
        intent,
        Some((
            &receipt.operation_id,
            receipt.attempt,
            receipt.staged_revision,
        )),
    )?;
    Some((PluginReconciliationOutcome::Succeeded, result))
}
