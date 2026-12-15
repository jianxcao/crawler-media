//! Downloaders: qBittorrent / Transmission instances, live tasks, submit.

use std::collections::HashMap;
use std::str::FromStr;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

use crate::blocking_budget::BlockingError;
use crate::http::{err, ok};
use crate::management::ApiState;

#[derive(Deserialize)]
pub(crate) struct SubmitInput {
    pub(super) download_url: String,
    pub(super) title: String,
    #[serde(default)]
    pub(super) site_id: Option<String>,
    #[serde(default)]
    pub(super) torrent_id: Option<String>,
    #[serde(default)]
    pub(super) category: Option<String>,
    #[serde(default)]
    pub(super) publish_time: Option<String>,
    #[serde(default)]
    pub(super) size_bytes: Option<u64>,
    #[serde(default)]
    pub(super) downloader_id: Option<String>,
    /// 投给某个订阅：写 pending + 记 grab，让 Transfer 能收集入库。
    #[serde(default)]
    pub(super) subscribe_id: Option<String>,
    /// Explicit downloader-side directory. For auto_route this is the host-side
    /// path returned by the routing preview and is translated through path_maps.
    #[serde(default)]
    pub(super) save_path: Option<String>,
    #[serde(default)]
    pub(super) auto_route: bool,
    /// D-M5: submit even when the subscription already owns / downloads the slot.
    #[serde(default)]
    pub(super) force: bool,
}

/// 下载器工作失败的两层结果：解析失败 vs 调用失败 vs 预算失败。
pub(super) enum DownloaderWorkError {
    /// `client_for_id` 失败（配置不存在/建连失败）。
    Resolve(String),
    /// 已连上的 client 返回的 DownloaderError。
    Operation(String),
    /// 只读路径的等待预算耗尽（有副作用动作不会出现）。
    Timeout,
    Busy,
    Worker(String),
    /// RPC 已完成，但本地 finalization（如删除 pending 行）失败。
    Finalize(String),
    /// Admission changed while the blocking worker was waiting for Store/client setup.
    Admission(Response),
    StaleTask,
}

impl From<downloader::DownloaderError> for DownloaderWorkError {
    fn from(error: downloader::DownloaderError) -> Self {
        Self::Operation(error.to_string())
    }
}

impl DownloaderWorkError {
    /// Resolve→502、Operation/Worker→500、Timeout→504、Busy→503、
    /// Finalize→500 store.error（remove_task 另行映射 Resolve）。
    pub(super) fn response(self) -> Response {
        match self {
            Self::Admission(response) => response,
            Self::StaleTask => stale_task_response(),
            Self::Resolve(message) => err(StatusCode::BAD_GATEWAY, "downloader.error", &message),
            Self::Operation(message) | Self::Worker(message) => err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "downloader.error",
                &message,
            ),
            Self::Timeout => err(
                StatusCode::GATEWAY_TIMEOUT,
                "downloader.timeout",
                "下载器响应超时",
            ),
            Self::Busy => err(
                StatusCode::SERVICE_UNAVAILABLE,
                "runtime.busy",
                "服务繁忙，请重试",
            ),
            Self::Finalize(message) => {
                err(StatusCode::INTERNAL_SERVER_ERROR, "store.error", &message)
            }
        }
    }
}

