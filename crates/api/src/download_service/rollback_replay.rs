use domain::DownloaderId;
use store::{
    DownloadOperationRecord, DownloadOperationState, DownloadOwnershipState, DownloadProvenanceKind,
};

use super::super::reconcile::PreDeleteReconcileOutcome;
use super::{
    BROKEN_TASK_REJECT_REASON, FOREIGN_TASK_REJECT_REASON, ReplayRollbackResolution,
    RollbackVerifyError, client_matches_expected_endpoint, record_ownership_with_proof_cas,
};
use crate::delivery;
use crate::management::ApiState;

enum VerifyOwnershipErr {
    Retryable(String),
    Store(store::StoreError),
    AdmissionRejected(axum::response::Response),
}

fn map_cas_ownership_err(err: store::StoreError) -> VerifyOwnershipErr {
    if matches!(
        err,
        store::StoreError::Plugin(store::plugins::PluginError::Conflict)
    ) {
        VerifyOwnershipErr::Retryable("download ownership state changed concurrently; retry".into())
    } else {
        VerifyOwnershipErr::Store(err)
    }
}

#[allow(clippy::too_many_arguments)]
fn persist_verified_ownership(
    state: &ApiState,
    foreground_admission: bool,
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
) -> Result<(), VerifyOwnershipErr> {
    let run = || {
        record_ownership_with_proof_cas(
            state,
            expected_revision,
            op_row,
            dl_id,
            info_hash,
            ownership_state,
            provenance_kind,
            endpoint_override,
            session_override,
            instance_override,
            fresh_creation_proof,
        )
    };
    if foreground_admission {
        match crate::http::store_wait::with_foreground_store(state, |_| run()) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(map_cas_ownership_err(err)),
            Err(resp) => Err(VerifyOwnershipErr::AdmissionRejected(resp)),
        }
    } else {
        run().map_err(map_cas_ownership_err)
    }
}

/// Inspect whether a prior `Submitted` operation was rolled back, verifying remote state
/// outside any SQLite writer lock when a previous rollback attempt had an uncertain outcome.
pub(crate) fn resolve_replay_rollback_state(
    state: &ApiState,
    op: &DownloadOperationRecord,
) -> Result<ReplayRollbackResolution, RollbackVerifyError> {
    if op.state != DownloadOperationState::Submitted {
        return Ok(ReplayRollbackResolution::Active);
    }
    if op.downloader_retired_at.is_some() {
        return Ok(ReplayRollbackResolution::Retired);
    }
    // Exclusive per-operation in-flight gate: if the original submit/finalization/rollback
    // (or another replay verifier) is still active in this process, never confirm a task
    // that may be mid-rollback or overwrite its Unproven state concurrently.
    let Some(_claim) = state.try_claim_exclusive_download_op(op.operation_id.clone()) else {
        return Err(RollbackVerifyError::Retryable(
            "download operation is still finalizing or rolling back".into(),
        ));
    };
    let Some(dl_id) = op.downloader_id else {
        return Ok(ReplayRollbackResolution::Active);
    };
    let own = state
        .store
        .get_download_ownership(dl_id, &op.ownership_tag)
        .map_err(RollbackVerifyError::Store)?;
    let Some(own) = own else {
        return Ok(ReplayRollbackResolution::Active);
    };
    if own.operation_id != op.operation_id {
        return Ok(ReplayRollbackResolution::Active);
    }
    match own.ownership_state {
        DownloadOwnershipState::Deleted => Ok(ReplayRollbackResolution::RolledBack),
        DownloadOwnershipState::Unproven => verify_uncertain_rollback_inner(
            state, op, dl_id, &own, false,
        )
        .map_err(|err| match err {
            VerifyOwnershipErr::Retryable(msg) => RollbackVerifyError::Retryable(msg),
            VerifyOwnershipErr::Store(err) => RollbackVerifyError::Store(err),
            VerifyOwnershipErr::AdmissionRejected(_) => RollbackVerifyError::Retryable(
                "foreground write admission rejected rollback verification".into(),
            ),
        }),
        DownloadOwnershipState::Owned => Ok(ReplayRollbackResolution::Active),
        DownloadOwnershipState::Foreign => Ok(ReplayRollbackResolution::Rejected(
            FOREIGN_TASK_REJECT_REASON.into(),
        )),
        DownloadOwnershipState::Broken => Ok(ReplayRollbackResolution::Rejected(
            BROKEN_TASK_REJECT_REASON.into(),
        )),
    }
}

