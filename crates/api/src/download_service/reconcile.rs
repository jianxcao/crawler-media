use downloader::{ClientTaskQuery, DownloaderError};
use store::{
    DownloadOperationRecord, DownloadOperationState, DownloadOwnershipRecord,
    DownloadOwnershipState, DownloadProvenanceKind, ReconcileDownloadOperationInput,
    RecordDownloadOwnershipInput,
};

use super::helpers::resolve_active_subscribe_defer;
use crate::delivery;
use crate::management::ApiState;

#[path = "reconcile_classify.rs"]
mod classify;
#[path = "reconcile_pre_delete.rs"]
mod pre_delete;
#[path = "reconcile_steps.rs"]
mod steps;

use classify::{ReconcileClassification, classify_reconciled_outcome};

pub(crate) use pre_delete::{
    PreDeleteReconcileOutcome, reconcile_submitting_operations_for_downloader,
};
pub(super) use steps::display_title_from_enclosure;
use steps::{
    build_reconciled_boost_task_fact, complete_pending_start_if_needed, publish_unknown_reconciled,
    repair_missing_labels_before_classify, verified_fresh_creation_proof,
};

pub(super) enum ReconcileOpOutcome {
    Settled(Box<DownloadOperationRecord>),
    StillUncertain(String),
    StoreError(store::StoreError),
    AdmissionRejected(axum::response::Response),
}

fn run_reconcile_write<T>(
    state: &ApiState,
    foreground_admission: bool,
    work: impl FnOnce(&store::Store) -> T,
) -> Result<T, axum::response::Response> {
    if foreground_admission {
        crate::http::store_wait::with_foreground_store(state, work)
    } else {
        Ok(work(&state.store))
    }
}

pub(super) fn is_settled_terminal_state(state: DownloadOperationState) -> bool {
    matches!(
        state,
        DownloadOperationState::Submitted
            | DownloadOperationState::Rejected
            | DownloadOperationState::Failed
            | DownloadOperationState::Deferred
    )
}

/// Writable startup recovery for pre-send operations and unclaimed placeholders.
/// Never reclaims operations held in-flight by this process, and leaves
/// `Submitting` / `Unknown` for downloader reconciliation.
pub(crate) fn reclaim_startup_orphaned_intents(
    state: &ApiState,
    now: i64,
) -> Result<usize, String> {
    let mut reclaimed = 0usize;
    let mut after: Option<String> = None;
    loop {
        let page = state
            .store
            .list_unresolved_download_operations(after.as_deref(), Some(64))
            .map_err(|e| e.to_string())?;
        let next = page.next_cursor.clone();
        for op in page.items {
            if op.state == DownloadOperationState::Intent
                && !state.is_download_op_in_flight(&op.operation_id)
            {
                match state.store.reclaim_orphaned_intent_operation(
                    &op.operation_id,
                    op.revision,
                    now,
                ) {
                    Ok(true) => reclaimed += 1,
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(
                            operation_id = %op.operation_id,
                            %error,
                            "failed to reclaim orphaned download intent on startup"
                        );
                    }
                }
            }
        }
        if next.is_none() || next == after {
            break;
        }
        after = next;
    }
    match state.store.reclaim_unclaimed_pending_placeholders() {
        Ok(0) => {}
        Ok(released) => tracing::info!(
            released,
            "released unclaimed Subscribe pending placeholders"
        ),
        Err(error) => {
            tracing::warn!(%error, "could not recover unclaimed Subscribe pending placeholders")
        }
    }
    Ok(reclaimed)
}