/// 解析 client 与随后的 trait 调用必须一起放进同一个 owned blocking 闭包：
/// 非默认下载器的 `client_for_id` 会同步建连，提前 resolve 会阻塞 async worker。
async fn run_downloader<T, F>(
    state: &ApiState,
    downloader_id: Option<domain::DownloaderId>,
    deadline: Option<Duration>,
    work: F,
) -> Result<T, DownloaderWorkError>
where
    T: Send + 'static,
    F: FnOnce(&dyn downloader::Downloader) -> Result<T, downloader::DownloaderError>
        + Send
        + 'static,
{
    let state_for_work = state.clone();
    let job = move || -> Result<T, DownloaderWorkError> {
        let client = crate::delivery::client_for_id(&state_for_work, downloader_id)
            .map_err(|error| DownloaderWorkError::Resolve(error.to_string()))?;
        if deadline.is_none() {
            state_for_work
                .require_writable()
                .and_then(|_| state_for_work.require_write_admitted())
                .map_err(DownloaderWorkError::Admission)?;
        }
        work(client.as_ref()).map_err(|error| DownloaderWorkError::Operation(error.to_string()))
    };
    let outcome = match deadline {
        Some(deadline) => state.http_work.run(deadline, job).await,
        None => state.http_work.run_to_completion(job).await,
    };
    outcome.unwrap_or_else(|error| match error {
        BlockingError::Busy => Err(DownloaderWorkError::Busy),
        BlockingError::Timeout => Err(DownloaderWorkError::Timeout),
        other => Err(DownloaderWorkError::Worker(other.to_string())),
    })
}

/// 只读查询（telemetry / snapshots）：12s 等待预算。
pub(super) async fn run_downloader_read<T, F>(
    state: &ApiState,
    downloader_id: Option<domain::DownloaderId>,
    work: F,
) -> Result<T, DownloaderWorkError>
where
    T: Send + 'static,
    F: FnOnce(&dyn downloader::Downloader) -> Result<T, downloader::DownloaderError>
        + Send
        + 'static,
{
    run_downloader(state, downloader_id, Some(Duration::from_secs(12)), work).await
}

/// 有副作用动作（remove / delete / pause / resume / set_limits）：必须等到
/// worker 真正结束，绝不"超时返回但后台继续删"。
pub(super) async fn run_downloader_action<T, F>(
    state: &ApiState,
    downloader_id: Option<domain::DownloaderId>,
    work: F,
) -> Result<T, DownloaderWorkError>
where
    T: Send + 'static,
    F: FnOnce(&dyn downloader::Downloader) -> Result<T, downloader::DownloaderError>
        + Send
        + 'static,
{
    run_downloader(state, downloader_id, None, work).await
}

/// 有副作用动作 + 本地 finalization 必须同属一个 owned 作业。
///
/// 请求 future 被 drop 时，blocking 闭包仍会跑完 RPC 并执行 `finalize`，
/// 避免“外部任务已删、本地 pending 还在”的不一致。Store 错误单独成
/// [`DownloaderWorkError::Finalize`]，不塞进 `DownloaderError`。
pub(super) async fn run_downloader_action_then<T, F, G>(
    state: &ApiState,
    downloader_id: Option<domain::DownloaderId>,
    work: F,
    finalize: G,
) -> Result<T, DownloaderWorkError>
where
    T: Send + 'static,
    F: FnOnce(domain::DownloaderId, &dyn downloader::Downloader) -> Result<T, DownloaderWorkError>
        + Send
        + 'static,
    G: FnOnce(domain::DownloaderId, &T) -> Result<(), String> + Send + 'static,
{
    let state_for_work = state.clone();
    let job = move || -> Result<T, DownloaderWorkError> {
        let (resolved_dl_id, client, _dl_guard) = {
            let mut attempts = 0u8;
            loop {
                let candidate_id =
                    crate::delivery::resolve_frozen_action_id(&state_for_work, downloader_id)
                        .map_err(|error| DownloaderWorkError::Resolve(error.to_string()))?;
                let guard = if candidate_id.as_uuid().is_nil() {
                    None
                } else {
                    Some(
                        state_for_work
                            .try_enter_downloader_delivery(candidate_id)
                            .ok_or(DownloaderWorkError::Busy)?,
                    )
                };
                let (resolved_id, client) =
                    crate::delivery::resolve_frozen_action_target(&state_for_work, downloader_id)
                        .map_err(|error| DownloaderWorkError::Resolve(error.to_string()))?;
                if resolved_id == candidate_id {
                    break (resolved_id, client, guard);
                }
                drop(guard);
                attempts += 1;
                if attempts >= 2 {
                    return Err(DownloaderWorkError::Busy);
                }
            }
        };
        state_for_work
            .require_writable()
            .and_then(|_| state_for_work.require_write_admitted())
            .map_err(DownloaderWorkError::Admission)?;
        let value = work(resolved_dl_id, client.as_ref())?;
        finalize(resolved_dl_id, &value).map_err(DownloaderWorkError::Finalize)?;
        Ok(value)
    };
    match state.http_work.run_to_completion(job).await {
        Ok(result) => result,
        Err(BlockingError::Busy) => Err(DownloaderWorkError::Busy),
        Err(BlockingError::Timeout) => Err(DownloaderWorkError::Timeout),
        Err(other) => Err(DownloaderWorkError::Worker(other.to_string())),
    }
}

