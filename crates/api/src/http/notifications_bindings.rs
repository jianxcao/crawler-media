//! Pairing code, binding CRUD, and WeChat iLink QR binding flow endpoints.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use domain::{
    CategorySubscription, ChannelBindingMode, NotificationChannelId, NotificationOwnerScope,
    UserId, redact_notification_text,
};
use serde::Deserialize;
use serde_json::{Value, json};
use store::{
    NewNotificationChannel, NotificationBindingRecord, UpdateNotificationChannel,
    UpsertNotificationBinding,
};

use super::{notification_error_response, parse_binding_id, parse_channel_id};
use crate::http::{err, ok, store_wait};
use crate::management::ApiState;
use crate::notifications::drivers::weixin_ilink_binding::{
    DEFAULT_BASE_URL as DEFAULT_ILINK_BASE_URL, WeixinBindingManager, WeixinBindingResult,
};

fn normalize_ilink_base_url(raw: Option<&str>) -> String {
    let candidate = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_ILINK_BASE_URL);
    url::Url::parse(candidate)
        .map(|parsed| parsed.to_string().trim_end_matches('/').to_string())
        .unwrap_or_else(|_| candidate.trim_end_matches('/').to_string())
}

fn binding_dto(record: &NotificationBindingRecord) -> Value {
    json!({
        "id": record.id,
        "channel_id": record.channel_id,
        "user_id": record.user_id,
        "platform_user_id": record.platform_user_id,
        "platform_chat_id": record.platform_chat_id,
        "platform_thread_id": record.platform_thread_id,
        "display_name": record.display_name,
        "receive_notifications": record.receive_notifications,
        "allow_interaction": record.allow_interaction,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
    })
}

pub(crate) async fn issue_pairing_code(
    State(state): State<ApiState>,
    axum::Extension(user_id): axum::Extension<Option<UserId>>,
    Path(id_raw): Path<String>,
) -> Response {
    let id = match parse_channel_id(&id_raw) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let Some(admin_id) = user_id else {
        return err(StatusCode::UNAUTHORIZED, "auth.required", "请先登录");
    };
    let channel = match store_wait::store_read(&state, &[store::Db::App], move |store| {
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
        Ok(Err(e)) => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store.error",
                &redact_notification_text(&e.to_string()),
            );
        }
        Err(e) => return e.response(),
    };
    let hub = state.notifications();
    let supports_pairing = hub
        .registry()
        .get(&channel.kind)
        .is_some_and(|d| d.descriptor().capabilities.binding_mode != ChannelBindingMode::Form);
    if !supports_pairing {
        return err(
            StatusCode::BAD_REQUEST,
            "notification.pairing_unsupported",
            "该渠道类型不支持配对码绑定",
        );
    }
    let view = hub.pairing().issue_code(id, admin_id);
    ok(json!(view)).into_response()
}