pub(crate) fn reconcile_pending_operations(state: &ApiState, now: i64) -> Result<(), String> {
    let mut after: Option<String> = None;
    loop {
        let page = state
            .store
            .list_unresolved_download_operations(after.as_deref(), Some(64))
            .map_err(|e| e.to_string())?;
        let next = page.next_cursor.clone();
        for op in page.items {
            if matches!(
                op.state,
                DownloadOperationState::Unknown | DownloadOperationState::Submitting
            ) && !state.is_download_op_in_flight(&op.operation_id)
                && reconcile_operation_record(state, &op, now).is_none()
            {
                tracing::warn!(
                    operation_id = %op.operation_id,
                    state = ?op.state,
                    "pending download operation remained unresolved during reconciliation"
                );
            }
        }
        if next.is_none() || next == after {
            break;
        }
        after = next;
    }
    Ok(())
}

pub(crate) fn reconcile_download_operation_by_id(
    state: &ApiState,
    operation_id: &str,
    now: i64,
) -> Option<DownloadOperationRecord> {
    let op = state
        .store
        .get_download_operation(operation_id)
        .ok()
        .flatten()?;
    if !matches!(
        op.state,
        DownloadOperationState::Unknown | DownloadOperationState::Submitting
    ) || state.is_download_op_in_flight(&op.operation_id)
    {
        return Some(op);
    }
    reconcile_operation_record(state, &op, now)
}

fn query_for_reconcile(
    client: &dyn downloader::Downloader,
    op_id: &str,
    info_hash: &str,
    tag: &str,
) -> Option<ClientTaskQuery> {
    match client.query_task_status(info_hash, tag) {
        Ok(q) => Some(q),
        Err(DownloaderError::Message(msg)) => {
            tracing::warn!(operation_id = %op_id, error = %msg, "downloader unreachable during Unknown reconciliation");
            None
        }
        Err(err) => {
            tracing::warn!(operation_id = %op_id, error = %err, "downloader error during Unknown reconciliation");
            None
        }
    }
}

fn connect_reconcile_client(
    state: &ApiState,
    op: &DownloadOperationRecord,
    dl_id: domain::DownloaderId,
) -> Option<std::sync::Arc<dyn downloader::Downloader>> {
    let client = match delivery::frozen_client_for_id(state, Some(dl_id)) {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(operation_id = %op.operation_id, error = %err, "downloader client unavailable for Unknown download reconciliation");
            return None;
        }
    };
    if !super::rollback::client_matches_expected_endpoint(
        client.as_ref(),
        op.endpoint_fingerprint.as_deref(),
    ) {
        tracing::warn!(
            operation_id = %op.operation_id,
            downloader_id = %dl_id,
            expected_endpoint = ?op.endpoint_fingerprint,
            actual_endpoint = ?client.endpoint(),
            "Skipping download reconciliation because downloader endpoint no longer matches operation target"
        );
        return None;
    }
    Some(client)
}

fn reconcile_operation_record(
    state: &ApiState,
    op: &DownloadOperationRecord,
    now: i64,
) -> Option<DownloadOperationRecord> {
    match reconcile_operation_detailed(state, op, now, false) {
        ReconcileOpOutcome::Settled(rec) => Some(*rec),
        ReconcileOpOutcome::StillUncertain(_)
        | ReconcileOpOutcome::StoreError(_)
        | ReconcileOpOutcome::AdmissionRejected(_) => None,
    }
}

fn check_reconcile_downloader_exists(
    state: &ApiState,
    op: &DownloadOperationRecord,
    dl_id: domain::DownloaderId,
    now: i64,
    foreground_admission: bool,
) -> Result<(), ReconcileOpOutcome> {
    if dl_id.as_uuid().is_nil() {
        return Ok(());
    }
    match state.store.get_downloader(dl_id) {
        Ok(Some(_)) => Ok(()),
        Ok(None) => {
            let res = run_reconcile_write(state, foreground_admission, |store| {
                store.reconcile_download_operation(&ReconcileDownloadOperationInput {
                    operation_id: op.operation_id.clone(),
                    expected_revision: op.revision,
                    resolved_state: DownloadOperationState::Failed,
                    info_hash: op.info_hash.clone(),
                    session_id: None,
                    task_instance_id: None,
                    outcome_code: Some("downloader_deleted".to_string()),
                    error_message: Some("target downloader no longer exists".to_string()),
                    ownership: None,
                    boost_task_fact: None,
                    settle_subscribe_pending: true,
                    now_utc: now,
                })
            });
            Err(match res {
                Ok(Ok(rec)) => {
                    publish_unknown_reconciled(state, op.state, &rec);
                    ReconcileOpOutcome::Settled(Box::new(rec))
                }
                Ok(Err(err)) => resolve_reconcile_persist_error(state, &op.operation_id, err),
                Err(resp) => ReconcileOpOutcome::AdmissionRejected(resp),
            })
        }
        Err(err) => Err(ReconcileOpOutcome::StoreError(err)),
    }
}