/// Resolve an `Unproven` rollback ownership record for a `Submitted` operation before
/// deleting its downloader config. Runs remote verification outside any SQLite writer lock
/// and applies the resulting ownership transition through foreground write admission.
pub(crate) fn verify_unproven_rollback_for_delete(
    state: &ApiState,
    op: &DownloadOperationRecord,
    dl_id: DownloaderId,
) -> PreDeleteReconcileOutcome {
    let Some(_claim) = state.try_claim_exclusive_download_op(op.operation_id.clone()) else {
        return PreDeleteReconcileOutcome::StillUncertain(
            "download operation is still finalizing or rolling back".into(),
        );
    };
    let own = match state.store.get_download_ownership(dl_id, &op.ownership_tag) {
        Ok(Some(own)) => own,
        Ok(None) => return PreDeleteReconcileOutcome::Settled,
        Err(err) => return PreDeleteReconcileOutcome::StoreError(err),
    };
    if own.operation_id != op.operation_id
        || own.ownership_state != DownloadOwnershipState::Unproven
    {
        return PreDeleteReconcileOutcome::Settled;
    }
    match verify_uncertain_rollback_inner(state, op, dl_id, &own, true) {
        Ok(_) => PreDeleteReconcileOutcome::Settled,
        Err(VerifyOwnershipErr::AdmissionRejected(resp)) => {
            PreDeleteReconcileOutcome::AdmissionRejected(resp)
        }
        Err(VerifyOwnershipErr::Store(err)) => PreDeleteReconcileOutcome::StoreError(err),
        Err(VerifyOwnershipErr::Retryable(reason)) => {
            if let Ok(Some(reloaded)) = state.store.get_download_ownership(dl_id, &op.ownership_tag)
                && (reloaded.operation_id != op.operation_id
                    || reloaded.ownership_state != DownloadOwnershipState::Unproven)
            {
                return PreDeleteReconcileOutcome::Settled;
            }
            PreDeleteReconcileOutcome::StillUncertain(reason)
        }
    }
}

enum LiveRollbackOwnership {
    Owned(Option<store::FreshCreationProof>),
    Foreign,
}

fn query_uncertain_rollback_target(
    state: &ApiState,
    op: &DownloadOperationRecord,
    dl_id: DownloaderId,
    own: &store::DownloadOwnershipRecord,
) -> Result<
    (
        std::sync::Arc<dyn downloader::Downloader>,
        downloader::ClientTaskQuery,
        Option<String>,
    ),
    VerifyOwnershipErr,
> {
    let hash = own
        .info_hash
        .as_deref()
        .or(op.info_hash.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            VerifyOwnershipErr::Retryable(
                "missing info_hash to verify uncertain rollback state".into(),
            )
        })?;
    let client = delivery::frozen_client_for_id(state, Some(dl_id))
        .map_err(|e| VerifyOwnershipErr::Retryable(e.to_string()))?;
    if !client_matches_expected_endpoint(client.as_ref(), op.endpoint_fingerprint.as_deref()) {
        return Err(VerifyOwnershipErr::Retryable(
            "downloader endpoint changed; cannot verify original task".into(),
        ));
    }
    let query = client
        .query_task_status(hash, &op.ownership_tag)
        .map_err(|e| VerifyOwnershipErr::Retryable(e.to_string()))?;
    let resolved_hash = query.info_hash.clone().or_else(|| Some(hash.to_string()));
    Ok((client, query, resolved_hash))
}

fn evaluate_live_rollback_ownership(
    client: &dyn downloader::Downloader,
    op: &DownloadOperationRecord,
    own: &store::DownloadOwnershipRecord,
    query: &downloader::ClientTaskQuery,
    eff_ep: Option<&str>,
    eff_sess: Option<&str>,
    eff_inst: Option<&str>,
) -> Result<LiveRollbackOwnership, VerifyOwnershipErr> {
    let can_prove_fresh = own.operation_id == op.operation_id
        && own.provenance_kind == DownloadProvenanceKind::CreatedFresh;
    if !client.supports_labels() {
        let actual_endpoint = client.endpoint();
        return match super::super::helpers::compare_receipt_against_live(
            eff_ep,
            eff_sess,
            eff_inst,
            actual_endpoint.as_deref(),
            query.session_id.as_deref(),
            query.task_instance_id.as_deref(),
        ) {
            super::super::helpers::LabellessEvidenceMatch::Matched(_) => {
                let proof = (can_prove_fresh)
                    .then_some((eff_ep, eff_sess, eff_inst))
                    .and_then(|(ep, sess, inst)| match (ep, sess, inst) {
                        (Some(ep), Some(sess), Some(inst)) => {
                            Some(store::FreshCreationProof::CreationReceipt {
                                endpoint: ep.to_string(),
                                session_id: sess.to_string(),
                                task_instance_id: inst.to_string(),
                            })
                        }
                        _ => None,
                    });
                Ok(LiveRollbackOwnership::Owned(proof))
            }
            super::super::helpers::LabellessEvidenceMatch::ExplicitMismatch => {
                Ok(LiveRollbackOwnership::Foreign)
            }
            super::super::helpers::LabellessEvidenceMatch::MissingOrUnverifiable => {
                Err(VerifyOwnershipErr::Retryable(
                    "labelless downloader cannot verify receipt identity during rollback replay"
                        .into(),
                ))
            }
        };
    }
    if !query.owned_by_tag {
        return Ok(LiveRollbackOwnership::Foreign);
    }
    let proof = can_prove_fresh.then(|| store::FreshCreationProof::RemoteUniqueTag {
        ownership_tag: op.ownership_tag.clone(),
    });
    Ok(LiveRollbackOwnership::Owned(proof))
}

