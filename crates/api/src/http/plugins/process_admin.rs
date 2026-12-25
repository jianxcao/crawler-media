//! Admin HTTP endpoints for managed process plugin trust, status, restart, and logs.

use axum::Extension;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use domain::UserId;
use serde::{Deserialize, Serialize};

use super::{ok_json, service_error_response};
use crate::management::ApiState;
use crate::plugins::process::lifecycle::{
    grant_process_trust as do_grant_trust, host_binary_info, parse_manifest,
    revoke_process_trust as do_revoke_trust,
};
use crate::plugins::process::{plugin_log_dir, read_recent_logs};

#[derive(Deserialize)]
pub(super) struct ProcessTrustRequest {
    #[serde(default)]
    pub expected_revision: i64,
}

#[derive(Serialize)]
pub(super) struct ProcessTrustView {
    pub plugin_id: String,
    pub package_sha256: String,
    pub binary_sha256: String,
    pub platform: String,
    pub granted_by_user_id: String,
    pub granted_at: String,
    pub revoked_at: Option<String>,
    pub revision: i64,
}

#[derive(Deserialize)]
pub(super) struct LogsQuery {
    #[serde(default = "default_tail")]
    pub tail: usize,
}

fn default_tail() -> usize {
    200
}

pub(super) async fn grant_process_trust(
    State(state): State<ApiState>,
    Extension(actor): Extension<UserId>,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<ProcessTrustRequest>,
) -> Response {
    match do_grant_trust(&state, actor, &id, body.expected_revision).await {
        Ok(rec) => ok_json(
            StatusCode::OK,
            &ProcessTrustView {
                plugin_id: rec.plugin_id,
                package_sha256: rec.package_sha256,
                binary_sha256: rec.binary_sha256,
                platform: rec.platform,
                granted_by_user_id: rec.granted_by_user_id,
                granted_at: rec.granted_at,
                revoked_at: rec.revoked_at,
                revision: rec.revision,
            },
        ),
        Err(err) => service_error_response(err),
    }
}

pub(super) async fn revoke_process_trust(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<ProcessTrustRequest>,
) -> Response {
    match do_revoke_trust(&state, &id, body.expected_revision).await {
        Ok(rec) => ok_json(
            StatusCode::OK,
            &ProcessTrustView {
                plugin_id: rec.plugin_id,
                package_sha256: rec.package_sha256,
                binary_sha256: rec.binary_sha256,
                platform: rec.platform,
                granted_by_user_id: rec.granted_by_user_id,
                granted_at: rec.granted_at,
                revoked_at: rec.revoked_at,
                revision: rec.revision,
            },
        ),
        Err(err) => service_error_response(err),
    }
}

pub(super) async fn get_process_status(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Response {
    let status = state.plugins().process_supervisor().status(&id);
    let trust = state
        .store
        .get_plugin(&id)
        .ok()
        .flatten()
        .and_then(|p| {
            let ver = state
                .store
                .get_plugin_version(&id, &p.package_hash)
                .ok()
                .flatten()?;
            let manifest = parse_manifest(&ver).ok()?;
            let (plat, bin_path, bin_sha) = host_binary_info(&manifest).ok()?;
            let active = state
                .store
                .get_process_trust(&id, &p.package_hash)
                .ok()
                .flatten();
            Some(serde_json::json!({
                "platform": plat,
                "binary_path": bin_path,
                "binary_sha256": bin_sha,
                "package_sha256": p.package_hash,
                "trusted": active.as_ref().is_some_and(|t| t.revoked_at.is_none() && t.binary_sha256 == bin_sha && t.platform == plat),
                "trust_revision": active.as_ref().map_or(0, |t| t.revision),
            }))
        });
    ok_json(
        StatusCode::OK,
        &serde_json::json!({
            "status": status,
            "trust": trust,
        }),
    )
}

pub(super) async fn restart_process(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Response {
    match state
        .plugins()
        .process_supervisor()
        .restart_plugin(&id)
        .await
    {
        Ok(()) => ok_json(
            StatusCode::OK,
            &serde_json::json!({ "restarted": true, "plugin_id": id }),
        ),
        Err(err) => crate::http::err(
            StatusCode::CONFLICT,
            "plugin.process_restart_failed",
            &err.to_string(),
        ),
    }
}

pub(super) async fn get_process_logs(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    Query(query): Query<LogsQuery>,
) -> Response {
    let log_dir = plugin_log_dir(state.store.data_dir());
    let tail = query.tail;
    match tokio::task::spawn_blocking(move || read_recent_logs(&log_dir, &id, tail)).await {
        Ok(Ok(lines)) => ok_json(StatusCode::OK, &serde_json::json!({ "lines": lines })),
        Ok(Err(err)) => crate::http::err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "plugin.logs_unavailable",
            &err.to_string(),
        ),
        Err(err) => crate::http::err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "plugin.logs_unavailable",
            &err.to_string(),
        ),
    }
}
