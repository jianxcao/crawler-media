use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use domain::PluginOperationId;
use serde_json::Value;
use store::download_operations::{
    AUTO_CLEANUP_REVIEW_BACKOFF_SECS, BoostCleanupReceiptRecord, BoostTaskFactRecord,
    BoostTaskState, CleanupAdmission, CleanupProgressWrite, CleanupReceiptKind,
    CleanupReceiptOrigin, CleanupReceiptStage, CleanupSettleReceiptInput,
};
use store::plugins::PluginReconciliationOutcome;
use uuid::Uuid;

use super::plugin_command_cleanup::validate_path_inside_roots;
use super::plugin_command_cleanup_identity::{
    CleanupProgressMeta, PlannedFileIdentity, build_cleanup_progress_json, classify_file_kind,
    extract_disk_identity, parse_cleanup_progress, parse_planned_file_identities,
    parse_prior_deleted_paths,
};
use super::task_delete_boost::{
    HostAbsenceProof, HostFileEvidence, parse_delete_intent, verify_host_files_absent,
    verify_storage_roots,
};
use crate::management::ApiState;

const AUTO_RECONCILE_PAGE_SIZE: usize = 64;

enum CleanupObservation {
    NotStarted,
    AllAbsent { deleted_paths: Vec<String> },
    Partial { deleted_paths: Vec<String> },
    Unavailable,
}

fn identity_matches_plan(exec: &PlannedFileIdentity, plan: &PlannedFileIdentity) -> bool {
    exec.kind == plan.kind
        && exec.size_bytes == plan.size_bytes
        && exec.device == plan.device
        && exec.inode == plan.inode
        && exec.mtime_ns == plan.mtime_ns
}

fn parse_and_validate_execution_identities(
    receipt: &BoostCleanupReceiptRecord,
    plan_identities: &[PlannedFileIdentity],
    evidence: &HostFileEvidence,
    prior_deleted: &HashSet<String>,
) -> Option<Vec<PlannedFileIdentity>> {
    let raw = receipt.file_identities_json.as_deref()?;
    let execution: Vec<PlannedFileIdentity> = serde_json::from_str(raw).ok()?;
    if execution.len() != plan_identities.len() || execution.len() != evidence.files.len() {
        return None;
    }
    let mut seen = HashSet::with_capacity(execution.len());
    for ((exec, plan), orig) in execution.iter().zip(plan_identities).zip(&evidence.files) {
        if !seen.insert(exec.canonical_path.as_str())
            || exec.path != plan.path
            || exec.canonical_path != plan.canonical_path
            || exec.path != orig.path
            || exec.canonical_path != orig.canonical_path
        {
            return None;
        }
        let root = PathBuf::from(&orig.root_canonical_path);
        let (safe, _) = validate_path_inside_roots(Path::new(&exec.path), &[root]).ok()?;
        if safe.to_string_lossy().as_ref() != exec.canonical_path {
            return None;
        }
        if exec.present
            && (prior_deleted.contains(&exec.canonical_path)
                || !plan.present
                || !identity_matches_plan(exec, plan)
                || exec.kind.as_deref() != Some(orig.kind.as_str())
                || exec.size_bytes != orig.size_bytes
                || exec.device != orig.device
                || exec.inode != orig.inode
                || exec.mtime_ns != orig.mtime_ns)
        {
            return None;
        }
    }
    Some(execution)
}

fn scan_disk_state(
    execution: &[PlannedFileIdentity],
    evidence: &HostFileEvidence,
    prior_deleted: &HashSet<String>,
) -> Option<(bool, bool, bool)> {
    let mut all_orig_present_intact = true;
    let mut any_newly_absent = false;
    let mut any_replaced = false;
    for (id, orig) in execution.iter().zip(&evidence.files) {
        let root = PathBuf::from(&orig.root_canonical_path);
        let (safe, _) = validate_path_inside_roots(Path::new(&id.path), &[root]).ok()?;
        if safe.to_string_lossy().as_ref() != id.canonical_path {
            return None;
        }
        match std::fs::symlink_metadata(&safe) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if id.present && !prior_deleted.contains(&id.canonical_path) {
                    all_orig_present_intact = false;
                    any_newly_absent = true;
                }
            }
            Ok(m) => {
                let kind = classify_file_kind(&m).ok()?;
                let (dev, ino, mtime_ns) = extract_disk_identity(&m);
                let intact = id.present
                    && !prior_deleted.contains(&id.canonical_path)
                    && id.kind.as_deref() == Some(kind)
                    && m.len() == id.size_bytes
                    && dev == id.device
                    && ino == id.inode
                    && mtime_ns == id.mtime_ns;
                if !intact {
                    all_orig_present_intact = false;
                    any_replaced = true;
                }
            }
            Err(_) => return None,
        }
    }
    Some((all_orig_present_intact, any_newly_absent, any_replaced))
}

