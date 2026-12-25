use axum::Extension;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use domain::UserId;

use super::dto::{EmptyObjectRequest, EnableDeveloperModeRequest, ReauthRequest};
use super::extractors::{CanonicalWrite, StrictPluginJson};
use super::{accepted_op, ok_json, ok_with_etag, service_error_response};
use crate::management::ApiState;
use crate::plugins::{DisableDeveloperModeInput, EnableDeveloperModeInput};

pub(super) async fn plugin_reauth(
    State(state): State<ApiState>,
    Extension(user_id): Extension<UserId>,
    StrictPluginJson(body): StrictPluginJson<ReauthRequest>,
) -> Response {
    match state
        .plugins()
        .issue_reauth_token(&state, user_id, body.password, body.purpose)
        .await
    {
        Ok(view) => ok_json(StatusCode::OK, &view),
        Err(err) => service_error_response(err),
    }
}

pub(super) async fn get_settings(State(state): State<ApiState>) -> Response {
    match state.plugins().get_plugin_settings(&state).await {
        Ok(view) => ok_with_etag(StatusCode::OK, view.revision, &view),
        Err(err) => service_error_response(err),
    }
}

pub(super) async fn enable_developer_mode(
    State(state): State<ApiState>,
    Extension(user_id): Extension<UserId>,
    w: CanonicalWrite<EnableDeveloperModeRequest>,
) -> Response {
    match state
        .plugins()
        .enable_developer_mode(
            &state,
            user_id,
            EnableDeveloperModeInput {
                reauth_token: w.body.reauth_token,
                expected_revision: w.expected_revision,
                idempotency_key: w.idempotency_key,
                request: w.request,
            },
        )
        .await
    {
        Ok(view) => ok_with_etag(StatusCode::OK, view.revision, &view),
        Err(err) => service_error_response(err),
    }
}

pub(super) async fn disable_developer_mode(
    State(state): State<ApiState>,
    Extension(user_id): Extension<UserId>,
    w: CanonicalWrite<EmptyObjectRequest>,
) -> Response {
    let _ = w.body;
    match state
        .plugins()
        .disable_developer_mode(
            &state,
            user_id,
            DisableDeveloperModeInput {
                expected_revision: w.expected_revision,
                idempotency_key: w.idempotency_key,
                request: w.request,
            },
        )
        .await
    {
        Ok(op) => accepted_op(op),
        Err(err) => service_error_response(err),
    }
}
