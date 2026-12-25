//! Admin HTTP API (`/api/v1/notifications/*`) and public WeCom webhook re-exports.

#[path = "notifications_bindings.rs"]
mod bindings;
#[path = "notifications_image.rs"]
mod image_upload;
#[path = "notifications_test.rs"]
mod test_channel;
#[path = "notifications_wecom.rs"]
mod wecom;

pub(crate) use bindings::{
    delete_binding, get_binding_flow, issue_pairing_code, list_bindings, start_binding_flow,
    submit_binding_flow_input,
};
pub(crate) use test_channel::test_channel;
pub(crate) use wecom::{wecom_webhook_receive, wecom_webhook_verify};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use domain::{
    CategorySubscription, DefaultNotificationImageMode, NotificationBindingId,
    NotificationCategory, NotificationChannelId, NotificationDeliveryStatus,
    NotificationOwnerScope, redact_notification_text,
};
use serde::Deserialize;
use serde_json::{Value, json};
use store::{
    DeliveryLogFilter, NewNotificationChannel, NotificationChannelPatchOutcome,
    NotificationChannelRecord, UpdateNotificationChannel,
};

use crate::http::{err, ok, store_wait};
use crate::management::ApiState;
use crate::notifications::default_image::{self, DefaultImageError};
use crate::notifications::hub::{NotificationError, NotificationHub};

fn channel_dto(
    hub: &NotificationHub,
    record: &NotificationChannelRecord,
    binding_count: usize,
) -> Value {
    let raw_cfg: Value = serde_json::from_str(&record.config_json)
        .unwrap_or_else(|_| Value::Object(Default::default()));
    let redacted_cfg = hub
        .registry()
        .get(&record.kind)
        .map(|driver| driver.redact_config(&raw_cfg))
        .unwrap_or_else(|| json!({}));
    json!({
        "id": record.id,
        "kind": record.kind,
        "name": record.name,
        "enabled": record.enabled,
        "interactive_enabled": record.interactive_enabled,
        "categories": record.categories,
        "config": redacted_cfg,
        "owner_scope": record.owner_scope,
        "status": record.status,
        "last_error": record.last_error.as_deref().map(redact_notification_text),
        "revision": record.revision,
        "binding_count": binding_count,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
    })
}

pub(super) fn store_err(e: impl std::fmt::Display) -> Response {
    err(
        StatusCode::INTERNAL_SERVER_ERROR,
        "store.error",
        &redact_notification_text(&e.to_string()),
    )
}

pub(super) fn notification_error_response(error: NotificationError) -> Response {
    match error {
        NotificationError::UnknownKind(k) => err(
            StatusCode::BAD_REQUEST,
            "notification.unknown_kind",
            &format!("不支持的通知渠道类型：{k}"),
        ),
        NotificationError::Config(cfg) => err(
            StatusCode::BAD_REQUEST,
            "notification.invalid_config",
            &redact_notification_text(&cfg.to_string()),
        ),
        NotificationError::InvalidUrl { field, message } => err(
            StatusCode::BAD_REQUEST,
            "notification.invalid_url",
            &format!("{field}: {}", redact_notification_text(&message)),
        ),
        NotificationError::NoTarget => err(
            StatusCode::BAD_REQUEST,
            "notification.no_target",
            "未配置发送目标（请先填写默认目标或完成账号绑定）",
        ),
        NotificationError::ReadOnly => err(
            StatusCode::CONFLICT,
            "instance.read_only",
            "实例当前处于只读模式",
        ),
        NotificationError::Store(store::StoreError::WriteBusy) => store_wait::busy_response(),
        NotificationError::Store(e) => store_err(e),
        NotificationError::Internal(msg) => err(
            StatusCode::BAD_REQUEST,
            "notification.error",
            &redact_notification_text(&msg),
        ),
    }
}

fn default_image_error_response(error: DefaultImageError) -> Response {
    match error {
        DefaultImageError::Empty
        | DefaultImageError::TooLarge { .. }
        | DefaultImageError::UnsupportedFormat
        | DefaultImageError::InvalidUrl(_) => err(
            StatusCode::BAD_REQUEST,
            "notification.default_image_invalid",
            &error.to_string(),
        ),
        DefaultImageError::Store(store::StoreError::WriteBusy) => store_wait::busy_response(),
        DefaultImageError::Store(e) => store_err(e),
        DefaultImageError::Io(e) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "notification.io",
            &redact_notification_text(&e.to_string()),
        ),
    }
}

