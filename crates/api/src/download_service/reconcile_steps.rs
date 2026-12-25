use downloader::ClientTaskQuery;
use store::{DownloadOperationRecord, DownloadOwnershipRecord};

use super::super::helpers::{LabellessEvidenceMatch, compare_receipt_against_live};
use super::query_for_reconcile;
use crate::management::ApiState;

fn build_reconcile_required_labels(op: &DownloadOperationRecord) -> Vec<String> {
    let mut labels = Vec::new();
    let mut push = |tag: &str| {
        let trimmed = tag.trim();
        if !trimmed.is_empty() && !labels.iter().any(|cur: &String| cur == trimmed) {
            labels.push(trimmed.to_string());
        }
    };
    push(downloader::TASK_TAG);
    push(&op.ownership_tag);
    push(&downloader::ownership_tag(&op.enclosure));
    if let Some(sub_id) = op.subscribe_id {
        push(&format!("cm-sub:{sub_id}"));
    }
    for extra in &op.submit_tags {
        push(extra);
    }
    labels
}

pub(super) fn repair_missing_labels_before_classify(
    client: &dyn downloader::Downloader,
    op: &DownloadOperationRecord,
    info_hash: &str,
    effective_endpoint: Option<&str>,
    query: &mut ClientTaskQuery,
    matched_existing: Option<&DownloadOwnershipRecord>,
) -> Result<(), ()> {
    let op_has_receipt = op.session_id.is_some() || op.task_instance_id.is_some();
    if !client.supports_labels()
        || !query.exists
        || query.owned_by_tag
        || matched_existing.is_some()
        || !op_has_receipt
    {
        return Ok(());
    }
    match compare_receipt_against_live(
        op.endpoint_fingerprint.as_deref(),
        op.session_id.as_deref(),
        op.task_instance_id.as_deref(),
        effective_endpoint,
        query.session_id.as_deref(),
        query.task_instance_id.as_deref(),
    ) {
        LabellessEvidenceMatch::Matched(_) => {
            let Some(instance_id) = query
                .task_instance_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Err(());
            };
            let required = build_reconcile_required_labels(op);
            if let Err(err) = client.ensure_task_instance_labels(
                info_hash,
                instance_id,
                query.session_id.as_deref(),
                &required,
            ) {
                tracing::warn!(
                    operation_id = %op.operation_id,
                    info_hash = %info_hash,
                    instance_id = %instance_id,
                    error = %err,
                    "failed to backfill missing labels on verified remote task during reconciliation"
                );
                return Err(());
            }
            let Some(verified) =
                query_for_reconcile(client, &op.operation_id, info_hash, &op.ownership_tag)
            else {
                return Err(());
            };
            if !verified.exists || !verified.owned_by_tag {
                tracing::warn!(
                    operation_id = %op.operation_id,
                    info_hash = %info_hash,
                    "re-query after label backfill did not observe owned_by_tag"
                );
                return Err(());
            }
            *query = verified;
            Ok(())
        }
        LabellessEvidenceMatch::ExplicitMismatch => Ok(()),
        LabellessEvidenceMatch::MissingOrUnverifiable => Err(()),
    }
}

pub(super) fn verified_fresh_creation_proof(
    op: &DownloadOperationRecord,
    effective_endpoint: Option<&str>,
    query: &ClientTaskQuery,
    supports_labels: bool,
    matched_existing: Option<&DownloadOwnershipRecord>,
) -> Option<store::FreshCreationProof> {
    if matched_existing.is_some() || !query.exists || query.broken {
        return None;
    }
    let op_has_receipt = op.session_id.is_some() || op.task_instance_id.is_some();
    if op_has_receipt {
        if !matches!(
            compare_receipt_against_live(
                op.endpoint_fingerprint.as_deref(),
                op.session_id.as_deref(),
                op.task_instance_id.as_deref(),
                effective_endpoint,
                query.session_id.as_deref(),
                query.task_instance_id.as_deref(),
            ),
            LabellessEvidenceMatch::Matched(_)
        ) {
            return None;
        }
        if supports_labels && !query.owned_by_tag {
            return None;
        }
        let ep = op
            .endpoint_fingerprint
            .as_deref()
            .or(effective_endpoint)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let sess = op
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let inst = op
            .task_instance_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let (Some(endpoint), Some(session_id), Some(task_instance_id)) = (ep, sess, inst) {
            return Some(store::FreshCreationProof::CreationReceipt {
                endpoint: endpoint.to_string(),
                session_id: session_id.to_string(),
                task_instance_id: task_instance_id.to_string(),
            });
        }
        return supports_labels.then(|| store::FreshCreationProof::RemoteUniqueTag {
            ownership_tag: op.ownership_tag.clone(),
        });
    }
    (supports_labels && query.owned_by_tag).then(|| store::FreshCreationProof::RemoteUniqueTag {
        ownership_tag: op.ownership_tag.clone(),
    })
}

