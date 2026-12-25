use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use domain::{DownloaderId, SiteId};
use plugin_api::BoostDisk;
use store::download_operations::{BoostProtectionSets, BoostSnapshotFacts};
use store::{Db, DownloaderRow, Store};

use super::snapshot::{
    BrushStateDto, ProbedDownloaderMetrics, SnapshotQuery, build_boost_snapshot_view,
};
use crate::job_loop::unix_now;
use crate::management::ApiState;
use crate::plugins::PluginServiceError;

fn sum_i64(mut iter: impl Iterator<Item = i64>) -> Result<i64, store::StoreError> {
    iter.try_fold(0i64, i64::checked_add)
        .ok_or(store::StoreError::Plugin(
            store::plugins::PluginError::QuotaExceeded,
        ))
}

pub(super) fn read_db_snapshot(
    store: &Store,
    query: &SnapshotQuery<'_>,
) -> Result<DbSnapshotData, PluginServiceError> {
    let Some(plugin) = store.get_plugin(query.plugin_id)? else {
        return Err(PluginServiceError::not_found(
            "plugin.missing",
            "plugin not found",
        ));
    };
    store
        .with_read_snapshot(
            &[Db::Library, Db::App, Db::Subscribe],
            Duration::from_secs(2),
            || {
                let downloaders = store.list_downloaders()?;
                let is_scoped =
                    query.allowed_sites.is_some() || query.allowed_downloaders.is_some();
                let last_cycle = if is_scoped {
                    None
                } else {
                    store
                        .issue_plugin_state_authority(&plugin, None)
                        .ok()
                        .and_then(|auth| {
                            store
                                .plugin_state_get(
                                    &auth,
                                    store::plugins::PluginStateKind::Kv,
                                    "last_cycle",
                                )
                                .ok()
                                .flatten()
                        })
                        .and_then(|entry| serde_json::from_slice(entry.value.as_bytes()).ok())
                };
                let mut facts = store.get_boost_snapshot_for_plugin(
                    query.plugin_id,
                    query.site_ids,
                    query.downloader_ids,
                )?;
                if let Some(allowed_s) = query.allowed_sites {
                    facts
                        .reservations
                        .retain(|r| r.site_id.is_some_and(|s| allowed_s.contains(&s)));
                    facts
                        .tasks
                        .retain(|t| t.site_id.is_some_and(|s| allowed_s.contains(&s)));
                }
                if let Some(allowed_d) = query.allowed_downloaders {
                    facts
                        .reservations
                        .retain(|r| allowed_d.contains(&r.downloader_id));
                    facts.tasks.retain(|t| allowed_d.contains(&t.downloader_id));
                }
                facts.reserved_bytes = sum_i64(
                    facts
                        .reservations
                        .iter()
                        .filter(|r| {
                            matches!(
                                r.stage,
                                store::download_operations::BoostReservationStage::Final
                                    | store::download_operations::BoostReservationStage::UnknownHeld
                            )
                        })
                        .map(|r| r.reserved_bytes),
                )?;
                facts.used_bytes = sum_i64(facts.tasks.iter().map(|t| t.occupied_bytes))?;
                facts.retained_file_bytes = sum_i64(facts.tasks.iter().map(|t| t.retained_bytes))?;
                let protections = store.load_boost_protection_sets()?;
                Ok(DbSnapshotData {
                    facts,
                    downloaders,
                    protections,
                    last_cycle,
                })
            },
        )
        .map_err(PluginServiceError::Store)?
        .map_err(PluginServiceError::Store)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProtectionMatchMode {
    /// Ledger-only views compare persisted path keys without touching the filesystem.
    PersistedOnly,
    /// Live diagnostics and delete verification resolve canonical real paths off-lock.
    LiveCanonical,
}

pub(super) struct DbSnapshotData {
    pub(super) facts: BoostSnapshotFacts,
    pub(super) downloaders: Vec<DownloaderRow>,
    pub(super) protections: BoostProtectionSets,
    pub(super) last_cycle: Option<serde_json::Value>,
}

pub(super) fn key_or_non_root_ancestor_in_set(key: &str, set: &HashSet<String>) -> bool {
    let mut cur = Path::new(key);
    loop {
        if cur.parent().is_none() {
            return false;
        }
        if let Some(s) = cur.to_str()
            && !s.is_empty()
            && set.contains(s)
        {
            return true;
        }
        let Some(parent) = cur.parent() else {
            return false;
        };
        cur = parent;
    }
}

/// Pure persisted path-key matching with zero filesystem IO (safe on Tokio worker threads).
pub(crate) fn path_is_in_set_persisted(path: &str, set: &HashSet<String>) -> bool {
    if set.is_empty() || path.trim().is_empty() {
        return false;
    }
    let trimmed = path.trim_end_matches('/');
    if !trimmed.is_empty() && (set.contains(path) || set.contains(trimmed)) {
        return true;
    }
    let norm = store::path_key::normalize_path_key(path);
    key_or_non_root_ancestor_in_set(&norm, set)
}

/// Ledger-only Boost snapshot for UI queries: reads a single local DB snapshot
/// (preserving tasks, quotas, reservations, and `last_cycle` on global scope only)
/// without probing live downloaders, touching the network, or resolving filesystem paths.
pub(crate) async fn query_boost_snapshot(
    state: &ApiState,
    plugin_id: &str,
    site_id: Option<SiteId>,
    downloader_id: Option<DownloaderId>,
    allowed_sites: Option<HashSet<SiteId>>,
    allowed_downloaders: Option<HashSet<DownloaderId>>,
) -> Result<BrushStateDto, PluginServiceError> {
    let pid = plugin_id.to_string();
    let sids: Vec<SiteId> = site_id.into_iter().collect();
    let dl_ids: Vec<DownloaderId> = downloader_id.into_iter().collect();
    let is_scoped = allowed_sites.is_some() || allowed_downloaders.is_some();
    let st_read = state.clone();
    let mut db = tokio::task::spawn_blocking(move || {
        read_db_snapshot(
            &st_read.store,
            &SnapshotQuery {
                plugin_id: &pid,
                site_ids: &sids,
                downloader_ids: &dl_ids,
                allowed_sites: allowed_sites.as_ref(),
                allowed_downloaders: allowed_downloaders.as_ref(),
            },
        )
    })
    .await
    .map_err(|e| PluginServiceError::Io(e.to_string()))??;
    let last_cycle = if is_scoped {
        None
    } else {
        db.last_cycle.take()
    };
    let observed_at = u64::try_from(unix_now()).unwrap_or(0);
    let view = build_boost_snapshot_view(
        &db,
        ProbedDownloaderMetrics {
            snap_by_dl: HashMap::new(),
            owned_live_hashes: HashSet::new(),
            files_by_task: HashMap::new(),
            disk: BoostDisk {
                available_bytes: None,
                observed_at,
                status: "unknown".to_string(),
            },
        },
        ProtectionMatchMode::PersistedOnly,
    );
    let mut dto = BrushStateDto::from(&view);
    dto.last_cycle = last_cycle;
    Ok(dto)
}
