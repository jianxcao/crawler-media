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
use store::plugins::{PluginGrant, PluginLifecycle, PluginRecord};
use uuid::Uuid;

use super::service_error_response;
use crate::http::store_wait::store_read;
use crate::management::ApiState;
use crate::plugins::PluginServiceError;
use crate::plugins::process::lifecycle::{
    host_binary_info, parse_manifest, verify_active_process_trust,
};
use crate::plugins::process::uds_client::forward_streaming;

const PROXY_ADMIN_HEADER_TIMEOUT: Duration = Duration::from_secs(30);
const PROXY_PUBLIC_HEADER_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PROCESS_PROXY_REQ_BODY_BYTES: u64 = 64 * 1024 * 1024;

const STRIPPED_REQ_HEADERS: &[&str] = &[
    "cookie",
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "x-emby-token",
    "x-mediabrowser-token",
    "x-emby-authorization",
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "te",
    "trailers",
    "transfer-encoding",
    "upgrade",
    "host",
];

const STRIPPED_RESP_HEADERS: &[HeaderName] = &[
    header::CONNECTION,
    header::TRANSFER_ENCODING,
    header::PROXY_AUTHENTICATE,
    header::TRAILER,
    header::UPGRADE,
];

struct ProcessProxySnapshot {
    plugin: PluginRecord,
    manifest: PluginManifest,
    grants: Vec<PluginGrant>,
    caller_enabled: bool,
}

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

pub(super) async fn is_process_plugin(state: &ApiState, plugin_id: &str) -> bool {
    let pid = plugin_id.to_string();
    store_read(state, &[store::Db::App], move |store| {
        let Some(plugin) = store.get_plugin(&pid)? else {
            return Ok::<_, store::StoreError>(false);
        };
        let Some(version) = store.get_plugin_version(&pid, &plugin.package_hash)? else {
            return Ok(false);
        };
        Ok(parse_manifest(&version).is_ok_and(|m| m.runtime == PluginRuntime::Process))
    })
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or(false)
}

