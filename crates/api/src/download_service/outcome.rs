use domain::DownloaderId;
use downloader::{
    ClientSubmitResult, CreationReceipt, DownloadOpContext, DownloadOutcome, DownloadSubmitError,
    Downloader, FrozenDownloadPlan, SubmitOptions,
};
use plugin_api::DownloadPlanView;
use store::{
    BoostProtectionState, BoostReservationStage, BoostTaskState, DownloadOperationRecord,
    DownloadOperationState, DownloadOwnershipRecord, DownloadOwnershipState,
    DownloadProvenanceKind, FreshCreationProof, ReconcileDownloadOperationInput,
    RecordDownloadOwnershipInput, TransitionDownloadOperationInput, UpsertBoostTaskFactInput,
};

use super::helpers::{
    apply_rpc_below16_owned_fallback, dedup_tags, map_store_error, resolve_active_subscribe_defer,
};
use super::source::PreparedSubmissionPayload;
use crate::management::ApiState;

mod added;
use added::settle_client_acknowledgement;

pub(super) fn collect_submit_extra_tags(
    plan: &FrozenDownloadPlan,
    final_view: &DownloadPlanView,
) -> Vec<String> {
    let mut extra_tags = dedup_tags(&final_view.tags);
    let enc_tag = downloader::ownership_tag(&plan.torrent.enclosure);
    if !extra_tags.contains(&enc_tag) {
        extra_tags.push(enc_tag);
    }
    if let Some(sub_id) = plan.subscribe_id {
        let sub_tag = format!("cm-sub:{sub_id}");
        if !extra_tags.contains(&sub_tag) {
            extra_tags.push(sub_tag);
        }
    }
    extra_tags
}

pub(super) fn build_submit_options(
    plan: &FrozenDownloadPlan,
    final_view: &DownloadPlanView,
    operation_tag: String,
    existing_owned_tags: Vec<String>,
) -> SubmitOptions {
    let extra_tags = collect_submit_extra_tags(plan, final_view);
    SubmitOptions {
        ownership_tag: operation_tag,
        existing_owned_tags,
        save_path: final_view.relative_directory.clone(),
        category: final_view.category.clone(),
        extra_tags,
        paused: final_view.paused,
        upload_limit: final_view.upload_limit,
        download_limit: final_view.download_limit,
        sequential: final_view.sequential,
        first_last_piece: final_view.first_last_piece,
    }
}

pub(super) fn is_qbit_submission(op: &DownloadOperationRecord) -> bool {
    op.endpoint_fingerprint
        .as_deref()
        .is_some_and(|endpoint| endpoint.starts_with("qbittorrent|"))
}

