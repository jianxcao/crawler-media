//! Streaming HTTP reverse proxy from host `/api/v1/plugins/{id}/{endpoints,public}/*`
//! to a managed process plugin's Unix Domain Socket.

use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{
    HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, header,
};
use axum::response::IntoResponse;
use domain::UserId;
use plugin_package::{EndpointManifest, PluginManifest, PluginRuntime};
use store::plugins::{PluginLifecycle, PluginRecord};
use uuid::Uuid;

use super::service_error_response;
use crate::management::ApiState;
use crate::plugins::PluginServiceError;
use crate::plugins::process::lifecycle::parse_manifest;
use crate::plugins::process::uds_client::forward_streaming;

const PROXY_HEADER_TIMEOUT: Duration = Duration::from_secs(30);

const STRIPPED_REQ_HEADERS: &[&str] = &[
    "cookie",
    "authorization",
    "proxy-authorization",
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "te",
    "trailers",
    "transfer-encoding",
    "upgrade",
    "host",
];

fn normalize_path(raw: &str) -> Result<String, PluginServiceError> {
    let trimmed = raw.trim_start_matches('/');
    if trimmed.is_empty()
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
        || trimmed
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(PluginServiceError::invalid(
            "plugin.invalid_input",
            "invalid plugin endpoint path",
        ));
    }
    Ok(format!("/{trimmed}"))
}

fn endpoint_matches(ep: &EndpointManifest, method: &Method, path: &str) -> bool {
    let method_ok = ep.method == "ANY" || ep.method.eq_ignore_ascii_case(method.as_str());
    if !method_ok {
        return false;
    }
    if let Some(prefix) = ep.path.strip_suffix("/*") {
        path == prefix || path.starts_with(&format!("{prefix}/"))
    } else if let Some(prefix) = ep.path.strip_suffix('*') {
        path.starts_with(prefix)
    } else {
        ep.path == path
    }
}

pub(super) fn is_process_plugin(state: &ApiState, plugin_id: &str) -> bool {
    let Ok(Some(plugin)) = state.store.get_plugin(plugin_id) else {
        return false;
    };
    let Ok(Some(version)) = state
        .store
        .get_plugin_version(plugin_id, &plugin.package_hash)
    else {
        return false;
    };
    parse_manifest(&version).is_ok_and(|m| m.runtime == PluginRuntime::Process)
}

fn load_enabled_process_manifest(
    state: &ApiState,
    plugin_id: &str,
) -> Result<Option<(PluginRecord, PluginManifest)>, PluginServiceError> {
    let plugin = state
        .store
        .get_plugin(plugin_id)?
        .ok_or_else(|| PluginServiceError::not_found("plugin.missing", "plugin not found"))?;
    let Some(version) = state
        .store
        .get_plugin_version(plugin_id, &plugin.package_hash)?
    else {
        return Ok(None);
    };
    let Ok(manifest) = parse_manifest(&version) else {
        return Ok(None);
    };
    if manifest.runtime != PluginRuntime::Process {
        return Ok(None);
    }
    if plugin.lifecycle != PluginLifecycle::Enabled || !plugin.desired_enabled {
        return Err(PluginServiceError::forbidden(
            "plugin.not_enabled",
            "plugin is not enabled",
        ));
    }
    Ok(Some((plugin, manifest)))
}

fn has_active_grant(
    state: &ApiState,
    plugin_id: &str,
    capability: &str,
) -> Result<bool, PluginServiceError> {
    let grants = state.store.get_plugin_grants(plugin_id)?;
    Ok(grants.iter().any(|g| g.capability == capability))
}

fn find_matching_endpoint<'a>(
    manifest: &'a PluginManifest,
    method: &Method,
    path: &str,
) -> Option<&'a EndpointManifest> {
    manifest
        .components
        .iter()
        .flat_map(|c| c.endpoints.iter())
        .find(|ep| endpoint_matches(ep, method, path))
}