pub(super) fn parse_channel_id(raw: &str) -> Result<NotificationChannelId, Response> {
    raw.parse::<NotificationChannelId>().map_err(|_| {
        err(
            StatusCode::BAD_REQUEST,
            "notification.invalid_id",
            "无效的渠道 ID",
        )
    })
}

pub(super) fn parse_binding_id(raw: &str) -> Result<NotificationBindingId, Response> {
    raw.parse::<NotificationBindingId>().map_err(|_| {
        err(
            StatusCode::BAD_REQUEST,
            "notification.invalid_id",
            "无效的绑定 ID",
        )
    })
}

pub(crate) async fn get_settings(State(state): State<ApiState>) -> Response {
    store_wait::store_read(&state, &[store::Db::App], |store| {
        ok(json!(default_image::load_settings(&store))).into_response()
    })
    .await
    .unwrap_or_else(|e| e.response())
}

#[derive(Deserialize)]
pub(crate) struct PutSettingsInput {
    default_image_mode: DefaultNotificationImageMode,
    #[serde(default)]
    default_image_url: Option<String>,
}

pub(crate) async fn put_settings(
    State(state): State<ApiState>,
    Json(input): Json<PutSettingsInput>,
) -> Response {
    let self_listen = state.self_listen;
    store_wait::store_write(&state, move |store| {
        match default_image::save_settings(
            &store,
            input.default_image_mode,
            input.default_image_url,
            self_listen,
        ) {
            Ok(settings) => ok(json!(settings)).into_response(),
            Err(error) => default_image_error_response(error),
        }
    })
    .await
    .unwrap_or_else(|r| r)
}

pub(crate) async fn upload_default_image(
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = state.require_writable() {
        return response;
    }
    let bytes = match image_upload::extract_uploaded_image_bytes(&headers, &body) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let data_dir = state.store.data_dir().to_path_buf();
    let stored = match state
        .fs_work
        .run_to_completion(move || default_image::store_uploaded_image(&data_dir, &bytes))
        .await
    {
        Ok(Ok(path)) => path,
        Ok(Err(error)) => return default_image_error_response(error),
        Err(_) => {
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "runtime.busy",
                "服务繁忙，请重试",
            );
        }
    };
    let self_listen = state.self_listen;
    store_wait::store_write(&state, move |store| {
        let current = default_image::load_settings(&store);
        match default_image::save_settings(
            &store,
            DefaultNotificationImageMode::Upload,
            current.default_image_url,
            self_listen,
        ) {
            Ok(settings) => {
                tracing::info!(path = %stored.display(), "已更新默认通知封面");
                ok(json!(settings)).into_response()
            }
            Err(error) => default_image_error_response(error),
        }
    })
    .await
    .unwrap_or_else(|r| r)
}

pub(crate) async fn delete_default_image(State(state): State<ApiState>) -> Response {
    if let Err(response) = state.require_writable() {
        return response;
    }
    let data_dir = state.store.data_dir().to_path_buf();
    match state
        .fs_work
        .run_to_completion(move || default_image::delete_uploaded_image(&data_dir))
        .await
    {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => return default_image_error_response(error),
        Err(_) => {
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "runtime.busy",
                "服务繁忙，请重试",
            );
        }
    }
    let self_listen = state.self_listen;
    store_wait::store_write(&state, move |store| {
        let current = default_image::load_settings(&store);
        let next_mode = if current.default_image_mode == DefaultNotificationImageMode::Upload {
            DefaultNotificationImageMode::Builtin
        } else {
            current.default_image_mode
        };
        match default_image::save_settings(
            &store,
            next_mode,
            current.default_image_url,
            self_listen,
        ) {
            Ok(settings) => ok(json!(settings)).into_response(),
            Err(error) => default_image_error_response(error),
        }
    })
    .await
    .unwrap_or_else(|r| r)
}

pub(crate) async fn list_channel_kinds(State(state): State<ApiState>) -> Response {
    let kinds = state.notifications().registry().descriptors();
    let categories: Vec<Value> = NotificationCategory::all()
        .iter()
        .map(|cat| {
            json!({
                "id": cat.as_str(),
                "label": cat.label(),
                "default_enabled": cat.default_enabled(),
            })
        })
        .collect();
    ok(json!({ "kinds": kinds, "categories": categories })).into_response()
}

pub(crate) async fn list_channels(State(state): State<ApiState>) -> Response {
    let hub = state.notifications().clone();
    store_wait::store_read(&state, &[store::Db::App], move |store| {
        let channels = match store.list_notification_channels() {
            Ok(list) => list,
            Err(e) => return store_err(e),
        };
        let mut out = Vec::with_capacity(channels.len());
        for ch in channels {
            let binding_count = store
                .list_notification_bindings(ch.id)
                .map(|b| b.len())
                .unwrap_or(0);
            out.push(channel_dto(&hub, &ch, binding_count));
        }
        ok(Value::Array(out)).into_response()
    })
    .await
    .unwrap_or_else(|e| e.response())
}

