use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use crate::{DiskSpaceInfo, DiskSpaceStatus, DownloaderError, path_map::verified_mapped_disk_path};

use super::{QbitDownloader, join};

#[derive(Deserialize)]
struct StoragePreferences {
    save_path: String,
    temp_path_enabled: bool,
    #[serde(default)]
    temp_path: String,
    auto_tmm_enabled: Option<bool>,
    use_category_paths_in_manual_mode: Option<bool>,
}

#[derive(Default, Deserialize)]
struct CategoryPaths {
    #[serde(default, rename = "savePath")]
    save_path: String,
    // qBittorrent returns an absolute/relative path, false (off), or omits
    // the field to inherit. An enabled empty string means an implicit child.
    #[serde(alias = "downloadPath")]
    download_path: Option<CategoryDownloadPath>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CategoryDownloadPath {
    Enabled(bool),
    Path(String),
}

fn clean_absolute(path: &Path) -> Option<&Path> {
    (path.is_absolute() && !path.components().any(|part| part == Component::ParentDir))
        .then_some(path)
}

fn resolve_path(base: &Path, raw: &str) -> Option<PathBuf> {
    if raw.trim() != raw || raw.contains('\\') {
        return None;
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return clean_absolute(path).map(Path::to_path_buf);
    }
    path.components()
        .all(|component| matches!(component, Component::Normal(_)))
        .then(|| base.join(path))
}

fn implicit_category_child(category: &str) -> Option<&str> {
    // Do not try to reproduce the daemon's normalization or parent-category
    // inheritance. An ordinary category like "boost" is already normalized.
    (!category.is_empty()
        && category
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
    .then_some(category)
}

fn completion_path(
    default: &Path,
    explicit: &str,
    category: Option<(&str, &CategoryPaths)>,
) -> Option<PathBuf> {
    if let Some(absolute) = clean_absolute(Path::new(explicit)) {
        return Some(absolute.to_path_buf());
    }
    let mut base = default.to_path_buf();
    if let Some((name, paths)) = category {
        let raw = if paths.save_path.is_empty() {
            implicit_category_child(name)?
        } else {
            paths.save_path.as_str()
        };
        base = resolve_path(default, raw)?;
    }
    resolve_path(&base, explicit)
}

fn incomplete_path(
    prefs: &StoragePreferences,
    automatic: bool,
    category: Option<(&str, &CategoryPaths)>,
) -> Option<Option<PathBuf>> {
    if !automatic && !prefs.temp_path_enabled {
        return Some(None);
    }
    let base = || clean_absolute(Path::new(&prefs.temp_path));
    let global = || {
        if prefs.temp_path_enabled {
            Some(Some(base()?.to_path_buf()))
        } else {
            Some(None)
        }
    };
    match category {
        None => global(),
        Some((name, paths)) => match &paths.download_path {
            Some(CategoryDownloadPath::Enabled(false)) if !automatic => global(),
            Some(CategoryDownloadPath::Enabled(false)) => Some(None),
            Some(CategoryDownloadPath::Path(path)) if Path::new(path).is_absolute() => {
                Some(Some(clean_absolute(Path::new(path))?.to_path_buf()))
            }
            None if !name.contains('/') && !prefs.temp_path_enabled => Some(None),
            option => {
                let implicit_child = implicit_category_child(name)?;
                let raw = match option {
                    Some(CategoryDownloadPath::Path(path)) if !path.is_empty() => path.as_str(),
                    _ => implicit_child,
                };
                Some(Some(resolve_path(base()?, raw)?))
            }
        },
    }
}

impl QbitDownloader {
    pub(super) fn qbit_disk_free_space_for_submit(
        &self,
        save_path: Option<&str>,
        category: Option<&str>,
    ) -> Result<Vec<DiskSpaceInfo>, DownloaderError> {
        let prefs_url = join(&self.config.url, "/api/v2/app/preferences");
        let prefs: StoragePreferences =
            serde_json::from_str(&self.get(&prefs_url)?).map_err(|_| {
                DownloaderError::Message("unproven qBittorrent storage preferences".into())
            })?;
        let Some(default) = clean_absolute(Path::new(&prefs.save_path)) else {
            return Ok(Vec::new());
        };
        let explicit = save_path.filter(|p| !p.trim().is_empty()).unwrap_or("");
        // Match torrents/add: an explicit save path disables the default
        // Auto TMM mode but category preferences can still select its base
        // or an incomplete path.
        let category = category
            .or(self.config.category.as_deref())
            .filter(|cat| !cat.trim().is_empty());
        if !explicit.is_empty()
            && prefs.auto_tmm_enabled == Some(true)
            && prefs.use_category_paths_in_manual_mode.is_none()
        {
            // Older qBittorrent versions may ignore savepath unless Auto TMM
            // is explicitly disabled. Modern storage preferences disambiguate it.
            return Ok(Vec::new());
        }
        if category.is_some()
            && prefs.auto_tmm_enabled != Some(true)
            && prefs.use_category_paths_in_manual_mode != Some(true)
            && (prefs.auto_tmm_enabled.is_none()
                || prefs.use_category_paths_in_manual_mode.is_none())
        {
            return Ok(Vec::new());
        }
        if explicit.is_empty() && category.is_some() && prefs.auto_tmm_enabled.is_none() {
            return Ok(Vec::new());
        }
        let automatic = explicit.is_empty() && prefs.auto_tmm_enabled == Some(true);
        let category_paths = category.filter(|_| {
            prefs.auto_tmm_enabled == Some(true)
                || prefs.use_category_paths_in_manual_mode == Some(true)
        });
        let options = if let Some(category) = category_paths {
            let url = join(&self.config.url, "/api/v2/torrents/categories");
            let mut all: std::collections::HashMap<String, CategoryPaths> =
                serde_json::from_str(&self.get(&url)?).map_err(|_| {
                    DownloaderError::Message("unproven qBittorrent category storage".into())
                })?;
            all.remove(category).unwrap_or_default()
        } else {
            CategoryPaths::default()
        };
        let category_paths = category_paths.map(|name| (name, &options));
        let (Some(final_path), Some(temp_path)) = (
            completion_path(default, explicit, category_paths),
            incomplete_path(&prefs, automatic, category_paths),
        ) else {
            return Ok(Vec::new());
        };
        let mut destinations = vec![final_path];
        if let Some(tmp) = temp_path.filter(|path| path.as_path() != destinations[0].as_path()) {
            destinations.push(tmp);
        }
        if prefs.temp_path_enabled
            && category_paths.is_some_and(|(_, paths)| paths.download_path.is_none())
        {
            // Releases differ on whether an inherited temp dir means the
            // configured base itself or a category child of it.
            let Some(global) = clean_absolute(Path::new(&prefs.temp_path)) else {
                return Ok(Vec::new());
            };
            if !destinations.iter().any(|dir| dir.as_path() == global) {
                destinations.push(global.to_path_buf());
            }
        }
        destinations
            .into_iter()
            .map(|target| {
                if target.as_path() == default {
                    let mut reading = self.qbit_disk_free_space()?;
                    if reading.status == DiskSpaceStatus::Unknown {
                        reading.root_path =
                            verified_mapped_disk_path(&target, &self.config.path_maps);
                    }
                    return Ok(reading);
                }
                // maindata measures the default volume. A distinct category or
                // incomplete directory needs evidence from its own mapped mount.
                Ok(DiskSpaceInfo {
                    available_bytes: None,
                    root_path: verified_mapped_disk_path(&target, &self.config.path_maps),
                    status: DiskSpaceStatus::Unknown,
                })
            })
            .collect()
    }
}