/// 只解析 query 里的 downloader_id（纯字符串处理，不触碰 Store/网络）。
fn routed_task_downloader_id(
    query: &HashMap<String, String>,
) -> Result<Option<domain::DownloaderId>, Response> {
    match query.get("downloader_id").filter(|id| !id.is_empty()) {
        Some(raw) => Ok(Some(domain::DownloaderId::from_str(raw).map_err(|_| {
            err(
                StatusCode::BAD_REQUEST,
                "downloader.invalid_id",
                "下载器 ID 不是合法 UUID",
            )
        })?)),
        None => Ok(None),
    }
}

pub(super) fn task_state(raw: &str, progress: f64) -> &'static str {
    match raw {
        "error" => "error",
        "missingFiles" => "missing",
        "stalledDL" => "stalled",
        "downloading" | "forcedDL" | "metaDL" | "forcedMetaDL" | "allocating" => "downloading",
        "queuedDL" | "queuedUP" | "queuedForChecking" => "queued",
        "pausedDL" | "pausedUP" | "stoppedDL" | "stoppedUP" => "paused",
        "checkingDL" | "checkingUP" | "checkingResumeData" | "moving" => "checking",
        // Seeding states: the bytes are complete.
        "uploading" | "stalledUP" | "forcedUP" => "completed",
        _ if progress >= 1.0 => "completed",
        _ => "unknown",
    }
}

/// DELETE /downloaders/tasks/{hash}?delete_files=false
pub(crate) async fn delete_task(
    State(state): State<ApiState>,
    Path(hash): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let delete_files = query.get("delete_files").is_some_and(|v| v == "true");
    let downloader_id = match routed_task_downloader_id(&query) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let state_for_stage = state.clone();
    let state_for_finalize = state.clone();
    match run_downloader_action_then(
        &state,
        downloader_id,
        move |dl_id, client| {
            delete_frozen_task(&state_for_stage, dl_id, client, &hash, delete_files)
                .map_err(Into::into)
        },
        move |_dl_id, snapshot| {
            crate::http::store_wait::with_foreground_store(&state_for_finalize, |store| {
                state_for_finalize
                    .require_writable()
                    .and_then(|_| state_for_finalize.require_write_admitted())
                    .map_err(|response| {
                        format!(
                            "task delete finalization admission changed: {}",
                            response.status()
                        )
                    })?;
                crate::http::subscriptions::finalize_deleted_task_from_snapshot(
                    store,
                    snapshot,
                    delete_files,
                    crate::job_loop::unix_now(),
                )
            })
            .map_err(|response| {
                format!("task delete finalization rejected ({})", response.status())
            })?
        },
    )
    .await
    {
        Ok(_) => ok(json!({"ok": true})).into_response(),
        Err(error) => error.response(),
    }
}

