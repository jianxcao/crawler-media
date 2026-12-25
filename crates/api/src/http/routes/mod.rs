//! Route assembly for `/api/v1`.
//!
//! Split out of `http`: the module tree and envelope helpers stay in
//! `http`, the route tables sit next to their audience. Pure move — route
//! strings, methods, merge order and middleware nesting are unchanged.

mod admin;
mod member;

use axum::Router;
use axum::response::Response;

use crate::http::{auth, library_operations};
use crate::management::ApiState;

use admin::{
    admin_core_routes, admin_library_routes, admin_metadata_routes, admin_ops_routes,
    admin_readonly_post_routes,
};
use member::{
    member_discovery_routes, member_library_routes, member_playback_routes,
    member_readonly_post_routes, member_subscriptions_routes,
};

/// Two independent write gates; status codes are never merged:
/// - 409: another instance holds the data-directory lease (read-only instance);
/// - 503 + Retry-After: maintenance write gate is closed locally.
fn check_write_admission(state: &ApiState) -> Option<Response> {
    if let Err(response) = state.require_writable() {
        return Some(response);
    }
    if let Err(response) = state.require_write_admitted() {
        return Some(response);
    }
    None
}

/// Review L-9: while another instance holds the data-directory lease, data
/// writing requests answer 409 `instance.read_only`. Reads (and POST
/// previews, which only compute) stay available.
async fn write_gate(
    axum::extract::State(state): axum::extract::State<ApiState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    use axum::http::Method;
    let reads = matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    );
    if !reads && let Some(response) = check_write_admission(&state) {
        return response;
    }
    next.run(request).await
}

fn is_playback_info_path(path: &str) -> bool {
    let stripped = path.strip_prefix("/emby").unwrap_or(path);
    let mut segments = stripped.split('/');
    matches!(
        (
            segments.next(),
            segments.next(),
            segments.next(),
            segments.next(),
            segments.next(),
        ),
        (Some(""), Some("Items"), Some(id), Some("PlaybackInfo"), None) if !id.is_empty()
    )
}

/// The protocol router has one read-only POST (public Ping) and one mutating
/// GET (`PlaybackInfo`, which issues play sessions and schedules probes/lookups).
pub(crate) async fn protocol_write_gate(
    state: axum::extract::State<ApiState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if request.method() == axum::http::Method::POST
        && matches!(request.uri().path(), "/System/Ping" | "/emby/System/Ping")
    {
        return next.run(request).await;
    }
    if request.method() == axum::http::Method::GET && is_playback_info_path(request.uri().path()) {
        if let Some(response) = check_write_admission(&state) {
            return response;
        }
        return next.run(request).await;
    }
    write_gate(state, request, next).await
}

fn write_gated(state: &ApiState, routes: Router<ApiState>) -> Router<ApiState> {
    routes.route_layer(axum::middleware::from_fn_with_state(
        state.clone(),
        write_gate,
    ))
}

pub(super) fn member_routes(state: &ApiState) -> Router<ApiState> {
    Router::new()
        .merge(member_readonly_post_routes())
        .merge(write_gated(state, member_discovery_routes()))
        .merge(write_gated(state, member_subscriptions_routes()))
        .merge(write_gated(state, member_library_routes()))
        .merge(write_gated(state, member_playback_routes()))
}

pub(super) fn admin_routes(state: &ApiState) -> Router<ApiState> {
    Router::new()
        .merge(write_gated(state, admin_core_routes()))
        // 重建索引期间拒绝并发写：必须在 handler 改动字段之前判定，
        // 也必须在只读门（write_gate）之内，否则只读模式会被 409 盖掉。
        .merge(write_gated(
            state,
            admin_library_routes().route_layer(axum::middleware::from_fn_with_state(
                state.clone(),
                library_operations::reject_conflicting_writes,
            )),
        ))
        .merge(write_gated(state, admin_metadata_routes()))
        .merge(admin_readonly_post_routes())
        .merge(write_gated(state, admin_ops_routes()))
        .merge(write_gated(
            state,
            crate::http::plugins::admin_plugin_routes(),
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::require_admin,
        ))
}

pub(super) fn plugin_asset_routes(state: &ApiState) -> Router<ApiState> {
    crate::http::plugins::admin_plugin_asset_routes()
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::require_admin,
        ))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::require_cookie_auth,
        ))
}
