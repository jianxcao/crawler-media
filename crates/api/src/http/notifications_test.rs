//! Test-send handler for `/api/v1/notifications/channels/{id}/test`.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use domain::{NotificationChannelId, UserRole, redact_notification_text};
use serde::Deserialize;
use serde_json::{Value, json};
use store::NotificationChannelRecord;

use super::{notification_error_response, parse_channel_id, store_err};
use crate::http::{err, ok, store_wait};
use crate::management::ApiState;
use crate::notifications::driver::{DeliveryOutcome, OutboundTarget};
use crate::notifications::hub::{NotificationError, NotificationHub, default_target_from_config};

#[derive(Deserialize, Default)]
pub(crate) struct TestChannelInput {
    #[serde(default)]
    config: Option<Value>,
    #[serde(default)]
    target: Option<OutboundTarget>,
}

fn credentials_and_endpoints_match(existing: &Value, candidate: &Value) -> bool {
    const NON_CRED_KEYS: &[&str] = &[
        "chat_id",
        "message_thread_id",
        "to_user",
        "default_chat_id",
        "use_default_image",
    ];
    let (Some(a), Some(b)) = (existing.as_object(), candidate.as_object()) else {
        return existing == candidate;
    };
    let strip = |obj: &serde_json::Map<String, Value>| -> serde_json::Map<String, Value> {
        obj.iter()
            .filter(|(k, _)| !NON_CRED_KEYS.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    };
    strip(a) == strip(b)
}

async fn load_channel_for_test(
    state: &ApiState,
    id: NotificationChannelId,
) -> Result<(NotificationChannelRecord, Option<OutboundTarget>), Response> {
    match store_wait::store_read(state, &[store::Db::App], move |store| {
        let rec = store.get_notification_channel(id)?;
        let target = if rec.is_some() {
            store
                .list_notification_bindings(id)?
                .into_iter()
                .find(|b| {
                    b.receive_notifications
                        && store
                            .get_user(b.user_id)
                            .ok()
                            .flatten()
                            .is_some_and(|u| u.enabled && u.role == UserRole::Admin)
                })
                .map(|b| OutboundTarget {
                    chat_id: b.platform_chat_id,
                    thread_id: b.platform_thread_id,
                    platform_user_id: Some(b.platform_user_id),
                })
        } else {
            None
        };
        Ok::<_, store::StoreError>((rec, target))
    })
    .await
    {
        Ok(Ok((Some(rec), target))) => Ok((rec, target)),
        Ok(Ok((None, _))) => Err(err(
            StatusCode::NOT_FOUND,
            "notification.not_found",
            "通知渠道不存在",
        )),
        Ok(Err(e)) => Err(store_err(e)),
        Err(e) => Err(e.response()),
    }
}

fn resolve_test_context(
    hub: &NotificationHub,
    record: &NotificationChannelRecord,
    existing_cfg: &Value,
    existing_state: Value,
    draft: Option<&Value>,
) -> Result<(Option<NotificationChannelId>, Value, bool), Response> {
    let Some(draft_raw) = draft else {
        return Ok((Some(record.id), existing_state, false));
    };
    let normalized_draft = hub
        .validate_channel_config(&record.kind, draft_raw, Some(existing_cfg))
        .map_err(notification_error_response)?;
    let normalized_existing = hub
        .validate_channel_config(&record.kind, existing_cfg, Some(existing_cfg))
        .unwrap_or_else(|_| existing_cfg.clone());
    let same_creds = credentials_and_endpoints_match(&normalized_existing, &normalized_draft);
    let explicit_target =
        default_target_from_config(&record.kind, &normalized_draft, None).is_some();
    if same_creds {
        Ok((Some(record.id), existing_state, explicit_target))
    } else {
        Ok((None, Value::Object(Default::default()), explicit_target))
    }
}

fn delivery_outcome_response(result: Result<DeliveryOutcome, NotificationError>) -> Response {
    match result {
        Ok(DeliveryOutcome::Delivered) => {
            ok(json!({ "ok": true, "sent": true, "outcome": "delivered" })).into_response()
        }
        Ok(DeliveryOutcome::Retryable { reason, .. }) => {
            if reason.contains("capacity exhausted") || reason == "notify worker busy" {
                return err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "runtime.busy",
                    "服务繁忙，请重试",
                );
            }
            ok(json!({
                "ok": false,
                "sent": false,
                "outcome": "retryable",
                "error": redact_notification_text(&reason),
            }))
            .into_response()
        }
        Ok(DeliveryOutcome::Permanent { reason, .. }) => ok(json!({
            "ok": false,
            "sent": false,
            "outcome": "permanent",
            "error": redact_notification_text(&reason),
        }))
        .into_response(),
        Ok(DeliveryOutcome::Unknown { reason }) => ok(json!({
            "ok": false,
            "sent": false,
            "outcome": "unknown",
            "error": redact_notification_text(&reason),
        }))
        .into_response(),
        Err(e) => notification_error_response(e),
    }
}

pub(crate) async fn test_channel(
    State(state): State<ApiState>,
    Path(id_raw): Path<String>,
    body: Option<Json<TestChannelInput>>,
) -> Response {
    let id = match parse_channel_id(&id_raw) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let input = body.map(|b| b.0).unwrap_or_default();
    let (record, binding_target) = match load_channel_for_test(&state, id).await {
        Ok(pair) => pair,
        Err(resp) => return resp,
    };
    let existing_cfg: Value = serde_json::from_str(&record.config_json)
        .unwrap_or_else(|_| Value::Object(Default::default()));
    let existing_state: Value = serde_json::from_str(&record.state_json)
        .unwrap_or_else(|_| Value::Object(Default::default()));
    let hub = state.notifications().clone();
    let (test_id, test_state, draft_has_explicit_target) = match resolve_test_context(
        &hub,
        &record,
        &existing_cfg,
        existing_state,
        input.config.as_ref(),
    ) {
        Ok(tuple) => tuple,
        Err(resp) => return resp,
    };
    let effective_cfg = input.config.as_ref().unwrap_or(&existing_cfg);
    let target_override = if input.target.is_some() {
        input.target.as_ref()
    } else if draft_has_explicit_target {
        None
    } else {
        binding_target.as_ref()
    };
    delivery_outcome_response(
        hub.test_channel_with_context(
            test_id,
            &record.kind,
            effective_cfg,
            Some(&existing_cfg),
            test_state,
            target_override,
        )
        .await,
    )
}