/// A task-center deletion explicitly targets the live task on this frozen
/// connection. Never acknowledge a different endpoint's ownership records,
/// even if declared under the same configured DownloaderId and content hash.
fn delete_frozen_task(
    state: &ApiState,
    downloader_id: domain::DownloaderId,
    client: &dyn downloader::Downloader,
    hash: &str,
    delete_files: bool,
) -> Result<crate::http::subscriptions::TaskDeletionSnapshot, downloader::DownloaderError> {
    let endpoint = client.endpoint();
    let mut snapshot = crate::http::subscriptions::capture_task_deletion_snapshot(
        &state.store,
        downloader_id,
        Some(hash),
        endpoint.as_deref(),
        &[],
    )
    .map_err(downloader::DownloaderError::Message)?;
    // Bound recovery evidence must be captured before observing absence.
    let absent_boost_facts = crate::http::subscriptions::capture_absent_boost_intents(
        &state.store,
        downloader_id,
        hash,
        endpoint.as_deref(),
        None,
    )
    .map_err(downloader::DownloaderError::Message)?;
    let live = endpoint
        .as_ref()
        .map(|_| client.query_task_status(hash, ""))
        .transpose()?;
    if live.as_ref().is_some_and(|query| !query.exists) {
        snapshot.retain_operations(|_, _, _| false);
        // The original RPC may have completed before its response was saved.
        // Settle only an existing intent bound to this endpoint; no retry RPC.
        snapshot.boost_facts = absent_boost_facts;
        return Ok(snapshot);
    }
    let instance = live.as_ref().and_then(|query| {
        query
            .task_instance_id
            .as_deref()
            .zip(query.session_id.as_deref())
    });
    if let Some(query) = live.as_ref()
        && !query
            .info_hash
            .as_deref()
            .is_some_and(|value| value.eq_ignore_ascii_case(hash))
    {
        return Err(downloader::unproven(
            "remote task hash changed before removal",
        ));
    }
    // Transmission can pin deletion to an exact daemon task, unlike a
    // hash-only adapter. Incomplete identity must never downgrade that proof.
    if endpoint
        .as_deref()
        .is_some_and(|endpoint| endpoint.starts_with("transmission|"))
        && !instance.is_some_and(|(id, session)| {
            id.parse::<i64>().is_ok_and(|id| id > 0) && !session.trim().is_empty()
        })
    {
        return Err(downloader::unproven(
            "Transmission task removal requires a live instance ID and session",
        ));
    }
    if let Some((instance, session)) = instance {
        snapshot.retain_operations(|_, saved_session, saved_instance| {
            saved_session == Some(session) && saved_instance == Some(instance)
        });
    }
    snapshot.boost_facts =
        crate::download_service::task_delete_boost::stage_boost_tasks_before_delete(
            state,
            client,
            downloader_id,
            hash,
            delete_files,
            crate::job_loop::unix_now(),
            Some(&snapshot.ownership_tags()),
        )?;
    if let Some((id, session)) = instance {
        client.delete_task_instance(hash, id, Some(session), delete_files)?;
    } else {
        client.delete_task(hash, delete_files)?;
    }
    Ok(snapshot)
}

/// POST /downloaders/tasks/{hash}/pause
pub(crate) async fn pause_task(
    State(state): State<ApiState>,
    Path(hash): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let downloader_id = match routed_task_downloader_id(&query) {
        Ok(id) => id,
        Err(response) => return response,
    };
    match run_downloader_action(&state, downloader_id, move |client| {
        client.pause_task(&hash)
    })
    .await
    {
        Ok(()) => ok(json!({"ok": true})).into_response(),
        Err(error) => error.response(),
    }
}

/// POST /downloaders/tasks/{hash}/resume
pub(crate) async fn resume_task(
    State(state): State<ApiState>,
    Path(hash): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let downloader_id = match routed_task_downloader_id(&query) {
        Ok(id) => id,
        Err(response) => return response,
    };
    match run_downloader_action(&state, downloader_id, move |client| {
        client.resume_task(&hash)
    })
    .await
    {
        Ok(()) => ok(json!({"ok": true})).into_response(),
        Err(error) => error.response(),
    }
}

