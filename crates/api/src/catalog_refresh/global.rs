//! Unified global `catalog_refresh` execution over recent, ongoing TV, and
//! active-subscribe candidates.
use std::collections::{BTreeMap, HashSet};

use domain::{FileCoverage, FilePublication, Media, MediaId, MediaKind};
use store::CatalogRefreshCandidate;

use crate::management::ApiState;
use crate::scrape_store::ScrapeStoreExt;

use super::{mirror_flags, refresh_media_identity_and_work, refresh_movie_sidecars};

pub(super) fn run_global_refresh(state: &ApiState) -> Result<(), String> {
    let effective = state
        .store
        .as_ref()
        .get_scrape_config()
        .map_err(|e| e.to_string())?
        .effective;
    if !effective.recent_refresh_enabled {
        tracing::debug!("全局目录元数据刷新已关闭，跳过");
        return Ok(());
    }
    let active_sub_media_ids: HashSet<MediaId> = state
        .store
        .as_ref()
        .list_all_subscribes()
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|sub| sub.tracking_state == "active")
        .map(|sub| sub.media_id)
        .collect();
    let now_secs = crate::job_loop::unix_now();
    let candidates = state
        .store
        .as_ref()
        .list_catalog_refresh_candidates(
            now_secs,
            effective.recent_refresh_days,
            effective.recent_refresh_ongoing_tv,
            crate::scrape_config::RECENT_REFRESH_ONGOING_ACTIVITY_DAYS,
            &active_sub_media_ids,
        )
        .map_err(|e| e.to_string())?;
    if candidates.is_empty() {
        tracing::debug!("全局目录元数据刷新：无符合条件的条目");
        return Ok(());
    }

    let control = state.job_loop_control();
    let mut refreshed = 0usize;
    let mut failed = 0usize;
    for candidate in &candidates {
        if control.is_stopping() {
            tracing::info!(
                refreshed,
                failed,
                total = candidates.len(),
                "全局目录元数据刷新收到停止信号，提前退出"
            );
            break;
        }
        match refresh_one_candidate(
            state,
            candidate,
            effective.mirror_images,
            effective.mirror_nfo,
        ) {
            Ok(true) => refreshed += 1,
            Ok(false) => {}
            Err(error) => {
                failed += 1;
                tracing::warn!(
                    media_id = %candidate.media_id,
                    kind = candidate.kind.as_str(),
                    %error,
                    "全局目录元数据刷新单条失败，放弃本次覆盖并保留旧数据"
                );
            }
        }
    }
    tracing::info!(
        total = candidates.len(),
        refreshed,
        failed,
        "全局目录元数据刷新完成"
    );
    Ok(())
}

fn refresh_one_candidate(
    state: &ApiState,
    candidate: &CatalogRefreshCandidate,
    mirror_images: bool,
    mirror_nfo: bool,
) -> Result<bool, String> {
    media::cache::with_force_refresh(|| {
        let Some(updated) = refresh_media_identity_and_work(state, candidate.media_id)? else {
            return Ok(false);
        };
        if candidate.in_library {
            refresh_library_sidecars(state, &updated, mirror_images, mirror_nfo, true);
        }
        Ok(true)
    })
}

pub(super) fn refresh_library_sidecars(
    state: &ApiState,
    media: &Media,
    mirror_images: bool,
    mirror_nfo: bool,
    force_overwrite: bool,
) {
    let coverages: Vec<FileCoverage> = state
        .store
        .as_ref()
        .file_coverage_for_media(media.id)
        .unwrap_or_default()
        .into_iter()
        .filter(|c| c.file.publication == FilePublication::Published)
        .collect();
    if coverages.is_empty() {
        return;
    }
    let mut by_library: BTreeMap<String, Vec<FileCoverage>> = BTreeMap::new();
    for coverage in coverages {
        by_library
            .entry(coverage.file.library_id.to_string())
            .or_default()
            .push(coverage);
    }

    let (mirror_images, mirror_nfo) = if force_overwrite {
        (mirror_images, mirror_nfo)
    } else {
        mirror_flags(state)
    };

    for (lib_id_str, rows) in by_library {
        let accepts = state
            .store
            .as_ref()
            .library_accepts_work(&lib_id_str)
            .unwrap_or(false);
        if !accepts {
            continue;
        }
        let Ok(lease) = state.acquire_library_work(&lib_id_str) else {
            continue;
        };
        // Observe live files outside Store lock.
        let live: Vec<FileCoverage> = rows
            .into_iter()
            .filter(|row| {
                state
                    .file_stats
                    .metadata(&row.file.path)
                    .is_ok_and(|meta| meta.is_file())
            })
            .collect();
        let live_refs: Vec<&FileCoverage> = live.iter().collect();
        let Some(preferred) = crate::http::library::preferred_coverage(&live_refs) else {
            continue;
        };
        if lease.control().is_cancelled() {
            continue;
        }
        let path = &preferred.file.path;
        match media.kind {
            MediaKind::Movie => {
                refresh_movie_sidecars(
                    state,
                    media,
                    path,
                    mirror_images,
                    mirror_nfo,
                    force_overwrite,
                );
            }
            MediaKind::Tv => {
                let mut tv_groups: BTreeMap<
                    (String, String, std::path::PathBuf),
                    Vec<FileCoverage>,
                > = BTreeMap::new();
                for row in &live {
                    let show_root = crate::scrape_metadata::show_root(&row.file.path, row);
                    tv_groups
                        .entry((
                            row.file.library_id.to_string(),
                            row.file.root_id.clone(),
                            show_root,
                        ))
                        .or_default()
                        .push(row.clone());
                }
                for ((lib_id, root_id, show_root), group_rows) in &tv_groups {
                    if lease.control().is_cancelled() {
                        break;
                    }
                    let Ok(scope) = crate::scrape_metadata::sidecar_scope::SidecarScope::capture(
                        state, lib_id, root_id,
                    ) else {
                        continue;
                    };
                    let group_refs: Vec<&FileCoverage> = group_rows.iter().collect();
                    let Some(preferred) = crate::http::library::preferred_coverage(&group_refs)
                    else {
                        continue;
                    };
                    let path = &preferred.file.path;
                    crate::scrape_metadata::series::scrape_tv_sidecars_with_scope(
                        state,
                        media,
                        show_root,
                        group_rows,
                        force_overwrite,
                        &scope,
                    );
                    if mirror_images && !lease.control().is_cancelled() {
                        let _ = crate::poster_fetch::refresh_show_poster_scoped(
                            state,
                            media,
                            path,
                            show_root,
                            force_overwrite,
                            &scope,
                        );
                        let _ = crate::poster_fetch::attach_backdrop_outcome_scoped(
                            state,
                            media,
                            path,
                            force_overwrite,
                            &scope,
                        );
                    }
                }
            }
            MediaKind::Video => {}
        }
    }
}
