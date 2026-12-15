#[path = "transmission_boost.rs"]
mod boost_ops;
#[path = "transmission_helpers.rs"]
mod helpers;
#[path = "transmission_instance.rs"]
mod instance_ops;
#[path = "transmission_reuse.rs"]
mod reuse;
#[path = "transmission_selection.rs"]
mod selection;
use helpers::{RpcResponse, base64_basic, extract_item_files, is_transmission_post_send_err};

use std::path::PathBuf;

use domain::Torrent;
use serde_json::{Value, json};
use ureq::typestate::WithBody;

use crate::{
    ClientSubmitResult, ClientTaskQuery, Downloader, DownloaderError, PathMap, SubmitOptions,
    SubmitPayload, agent_for_url,
};

#[derive(Clone, PartialEq, Eq)]
pub struct TransmissionConfig {
    pub url: String,
    pub username: Option<String>,
    pub password: Option<String>,
    /// Save-path prefix mappings (container path -> host path).
    pub path_maps: Vec<PathMap>,
}

/// 手写 `Debug`：`password` 是下载器凭证，绝不能进日志。
///
/// 之前这里是 `#[derive(Debug)]`，任何一句 `debug!(?config)` 都会把 Transmission
/// 口令打进日志与前端"系统日志"。`None`/`Some("<redacted>")` 仍能看出是否配置了
/// 口令，其余字段保留原样，便于诊断。
impl std::fmt::Debug for TransmissionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransmissionConfig")
            .field("url", &self.url)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("path_maps", &self.path_maps)
            .finish()
    }
}

pub struct TransmissionDownloader {
    pub(super) config: TransmissionConfig,
    pub(super) session: parking_lot::Mutex<Option<String>>,
    identities: parking_lot::Mutex<std::collections::HashMap<String, String>>,
    submitted_instances: parking_lot::Mutex<std::collections::HashMap<String, (String, String)>>,
    pub(super) rpc_version: u64,
    labels_supported: bool,
}

impl TransmissionDownloader {
    /// Review H-3: the task carries `CLAIMED_TAG` (unknown counts as claimed).
    fn hash_claimed(&self, hash: &str) -> bool {
        match self.rpc(
            "torrent-get",
            json!({ "ids": [hash], "fields": ["labels"] }),
        ) {
            Ok(got) => got["torrents"][0]["labels"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|v| v.as_str() == Some(crate::CLAIMED_TAG)),
            Err(error) => {
                tracing::warn!(%hash, %error, "无法确认任务是否为认领的用户任务，按认领处理（不删文件）");
                true
            }
        }
    }

    pub fn connect(config: TransmissionConfig) -> Result<Self, DownloaderError> {
        tracing::debug!(url = %config.url, "正在连接 Transmission RPC");
        let mut dl = Self {
            config,
            session: parking_lot::Mutex::new(None),
            identities: parking_lot::Mutex::new(std::collections::HashMap::new()),
            submitted_instances: parking_lot::Mutex::new(std::collections::HashMap::new()),
            rpc_version: 0,
            labels_supported: false,
        };
        let session = dl.rpc("session-get", json!({})).map_err(|e| {
            tracing::error!(url = %dl.config.url, error = %e, "连接 Transmission 失败");
            e
        })?;
        dl.rpc_version = session["rpc-version"].as_u64().unwrap_or(0);
        dl.labels_supported = dl.rpc_version >= 16;
        tracing::info!(url = %dl.config.url, "Transmission RPC 连接成功");
        Ok(dl)
    }

    fn live_hash(&self, hash: &str) -> Result<Option<String>, DownloaderError> {
        let rows = self.rpc("torrent-get", json!({"fields": ["hashString"]}))?;
        let torrents = rows["torrents"]
            .as_array()
            .ok_or_else(|| crate::owned::unproven("invalid Transmission task list"))?;
        let hashes = torrents
            .iter()
            .filter(|row| {
                row["hashString"]
                    .as_str()
                    .is_some_and(|live| live.eq_ignore_ascii_case(hash))
            })
            .filter_map(|row| row["hashString"].as_str().map(str::to_string))
            .collect();
        crate::owned::proven_hashes(hashes)
    }