fn observe_cleanup_on_disk(
    tf: &BoostTaskFactRecord,
    receipt: &BoostCleanupReceiptRecord,
    plan_handle: &str,
    plan_rev: i64,
) -> CleanupObservation {
    let Some((meta, intent)) = parse_delete_intent(tf) else {
        return CleanupObservation::Unavailable;
    };
    let Some(evidence) = intent.host_evidence else {
        return CleanupObservation::Unavailable;
    };
    if !evidence.has_verified_host_binding() {
        return CleanupObservation::Unavailable;
    }
    let Some(plan_identities) = parse_planned_file_identities(&meta) else {
        return CleanupObservation::Unavailable;
    };
    let Ok(prior_deleted) = parse_prior_deleted_paths(&meta, None) else {
        return CleanupObservation::Unavailable;
    };
    if verify_storage_roots(&evidence.roots).is_err() {
        return CleanupObservation::Unavailable;
    }
    let Some(execution) = parse_and_validate_execution_identities(
        receipt,
        &plan_identities,
        &evidence,
        &prior_deleted,
    ) else {
        return CleanupObservation::Unavailable;
    };

    let mut recorded_deleted: BTreeSet<String> =
        match serde_json::from_str::<Vec<String>>(&receipt.deleted_paths_json) {
            Ok(list) => list.into_iter().collect(),
            Err(_) => return CleanupObservation::Unavailable,
        };
    let (mut progress_started, mut progress_absence_verified) = (false, false);
    if let Some(raw_prog) = tf.cleanup_progress_json.as_deref() {
        let Some(p) = parse_cleanup_progress(raw_prog) else {
            return CleanupObservation::Unavailable;
        };
        if p.operation_id.as_deref() == Some(receipt.operation_id.as_str())
            && p.attempt == Some(receipt.attempt)
            && p.plan_handle.as_deref() == Some(plan_handle)
            && p.plan_revision == Some(plan_rev)
        {
            progress_started = p.started == Some(true);
            progress_absence_verified = p.absence_verified == Some(true);
            recorded_deleted.extend(p.deleted_paths);
        }
    }

    let matches_op_started = receipt.started || progress_started;
    let matches_op_absence_verified = receipt.absence_verified || progress_absence_verified;
    let matches_op_entered = matches!(
        receipt.stage,
        CleanupReceiptStage::Entering
            | CleanupReceiptStage::Deleting
            | CleanupReceiptStage::AbsenceVerified
    );
    let Some((all_orig_present_intact, any_newly_absent, any_replaced)) =
        scan_disk_state(&execution, &evidence, &prior_deleted)
    else {
        return CleanupObservation::Unavailable;
    };

    // Only attribute files that were present when this attempt began and have recorded unlink proof.
    let deleted_here: Vec<String> = execution
        .iter()
        .filter(|f| {
            f.present
                && !prior_deleted.contains(&f.canonical_path)
                && recorded_deleted.contains(&f.canonical_path)
        })
        .map(|f| f.canonical_path.clone())
        .collect();

    if verify_host_files_absent(&evidence) == HostAbsenceProof::ProvenAbsent
        && (matches_op_started || matches_op_absence_verified || matches_op_entered)
    {
        return CleanupObservation::AllAbsent {
            deleted_paths: deleted_here,
        };
    }
    if (all_orig_present_intact && (!matches_op_started || !any_newly_absent))
        || (receipt.stage == CleanupReceiptStage::Entering
            && !matches_op_started
            && !matches_op_absence_verified
            && recorded_deleted.is_empty()
            && !any_replaced)
    {
        return CleanupObservation::NotStarted;
    }
    if matches_op_started && (any_newly_absent || any_replaced) {
        return CleanupObservation::Partial {
            deleted_paths: deleted_here,
        };
    }
    CleanupObservation::Unavailable
}

pub(super) fn reconcile_prepare_cleanup(
    state: &ApiState,
    plugin_op_id: PluginOperationId,
    attempt: i64,
) -> Option<(PluginReconciliationOutcome, Option<Value>)> {
    let op_id_str = plugin_op_id.to_string();
    let receipt = state
        .store
        .get_boost_cleanup_receipt(&op_id_str, attempt)
        .ok()?;
    let Some(receipt) = receipt else {
        return Some((PluginReconciliationOutcome::ConfirmedNoEffect, None));
    };
    if receipt.kind != CleanupReceiptKind::Prepare {
        return None;
    }
    match receipt.stage {
        CleanupReceiptStage::Prepared => {
            let result = receipt
                .result_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
            Some((PluginReconciliationOutcome::Succeeded, result))
        }
        CleanupReceiptStage::Preparing | CleanupReceiptStage::NoEffect => {
            Some((PluginReconciliationOutcome::ConfirmedNoEffect, None))
        }
        _ => None,
    }
}