fn sanitize_forward_headers(
    incoming: &HeaderMap,
    plugin_id: &str,
    generation: i64,
    user_ctx: Option<(UserId, &str)>,
) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in incoming {
        let lower = name.as_str().to_ascii_lowercase();
        if lower.starts_with("x-cm-") || STRIPPED_REQ_HEADERS.contains(&lower.as_str()) {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    if let Ok(v) = HeaderValue::from_str(plugin_id) {
        out.insert(HeaderName::from_static("x-cm-plugin-id"), v);
    }
    if let Ok(v) = HeaderValue::from_str(&generation.max(0).to_string()) {
        out.insert(HeaderName::from_static("x-cm-plugin-generation"), v);
    }
    if let Some((uid, role)) = user_ctx {
        if let Ok(v) = HeaderValue::from_str(&uid.to_string()) {
            out.insert(HeaderName::from_static("x-cm-user-id"), v);
        }
        if let Ok(v) = HeaderValue::from_str(role) {
            out.insert(HeaderName::from_static("x-cm-role"), v);
        }
    }
    if let Ok(v) = HeaderValue::from_str(&Uuid::new_v4().to_string()) {
        out.insert(HeaderName::from_static("x-cm-request-id"), v);
    }
    if let Some(host) = incoming.get(header::HOST) {
        out.insert(HeaderName::from_static("x-forwarded-host"), host.clone());
    }
    out.insert(header::HOST, HeaderValue::from_static("localhost"));
    out
}

fn guard_upstream_response(
    mut resp: Response<Body>,
    allow_external_redirect: bool,
    has_external_redirect_grant: bool,
) -> Response<Body> {
    if resp.headers().contains_key(header::SET_COOKIE) {
        return crate::http::err(
            StatusCode::BAD_GATEWAY,
            "plugin.invalid_upstream_response",
            "process plugin response must not set cookies",
        );
    }
    let status = resp.status();
    if matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    ) && let Some(loc) = resp.headers().get(header::LOCATION)
    {
        let Ok(loc_str) = loc.to_str() else {
            return crate::http::err(
                StatusCode::BAD_GATEWAY,
                "plugin.invalid_redirect",
                "invalid Location header from plugin",
            );
        };
        let is_external = loc_str.contains("://") || loc_str.starts_with("//");
        if is_external {
            let scheme_ok = url::Url::parse(loc_str)
                .ok()
                .is_some_and(|u| matches!(u.scheme(), "http" | "https"));
            if !(allow_external_redirect && has_external_redirect_grant && scheme_ok) {
                return crate::http::err(
                    StatusCode::BAD_GATEWAY,
                    "plugin.redirect_forbidden",
                    "external redirect is not authorized for this plugin endpoint",
                );
            }
        }
    }
    resp.headers_mut().remove(header::CONNECTION);
    resp.headers_mut().remove(header::TRANSFER_ENCODING);
    resp
}

pub(super) async fn try_proxy_authenticated_process_endpoint(
    state: &ApiState,
    plugin_id: &str,
    user_id: UserId,
    user_role: &str,
    method: Method,
    raw_path: &str,
    raw_query: Option<&str>,
    incoming_headers: HeaderMap,
    body: Body,
) -> Option<Response<Body>> {
    let (plugin, manifest) = match load_enabled_process_manifest(state, plugin_id) {
        Ok(Some(pair)) => pair,
        Ok(None) => return None,
        Err(err) => return Some(service_error_response(err)),
    };
    let path = match normalize_path(raw_path) {
        Ok(p) => p,
        Err(err) => return Some(service_error_response(err)),
    };
    let Some(ep) = find_matching_endpoint(&manifest, &method, &path) else {
        return Some(crate::http::err(
            StatusCode::NOT_FOUND,
            "plugin.endpoint_not_found",
            "no matching plugin endpoint route",
        ));
    };
    if ep.auth == "admin" && user_role != "admin" {
        return Some(crate::http::err(
            StatusCode::FORBIDDEN,
            "auth.forbidden",
            "只有管理员可以访问该插件端点",
        ));
    }
    let has_ep_grant = has_active_grant(state, plugin_id, "endpoints").unwrap_or(false);
    if !has_ep_grant {
        return Some(crate::http::err(
            StatusCode::FORBIDDEN,
            "plugin.permission_denied",
            "missing `endpoints` grant",
        ));
    }
    let has_redirect_grant = ep.allow_external_redirect
        && has_active_grant(state, plugin_id, "endpoints:external-redirect").unwrap_or(false);
    let Some(sock) = state
        .plugins
        .process_supervisor()
        .socket_path_if_ready(plugin_id)
    else {
        return Some(crate::http::err(
            StatusCode::SERVICE_UNAVAILABLE,
            "plugin.process_not_ready",
            "process plugin is not ready",
        ));
    };
    let target_uri = match raw_query.filter(|q| !q.is_empty()) {
        Some(q) => format!("{path}?{q}"),
        None => path,
    };
    let mut builder = Request::builder().method(method).uri(target_uri);
    *builder.headers_mut().expect("headers") = sanitize_forward_headers(
        &incoming_headers,
        plugin_id,
        plugin.generation,
        Some((user_id, user_role)),
    );
    let Ok(req) = builder.body(body) else {
        return Some(crate::http::err(
            StatusCode::BAD_REQUEST,
            "plugin.invalid_input",
            "failed to construct upstream request",
        ));
    };
    match forward_streaming(&sock, req, PROXY_HEADER_TIMEOUT).await {
        Ok(resp) => Some(guard_upstream_response(
            resp,
            ep.allow_external_redirect,
            has_redirect_grant,
        )),
        Err(err) => {
            tracing::warn!(plugin_id, error = %err, "process plugin proxy failed");
            Some(crate::http::err(
                StatusCode::BAD_GATEWAY,
                "plugin.upstream_error",
                "failed to reach process plugin",
            ))
        }
    }
}