    fn labeled_hash(&self, torrent: &Torrent) -> Result<Option<String>, DownloaderError> {
        if !self.labels_supported {
            return Ok(None);
        }
        let rows = self.rpc("torrent-get", json!({"fields": ["hashString", "labels"]}))?;
        let torrents = rows["torrents"]
            .as_array()
            .ok_or_else(|| crate::owned::unproven("invalid Transmission task list"))?;
        let tag = crate::ownership_tag(&torrent.enclosure);
        let hashes = torrents
            .iter()
            .filter(|row| {
                row["labels"]
                    .as_array()
                    .is_some_and(|labels| labels.iter().any(|label| label.as_str() == Some(&tag)))
            })
            .filter_map(|row| row["hashString"].as_str().map(str::to_string))
            .collect();
        crate::owned::proven_hashes(hashes)
    }

    fn rpc(&self, method: &str, arguments: Value) -> Result<Value, DownloaderError> {
        self.rpc_with_session(method, arguments).map(|(v, _)| v)
    }

    pub(super) fn rpc_with_session(
        &self,
        method: &str,
        arguments: Value,
    ) -> Result<(Value, Option<String>), DownloaderError> {
        let payload = json!({ "method": method, "arguments": arguments }).to_string();
        let (response, used_session) = self
            .send_with_session(&payload)
            .map_err(|e| DownloaderError::Message(e.to_string()))?;
        let effective_session = self.capture_response_session(&response, used_session);
        let body = response
            .into_body()
            .read_to_string()
            .map_err(|err| DownloaderError::Message(err.to_string()))?;
        let parsed: RpcResponse =
            serde_json::from_str(&body).map_err(|err| DownloaderError::Message(err.to_string()))?;
        if parsed.result != "success" {
            return Err(DownloaderError::Message(parsed.result));
        }
        Ok((parsed.arguments, effective_session))
    }

    pub(super) fn capture_response_session(
        &self,
        response: &ureq::http::Response<ureq::Body>,
        sent_session: Option<String>,
    ) -> Option<String> {
        if let Some(session) = response
            .headers()
            .get("X-Transmission-Session-Id")
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        {
            *self.session.lock() = Some(session.clone());
            return Some(session);
        }
        sent_session
    }

    pub(super) fn send_with_session(
        &self,
        payload: &str,
    ) -> Result<(ureq::http::Response<ureq::Body>, Option<String>), ureq::Error> {
        let agent = agent_for_url(&self.config.url, false);
        let make_req = |session_id: Option<&str>| {
            let mut request = agent.post(&self.config.url);
            if let (Some(user), Some(pass)) = (&self.config.username, &self.config.password) {
                request = request.header(
                    "Authorization",
                    format!("Basic {}", base64_basic(user, pass)),
                );
            }
            if let Some(session) = session_id {
                request = request.header("X-Transmission-Session-Id", session);
            }
            request.header("Content-Type", "application/json")
        };

        let current_session = self.session.lock().clone();
        let resp = make_req(current_session.as_deref()).send(payload)?;

        if resp.status().as_u16() == 409 {
            return self.retry_after_409(&resp, payload, &make_req);
        }

        if !resp.status().is_success() {
            let status = resp.status();
            tracing::error!(url = %self.config.url, %status, "Transmission 响应非成功状态");
            return Err(ureq::Error::StatusCode(status.as_u16()));
        }
        Ok((resp, current_session))
    }