fn query_reconcile_task_and_owners(
    state: &ApiState,
    client: &dyn downloader::Downloader,
    op: &DownloadOperationRecord,
    dl_id: domain::DownloaderId,
    info_hash: &str,
) -> Result<(ClientTaskQuery, Vec<DownloadOwnershipRecord>, Option<usize>), ReconcileOpOutcome> {
    let existing_owned_rows: Vec<DownloadOwnershipRecord> = match state
        .store
        .find_download_ownership_by_hash(dl_id, info_hash)
    {
        Ok(rows) => rows
            .into_iter()
            .filter(|r| {
                r.ownership_state == DownloadOwnershipState::Owned
                    && r.ownership_tag != op.ownership_tag
                    && (op.plugin_id.is_none() || r.plugin_id == op.plugin_id)
            })
            .collect(),
        Err(err) => return Err(ReconcileOpOutcome::StoreError(err)),
    };
    let Some(mut query) =
        query_for_reconcile(client, &op.operation_id, info_hash, &op.ownership_tag)
    else {
        return Err(ReconcileOpOutcome::StillUncertain(
            "downloader task status query failed during reconciliation".into(),
        ));
    };
    let mut matched_existing_idx: Option<usize> = None;
    if query.exists && !query.owned_by_tag && client.supports_labels() {
        for (idx, existing) in existing_owned_rows.iter().enumerate() {
            let Some(re_query) =
                query_for_reconcile(client, &op.operation_id, info_hash, &existing.ownership_tag)
            else {
                return Err(ReconcileOpOutcome::StillUncertain(
                    "downloader ownership tag query failed during reconciliation".into(),
                ));
            };
            if re_query.owned_by_tag {
                matched_existing_idx = Some(idx);
                query = re_query;
                break;
            }
        }
    }
    Ok((query, existing_owned_rows, matched_existing_idx))
}