pub(super) fn reconcile_delete_files_command(
    state: &ApiState,
    plugin_op_id: PluginOperationId,
    attempt: i64,
) -> Option<(PluginReconciliationOutcome, Option<Value>)> {
    let op_id_str = plugin_op_id.to_string();
    // Caller holds `try_acquire_staged_op` and rechecked the current attempt.
    // A DB read error returns None (defer); confirmed absence means execution never entered.
    let receipt = state
        .store
        .get_boost_cleanup_receipt(&op_id_str, attempt)
        .ok()?;
    let Some(receipt) = receipt else {
        return Some((PluginReconciliationOutcome::ConfirmedNoEffect, None));
    };
    reconcile_cleanup_receipt(state, &receipt, crate::job_loop::unix_now())
}

fn receipt_admission(origin: CleanupReceiptOrigin) -> CleanupAdmission {
    if origin == CleanupReceiptOrigin::Auto {
        CleanupAdmission::Automatic
    } else {
        CleanupAdmission::ManualPreview
    }
}

fn terminal_delete_receipt_outcome(
    receipt: &BoostCleanupReceiptRecord,
) -> Option<(PluginReconciliationOutcome, Option<Value>)> {
    match receipt.stage {
        CleanupReceiptStage::Settled => {
            let result = receipt
                .result_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
            Some((PluginReconciliationOutcome::Succeeded, result))
        }
        CleanupReceiptStage::Partial => Some((PluginReconciliationOutcome::Failed, None)),
        CleanupReceiptStage::NoEffect => {
            Some((PluginReconciliationOutcome::ConfirmedNoEffect, None))
        }
        _ => None,
    }
}

fn finish_not_started_receipt(
    state: &ApiState,
    receipt: &BoostCleanupReceiptRecord,
    now: i64,
) -> Option<(PluginReconciliationOutcome, Option<Value>)> {
    match state.store.finish_cleanup_no_effect(receipt, now) {
        Ok(_) => Some((PluginReconciliationOutcome::ConfirmedNoEffect, None)),
        Err(error) => {
            tracing::warn!(
                operation_id = %receipt.operation_id,
                attempt = receipt.attempt,
                %error,
                "cleanup no_effect receipt write failed; keeping operation unknown"
            );
            None
        }
    }
}

fn settle_all_absent_receipt(
    state: &ApiState,
    receipt: &BoostCleanupReceiptRecord,
    plan_handle: &str,
    plan_rev: i64,
    deleted_paths: &[String],
    now: i64,
) -> Option<(PluginReconciliationOutcome, Option<Value>)> {
    let (_, result) = state
        .store
        .settle_boost_cleanup_reconciled_with_receipt(
            plan_handle,
            plan_rev,
            now,
            &CleanupSettleReceiptInput {
                operation_id: &receipt.operation_id,
                attempt: receipt.attempt,
                origin: receipt.origin,
                admission: receipt_admission(receipt.origin),
                deleted_paths,
                paths_json: &receipt.paths_json,
                file_identities_json: receipt.file_identities_json.as_deref(),
                proof: "host-fs-verified",
            },
        )
        .ok()?;
    Some((PluginReconciliationOutcome::Succeeded, Some(result)))
}

fn record_partial_cleanup_receipt(
    state: &ApiState,
    tf: &BoostTaskFactRecord,
    receipt: &BoostCleanupReceiptRecord,
    plan_handle: &str,
    plan_rev: i64,
    deleted_paths: &[String],
    now: i64,
) -> Option<(PluginReconciliationOutcome, Option<Value>)> {
    let total = tf
        .cleanup_plan_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|v| parse_planned_file_identities(&v))
        .map_or(deleted_paths.len(), |v| v.len());
    let deleted_json = serde_json::to_string(deleted_paths).unwrap_or_else(|_| "[]".into());
    let meta = CleanupProgressMeta {
        operation_id: &receipt.operation_id,
        attempt: receipt.attempt,
        plan_handle,
        plan_revision: plan_rev,
        started: true,
        absence_verified: false,
        reconfirm_required: true,
    };
    let json = build_cleanup_progress_json("partial", &meta, deleted_paths, total);
    state
        .store
        .record_boost_cleanup_progress_with_receipt(&CleanupProgressWrite {
            operation_id: &receipt.operation_id,
            attempt: receipt.attempt,
            origin: receipt.origin,
            admission: receipt_admission(receipt.origin),
            plan_handle,
            plan_revision: plan_rev,
            stage: CleanupReceiptStage::Partial,
            started: true,
            absence_verified: false,
            progress_json: &json,
            paths_json: &receipt.paths_json,
            file_identities_json: receipt.file_identities_json.as_deref(),
            deleted_paths_json: &deleted_json,
            retained_bytes_before: receipt.retained_bytes_before,
            review_due_at: None,
            now_utc: now,
        })
        .ok()?;
    Some((PluginReconciliationOutcome::Failed, None))
}

