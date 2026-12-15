use std::path::Path;

use crate::{
    DiskSpaceInfo, DiskSpaceStatus, DownloaderError, PathMap, TaskFileEntry, TaskFileSet,
    apply_maps,
};

use super::{QbitDownloader, TorrentFile, TorrentInfo, form_enc, join};

use super::storage::{QbitStoragePrefs, path_matches_any_map, path_within_dir, wanted_files_done};

fn resolve_qbit_effective_dir(
    info: &TorrentInfo,
    listed: &[TorrentFile],
    prefs: Option<&QbitStoragePrefs>,
    path_maps: &[PathMap],
) -> Result<(String, bool), DownloaderError> {
    if info.state == "moving" {
        return Err(DownloaderError::Message(
            "qBittorrent task is moving; file location requires verification".into(),
        ));
    }
    if listed.is_empty() && (info.size > 0 || info.state == "metaDL") {
        return Err(DownloaderError::Message(
            "qBittorrent task file list is unavailable; requires verification".into(),
        ));
    }
    let is_complete = info.progress >= 1.0 || wanted_files_done(listed);
    let save_dir = info.save_path.trim();
    let content_path = info.content_path.trim();
    if is_complete {
        if !content_path.is_empty() && !path_within_dir(content_path, save_dir) {
            return Err(DownloaderError::Message(
                "qBittorrent completed task content_path is outside save_path; requires verification"
                    .into(),
            ));
        }
        return Ok((save_dir.to_string(), false));
    }

    let dl_dir = info.download_path.trim();
    let global_temp = prefs
        .filter(|p| p.temp_path_enabled == Some(true))
        .map(|p| p.temp_path.trim())
        .filter(|p| !p.is_empty());
    let effective_dir = if !dl_dir.is_empty() {
        dl_dir
    } else if let Some(tp) = global_temp {
        tp
    } else {
        save_dir
    };
    if !content_path.is_empty() && !path_within_dir(content_path, effective_dir) {
        return Err(DownloaderError::Message(
            "qBittorrent incomplete task content_path disagrees with active download directory; requires verification"
                .into(),
        ));
    }
    if !path_maps.is_empty()
        && effective_dir != save_dir
        && !path_matches_any_map(Path::new(effective_dir), path_maps)
    {
        return Err(DownloaderError::Message(format!(
            "qBittorrent incomplete download_path `{effective_dir}` is not covered by path_maps; requires verification"
        )));
    }
    let append_partial_ext = prefs.is_some_and(|p| p.incomplete_files_ext)
        || (listed.len() == 1 && content_path.ends_with(".!qB"));
    Ok((effective_dir.to_string(), append_partial_ext))
}

fn piece_ranges_overlap(a: [i64; 2], b: [i64; 2]) -> bool {
    a[0] <= b[1] && b[0] <= a[1]
}

fn select_evidenced_qbit_files<'a>(
    info: &TorrentInfo,
    listed: &'a [TorrentFile],
    is_complete: bool,
) -> Result<Vec<&'a TorrentFile>, DownloaderError> {
    let downloaded_ranges: Vec<[i64; 2]> = listed
        .iter()
        .filter(|f| f.progress > 0.0)
        .filter_map(|f| f.piece_range)
        .collect();
    let mut selected = Vec::with_capacity(listed.len());
    for file in listed {
        if file.priority == 0 {
            if file.progress > 0.0 {
                return Err(DownloaderError::Message(format!(
                    "qBittorrent deselected file `{}` has partial data; requires manual verification",
                    file.name
                )));
            }
            if let Some(range) = file.piece_range
                && downloaded_ranges
                    .iter()
                    .any(|&dl_range| piece_ranges_overlap(range, dl_range))
            {
                return Err(DownloaderError::Message(format!(
                    "qBittorrent skipped file `{}` shares pieces with downloaded data; requires manual verification",
                    file.name
                )));
            }
            continue;
        }
        if file.progress > 0.0 || (file.size == 0 && is_complete) {
            selected.push(file);
        } else {
            return Err(DownloaderError::Message(format!(
                "qBittorrent selected file `{}` has zero progress; disk materialization requires manual verification",
                file.name
            )));
        }
    }
    if selected.is_empty() && info.downloaded > 0 {
        return Err(DownloaderError::Message(
            "qBittorrent task has downloaded bytes without evidenced files; requires manual verification"
                .into(),
        ));
    }
    Ok(selected)
}

fn is_system_tag(tag: &str) -> bool {
    crate::is_reserved_system_tag(tag)
}

