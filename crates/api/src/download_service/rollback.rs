//! Shared rollback and replay verification for untracked downloader deliveries.
use std::sync::Arc;

use domain::{DownloaderId, PluginOperationId, Torrent};
use downloader::{Downloader, DownloaderError};
use store::{
    DownloadOperationRecord, DownloadOwnershipState, DownloadProvenanceKind,
    RecordDownloadOwnershipInput, StoreError,
};

use crate::delivery;
use crate::management::ApiState;

#[path = "rollback_replay.rs"]
mod replay;

pub(crate) use replay::{resolve_replay_rollback_state, verify_unproven_rollback_for_delete};

const FOREIGN_TASK_REJECT_REASON: &str = "foreign task with same info_hash exists on downloader";
const BROKEN_TASK_REJECT_REASON: &str = "existing owned task is broken on downloader";

/// In-process handle to the concrete downloader connection that accepted a submission,
/// allowing post-submit rollback to verify and remove the exact remote task even if the
/// default downloader route changes afterwards.
#[derive(Clone)]
pub(crate) struct DeliveryRollbackContext {
    pub(crate) client: Arc<dyn Downloader>,
    pub(crate) operation_id: PluginOperationId,
    pub(crate) downloader_id: DownloaderId,
    pub(crate) info_hash: String,
    pub(crate) ownership_tag: String,
    pub(crate) endpoint_fingerprint: Option<String>,
    pub(crate) task_instance_id: Option<String>,
    pub(crate) session_id: Option<String>,
}

impl DeliveryRollbackContext {
    pub(crate) fn from_outcome(
        outcome: &downloader::DownloadOutcome,
        client: Arc<dyn Downloader>,
        downloader_id: DownloaderId,
        ownership_tag: &str,
        endpoint_fingerprint: Option<String>,
        creation_receipt: Option<downloader::CreationReceipt>,
    ) -> Option<Self> {
        let downloader::DownloadOutcome::Submitted {
            operation_id,
            info_hash: Some(hash),
            already_owned: false,
            ..
        } = outcome
        else {
            return None;
        };
        let task_instance_id = creation_receipt
            .as_ref()
            .and_then(|r| r.task_instance_id.clone())
            .or_else(|| client.submitted_task_instance_id(hash, ownership_tag));
        let session_id = creation_receipt.as_ref().and_then(|r| r.session_id.clone());
        let endpoint_fingerprint = creation_receipt
            .and_then(|r| r.endpoint)
            .or(endpoint_fingerprint);
        Some(Self {
            client,
            operation_id: *operation_id,
            downloader_id,
            info_hash: hash.clone(),
            ownership_tag: ownership_tag.to_string(),
            endpoint_fingerprint,
            task_instance_id,
            session_id,
        })
    }
}

pub(crate) fn client_matches_expected_endpoint(
    client: &dyn Downloader,
    expected: Option<&str>,
) -> bool {
    let Some(expected) = expected.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    client
        .endpoint()
        .as_deref()
        .map(str::trim)
        .is_some_and(|actual| actual == expected)
}

pub(crate) enum ReplayRollbackResolution {
    /// Confirmed absent/deleted on downloader; skip this operation and allocate the next attempt.
    RolledBack,
    /// Operation was not rolled back or remote task is still present and owned; reuse it.
    Active,
    /// Target downloader config was retired after submission; replay historical result
    /// without resubmitting or reconstructing active pending rows.
    Retired,
    /// Remote task exists but is foreign or broken.
    Rejected(String),
}

pub(crate) enum RollbackVerifyError {
    /// Downloader is temporarily unreachable or cannot be queried; caller should retry.
    Retryable(String),
    /// SQLite read/write error while checking or updating ownership.
    Store(StoreError),
}

