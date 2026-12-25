//! Standalone HTTP controls for the audio fingerprint intro/outro queue.
use axum::{
    Json,
    body::Bytes,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    http::{err, ok},
    management::ApiState,
    probe_settings::FingerprintProbeSettings,
};

pub(crate) async fn get(State(state): State<ApiState>) -> Response {
    super::store_wait::store_read(&state, &[store::Db::App], |store| {
        match FingerprintProbeSettings::load(store) {
            Ok(settings) => ok(json!(settings)).into_response(),
            Err(error) => store_error(error),
        }
    })
    .await
    .unwrap_or_else(|error| error.response())
}

pub(crate) async fn put(State(state): State<ApiState>, Json(body): Json<Value>) -> Response {
    let Ok(settings) = serde_json::from_value::<FingerprintProbeSettings>(body) else {
        return err(
            StatusCode::BAD_REQUEST,
            "probe.invalid",
            "片头片尾声纹设置需要完整的并发数与暂停布尔值",
        );
    };
    if let Err(message) = settings.validate() {
        return err(StatusCode::BAD_REQUEST, "probe.invalid", &message);
    }
    save_and_apply(&state, settings).await.unwrap_or_else(|r| r)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchFingerprintSettingsRequest {
    workers: usize,
}

pub(crate) async fn patch(State(state): State<ApiState>, Json(body): Json<Value>) -> Response {
    let Ok(req) = serde_json::from_value::<PatchFingerprintSettingsRequest>(body) else {
        return err(
            StatusCode::BAD_REQUEST,
            "probe.invalid",
            "部分更新片头片尾声纹设置仅接受 workers 字段",
        );
    };
    if let Err(message) = (FingerprintProbeSettings {
        workers: req.workers,
        paused: false,
    })
    .validate()
    {
        return err(StatusCode::BAD_REQUEST, "probe.invalid", &message);
    }
    let workers = req.workers;
    match persist_and_publish_settings(&state, false, move |app| {
        let current = load_settings_in_app(app)?;
        Ok(FingerprintProbeSettings {
            workers,
            paused: current.paused,
        })
    })
    .await
    {
        Ok(saved) => {
            tracing::info!(?saved, "片头片尾声纹队列并发设置已保存并生效");
            ok(json!(saved)).into_response()
        }
        Err(response) => response,
    }
}

fn load_settings_in_app(
    app: &store::App<'_>,
) -> Result<FingerprintProbeSettings, store::StoreError> {
    match app.get_setting(crate::settings_keys::PROBE_FINGERPRINT)? {
        Some(raw) => {
            let parsed = serde_json::from_str::<FingerprintProbeSettings>(&raw)?;
            parsed.validate().map_err(store::StoreError::Invalid)?;
            Ok(parsed)
        }
        None => Ok(FingerprintProbeSettings::default()),
    }
}

async fn persist_and_publish_settings<F>(
    state: &ApiState,
    explicit_pause: bool,
    compute_next: F,
) -> Result<FingerprintProbeSettings, Response>
where
    F: FnOnce(&store::App<'_>) -> Result<FingerprintProbeSettings, store::StoreError>
        + Send
        + 'static,
{
    let probe = state.probe.clone();
    let next = super::store_wait::store_write(state, move |store| {
        store
            .writers()
            .with_app(|app| {
                let next = compute_next(app)?;
                let raw = serde_json::to_string(&next)?;
                app.put_setting(crate::settings_keys::PROBE_FINGERPRINT, &raw)?;
                // Keep publication ordered with concurrent saves. Pure in-memory admission
                // update; performs no DB/file IO and never interrupts active reads.
                if explicit_pause {
                    probe.publish_fingerprint_pause_request(next);
                } else {
                    probe.publish_fingerprint_settings(next);
                }
                Ok(next)
            })
            .map_err(store_error)
    })
    .await??;
    if let Some(hook) = state.fingerprint_settings_after_write_barrier.clone() {
        let _ = tokio::task::spawn_blocking(move || hook(next.workers, next.paused)).await;
    }
    let probe = state.probe.clone();
    if let Err(error) = tokio::task::spawn_blocking(move || {
        probe.reconcile_fingerprint_dispatch_after_settings();
    })
    .await
    {
        tracing::warn!(%error, "声纹设置生效后重协调派发窗口失败，等待后台轮询兜底");
        state.probe.wake_dispatch();
    }
    Ok(next)
}

async fn save_and_apply(
    state: &ApiState,
    settings: FingerprintProbeSettings,
) -> Result<Response, Response> {
    let saved = persist_and_publish_settings(state, false, move |_| Ok(settings)).await?;
    tracing::info!(?saved, "片头片尾声纹队列设置已保存并生效");
    Ok(ok(json!(saved)).into_response())
}

async fn update_paused(state: &ApiState, paused: bool) -> Result<(), Response> {
    let _ = persist_and_publish_settings(state, paused, move |app| {
        let current = load_settings_in_app(app)?;
        Ok(FingerprintProbeSettings {
            workers: current.workers,
            paused,
        })
    })
    .await?;
    Ok(())
}

async fn build_status_response(state: &ApiState) -> Response {
    let paused = state.probe.fingerprint_is_paused();
    let background_paused = state.probe.background_is_paused();
    let remote_reads_paused = state.probe.remote_reads_are_paused();
    let workers = state.probe.fingerprint_worker_limit();
    let active_workers = state.probe.active_fingerprint_workers();
    super::store_wait::store_read(state, &[store::Db::Library], move |store| {
        let counts = match store.fingerprint_queue_counts() {
            Ok(counts) => counts,
            Err(error) => return store_error(error),
        };
        ok(json!({
            "paused": paused,
            "background_paused": background_paused,
            "remote_reads_paused": remote_reads_paused,
            "workers": workers,
            "active_workers": active_workers,
            "queued_fingerprint": counts.queued_fingerprint,
            "running_fingerprint": counts.running_fingerprint,
            "queued_analysis": counts.queued_analysis,
            "running_analysis": counts.running_analysis,
            "total_pending": counts.total_pending,
            "libraries": counts.libraries,
        }))
        .into_response()
    })
    .await
    .unwrap_or_else(|error| error.response())
}

pub(crate) async fn status(State(state): State<ApiState>) -> Response {
    build_status_response(&state).await
}

pub(crate) async fn pause(State(state): State<ApiState>) -> Response {
    if let Err(response) = update_paused(&state, true).await {
        return response;
    }
    tracing::info!("片头片尾声纹独立队列已暂停（不影响媒体信息探测）");
    build_status_response(&state).await
}

pub(crate) async fn resume(State(state): State<ApiState>) -> Response {
    if let Err(response) = update_paused(&state, false).await {
        return response;
    }
    tracing::info!("片头片尾声纹独立队列已恢复执行");
    build_status_response(&state).await
}

fn deserialize_non_null_present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelFingerprintRequest {
    #[serde(default, deserialize_with = "deserialize_non_null_present")]
    library_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_non_null_present")]
    media_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_non_null_present")]
    season: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_non_null_present")]
    file_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_non_null_present")]
    include_running: Option<bool>,
}

fn validate_optional_scope_id(
    field: &str,
    value: Option<String>,
) -> Result<Option<String>, Response> {
    match value {
        None => Ok(None),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Err(err(
                    StatusCode::BAD_REQUEST,
                    "probe.invalid",
                    &format!("取消片头片尾任务参数 {field} 不能为空"),
                ))
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
    }
}

pub(crate) async fn cancel(State(state): State<ApiState>, body: Bytes) -> Response {
    let trimmed = body
        .iter()
        .all(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'));
    let parsed = if trimmed {
        CancelFingerprintRequest::default()
    } else {
        match serde_json::from_slice::<CancelFingerprintRequest>(&body) {
            Ok(req) => req,
            Err(_) => {
                return err(
                    StatusCode::BAD_REQUEST,
                    "probe.invalid",
                    "取消片头片尾任务参数格式无效",
                );
            }
        }
    };
    let library_id = match validate_optional_scope_id("library_id", parsed.library_id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let media_id = match validate_optional_scope_id("media_id", parsed.media_id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let file_id = match validate_optional_scope_id("file_id", parsed.file_id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let scope = store::FingerprintCancelScope {
        library_id,
        media_id,
        season: parsed.season,
        file_id,
        include_running: parsed.include_running.unwrap_or(true),
    };
    let global_cancel = scope.library_id.is_none()
        && scope.media_id.is_none()
        && scope.season.is_none()
        && scope.file_id.is_none();
    let worker = state.clone();
    let result = state
        .http_work
        .run_to_completion(move || {
            let outcome = super::store_wait::with_foreground_store(&worker, |store| {
                store.library_write(|db| db.cancel_fingerprint_probe_work(&scope, "manual_cancel"))
            });
            let mut aborted_running = 0;
            if let Ok(Ok(summary)) = &outcome {
                if let Some(hook) = worker.fingerprint_cancel_after_write_barrier.clone() {
                    hook();
                }
                aborted_running = worker
                    .probe
                    .abort_matching_active_fingerprints(&scope, &summary.cancelled_unit_keys);
                worker
                    .probe
                    .purge_cancelled_fingerprint(summary, global_cancel);
            }
            (outcome, aborted_running)
        })
        .await;
    match result {
        Ok((Ok(Ok(summary)), aborted_running)) => {
            tracing::info!(
                cancelled_units = summary.cancelled_units,
                aborted_running,
                global_cancel,
                "已取消片头片尾声纹任务"
            );
            ok(json!({
                "cancelled_units": summary.cancelled_units,
                "aborted_running": aborted_running,
            }))
            .into_response()
        }
        Ok((Ok(Err(error)), _)) => store_error(error),
        Ok((Err(response), _)) => response,
        Err(crate::blocking_budget::BlockingError::Busy) => super::store_wait::busy_response(),
        Err(error) => super::store_wait::StoreCallError::Worker(error.to_string()).response(),
    }
}

fn store_error(error: store::StoreError) -> Response {
    tracing::error!(%error, "片头片尾声纹队列设置存取失败");
    err(
        StatusCode::INTERNAL_SERVER_ERROR,
        "store.error",
        "片头片尾声纹队列设置存取失败",
    )
}
