use std::path::PathBuf;

use serde_json::{Value, json};

use crate::{DownloaderError, SelectionTarget, TaskFileSet};

use super::TransmissionDownloader;

fn parse_pinned_args<'a>(
    task_instance_id: &str,
    expected_session: Option<&'a str>,
    op_name: &str,
) -> Result<(i64, &'a str), DownloaderError> {
    let id: i64 = task_instance_id.trim().parse().map_err(|_| {
        DownloaderError::Message(format!(
            "invalid Transmission task_instance_id `{task_instance_id}` for {op_name}"
        ))
    })?;
    let session = expected_session
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            DownloaderError::Message(format!(
                "missing Transmission session_id for instance-bound {op_name}"
            ))
        })?;
    Ok((id, session))
}

impl TransmissionDownloader {
    pub(super) fn tr_pause_task_instance(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        expected_session: Option<&str>,
    ) -> Result<(), DownloaderError> {
        let (id, session) = parse_pinned_args(task_instance_id, expected_session, "pause")?;
        tracing::info!(hash = %info_hash, task_instance_id = id, "从 Transmission 按实例 ID 暂停任务");
        self.rpc_pinned_session("torrent-stop", json!({ "ids": [id] }), session)?;
        Ok(())
    }

    pub(super) fn tr_resume_task_instance(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        expected_session: Option<&str>,
    ) -> Result<(), DownloaderError> {
        let (id, session) = parse_pinned_args(task_instance_id, expected_session, "resume")?;
        tracing::info!(hash = %info_hash, task_instance_id = id, "从 Transmission 按实例 ID 恢复任务");
        self.rpc_pinned_session("torrent-start", json!({ "ids": [id] }), session)?;
        Ok(())
    }