#[allow(clippy::too_many_arguments)]
fn record_ownership_with_proof_cas(
    state: &ApiState,
    expected_revision: Option<i64>,
    op_row: &DownloadOperationRecord,
    dl_id: DownloaderId,
    info_hash: Option<String>,
    ownership_state: DownloadOwnershipState,
    provenance_kind: DownloadProvenanceKind,
    endpoint_override: Option<String>,
    session_override: Option<String>,
    instance_override: Option<String>,
    fresh_creation_proof: Option<store::FreshCreationProof>,
) -> Result<(), StoreError> {
    let input = RecordDownloadOwnershipInput {
        downloader_id: dl_id,
        ownership_tag: op_row.ownership_tag.clone(),
        info_hash: info_hash.clone().or_else(|| op_row.info_hash.clone()),
        operation_id: op_row.operation_id.clone(),
        subscribe_id: op_row.subscribe_id,
        plugin_id: op_row.plugin_id.clone(),
        subject: op_row.subject.clone(),
        site_id: op_row.site_id,
        enclosure: op_row.enclosure.clone(),
        ownership_state,
        provenance_kind,
        verified_bytes: op_row.verified_bytes,
        bytes_digest: op_row.bytes_digest.clone(),
        endpoint_fingerprint: endpoint_override.or_else(|| op_row.endpoint_fingerprint.clone()),
        session_id: session_override.or_else(|| op_row.session_id.clone()),
        task_instance_id: instance_override.or_else(|| op_row.task_instance_id.clone()),
        fresh_creation_proof,
        now_utc: crate::job_loop::unix_now(),
    };
    let effective_hash = input.info_hash.clone();
    let res = match expected_revision {
        Some(rev) => state
            .store
            .compare_and_record_download_ownership(rev, &input),
        None => state.store.record_download_ownership(&input),
    };
    res.inspect_err(|error| {
        tracing::error!(
            %error,
            operation_id = %op_row.operation_id,
            downloader_id = %dl_id,
            info_hash = ?effective_hash,
            state = ?ownership_state,
            expected_revision = ?expected_revision,
            "Failed to persist download ownership state during rollback handling"
        );
    })?;
    Ok(())
}

fn load_operation_for_rollback(
    state: &ApiState,
    operation_id: Option<PluginOperationId>,
    dl_id: Option<DownloaderId>,
    info_hash: Option<&str>,
    context: &str,
) -> Result<Option<DownloadOperationRecord>, StoreError> {
    let Some(op_id) = operation_id else {
        return Ok(None);
    };
    state
        .store
        .get_download_operation(&op_id.to_string())
        .inspect_err(|error| {
            tracing::error!(
                %error,
                operation_id = %op_id,
                downloader_id = ?dl_id,
                info_hash = ?info_hash,
                context,
                "Failed to load download operation for rollback"
            );
        })
}

fn classify_rollback_ownership_update(
    outcome: &RemoteDeleteOutcome,
    ownership_tag: &str,
    receipt_ep: Option<&str>,
    receipt_sess: Option<&str>,
    receipt_inst: Option<&str>,
) -> (
    DownloadOwnershipState,
    DownloadProvenanceKind,
    Option<store::FreshCreationProof>,
) {
    fn trim(v: Option<&str>) -> Option<&str> {
        v.map(str::trim).filter(|s| !s.is_empty())
    }
    match outcome {
        RemoteDeleteOutcome::ConfirmedAbsent => (
            DownloadOwnershipState::Deleted,
            DownloadProvenanceKind::CreatedFresh,
            None,
        ),
        RemoteDeleteOutcome::StillOwned => {
            let proof = match (trim(receipt_ep), trim(receipt_sess), trim(receipt_inst)) {
                (Some(ep), Some(sess), Some(inst)) => store::FreshCreationProof::CreationReceipt {
                    endpoint: ep.to_string(),
                    session_id: sess.to_string(),
                    task_instance_id: inst.to_string(),
                },
                _ => store::FreshCreationProof::RemoteUniqueTag {
                    ownership_tag: ownership_tag.to_string(),
                },
            };
            (
                DownloadOwnershipState::Owned,
                DownloadProvenanceKind::CreatedFresh,
                Some(proof),
            )
        }
        RemoteDeleteOutcome::Foreign => (
            DownloadOwnershipState::Foreign,
            DownloadProvenanceKind::ExistingForeign,
            None,
        ),
        RemoteDeleteOutcome::Broken => (
            DownloadOwnershipState::Broken,
            DownloadProvenanceKind::BrokenExisting,
            None,
        ),
        RemoteDeleteOutcome::Uncertain => (
            DownloadOwnershipState::Unproven,
            DownloadProvenanceKind::CreatedFresh,
            None,
        ),
    }
}

