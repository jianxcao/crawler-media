use std::path::Path;

use base64::Engine as _;
use serde_json::{Value, json};

use crate::{
    ClientSubmitResult, CreationReceipt, DiskSpaceInfo, DiskSpaceStatus, Downloader,
    DownloaderError, SubmitOptions, SubmitPayload, TaskFileSet, agent_for_url,
};

use super::TransmissionDownloader;
use super::helpers::{RpcResponse, base64_basic};

fn is_system_label(tag: &str) -> bool {
    crate::is_reserved_system_tag(tag)
}

pub(super) fn validate_tr_submit_options(
    info_hash: &str,
    options: &SubmitOptions,
) -> Result<(), DownloaderError> {
    if info_hash.is_empty() || options.ownership_tag.trim().is_empty() {
        return Err(DownloaderError::Message(
            "info_hash and ownership_tag must not be empty".into(),
        ));
    }
    if options.ownership_tag.contains(',')
        || options.ownership_tag.chars().any(char::is_control)
        || options
            .extra_tags
            .iter()
            .any(|t| t.contains(',') || t.chars().any(char::is_control))
    {
        return Err(DownloaderError::Message(
            "tags must not contain commas or control characters".into(),
        ));
    }
    if let Some(cat) = options.category.as_deref()
        && let Err(reason) = crate::validate_category_name(cat)
    {
        return Err(DownloaderError::Message(reason.into()));
    }
    Ok(())
}

impl TransmissionDownloader {
    pub(super) fn rpc_pinned_session(
        &self,
        method: &str,
        arguments: Value,
        expected_session: &str,
    ) -> Result<Value, DownloaderError> {
        let expected = expected_session.trim();
        if expected.is_empty() {
            return Err(DownloaderError::Message(
                "missing transmission session_id for pinned RPC".into(),
            ));
        }
        {
            let current = self.session.lock();
            if current.as_deref().is_some_and(|cur| cur != expected) {
                return Err(DownloaderError::PinnedSessionRejected);
            }
        }
        let payload = json!({ "method": method, "arguments": arguments }).to_string();
        let agent = agent_for_url(&self.config.url, false);
        let mut request = agent.post(&self.config.url);
        if let (Some(user), Some(pass)) = (&self.config.username, &self.config.password) {
            request = request.header(
                "Authorization",
                format!("Basic {}", base64_basic(user, pass)),
            );
        }
        let resp = request
            .header("X-Transmission-Session-Id", expected)
            .header("Content-Type", "application/json")
            .send(&payload)
            .map_err(|err| DownloaderError::Message(err.to_string()))?;
        if resp.status().as_u16() == 409 {
            let replacement = resp
                .headers()
                .get("X-Transmission-Session-Id")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if let Some(new_token) = replacement {
                *self.session.lock() = Some(new_token);
                return Err(DownloaderError::PinnedSessionRejected);
            }
            return Err(DownloaderError::Message(
                "transmission session expired (HTTP 409); refusing stale instance RPC".into(),
            ));
        }
        if let Some(resp_sess) = resp
            .headers()
            .get("X-Transmission-Session-Id")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && resp_sess != expected
        {
            *self.session.lock() = Some(resp_sess.to_string());
            return Err(DownloaderError::Message(
                "transmission session rotated during pinned RPC".into(),
            ));
        }
        if !resp.status().is_success() {
            return Err(DownloaderError::Message(format!(
                "transmission pinned RPC HTTP {}",
                resp.status().as_u16()
            )));
        }
        let body = resp
            .into_body()
            .read_to_string()
            .map_err(|err| DownloaderError::Message(err.to_string()))?;
        let parsed: RpcResponse =
            serde_json::from_str(&body).map_err(|err| DownloaderError::Message(err.to_string()))?;
        if parsed.result != "success" {
            return Err(DownloaderError::Message(parsed.result));
        }
        Ok(parsed.arguments)
    }

    pub(super) fn tr_merge_missing_instance_labels(
        &self,
        instance: Option<(i64, &str)>,
        existing_labels: Option<&Vec<Value>>,
        options: &SubmitOptions,
        include_current_ownership_tag: bool,
    ) -> Result<(), DownloaderError> {
        let mut merged: Vec<String> = existing_labels
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect();
        let before_len = merged.len();
        let current_tag = include_current_ownership_tag.then_some(options.ownership_tag.trim());
        for candidate in std::iter::once(crate::TASK_TAG)
            .chain(current_tag)
            .chain(options.extra_tags.iter().map(|s| s.trim()))
        {
            if !candidate.is_empty() && !merged.iter().any(|cur| cur == candidate) {
                merged.push(candidate.to_string());
            }
        }
        if merged.len() > before_len {
            let (id, session) = instance.ok_or_else(|| {
                crate::unproven("missing Transmission task instance for owned label update")
            })?;
            self.rpc_pinned_session(
                "torrent-set",
                json!({ "ids": [id], "labels": merged }),
                session,
            )?;
        }
        Ok(())
    }