impl QbitDownloader {
    pub(super) fn check_existing_qbit_task(
        &self,
        info_hash: &str,
        options: &crate::SubmitOptions,
        desired_tags_csv: &str,
    ) -> Result<Option<crate::ClientSubmitResult>, DownloaderError> {
        let Some(info) = self.find_info_by_hash(info_hash)? else {
            return Ok(None);
        };
        let hash = info_hash.to_string();
        let expected_tag = options.ownership_tag.trim();
        let matched = options.match_owned_tag(info.tags.split(',').map(str::trim));
        let exact_owned = matched.is_some();
        let historical_tag = matched.flatten();
        let instance_owned = exact_owned
            || info
                .tags
                .split(',')
                .any(|t| crate::is_instance_owned_tag(t, expected_tag));
        if !instance_owned {
            return Ok(Some(crate::ClientSubmitResult::ForeignDuplicate {
                info_hash: hash,
            }));
        }
        let health = super::existing_task_health(&info.state, info.progress);
        if health == super::ExistingHealth::Broken {
            return Ok(Some(crate::ClientSubmitResult::ExistingBroken {
                info_hash: hash,
            }));
        }
        if exact_owned {
            let reused_historical = historical_tag.is_some();
            let missing: Vec<&str> = desired_tags_csv
                .split(',')
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .filter(|want| !(reused_historical && *want == expected_tag))
                .filter(|want| !info.tags.split(',').map(str::trim).any(|cur| cur == *want))
                .collect();
            if !missing.is_empty() {
                let url = join(&self.config.url, "/api/v2/torrents/addTags");
                let body = format!(
                    "hashes={}&tags={}",
                    form_enc(&info.hash),
                    form_enc(&missing.join(","))
                );
                let _ = self.post_form(&url, &body)?;
            }
            if health == super::ExistingHealth::Paused && !options.paused {
                crate::Downloader::resume_task(self, &info.hash)?;
            }
            return Ok(Some(match historical_tag {
                Some(tag) => crate::ClientSubmitResult::ReusedOwned {
                    info_hash: hash,
                    ownership_tag: tag.to_owned(),
                },
                None => crate::ClientSubmitResult::Added {
                    already_owned: true,
                    info_hash: hash,
                    receipt: None,
                },
            }));
        }
        Ok(Some(crate::ClientSubmitResult::ForeignDuplicate {
            info_hash: hash,
        }))
    }

    pub(super) fn qbit_task_files_by_hash(
        &self,
        info_hash: &str,
    ) -> Result<Option<TaskFileSet>, DownloaderError> {
        let Some(info) = self.find_info_by_hash(info_hash)? else {
            return Ok(None);
        };
        let listed = self.torrent_files(&info.hash)?;
        let is_complete = info.progress >= 1.0 || wanted_files_done(&listed);
        let prefs = if is_complete {
            None
        } else {
            Some(self.fetch_storage_prefs()?)
        };
        let (effective_dir, append_partial_ext) =
            resolve_qbit_effective_dir(&info, &listed, prefs.as_ref(), &self.config.path_maps)?;
        let tags: Vec<String> = info
            .tags
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect();
        let claimed_by_app = tags.iter().any(|t| t == crate::CLAIMED_TAG);
        let evidenced = select_evidenced_qbit_files(&info, &listed, is_complete)?;
        let mut files = Vec::with_capacity(evidenced.len());
        for f in &evidenced {
            if !f.progress.is_finite() || !(0.0..=1.0).contains(&f.progress) {
                return Err(DownloaderError::Message(format!(
                    "qBittorrent file `{}` has invalid progress {}; requires manual verification",
                    f.name, f.progress
                )));
            }
            let rel_name = if append_partial_ext && f.progress < 1.0 && !f.name.ends_with(".!qB") {
                format!("{}.!qB", f.name)
            } else {
                f.name.clone()
            };
            let p = Path::new(&effective_dir).join(&rel_name);
            files.push(TaskFileEntry {
                path: apply_maps(&p, &self.config.path_maps),
                length: f.size,
                complete: f.progress >= 1.0 || (f.size == 0 && is_complete),
            });
        }
        let file_sum: u64 = listed.iter().map(|f| f.size).sum();
        let total_bytes = if info.size > 0 { info.size } else { file_sum };
        let category = if info.category.trim().is_empty() {
            None
        } else {
            Some(info.category)
        };
        Ok(Some(TaskFileSet {
            save_path: effective_dir,
            files,
            total_bytes,
            claimed_by_app,
            tags,
            category,
        }))
    }

