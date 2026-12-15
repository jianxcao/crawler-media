//! Change priorities only while the live task has this operation's own marker.
use crate::{DownloaderError, SelectionTarget};

use super::{QbitDownloader, TorrentInfo, form_enc, join};

pub(super) fn operation_tag(tag: Option<&str>) -> Option<&str> {
    tag.filter(|tag| {
        tag.strip_prefix("cm-op:").is_some_and(|id| !id.is_empty()) && !tag.contains(',')
    })
}

pub(super) fn has_operation_tag(info: &TorrentInfo, tag: &str) -> bool {
    info.tags.split(',').any(|live| live.trim() == tag)
}

impl QbitDownloader {
    fn selection_has_owner(&self, hash: &str, tag: &str) -> Result<bool, DownloaderError> {
        Ok(self
            .find_info_by_hash(hash)?
            .is_some_and(|info| has_operation_tag(&info, tag)))
    }

    pub(super) fn select_confirmed_files(
        &self,
        target: &SelectionTarget<'_>,
        keep: &dyn Fn(&str) -> bool,
        still_current: &dyn Fn() -> bool,
    ) -> Result<Option<usize>, DownloaderError> {
        let Some(tag) = operation_tag(target.ownership_tag) else {
            return Ok(None);
        };
        let hash = target.hash;
        if !self.selection_has_owner(hash, tag)? {
            return Ok(None);
        }
        let files = self.torrent_files(hash)?;
        if files.is_empty() {
            return Ok(None);
        }

        let drops_all =
            crate::selection_drops_all_videos(files.iter().map(|f| f.name.as_str()), keep);
        let skipped: Vec<String> = files
            .into_iter()
            .enumerate()
            .filter(|(_, file)| !keep(&file.name))
            .map(|(i, file)| file.index.unwrap_or(i).to_string())
            .collect();
        // Both an update and a no-op settle the deferred plan. Verify the
        // durable owner and the live instance again after the hash-only file read.
        if !still_current() || !self.selection_has_owner(hash, tag)? || !still_current() {
            return Ok(None);
        }
        if drops_all {
            tracing::warn!(%hash, "选择性下载会跳过全部视频文件，放弃筛选、整包下载");
            return Ok(Some(0));
        }
        if skipped.is_empty() {
            return Ok(Some(0));
        }

        tracing::info!(%hash, count = skipped.len(), "qBittorrent 跳过不需要的文件");
        let url = join(&self.config.url, "/api/v2/torrents/filePrio");
        let body = format!(
            "hash={}&id={}&priority=0",
            form_enc(hash),
            form_enc(&skipped.join("|"))
        );
        // qBittorrent has no conditional priority RPC. Do not reinterpret the
        // last read as a promise against replacement while this RPC is in flight.
        let _ = self.post_form(&url, &body)?;
        Ok(Some(skipped.len()))
    }
}