#[derive(Deserialize)]
pub(crate) struct CreateChannelInput {
    kind: String,
    name: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    interactive_enabled: bool,
    #[serde(default)]
    categories: Option<CategorySubscription>,
    #[serde(default)]
    config: Value,
}

fn default_true() -> bool {
    true
}

pub(crate) async fn create_channel(
    State(state): State<ApiState>,
    Json(input): Json<CreateChannelInput>,
) -> Response {
    let name = input.name.trim().to_string();
    if name.is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            "notification.invalid_name",
            "渠道名称不能为空",
        );
    }
    let hub = state.notifications().clone();
    let cfg_input = if input.config.is_null() {
        json!({})
    } else {
        input.config
    };
    let normalized = match hub.validate_channel_config(&input.kind, &cfg_input, None) {
        Ok(v) => v,
        Err(e) => return notification_error_response(e),
    };
    let categories = input.categories.unwrap_or_default();
    let record = match store_wait::store_write(&state, move |store| {
        match store.create_notification_channel(&NewNotificationChannel {
            id: None,
            kind: input.kind,
            name,
            enabled: input.enabled,
            interactive_enabled: input.interactive_enabled,
            categories,
            config_json: normalized.to_string(),
            state_json: None,
            owner_scope: NotificationOwnerScope::Global,
            owner_user_id: None,
        }) {
            Ok(rec) => Ok(rec),
            Err(store::StoreError::WriteBusy) => Err(store_wait::busy_response()),
            Err(e) => Err(store_err(e)),
        }
    })
    .await
    {
        Ok(Ok(rec)) => rec,
        Ok(Err(resp)) | Err(resp) => return resp,
    };
    hub.reload_channel(record.id).await;
    ok(channel_dto(&hub, &record, 0)).into_response()
}

#[derive(Deserialize)]
pub(crate) struct PatchChannelInput {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    interactive_enabled: Option<bool>,
    #[serde(default)]
    categories: Option<CategorySubscription>,
    #[serde(default)]
    config: Option<Value>,
    #[serde(default)]
    revision: Option<i64>,
}

fn channel_identity_changed(kind: &str, prev: &Value, next: &Value) -> bool {
    let field_diff = |k: &str| {
        prev.get(k).and_then(Value::as_str).map(str::trim)
            != next.get(k).and_then(Value::as_str).map(str::trim)
    };
    match kind {
        "telegram" => field_diff("bot_token"),
        "weixin_ilink" => {
            field_diff("bot_token") || field_diff("bound_user_id") || field_diff("base_url")
        }
        _ => false,
    }
}

pub(crate) async fn patch_channel(
    State(state): State<ApiState>,
    Path(id_raw): Path<String>,
    Json(input): Json<PatchChannelInput>,
) -> Response {
    let id = match parse_channel_id(&id_raw) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let existing = match store_wait::store_read(&state, &[store::Db::App], move |store| {
        store.get_notification_channel(id)
    })
    .await
    {
        Ok(Ok(Some(rec))) => rec,
        Ok(Ok(None)) => {
            return err(
                StatusCode::NOT_FOUND,
                "notification.not_found",
                "通知渠道不存在",
            );
        }
        Ok(Err(e)) => return store_err(e),
        Err(e) => return e.response(),
    };
    let expected_revision = input.revision.unwrap_or(existing.revision);
    let hub = state.notifications().clone();
    let config_changed = input.config.is_some();
    let (next_config_json, reset_state) = if let Some(patch_cfg) = input.config {
        let prev_cfg: Value = serde_json::from_str(&existing.config_json)
            .unwrap_or_else(|_| Value::Object(Default::default()));
        match hub.validate_channel_config(&existing.kind, &patch_cfg, Some(&prev_cfg)) {
            Ok(v) => {
                let changed = channel_identity_changed(&existing.kind, &prev_cfg, &v);
                (Some(v.to_string()), changed)
            }
            Err(e) => return notification_error_response(e),
        }
    } else {
        (None, false)
    };
    let next_name = match input.name {
        Some(n) => {
            let trimmed = n.trim().to_string();
            if trimmed.is_empty() {
                return err(
                    StatusCode::BAD_REQUEST,
                    "notification.invalid_name",
                    "渠道名称不能为空",
                );
            }
            Some(trimmed)
        }
        None => None,
    };
    let updated = match store_wait::store_write(&state, move |store| {
        let patch = UpdateNotificationChannel {
            name: next_name,
            enabled: input.enabled,
            interactive_enabled: input.interactive_enabled,
            categories: input.categories,
            config_json: next_config_json,
            state_json: reset_state.then(|| "{}".to_string()),
        };
        match store.update_notification_channel_cas(id, expected_revision, &patch, config_changed) {
            Ok(NotificationChannelPatchOutcome::Updated(rec)) => {
                let rec = *rec;
                let binding_count = store
                    .list_notification_bindings(id)
                    .map(|b| b.len())
                    .unwrap_or(0);
                Ok((rec, binding_count))
            }
            Ok(NotificationChannelPatchOutcome::NotFound) => Err(err(
                StatusCode::NOT_FOUND,
                "notification.not_found",
                "通知渠道不存在",
            )),
            Ok(NotificationChannelPatchOutcome::RevisionConflict) => Err(err(
                StatusCode::CONFLICT,
                "notification.revision_conflict",
                "通知渠道已被其他操作修改，请刷新后重试",
            )),
            Err(store::StoreError::WriteBusy) => Err(store_wait::busy_response()),
            Err(e) => Err(store_err(e)),
        }
    })
    .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(resp)) | Err(resp) => return resp,
    };
    hub.reload_channel(id).await;
    ok(channel_dto(&hub, &updated.0, updated.1)).into_response()
}