    fn retry_after_409<F>(
        &self,
        resp: &ureq::http::Response<ureq::Body>,
        payload: &str,
        make_req: &F,
    ) -> Result<(ureq::http::Response<ureq::Body>, Option<String>), ureq::Error>
    where
        F: Fn(Option<&str>) -> ureq::RequestBuilder<WithBody>,
    {
        let Some(new_token) = resp
            .headers()
            .get("X-Transmission-Session-Id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
        else {
            tracing::error!(url = %self.config.url, "Transmission 409 响应缺少 X-Transmission-Session-Id");
            return Err(ureq::Error::StatusCode(409));
        };
        *self.session.lock() = Some(new_token.clone());
        let retry_resp = make_req(Some(&new_token)).send(payload)?;
        if retry_resp.status().as_u16() == 409 {
            tracing::error!(url = %self.config.url, "带新 Session ID 重试后 Transmission 仍然返回 409");
            return Err(ureq::Error::StatusCode(409));
        }
        if !retry_resp.status().is_success() {
            let status = retry_resp.status();
            tracing::error!(url = %self.config.url, %status, "Transmission 重试响应非成功状态");
            return Err(ureq::Error::StatusCode(status.as_u16()));
        }
        Ok((retry_resp, Some(new_token)))
    }

    fn fetch_task_row(&self, info_hash: &str) -> Result<Option<Value>, DownloaderError> {
        self.fetch_task_row_with_session(info_hash)
            .map(|(row, _)| row)
    }

    fn fetch_task_row_with_session(
        &self,
        info_hash: &str,
    ) -> Result<(Option<Value>, Option<String>), DownloaderError> {
        let normalized = info_hash.trim().to_ascii_lowercase();
        let mut fields = vec!["id", "hashString", "error", "status"];
        if self.labels_supported {
            fields.push("labels");
        }
        let (got, session_id) = self.rpc_with_session(
            "torrent-get",
            json!({ "ids": [normalized], "fields": fields }),
        )?;
        let items = got["torrents"].as_array().ok_or_else(|| {
            DownloaderError::Message("invalid Transmission targeted torrent-get response".into())
        })?;
        if items.is_empty() {
            return Ok((None, session_id));
        }
        if items.iter().any(|row| {
            row["hashString"]
                .as_str()
                .is_none_or(|hash| hash.trim().is_empty())
        }) {
            return Err(DownloaderError::Message(
                "Transmission torrent-get returned a row without task identity".into(),
            ));
        }
        // Not finding a matching row in an unexpected response is not proof
        // of absence: recovery uses absence to release an Unknown submission.
        let mut matches = items.iter().filter(|row| {
            row["hashString"]
                .as_str()
                .is_some_and(|hash| hash.eq_ignore_ascii_case(&normalized))
        });
        let Some(row) = matches.next() else {
            return Err(DownloaderError::Message(
                "Transmission torrent-get did not identify the requested task".into(),
            ));
        };
        if matches.next().is_some() {
            return Err(DownloaderError::Message(
                "Transmission torrent-get returned an ambiguous task identity".into(),
            ));
        }
        Ok((Some(row.clone()), session_id))
    }
}

impl Downloader for TransmissionDownloader {
    fn path_maps(&self) -> Option<&[crate::PathMap]> {
        Some(&self.config.path_maps)
    }

    fn supports_labels(&self) -> bool {
        self.labels_supported
    }

    fn remember_identity(&self, torrent: &Torrent, hash: &str) -> Result<(), DownloaderError> {
        if let Some(hash) = crate::owned::normalize_hash(hash) {
            self.identities
                .lock()
                .entry(torrent.enclosure.clone())
                .or_insert(hash);
        }
        Ok(())
    }

    fn submit_verified(
        &self,
        payload: &SubmitPayload,
        options: &SubmitOptions,
    ) -> Result<ClientSubmitResult, DownloaderError> {
        let info_hash = payload.info_hash().trim().to_ascii_lowercase();
        boost_ops::validate_tr_submit_options(&info_hash, options)?;
        if let Some(existing) = self.check_existing_task_before_add(&info_hash, options)? {
            return Ok(existing);
        }
        let arguments = self.build_torrent_add_arguments(payload, options);
        let rpc_payload = json!({ "method": "torrent-add", "arguments": arguments }).to_string();
        let (response, used_session) = match self.send_with_session(&rpc_payload) {
            Ok(pair) => pair,
            Err(err) => {
                return if is_transmission_post_send_err(&err) {
                    Ok(ClientSubmitResult::UnknownOutcome {
                        reason: err.to_string(),
                        receipt: None,
                    })
                } else {
                    Err(DownloaderError::Message(err.to_string()))
                };
            }
        };
        self.parse_torrent_add_response(response, used_session, &info_hash, options)
    }

    fn query_task_status(
        &self,
        info_hash: &str,
        ownership_tag: &str,
    ) -> Result<ClientTaskQuery, DownloaderError> {
        let (Some(row), session_id) = self.fetch_task_row_with_session(info_hash)? else {
            return Ok(ClientTaskQuery::default());
        };
        let owned_by_tag = self.labels_supported
            && !ownership_tag.trim().is_empty()
            && row["labels"]
                .as_array()
                .is_some_and(|ls| ls.iter().any(|v| v.as_str() == Some(ownership_tag)));
        let broken = is_transmission_local_error(&row);
        let tr_status = row["status"].as_i64().unwrap_or(-1);
        let paused = tr_status == 0;
        let state = match tr_status {
            0 => Some("stopped".into()),
            1 | 2 => Some("checking".into()),
            3 | 4 => Some("downloading".into()),
            5 | 6 => Some("seeding".into()),
            _ => None,
        };
        Ok(ClientTaskQuery {
            exists: true,
            info_hash: row["hashString"].as_str().map(|s| s.to_ascii_lowercase()),
            owned_by_tag,
            broken,
            state,
            paused,
            task_instance_id: row["id"].as_i64().map(|id| id.to_string()),
            session_id,
        })
    }