pub(crate) async fn list_bindings(
    State(state): State<ApiState>,
    Path(id_raw): Path<String>,
) -> Response {
    let id = match parse_channel_id(&id_raw) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    store_wait::store_read(&state, &[store::Db::App], move |store| {
        match store.list_notification_bindings(id) {
            Ok(list) => ok(Value::Array(list.iter().map(binding_dto).collect())).into_response(),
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

pub(crate) async fn delete_binding(
    State(state): State<ApiState>,
    Path((id_raw, binding_raw)): Path<(String, String)>,
) -> Response {
    let id = match parse_channel_id(&id_raw) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let binding_id = match parse_binding_id(&binding_raw) {
        Ok(bid) => bid,
        Err(resp) => return resp,
    };
    store_wait::store_write(&state, move |store| {
        match store.delete_notification_binding(id, binding_id) {
            Ok(true) => ok(json!({ "deleted": true })).into_response(),
            Ok(false) => err(
                StatusCode::NOT_FOUND,
                "notification.binding_not_found",
                "绑定记录不存在",
            ),
            Err(store::StoreError::WriteBusy) => store_wait::busy_response(),
            Err(e) => err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store.error",
                &redact_notification_text(&e.to_string()),
            ),
        }
    })
    .await
    .unwrap_or_else(|r| r)
}

fn ensure_weixin_binding(state: &ApiState) -> Arc<WeixinBindingManager> {
    let hub = state.notifications().clone();
    let store = state.store.clone();
    let instance_writable = state.instance_writable.clone();
    let write_gate = state.write_gate.clone();
    let self_listen = state.self_listen;
    let weak_hub = Arc::downgrade(&hub);
    hub.get_or_init_weixin_binding(|| {
        Arc::new(
            WeixinBindingManager::new(Arc::new(move |res: WeixinBindingResult| {
                let store = store.clone();
                let instance_writable = instance_writable.clone();
                let write_gate = write_gate.clone();
                let weak_hub = weak_hub.clone();
                Box::pin(async move {
                    let initiator = res.initiator;
                    let saved_id = tokio::task::spawn_blocking(move || {
                        persist_weixin_binding(
                            &store,
                            instance_writable,
                            write_gate,
                            res,
                            initiator,
                        )
                    })
                    .await
                    .map_err(|e| e.to_string())??;
                    if let Some(hub) = weak_hub.upgrade() {
                        hub.reload_channel(saved_id).await;
                    }
                    Ok(saved_id)
                })
            }))
            .with_poll_interval(Duration::from_millis(200))
            .with_self_listen(self_listen),
        )
    })
}

fn persist_weixin_binding(
    store: &crate::Store,
    instance_writable: Arc<AtomicBool>,
    write_gate: Arc<crate::write_gate::WriteGate>,
    res: WeixinBindingResult,
    initiator: Option<UserId>,
) -> Result<NotificationChannelId, String> {
    if !instance_writable.load(Ordering::Acquire) || write_gate.is_closed() {
        return Err("instance is read-only or maintenance write gate is closed".to_string());
    }
    let writers = store.writers();
    let res_inner = writers.with_write_admission(
        store_wait::STORE_WRITE_WAIT,
        move || {
            if !instance_writable.load(Ordering::Acquire) || write_gate.is_closed() {
                return Err(store::StoreError::Protected(
                    "weixin binding write admission closed".into(),
                ));
            }
            Ok(())
        },
        || persist_weixin_binding_inner(store, res, initiator),
    );
    match res_inner {
        Ok(inner) => inner,
        Err(err) => Err(err.to_string()),
    }
}

fn persist_weixin_binding_inner(
    store: &crate::Store,
    res: WeixinBindingResult,
    initiator: Option<UserId>,
) -> Result<NotificationChannelId, String> {
    let existing = store
        .list_notification_channels()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|ch| {
            ch.kind == "weixin_ilink"
                && serde_json::from_str::<Value>(&ch.config_json)
                    .ok()
                    .and_then(|v| v.get("bot_id").and_then(Value::as_str).map(str::to_string))
                    .is_some_and(|bid| bid == res.bot_id)
        });
    let channel = if let Some(ch) = existing {
        let prev_cfg: Value = serde_json::from_str(&ch.config_json)
            .unwrap_or_else(|_| Value::Object(Default::default()));
        let use_default_image = prev_cfg
            .get("use_default_image")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let mut config_obj = serde_json::Map::new();
        config_obj.insert("base_url".to_string(), json!(res.base_url));
        config_obj.insert("bot_id".to_string(), json!(res.bot_id));
        config_obj.insert("bot_token".to_string(), json!(res.bot_token));
        config_obj.insert("bound_user_id".to_string(), json!(res.user_id));
        config_obj.insert("use_default_image".to_string(), json!(use_default_image));
        if let Some(cdn) = prev_cfg.get("cdn_base_url").cloned() {
            config_obj.insert("cdn_base_url".to_string(), cdn);
        }
        let token_changed =
            prev_cfg.get("bot_token").and_then(Value::as_str) != Some(res.bot_token.as_str());
        let patch = UpdateNotificationChannel {
            enabled: Some(true),
            interactive_enabled: Some(true),
            config_json: Some(Value::Object(config_obj).to_string()),
            state_json: token_changed.then(|| "{}".to_string()),
            ..Default::default()
        };
        match store
            .update_notification_channel_cas(ch.id, ch.revision, &patch, true)
            .map_err(|e| e.to_string())?
        {
            store::NotificationChannelPatchOutcome::Updated(rec) => *rec,
            store::NotificationChannelPatchOutcome::NotFound => {
                return Err("channel disappeared during binding update".to_string());
            }
            store::NotificationChannelPatchOutcome::RevisionConflict => {
                return Err("channel modified concurrently during binding update".to_string());
            }
        }
    } else {
        let config = json!({
            "base_url": res.base_url,
            "bot_id": res.bot_id,
            "bot_token": res.bot_token,
            "bound_user_id": res.user_id,
            "use_default_image": true,
        });
        store
            .create_notification_channel(&NewNotificationChannel {
                id: None,
                kind: "weixin_ilink".to_string(),
                name: format!("个人微信 ({})", res.bot_id),
                enabled: true,
                interactive_enabled: true,
                categories: CategorySubscription::default(),
                config_json: config.to_string(),
                state_json: None,
                owner_scope: NotificationOwnerScope::Global,
                owner_user_id: None,
            })
            .map_err(|e| e.to_string())?
    };

    if !res.user_id.is_empty()
        && let Some(admin_user_id) = initiator
    {
        store
            .upsert_notification_binding(&UpsertNotificationBinding {
                channel_id: channel.id,
                user_id: admin_user_id,
                platform_user_id: res.user_id.clone(),
                platform_chat_id: res.user_id,
                platform_thread_id: None,
                display_name: Some("微信绑定账号".to_string()),
                receive_notifications: true,
                allow_interaction: true,
            })
            .map_err(|e| e.to_string())?;
    }
    Ok(channel.id)
}

#[derive(Deserialize)]
pub(crate) struct StartBindingFlowInput {
    kind: String,
    #[serde(default)]
    base_url: Option<String>,
}

pub(crate) async fn start_binding_flow(
    State(state): State<ApiState>,
    axum::Extension(user_id): axum::Extension<Option<UserId>>,
    Json(input): Json<StartBindingFlowInput>,
) -> Response {
    if let Err(response) = state.require_writable() {
        return response;
    }
    if input.kind != "weixin_ilink" {
        return err(
            StatusCode::BAD_REQUEST,
            "notification.unsupported_flow_kind",
            "仅支持 weixin_ilink 扫码绑定流程",
        );
    }
    let target_base = normalize_ilink_base_url(input.base_url.as_deref());
    let existing_tokens = match store_wait::store_read(&state, &[store::Db::App], move |store| {
        let tokens: Vec<String> = store
            .list_notification_channels()?
            .into_iter()
            .filter(|ch| ch.kind == "weixin_ilink")
            .filter_map(|ch| {
                let cfg = serde_json::from_str::<Value>(&ch.config_json).ok()?;
                let ch_base = normalize_ilink_base_url(cfg.get("base_url").and_then(Value::as_str));
                if ch_base != target_base {
                    return None;
                }
                cfg.get("bot_token")?.as_str().map(str::to_string)
            })
            .collect();
        Ok::<_, store::StoreError>(tokens)
    })
    .await
    {
        Ok(Ok(tokens)) => tokens,
        Ok(Err(e)) => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store.error",
                &redact_notification_text(&e.to_string()),
            );
        }
        Err(e) => return e.response(),
    };
    let mgr = ensure_weixin_binding(&state);
    match mgr
        .begin_flow(input.base_url, existing_tokens, user_id)
        .await
    {
        Ok(snap) => ok(json!(snap)).into_response(),
        Err(e) => notification_error_response(e),
    }
}

pub(crate) async fn get_binding_flow(
    State(state): State<ApiState>,
    Path(flow_id): Path<String>,
) -> Response {
    let Some(snap) = state
        .notifications()
        .weixin_binding()
        .and_then(|m| m.get_flow(&flow_id))
    else {
        return err(
            StatusCode::NOT_FOUND,
            "notification.flow_not_found",
            "绑定流程不存在或已清理",
        );
    };
    ok(json!(snap)).into_response()
}

#[derive(Deserialize)]
pub(crate) struct FlowInputBody {
    code: String,
}

pub(crate) async fn submit_binding_flow_input(
    State(state): State<ApiState>,
    Path(flow_id): Path<String>,
    Json(body): Json<FlowInputBody>,
) -> Response {
    let Some(mgr) = state.notifications().weixin_binding() else {
        return err(
            StatusCode::NOT_FOUND,
            "notification.flow_not_found",
            "绑定流程不存在",
        );
    };
    match mgr.submit_input(&flow_id, &body.code) {
        Ok(snap) => ok(json!(snap)).into_response(),
        Err(e) => notification_error_response(e),
    }
}