async fn load_process_proxy_snapshot(
    state: &ApiState,
    plugin_id: &str,
    caller: Option<UserId>,
) -> Result<Option<ProcessProxySnapshot>, PluginServiceError> {
    let pid = plugin_id.to_string();
    let raw = store_read(state, &[store::Db::App], move |store| {
        let Some(plugin) = store.get_plugin(&pid)? else {
            return Ok::<_, store::StoreError>(None);
        };
        let Some(version) = store.get_plugin_version(&pid, &plugin.package_hash)? else {
            return Ok(None);
        };
        let Ok(manifest) = parse_manifest(&version) else {
            return Ok(None);
        };
        if manifest.runtime != PluginRuntime::Process {
            return Ok(None);
        }
        let grants = store.get_plugin_grants(&pid)?;
        let trusted = match host_binary_info(&manifest) {
            Ok((platform, _, bin_sha)) => {
                verify_active_process_trust(store, &pid, &plugin.package_hash, bin_sha, platform)
                    .unwrap_or(false)
            }
            Err(_) => false,
        };
        let caller_enabled = match caller {
            Some(uid) => store.get_user(uid)?.is_some_and(|u| u.enabled),
            None => true,
        };
        Ok(Some((plugin, manifest, grants, trusted, caller_enabled)))
    })
    .await
    .map_err(|e| PluginServiceError::Busy {
        code: "runtime.busy",
        message: e.to_string(),
    })??;
    let Some((plugin, manifest, grants, trusted, caller_enabled)) = raw else {
        return Ok(None);
    };
    if plugin.lifecycle != PluginLifecycle::Enabled || !plugin.desired_enabled {
        return Err(PluginServiceError::forbidden(
            "plugin.not_enabled",
            "plugin is not enabled",
        ));
    }
    if !trusted {
        return Err(PluginServiceError::forbidden(
            "plugin.process_trust_required",
            "process execution trust is required",
        ));
    }
    Ok(Some(ProcessProxySnapshot {
        plugin,
        manifest,
        grants,
        caller_enabled,
    }))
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

fn endpoint_capabilities_granted(ep: &EndpointManifest, grants: &[PluginGrant]) -> bool {
    ep.capabilities
        .iter()
        .all(|cap| grants.iter().any(|g| g.capability == *cap))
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
    if let Some((uid, role)) = user_ctx {
        if let Ok(v) = HeaderValue::from_str(plugin_id) {
            out.insert(HeaderName::from_static("x-cm-plugin-id"), v);
        }
        if let Ok(v) = HeaderValue::from_str(&generation.max(0).to_string()) {
            out.insert(HeaderName::from_static("x-cm-plugin-generation"), v);
        }
        if let Ok(v) = HeaderValue::from_str(&uid.to_string()) {
            out.insert(HeaderName::from_static("x-cm-user-id"), v);
        }
        if let Ok(v) = HeaderValue::from_str(role) {
            out.insert(HeaderName::from_static("x-cm-role"), v);
        }
        if let Ok(v) = HeaderValue::from_str(&Uuid::new_v4().to_string()) {
            out.insert(HeaderName::from_static("x-cm-request-id"), v);
        }
    }
    if let Some(host) = incoming.get(header::HOST) {
        out.insert(HeaderName::from_static("x-forwarded-host"), host.clone());
    }
    out.insert(header::HOST, HeaderValue::from_static("localhost"));
    out
}

fn is_safe_relative_location(loc: &str) -> bool {
    loc.starts_with('/') && !loc.starts_with("//") && !loc.contains('\\')
}

fn guard_upstream_response(
    mut resp: Response<Body>,
    allow_external_redirect: bool,
    has_external_redirect_grant: bool,
) -> Response<Body> {
    if resp.headers().contains_key(header::SET_COOKIE) || resp.headers().contains_key("set-cookie2")
    {
        return crate::http::err(
            StatusCode::BAD_GATEWAY,
            "plugin.invalid_upstream_response",
            "process plugin response must not set cookies",
        );
    }
    let status = resp.status();
    if status.is_redirection() {
        let mut locs = resp.headers().get_all(header::LOCATION).iter();
        if let Some(loc) = locs.next() {
            if locs.next().is_some() {
                return crate::http::err(
                    StatusCode::BAD_GATEWAY,
                    "plugin.invalid_redirect",
                    "multiple Location headers from plugin",
                );
            }
            let Ok(loc_str) = loc.to_str() else {
                return crate::http::err(
                    StatusCode::BAD_GATEWAY,
                    "plugin.invalid_redirect",
                    "invalid Location header from plugin",
                );
            };
            if loc_str.chars().any(char::is_control) {
                return crate::http::err(
                    StatusCode::BAD_GATEWAY,
                    "plugin.invalid_redirect",
                    "invalid Location header from plugin",
                );
            }
            if !is_safe_relative_location(loc_str) {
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
    }
    for name in STRIPPED_RESP_HEADERS {
        resp.headers_mut().remove(name);
    }
    resp.headers_mut().remove("keep-alive");
    if !status.is_redirection() && !resp.headers().contains_key(header::X_CONTENT_TYPE_OPTIONS) {
        resp.headers_mut().insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
    }
    resp
}

fn build_upstream_request(
    method: Method,
    target_uri: String,
    headers: HeaderMap,
    body: Body,
) -> Result<Request<Body>, Response<Body>> {
    let mut builder = Request::builder().method(method).uri(target_uri);
    let Some(req_headers) = builder.headers_mut() else {
        return Err(crate::http::err(
            StatusCode::BAD_REQUEST,
            "plugin.invalid_input",
            "invalid upstream URI",
        ));
    };
    *req_headers = headers;
    builder.body(body).map_err(|_| {
        crate::http::err(
            StatusCode::BAD_REQUEST,
            "plugin.invalid_input",
            "failed to construct upstream request",
        )
    })
}

fn authorize_authenticated_process_request(
    state: &ApiState,
    snap: &ProcessProxySnapshot,
    user_role: &str,
    method: &Method,
    path: &str,
    incoming_headers: &HeaderMap,
) -> Result<bool, Response<Body>> {
    if !snap.caller_enabled {
        return Err(crate::http::err(
            StatusCode::UNAUTHORIZED,
            "auth.invalid",
            "user account is disabled",
        ));
    }
    let Some(ep) =
        find_matching_endpoint(&snap.manifest, method, path).filter(|e| e.auth != "public")
    else {
        return Err(crate::http::err(
            StatusCode::NOT_FOUND,
            "plugin.endpoint_not_found",
            "no matching plugin endpoint route",
        ));
    };
    if ep.auth == "admin" && user_role != "admin" {
        return Err(crate::http::err(
            StatusCode::FORBIDDEN,
            "auth.forbidden",
            "只有管理员可以访问该插件端点",
        ));
    }
    if !endpoint_capabilities_granted(ep, &snap.grants) {
        return Err(crate::http::err(
            StatusCode::FORBIDDEN,
            "plugin.permission_denied",
            "missing required capability grant for plugin endpoint",
        ));
    }
    if !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        state.require_writable()?;
        state.require_write_admitted()?;
    }
    if incoming_headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .is_some_and(|len| len > MAX_PROCESS_PROXY_REQ_BODY_BYTES)
    {
        return Err(service_error_response(
            PluginServiceError::PayloadTooLarge {
                code: "plugin.payload_too_large",
                message: "process plugin request body exceeds 64 MiB limit".into(),
            },
        ));
    }
    Ok(ep.allow_external_redirect)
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
    let snap = match load_process_proxy_snapshot(state, plugin_id, Some(user_id)).await {
        Ok(Some(s)) => s,
        Ok(None) => return None,
        Err(err) => return Some(service_error_response(err)),
    };
    let path = match normalize_path(raw_path) {
        Ok(p) => p,
        Err(err) => return Some(service_error_response(err)),
    };
    let allow_external_redirect = match authorize_authenticated_process_request(
        state,
        &snap,
        user_role,
        &method,
        &path,
        &incoming_headers,
    ) {
        Ok(allow) => allow,
        Err(resp) => return Some(resp),
    };
    let has_redirect_grant = allow_external_redirect
        && snap
            .grants
            .iter()
            .any(|g| g.capability == "endpoints:external-redirect");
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
    let fwd_headers = sanitize_forward_headers(
        &incoming_headers,
        plugin_id,
        snap.plugin.generation,
        Some((user_id, user_role)),
    );
    let limited_body = Body::new(http_body_util::Limited::new(
        body,
        MAX_PROCESS_PROXY_REQ_BODY_BYTES as usize,
    ));
    let req = match build_upstream_request(method, target_uri, fwd_headers, limited_body) {
        Ok(r) => r,
        Err(resp) => return Some(resp),
    };
    match forward_streaming(&sock, req, PROXY_ADMIN_HEADER_TIMEOUT).await {
        Ok(resp) => Some(guard_upstream_response(
            resp,
            allow_external_redirect,
            has_redirect_grant,
        )),
        Err(crate::plugins::process::ProcessError::PayloadTooLarge) => Some(
            service_error_response(PluginServiceError::PayloadTooLarge {
                code: "plugin.payload_too_large",
                message: "process plugin request body exceeds 64 MiB limit".into(),
            }),
        ),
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
    let snap = match load_process_proxy_snapshot(&state, &plugin_id, None).await {
        Ok(Some(s)) => s,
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
    let Some(ep) =
        find_matching_endpoint(&snap.manifest, &method, &path).filter(|e| e.auth == "public")
    else {
        return crate::http::err(
            StatusCode::NOT_FOUND,
            "plugin.endpoint_not_found",
            "no matching public plugin endpoint",
        );
    };
    if !snap
        .grants
        .iter()
        .any(|g| g.capability == "endpoints:public")
        || !endpoint_capabilities_granted(ep, &snap.grants)
    {
        return crate::http::err(
            StatusCode::FORBIDDEN,
            "plugin.permission_denied",
            "missing required capability grant for public plugin endpoint",
        );
    }
    let has_redirect_grant = ep.allow_external_redirect
        && snap
            .grants
            .iter()
            .any(|g| g.capability == "endpoints:external-redirect");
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
    let fwd_headers = sanitize_forward_headers(&headers, &plugin_id, snap.plugin.generation, None);
    let req = match build_upstream_request(method, target_uri, fwd_headers, Body::empty()) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    match forward_streaming(&sock, req, PROXY_PUBLIC_HEADER_TIMEOUT).await {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_forward_headers_strips_api_keys_and_omits_cm_on_public() {
        let mut incoming = HeaderMap::new();
        incoming.insert("x-api-key", HeaderValue::from_static("secret-key"));
        incoming.insert("x-emby-token", HeaderValue::from_static("emby-tok"));
        incoming.insert("x-mediabrowser-token", HeaderValue::from_static("mb-tok"));
        incoming.insert(
            "x-emby-authorization",
            HeaderValue::from_static("MediaBrowser"),
        );
        incoming.insert("x-cm-role", HeaderValue::from_static("admin"));
        incoming.insert(header::USER_AGENT, HeaderValue::from_static("Infuse/8.0"));

        let pub_headers = sanitize_forward_headers(&incoming, "cm.demo", 3, None);
        for stripped in [
            "x-api-key",
            "x-emby-token",
            "x-mediabrowser-token",
            "x-emby-authorization",
            "x-cm-plugin-id",
            "x-cm-plugin-generation",
            "x-cm-user-id",
            "x-cm-role",
            "x-cm-request-id",
        ] {
            assert!(
                !pub_headers.contains_key(stripped),
                "public forward headers must not contain `{stripped}`"
            );
        }
        assert_eq!(
            pub_headers
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok()),
            Some("Infuse/8.0")
        );

        let uid = UserId::new();
        let auth_headers = sanitize_forward_headers(&incoming, "cm.demo", 3, Some((uid, "member")));
        assert!(!auth_headers.contains_key("x-api-key"));
        assert_eq!(
            auth_headers.get("x-cm-role").and_then(|v| v.to_str().ok()),
            Some("member")
        );
        assert_eq!(
            auth_headers
                .get("x-cm-plugin-id")
                .and_then(|v| v.to_str().ok()),
            Some("cm.demo")
        );
        assert!(auth_headers.contains_key("x-cm-request-id"));
    }

    #[test]
    fn guard_upstream_response_rejects_multiple_location_headers() {
        let mut resp = Response::builder()
            .status(StatusCode::FOUND)
            .body(Body::empty())
            .unwrap();
        resp.headers_mut()
            .append(header::LOCATION, HeaderValue::from_static("/safe"));
        resp.headers_mut().append(
            header::LOCATION,
            HeaderValue::from_static("https://evil.example/"),
        );
        let guarded = guard_upstream_response(resp, false, false);
        assert_eq!(guarded.status(), StatusCode::BAD_GATEWAY);
    }
}
