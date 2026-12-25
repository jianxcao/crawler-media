use store::plugins::PluginError;
use store::{DownloadOperationState, StoreError};

use super::super::plugin_command_delete::{
    DeleteObservation, has_pending_delete_intent, observe_pending_delete,
};
use super::super::task_delete_boost::{parse_delete_intent, settle_deleted_boost_fact_from_intent};
use super::{ReconcileOpOutcome, reconcile_operation_detailed};
use crate::delivery;
use crate::management::ApiState;

pub(crate) enum PreDeleteReconcileOutcome {
    Settled,
    StillUncertain(String),
    StoreError(StoreError),
    AdmissionRejected(axum::response::Response),
}

/// Paginate and reconcile every persisted `Submitting` and `Unknown` operation
/// (as well as any `Submitted` operation whose rollback ownership is still `Unproven`)
/// targeting `dl_id` against the live downloader before deleting its config.
///
/// Fails closed if any candidate list read, ownership lookup, remote verification,
/// or settlement write remains uncertain so `delete_downloader` never marks a
/// remotely accepted torrent as `Failed/downloader_deleted` or retires an unproven rollback.
pub(crate) fn reconcile_submitting_operations_for_downloader(
    state: &ApiState,
    dl_id: domain::DownloaderId,
    now: i64,
) -> PreDeleteReconcileOutcome {
    if let Err(resp) = state
        .require_writable()
        .and_then(|_| state.require_write_admitted())
    {
        return PreDeleteReconcileOutcome::AdmissionRejected(resp);
    }
    for target_state in [
        DownloadOperationState::Submitting,
        DownloadOperationState::Unknown,
    ] {
        let mut after: Option<String> = None;
        loop {
            let page = match state.store.list_pre_delete_operations_by_state(
                dl_id,
                target_state,
                after.as_deref(),
                Some(64),
            ) {
                Ok(page) => page,
                Err(err) => {
                    tracing::warn!(
                        downloader_id = %dl_id,
                        state = ?target_state,
                        error = %err,
                        "failed to list unresolved operations before downloader deletion"
                    );
                    return PreDeleteReconcileOutcome::StoreError(err);
                }
            };
            let next = page.next_cursor.clone();
            for op in page.items {
                if op.state != target_state {
                    continue;
                }
                if state.is_download_op_in_flight(&op.operation_id) {
                    return PreDeleteReconcileOutcome::StillUncertain(
                        "download operation is still in flight".into(),
                    );
                }
                match reconcile_operation_detailed(state, &op, now, true) {
                    ReconcileOpOutcome::Settled(_) => {}
                    ReconcileOpOutcome::AdmissionRejected(resp) => {
                        return PreDeleteReconcileOutcome::AdmissionRejected(resp);
                    }
                    ReconcileOpOutcome::StillUncertain(reason) => {
                        tracing::warn!(
                            operation_id = %op.operation_id,
                            downloader_id = %dl_id,
                            state = ?op.state,
                            %reason,
                            "unresolved download operation could not be settled before downloader deletion"
                        );
                        return PreDeleteReconcileOutcome::StillUncertain(reason);
                    }
                    ReconcileOpOutcome::StoreError(err) => {
                        tracing::warn!(
                            operation_id = %op.operation_id,
                            downloader_id = %dl_id,
                            state = ?op.state,
                            error = %err,
                            "store error while settling download operation before downloader deletion"
                        );
                        return PreDeleteReconcileOutcome::StoreError(err);
                    }
                }
            }
            if next.is_none() || next == after {
                break;
            }
            after = next;
        }
    }
    match settle_unproven_rollbacks_for_downloader(state, dl_id) {
        PreDeleteReconcileOutcome::Settled => {}
        other => return other,
    }
    settle_unsettled_boost_deletes_for_downloader(state, dl_id, now)
}

