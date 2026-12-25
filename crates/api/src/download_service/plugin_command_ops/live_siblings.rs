//! Resolve live and disabled sibling evidence once for both preview and execution.
use super::{ActiveSiblings, ProtectedSiblingRoots, is_active_boost_task_state};
use crate::{delivery, management::ApiState};
use domain::DownloaderId;
use std::collections::HashSet;
use store::download_operations::{BoostProtectionSets, BoostTaskFactRecord};

pub(crate) fn normalize_task_file_path(
    save_path: &str,
    file: &std::path::Path,
    path_maps: &[downloader::PathMap],
) -> String {
    crate::download_service::task_file_paths::resolve_task_file_path_lossy(
        save_path, file, path_maps,
    )
}

fn sibling_downloader_ids(
    downloaders: &[store::DownloaderRow],
    targets: &[BoostTaskFactRecord],
    active: &ActiveSiblings,
) -> HashSet<DownloaderId> {
    let mut downloader_ids: HashSet<_> = targets
        .iter()
        .map(|t| t.downloader_id)
        .chain(active.downloader_ids())
        .chain(
            downloaders
                .iter()
                .filter(|row| row.enabled)
                .map(|row| row.id),
        )
        .collect();
    if !downloaders.iter().any(|row| row.enabled && row.is_default) {
        downloader_ids.insert(DownloaderId::from_uuid(uuid::Uuid::nil()));
    }
    downloader_ids
}

pub(crate) fn extend_sibling_paths_from_live_downloaders(
    state: &ApiState,
    downloaders: &[store::DownloaderRow],
    targets: &[BoostTaskFactRecord],
    active: &ActiveSiblings,
    protections: &BoostProtectionSets,
    cached_downloader: Option<DownloaderId>,
    sibling_paths: &mut HashSet<String>,
) -> Result<ProtectedSiblingRoots, downloader::DownloaderError> {
    let mut protected = active.protected_roots();
    let excluded_target_hashes: HashSet<_> = targets
        .iter()
        .filter(|t| is_active_boost_task_state(t.state) && !t.info_hash.trim().is_empty())
        .map(|t| (t.downloader_id, t.info_hash.trim().to_ascii_lowercase()))
        .collect();
    for dl_id in sibling_downloader_ids(downloaders, targets, active) {
        // Auto-eviction has already read and checked the selected client's
        // endpoint and paths. Do not query that downloader twice.
        if cached_downloader == Some(dl_id) {
            continue;
        }
        let dl_row = state
            .store
            .get_downloader(dl_id)
            .map_err(|e| downloader::DownloaderError::Message(e.to_string()))?;
        let has_active = active.ordinary.contains(&dl_id)
            || active.hashes.iter().any(|(id, hash)| {
                *id == dl_id && !excluded_target_hashes.contains(&(dl_id, hash.clone()))
            });
        let is_nil_fallback = dl_id.as_uuid().is_nil() && dl_row.is_none();
        if !is_nil_fallback && dl_row.as_ref().is_none_or(|row| !row.enabled) {
            if has_active {
                protected.protect(dl_row.as_ref(), active);
            }
            continue;
        }
        let client = match delivery::frozen_client_for_store_id(
            &state.store,
            &state.downloader,
            Some(dl_id),
        ) {
            Ok(client) => client,
            Err(err) if dl_row.as_ref().is_some_and(|r| r.enabled) => return Err(err),
            Err(_) => {
                if has_active {
                    protected.protect(None, active);
                }
                continue;
            }
        };
        // Only the actual frozen connection can vouch for an ordinary
        // delivery. A new client at the same logical ID may be empty.
        if active.ordinary.contains(&dl_id)
            && !protections.ordinary_endpoint_matches(dl_id, client.endpoint().as_deref())
        {
            protected.unknown = true;
            continue;
        }
        let path_maps = client
            .path_maps()
            .or_else(|| dl_row.as_ref().map(|r| r.path_maps.as_slice()))
            .unwrap_or(&[]);
        let mut other_hashes: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        let snaps = match client.task_snapshots() {
            Ok(snaps) => snaps,
            Err(err)
                if is_nil_fallback && err.to_string().contains("missing default Downloader") =>
            {
                if has_active {
                    protected.protect(None, active);
                }
                continue;
            }
            Err(err) => return Err(err),
        };
        for snap in snaps {
            let h = snap.info_hash.trim().to_ascii_lowercase();
            if !h.is_empty() && !excluded_target_hashes.contains(&(dl_id, h.clone())) {
                other_hashes.insert(h, snap.name);
            }
        }
        for (sib_dl, sib_h) in &active.hashes {
            if *sib_dl == dl_id
                && !sib_h.is_empty()
                && !excluded_target_hashes.contains(&(dl_id, sib_h.clone()))
            {
                other_hashes.entry(sib_h.clone()).or_default();
            }
        }
        for (hash, snap_name) in other_hashes {
            let Some(fset) = client.task_files_by_hash(&hash)? else {
                continue;
            };
            if !fset.files.is_empty() {
                for file in &fset.files {
                    sibling_paths.insert(normalize_task_file_path(
                        &fset.save_path,
                        &file.path,
                        path_maps,
                    ));
                }
            } else if !fset.save_path.trim().is_empty() && !snap_name.trim().is_empty() {
                let joined = std::path::Path::new(&fset.save_path).join(snap_name.trim());
                let mapped = downloader::apply_maps(&joined, path_maps);
                sibling_paths.insert(mapped.to_string_lossy().into_owned());
            }
        }
    }
    Ok(protected)
}
