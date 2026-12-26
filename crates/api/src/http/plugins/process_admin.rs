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
    ensure_process_plugin_started, grant_process_trust as do_grant_trust, host_binary_info,
    parse_manifest, revoke_process_trust as do_revoke_trust, verify_active_process_trust,
};
use crate::plugins::process::{plugin_log_dir, read_recent_logs};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GrantProcessTrustRequest {
    pub expected_revision: i64,
    pub reauth_token: String,
    #[serde(default)]
    pub package_sha256: Option<String>,
    #[serde(default)]
    pub binary_sha256: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RevokeProcessTrustRequest {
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
    axum::Json(body): axum::Json<GrantProcessTrustRequest>,
) -> Response {
    match do_grant_trust(
        &state,
        actor,
        &id,
        body.expected_revision,
        &body.reauth_token,
        body.package_sha256.as_deref(),
        body.binary_sha256.as_deref(),
    )
    .await
    {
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
    Extension(actor): Extension<UserId>,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<RevokeProcessTrustRequest>,
) -> Response {
    match do_revoke_trust(&state, actor, &id, body.expected_revision).await {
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
    let pid = id.clone();
    let trust = match crate::http::store_wait::store_read(&state, &[store::Db::App], move |store| {
        let Some(p) = store.get_plugin(&pid)? else {
            return Ok(None);
        };
        let Some(ver) = store.get_plugin_version(&pid, &p.package_hash)? else {
            return Ok(Some(None));
        };
        let Ok(manifest) = parse_manifest(&ver) else {
            return Ok(Some(None));
        };
        let Ok((plat, bin_path, bin_sha)) = host_binary_info(&manifest) else {
            return Ok(Some(None));
        };
        let active = store.get_process_trust(&pid, &p.package_hash)?;
        Ok::<_, store::StoreError>(Some(Some(serde_json::json!({
            "platform": plat,
            "binary_path": bin_path,
            "binary_sha256": bin_sha,
            "package_sha256": p.package_hash,
            "trusted": active.as_ref().is_some_and(|t| t.revoked_at.is_none() && t.binary_sha256 == bin_sha && t.platform == plat),
            "trust_revision": active.as_ref().map_or(0, |t| t.revision),
        }))))
    })
    .await
    {
        Ok(Ok(Some(trust))) => trust,
        Ok(Ok(None)) => {
            return service_error_response(crate::plugins::PluginServiceError::not_found(
                "plugin.missing",
                "plugin not found",
            ));
        }
        Ok(Err(err)) => return service_error_response(err.into()),
        Err(busy) => return busy.response(),
    };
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
    if let Err(err) = crate::plugins::require_foreground_write_admitted(&state) {
        return service_error_response(err);
    }
    let pid = id.clone();
    let check = crate::http::store_wait::store_read(&state, &[store::Db::App], move |store| {
        let Some(plugin) = store.get_plugin(&pid)? else {
            return Ok::<_, store::StoreError>(Err((
                StatusCode::NOT_FOUND,
                "plugin.missing",
                "plugin not found",
            )));
        };
        let Some(version) = store.get_plugin_version(&pid, &plugin.package_hash)? else {
            return Ok(Err((
                StatusCode::NOT_FOUND,
                "plugin.missing",
                "plugin version missing",
            )));
        };
        let Ok(manifest) = parse_manifest(&version) else {
            return Ok(Err((
                StatusCode::CONFLICT,
                "plugin.invalid_package",
                "invalid manifest",
            )));
        };
        if manifest.runtime != plugin_package::PluginRuntime::Process {
            return Ok(Err((
                StatusCode::CONFLICT,
                "plugin.invalid_input",
                "not a process plugin",
            )));
        }
        if plugin.lifecycle != store::plugins::PluginLifecycle::Enabled || !plugin.desired_enabled {
            return Ok(Err((
                StatusCode::CONFLICT,
                "plugin.not_enabled",
                "plugin is not enabled",
            )));
        }
        let Ok((plat, _, bin_sha)) = host_binary_info(&manifest) else {
            return Ok(Err((
                StatusCode::CONFLICT,
                "plugin.platform_unsupported",
                "platform unsupported",
            )));
        };
        let trusted = verify_active_process_trust(store, &pid, &plugin.package_hash, bin_sha, plat)
            .unwrap_or(false);
        if !trusted {
            return Ok(Err((
                StatusCode::FORBIDDEN,
                "plugin.process_trust_required",
                "process execution trust is required",
            )));
        }
        Ok(Ok(()))
    })
    .await;
    match check {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err((st, code, msg)))) => return crate::http::err(st, code, msg),
        Ok(Err(err)) => {
            return crate::http::err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store.error",
                &err.to_string(),
            );
        }
        Err(_) => return crate::http::store_wait::busy_response(),
    }
    // Run stop + start + wait_ready in a detached task so a client disconnect
    // or timeout mid-restart can never leave an enabled plugin stopped.
    let restart_state = state.clone();
    let restart_id = id.clone();
    let task_res = tokio::spawn(async move {
        let sup = restart_state.plugins().process_supervisor().clone();
        let lock = sup.plugin_op_lock(&restart_id);
        let _op_guard = lock.lock().await;
        sup.stop_plugin(&restart_id).await?;
        ensure_process_plugin_started(&restart_state, &restart_id).await?;
        sup.wait_ready(&restart_id, std::time::Duration::from_secs(15))
            .await
    })
    .await;
    match task_res {
        Ok(Ok(())) => ok_json(
            StatusCode::OK,
            &serde_json::json!({ "restarted": true, "plugin_id": id }),
        ),
        Ok(Err(err)) => crate::http::err(
            StatusCode::CONFLICT,
            "plugin.process_restart_failed",
            &err.to_string(),
        ),
        Err(err) => crate::http::err(
            StatusCode::INTERNAL_SERVER_ERROR,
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
