//! Pending ↔ Downloader reconciliation shared by the task center and the
//! background Transfer job (H3): a pending row whose task provably vanished
//! from its (reachable) client for longer than the grace period is released.

use std::collections::HashMap;

use domain::DownloaderId;

use crate::management::ApiState;

/// Grace period after submission before an absent task counts as gone.
pub(crate) const ABSENT_CLEANUP_GRACE_SECS: i64 = 15 * 60;

/// D-M3: matching that also accepts the persisted info hash, so a task whose
/// ownership tags were stripped (or never existed) is still recognised.
pub(crate) fn snapshot_matches_pending_with_hash(
    torrent: &domain::Torrent,
    stored_hash: Option<&str>,
    snapshot: &downloader::TaskSnapshot,
) -> bool {
    match stored_hash {
        Some(hash) => snapshot.info_hash.eq_ignore_ascii_case(hash),
        None => snapshot_matches_pending(torrent, snapshot),
    }
}

pub(crate) fn snapshot_matches_pending(
    torrent: &domain::Torrent,
    snapshot: &downloader::TaskSnapshot,
) -> bool {
    if let Some(hash) = downloader::magnet_info_hash(&torrent.enclosure) {
        return !snapshot.info_hash.is_empty() && snapshot.info_hash.eq_ignore_ascii_case(&hash);
    }
    // HTTP enclosures are identified only by their per-torrent ownership tag,
    // and `owned_tags` is the one place clients report it. `tag` carries the
    // generic task marker, so matching on it would claim a torrent from a marker
    // spelling instead of from proven ownership.
    let owned = downloader::ownership_tag(&torrent.enclosure);
    snapshot.owned_tags.iter().any(|tag| tag == &owned)
}

/// Whether absence of `torrent` among `snapshots` is evidence it is gone.
/// A magnet is matched by info hash, so a reachable client always proves it.
/// An HTTP enclosure needs ownership tags to be visible on this client: if
/// the client reports tasks but none carries any ownership tag (tags stripped,
/// unsupported labels, …) its absence proves nothing and must not delete rows.
pub(crate) fn absence_is_provable(
    torrent: &domain::Torrent,
    snapshots: &[downloader::TaskSnapshot],
) -> bool {
    // Review M-2 / L-8: an empty list (client just restarted and has not
    // loaded its torrents, wrong instance) is no evidence for any torrent.
    if snapshots.is_empty() {
        return false;
    }
    // A magnet's hash proves absence once the client reports tasks.
    if downloader::magnet_info_hash(&torrent.enclosure).is_some() {
        return true;
    }
    snapshots
        .iter()
        .any(|s| !s.owned_tags.is_empty() || s.tag.starts_with(downloader::OWNED_TAG_PREFIX))
}

/// Review M-1: `is_absent_and_stale` that also honours the persisted info
/// hash (D-M3). Shared by the task center and the background reconcile.
pub(crate) fn is_absent_and_stale_with_hash(
    item: &store::PendingDownload,
    hash: Option<&str>,
    snapshots: Option<&[downloader::TaskSnapshot]>,
    now: i64,
) -> bool {
    let Some(snapshots) = snapshots else {
        return false;
    };
    let matched = snapshots
        .iter()
        .any(|snapshot| snapshot_matches_pending_with_hash(&item.torrent, hash, snapshot));
    !matched
        && absence_is_provable(&item.torrent, snapshots)
        && item
            .submitted_at
            .is_some_and(|ts| now - ts >= ABSENT_CLEANUP_GRACE_SECS)
}