/// Roll back a newly submitted downloader task when post-submit persistence or fencing fails.
///
/// Before issuing any remote delete, persists an `Unproven` rollback-intent ownership record
/// (with endpoint/session/instance receipt evidence) in a short SQLite transaction so a crash
/// after remote deletion still forces remote verification on replay. Downloader network calls
/// always execute outside any SQLite writer transaction.
pub(crate) fn rollback_untracked_delivery(
    state: &ApiState,
    receipt: Option<&DeliveryRollbackContext>,
    operation_id: Option<PluginOperationId>,
    dl_id: Option<DownloaderId>,
    torrent: &Torrent,
    info_hash: Option<&str>,
    context: &str,
) {
    let effective_op_id = receipt.map(|r| r.operation_id).or(operation_id);
    let _rb_in_flight = effective_op_id.map(|id| state.enter_download_op_in_flight(id.to_string()));
    let fallback_dl_id = receipt.map(|r| r.downloader_id).or(dl_id);
    let initial_hash = receipt
        .map(|r| r.info_hash.as_str())
        .or(info_hash)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(barrier) = state.rollback_before_stage_barrier.as_ref() {
        barrier();
    }
    let stage_res =
        state
            .store
            .stage_untracked_delivery_rollback_intent(&store::StageRollbackIntentInput {
                operation_id: effective_op_id.map(|id| id.to_string()),
                fallback_downloader_id: fallback_dl_id,
                info_hash: initial_hash.clone(),
                endpoint_fingerprint: receipt.and_then(|r| r.endpoint_fingerprint.clone()),
                session_id: receipt.and_then(|r| r.session_id.clone()),
                task_instance_id: receipt.and_then(|r| r.task_instance_id.clone()),
                now_utc: crate::job_loop::unix_now(),
            });
    let (mut op_row, mut rec_dl_id, staged_revision) = match stage_res {
        // Reused task owned by an earlier operation: preserve it and skip remote delete.
        Ok(store::StageRollbackIntentOutcome::SkipOwnedByOtherOp) => return,
        Ok(store::StageRollbackIntentOutcome::Staged {
            operation,
            downloader_id,
            staged_revision,
        }) => (Some(*operation), Some(downloader_id), Some(staged_revision)),
        Ok(store::StageRollbackIntentOutcome::NoOperation) => (None, fallback_dl_id, None),
        Err(error) => {
            tracing::error!(
                %error,
                operation_id = ?effective_op_id,
                downloader_id = ?fallback_dl_id,
                context,
                "Skipping remote rollback delete because rollback intent persistence failed"
            );
            return;
        }
    };
    let mut effective_hash =
        initial_hash.or_else(|| op_row.as_ref().and_then(|r| r.info_hash.clone()));
    let receipt_ep = receipt
        .and_then(|r| r.endpoint_fingerprint.clone())
        .or_else(|| op_row.as_ref().and_then(|r| r.endpoint_fingerprint.clone()));
    let receipt_sess = receipt
        .and_then(|r| r.session_id.clone())
        .or_else(|| op_row.as_ref().and_then(|r| r.session_id.clone()));
    let receipt_inst = receipt
        .and_then(|r| r.task_instance_id.clone())
        .or_else(|| op_row.as_ref().and_then(|r| r.task_instance_id.clone()));
    let outcome = attempt_remote_delete(
        state,
        receipt,
        rec_dl_id,
        op_row.as_ref(),
        torrent,
        effective_hash.as_deref(),
        context,
    );
    if op_row.is_none() {
        op_row =
            load_operation_for_rollback(state, effective_op_id, fallback_dl_id, info_hash, context)
                .ok()
                .flatten();
        rec_dl_id = op_row
            .as_ref()
            .and_then(|r| r.downloader_id)
            .or(fallback_dl_id);
        effective_hash =
            effective_hash.or_else(|| op_row.as_ref().and_then(|r| r.info_hash.clone()));
    }
    let (Some(op_row), Some(rec_dl_id)) = (op_row, rec_dl_id) else {
        return;
    };
    let (next_state, provenance, fresh_proof) = classify_rollback_ownership_update(
        &outcome,
        &op_row.ownership_tag,
        receipt_ep.as_deref(),
        receipt_sess.as_deref(),
        receipt_inst.as_deref(),
    );
    let _ = record_ownership_with_proof_cas(
        state,
        staged_revision,
        &op_row,
        rec_dl_id,
        effective_hash,
        next_state,
        provenance,
        receipt_ep,
        receipt_sess,
        receipt_inst,
        fresh_proof,
    );
}

