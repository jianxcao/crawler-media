//! Transfer sees only complete wanted files from a stable, evidenced directory.
use std::path::{Component, Path, PathBuf};

use crate::{DownloaderError, SelectionTarget, apply_maps};

use super::{
    QbitDownloader, TorrentFile, TorrentInfo,
    selection::{has_operation_tag, operation_tag},
    storage::{QbitStoragePrefs, path_matches_any_map, path_within_dir, wanted_files_done},
};

fn collect_directory<'a>(
    info: &'a TorrentInfo,
    prefs: Option<&'a QbitStoragePrefs>,
    wanted_done: bool,
) -> Option<(&'a str, bool)> {
    let save = info.save_path.trim();
    let content = info.content_path.trim();
    let download = info.download_path.trim();
    if info.progress >= 1.0 {
        // A distinct incomplete directory and no content path do not prove
        // the move to the final directory has happened.
        let download_is_save = Path::new(download) == Path::new(save);
        let nested_temp = !download_is_save && path_within_dir(download, save);
        let observed_in_save = if content.is_empty() {
            download.is_empty() || download_is_save
        } else {
            path_within_dir(content, save) && !(nested_temp && path_within_dir(content, download))
        };
        return observed_in_save.then_some((save, true));
    }

    let active = if !download.is_empty() {
        download
    } else {
        let prefs = prefs?;
        match prefs.temp_path_enabled? {
            false => save,
            true if !prefs.temp_path.trim().is_empty() => prefs.temp_path.trim(),
            true => return None,
        }
    };
    let active_is_save = Path::new(active) == Path::new(save);
    if wanted_done
        && !content.is_empty()
        && path_within_dir(content, save)
        && (active_is_save || !path_within_dir(content, active))
    {
        // A selectively downloaded task may never reach 100% overall; use
        // completed placement only if content has actually reached save_path.
        return Some((save, true));
    }
    // If the reported final directory is strictly within the temporary
    // directory, an overlapping content path is not a location decision
    // for an incomplete task.
    if !active_is_save && path_within_dir(save, active) && path_within_dir(content, save) {
        return None;
    }
    (content.is_empty() || path_within_dir(content, active))
        .then_some((active, wanted_done && active_is_save))
}

fn same_location(before: &TorrentInfo, after: &TorrentInfo) -> bool {
    after.state != "moving"
        && (before.progress >= 1.0) == (after.progress >= 1.0)
        && before.save_path == after.save_path
        && before.download_path == after.download_path
        && before.content_path == after.content_path
}

fn completed_paths(
    directory: &Path,
    files: Vec<TorrentFile>,
    maps: &[crate::PathMap],
) -> Option<Vec<PathBuf>> {
    files
        .into_iter()
        .filter(|file| file.priority > 0 && file.progress >= 1.0)
        .map(|file| {
            let rel = Path::new(&file.name);
            if rel.as_os_str().is_empty()
                || !rel
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
            {
                return None;
            }
            Some(apply_maps(&directory.join(rel), maps))
        })
        .collect()
}

impl QbitDownloader {
    pub(super) fn collect_confirmed_files(
        &self,
        target: &SelectionTarget<'_>,
    ) -> Result<(Vec<PathBuf>, bool), DownloaderError> {
        let Some(tag) = operation_tag(target.ownership_tag) else {
            return Ok((Vec::new(), false));
        };
        let Some(info) = self
            .find_info_by_hash(target.hash)?
            .filter(|info| has_operation_tag(info, tag))
        else {
            tracing::debug!(hash = %target.hash, "qBittorrent 待处理任务归属未确认，保留待处理");
            return Ok((Vec::new(), false));
        };
        self.collect_files_from_info(info, Some(tag))
    }

    pub(super) fn collect_files_from_info(
        &self,
        before: TorrentInfo,
        owner: Option<&str>,
    ) -> Result<(Vec<PathBuf>, bool), DownloaderError> {
        if before.state == "moving" || before.save_path.trim().is_empty() {
            return Ok((Vec::new(), false));
        }
        let files = self.torrent_files(&before.hash)?;
        if files.is_empty() {
            return Ok((Vec::new(), false));
        }
        let prefs = if before.progress < 1.0 && before.download_path.trim().is_empty() {
            Some(self.fetch_storage_prefs()?)
        } else {
            None
        };
        let Some((directory, done)) =
            collect_directory(&before, prefs.as_ref(), wanted_files_done(&files))
        else {
            return Ok((Vec::new(), false));
        };
        let directory = Path::new(directory);
        let maps = &self.config.path_maps;
        if !directory.is_absolute() || (!maps.is_empty() && !path_matches_any_map(directory, maps))
        {
            tracing::debug!(hash = %before.hash, "qBittorrent 活动下载目录无法映射，保留待处理");
            return Ok((Vec::new(), false));
        }

        // The file list is hash-only. Recheck the location and the original
        // owner after it, rather than mixing observations across replacement.
        let matches = |after: TorrentInfo| {
            same_location(&before, &after)
                && owner.map_or_else(
                    || before.tags == after.tags,
                    |tag| has_operation_tag(&after, tag),
                )
        };
        if !self.find_info_by_hash(&before.hash)?.is_some_and(matches) {
            tracing::debug!(hash = %before.hash, "qBittorrent 任务归属或路径已改变，保留待处理");
            return Ok((Vec::new(), false));
        }
        let Some(paths) = completed_paths(directory, files, maps) else {
            return Ok((Vec::new(), false));
        };
        Ok((paths, done))
    }
}