    fn remove(&self, torrent: &Torrent, delete_files: bool) -> Result<(), DownloaderError> {
        self.remove_owned(torrent, delete_files)
    }

    fn owned_identity(&self, torrent: &Torrent) -> Result<Option<String>, DownloaderError> {
        if let Some(hash) = crate::magnet_info_hash(&torrent.enclosure) {
            return self.live_hash(&hash);
        }
        if let Some(hash) = self.identities.lock().get(&torrent.enclosure).cloned() {
            return self.live_hash(&hash);
        }
        self.labeled_hash(torrent)
    }

    fn select_files(
        &self,
        target: &crate::SelectionTarget<'_>,
        keep: &dyn Fn(&str) -> bool,
        still_current: &dyn Fn() -> bool,
    ) -> Result<Option<usize>, DownloaderError> {
        match self.select_owned_files(target, keep, still_current) {
            Ok(outcome) => Ok(outcome),
            Err(error) => {
                // Only missing metadata should queue another attempt. An
                // expired session, absent proof or failed write leaves the
                // original file choices and cannot adopt a different task.
                tracing::warn!(hash = %target.hash, %error, "Transmission 不能确认或更新选择性下载任务，保留原文件选择");
                Ok(Some(0))
            }
        }
    }

    fn endpoint(&self) -> Option<String> {
        Some(format!(
            "transmission|{}",
            self.config.url.trim_end_matches('/')
        ))
    }

    fn is_claimed(&self, torrent: &Torrent) -> Result<bool, DownloaderError> {
        Ok(match self.owned_identity(torrent)? {
            Some(hash) => self.hash_claimed(&hash),
            None => false,
        })
    }

    fn remove_owned(&self, torrent: &Torrent, delete_files: bool) -> Result<(), DownloaderError> {
        let known = self.identities.lock().contains_key(&torrent.enclosure);
        let Some(hash) = crate::owned::owned_removal_target(
            self.owned_identity(torrent),
            &torrent.enclosure,
            known,
        )?
        else {
            return Ok(());
        };
        let delete_files = delete_files && !self.hash_claimed(&hash);
        tracing::info!(torrent = %torrent.title, hash = %hash, delete_files, "从 Transmission 移除已证实归属的种子");
        self.rpc(
            "torrent-remove",
            json!({ "ids": [hash], "delete-local-data": delete_files }),
        )?;
        Ok(())
    }

    fn delete_task(&self, info_hash: &str, delete_files: bool) -> Result<(), DownloaderError> {
        let delete_files = delete_files && !self.hash_claimed(info_hash);
        tracing::info!(hash = %info_hash, delete_files, "从 Transmission 按已证实哈希删除任务");
        self.rpc(
            "torrent-remove",
            json!({ "ids": [info_hash], "delete-local-data": delete_files }),
        )?;
        Ok(())
    }

    fn submitted_task_instance_id(&self, hash: &str, tag: &str) -> Option<String> {
        self.tr_submitted_instance_id(hash, tag)
    }

    fn delete_task_instance(
        &self,
        hash: &str,
        id: &str,
        session_id: Option<&str>,
        delete_files: bool,
    ) -> Result<(), DownloaderError> {
        self.tr_delete_task_instance(hash, id, session_id, delete_files)
    }

    fn pause_task(&self, info_hash: &str) -> Result<(), DownloaderError> {
        tracing::info!(hash = %info_hash, "从 Transmission 暂停任务");
        self.rpc("torrent-stop", json!({ "ids": [info_hash] }))?;
        Ok(())
    }

    fn pause_task_instance(
        &self,
        hash: &str,
        id: &str,
        sess: Option<&str>,
    ) -> Result<(), DownloaderError> {
        self.tr_pause_task_instance(hash, id, sess)
    }

    fn resume_task(&self, info_hash: &str) -> Result<(), DownloaderError> {
        tracing::info!(hash = %info_hash, "从 Transmission 恢复任务");
        self.rpc("torrent-start", json!({ "ids": [info_hash] }))?;
        Ok(())
    }