enum RemoteDeleteOutcome {
    ConfirmedAbsent,
    StillOwned,
    Foreign,
    Broken,
    Uncertain,
}

fn session_matches(expected: Option<&str>, actual: Option<&str>) -> bool {
    let e = expected.map(str::trim).filter(|s| !s.is_empty());
    let a = actual.map(str::trim).filter(|s| !s.is_empty());
    match (e, a) {
        (Some(e), Some(a)) => e == a,
        (None, None) => true,
        _ => false,
    }
}

fn classify_task_query(
    client: &dyn Downloader,
    query: &downloader::ClientTaskQuery,
    expected_instance_id: Option<&str>,
    expected_session_id: Option<&str>,
) -> RemoteDeleteOutcome {
    if !query.exists {
        return RemoteDeleteOutcome::ConfirmedAbsent;
    }
    if client.supports_labels() {
        if !query.owned_by_tag {
            RemoteDeleteOutcome::Foreign
        } else if query.broken {
            RemoteDeleteOutcome::Broken
        } else {
            RemoteDeleteOutcome::StillOwned
        }
    } else {
        if !session_matches(expected_session_id, query.session_id.as_deref()) {
            return RemoteDeleteOutcome::Uncertain;
        }
        match (
            expected_instance_id
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            query
                .task_instance_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        ) {
            (Some(expected), Some(actual)) if actual == expected => {
                if query.broken {
                    RemoteDeleteOutcome::Broken
                } else {
                    RemoteDeleteOutcome::StillOwned
                }
            }
            (Some(_), Some(_)) => RemoteDeleteOutcome::Foreign,
            _ => RemoteDeleteOutcome::Uncertain,
        }
    }
}

enum PreDeleteOwnership {
    ConfirmedOwned,
    ConfirmedOwnedInstance {
        instance_id: String,
        session_id: Option<String>,
    },
    FallbackRemoveOwnedOnly,
    Stop(RemoteDeleteOutcome),
}

