//! Settlement of successful downloader delivery or verified reuse.

use super::*;

fn resolve_reused_historical_tag(
    client: &dyn Downloader,
    info_hash: &str,
    existing_owned_rows: &[DownloadOwnershipRecord],
    matched_labelless_tag: Option<String>,
) -> Option<String> {
    if let Some(tag) = matched_labelless_tag {
        return Some(tag);
    }
    if existing_owned_rows.is_empty() {
        return None;
    }
    if existing_owned_rows.len() == 1 || !client.supports_labels() {
        return Some(existing_owned_rows[0].ownership_tag.clone());
    }
    for row in existing_owned_rows {
        if client
            .query_task_status(info_hash, &row.ownership_tag)
            .is_ok_and(|q| q.exists && q.owned_by_tag)
        {
            return Some(row.ownership_tag.clone());
        }
    }
    Some(existing_owned_rows[0].ownership_tag.clone())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn settle_client_acknowledgement(
    state: &ApiState,
    client: &dyn Downloader,
    plan: &FrozenDownloadPlan,
    op: &DownloadOpContext,
    current_op: &DownloadOperationRecord,
    frozen_dl_id: DownloaderId,
    endpoint_fingerprint: Option<String>,
    bytes_digest: Option<String>,
    verified_bytes: Option<i64>,
    existing_owned_rows: &[DownloadOwnershipRecord],
    matched_labelless_tag: Option<String>,
    final_paused: bool,
    added: ClientSubmitResult,
    done_now: i64,
) -> Result<(DownloadOutcome, Option<CreationReceipt>), DownloadSubmitError> {
    let (already_owned, resolved_hash, receipt, observed_reuse) = match added {
        ClientSubmitResult::Added {
            already_owned,
            info_hash,
            receipt,
        } => (already_owned, info_hash, receipt, None),
        ClientSubmitResult::ReusedOwned {
            info_hash,
            ownership_tag,
        } => (true, info_hash, None, Some(ownership_tag)),
        _ => unreachable!("matched an acknowledgement of submission or reuse"),
    };
    let historical = (observed_reuse.is_none() && already_owned && !is_qbit_submission(current_op))
        .then(|| {
            resolve_reused_historical_tag(
                client,
                &resolved_hash,
                existing_owned_rows,
                matched_labelless_tag,
            )
        })
        .flatten();
    let (reused_historical, effective_owner, qbit_receipt_owner) = if let Some(tag) =
        observed_reuse.as_deref()
    {
        // A same-hash owner discovered later is not evidence for this operation.
        let verified_owner = (current_op.info_hash.as_deref() == Some(resolved_hash.as_str())
            && existing_owned_rows.iter().any(|prior| {
                prior.ownership_tag == tag && qbit_reuse_matches_frozen_owner(current_op, prior)
            }))
        .then_some(tag);
        if verified_owner.is_none() {
            tracing::warn!(operation_id = %current_op.operation_id, "qBittorrent reuse acknowledged without matching ownership evidence");
        }
        (
            true,
            verified_owner,
            current_op.subscribe_id.and(verified_owner),
        )
    } else {
        // For qBittorrent Added refers to this operation's own exact tag;
        // only earlier adapter contracts need a separate reuse distinction.
        (
            historical.is_some(),
            Some(historical.as_deref().unwrap_or(&current_op.ownership_tag)),
            None,
        )
    };
    settle_added_outcome(
        state,
        client,
        plan,
        op,
        current_op,
        frozen_dl_id,
        endpoint_fingerprint,
        receipt,
        bytes_digest,
        verified_bytes,
        already_owned,
        reused_historical,
        effective_owner,
        qbit_receipt_owner,
        final_paused,
        resolved_hash,
        done_now,
    )
    .map(|(outcome, receipt)| (outcome, (!already_owned).then_some(receipt)))
}

#[allow(clippy::too_many_arguments)]
fn settle_added_outcome(
    state: &ApiState,
    client: &dyn Downloader,
    plan: &FrozenDownloadPlan,
    op: &DownloadOpContext,
    current_op: &DownloadOperationRecord,
    frozen_dl_id: DownloaderId,
    endpoint_fingerprint: Option<String>,
    receipt: Option<CreationReceipt>,
    bytes_digest: Option<String>,
    verified_bytes: Option<i64>,
    already_owned: bool,
    reused_existing_owned_tag: bool,
    effective_ownership_tag: Option<&str>,
    qbit_reused_owner: Option<&str>,
    final_paused: bool,
    resolved_hash: String,
    done_now: i64,
) -> Result<(DownloadOutcome, CreationReceipt), DownloadSubmitError> {
    if let Err(err) = client.remember_identity(&plan.torrent, &resolved_hash) {
        tracing::warn!(
            operation_id = %current_op.operation_id,
            info_hash = %resolved_hash,
            error = %err,
            "failed to remember downloader task identity"
        );
    }
    let provenance = if already_owned {
        DownloadProvenanceKind::ExistingOwned
    } else {
        DownloadProvenanceKind::CreatedFresh
    };
    let code = if already_owned {
        "existing_owned"
    } else {
        "submitted"
    };
    let ownership =
        (!reused_existing_owned_tag).then_some((DownloadOwnershipState::Owned, provenance));
    let fresh_creation_proof = build_fresh_creation_proof(
        state,
        client,
        frozen_dl_id,
        &resolved_hash,
        &current_op.ownership_tag,
        receipt.as_ref(),
        already_owned,
        reused_existing_owned_tag,
    );
    let effective_receipt = CreationReceipt {
        endpoint: receipt
            .as_ref()
            .and_then(|r| r.endpoint.clone())
            .or(endpoint_fingerprint)
            .or_else(|| current_op.endpoint_fingerprint.clone()),
        session_id: receipt.as_ref().and_then(|r| r.session_id.clone()),
        task_instance_id: receipt.and_then(|r| r.task_instance_id),
    };
    let boost_task_fact = effective_ownership_tag.and_then(|tag| {
        build_added_boost_task_fact(
            state,
            plan,
            op,
            current_op,
            frozen_dl_id,
            tag,
            final_paused,
            verified_bytes,
            &resolved_hash,
            done_now,
        )
    });

    reconcile_outcome_with_boost(
        state,
        current_op,
        frozen_dl_id,
        DownloadOperationState::Submitted,
        Some(resolved_hash.clone()),
        Some(&effective_receipt),
        fresh_creation_proof,
        qbit_reused_owner,
        Some(code.to_string()),
        None,
        ownership,
        boost_task_fact,
        bytes_digest.clone(),
        verified_bytes,
        Some(&plan.torrent.title),
        done_now,
    )?;
    if let Some(sub_id) = plan.subscribe_id {
        resolve_active_subscribe_defer(&state.store, sub_id, &plan.torrent.enclosure, done_now);
    }
    Ok((
        DownloadOutcome::Submitted {
            operation_id: op.operation_id,
            downloader_id: Some(frozen_dl_id),
            info_hash: Some(resolved_hash),
            bytes_digest: current_op.bytes_digest.clone().or(bytes_digest),
            verified_total_bytes: verified_bytes,
            already_owned,
        },
        effective_receipt,
    ))
}
