//! qBittorrent download directory evidence shared by read-only file manifests.
use std::path::Path;

use serde::Deserialize;

use crate::{DownloaderError, PathMap};

use super::{QbitDownloader, TorrentFile, join};

#[derive(Deserialize)]
pub(super) struct QbitStoragePrefs {
    pub(super) temp_path_enabled: Option<bool>,
    #[serde(default)]
    pub(super) temp_path: String,
    #[serde(default)]
    pub(super) incomplete_files_ext: bool,
}

pub(super) fn path_within_dir(child: &str, dir: &str) -> bool {
    !dir.trim().is_empty() && Path::new(child.trim()).starts_with(Path::new(dir.trim()))
}

pub(super) fn path_matches_any_map(path: &Path, maps: &[PathMap]) -> bool {
    maps.iter()
        .any(|map| !map.from.trim().is_empty() && path.starts_with(Path::new(map.from.trim())))
}

pub(super) fn wanted_files_done(files: &[TorrentFile]) -> bool {
    let mut wanted = files.iter().filter(|file| file.priority > 0).peekable();
    wanted.peek().is_some() && wanted.all(|file| file.progress >= 1.0)
}

impl QbitDownloader {
    pub(super) fn fetch_storage_prefs(&self) -> Result<QbitStoragePrefs, DownloaderError> {
        let url = join(&self.config.url, "/api/v2/app/preferences");
        let body = self.get(&url)?;
        serde_json::from_str(&body).map_err(|err| {
            DownloaderError::Message(format!("invalid qBittorrent preferences response: {err}"))
        })
    }
}