/// Observe Downloader tasks without a Subscribe guard, then revalidate and
/// apply the owned observations under a short decision guard.
pub(crate) fn reconcile_subscribe(
    state: &ApiState,
    expected: &domain::Subscribe,
    pending: Vec<store::ObservedPending>,
) -> Vec<store::ObservedPending> {
    let subscribe_id = expected.id;
    let mut snapshots: HashMap<
        (Option<DownloaderId>, Option<String>),
        Option<Vec<downloader::TaskSnapshot>>,
    > = HashMap::new();
    for row in &pending {
        let item = &row.pending;
        snapshots.entry((item.downloader_id, row.endpoint.clone())).or_insert_with(|| {
            let client = crate::delivery::frozen_client_for_id(state, item.downloader_id).ok()?;
            if !crate::download_service::client_matches_expected_endpoint(client.as_ref(), row.endpoint.as_deref()) {
                return None;
            }
            match client.task_snapshots() {
                Ok(list) => Some(list),
                Err(error) => {
                    tracing::warn!(downloader = ?item.downloader_id, %error, "读取下载器任务快照失败，跳过后台对账");
                    None
                }
            }
        });
    }
    let guard = state.subscribe_guard(subscribe_id);
    let _guard = guard.lock();
    if state.subscribe_is_deleting(subscribe_id) {
        return Vec::new();
    }
    match state.store.get_subscribe(subscribe_id) {
        Ok(Some(current)) if current == *expected => {}
        Ok(_) => return Vec::new(),
        Err(error) => {
            tracing::error!(%subscribe_id, %error, "重新验证对账 Subscribe 失败");
            return Vec::new();
        }
    }
    let now = crate::job_loop::unix_now();
    let stall_cutoff = now - stalled_timeout_secs(state);
    let mut kept = Vec::with_capacity(pending.len());
    for row in pending {
        let item = &row.pending;
        if !state
            .store
            .observed_pending_is_current(subscribe_id, &row)
            .unwrap_or(false)
        {
            continue;
        }
        let list = snapshots
            .get(&(item.downloader_id, row.endpoint.clone()))
            .and_then(|s| s.as_deref());
        let hash = row.info_hash.as_deref();
        if is_absent_and_stale_with_hash(item, hash, list, now) {
            match state.store.delete_observed_pending(subscribe_id, &row) {
                Ok(true) => {
                    tracing::info!(%subscribe_id, torrent = %item.torrent.title,
                        "后台对账：种子已不在下载器且超过宽限期，释放 pending");
                    continue;
                }
                Ok(false) => continue,
                Err(error) => tracing::error!(%subscribe_id, %error, "后台对账删除 pending 失败"),
            }
        }
        if let Some(snapshot) = list
            .into_iter()
            .flatten()
            .find(|s| snapshot_matches_pending_with_hash(&item.torrent, hash, s))
            && snapshot.progress < 1.0
        {
            match state.store.observe_pending_progress(
                subscribe_id,
                &row,
                snapshot.progress,
                now,
                stall_cutoff,
            ) {
                Ok(true) => {
                    tracing::warn!(%subscribe_id, torrent = %item.torrent.title,
                        "下载长时间无进度：标记 stalled 并释放占位（不删除下载器任务）");
                    continue;
                }
                Ok(false) => {}
                Err(error) => tracing::warn!(%subscribe_id, %error, "记录下载进度失败"),
            }
        }
        kept.push(row);
    }
    kept
}

/// H3 stalled: default days without progress before a pending is released.
pub(crate) const DEFAULT_STALLED_TIMEOUT_DAYS: i64 = 7;

fn stalled_timeout_secs(state: &ApiState) -> i64 {
    let days = state
        .store
        .get_setting(crate::settings_keys::SUBSCRIBE_STALLED_TIMEOUT_DAYS)
        .ok()
        .flatten()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|d| *d > 0)
        .unwrap_or(DEFAULT_STALLED_TIMEOUT_DAYS);
    days * 86_400
}

#[cfg(test)]
mod tests {
    use super::{ABSENT_CLEANUP_GRACE_SECS, is_absent_and_stale_with_hash};

    fn is_absent_and_stale(
        item: &store::PendingDownload,
        snapshots: Option<&[downloader::TaskSnapshot]>,
        now: i64,
    ) -> bool {
        is_absent_and_stale_with_hash(item, None, snapshots, now)
    }

    fn pending(enclosure: &str, submitted_at: i64) -> store::PendingDownload {
        store::PendingDownload {
            torrent: domain::Torrent {
                site_id: domain::SiteId::new(),
                title: "The.Matrix.1999.2160p".into(),
                enclosure: enclosure.into(),
                size_bytes: None,
                seeders: None,
                free: false,
                hr: None,
                imdb_id: None,
                id: None,
                leechers: None,
                snatched: None,
                upload_time: None,
                detail_url: None,
                category: None,
                poster_url: None,
                free_2x: false,
                free_until: None,
            },
            release_override: None,
            downloader_id: None,
            submitted_at: Some(submitted_at),
        }
    }

    fn owned_snapshot(enclosure: &str) -> downloader::TaskSnapshot {
        downloader::TaskSnapshot {
            tag: downloader::TASK_TAG.into(),
            owned_tags: vec![downloader::ownership_tag(enclosure)],
            ..Default::default()
        }
    }

    #[test]
    fn absent_needs_reachable_client_proof_and_grace() {
        let now = 10_000;
        let old = now - ABSENT_CLEANUP_GRACE_SECS;
        let fresh = now - 60;
        let mine = "https://pt.example/download.php?id=1";
        let other = [owned_snapshot("https://pt.example/download.php?id=2")];
        assert!(is_absent_and_stale(&pending(mine, old), Some(&other), now));
        assert!(
            !is_absent_and_stale(&pending(mine, fresh), Some(&other), now),
            "grace"
        );
        assert!(
            !is_absent_and_stale(&pending(mine, old), None, now),
            "unreachable"
        );
        assert!(
            !is_absent_and_stale(&pending(mine, old), Some(&[owned_snapshot(mine)]), now),
            "present"
        );
        let generic = [downloader::TaskSnapshot {
            tag: downloader::TASK_TAG.into(),
            ..Default::default()
        }];
        assert!(
            !is_absent_and_stale(&pending(mine, old), Some(&generic), now),
            "unprovable"
        );
    }
}