pub(super) async fn proxy_public_endpoint(
    State(state): State<ApiState>,
    method: Method,
    headers: HeaderMap,
    Path((plugin_id, endpoint_path)): Path<(String, String)>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> Response<Body> {
    if !matches!(method, Method::GET | Method::HEAD) {
        return crate::http::err(
            StatusCode::METHOD_NOT_ALLOWED,
            "request.method_not_allowed",
            "public plugin endpoints only support GET and HEAD",
        );
    }
    let (plugin, manifest) = match load_enabled_process_manifest(&state, &plugin_id) {
        Ok(Some(pair)) => pair,
        Ok(None) => {
            return crate::http::err(
                StatusCode::NOT_FOUND,
                "plugin.endpoint_not_found",
                "public endpoint not available for this plugin",
            );
        }
        Err(err) => return service_error_response(err),
    };
    let path = match normalize_path(&endpoint_path) {
        Ok(p) => p,
        Err(err) => return service_error_response(err),
    };
    let Some(ep) = find_matching_endpoint(&manifest, &method, &path).filter(|e| e.auth == "public")
    else {
        return crate::http::err(
            StatusCode::NOT_FOUND,
            "plugin.endpoint_not_found",
            "no matching public plugin endpoint",
        );
    };
    if !has_active_grant(&state, &plugin_id, "endpoints:public").unwrap_or(false) {
        return crate::http::err(
            StatusCode::FORBIDDEN,
            "plugin.permission_denied",
            "missing `endpoints:public` grant",
        );
    }
    let has_redirect_grant = ep.allow_external_redirect
        && has_active_grant(&state, &plugin_id, "endpoints:external-redirect").unwrap_or(false);
    let Some(sock) = state
        .plugins
        .process_supervisor()
        .socket_path_if_ready(&plugin_id)
    else {
        return crate::http::err(
            StatusCode::SERVICE_UNAVAILABLE,
            "plugin.process_not_ready",
            "process plugin is not ready",
        );
    };
    let target_uri = match raw_query.as_deref().filter(|q| !q.is_empty()) {
        Some(q) => format!("{path}?{q}"),
        None => path,
    };
    let mut builder = Request::builder().method(method).uri(target_uri);
    *builder.headers_mut().expect("headers") =
        sanitize_forward_headers(&headers, &plugin_id, plugin.generation, None);
    let Ok(req) = builder.body(Body::empty()) else {
        return crate::http::err(
            StatusCode::BAD_REQUEST,
            "plugin.invalid_input",
            "failed to construct upstream request",
        );
    };
    match forward_streaming(&sock, req, PROXY_HEADER_TIMEOUT).await {
        Ok(resp) => guard_upstream_response(resp, ep.allow_external_redirect, has_redirect_grant),
        Err(err) => {
            tracing::warn!(%plugin_id, error = %err, "public process plugin proxy failed");
            crate::http::err(
                StatusCode::BAD_GATEWAY,
                "plugin.upstream_error",
                "failed to reach process plugin",
            )
            .into_response()
        }
    }
}
