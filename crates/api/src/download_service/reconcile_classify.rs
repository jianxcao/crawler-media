use downloader::ClientTaskQuery;
use store::{
    DownloadOperationRecord, DownloadOperationState, DownloadOwnershipRecord,
    DownloadOwnershipState, DownloadProvenanceKind, RecordDownloadOwnershipInput,
};

use super::super::helpers::{
    LabellessEvidenceMatch, compare_receipt_against_live, match_labelless_candidates,
};

pub(super) enum ReconcileClassification<'a> {
    Resolved {
        state: DownloadOperationState,
        outcome_code: Option<String>,
        error_message: Option<String>,
        ownership: Option<Box<RecordDownloadOwnershipInput>>,
        effective_ownership_tag: &'a str,
    },
    Unresolved,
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

fn match_receipt_ownership(
    op: &DownloadOperationRecord,
    actual_endpoint: Option<&str>,
    query: &ClientTaskQuery,
) -> Option<bool> {
    match compare_receipt_against_live(
        op.endpoint_fingerprint.as_deref(),
        op.session_id.as_deref(),
        op.task_instance_id.as_deref(),
        actual_endpoint,
        query.session_id.as_deref(),
        query.task_instance_id.as_deref(),
    ) {
        LabellessEvidenceMatch::Matched(_) => Some(true),
        LabellessEvidenceMatch::ExplicitMismatch => Some(false),
        LabellessEvidenceMatch::MissingOrUnverifiable => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_ownership_verdict<'a>(
    store: &store::Store,
    op: &'a DownloadOperationRecord,
    dl_id: domain::DownloaderId,
    supports_labels: bool,
    actual_endpoint: Option<&str>,
    query: &ClientTaskQuery,
    existing_owned_rows: &'a [DownloadOwnershipRecord],
    matched_existing: Option<&'a DownloadOwnershipRecord>,
    resolved_hash: Option<&str>,
) -> Option<(bool, Option<&'a DownloadOwnershipRecord>)> {
    let op_has_receipt = op.session_id.is_some() || op.task_instance_id.is_some();
    if supports_labels {
        if let Some(existing) = matched_existing {
            Some((true, Some(existing)))
        } else if op_has_receipt {
            match_receipt_ownership(op, actual_endpoint, query).map(|owned| (owned, None))
        } else {
            Some((query.owned_by_tag, None))
        }
    } else if op_has_receipt {
        match_receipt_ownership(op, actual_endpoint, query).map(|owned| (owned, None))
    } else if !existing_owned_rows.is_empty() {
        match match_labelless_candidates(
            existing_owned_rows,
            actual_endpoint,
            query.session_id.as_deref(),
            query.task_instance_id.as_deref(),
        ) {
            LabellessEvidenceMatch::Matched(cand) => Some((true, Some(cand))),
            LabellessEvidenceMatch::ExplicitMismatch => Some((false, None)),
            LabellessEvidenceMatch::MissingOrUnverifiable => None,
        }
    } else if has_prior_foreign_or_broken(store, dl_id, resolved_hash) {
        Some((false, None))
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn build_resolved_classification<'a>(
    op: &'a DownloadOperationRecord,
    dl_id: domain::DownloaderId,
    query: &ClientTaskQuery,
    is_owned: bool,
    reused_existing: Option<&'a DownloadOwnershipRecord>,
    resolved_hash: Option<String>,
    now: i64,
) -> ReconcileClassification<'a> {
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

#[allow(clippy::too_many_arguments)]
pub(super) fn classify_reconciled_outcome<'a>(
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
    let Some((is_owned, reused_existing)) = resolve_ownership_verdict(
        store,
        op,
        dl_id,
        supports_labels,
        actual_endpoint,
        query,
        existing_owned_rows,
        matched_existing,
        resolved_hash.as_deref(),
    ) else {
        return ReconcileClassification::Unresolved;
    };
    build_resolved_classification(
        op,
        dl_id,
        query,
        is_owned,
        reused_existing,
        resolved_hash,
        now,
    )
}