#[allow(clippy::too_many_arguments)]
fn verify_labelless_ownership_before_delete(
    client: &dyn Downloader,
    hash: Option<&str>,
    ownership_tag: Option<&str>,
    expected_instance_id: Option<&str>,
    expected_session_id: Option<&str>,
    op_id: Option<&str>,
    dl_id: Option<DownloaderId>,
    context: &str,
) -> PreDeleteOwnership {
    let Some(hash) = hash else {
        return PreDeleteOwnership::Stop(RemoteDeleteOutcome::Uncertain);
    };
    let query = match client.query_task_status(hash, ownership_tag.unwrap_or("")) {
        Ok(q) => q,
        Err(error) => {
            tracing::warn!(
                %error,
                operation_id = ?op_id,
                downloader_id = ?dl_id,
                info_hash = %hash,
                context,
                "Could not query labelless downloader before rollback delete"
            );
            return PreDeleteOwnership::Stop(RemoteDeleteOutcome::Uncertain);
        }
    };
    if !query.exists {
        return PreDeleteOwnership::Stop(RemoteDeleteOutcome::ConfirmedAbsent);
    }
    if !session_matches(expected_session_id, query.session_id.as_deref()) {
        tracing::warn!(
            operation_id = ?op_id,
            downloader_id = ?dl_id,
            info_hash = %hash,
            expected_session_id = ?expected_session_id,
            actual_session_id = ?query.session_id,
            context,
            "Refusing labelless rollback delete because daemon session changed"
        );
        return PreDeleteOwnership::Stop(RemoteDeleteOutcome::Uncertain);
    }
    let expected = expected_instance_id
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let actual = query
        .task_instance_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match (expected, actual) {
        (Some(exp), Some(act)) if exp == act => PreDeleteOwnership::ConfirmedOwnedInstance {
            instance_id: exp.to_string(),
            session_id: query.session_id,
        },
        (Some(exp), Some(act)) => {
            tracing::warn!(
                operation_id = ?op_id,
                downloader_id = ?dl_id,
                info_hash = %hash,
                expected_instance_id = %exp,
                actual_instance_id = %act,
                context,
                "Refusing labelless rollback delete because remote task instance ID changed"
            );
            PreDeleteOwnership::Stop(RemoteDeleteOutcome::Foreign)
        }
        _ => {
            tracing::warn!(
                operation_id = ?op_id,
                downloader_id = ?dl_id,
                info_hash = %hash,
                context,
                "Refusing labelless rollback delete without verifiable task instance identity"
            );
            PreDeleteOwnership::Stop(RemoteDeleteOutcome::Uncertain)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn verify_ownership_before_delete(
    client: &dyn Downloader,
    hash: Option<&str>,
    ownership_tag: Option<&str>,
    expected_instance_id: Option<&str>,
    expected_session_id: Option<&str>,
    op_id: Option<&str>,
    dl_id: Option<DownloaderId>,
    context: &str,
) -> PreDeleteOwnership {
    if !client.supports_labels() {
        return verify_labelless_ownership_before_delete(
            client,
            hash,
            ownership_tag,
            expected_instance_id,
            expected_session_id,
            op_id,
            dl_id,
            context,
        );
    }
    let (Some(hash), Some(tag)) = (hash, ownership_tag) else {
        tracing::warn!(
            operation_id = ?op_id,
            downloader_id = ?dl_id,
            context,
            "Cannot verify task ownership before rollback delete; preserving recoverable state"
        );
        return PreDeleteOwnership::Stop(RemoteDeleteOutcome::Uncertain);
    };
    match client.query_task_status(hash, tag) {
        Ok(query) if !query.exists => {
            PreDeleteOwnership::Stop(RemoteDeleteOutcome::ConfirmedAbsent)
        }
        Ok(query) if !query.owned_by_tag => {
            tracing::warn!(
                operation_id = ?op_id,
                downloader_id = ?dl_id,
                info_hash = %hash,
                context,
                "Refusing rollback delete because remote task no longer matches operation ownership tag"
            );
            PreDeleteOwnership::Stop(RemoteDeleteOutcome::Foreign)
        }
        Ok(query) => {
            if let Some(instance_id) = query
                .task_instance_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                PreDeleteOwnership::ConfirmedOwnedInstance {
                    instance_id: instance_id.to_string(),
                    session_id: query.session_id,
                }
            } else {
                PreDeleteOwnership::ConfirmedOwned
            }
        }
        Err(DownloaderError::Message(ref msg)) if msg == "query_task_status unsupported" => {
            PreDeleteOwnership::FallbackRemoveOwnedOnly
        }
        Err(error) => {
            tracing::warn!(
                %error,
                operation_id = ?op_id,
                downloader_id = ?dl_id,
                info_hash = %hash,
                context,
                "Could not verify remote task ownership before rollback delete"
            );
            PreDeleteOwnership::Stop(RemoteDeleteOutcome::Uncertain)
        }
    }
}

fn resolve_rollback_client(
    state: &ApiState,
    receipt: Option<&DeliveryRollbackContext>,
    dl_id: Option<DownloaderId>,
    op_row: Option<&DownloadOperationRecord>,
    torrent: &Torrent,
    effective_hash: Option<&str>,
    context: &str,
) -> Option<Arc<dyn Downloader>> {
    let expected_endpoint = receipt
        .and_then(|r| r.endpoint_fingerprint.as_deref())
        .or_else(|| op_row.and_then(|r| r.endpoint_fingerprint.as_deref()));
    let client = match receipt {
        Some(r) => r.client.clone(),
        None => match delivery::frozen_client_for_id(state, dl_id) {
            Ok(client) => client,
            Err(error) => {
                tracing::error!(
                    %error,
                    operation_id = ?op_row.map(|r| &r.operation_id),
                    downloader_id = ?dl_id,
                    info_hash = ?effective_hash,
                    torrent = %torrent.title,
                    context,
                    "Downloader unavailable while rolling back untracked delivery"
                );
                return None;
            }
        },
    };
    if !client_matches_expected_endpoint(client.as_ref(), expected_endpoint) {
        tracing::warn!(
            operation_id = ?op_row.map(|r| &r.operation_id),
            downloader_id = ?dl_id,
            expected_endpoint = ?expected_endpoint,
            actual_endpoint = ?client.endpoint(),
            info_hash = ?effective_hash,
            context,
            "Refusing rollback delete because downloader endpoint no longer matches submission target"
        );
        return None;
    }
    Some(client)
}

fn attempt_remote_delete(
    state: &ApiState,
    receipt: Option<&DeliveryRollbackContext>,
    dl_id: Option<DownloaderId>,
    op_row: Option<&DownloadOperationRecord>,
    torrent: &Torrent,
    effective_hash: Option<&str>,
    context: &str,
) -> RemoteDeleteOutcome {
    let Some(client) = resolve_rollback_client(
        state,
        receipt,
        dl_id,
        op_row,
        torrent,
        effective_hash,
        context,
    ) else {
        return RemoteDeleteOutcome::Uncertain;
    };
    let ownership_tag = receipt
        .map(|r| r.ownership_tag.as_str())
        .or_else(|| op_row.map(|r| r.ownership_tag.as_str()));
    let op_id_owned = receipt
        .map(|r| r.operation_id.to_string())
        .or_else(|| op_row.map(|r| r.operation_id.clone()));
    let expected_instance_id = receipt
        .and_then(|r| r.task_instance_id.as_deref())
        .or_else(|| op_row.and_then(|r| r.task_instance_id.as_deref()));
    let expected_session_id = receipt
        .and_then(|r| r.session_id.as_deref())
        .or_else(|| op_row.and_then(|r| r.session_id.as_deref()));
    let pre_delete = verify_ownership_before_delete(
        client.as_ref(),
        effective_hash,
        ownership_tag,
        expected_instance_id,
        expected_session_id,
        op_id_owned.as_deref(),
        dl_id,
        context,
    );
    let del_res = match pre_delete {
        PreDeleteOwnership::Stop(early) => return early,
        PreDeleteOwnership::FallbackRemoveOwnedOnly => client.remove_owned(torrent, false),
        PreDeleteOwnership::ConfirmedOwnedInstance {
            instance_id,
            session_id,
        } => match effective_hash {
            Some(hash) => {
                client.delete_task_instance(hash, &instance_id, session_id.as_deref(), false)
            }
            None => Err(DownloaderError::Message(
                "missing info_hash for instance-bound delete".into(),
            )),
        },
        PreDeleteOwnership::ConfirmedOwned => match effective_hash {
            Some(hash) => match client.delete_task(hash, false) {
                Err(DownloaderError::Message(ref m)) if m == "delete_task not supported" => {
                    client.remove_owned(torrent, false)
                }
                other => other,
            },
            None => client.remove_owned(torrent, false),
        },
    };
    if del_res.is_ok() {
        return RemoteDeleteOutcome::ConfirmedAbsent;
    }
    if let Err(error) = del_res {
        tracing::error!(
            %error,
            operation_id = ?op_id_owned,
            downloader_id = ?dl_id,
            info_hash = ?effective_hash,
            torrent = %torrent.title,
            context,
            "Failed to delete remote task during untracked delivery rollback"
        );
    }
    let (Some(hash), Some(tag)) = (effective_hash, ownership_tag) else {
        return RemoteDeleteOutcome::Uncertain;
    };
    match client.query_task_status(hash, tag) {
        Ok(query) => classify_task_query(
            client.as_ref(),
            &query,
            expected_instance_id,
            expected_session_id,
        ),
        Err(error) => {
            tracing::warn!(
                %error,
                operation_id = ?op_id_owned,
                downloader_id = ?dl_id,
                info_hash = %hash,
                context,
                "Could not verify remote task state after rollback delete failure"
            );
            RemoteDeleteOutcome::Uncertain
        }
    }
}