pub(crate) fn reconcile_cleanup_receipt(
    state: &ApiState,
    receipt: &BoostCleanupReceiptRecord,
    now: i64,
) -> Option<(PluginReconciliationOutcome, Option<Value>)> {
    if receipt.kind != CleanupReceiptKind::Delete {
        return None;
    }
    if let Some(outcome) = terminal_delete_receipt_outcome(receipt) {
        return Some(outcome);
    }
    let plan_handle = receipt.plan_handle.as_deref()?;
    let plan_rev = receipt.plan_revision?;
    let tf = state
        .store
        .get_boost_task_fact(&receipt.task_fact_id)
        .ok()??;
    // Never credit another operation's `Cleaned` state or replaced plan.
    if tf.state != BoostTaskState::CleanupPlanned
        || tf.cleanup_plan_handle.as_deref() != Some(plan_handle)
        || tf.revision != plan_rev
    {
        return None;
    }
    // All filesystem checks run outside DB locks.
    match observe_cleanup_on_disk(&tf, receipt, plan_handle, plan_rev) {
        CleanupObservation::NotStarted => finish_not_started_receipt(state, receipt, now),
        CleanupObservation::AllAbsent { deleted_paths } => {
            settle_all_absent_receipt(state, receipt, plan_handle, plan_rev, &deleted_paths, now)
        }
        CleanupObservation::Partial { deleted_paths } => record_partial_cleanup_receipt(
            state,
            &tf,
            receipt,
            plan_handle,
            plan_rev,
            &deleted_paths,
            now,
        ),
        CleanupObservation::Unavailable => None,
    }
}

pub(crate) fn reconcile_auto_cleanup_receipts(state: &ApiState, now: i64) {
    let mut after: Option<(i64, String, i64)> = None;
    loop {
        let batch = match state.store.due_auto_cleanup_receipts_after(
            now,
            after.as_ref().map(|(d, o, a)| (*d, o.as_str(), *a)),
            AUTO_RECONCILE_PAGE_SIZE,
        ) {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "could not read due auto cleanup receipts");
                break;
            }
        };
        let len = batch.len();
        let next_after = batch.last().and_then(|r| {
            r.review_due_at
                .map(|d| (d, r.operation_id.clone(), r.attempt))
        });
        for rec in batch {
            let Ok(op_id) = Uuid::parse_str(&rec.operation_id) else {
                tracing::warn!(
                    operation_id = %rec.operation_id,
                    "invalid auto cleanup receipt operation_id"
                );
                let _ = state.store.defer_auto_cleanup_receipt_review(
                    &rec,
                    now.saturating_add(AUTO_CLEANUP_REVIEW_BACKOFF_SECS),
                    now,
                );
                continue;
            };
            let Some(_guard) = state.plugins.try_acquire_staged_op(op_id) else {
                continue;
            };
            let fresh = match state
                .store
                .get_boost_cleanup_receipt(&rec.operation_id, rec.attempt)
            {
                Ok(Some(r)) => r,
                Ok(None) => continue,
                Err(_) => continue,
            };
            if fresh.origin != CleanupReceiptOrigin::Auto
                || fresh.kind != CleanupReceiptKind::Delete
                || !matches!(
                    fresh.stage,
                    CleanupReceiptStage::Entering
                        | CleanupReceiptStage::Deleting
                        | CleanupReceiptStage::AbsenceVerified
                )
            {
                continue;
            }
            if reconcile_cleanup_receipt(state, &fresh, now).is_none() {
                let _ = state.store.defer_auto_cleanup_receipt_review(
                    &fresh,
                    now.saturating_add(AUTO_CLEANUP_REVIEW_BACKOFF_SECS),
                    now,
                );
            }
        }
        if len < AUTO_RECONCILE_PAGE_SIZE || next_after.is_none() || next_after == after {
            break;
        }
        after = next_after;
    }
}