// ---------------------------------------------------------------------------
// Subscription-delivered tasks, addressed by the task-center `id`
// ---------------------------------------------------------------------------
//
/// Task actions address a listed delivery, not a reusable subscription slot.
fn parse_task_id(raw: &str) -> Option<(domain::SubscribeId, &str)> {
    let raw = raw.strip_prefix("pending:")?;
    let (subscribe, operation) = raw.split_once(':')?;
    if operation.is_empty() {
        return None;
    }
    Some((domain::SubscribeId::from_str(subscribe).ok()?, operation))
}

fn stale_task_response() -> Response {
    err(
        StatusCode::CONFLICT,
        "task.stale",
        "任务已变化，请刷新后重新确认",
    )
}

#[derive(Deserialize)]
pub(crate) struct TaskInput {
    task_id: String,
    #[serde(default)]
    delete_files: bool,
}

#[path = "tasks/pending_removal.rs"]
mod pending_removal;

async fn capture_task(
    state: &ApiState,
    task_id: String,
) -> Result<pending_removal::RemovalTarget, Response> {
    let target =
        crate::http::store_wait::store_read(state, &[store::Db::Subscribe], move |store| {
            pending_removal::RemovalTarget::capture(store, &task_id)
        })
        .await
        .map_err(|error| error.response())?;
    match target {
        Ok(target) => Ok(target),
        Err(pending_removal::CaptureError::InvalidId) => Err(err(
            StatusCode::NOT_FOUND,
            "task.missing",
            "任务未确认或不存在",
        )),
        Err(pending_removal::CaptureError::Stale) => Err(stale_task_response()),
        Err(pending_removal::CaptureError::Store(error)) => {
            tracing::error!(%error, "读取任务归属失败");
            Err(err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store.error",
                "读取任务归属失败",
            ))
        }
    }
}

/// POST /downloaders/tasks/remove — remove the exact confirmed delivery
/// observed for a subscription task, not a later task for the same enclosure.
pub(crate) async fn remove_task(
    State(state): State<ApiState>,
    Json(body): Json<TaskInput>,
) -> Response {
    let target = match capture_task(&state, body.task_id).await {
        Ok(found) => std::sync::Arc::new(found),
        Err(response) => return response,
    };
    let subscribe_id = target.subscribe_id;
    let pending_dl_id = target.row.pending.downloader_id;
    let delete_files = body.delete_files;
    let target_for_rpc = target.clone();
    let worker = state.clone();
    let finalizer = state.clone();
    // The owned blocking job finishes both sides even if the request is dropped.
    match run_downloader_action_then(
        &state,
        pending_dl_id,
        move |dl_id, client| target_for_rpc.remove(&worker, dl_id, client, delete_files),
        move |_dl_id, snapshot| {
            crate::http::store_wait::with_foreground_store(&finalizer, |store| {
                finalizer
                    .require_writable()
                    .and_then(|_| finalizer.require_write_admitted())
                    .map_err(|response| {
                        format!(
                            "pending finalization admission changed: {}",
                            response.status()
                        )
                    })?;
                crate::http::subscriptions::finalize_deleted_task_from_snapshot(
                    store,
                    snapshot,
                    delete_files,
                    crate::job_loop::unix_now(),
                )?;
                store
                    .delete_observed_pending(subscribe_id, &target.row)
                    .map_err(|error| error.to_string())?;
                Ok(())
            })
            .map_err(|response| format!("pending finalization rejected ({})", response.status()))?
        },
    )
    .await
    {
        Ok(_) => {}
        Err(DownloaderWorkError::Resolve(message)) => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "downloader.error",
                &message,
            );
        }
        Err(error) => return error.response(),
    }
    ok(json!({
        "ok": true,
        "subscribe_id": subscribe_id.to_string(),
        "delete_files": delete_files,
    }))
    .into_response()
}