pub(super) fn complete_pending_start_if_needed(
    client: &dyn downloader::Downloader,
    op: &DownloadOperationRecord,
    info_hash: &str,
    effective_ownership_tag: &str,
    query: &mut ClientTaskQuery,
) -> bool {
    if op.requested_paused != Some(false) || !query.paused {
        return true;
    }
    let resume_res = if let Some(inst) = query
        .task_instance_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        client.resume_task_instance(info_hash, inst, query.session_id.as_deref())
    } else if client.supports_labels() {
        client.resume_task(info_hash)
    } else {
        return false;
    };
    if let Err(err) = resume_res {
        tracing::warn!(
            operation_id = %op.operation_id,
            info_hash = %info_hash,
            error = %err,
            "failed to complete pending start during reconciliation"
        );
        return false;
    }
    let Some(verified) =
        query_for_reconcile(client, &op.operation_id, info_hash, effective_ownership_tag)
    else {
        return false;
    };
    let same_instance = query.task_instance_id.is_none()
        || (verified.session_id == query.session_id
            && verified.task_instance_id == query.task_instance_id);
    if !verified.exists || verified.broken || verified.paused || !same_instance {
        return false;
    }
    *query = verified;
    true
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_reconciled_boost_task_fact(
    state: &ApiState,
    op: &DownloadOperationRecord,
    res: &store::BoostReservationRecord,
    dl_id: domain::DownloaderId,
    effective_ownership_tag: &str,
    hash: &str,
    paused: bool,
    now: i64,
) -> store::UpsertBoostTaskFactInput {
    let cfg_val = state
        .store
        .get_plugin_config(&res.plugin_id)
        .ok()
        .flatten()
        .map(|c| c.values)
        .unwrap_or_else(|| serde_json::json!({}));
    let cfg =
        crate::plugins::boost::config::BoostConfig::from_layers(&[&cfg_val]).unwrap_or_default();
    let site_id = res.site_id.or(op.site_id);
    let hold_days = cfg.effective_hold_days(site_id).clamp(0, 365);
    let hold_until = (hold_days > 0).then(|| now.saturating_add(hold_days.saturating_mul(86_400)));
    let (protection_state, protection_reason) = if hold_until.is_some() {
        (
            store::BoostProtectionState::Protected,
            Some("hold-active".into()),
        )
    } else {
        (
            store::BoostProtectionState::Unknown,
            Some("hr-unknown-reconciled".into()),
        )
    };
    store::UpsertBoostTaskFactInput {
        task_fact_id: format!("tf-{}", op.operation_id),
        plugin_id: res.plugin_id.clone(),
        quota_key: res.quota_key.clone(),
        downloader_id: dl_id,
        ownership_tag: effective_ownership_tag.to_string(),
        info_hash: hash.to_string(),
        site_id,
        state: if paused {
            store::BoostTaskState::Paused
        } else {
            store::BoostTaskState::Downloading
        },
        occupied_bytes: res.reserved_bytes.max(0),
        retained_bytes: 0,
        hr_active: None,
        hr_until: None,
        hold_until,
        free_until: None,
        protection_state,
        protection_reason,
        observed_at: now,
        expected_revision: None,
        now_utc: now,
    }
}

pub(in crate::download_service) fn display_title_from_enclosure(
    enclosure: &str,
    fallback: &str,
) -> String {
    let without_query = enclosure
        .split(['?', '#'])
        .next()
        .unwrap_or(enclosure)
        .trim_end_matches('/');
    without_query
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

fn state_slug(state: store::DownloadOperationState) -> &'static str {
    match state {
        store::DownloadOperationState::Submitted => "submitted",
        store::DownloadOperationState::Rejected => "rejected",
        store::DownloadOperationState::Failed => "failed",
        store::DownloadOperationState::Deferred => "deferred",
        store::DownloadOperationState::Unknown => "unknown",
        store::DownloadOperationState::Submitting => "submitting",
        store::DownloadOperationState::Intent => "intent",
        store::DownloadOperationState::Reserved => "reserved",
    }
}

pub(super) fn publish_unknown_reconciled(
    state: &ApiState,
    prev_state: store::DownloadOperationState,
    updated: &DownloadOperationRecord,
) {
    if prev_state != store::DownloadOperationState::Unknown
        || !super::is_settled_terminal_state(updated.state)
    {
        return;
    }
    let title = display_title_from_enclosure(&updated.enclosure, &updated.operation_id);
    let reason = updated
        .error_message
        .as_deref()
        .or(updated.outcome_code.as_deref())
        .unwrap_or("reconciled");
    state
        .notifications()
        .publish(crate::notifications::events::download_unknown_reconciled(
            &title,
            state_slug(updated.state),
            reason,
            &updated.operation_id,
        ));
}