    pub(super) fn tr_task_files_by_instance(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        expected_session: Option<&str>,
    ) -> Result<Option<TaskFileSet>, DownloaderError> {
        let (id, session) = parse_pinned_args(task_instance_id, expected_session, "task_files")?;
        let normalized = info_hash.trim().to_ascii_lowercase();
        let mut fields = vec![
            "id",
            "hashString",
            "downloadDir",
            "totalSize",
            "files",
            "fileStats",
        ];
        if self.labels_supported {
            fields.push("labels");
        }
        let got = self.rpc_pinned_session(
            "torrent-get",
            json!({ "ids": [id], "fields": fields }),
            session,
        )?;
        let Some(item) = got
            .get("torrents")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter().find(|r| {
                    r.get("id").and_then(Value::as_i64) == Some(id)
                        && r.get("hashString")
                            .and_then(Value::as_str)
                            .is_some_and(|h| h.eq_ignore_ascii_case(&normalized))
                })
            })
        else {
            return Ok(None);
        };
        let save_path = item
            .get("downloadDir")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let tags: Vec<String> = item["labels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        let claimed_by_app = tags.iter().any(|t| t == crate::CLAIMED_TAG);
        let files = super::helpers::evidenced_task_files(item, &self.config.path_maps)?;
        let file_sum: u64 = item
            .get("files")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|f| f.get("length").and_then(Value::as_u64).unwrap_or(0))
            .fold(0u64, u64::saturating_add);
        let total_size = item.get("totalSize").and_then(Value::as_u64).unwrap_or(0);
        let total_bytes = if total_size > 0 { total_size } else { file_sum };
        Ok(Some(TaskFileSet {
            save_path,
            files,
            total_bytes,
            claimed_by_app,
            tags,
            category: None,
        }))
    }

    pub(super) fn tr_collectable_files_for_confirmed_task(
        &self,
        target: &SelectionTarget<'_>,
    ) -> Result<(Vec<PathBuf>, bool), DownloaderError> {
        let defer = || Ok((Vec::new(), false));
        let saved_id = match target.task_instance_id {
            Some(value) => match value.parse::<i64>() {
                Ok(id) if id > 0 => Some(id),
                _ => return defer(),
            },
            None => None,
        };
        if target.hash.trim().is_empty() || target.session_id.is_some_and(|s| s.trim().is_empty()) {
            return defer();
        }
        let required_tag = if saved_id.zip(target.session_id).is_some() {
            None
        } else if self.labels_supported
            && let Some(tag) = target.ownership_tag.filter(|tag| !tag.trim().is_empty())
        {
            Some(tag)
        } else {
            return defer();
        };
        let mut fields = vec![
            "id",
            "hashString",
            "percentDone",
            "downloadDir",
            "files",
            "fileStats",
        ];
        if required_tag.is_some() {
            fields.push("labels");
        }
        let selector = saved_id.map_or_else(|| json!(target.hash), |id| json!(id));
        // The file paths, hash, ID and (if needed) tag must come from the
        // same read, with the session actually used by that exchange. A
        // read can retry a rotated session, but never accept its stale proof.
        let (arguments, live_session) =
            self.rpc_with_session("torrent-get", json!({"ids": [selector], "fields": fields}))?;
        if !live_session.as_deref().is_some_and(|actual| {
            !actual.trim().is_empty() && target.session_id.is_none_or(|expected| expected == actual)
        }) {
            return defer();
        }
        let rows = arguments["torrents"].as_array().ok_or_else(|| {
            DownloaderError::Message("Transmission torrent-get did not return task metadata".into())
        })?;
        let mut matching = rows.iter().filter(|row| {
            row["hashString"]
                .as_str()
                .is_some_and(|hash| hash.eq_ignore_ascii_case(target.hash))
        });
        let Some(row) = matching.next() else {
            return defer();
        };
        if matching.next().is_some() {
            return Err(DownloaderError::Message(
                "ambiguous Transmission torrent identity".into(),
            ));
        }
        if !row["id"]
            .as_i64()
            .is_some_and(|id| id > 0 && saved_id.is_none_or(|expected| expected == id))
            || required_tag.is_some_and(|tag| {
                !row["labels"]
                    .as_array()
                    .is_some_and(|labels| labels.iter().any(|label| label.as_str() == Some(tag)))
            })
        {
            return defer();
        }
        let done = row["percentDone"]
            .as_f64()
            .is_some_and(|fraction| fraction >= 1.0);
        let mut files = Vec::new();
        super::helpers::extract_item_files(row, &self.config.path_maps, &mut files);
        Ok((files, done))
    }

    pub(super) fn tr_set_task_tags_instance(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        expected_session: Option<&str>,
        tags: &[String],
    ) -> Result<(), DownloaderError> {
        if !self.labels_supported {
            return Err(DownloaderError::Message(
                "Transmission RPC < 16 does not support labels".into(),
            ));
        }
        for raw in tags {
            if raw.contains(',') || raw.chars().any(char::is_control) {
                return Err(DownloaderError::Message(format!("invalid tag `{raw}`")));
            }
        }
        let (id, session) = parse_pinned_args(task_instance_id, expected_session, "set_tags")?;
        let normalized = info_hash.trim().to_ascii_lowercase();
        let got = self.rpc_pinned_session(
            "torrent-get",
            json!({ "ids": [id], "fields": ["id", "hashString", "labels"] }),
            session,
        )?;
        let Some(row) = got
            .get("torrents")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter().find(|r| {
                    r.get("id").and_then(Value::as_i64) == Some(id)
                        && r.get("hashString")
                            .and_then(Value::as_str)
                            .is_some_and(|h| h.eq_ignore_ascii_case(&normalized))
                })
            })
        else {
            return Err(DownloaderError::Message(format!(
                "Transmission task instance {id} ({normalized}) not found"
            )));
        };
        let current: Vec<String> = row["labels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect();
        let mut merged: Vec<String> = current
            .iter()
            .filter(|t| crate::is_reserved_system_tag(t))
            .cloned()
            .collect();
        for t in tags {
            let trimmed = t.trim();
            if trimmed.is_empty() {
                continue;
            }
            if crate::is_reserved_system_tag(trimmed) && !current.iter().any(|c| c == trimmed) {
                return Err(DownloaderError::Message(format!(
                    "cannot inject unowned system tag `{trimmed}`"
                )));
            }
            if !merged.iter().any(|m| m == trimmed) {
                merged.push(trimmed.to_string());
            }
        }
        self.rpc_pinned_session(
            "torrent-set",
            json!({ "ids": [id], "labels": merged }),
            session,
        )?;
        Ok(())
    }

    pub(super) fn tr_set_task_limits_instance(
        &self,
        _info_hash: &str,
        task_instance_id: &str,
        expected_session: Option<&str>,
        upload_limit: Option<u64>,
        download_limit: Option<u64>,
    ) -> Result<(), DownloaderError> {
        let (id, session) = parse_pinned_args(task_instance_id, expected_session, "set_limits")?;
        let mut args = json!({ "ids": [id] });
        if let Some(ul) = upload_limit {
            if ul == 0 {
                args["uploadLimited"] = json!(false);
            } else {
                args["uploadLimited"] = json!(true);
                args["uploadLimit"] = json!((ul / 1024).max(1));
            }
        }
        if let Some(dl) = download_limit {
            if dl == 0 {
                args["downloadLimited"] = json!(false);
            } else {
                args["downloadLimited"] = json!(true);
                args["downloadLimit"] = json!((dl / 1024).max(1));
            }
        }
        self.rpc_pinned_session("torrent-set", args, session)?;
        Ok(())
    }

    pub(super) fn tr_ensure_task_instance_labels(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        expected_session: Option<&str>,
        required_labels: &[String],
    ) -> Result<(), DownloaderError> {
        if !self.labels_supported {
            return Err(DownloaderError::Message(
                "Transmission RPC < 16 does not support labels".into(),
            ));
        }
        let (id, session) = parse_pinned_args(task_instance_id, expected_session, "ensure_labels")?;
        let normalized = info_hash.trim().to_ascii_lowercase();
        let got = self.rpc_pinned_session(
            "torrent-get",
            json!({ "ids": [id], "fields": ["id", "hashString", "labels"] }),
            session,
        )?;
        let Some(row) = got
            .get("torrents")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter().find(|r| {
                    r.get("id").and_then(Value::as_i64) == Some(id)
                        && r.get("hashString")
                            .and_then(Value::as_str)
                            .is_some_and(|h| h.eq_ignore_ascii_case(&normalized))
                })
            })
        else {
            return Err(DownloaderError::Message(format!(
                "Transmission task instance {id} ({normalized}) not found for label repair"
            )));
        };
        let mut merged: Vec<String> = row["labels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect();
        let mut required_clean: Vec<&str> = Vec::new();
        for raw in required_labels {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.contains(',') || trimmed.chars().any(char::is_control) {
                return Err(DownloaderError::Message(format!(
                    "invalid label `{trimmed}`"
                )));
            }
            required_clean.push(trimmed);
            if !merged.iter().any(|cur| cur == trimmed) {
                merged.push(trimmed.to_string());
            }
        }
        self.rpc_pinned_session(
            "torrent-set",
            json!({ "ids": [id], "labels": merged }),
            session,
        )?;
        let verified_resp = self.rpc_pinned_session(
            "torrent-get",
            json!({ "ids": [id], "fields": ["id", "hashString", "labels"] }),
            session,
        )?;
        let verified = verified_resp
            .get("torrents")
            .and_then(Value::as_array)
            .is_some_and(|rows| {
                rows.iter().any(|r| {
                    r.get("id").and_then(Value::as_i64) == Some(id)
                        && r.get("hashString")
                            .and_then(Value::as_str)
                            .is_some_and(|h| h.eq_ignore_ascii_case(&normalized))
                        && r.get("labels").and_then(Value::as_array).is_some_and(|ls| {
                            required_clean
                                .iter()
                                .all(|want| ls.iter().any(|v| v.as_str() == Some(*want)))
                        })
                })
            });
        if !verified {
            return Err(DownloaderError::Message(
                "Transmission pinned label verification did not observe all required labels".into(),
            ));
        }
        Ok(())
    }
}
