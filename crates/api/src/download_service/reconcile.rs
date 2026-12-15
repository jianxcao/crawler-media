use downloader::{ClientTaskQuery, DownloaderError};
use store::{
    DownloadOperationRecord, DownloadOperationState, DownloadOwnershipRecord,
    DownloadOwnershipState, DownloadProvenanceKind, ReconcileDownloadOperationInput,
    RecordDownloadOwnershipInput,
};

use super::helpers::{
    LabellessEvidenceMatch, compare_receipt_against_live, match_labelless_candidates,
    resolve_active_subscribe_defer,
};
use crate::delivery;
use crate::management::ApiState;

#[path = "reconcile_pre_delete.rs"]
mod pre_delete;
#[path = "reconcile_steps.rs"]
mod steps;

pub(crate) use pre_delete::{
    PreDeleteReconcileOutcome, reconcile_submitting_operations_for_downloader,
};
use steps::{
    build_reconciled_boost_task_fact, complete_pending_start_if_needed,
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

fn is_settled_terminal_state(state: DownloadOperationState) -> bool {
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

fn has_prior_foreign_or_broken(
    store: &store::Store,
    dl_id: domain::DownloaderId,
    info_hash: Option<&str>,
) -> bool {
    let Some(hash) = info_hash else {
        return true;
    };
    match store.find_download_ownership_by_hash(dl_id, hash) {
        Ok(rows) => rows.iter().any(|r| {
            matches!(
                r.ownership_state,
                DownloadOwnershipState::Foreign | DownloadOwnershipState::Broken
            ) || matches!(
                r.provenance_kind,
                DownloadProvenanceKind::ExistingForeign | DownloadProvenanceKind::BrokenExisting
            )
        }),
        Err(_) => true,
    }
}

fn ownership_input(
    op: &DownloadOperationRecord,
    dl_id: domain::DownloaderId,
    resolved_hash: Option<String>,
    ownership_state: DownloadOwnershipState,
    provenance_kind: DownloadProvenanceKind,
    now: i64,
) -> RecordDownloadOwnershipInput {
    RecordDownloadOwnershipInput {
        downloader_id: dl_id,
        ownership_tag: op.ownership_tag.clone(),
        info_hash: resolved_hash,
        operation_id: op.operation_id.clone(),
        subscribe_id: op.subscribe_id,
        plugin_id: op.plugin_id.clone(),
        subject: op.subject.clone(),
        site_id: op.site_id,
        enclosure: op.enclosure.clone(),
        ownership_state,
        provenance_kind,
        verified_bytes: op.verified_bytes,
        bytes_digest: op.bytes_digest.clone(),
        endpoint_fingerprint: op.endpoint_fingerprint.clone(),
        session_id: op.session_id.clone(),
        task_instance_id: op.task_instance_id.clone(),
        fresh_creation_proof: None,
        now_utc: now,
    }
}

fn existing_owned_broken_input(
    existing: &DownloadOwnershipRecord,
    op: &DownloadOperationRecord,
    dl_id: domain::DownloaderId,
    resolved_hash: Option<String>,
    now: i64,
) -> RecordDownloadOwnershipInput {
    RecordDownloadOwnershipInput {
        downloader_id: dl_id,
        ownership_tag: existing.ownership_tag.clone(),
        info_hash: resolved_hash.or_else(|| existing.info_hash.clone()),
        operation_id: existing.operation_id.clone(),
        subscribe_id: existing.subscribe_id,
        plugin_id: existing.plugin_id.clone(),
        subject: existing.subject.clone(),
        site_id: existing.site_id,
        enclosure: existing.enclosure.clone(),
        ownership_state: DownloadOwnershipState::Broken,
        provenance_kind: DownloadProvenanceKind::BrokenExisting,
        verified_bytes: op.verified_bytes.or(existing.verified_bytes),
        bytes_digest: op
            .bytes_digest
            .clone()
            .or_else(|| existing.bytes_digest.clone()),
        endpoint_fingerprint: existing.endpoint_fingerprint.clone(),
        session_id: existing.session_id.clone(),
        task_instance_id: existing.task_instance_id.clone(),
        fresh_creation_proof: None,
        now_utc: now,
    }
}

enum ReconcileClassification<'a> {
    Resolved {
        state: DownloadOperationState,
        outcome_code: Option<String>,
        error_message: Option<String>,
        ownership: Option<Box<RecordDownloadOwnershipInput>>,
        effective_ownership_tag: &'a str,
    },
    Unresolved,
}

#[allow(clippy::too_many_arguments)]
fn classify_reconciled_outcome<'a>(
    store: &store::Store,
    op: &'a DownloadOperationRecord,
    dl_id: domain::DownloaderId,
    supports_labels: bool,
    actual_endpoint: Option<&str>,
    query: &ClientTaskQuery,
    existing_owned_rows: &'a [DownloadOwnershipRecord],
    matched_existing: Option<&'a DownloadOwnershipRecord>,
    resolved_hash: Option<String>,
    now: i64,
) -> ReconcileClassification<'a> {
    if !query.exists {
        return ReconcileClassification::Resolved {
            state: DownloadOperationState::Failed,
            outcome_code: Some("reconciled_not_found".to_string()),
            error_message: Some("task not found on downloader during reconciliation".to_string()),
            ownership: None,
            effective_ownership_tag: &op.ownership_tag,
        };
    }
    let op_has_receipt = op.session_id.is_some() || op.task_instance_id.is_some();
    let (is_owned, reused_existing) = if supports_labels {
        if let Some(existing) = matched_existing {
            (true, Some(existing))
        } else if op_has_receipt {
            match compare_receipt_against_live(
                op.endpoint_fingerprint.as_deref(),
                op.session_id.as_deref(),
                op.task_instance_id.as_deref(),
                actual_endpoint,
                query.session_id.as_deref(),
                query.task_instance_id.as_deref(),
            ) {
                LabellessEvidenceMatch::Matched(_) => (true, None),
                LabellessEvidenceMatch::ExplicitMismatch => (false, None),
                LabellessEvidenceMatch::MissingOrUnverifiable => {
                    return ReconcileClassification::Unresolved;
                }
            }
        } else if query.owned_by_tag {
            (true, None)
        } else {
            (false, None)
        }
    } else if op_has_receipt {
        match compare_receipt_against_live(
            op.endpoint_fingerprint.as_deref(),
            op.session_id.as_deref(),
            op.task_instance_id.as_deref(),
            actual_endpoint,
            query.session_id.as_deref(),
            query.task_instance_id.as_deref(),
        ) {
            LabellessEvidenceMatch::Matched(_) => (true, None),
            LabellessEvidenceMatch::ExplicitMismatch => (false, None),
            LabellessEvidenceMatch::MissingOrUnverifiable => {
                return ReconcileClassification::Unresolved;
            }
        }
    } else if !existing_owned_rows.is_empty() {
        match match_labelless_candidates(
            existing_owned_rows,
            actual_endpoint,
            query.session_id.as_deref(),
            query.task_instance_id.as_deref(),
        ) {
            LabellessEvidenceMatch::Matched(cand) => (true, Some(cand)),
            LabellessEvidenceMatch::ExplicitMismatch => (false, None),
            LabellessEvidenceMatch::MissingOrUnverifiable => {
                return ReconcileClassification::Unresolved;
            }
        }
    } else if has_prior_foreign_or_broken(store, dl_id, resolved_hash.as_deref()) {
        (false, None)
    } else {
        return ReconcileClassification::Unresolved;
    };

    if !is_owned {
        return ReconcileClassification::Resolved {
            state: DownloadOperationState::Rejected,
            outcome_code: Some("existing_foreign".to_string()),
            error_message: Some(
                "foreign task with same info_hash exists on downloader".to_string(),
            ),
            ownership: Some(Box::new(ownership_input(
                op,
                dl_id,
                resolved_hash,
                DownloadOwnershipState::Foreign,
                DownloadProvenanceKind::ExistingForeign,
                now,
            ))),
            effective_ownership_tag: &op.ownership_tag,
        };
    }
    let effective_tag = reused_existing
        .map(|r| r.ownership_tag.as_str())
        .unwrap_or(&op.ownership_tag);
    if query.broken {
        let broken_own = match reused_existing {
            Some(existing) => existing_owned_broken_input(existing, op, dl_id, resolved_hash, now),
            None => ownership_input(
                op,
                dl_id,
                resolved_hash,
                DownloadOwnershipState::Broken,
                DownloadProvenanceKind::BrokenExisting,
                now,
            ),
        };
        return ReconcileClassification::Resolved {
            state: DownloadOperationState::Rejected,
            outcome_code: Some("existing_broken".to_string()),
            error_message: Some("existing owned task is broken on downloader".to_string()),
            ownership: Some(Box::new(broken_own)),
            effective_ownership_tag: effective_tag,
        };
    }
    let submitted_own = reused_existing.is_none().then(|| {
        Box::new(ownership_input(
            op,
            dl_id,
            resolved_hash,
            DownloadOwnershipState::Owned,
            DownloadProvenanceKind::ReconciledOperation,
            now,
        ))
    });
    ReconcileClassification::Resolved {
        state: DownloadOperationState::Submitted,
        outcome_code: Some("reconciled_submitted".to_string()),
        error_message: None,
        ownership: submitted_own,
        effective_ownership_tag: effective_tag,
    }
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
    if !dl_id.as_uuid().is_nil() {
        match state.store.get_downloader(dl_id) {
            Ok(Some(_)) => {}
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
                return match res {
                    Ok(Ok(rec)) => ReconcileOpOutcome::Settled(Box::new(rec)),
                    Ok(Err(err)) => resolve_reconcile_persist_error(state, &op.operation_id, err),
                    Err(resp) => ReconcileOpOutcome::AdmissionRejected(resp),
                };
            }
            Err(err) => return ReconcileOpOutcome::StoreError(err),
        }
    }
    let Some(info_hash) = op.info_hash.as_deref() else {
        return ReconcileOpOutcome::StillUncertain("operation missing info_hash".into());
    };
    let Some(client) = connect_reconcile_client(state, op, dl_id) else {
        return ReconcileOpOutcome::StillUncertain(
            "downloader unavailable or endpoint changed during reconciliation".into(),
        );
    };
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
        Err(err) => return ReconcileOpOutcome::StoreError(err),
    };
    let Some(mut query) = query_for_reconcile(
        client.as_ref(),
        &op.operation_id,
        info_hash,
        &op.ownership_tag,
    ) else {
        return ReconcileOpOutcome::StillUncertain(
            "downloader task status query failed during reconciliation".into(),
        );
    };
    let mut matched_existing_idx: Option<usize> = None;
    if query.exists && !query.owned_by_tag && client.supports_labels() {
        for (idx, existing) in existing_owned_rows.iter().enumerate() {
            let Some(re_query) = query_for_reconcile(
                client.as_ref(),
                &op.operation_id,
                info_hash,
                &existing.ownership_tag,
            ) else {
                return ReconcileOpOutcome::StillUncertain(
                    "downloader ownership tag query failed during reconciliation".into(),
                );
            };
            if re_query.owned_by_tag {
                matched_existing_idx = Some(idx);
                query = re_query;
                break;
            }
        }
    }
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
    if resolved_state == DownloadOperationState::Submitted
        && !complete_pending_start_if_needed(
            client.as_ref(),
            op,
            info_hash,
            effective_ownership_tag,
            &mut query,
        )
    {
        return ReconcileOpOutcome::StillUncertain(
            "pending task start failed during reconciliation".into(),
        );
    }
    let fresh_proof = verified_fresh_creation_proof(
        op,
        effective_endpoint,
        &query,
        client.supports_labels(),
        matched_existing,
    );
    if let (Some(proof), Some(own)) = (fresh_proof, ownership.as_deref_mut())
        && own.ownership_state == DownloadOwnershipState::Owned
    {
        if own.endpoint_fingerprint.is_none() {
            own.endpoint_fingerprint = effective_endpoint.map(str::to_string);
        }
        own.provenance_kind = DownloadProvenanceKind::CreatedFresh;
        own.fresh_creation_proof = Some(proof);
    }
    let boost_task_fact = if resolved_state == DownloadOperationState::Submitted
        && let Some(ref hash) = resolved_hash
    {
        match state
            .store
            .get_boost_reservation_by_operation(&op.operation_id)
        {
            Ok(Some(res)) => Some(build_reconciled_boost_task_fact(
                state,
                op,
                &res,
                dl_id,
                effective_ownership_tag,
                hash,
                query.paused,
                now,
            )),
            Ok(None) => None,
            Err(err) => return ReconcileOpOutcome::StoreError(err),
        }
    } else {
        None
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
    ReconcileOpOutcome::Settled(Box::new(updated))
}