pub(crate) async fn delete_channel(
    State(state): State<ApiState>,
    Path(id_raw): Path<String>,
) -> Response {
    let id = match parse_channel_id(&id_raw) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let deleted = match store_wait::store_write(&state, move |store| {
        match store.delete_notification_channel(id) {
            Ok(true) => Ok(true),
            Ok(false) => Ok(false),
            Err(store::StoreError::WriteBusy) => Err(store_wait::busy_response()),
            Err(e) => Err(store_err(e)),
        }
    })
    .await
    {
        Ok(Ok(deleted)) => deleted,
        Ok(Err(resp)) | Err(resp) => return resp,
    };
    if !deleted {
        return err(
            StatusCode::NOT_FOUND,
            "notification.not_found",
            "通知渠道不存在",
        );
    }
    state.notifications().stop_channel(id).await;
    ok(json!({ "deleted": true })).into_response()
}

#[derive(Deserialize, Default)]
pub(crate) struct DeliveriesQuery {
    #[serde(default)]
    channel_id: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

pub(crate) async fn list_deliveries(
    State(state): State<ApiState>,
    Query(query): Query<DeliveriesQuery>,
) -> Response {
    let channel_id = match query.channel_id.as_deref().filter(|s| !s.is_empty()) {
        Some(raw) => match parse_channel_id(raw) {
            Ok(id) => Some(id),
            Err(resp) => return resp,
        },
        None => None,
    };
    let category = match query.category.as_deref().filter(|s| !s.is_empty()) {
        Some(raw) => match raw.parse::<NotificationCategory>() {
            Ok(c) => Some(c),
            Err(_) => {
                return err(
                    StatusCode::BAD_REQUEST,
                    "notification.invalid_category",
                    "无效的通知分类",
                );
            }
        },
        None => None,
    };
    let status = match query.status.as_deref().filter(|s| !s.is_empty()) {
        Some(raw) => match raw.parse::<NotificationDeliveryStatus>() {
            Ok(s) => Some(s),
            Err(_) => {
                return err(
                    StatusCode::BAD_REQUEST,
                    "notification.invalid_status",
                    "无效的投递状态",
                );
            }
        },
        None => None,
    };
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let filter = DeliveryLogFilter {
        channel_id,
        category,
        status,
        limit: Some(limit),
    };
    store_wait::store_read(&state, &[store::Db::App], move |store| {
        match store.list_notification_deliveries(&filter) {
            Ok(rows) => {
                let items: Vec<Value> = rows
                    .into_iter()
                    .map(|r| {
                        json!({
                            "id": r.id,
                            "event_id": r.event_id,
                            "channel_id": r.channel_id,
                            "category": r.category,
                            "event_kind": r.event_kind,
                            "title": r.title,
                            "status": r.status,
                            "error_message": r.error_message.as_deref().map(redact_notification_text),
                            "attempts": r.attempts,
                            "created_at": r.created_at,
                            "finished_at": r.finished_at,
                        })
                    })
                    .collect();
                ok(Value::Array(items)).into_response()
            }
            Err(e) => err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store.error",
                &redact_notification_text(&e.to_string()),
            ),
        }
    })
    .await
    .unwrap_or_else(|e| e.response())
}