pub(super) fn qbit_reuse_matches_frozen_owner(
    op: &DownloadOperationRecord,
    prior: &DownloadOwnershipRecord,
) -> bool {
    is_qbit_submission(op)
        && prior.ownership_state == DownloadOwnershipState::Owned
        && Some(prior.downloader_id) == op.downloader_id
        && op.info_hash.is_some()
        && prior.info_hash == op.info_hash
        && prior.endpoint_fingerprint == op.endpoint_fingerprint
        && prior.ownership_tag != op.ownership_tag
        && (op.plugin_id.is_none() || prior.plugin_id == op.plugin_id)
        && prior
            .ownership_tag
            .strip_prefix("cm-op:")
            .is_some_and(|id| !id.is_empty())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn settle_submit_result(
    state: &ApiState,
    client: &dyn Downloader,
    plan: &FrozenDownloadPlan,
    op: &DownloadOpContext,
    current_op: &DownloadOperationRecord,
    prepared: PreparedSubmissionPayload,
    frozen_dl_id: DownloaderId,
    endpoint_fingerprint: Option<String>,
    ownership_tag: String,
    existing_owned_rows: &[DownloadOwnershipRecord],
    final_paused: bool,
    submit_res: Result<ClientSubmitResult, downloader::DownloaderError>,
    done_now: i64,
) -> Result<(DownloadOutcome, Option<CreationReceipt>), DownloadSubmitError> {
    let PreparedSubmissionPayload {
        info_hash,
        bytes_digest,
        verified_bytes,
        ..
    } = prepared;
    let (effective_res, matched_labelless_tag) = apply_rpc_below16_owned_fallback(
        client,
        &current_op.ownership_tag,
        endpoint_fingerprint.as_deref(),
        existing_owned_rows,
        final_paused,
        submit_res,
    );

    let (outcome, receipt) = match effective_res {
        Ok(added @ (ClientSubmitResult::Added { .. } | ClientSubmitResult::ReusedOwned { .. })) => {
            settle_client_acknowledgement(
                state,
                client,
                plan,
                op,
                current_op,
                frozen_dl_id,
                endpoint_fingerprint,
                bytes_digest,
                verified_bytes,
                existing_owned_rows,
                matched_labelless_tag,
                final_paused,
                added,
                done_now,
            )?
        }
        Ok(
            rejected @ (ClientSubmitResult::ForeignDuplicate { .. }
            | ClientSubmitResult::ExistingBroken { .. }),
        ) => (
            settle_rejected_outcome(
                state,
                &plan.torrent.title,
                op,
                current_op,
                frozen_dl_id,
                endpoint_fingerprint,
                bytes_digest,
                verified_bytes,
                rejected,
                done_now,
            )?
            .0,
            None,
        ),
        Ok(ClientSubmitResult::UnknownOutcome { reason, receipt }) => {
            let record_unproven = existing_owned_rows.is_empty() || receipt.is_some();
            (
                record_unknown_outcome(
                    state,
                    plan,
                    op,
                    current_op,
                    frozen_dl_id,
                    endpoint_fingerprint,
                    receipt,
                    ownership_tag,
                    record_unproven,
                    info_hash,
                    bytes_digest,
                    verified_bytes,
                    reason,
                    done_now,
                )?
                .0,
                None,
            )
        }
        Err(err) => {
            return Err(settle_downloader_error(
                state,
                &plan.torrent.title,
                current_op,
                frozen_dl_id,
                info_hash,
                bytes_digest,
                verified_bytes,
                err,
                done_now,
            ));
        }
    };

    Ok((outcome, receipt))
}

#[allow(clippy::too_many_arguments)]
fn settle_downloader_error(
    state: &ApiState,
    display_title: &str,
    current_op: &DownloadOperationRecord,
    frozen_dl_id: DownloaderId,
    info_hash: String,
    bytes_digest: Option<String>,
    verified_bytes: Option<i64>,
    err: downloader::DownloaderError,
    done_now: i64,
) -> DownloadSubmitError {
    if let Err(reconcile_err) = reconcile_outcome(
        state,
        current_op,
        frozen_dl_id,
        DownloadOperationState::Failed,
        Some(info_hash),
        Some("downloader_error".to_string()),
        Some(err.to_string()),
        None,
        bytes_digest,
        verified_bytes,
        Some(display_title),
        done_now,
    ) {
        tracing::warn!(
            operation_id = %current_op.operation_id,
            error = %reconcile_err,
            "failed to reconcile failed download operation"
        );
    }
    DownloadSubmitError::Downloader(err)
}

#[allow(clippy::too_many_arguments)]
fn build_added_boost_task_fact(
    state: &ApiState,
    plan: &FrozenDownloadPlan,
    op: &DownloadOpContext,
    current_op: &DownloadOperationRecord,
    frozen_dl_id: DownloaderId,
    effective_ownership_tag: &str,
    final_paused: bool,
    verified_bytes: Option<i64>,
    resolved_hash: &str,
    done_now: i64,
) -> Option<UpsertBoostTaskFactInput> {
    if plan.purpose != downloader::SubmissionPurpose::Boost && plan.budget_key.is_none() {
        return None;
    }
    let plugin_id = op
        .plugin_id
        .clone()
        .unwrap_or_else(|| "cm.boost".to_string());
    let quota_key = plan
        .budget_key
        .clone()
        .unwrap_or_else(|| format!("{plugin_id}:{frozen_dl_id}"));
    let cfg_val = state
        .store
        .get_plugin_config(&plugin_id)
        .ok()
        .flatten()
        .map(|c| c.values)
        .unwrap_or_else(|| serde_json::json!({}));
    let cfg =
        crate::plugins::boost::config::BoostConfig::from_layers(&[&cfg_val]).unwrap_or_default();
    let site_id = (!plan.torrent.site_id.as_uuid().is_nil()).then_some(plan.torrent.site_id);
    let hold_days = cfg.effective_hold_days(site_id).clamp(0, 365);
    let hold_until =
        (hold_days > 0).then(|| done_now.saturating_add(hold_days.saturating_mul(86_400)));
    let hr_active = plan.torrent.hr;
    let (protection_state, protection_reason) = if hr_active == Some(true) {
        (BoostProtectionState::Protected, Some("hr-active".into()))
    } else if hold_until.is_some() {
        (BoostProtectionState::Protected, Some("hold-active".into()))
    } else if hr_active == Some(false) {
        (BoostProtectionState::Eligible, None)
    } else {
        (BoostProtectionState::Unknown, Some("hr-unknown".into()))
    };
    let state_enum = if final_paused {
        BoostTaskState::Paused
    } else {
        BoostTaskState::Downloading
    };
    Some(UpsertBoostTaskFactInput {
        task_fact_id: format!("tf-{}", current_op.operation_id),
        plugin_id,
        quota_key,
        downloader_id: frozen_dl_id,
        ownership_tag: effective_ownership_tag.to_string(),
        info_hash: resolved_hash.to_string(),
        site_id,
        state: state_enum,
        occupied_bytes: verified_bytes.unwrap_or(0),
        retained_bytes: 0,
        hr_active,
        hr_until: None,
        hold_until,
        free_until: plan.torrent.free_until,
        protection_state,
        protection_reason,
        observed_at: done_now,
        expected_revision: None,
        now_utc: done_now,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_fresh_creation_proof(
    state: &ApiState,
    client: &dyn Downloader,
    dl_id: DownloaderId,
    resolved_hash: &str,
    ownership_tag: &str,
    adapter_receipt: Option<&CreationReceipt>,
    already_owned: bool,
    reused_existing_owned_tag: bool,
) -> Option<FreshCreationProof> {
    if already_owned || reused_existing_owned_tag {
        return None;
    }
    let norm = |s: Option<&str>| {
        s.map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    if let Some(r) = adapter_receipt
        && let (Some(endpoint), Some(session_id), Some(task_instance_id)) = (
            norm(r.endpoint.as_deref()),
            norm(r.session_id.as_deref()),
            norm(r.task_instance_id.as_deref()),
        )
    {
        return Some(FreshCreationProof::CreationReceipt {
            endpoint,
            session_id,
            task_instance_id,
        });
    }
    if !client.supports_labels() {
        return None;
    }
    let has_blocking_history = state
        .store
        .find_download_ownership_by_hash(dl_id, resolved_hash)
        .ok()
        .is_some_and(|rows| {
            rows.iter().any(|r| {
                r.ownership_tag != ownership_tag
                    && matches!(
                        r.ownership_state,
                        DownloadOwnershipState::Foreign | DownloadOwnershipState::Broken
                    )
            })
        });
    if !has_blocking_history {
        return None;
    }
    client
        .query_task_status(resolved_hash, ownership_tag)
        .ok()
        .filter(|q| q.exists && q.owned_by_tag)
        .map(|_| FreshCreationProof::RemoteUniqueTag {
            ownership_tag: ownership_tag.to_string(),
        })
}

#[allow(clippy::too_many_arguments)]
fn settle_rejected_outcome(
    state: &ApiState,
    display_title: &str,
    op: &DownloadOpContext,
    current_op: &DownloadOperationRecord,
    frozen_dl_id: DownloaderId,
    endpoint_fingerprint: Option<String>,
    bytes_digest: Option<String>,
    verified_bytes: Option<i64>,
    rejected: ClientSubmitResult,
    done_now: i64,
) -> Result<(DownloadOutcome, &'static str), DownloadSubmitError> {
    let (resolved_hash, code, error_message, ownership, provenance, include_broken_hash) =
        match rejected {
            ClientSubmitResult::ForeignDuplicate { info_hash } => (
                info_hash,
                "existing_foreign",
                "foreign duplicate already exists on downloader",
                DownloadOwnershipState::Foreign,
                DownloadProvenanceKind::ExistingForeign,
                false,
            ),
            ClientSubmitResult::ExistingBroken { info_hash } => (
                info_hash,
                "existing_broken",
                "existing owned task is broken on downloader",
                DownloadOwnershipState::Broken,
                DownloadProvenanceKind::BrokenExisting,
                true,
            ),
            _ => unreachable!("duplicate rejection was already matched"),
        };
    let ep_only = CreationReceipt {
        endpoint: endpoint_fingerprint.or_else(|| current_op.endpoint_fingerprint.clone()),
        session_id: None,
        task_instance_id: None,
    };
    reconcile_outcome_with_boost(
        state,
        current_op,
        frozen_dl_id,
        DownloadOperationState::Rejected,
        Some(resolved_hash.clone()),
        Some(&ep_only),
        None,
        None,
        Some(code.to_string()),
        Some(error_message.to_string()),
        Some((ownership, provenance)),
        None,
        bytes_digest,
        verified_bytes,
        Some(display_title),
        done_now,
    )?;
    Ok((
        DownloadOutcome::Rejected {
            operation_id: op.operation_id,
            reason: code.to_string(),
            broken_task_hash: include_broken_hash.then_some(resolved_hash),
        },
        "rejected",
    ))
}

#[allow(clippy::too_many_arguments)]
fn record_unknown_outcome(
    state: &ApiState,
    plan: &FrozenDownloadPlan,
    op: &DownloadOpContext,
    current_op: &DownloadOperationRecord,
    frozen_dl_id: DownloaderId,
    endpoint_fingerprint: Option<String>,
    receipt: Option<CreationReceipt>,
    ownership_tag: String,
    record_unproven: bool,
    info_hash: String,
    bytes_digest: Option<String>,
    verified_bytes: Option<i64>,
    reason: String,
    done_now: i64,
) -> Result<(DownloadOutcome, &'static str), DownloadSubmitError> {
    let mut op_for_event = current_op.clone();
    op_for_event.downloader_id = Some(frozen_dl_id);
    let outbox = crate::plugins::events::build_download_after_event(
        &op_for_event,
        DownloadOperationState::Unknown,
        Some(&info_hash),
        verified_bytes,
        done_now.saturating_mul(1_000),
    );
    let effective_endpoint = receipt
        .as_ref()
        .and_then(|r| r.endpoint.clone())
        .or(endpoint_fingerprint)
        .or_else(|| current_op.endpoint_fingerprint.clone());
    let session_id = receipt.as_ref().and_then(|r| r.session_id.clone());
    let task_instance_id = receipt.and_then(|r| r.task_instance_id);
    state
        .store
        .transition_download_operation_with_outbox(
            &TransitionDownloadOperationInput {
                operation_id: current_op.operation_id.clone(),
                expected_revision: current_op.revision,
                next_state: DownloadOperationState::Unknown,
                downloader_id: Some(frozen_dl_id),
                endpoint_fingerprint: effective_endpoint.clone(),
                session_id: session_id.clone(),
                task_instance_id: task_instance_id.clone(),
                submit_tags: None,
                requested_paused: None,
                info_hash: Some(info_hash.clone()),
                bytes_digest: bytes_digest.clone(),
                verified_bytes,
                outcome_code: Some("unknown".to_string()),
                error_message: Some(reason.clone()),
                submitted_at: None,
                now_utc: done_now,
            },
            outbox.as_ref(),
        )
        .map_err(map_store_error)?;
    if outbox.is_some() {
        crate::plugins::events::wake(state);
    }
    state
        .notifications()
        .publish(crate::notifications::events::download_unknown_entered(
            &plan.torrent.title,
            &reason,
            &current_op.operation_id,
        ));
    if record_unproven
        && let Err(err) = state
            .store
            .record_download_ownership(&RecordDownloadOwnershipInput {
                downloader_id: frozen_dl_id,
                ownership_tag,
                info_hash: Some(info_hash),
                operation_id: current_op.operation_id.clone(),
                subscribe_id: plan.subscribe_id,
                plugin_id: op.plugin_id.clone(),
                subject: op.subject.clone(),
                site_id: Some(plan.torrent.site_id),
                enclosure: plan.torrent.enclosure.clone(),
                ownership_state: DownloadOwnershipState::Unproven,
                provenance_kind: DownloadProvenanceKind::Unproven,
                verified_bytes,
                bytes_digest,
                endpoint_fingerprint: effective_endpoint,
                session_id,
                task_instance_id,
                fresh_creation_proof: None,
                now_utc: done_now,
            })
    {
        tracing::warn!(operation_id = %current_op.operation_id, error = %err, "failed to record unproven download ownership");
    }
    if let Ok(Some(res)) = state
        .store
        .get_boost_reservation_by_operation(&current_op.operation_id)
        && res.stage == BoostReservationStage::Final
        && let Err(err) = state.store.mark_boost_reservation_unknown_held(
            &current_op.operation_id,
            res.revision,
            done_now,
        )
    {
        tracing::warn!(
            operation_id = %current_op.operation_id,
            error = %err,
            "failed to mark boost reservation unknown-held"
        );
    }
    Ok((
        DownloadOutcome::Unknown {
            operation_id: op.operation_id,
            downloader_id: Some(frozen_dl_id),
            reason,
        },
        "unknown",
    ))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn reconcile_outcome(
    state: &ApiState,
    op: &DownloadOperationRecord,
    dl_id: DownloaderId,
    resolved_state: DownloadOperationState,
    info_hash: Option<String>,
    outcome_code: Option<String>,
    error_message: Option<String>,
    ownership: Option<(DownloadOwnershipState, DownloadProvenanceKind)>,
    bytes_digest: Option<String>,
    verified_bytes: Option<i64>,
    display_title: Option<&str>,
    now_utc: i64,
) -> Result<DownloadOperationRecord, DownloadSubmitError> {
    reconcile_outcome_with_boost(
        state,
        op,
        dl_id,
        resolved_state,
        info_hash,
        None,
        None,
        None,
        outcome_code,
        error_message,
        ownership,
        None,
        bytes_digest,
        verified_bytes,
        display_title,
        now_utc,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn reconcile_outcome_with_boost(
    state: &ApiState,
    op: &DownloadOperationRecord,
    dl_id: DownloaderId,
    resolved_state: DownloadOperationState,
    info_hash: Option<String>,
    receipt: Option<&CreationReceipt>,
    fresh_creation_proof: Option<FreshCreationProof>,
    qbit_reused_owner: Option<&str>,
    outcome_code: Option<String>,
    error_message: Option<String>,
    ownership: Option<(DownloadOwnershipState, DownloadProvenanceKind)>,
    boost_task_fact: Option<UpsertBoostTaskFactInput>,
    bytes_digest: Option<String>,
    verified_bytes: Option<i64>,
    display_title: Option<&str>,
    now_utc: i64,
) -> Result<DownloadOperationRecord, DownloadSubmitError> {
    let endpoint_fingerprint = receipt
        .and_then(|r| r.endpoint.clone())
        .or_else(|| op.endpoint_fingerprint.clone());
    let session_id = receipt
        .and_then(|r| r.session_id.clone())
        .or_else(|| op.session_id.clone());
    let task_instance_id = receipt
        .and_then(|r| r.task_instance_id.clone())
        .or_else(|| op.task_instance_id.clone());
    let own_rec =
        ownership.map(
            |(ownership_state, provenance_kind)| RecordDownloadOwnershipInput {
                downloader_id: dl_id,
                ownership_tag: op.ownership_tag.clone(),
                info_hash: info_hash.clone(),
                operation_id: op.operation_id.clone(),
                subscribe_id: op.subscribe_id,
                plugin_id: op.plugin_id.clone(),
                subject: op.subject.clone(),
                site_id: op.site_id,
                enclosure: op.enclosure.clone(),
                ownership_state,
                provenance_kind,
                verified_bytes,
                bytes_digest,
                endpoint_fingerprint,
                session_id: session_id.clone(),
                task_instance_id: task_instance_id.clone(),
                fresh_creation_proof,
                now_utc,
            },
        );
    let mut op_for_event = op.clone();
    op_for_event.downloader_id = Some(dl_id);
    let outbox = crate::plugins::events::build_download_after_event(
        &op_for_event,
        resolved_state,
        info_hash.as_deref(),
        verified_bytes,
        now_utc.saturating_mul(1_000),
    );
    let event_outcome_code = outcome_code.clone();
    let event_error_message = error_message.clone();
    let rec = state
        .store
        .reconcile_download_operation_with_qbit_reuse(
            &ReconcileDownloadOperationInput {
                operation_id: op.operation_id.clone(),
                expected_revision: op.revision,
                resolved_state,
                info_hash,
                session_id,
                task_instance_id,
                outcome_code,
                error_message,
                ownership: own_rec,
                boost_task_fact,
                settle_subscribe_pending: true,
                now_utc,
            },
            outbox.as_ref(),
            qbit_reused_owner,
        )
        .map_err(map_store_error)?;
    if outbox.is_some() {
        crate::plugins::events::wake(state);
    }
    let fallback_title;
    let dl_title = match display_title.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => t,
        None => {
            fallback_title =
                super::reconcile::display_title_from_enclosure(&op.enclosure, &op.operation_id);
            &fallback_title
        }
    };
    if let Some(msg) = notification_for_reconcile(
        &op.operation_id,
        op.state,
        op.subscribe_id,
        resolved_state,
        dl_title,
        verified_bytes,
        event_outcome_code.as_deref(),
        event_error_message.as_deref(),
    ) {
        state.notifications().publish(msg);
    }
    Ok(rec)
}

#[allow(clippy::too_many_arguments)]
fn notification_for_reconcile(
    operation_id: &str,
    current_state: DownloadOperationState,
    subscribe_id: Option<domain::SubscribeId>,
    resolved_state: DownloadOperationState,
    dl_title: &str,
    verified_bytes: Option<i64>,
    outcome_code: Option<&str>,
    error_message: Option<&str>,
) -> Option<domain::NotificationMessage> {
    if current_state == DownloadOperationState::Unknown {
        return None;
    }
    if resolved_state == DownloadOperationState::Submitted {
        if subscribe_id.is_some() {
            return None;
        }
        Some(crate::notifications::events::download_started(
            dl_title,
            "",
            verified_bytes.and_then(|b| u64::try_from(b).ok()),
            None,
            None,
        ))
    } else if resolved_state == DownloadOperationState::Failed {
        let reason = error_message.or(outcome_code).unwrap_or("downloader error");
        Some(crate::notifications::events::download_failed(
            dl_title,
            reason,
            operation_id,
        ))
    } else {
        None
    }
}

#[cfg(test)]
mod reconcile_notification_tests {
    use super::*;

    #[test]
    fn unknown_reconcile_emits_unknown_reconciled_before_submitted_or_failed() {
        for next in [
            DownloadOperationState::Submitted,
            DownloadOperationState::Failed,
            DownloadOperationState::Rejected,
        ] {
            assert!(
                notification_for_reconcile(
                    "op-1",
                    DownloadOperationState::Unknown,
                    None,
                    next,
                    "demo.torrent",
                    Some(1024),
                    Some("confirmed"),
                    None,
                )
                .is_none(),
                "Unknown transition notification moved to reconcile.rs"
            );
        }
        let started = notification_for_reconcile(
            "op-1",
            DownloadOperationState::Submitting,
            None,
            DownloadOperationState::Submitted,
            "demo.torrent",
            Some(1024),
            None,
            None,
        )
        .expect("expected download.started for manual submit");
        assert_eq!(started.event_kind, "download.started");
        assert!(
            notification_for_reconcile(
                "op-2",
                DownloadOperationState::Submitting,
                Some(domain::SubscribeId::new()),
                DownloadOperationState::Submitted,
                "demo.torrent",
                Some(1024),
                None,
                None,
            )
            .is_none(),
            "per-op download.started must be suppressed for subscribe submissions"
        );
        assert_eq!(
            super::super::reconcile::display_title_from_enclosure(
                "https://pt.example/download.php/demo.torrent?passkey=secret#frag",
                "op-3"
            ),
            "demo.torrent"
        );
    }
}