    pub(super) fn qbit_set_task_tags(
        &self,
        info_hash: &str,
        tags: &[String],
    ) -> Result<(), DownloaderError> {
        for raw in tags {
            if raw.contains(',') || raw.chars().any(char::is_control) {
                return Err(DownloaderError::Message(format!("invalid tag `{raw}`")));
            }
        }
        let normalized = info_hash.trim().to_ascii_lowercase();
        let Some(info) = self.find_info_by_hash(&normalized)? else {
            return Err(DownloaderError::Message(format!(
                "qBittorrent task {normalized} not found"
            )));
        };
        let current: Vec<String> = info
            .tags
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect();
        let mut desired = Vec::with_capacity(tags.len());
        for raw in tags {
            let t = raw.trim();
            if t.is_empty() {
                continue;
            }
            if is_system_tag(t) && !current.iter().any(|c| c == t) {
                return Err(DownloaderError::Message(format!(
                    "cannot inject unowned system tag `{t}`"
                )));
            }
            desired.push(t.to_string());
        }

        let to_remove: Vec<String> = current
            .iter()
            .filter(|t| !is_system_tag(t) && !desired.iter().any(|d| d == *t))
            .cloned()
            .collect();
        let to_add: Vec<String> = desired
            .iter()
            .filter(|t| !current.contains(*t))
            .cloned()
            .collect();

        if !to_remove.is_empty() {
            let url = join(&self.config.url, "/api/v2/torrents/removeTags");
            let body = format!(
                "hashes={}&tags={}",
                form_enc(&normalized),
                form_enc(&to_remove.join(","))
            );
            let _ = self.post_form(&url, &body)?;
        }
        if !to_add.is_empty() {
            let url = join(&self.config.url, "/api/v2/torrents/addTags");
            let body = format!(
                "hashes={}&tags={}",
                form_enc(&normalized),
                form_enc(&to_add.join(","))
            );
            let _ = self.post_form(&url, &body)?;
        }
        Ok(())
    }

    pub(super) fn qbit_set_task_category(
        &self,
        info_hash: &str,
        category: &str,
    ) -> Result<(), DownloaderError> {
        if let Err(reason) = crate::validate_category_name(category) {
            return Err(DownloaderError::Message(reason.into()));
        }
        let normalized = info_hash.trim().to_ascii_lowercase();
        let url = join(&self.config.url, "/api/v2/torrents/setCategory");
        let body = format!(
            "hashes={}&category={}",
            form_enc(&normalized),
            form_enc(category)
        );
        match self.post_form(&url, &body) {
            Ok(_) => Ok(()),
            Err(err) if err.to_string().contains("409") && !category.trim().is_empty() => {
                let create_url = join(&self.config.url, "/api/v2/torrents/createCategory");
                let create_body = format!("category={}", form_enc(category));
                let _ = self.post_form(&create_url, &create_body)?;
                let _ = self.post_form(&url, &body)?;
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    pub(super) fn qbit_set_task_limits(
        &self,
        info_hash: &str,
        upload_limit: Option<u64>,
        download_limit: Option<u64>,
    ) -> Result<(), DownloaderError> {
        let normalized = info_hash.trim().to_ascii_lowercase();
        if let Some(ul) = upload_limit {
            let url = join(&self.config.url, "/api/v2/torrents/setUploadLimit");
            let body = format!("hashes={}&limit={ul}", form_enc(&normalized));
            let _ = self.post_form(&url, &body)?;
        }
        if let Some(dl) = download_limit {
            let url = join(&self.config.url, "/api/v2/torrents/setDownloadLimit");
            let body = format!("hashes={}&limit={dl}", form_enc(&normalized));
            let _ = self.post_form(&url, &body)?;
        }
        Ok(())
    }

    pub(super) fn qbit_disk_free_space(&self) -> Result<DiskSpaceInfo, DownloaderError> {
        let url = join(&self.config.url, "/api/v2/sync/maindata?rid=0");
        let body = self.get(&url)?;
        let parsed: serde_json::Value =
            serde_json::from_str(&body).map_err(|err| DownloaderError::Message(err.to_string()))?;
        let available = parsed
            .get("server_state")
            .and_then(|s| s.get("free_space_on_disk"))
            .and_then(|v| v.as_u64());
        // maindata does not identify the download directory. Picking an
        // arbitrary path map could substitute the wrong disk for the client.
        Ok(DiskSpaceInfo {
            available_bytes: available,
            root_path: None,
            status: if available.is_some() {
                DiskSpaceStatus::Available
            } else {
                DiskSpaceStatus::Unknown
            },
        })
    }
}
