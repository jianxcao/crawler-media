use domain::DownloaderId;
use store::download_operations::BoostTaskFactRecord;
use store::{
    BoostProtectionState, BoostTaskState, DownloadOwnershipState, RecordDownloadOwnershipInput,
    UpsertBoostTaskFactInput,
};

use crate::delivery;
use crate::download_service::client_matches_expected_endpoint;
use crate::download_service::helpers::{LabellessEvidenceMatch, compare_receipt_against_live};
use crate::download_service::plugin_command_delete::{DeleteObservation, observe_pending_delete};
use crate::download_service::task_delete_boost::{
    parse_delete_intent, settle_deleted_boost_fact_from_intent,
};
use crate::management::ApiState;

fn resolve_synced_protection(
    tf: &BoostTaskFactRecord,
    now: i64,
) -> (BoostProtectionState, Option<String>) {
    if tf.protection_state == BoostProtectionState::Protected
        && tf.protection_reason.as_deref() == Some("hold-active")
        && tf.hold_until.is_none_or(|h| h <= now)
    {
        if tf.hr_active == Some(true) || tf.hr_until.is_some_and(|u| u > now) {
            return (BoostProtectionState::Protected, Some("hr-active".into()));
        }
        if tf.hr_active == Some(false) {
            return (BoostProtectionState::Eligible, None);
        }
        return (BoostProtectionState::Unknown, Some("hr-unknown".into()));
    }
    (tf.protection_state, tf.protection_reason.clone())
}

pub(crate) fn live_snapshot_matches_ownership(
    client: &dyn downloader::Downloader,
    supports_labels: bool,
    tf: &BoostTaskFactRecord,
    own: Option<&store::DownloadOwnershipRecord>,
    live: &downloader::TaskSnapshot,
) -> bool {
    if !supports_labels {
        let Some(own) = own else {
            return false;
        };
        let Ok(query) = client.query_task_status(&tf.info_hash, &tf.ownership_tag) else {
            return false;
        };
        if !query.exists {
            return false;
        }
        return matches!(
            compare_receipt_against_live(
                own.endpoint_fingerprint.as_deref(),
                own.session_id.as_deref(),
                own.task_instance_id.as_deref(),
                client.endpoint().as_deref(),
                query.session_id.as_deref(),
                query.task_instance_id.as_deref(),
            ),
            LabellessEvidenceMatch::Matched(_)
        );
    }
    let expected = tf.ownership_tag.trim();
    if expected.is_empty() {
        return false;
    }
    if live.owned_tags.iter().any(|t| t.trim() == expected)
        || live.user_tags.iter().any(|t| t.trim() == expected)
    {
        return true;
    }
    if expected.starts_with("cm-op:") || expected.starts_with(downloader::OWNED_TAG_PREFIX) {
        return false;
    }
    client
        .query_task_status(&tf.info_hash, expected)
        .is_ok_and(|q| q.exists && q.owned_by_tag)
}

fn next_live_state(
    client: Option<&dyn downloader::Downloader>,
    supports_labels: bool,
    tf: &BoostTaskFactRecord,
    own: Option<&store::DownloadOwnershipRecord>,
    snaps: Option<&[downloader::TaskSnapshot]>,
) -> Option<(BoostTaskState, i64, i64)> {
    match tf.state {
        BoostTaskState::Downloading | BoostTaskState::Seeding | BoostTaskState::Paused => {
            let (client, snaps) = (client?, snaps?);
            if !client_matches_expected_endpoint(
                client,
                own.and_then(|o| o.endpoint_fingerprint.as_deref()),
            ) {
                return None;
            }
            if let Some(live) = snaps
                .iter()
                .find(|s| s.info_hash.eq_ignore_ascii_case(&tf.info_hash))
            {
                let st = if live_snapshot_matches_ownership(client, supports_labels, tf, own, live)
                {
                    if live.state.starts_with("paused") || live.state.starts_with("stopped") {
                        BoostTaskState::Paused
                    } else if live.progress >= 1.0 {
                        BoostTaskState::Seeding
                    } else {
                        BoostTaskState::Downloading
                    }
                } else {
                    tf.state
                };
                Some((st, tf.occupied_bytes, tf.retained_bytes))
            } else if client
                .query_task_status(&tf.info_hash, &tf.ownership_tag)
                .is_ok_and(|q| !q.exists)
            {
                tracing::info!(
                    task_fact_id = %tf.task_fact_id,
                    info_hash = %tf.info_hash,
                    "boost task missing from downloader; reconciling to cleaned"
                );
                Some((BoostTaskState::Cleaned, 0, 0))
            } else {
                Some((tf.state, tf.occupied_bytes, tf.retained_bytes))
            }
        }
        BoostTaskState::RetainedOnly => Some((
            BoostTaskState::RetainedOnly,
            tf.occupied_bytes,
            tf.retained_bytes,
        )),
        _ => None,
    }
}

