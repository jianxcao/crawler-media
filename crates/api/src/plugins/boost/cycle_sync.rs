use domain::DownloaderId;
use store::download_operations::BoostTaskFactRecord;
use store::{BoostProtectionState, BoostTaskState, UpsertBoostTaskFactInput};

use crate::delivery;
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

fn live_snapshot_matches_ownership(
    client: &dyn downloader::Downloader,
    supports_labels: bool,
    tf: &BoostTaskFactRecord,
    live: &downloader::TaskSnapshot,
) -> bool {
    if !supports_labels {
        return true;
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
    client: &dyn downloader::Downloader,
    supports_labels: bool,
    tf: &BoostTaskFactRecord,
    snaps: &[downloader::TaskSnapshot],
) -> Option<(BoostTaskState, i64, i64)> {
    match tf.state {
        BoostTaskState::Downloading | BoostTaskState::Seeding | BoostTaskState::Paused => {
            if let Some(live) = snaps
                .iter()
                .find(|s| s.info_hash.eq_ignore_ascii_case(&tf.info_hash))
            {
                let st = if live_snapshot_matches_ownership(client, supports_labels, tf, live) {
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

pub(super) fn sync_live_task_facts(
    state: &ApiState,
    dl_id: DownloaderId,
    tasks: &[BoostTaskFactRecord],
    now: i64,
) -> usize {
    let Ok(client) = delivery::client_for_store_id(&state.store, &state.downloader, Some(dl_id))
    else {
        return 0;
    };
    let supports_labels = client.supports_labels();
    let Ok(snaps) = client.task_snapshots() else {
        return 0;
    };
    let mut updated = 0usize;
    for tf in tasks {
        let Some((next_state, next_occupied, next_retained)) =
            next_live_state(client.as_ref(), supports_labels, tf, &snaps)
        else {
            continue;
        };
        let (next_prot, next_reason) = resolve_synced_protection(tf, now);
        if next_state != tf.state
            || next_occupied != tf.occupied_bytes
            || next_retained != tf.retained_bytes
            || next_prot != tf.protection_state
            || next_reason != tf.protection_reason
        {
            let _ = state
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
                });
            updated += 1;
        }
    }
    updated
}