#[allow(clippy::too_many_arguments)]
fn load_reconciled_boost_task_fact(
    state: &ApiState,
    op: &DownloadOperationRecord,
    dl_id: domain::DownloaderId,
    resolved_state: DownloadOperationState,
    resolved_hash: Option<&str>,
    effective_ownership_tag: &str,
    paused: bool,
    now: i64,
) -> Result<Option<store::UpsertBoostTaskFactInput>, store::StoreError> {
    if resolved_state != DownloadOperationState::Submitted {
        return Ok(None);
    }
    let Some(hash) = resolved_hash else {
        return Ok(None);
    };
    match state
        .store
        .get_boost_reservation_by_operation(&op.operation_id)?
    {
        Some(res) => Ok(Some(build_reconciled_boost_task_fact(
            state,
            op,
            &res,
            dl_id,
            effective_ownership_tag,
            hash,
            paused,
            now,
        ))),
        None => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_reconciled_target(
    state: &ApiState,
    client: &dyn downloader::Downloader,
    op: &DownloadOperationRecord,
    dl_id: domain::DownloaderId,
    info_hash: &str,
    effective_endpoint: Option<&str>,
    query: &mut ClientTaskQuery,
    matched_existing: Option<&DownloadOwnershipRecord>,
    resolved_state: DownloadOperationState,
    resolved_hash: Option<&str>,
    ownership: Option<&mut RecordDownloadOwnershipInput>,
    effective_ownership_tag: &str,
    now: i64,
) -> Result<Option<store::UpsertBoostTaskFactInput>, ReconcileOpOutcome> {
    if resolved_state == DownloadOperationState::Submitted
        && !complete_pending_start_if_needed(client, op, info_hash, effective_ownership_tag, query)
    {
        return Err(ReconcileOpOutcome::StillUncertain(
            "pending task start failed during reconciliation".into(),
        ));
    }
    let fresh_proof = verified_fresh_creation_proof(
        op,
        effective_endpoint,
        query,
        client.supports_labels(),
        matched_existing,
    );
    if let (Some(proof), Some(own)) = (fresh_proof, ownership)
        && own.ownership_state == DownloadOwnershipState::Owned
    {
        if own.endpoint_fingerprint.is_none() {
            own.endpoint_fingerprint = effective_endpoint.map(str::to_string);
        }
        own.provenance_kind = DownloadProvenanceKind::CreatedFresh;
        own.fresh_creation_proof = Some(proof);
    }
    load_reconciled_boost_task_fact(
        state,
        op,
        dl_id,
        resolved_state,
        resolved_hash,
        effective_ownership_tag,
        query.paused,
        now,
    )
    .map_err(ReconcileOpOutcome::StoreError)
}

pub(super) fn reconcile_operation_detailed(
    state: &ApiState,
    op: &DownloadOperationRecord,
    now: i64,
    foreground_admission: bool,
) -> ReconcileOpOutcome {
    if foreground_admission
        && let Err(resp) = state
            .require_writable()
            .and_then(|_| state.require_write_admitted())
    {
        return ReconcileOpOutcome::AdmissionRejected(resp);
    }
    let Some(dl_id) = op.downloader_id else {
        return ReconcileOpOutcome::StillUncertain("operation missing downloader_id".into());
    };
    if let Err(early) =
        check_reconcile_downloader_exists(state, op, dl_id, now, foreground_admission)
    {
        return early;
    }
    let Some(info_hash) = op.info_hash.as_deref() else {
        return ReconcileOpOutcome::StillUncertain("operation missing info_hash".into());
    };
    let Some(client) = connect_reconcile_client(state, op, dl_id) else {
        return ReconcileOpOutcome::StillUncertain(
            "downloader unavailable or endpoint changed during reconciliation".into(),
        );
    };
    let (mut query, existing_owned_rows, matched_existing_idx) =
        match query_reconcile_task_and_owners(state, client.as_ref(), op, dl_id, info_hash) {
            Ok(data) => data,
            Err(early) => return early,
        };
    let matched_existing = matched_existing_idx.map(|i| &existing_owned_rows[i]);
    let actual_endpoint = client.endpoint();
    let effective_endpoint = actual_endpoint
        .as_deref()
        .or(op.endpoint_fingerprint.as_deref());
    if repair_missing_labels_before_classify(
        client.as_ref(),
        op,
        info_hash,
        effective_endpoint,
        &mut query,
        matched_existing,
    )
    .is_err()
    {
        return ReconcileOpOutcome::StillUncertain(
            "failed to verify or backfill labels during reconciliation".into(),
        );
    }
    let resolved_hash = query.info_hash.clone().or_else(|| op.info_hash.clone());
    let ReconcileClassification::Resolved {
        state: resolved_state,
        outcome_code,
        error_message,
        mut ownership,
        effective_ownership_tag,
    } = classify_reconciled_outcome(
        &state.store,
        op,
        dl_id,
        client.supports_labels(),
        effective_endpoint,
        &query,
        &existing_owned_rows,
        matched_existing,
        resolved_hash.clone(),
        now,
    )
    else {
        return ReconcileOpOutcome::StillUncertain(
            "reconcile classification remained unresolved".into(),
        );
    };
    let boost_task_fact = match finalize_reconciled_target(
        state,
        client.as_ref(),
        op,
        dl_id,
        info_hash,
        effective_endpoint,
        &mut query,
        matched_existing,
        resolved_state,
        resolved_hash.as_deref(),
        ownership.as_deref_mut(),
        effective_ownership_tag,
        now,
    ) {
        Ok(fact) => fact,
        Err(early) => return early,
    };
    persist_reconciled_operation(
        state,
        op,
        dl_id,
        resolved_state,
        resolved_hash,
        outcome_code,
        error_message,
        ownership.map(|o| *o),
        boost_task_fact,
        now,
        foreground_admission,
    )
}

fn resolve_reconcile_persist_error(
    state: &ApiState,
    operation_id: &str,
    err: store::StoreError,
) -> ReconcileOpOutcome {
    if matches!(
        err,
        store::StoreError::Plugin(store::plugins::PluginError::Conflict)
    ) {
        return match state.store.get_download_operation(operation_id) {
            Ok(Some(reloaded)) if is_settled_terminal_state(reloaded.state) => {
                ReconcileOpOutcome::Settled(Box::new(reloaded))
            }
            Ok(Some(_)) => ReconcileOpOutcome::StillUncertain(
                "download operation changed concurrently while still unresolved".into(),
            ),
            Ok(None) => ReconcileOpOutcome::StillUncertain(
                "download operation disappeared during reconciliation".into(),
            ),
            Err(read_err) => ReconcileOpOutcome::StoreError(read_err),
        };
    }
    ReconcileOpOutcome::StoreError(err)
}

#[allow(clippy::too_many_arguments)]
fn persist_reconciled_operation(
    state: &ApiState,
    op: &DownloadOperationRecord,
    dl_id: domain::DownloaderId,
    resolved_state: DownloadOperationState,
    resolved_hash: Option<String>,
    outcome_code: Option<String>,
    error_message: Option<String>,
    ownership: Option<RecordDownloadOwnershipInput>,
    boost_task_fact: Option<store::UpsertBoostTaskFactInput>,
    now: i64,
    foreground_admission: bool,
) -> ReconcileOpOutcome {
    let mut op_for_event = op.clone();
    op_for_event.downloader_id = Some(dl_id);
    let outbox = crate::plugins::events::build_download_after_event(
        &op_for_event,
        resolved_state,
        resolved_hash.as_deref(),
        ownership
            .as_ref()
            .and_then(|o| o.verified_bytes)
            .or(op.verified_bytes),
        now.saturating_mul(1_000),
    );
    let persisted = run_reconcile_write(state, foreground_admission, |store| {
        let updated = store.reconcile_download_operation_with_outbox(
            &ReconcileDownloadOperationInput {
                operation_id: op.operation_id.clone(),
                expected_revision: op.revision,
                resolved_state,
                info_hash: resolved_hash,
                session_id: op.session_id.clone(),
                task_instance_id: op.task_instance_id.clone(),
                outcome_code,
                error_message,
                ownership,
                boost_task_fact,
                settle_subscribe_pending: true,
                now_utc: now,
            },
            outbox.as_ref(),
        )?;
        let _ = store.clear_operation_rollback_snapshots(&updated.operation_id);
        if updated.state == DownloadOperationState::Submitted
            && let Some(sub_id) = updated.subscribe_id
        {
            resolve_active_subscribe_defer(store, sub_id, &updated.enclosure, now);
        }
        Ok::<_, store::StoreError>(updated)
    });
    let updated = match persisted {
        Ok(Ok(u)) => u,
        Ok(Err(err)) => {
            tracing::warn!(
                operation_id = %op.operation_id,
                error = %err,
                "failed to persist reconciled download operation"
            );
            return resolve_reconcile_persist_error(state, &op.operation_id, err);
        }
        Err(resp) => return ReconcileOpOutcome::AdmissionRejected(resp),
    };
    if outbox.is_some() {
        crate::plugins::events::wake(state);
    }
    publish_unknown_reconciled(state, op.state, &updated);
    ReconcileOpOutcome::Settled(Box::new(updated))
}