pub(crate) fn mark_externally_deleted_ownership(
    state: &ApiState,
    tf: &BoostTaskFactRecord,
    now: i64,
) {
    match state
        .store
        .get_download_ownership(tf.downloader_id, &tf.ownership_tag)
    {
        Ok(Some(own)) if own.ownership_state != DownloadOwnershipState::Deleted => {
            if let Err(err) = state
                .store
                .record_download_ownership(&RecordDownloadOwnershipInput {
                    downloader_id: own.downloader_id,
                    ownership_tag: own.ownership_tag,
                    info_hash: own.info_hash,
                    operation_id: own.operation_id,
                    subscribe_id: own.subscribe_id,
                    plugin_id: own.plugin_id,
                    subject: own.subject,
                    site_id: own.site_id,
                    enclosure: own.enclosure,
                    ownership_state: DownloadOwnershipState::Deleted,
                    provenance_kind: own.provenance_kind,
                    verified_bytes: own.verified_bytes,
                    bytes_digest: own.bytes_digest,
                    endpoint_fingerprint: own.endpoint_fingerprint,
                    session_id: own.session_id,
                    task_instance_id: own.task_instance_id,
                    fresh_creation_proof: None,
                    now_utc: now,
                })
            {
                tracing::warn!(
                    task_fact_id = %tf.task_fact_id,
                    ownership_tag = %tf.ownership_tag,
                    error = %err,
                    "failed to mark externally deleted boost ownership as deleted"
                );
            }
        }
        Ok(_) => {}
        Err(err) => {
            tracing::warn!(
                task_fact_id = %tf.task_fact_id,
                ownership_tag = %tf.ownership_tag,
                error = %err,
                "failed to load ownership row for externally deleted boost task"
            );
        }
    }
}

fn settle_awaiting_delete_intent(
    state: &ApiState,
    tf: &BoostTaskFactRecord,
    meta: serde_json::Value,
    intent: crate::download_service::task_delete_boost::DeleteTaskIntent,
    now: i64,
) -> bool {
    match settle_deleted_boost_fact_from_intent(&state.store, tf, meta, intent, true, now) {
        Ok(after) if after.state != tf.state || after.revision != tf.revision => {
            if after.state == BoostTaskState::Cleaned {
                mark_externally_deleted_ownership(state, tf, now);
            }
            true
        }
        Ok(_) => false,
        Err(err) => {
            tracing::warn!(
                task_fact_id = %tf.task_fact_id,
                info_hash = %tf.info_hash,
                error = %err,
                "failed to settle awaiting boost delete intent during sync"
            );
            false
        }
    }
}

fn settle_pending_delete_intent(
    state: &ApiState,
    client: &dyn downloader::Downloader,
    tf: &BoostTaskFactRecord,
    own: Option<&store::DownloadOwnershipRecord>,
    snaps: Option<&[downloader::TaskSnapshot]>,
    meta: serde_json::Value,
    intent: crate::download_service::task_delete_boost::DeleteTaskIntent,
    now: i64,
) -> bool {
    if observe_pending_delete(client, tf, own, &intent, snaps) != DeleteObservation::Absent {
        return false;
    }
    let effective_delete_files = intent.delete_files;
    match settle_deleted_boost_fact_from_intent(
        &state.store,
        tf,
        meta,
        intent,
        effective_delete_files,
        now,
    ) {
        Ok(after) => {
            if after.state == BoostTaskState::Cleaned {
                mark_externally_deleted_ownership(state, tf, now);
            }
            true
        }
        Err(err) => {
            tracing::warn!(
                task_fact_id = %tf.task_fact_id,
                info_hash = %tf.info_hash,
                error = %err,
                "failed to settle pending boost delete intent during sync"
            );
            false
        }
    }
}