fn settle_unproven_rollbacks_for_downloader(
    state: &ApiState,
    dl_id: domain::DownloaderId,
) -> PreDeleteReconcileOutcome {
    let mut after: Option<String> = None;
    loop {
        // Each batch acquires and releases its Subscribe reader lease inside Store
        // before any remote downloader RPC or foreground write runs below.
        let page = match state
            .store
            .list_unproven_submitted_operations_for_downloader(dl_id, after.as_deref(), Some(64))
        {
            Ok(page) => page,
            Err(err) => {
                tracing::warn!(
                    downloader_id = %dl_id,
                    error = %err,
                    "failed to list unproven rollback candidates before downloader deletion"
                );
                return PreDeleteReconcileOutcome::StoreError(err);
            }
        };
        let next = page.next_cursor.clone();
        for op in page.items {
            if op.state != DownloadOperationState::Submitted || op.downloader_retired_at.is_some() {
                continue;
            }
            match super::super::rollback::verify_unproven_rollback_for_delete(state, &op, dl_id) {
                PreDeleteReconcileOutcome::Settled => {}
                other => return other,
            }
        }
        if next.is_none() || next == after {
            break;
        }
        after = next;
    }
    PreDeleteReconcileOutcome::Settled
}

/// Settle every unsettled boost delete intent (`pending` or `awaiting_file_removal`)
/// for `dl_id` before removing its downloader config.
///
/// Releases the Subscribe reader before querying the remote downloader and re-reads
/// each settled row so unverifiable remotes, still-present files, or concurrent
/// revision changes fail closed with `StillUncertain` (retryable 503).
fn settle_unsettled_boost_deletes_for_downloader(
    state: &ApiState,
    dl_id: domain::DownloaderId,
    now: i64,
) -> PreDeleteReconcileOutcome {
    let candidates = match state.store.list_unsettled_boost_deletes(dl_id) {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(
                downloader_id = %dl_id,
                error = %err,
                "failed to list unsettled boost delete intents before downloader deletion"
            );
            return PreDeleteReconcileOutcome::StoreError(err);
        }
    };
    if candidates.is_empty() {
        return PreDeleteReconcileOutcome::Settled;
    }
    let client =
        match delivery::frozen_client_for_store_id(&state.store, &state.downloader, Some(dl_id)) {
            Ok(client) => client,
            Err(err) => {
                return PreDeleteReconcileOutcome::StillUncertain(format!(
                    "downloader client unavailable to verify unsettled boost delete: {err}"
                ));
            }
        };
    let snaps = client.task_snapshots().ok();
    for tf in candidates {
        if let Err(resp) = state
            .require_writable()
            .and_then(|_| state.require_write_admitted())
        {
            return PreDeleteReconcileOutcome::AdmissionRejected(resp);
        }
        let Some((meta, intent)) = parse_delete_intent(&tf) else {
            return PreDeleteReconcileOutcome::StillUncertain(
                "unparseable delete intent on unsettled boost task".into(),
            );
        };
        let own = match state
            .store
            .get_download_ownership(tf.downloader_id, &tf.ownership_tag)
        {
            Ok(own) => own,
            Err(err) => {
                return PreDeleteReconcileOutcome::StillUncertain(format!(
                    "failed to read ownership for unsettled boost delete: {err}"
                ));
            }
        };
        match observe_pending_delete(
            client.as_ref(),
            &tf,
            own.as_ref(),
            &intent,
            snaps.as_deref(),
        ) {
            DeleteObservation::Absent => {}
            DeleteObservation::Present => {
                return PreDeleteReconcileOutcome::StillUncertain(
                    "remote torrent for unsettled boost delete still exists".into(),
                );
            }
            DeleteObservation::Uncertain => {
                return PreDeleteReconcileOutcome::StillUncertain(
                    "unable to confirm absence of unsettled boost delete".into(),
                );
            }
        }
        let eff_delete_files = intent.delete_files;
        match crate::http::store_wait::with_foreground_store(state, |store| {
            settle_deleted_boost_fact_from_intent(store, &tf, meta, intent, eff_delete_files, now)
        }) {
            Ok(Ok(_)) => {}
            Ok(Err(StoreError::Plugin(PluginError::Conflict))) => {
                return PreDeleteReconcileOutcome::StillUncertain(
                    "boost task fact revision changed while settling delete intent".into(),
                );
            }
            Ok(Err(err)) => return PreDeleteReconcileOutcome::StoreError(err),
            Err(resp) => return PreDeleteReconcileOutcome::AdmissionRejected(resp),
        }
        match state.store.get_boost_task_fact(&tf.task_fact_id) {
            Ok(Some(latest)) if has_pending_delete_intent(&latest) => {
                return PreDeleteReconcileOutcome::StillUncertain(
                    "boost task delete intent is still awaiting host file verification".into(),
                );
            }
            Ok(_) => {}
            Err(err) => return PreDeleteReconcileOutcome::StoreError(err),
        }
    }
    PreDeleteReconcileOutcome::Settled
}