    fn resume_task_instance(
        &self,
        hash: &str,
        id: &str,
        sess: Option<&str>,
    ) -> Result<(), DownloaderError> {
        self.tr_resume_task_instance(hash, id, sess)
    }

    fn completed_files(&self, torrent: &Torrent) -> Result<Vec<PathBuf>, DownloaderError> {
        let (files, done) = self.collectable_files(torrent)?;
        Ok(if done { files } else { Vec::new() })
    }

    fn collectable_files(
        &self,
        torrent: &Torrent,
    ) -> Result<(Vec<PathBuf>, bool), DownloaderError> {
        let Some(hash) = self.owned_identity(torrent)? else {
            return Ok((Vec::new(), false));
        };
        self.collectable_files_by_hash(torrent, &hash)
    }

    fn collectable_files_by_hash(
        &self,
        torrent: &Torrent,
        hash: &str,
    ) -> Result<(Vec<PathBuf>, bool), DownloaderError> {
        let arguments = self.rpc(
            "torrent-get",
            json!({
                "ids": [hash],
                "fields": ["id", "name", "hashString", "sizeWhenDone", "percentDone", "downloadDir", "files", "fileStats"]
            }),
        )?;
        let empty = Vec::new();
        let torrents = arguments
            .get("torrents")
            .and_then(Value::as_array)
            .unwrap_or(&empty);
        let matched: Vec<&Value> = torrents
            .iter()
            .filter(|item| {
                item.get("hashString")
                    .and_then(Value::as_str)
                    .is_some_and(|actual| actual.eq_ignore_ascii_case(hash))
            })
            .collect();
        if matched.is_empty() {
            return Ok((Vec::new(), false));
        }
        if matched.len() > 1 {
            tracing::error!(torrent = %torrent.title, matched_count = matched.len(), "匹配到多个任务存在歧义，拒绝收集文件");
            return Err(DownloaderError::Message(
                "ambiguous Transmission torrent identity".into(),
            ));
        }
        let target_item = matched[0];
        // percentDone covers the wanted files only.
        let done = target_item
            .get("percentDone")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            >= 1.0;
        let mut files = Vec::new();
        extract_item_files(target_item, &self.config.path_maps, &mut files);
        Ok((files, done))
    }

    fn collectable_files_for_confirmed_task(
        &self,
        _: &Torrent,
        target: &crate::SelectionTarget<'_>,
    ) -> Result<(Vec<PathBuf>, bool), DownloaderError> {
        self.tr_collectable_files_for_confirmed_task(target)
    }

    fn is_claimed_by_hash(&self, _: &Torrent, hash: &str) -> Result<bool, DownloaderError> {
        Ok(self.hash_claimed(hash))
    }

