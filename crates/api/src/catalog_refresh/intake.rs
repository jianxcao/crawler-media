//! Immediate metadata/sidecar refresh for newly transferred or scanned files
//! whose `Media` already carries a `tmdb_id`.
use std::collections::HashSet;
use std::path::PathBuf;

use domain::{FileCoverage, Media, MediaKind};

use crate::management::ApiState;

use super::{mirror_flags, refresh_movie_sidecars};

/// Refresh metadata and sidecars immediately after new files for an already
/// identified `Media` enter the Library (normal cache; never fails intake).
pub(crate) fn refresh_intake_media(state: &ApiState, media: &Media, new_paths: &[PathBuf]) {
    if media.kind == MediaKind::Video || media.tmdb_id.is_none() || new_paths.is_empty() {
        return;
    }
    let wanted: HashSet<PathBuf> = new_paths.iter().cloned().collect();
    let matched: Vec<FileCoverage> = state
        .store
        .as_ref()
        .file_coverage_for_media(media.id)
        .unwrap_or_default()
        .into_iter()
        .filter(|coverage| wanted.contains(&coverage.file.path))
        .collect();
    let live: Vec<FileCoverage> = matched
        .into_iter()
        .filter(|coverage| {
            state
                .file_stats
                .metadata(&coverage.file.path)
                .is_ok_and(|meta| meta.is_file())
        })
        .collect();
    if live.is_empty() {
        return;
    }
    let live_refs: Vec<&FileCoverage> = live.iter().collect();
    let Some(preferred) = crate::http::library::preferred_coverage(&live_refs) else {
        return;
    };
    let (mirror_images, mirror_nfo) = mirror_flags(state);
    let path = &preferred.file.path;
    match media.kind {
        MediaKind::Movie => {
            refresh_movie_sidecars(state, media, path, mirror_images, mirror_nfo, false);
        }
        MediaKind::Tv => {
            let show_root = crate::scrape_metadata::show_root(path, preferred);
            crate::scrape_metadata::scrape_tv_sidecars(state, media, &show_root, &live);
            if mirror_images {
                let _ = crate::poster_fetch::attach_poster_outcome_if_missing(state, media, path);
                let _ = crate::poster_fetch::attach_backdrop_outcome(state, media, path);
            }
        }
        MediaKind::Video => {}
    }
}
