use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use domain::UserId;
use serde::Deserialize;
use serde_json::json;

use crate::http::{err, ok};
use crate::management::ApiState;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SubscriptionSettingsInput {
    auto_delete_completed: bool,
}

pub(crate) async fn get_subscription_settings(State(state): State<ApiState>) -> Response {
    match crate::http::store_wait::store_read(&state, &[store::Db::App], |store| {
        let enabled = crate::completion::auto_delete_completed_enabled(store);
        ok(json!({ "auto_delete_completed": enabled })).into_response()
    })
    .await
    {
        Ok(response) => response,
        Err(error) => error.response(),
    }
}

pub(crate) async fn put_subscription_settings(
    State(state): State<ApiState>,
    crate::http::strict_json::StrictJson(body): crate::http::strict_json::StrictJson<
        SubscriptionSettingsInput,
    >,
) -> Response {
    let raw = if body.auto_delete_completed { "1" } else { "0" };
    let saved = crate::http::store_wait::store_write(&state, move |store| {
        store.put_setting(crate::settings_keys::SUBSCRIBE_AUTO_DELETE_COMPLETED, raw)
    })
    .await;
    match saved {
        Ok(Ok(())) => {
            tracing::info!(
                auto_delete_completed = body.auto_delete_completed,
                "订阅完成后自动删除开关已更新"
            );
            ok(json!({ "auto_delete_completed": body.auto_delete_completed })).into_response()
        }
        Ok(Err(error)) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "store.error",
            &error.to_string(),
        ),
        Err(response) => response,
    }
}

pub(crate) async fn cleanup_completed_subscriptions(
    State(state): State<ApiState>,
    axum::Extension(user_id): axum::Extension<UserId>,
) -> Response {
    let blocking = state.clone();
    crate::http::subscriptions::guarded_blocking(&blocking, move || {
        cleanup_completed_blocking(&state, user_id)
    })
    .await
}

fn cleanup_completed_blocking(state: &ApiState, user_id: UserId) -> Response {
    let store = state.store.as_ref();
    let is_admin = super::user_is_admin(store, user_id);
    let visible = if is_admin {
        store.list_all_subscribes()
    } else {
        store.list_subscribes_for_user(user_id)
    };
    let candidates = match visible {
        Ok(rows) => rows
            .into_iter()
            .filter(|sub| sub.tracking_state == crate::completion::COMPLETED)
            .collect::<Vec<_>>(),
        Err(error) => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store.error",
                &error.to_string(),
            );
        }
    };
    let mut deleted_ids = Vec::new();
    for subscribe in candidates {
        match crate::completion::delete_completed_subscription_only(
            state,
            subscribe.id,
            None,
            false,
        ) {
            Ok(true) => deleted_ids.push(subscribe.id.to_string()),
            Ok(false) => {}
            Err(store::StoreError::WriteBusy) => {
                return crate::http::store_wait::busy_response();
            }
            Err(error) => {
                tracing::error!(subscribe_id = %subscribe.id, %error, "批量清理已完成订阅失败");
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "store.error",
                    &error.to_string(),
                );
            }
        }
    }
    ok(json!({
        "deleted": deleted_ids.len(),
        "deleted_ids": deleted_ids,
    }))
    .into_response()
}
