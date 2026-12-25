use serde_json::json;

use super::TransmissionDownloader;
use crate::{DownloaderError, SelectionTarget};

impl TransmissionDownloader {
    pub(super) fn select_owned_files(
        &self,
        target: &SelectionTarget<'_>,
        keep: &dyn Fn(&str) -> bool,
        still_current: &dyn Fn() -> bool,
    ) -> Result<Option<usize>, DownloaderError> {
        let receipt = target.task_instance_id.zip(target.session_id);
        let unique_tag = target.ownership_tag.filter(|tag| {
            self.labels_supported && tag.strip_prefix("cm-op:").is_some_and(|id| !id.is_empty())
        });
        let selector = match receipt {
            Some((id, _)) => json!(
                id.parse::<i64>()
                    .map_err(|_| { crate::unproven("invalid Transmission selection receipt") })?
            ),
            None if unique_tag.is_some() => json!(target.hash),
            None => {
                return Err(crate::unproven(
                    "missing Transmission selection ownership evidence",
                ));
            }
        };
        let mut fields = vec!["id", "hashString", "files"];
        if receipt.is_none() {
            fields.push("labels");
        }
        // GET is read-only: it may negotiate a new session, but can never
        // authorize proceeding with an old receipt in that new session.
        let (args, session) =
            self.rpc_with_session("torrent-get", json!({"ids": [selector], "fields": fields}))?;
        let Some(session) = session else {
            return Err(crate::unproven(
                "Transmission selection did not observe a session",
            ));
        };
        if receipt.is_some_and(|(_, expected)| expected != session) {
            return Err(crate::unproven("Transmission selection session changed"));
        }
        let mut matches = args["torrents"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| {
                row["hashString"]
                    .as_str()
                    .is_some_and(|hash| hash.eq_ignore_ascii_case(target.hash))
                    && match receipt {
                        Some(_) => row["id"] == selector,
                        None => row["labels"].as_array().is_some_and(|labels| {
                            labels.iter().any(|label| label.as_str() == unique_tag)
                        }),
                    }
            });
        let item = matches
            .next()
            .filter(|_| matches.next().is_none())
            .ok_or_else(|| {
                crate::unproven("Transmission selection task no longer matches its owner")
            })?;
        let id = item["id"]
            .as_i64()
            .ok_or_else(|| crate::unproven("Transmission selection lacks a numeric task ID"))?;
        let Some(files) = item["files"].as_array().filter(|files| !files.is_empty()) else {
            return Ok(None);
        };
        if crate::selection_drops_all_videos(
            files.iter().map(|file| file["name"].as_str().unwrap_or("")),
            keep,
        ) {
            tracing::warn!(hash = %target.hash, "选择性下载会跳过全部视频文件，放弃筛选、整包下载");
            return Ok(Some(0));
        }
        let skipped: Vec<_> = files
            .iter()
            .enumerate()
            .filter(|(_, file)| !keep(file["name"].as_str().unwrap_or("")))
            .map(|(index, _)| index)
            .collect();
        if skipped.is_empty() || !still_current() {
            return Ok(Some(0));
        }
        // IDs are not reused for another hash in the same daemon session.
        // Never negotiate/resend a write if the instance's session expired.
        self.rpc_pinned_session(
            "torrent-set",
            json!({"ids": [id], "files-unwanted": skipped}),
            &session,
        )?;
        Ok(Some(skipped.len()))
    }
}