fn persist_synced_task_fact(
    state: &ApiState,
    tf: &BoostTaskFactRecord,
    next_state: BoostTaskState,
    next_occupied: i64,
    next_retained: i64,
    now: i64,
) -> bool {
    let (next_prot, next_reason) = resolve_synced_protection(tf, now);
    if next_state == tf.state
        && next_occupied == tf.occupied_bytes
        && next_retained == tf.retained_bytes
        && next_prot == tf.protection_state
        && next_reason == tf.protection_reason
    {
        return false;
    }
    match state
        .store
        .upsert_boost_task_fact(&UpsertBoostTaskFactInput {
            task_fact_id: tf.task_fact_id.clone(),
            plugin_id: tf.plugin_id.clone(),
            quota_key: tf.quota_key.clone(),
            downloader_id: tf.downloader_id,
            ownership_tag: tf.ownership_tag.clone(),
            info_hash: tf.info_hash.clone(),
            site_id: tf.site_id,
            state: next_state,
            occupied_bytes: next_occupied,
            retained_bytes: next_retained,
            hr_active: tf.hr_active,
            hr_until: tf.hr_until,
            hold_until: tf.hold_until,
            free_until: tf.free_until,
            protection_state: next_prot,
            protection_reason: next_reason,
            observed_at: now,
            expected_revision: Some(tf.revision),
            now_utc: now,
        }) {
        Ok(_) => {
            if next_state == BoostTaskState::Cleaned {
                mark_externally_deleted_ownership(state, tf, now);
            }
            true
        }
        Err(err) => {
            tracing::warn!(
                task_fact_id = %tf.task_fact_id,
                info_hash = %tf.info_hash,
                error = %err,
                "failed to persist synced boost task fact"
            );
            false
        }
    }
}

pub(crate) fn sync_live_task_facts(
    state: &ApiState,
    dl_id: DownloaderId,
    tasks: &[BoostTaskFactRecord],
    now: i64,
) -> usize {
    let client =
        delivery::frozen_client_for_store_id(&state.store, &state.downloader, Some(dl_id)).ok();
    let supports_labels = client.as_ref().is_some_and(|c| c.supports_labels());
    let snaps = client.as_ref().and_then(|c| c.task_snapshots().ok());
    let mut updated = 0usize;
    for tf in tasks {
        if tf.state == BoostTaskState::RetainedOnly
            && let Some((meta, intent)) = parse_delete_intent(tf)
            && intent.delete_files
            && intent.status == "awaiting_file_removal"
        {
            if settle_awaiting_delete_intent(state, tf, meta, intent, now) {
                updated += 1;
            }
            continue;
        }
        let own = match state
            .store
            .get_download_ownership(tf.downloader_id, &tf.ownership_tag)
        {
            Ok(own) => own,
            Err(err) => {
                tracing::warn!(
                    task_fact_id = %tf.task_fact_id,
                    info_hash = %tf.info_hash,
                    error = %err,
                    "failed to load ownership record during boost sync"
                );
                continue;
            }
        };
        if matches!(
            tf.state,
            BoostTaskState::Downloading | BoostTaskState::Seeding | BoostTaskState::Paused
        ) && let Some((meta, intent)) = parse_delete_intent(tf)
            && intent.status == "pending"
        {
            if let Some(live_client) = client.as_deref()
                && settle_pending_delete_intent(
                    state,
                    live_client,
                    tf,
                    own.as_ref(),
                    snaps.as_deref(),
                    meta,
                    intent,
                    now,
                )
            {
                updated += 1;
            }
            continue;
        }
        let Some((next_state, next_occupied, next_retained)) = next_live_state(
            client.as_deref(),
            supports_labels,
            tf,
            own.as_ref(),
            snaps.as_deref(),
        ) else {
            continue;
        };
        if persist_synced_task_fact(state, tf, next_state, next_occupied, next_retained, now) {
            updated += 1;
        }
    }
    updated
}