#[allow(clippy::too_many_arguments)]
fn persist_rollback_outcome(
    state: &ApiState,
    foreground_admission: bool,
    own: &store::DownloadOwnershipRecord,
    op: &DownloadOperationRecord,
    dl_id: DownloaderId,
    resolved_hash: Option<String>,
    ownership_state: DownloadOwnershipState,
    provenance_kind: DownloadProvenanceKind,
    resolution: ReplayRollbackResolution,
) -> Result<ReplayRollbackResolution, VerifyOwnershipErr> {
    persist_verified_ownership(
        state,
        foreground_admission,
        Some(own.revision),
        op,
        dl_id,
        resolved_hash,
        ownership_state,
        provenance_kind,
        None,
        None,
        None,
        None,
    )?;
    Ok(resolution)
}

fn non_empty_opt<'a>(first: Option<&'a str>, second: Option<&'a str>) -> Option<&'a str> {
    first.or(second).map(str::trim).filter(|s| !s.is_empty())
}

fn verify_uncertain_rollback_inner(
    state: &ApiState,
    op: &DownloadOperationRecord,
    dl_id: DownloaderId,
    own: &store::DownloadOwnershipRecord,
    foreground_admission: bool,
) -> Result<ReplayRollbackResolution, VerifyOwnershipErr> {
    let (client, query, resolved_hash) = query_uncertain_rollback_target(state, op, dl_id, own)?;
    if !query.exists {
        return persist_rollback_outcome(
            state,
            foreground_admission,
            own,
            op,
            dl_id,
            resolved_hash,
            DownloadOwnershipState::Deleted,
            DownloadProvenanceKind::CreatedFresh,
            ReplayRollbackResolution::RolledBack,
        );
    }
    let eff_ep = non_empty_opt(
        own.endpoint_fingerprint.as_deref(),
        op.endpoint_fingerprint.as_deref(),
    );
    let eff_sess = non_empty_opt(own.session_id.as_deref(), op.session_id.as_deref());
    let eff_inst = non_empty_opt(
        own.task_instance_id.as_deref(),
        op.task_instance_id.as_deref(),
    );
    let fresh_proof = match evaluate_live_rollback_ownership(
        client.as_ref(),
        op,
        own,
        &query,
        eff_ep,
        eff_sess,
        eff_inst,
    )? {
        LiveRollbackOwnership::Foreign => {
            return persist_rollback_outcome(
                state,
                foreground_admission,
                own,
                op,
                dl_id,
                resolved_hash,
                DownloadOwnershipState::Foreign,
                DownloadProvenanceKind::ExistingForeign,
                ReplayRollbackResolution::Rejected(FOREIGN_TASK_REJECT_REASON.into()),
            );
        }
        LiveRollbackOwnership::Owned(proof) => proof,
    };
    if query.broken {
        return persist_rollback_outcome(
            state,
            foreground_admission,
            own,
            op,
            dl_id,
            resolved_hash,
            DownloadOwnershipState::Broken,
            DownloadProvenanceKind::BrokenExisting,
            ReplayRollbackResolution::Rejected(BROKEN_TASK_REJECT_REASON.into()),
        );
    }
    let provenance = if fresh_proof.is_some() {
        DownloadProvenanceKind::CreatedFresh
    } else {
        DownloadProvenanceKind::ReconciledOperation
    };
    persist_verified_ownership(
        state,
        foreground_admission,
        Some(own.revision),
        op,
        dl_id,
        resolved_hash,
        DownloadOwnershipState::Owned,
        provenance,
        eff_ep.map(str::to_string),
        eff_sess.map(str::to_string),
        eff_inst.map(str::to_string),
        fresh_proof,
    )?;
    Ok(ReplayRollbackResolution::Active)
}