/// POST /downloaders/tasks/replace — search for an alternative source.
///
/// Queues an immediate one-shot `subscribe_search` for the owning Subscribe
/// with the stalled enclosure excluded, so this round can only select a
/// *different* source. The stalled task is deliberately left in place: it keeps
/// seeding/downloading until a replacement actually lands.
pub(crate) async fn replace_task(
    State(state): State<ApiState>,
    Json(body): Json<TaskInput>,
) -> Response {
    let target = match capture_task(&state, body.task_id).await {
        Ok(target) => target,
        Err(response) => return response,
    };
    let subscribe_id = target.subscribe_id;
    let enclosure = &target.row.pending.torrent.enclosure;
    let payload = json!({
        "subscribe_id": subscribe_id.to_string(),
        "exclude_enclosure": enclosure,
    })
    .to_string();
    let worker = state.clone();
    match state
        .http_work
        .run_to_completion(move || {
            // Same lock order as other Subscribe decisions; the guarded phase
            // only reads SQLite and enqueues. No downloader or Site I/O here.
            let guard = worker.subscribe_guard(subscribe_id);
            let _guard = guard.lock();
            if let Err(error) = target.ensure_current(&worker) {
                return error.response();
            }
            let queue = match worker.jobs.acquire() {
                Ok(queue) => queue,
                Err(error) => return crate::http::jobs::jobs_acquire_response(error),
            };
            if let Err(response) = worker
                .require_writable()
                .and_then(|_| worker.require_write_admitted())
            {
                return response;
            }
            let job = match queue.enqueue_with_key(
                jobs::JobIdentity::subscribe_search(subscribe_id),
                &payload,
                crate::job_loop::unix_now(),
                Some(&format!("subscribe:{subscribe_id}")),
            ) {
                Ok(job) => job,
                Err(error) => {
                    return err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "job.enqueue_failed",
                        &error.to_string(),
                    );
                }
            };
            tracing::info!(
                subscribe_id = %subscribe_id,
                excluded = %target.row.pending.torrent.enclosure,
                job_id = %job.id,
                "已为卡住的任务排队换源搜索"
            );
            ok(json!({
                "ok": true,
                "subscribe_id": subscribe_id.to_string(),
                "job_id": job.id.to_string(),
            }))
            .into_response()
        })
        .await
    {
        Ok(response) => response,
        Err(error) => {
            tracing::warn!(%error, "Downloader replacement job could not be admitted");
            crate::http::store_wait::busy_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_task_id, task_state};

    #[test]
    fn task_id_addresses_an_operation_not_a_slot() {
        let (subscribe, operation) =
            parse_task_id("pending:11111111-1111-1111-1111-111111111111:fixture-operation")
                .expect("valid task id");
        assert_eq!(
            subscribe.to_string(),
            "11111111-1111-1111-1111-111111111111"
        );
        assert_eq!(operation, "fixture-operation");
        assert!(
            parse_task_id("11111111-1111-1111-1111-111111111111:https://pt.example/dl").is_none()
        );
        assert!(parse_task_id("pending:11111111-1111-1111-1111-111111111111:").is_none());
    }

    #[test]
    fn qbittorrent_states_map_onto_the_task_center_vocabulary() {
        assert_eq!(task_state("stalledDL", 0.4), "stalled");
        assert_eq!(task_state("error", 0.0), "error");
        assert_eq!(task_state("missingFiles", 0.0), "missing");
        assert_eq!(task_state("downloading", 0.4), "downloading");
        assert_eq!(task_state("forcedDL", 0.4), "downloading");
        assert_eq!(task_state("metaDL", 0.0), "downloading");
        assert_eq!(task_state("queuedDL", 0.0), "queued");
        assert_eq!(task_state("pausedDL", 0.4), "paused");
        assert_eq!(task_state("stoppedUP", 1.0), "paused");
        assert_eq!(task_state("checkingDL", 0.0), "checking");
        assert_eq!(task_state("uploading", 1.0), "completed");
        assert_eq!(task_state("stalledUP", 1.0), "completed");
        // Unknown strings with complete bytes are complete; otherwise unknown.
        assert_eq!(task_state("somethingNew", 1.0), "completed");
        assert_eq!(task_state("somethingNew", 0.3), "unknown");
    }
}