    fn task_snapshots(&self) -> Result<Vec<crate::TaskSnapshot>, DownloaderError> {
        let mut fields = vec![
            "name",
            "hashString",
            "totalSize",
            "percentDone",
            "rateDownload",
            "rateUpload",
            "uploadedEver",
            "downloadedEver",
            "status",
            "secondsSeeding",
            "addedDate",
            "doneDate",
            "activityDate",
        ];
        if self.labels_supported {
            fields.push("labels");
        }
        let response = self
            .rpc("torrent-get", json!({"fields": fields}))
            .map_err(|error| {
                tracing::error!(%error, "读取 Transmission 任务快照失败");
                error
            })?;
        let items = response["torrents"].as_array().ok_or_else(|| {
            tracing::error!("Transmission 任务快照缺少 torrents 数组");
            DownloaderError::Message("invalid Transmission task snapshot list".into())
        })?;
        let mut snapshots = Vec::new();
        for item in items {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let info_hash = item
                .get("hashString")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let size_bytes = item.get("totalSize").and_then(Value::as_u64).unwrap_or(0);
            let labels = item["labels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str);
            let tag = labels
                .clone()
                .find(|label| *label == crate::TASK_TAG)
                .unwrap_or("")
                .to_string();
            let owned_tags = crate::owned_tags_from(labels.clone());
            let user_tags = crate::user_tags_from(labels);
            let progress = item
                .get("percentDone")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let download_speed = item
                .get("rateDownload")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let upload_speed = item.get("rateUpload").and_then(Value::as_u64).unwrap_or(0);
            let downloaded_bytes = item
                .get("downloadedEver")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let uploaded_bytes = item
                .get("uploadedEver")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let ratio = if downloaded_bytes > 0 {
                uploaded_bytes as f64 / downloaded_bytes as f64
            } else if size_bytes > 0 {
                uploaded_bytes as f64 / size_bytes as f64
            } else {
                0.0
            };
            let seeding_secs = item
                .get("secondsSeeding")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let added_at = item
                .get("addedDate")
                .and_then(Value::as_i64)
                .filter(|&ts| ts > 0);
            let completed_at = item
                .get("doneDate")
                .and_then(Value::as_i64)
                .filter(|&ts| ts > 0);
            let last_activity_at = item
                .get("activityDate")
                .and_then(Value::as_i64)
                .filter(|&ts| ts > 0);
            let tr_status = item.get("status").and_then(Value::as_i64).unwrap_or(0);
            // Transmission status: 0=stopped, 1=check_wait, 2=check, 3=download_wait, 4=download, 5=seed_wait, 6=seed
            let state = match tr_status {
                0 if progress >= 1.0 => "pausedUP".into(),
                0 => "pausedDL".into(),
                1 | 2 => "checkingDL".into(),
                3 | 4 => "downloading".into(),
                5 | 6 => "uploading".into(),
                _ => "unknown".into(),
            };
            snapshots.push(crate::TaskSnapshot {
                info_hash,
                name,
                progress,
                size_bytes,
                download_speed,
                upload_speed,
                downloaded_bytes,
                uploaded_bytes,
                state,
                tag,
                owned_tags,
                ratio,
                seeding_secs,
                added_at,
                completed_at,
                last_activity_at,
                category: None,
                user_tags,
            });
        }
        Ok(snapshots)
    }

    fn task_files_by_hash(
        &self,
        info_hash: &str,
    ) -> Result<Option<crate::TaskFileSet>, DownloaderError> {
        self.tr_task_files_by_hash(info_hash)
    }

    fn task_files_by_instance(
        &self,
        hash: &str,
        id: &str,
        sess: Option<&str>,
    ) -> Result<Option<crate::TaskFileSet>, DownloaderError> {
        self.tr_task_files_by_instance(hash, id, sess)
    }

    fn set_task_tags(&self, info_hash: &str, tags: &[String]) -> Result<(), DownloaderError> {
        self.tr_set_task_tags(info_hash, tags)
    }

    fn set_task_tags_instance(
        &self,
        hash: &str,
        id: &str,
        sess: Option<&str>,
        tags: &[String],
    ) -> Result<(), DownloaderError> {
        self.tr_set_task_tags_instance(hash, id, sess, tags)
    }

    fn set_task_limits(
        &self,
        info_hash: &str,
        upload_limit: Option<u64>,
        download_limit: Option<u64>,
    ) -> Result<(), DownloaderError> {
        self.tr_set_task_limits(info_hash, upload_limit, download_limit)
    }

    fn set_task_limits_instance(
        &self,
        hash: &str,
        id: &str,
        sess: Option<&str>,
        upload_limit: Option<u64>,
        download_limit: Option<u64>,
    ) -> Result<(), DownloaderError> {
        self.tr_set_task_limits_instance(hash, id, sess, upload_limit, download_limit)
    }

    fn ensure_task_instance_labels(
        &self,
        hash: &str,
        id: &str,
        sess: Option<&str>,
        required_labels: &[String],
    ) -> Result<(), DownloaderError> {
        self.tr_ensure_task_instance_labels(hash, id, sess, required_labels)
    }

    fn disk_free_space_for_submit(
        &self,
        save_path: Option<&str>,
        _category: Option<&str>,
    ) -> Result<Vec<crate::DiskSpaceInfo>, DownloaderError> {
        // Transmission's add RPC does not route by category.
        self.tr_disk_free_space_for_submit(save_path)
    }

    fn disk_free_space(&self) -> Result<crate::DiskSpaceInfo, DownloaderError> {
        self.tr_disk_free_space()
    }
}

/// Transmission `tr_stat_errtype`:
/// 0 = OK, 1 = tracker warning, 2 = tracker error, 3 = local error.
/// Only local errors (`3`) indicate a broken task that should trigger replacement;
/// tracker warnings/errors are transient remote tracker states where the task remains usable.
fn is_transmission_local_error(row: &Value) -> bool {
    row["error"].as_i64() == Some(3)
}