    pub(super) fn tr_task_files_by_hash(
        &self,
        info_hash: &str,
    ) -> Result<Option<TaskFileSet>, DownloaderError> {
        let normalized = info_hash.trim().to_ascii_lowercase();
        let mut fields = vec![
            "hashString",
            "downloadDir",
            "totalSize",
            "files",
            "fileStats",
        ];
        if self.labels_supported {
            fields.push("labels");
        }
        let got = self.rpc(
            "torrent-get",
            json!({ "ids": [normalized], "fields": fields }),
        )?;
        let Some(item) = got
            .get("torrents")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter().find(|r| {
                    r.get("hashString")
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

    pub(super) fn tr_set_task_tags(
        &self,
        info_hash: &str,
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
        let normalized = info_hash.trim().to_ascii_lowercase();
        let Some(row) = self.fetch_task_row(&normalized)? else {
            return Err(DownloaderError::Message(format!(
                "Transmission task {normalized} not found"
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
            .filter(|t| is_system_label(t))
            .cloned()
            .collect();
        for t in tags {
            let trimmed = t.trim();
            if trimmed.is_empty() {
                continue;
            }
            if is_system_label(trimmed) && !current.iter().any(|c| c == trimmed) {
                return Err(DownloaderError::Message(format!(
                    "cannot inject unowned system tag `{trimmed}`"
                )));
            }
            if !merged.iter().any(|m| m == trimmed) {
                merged.push(trimmed.to_string());
            }
        }
        self.rpc(
            "torrent-set",
            json!({ "ids": [normalized], "labels": merged }),
        )?;
        Ok(())
    }

    pub(super) fn tr_set_task_limits(
        &self,
        info_hash: &str,
        upload_limit: Option<u64>,
        download_limit: Option<u64>,
    ) -> Result<(), DownloaderError> {
        let normalized = info_hash.trim().to_ascii_lowercase();
        let mut args = json!({ "ids": [normalized] });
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
        self.rpc("torrent-set", args)?;
        Ok(())
    }

    pub(super) fn tr_disk_free_space(&self) -> Result<DiskSpaceInfo, DownloaderError> {
        let session = self.rpc("session-get", json!({}))?;
        let Some(dir) = session.get("download-dir").and_then(Value::as_str) else {
            return Ok(Self::unknown_disk_space());
        };
        self.tr_disk_free_space_at(dir, false)
    }

    pub(super) fn tr_disk_free_space_for_submit(
        &self,
        save_path: Option<&str>,
    ) -> Result<Vec<DiskSpaceInfo>, DownloaderError> {
        let session = self.rpc("session-get", json!({}))?;
        let Some(dir) = save_path
            .filter(|p| !p.trim().is_empty())
            .or_else(|| session["download-dir"].as_str())
        else {
            return Ok(Vec::new());
        };
        let Some(has_incomplete) = session["incomplete-dir-enabled"].as_bool() else {
            return Ok(Vec::new());
        };
        let incomplete = if has_incomplete {
            let Some(raw) = session["incomplete-dir"]
                .as_str()
                .filter(|p| !p.trim().is_empty())
            else {
                return Ok(Vec::new());
            };
            Some(raw)
        } else {
            None
        };
        let mut spaces = vec![self.tr_disk_free_space_at(dir, true)?];
        if let Some(incomplete) = incomplete.filter(|p| Path::new(p) != Path::new(dir)) {
            spaces.push(self.tr_disk_free_space_at(incomplete, true)?);
        }
        Ok(spaces)
    }

    fn unknown_disk_space() -> DiskSpaceInfo {
        DiskSpaceInfo {
            available_bytes: None,
            root_path: None,
            status: DiskSpaceStatus::Unknown,
        }
    }

    fn tr_disk_free_space_at(
        &self,
        dir: &str,
        verify_mount: bool,
    ) -> Result<DiskSpaceInfo, DownloaderError> {
        use std::path::Component::ParentDir;

        let path = Path::new(dir);
        if !path.is_absolute() || path.components().any(|part| part == ParentDir) {
            // A daemon-relative add path need not resolve as a free-space query.
            return Ok(Self::unknown_disk_space());
        }
        let free = self.rpc("free-space", json!({ "path": dir }))?;
        if free
            .get("path")
            .is_some_and(|echoed| echoed.as_str().map(Path::new) != Some(path))
        {
            return Ok(Self::unknown_disk_space());
        }
        let bytes = free.get("size-bytes").and_then(Value::as_u64);
        let mapped = if verify_mount {
            crate::path_map::verified_mapped_disk_path(path, &self.config.path_maps)
        } else {
            crate::path_map::mapped_disk_path(path, &self.config.path_maps)
        };
        Ok(DiskSpaceInfo {
            available_bytes: bytes,
            root_path: mapped,
            status: if bytes.is_some() {
                DiskSpaceStatus::Available
            } else {
                DiskSpaceStatus::Unknown
            },
        })
    }

    pub(super) fn tr_record_submitted_instance(
        &self,
        ownership_tag: &str,
        info_hash: &str,
        added: &Value,
    ) {
        let Some(id) = added["id"].as_i64() else {
            return;
        };
        let key = ownership_tag.trim();
        if key.is_empty() {
            return;
        }
        let mut map = self.submitted_instances.lock();
        if map.len() >= 1024 {
            map.clear();
        }
        map.insert(
            key.to_string(),
            (info_hash.trim().to_ascii_lowercase(), id.to_string()),
        );
    }

    pub(super) fn tr_submitted_instance_id(
        &self,
        info_hash: &str,
        ownership_tag: &str,
    ) -> Option<String> {
        let key = ownership_tag.trim();
        let norm_hash = info_hash.trim().to_ascii_lowercase();
        let map = self.submitted_instances.lock();
        let (stored_hash, id) = map.get(key)?;
        (*stored_hash == norm_hash).then(|| id.clone())
    }

    pub(super) fn tr_delete_task_instance(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        expected_session: Option<&str>,
        delete_files: bool,
    ) -> Result<(), DownloaderError> {
        let id: i64 = task_instance_id.trim().parse().map_err(|_| {
            DownloaderError::Message(format!(
                "invalid Transmission task_instance_id `{task_instance_id}`"
            ))
        })?;
        let session = expected_session
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                DownloaderError::Message(
                    "missing Transmission session_id for instance-bound delete".into(),
                )
            })?;
        let delete_files = if delete_files {
            match self.rpc_pinned_session(
                "torrent-get",
                json!({ "ids": [id], "fields": ["labels"] }),
                session,
            ) {
                Ok(got) => !got["torrents"][0]["labels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|v| v.as_str() == Some(crate::CLAIMED_TAG)),
                Err(error) => {
                    tracing::warn!(%info_hash, task_instance_id = id, %error, "无法在绑定会话中确认任务是否为认领任务，拒绝删文件");
                    false
                }
            }
        } else {
            false
        };
        tracing::info!(
            hash = %info_hash,
            task_instance_id = id,
            delete_files,
            "从 Transmission 按会话绑定的任务实例 ID 删除任务"
        );
        self.rpc_pinned_session(
            "torrent-remove",
            json!({ "ids": [id], "delete-local-data": delete_files }),
            session,
        )?;
        Ok(())
    }

    pub(super) fn tr_apply_submit_limits(&self, info_hash: &str, options: &SubmitOptions) {
        if options.upload_limit.is_none() && options.download_limit.is_none() {
            return;
        }
        let mut set_args = json!({ "ids": [info_hash] });
        if let Some(ul) = options.upload_limit {
            if ul == 0 {
                set_args["uploadLimited"] = json!(false);
            } else {
                set_args["uploadLimited"] = json!(true);
                set_args["uploadLimit"] = json!((ul / 1024).max(1));
            }
        }
        if let Some(dl) = options.download_limit {
            if dl == 0 {
                set_args["downloadLimited"] = json!(false);
            } else {
                set_args["downloadLimited"] = json!(true);
                set_args["downloadLimit"] = json!((dl / 1024).max(1));
            }
        }
        if let Err(err) = self.rpc("torrent-set", set_args) {
            tracing::warn!(info_hash = %info_hash, error = %err, "Transmission torrent-set 限速失败");
        }
    }

    fn desired_submit_labels(options: &SubmitOptions) -> Vec<String> {
        let mut labels = vec![
            crate::TASK_TAG.to_string(),
            options.ownership_tag.trim().to_string(),
        ];
        for extra in &options.extra_tags {
            let t = extra.trim();
            if !t.is_empty() && !labels.iter().any(|l| l == t) {
                labels.push(t.to_string());
            }
        }
        labels
    }

    pub(super) fn build_torrent_add_arguments(
        &self,
        payload: &SubmitPayload,
        options: &SubmitOptions,
    ) -> Value {
        let mut arguments = json!({ "paused": options.paused });
        match payload {
            SubmitPayload::TorrentBytes { bytes, .. } => {
                arguments["metainfo"] =
                    json!(base64::engine::general_purpose::STANDARD.encode(bytes));
            }
            SubmitPayload::Magnet { uri, .. } => {
                arguments["filename"] = json!(uri);
            }
        }
        if let Some(save_path) = options
            .save_path
            .as_deref()
            .filter(|p| !p.trim().is_empty())
        {
            arguments["download-dir"] = json!(save_path);
        }
        // Per Transmission RPC spec, `torrent-add` only supports `labels` starting at RPC 17.
        // RPC 16 supports `labels` on `torrent-set` only, handled right after `torrent-add`.
        if self.rpc_version >= 17 {
            arguments["labels"] = json!(Self::desired_submit_labels(options));
        }
        arguments
    }

    fn apply_and_verify_rpc16_labels(
        &self,
        instance_id: Option<i64>,
        session_id: Option<&str>,
        resolved_hash: &str,
        options: &SubmitOptions,
    ) -> Result<(), String> {
        let id =
            instance_id.ok_or_else(|| "missing torrent-added numeric id for RPC 16".to_string())?;
        let sess = session_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "missing session_id for RPC 16 post-add labeling".to_string())?;
        let labels = Self::desired_submit_labels(options);
        self.rpc_pinned_session(
            "torrent-set",
            json!({ "ids": [id], "labels": labels }),
            sess,
        )
        .map_err(|e| format!("RPC 16 torrent-set labels failed: {e}"))?;
        let got = self
            .rpc_pinned_session(
                "torrent-get",
                json!({ "ids": [id], "fields": ["id", "hashString", "labels"] }),
                sess,
            )
            .map_err(|e| format!("RPC 16 torrent-get label verification failed: {e}"))?;
        let expected_tag = options.ownership_tag.trim();
        let verified = got["torrents"].as_array().is_some_and(|rows| {
            rows.iter().any(|row| {
                row["id"].as_i64() == Some(id)
                    && row["hashString"]
                        .as_str()
                        .is_some_and(|h| h.eq_ignore_ascii_case(resolved_hash))
                    && row["labels"]
                        .as_array()
                        .is_some_and(|ls| ls.iter().any(|v| v.as_str() == Some(expected_tag)))
            })
        });
        if !verified {
            return Err(
                "RPC 16 label verification did not observe ownership tag on created instance"
                    .into(),
            );
        }
        Ok(())
    }

    pub(super) fn parse_torrent_add_response(
        &self,
        response: ureq::http::Response<ureq::Body>,
        sent_session: Option<String>,
        info_hash: &str,
        options: &SubmitOptions,
    ) -> Result<ClientSubmitResult, DownloaderError> {
        let effective_session = self.capture_response_session(&response, sent_session);
        let body = match response.into_body().read_to_string() {
            Ok(b) => b,
            Err(err) => {
                return Ok(ClientSubmitResult::UnknownOutcome {
                    reason: err.to_string(),
                    receipt: None,
                });
            }
        };
        let parsed: RpcResponse = match serde_json::from_str(&body) {
            Ok(p) => p,
            Err(err) => {
                return Ok(ClientSubmitResult::UnknownOutcome {
                    reason: err.to_string(),
                    receipt: None,
                });
            }
        };
        if parsed.result != "success" {
            return Err(DownloaderError::Message(parsed.result));
        }
        if parsed.arguments.get("torrent-duplicate").is_some() {
            return Ok(ClientSubmitResult::ForeignDuplicate {
                info_hash: info_hash.to_string(),
            });
        }
        if let Some(added) = parsed.arguments.get("torrent-added") {
            let resolved_hash = added["hashString"]
                .as_str()
                .and_then(crate::owned::normalize_hash)
                .unwrap_or_else(|| info_hash.to_string());
            let instance_id = added["id"].as_i64();
            self.tr_record_submitted_instance(&options.ownership_tag, &resolved_hash, added);
            let receipt = CreationReceipt {
                endpoint: self.endpoint(),
                session_id: effective_session.clone(),
                task_instance_id: instance_id.map(|id| id.to_string()),
            };
            if self.rpc_version == 16
                && let Err(reason) = self.apply_and_verify_rpc16_labels(
                    instance_id,
                    effective_session.as_deref(),
                    &resolved_hash,
                    options,
                )
            {
                return Ok(ClientSubmitResult::UnknownOutcome {
                    reason,
                    receipt: Some(receipt),
                });
            }
            self.tr_apply_submit_limits(&resolved_hash, options);
            return Ok(ClientSubmitResult::Added {
                already_owned: false,
                info_hash: resolved_hash,
                receipt: Some(receipt),
            });
        }
        Ok(ClientSubmitResult::UnknownOutcome {
            reason: "transmission torrent-add returned empty arguments".into(),
            receipt: None,
        })
    }
}
