//! Minimal managed process plugin fixture for host supervisor & proxy integration tests.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use crawler_process_plugin_sdk::{
    ActionHub, HealthResponse, HostEvent, HostIdentity, PluginAction, PluginRuntimeEnv,
    ReplaceWithStrmAction, serve,
};

#[derive(Clone)]
struct FixtureState {
    version: String,
    active_jobs: Arc<AtomicU64>,
    hub: ActionHub,
    library_roots_json: String,
    events: Arc<tokio::sync::Mutex<Vec<serde_json::Value>>>,
}

#[tokio::main]
async fn main() {
    let env = PluginRuntimeEnv::from_env_and_args().expect("valid plugin env");
    let library_roots_json =
        serde_json::to_string(&env.library_roots).unwrap_or_else(|_| "[]".into());
    let state = FixtureState {
        version: env.version.clone(),
        active_jobs: Arc::new(AtomicU64::new(0)),
        hub: ActionHub::default(),
        library_roots_json,
        events: Arc::new(tokio::sync::Mutex::new(Vec::new())),
    };
    let hub_router = state
        .hub
        .router()
        .layer(axum::middleware::from_fn(review_barrier));
    let router = Router::new()
        .route("/healthz", get(health))
        .route("/health", get(health))
        .route("/events", post(receive_event))
        .route("/debug/roots", get(debug_roots))
        .route("/debug/events", get(debug_events))
        .route("/debug/enqueue-action", post(debug_enqueue_action))
        .route("/debug/exit", post(debug_exit))
        .route("/admin/echo", any(admin_echo))
        .route("/admin/only", get(admin_only))
        .route("/admin/set-cookie", get(bad_set_cookie))
        .route("/admin/bad-redirect", get(bad_redirect))
        .route("/play/redirect", get(play_redirect))
        .route("/play/stream", get(play_stream))
        .with_state(state)
        .merge(hub_router);
    let gate_file = std::env::var_os("CM_FIXTURE_SHUTDOWN_GATE_FILE");
    let signal_file = std::env::var_os("CM_FIXTURE_SHUTDOWN_ENTERED_FILE");
    let serve_fut = serve(&env.listen, router);
    if gate_file.is_none() && signal_file.is_none() {
        serve_fut.await.expect("serve fixture");
        return;
    }
    serve_fut.await.expect("serve fixture");
    if let Some(entered) = signal_file {
        let _ = std::fs::write(entered, b"entered");
    }
    if let Some(gate) = gate_file {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !std::path::Path::new(&gate).exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

async fn debug_roots(State(state): State<FixtureState>) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        state.library_roots_json,
    )
        .into_response()
}

async fn debug_events(State(state): State<FixtureState>) -> Json<Vec<serde_json::Value>> {
    Json(state.events.lock().await.clone())
}

async fn debug_enqueue_action(
    State(state): State<FixtureState>,
    Json(action): Json<PluginAction>,
) -> Response {
    match state.hub.try_enqueue(action) {
        Ok(()) => StatusCode::ACCEPTED.into_response(),
        Err(msg) if msg.starts_with("conflicting") => (StatusCode::CONFLICT, msg).into_response(),
        Err(msg) => (StatusCode::BAD_REQUEST, msg).into_response(),
    }
}

async fn debug_exit() -> StatusCode {
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        std::process::exit(1);
    });
    StatusCode::ACCEPTED
}

async fn admin_only(identity: HostIdentity) -> Response {
    Json(serde_json::json!({ "user_id": identity.user_id, "role": identity.role })).into_response()
}

async fn bad_redirect(
    axum::extract::Query(q): axum::extract::Query<std::collections::BTreeMap<String, String>>,
) -> Response {
    let target = q
        .get("to")
        .cloned()
        .unwrap_or_else(|| "javascript:alert(1)".into());
    (StatusCode::FOUND, [(header::LOCATION, target)]).into_response()
}

async fn health(State(state): State<FixtureState>) -> Json<HealthResponse> {
    let mut reply = HealthResponse::ok(state.version, state.active_jobs.load(Ordering::Relaxed));
    if std::path::Path::new("review-starting").exists() {
        reply.status = crawler_process_plugin_sdk::HealthStatus::Starting;
    }
    Json(reply)
}

async fn receive_event(
    State(state): State<FixtureState>,
    Json(raw): Json<serde_json::Value>,
) -> StatusCode {
    state.events.lock().await.push(raw.clone());
    if let Ok(HostEvent::TransferCompleted(ev)) = serde_json::from_value::<HostEvent>(raw)
        && !ev.is_strm
        && let Err(err) =
            state
                .hub
                .try_enqueue(PluginAction::ReplaceWithStrm(ReplaceWithStrmAction {
                    action_id: format!("act-{}", ev.event_id),
                    library_id: ev.library_id,
                    root_id: ev.root_id,
                    file_id: ev.file_id,
                    file_revision: ev.file_revision,
                    source_version: ev.source_version,
                    relative_path: ev.relative_path,
                    strm_url:
                        "http://127.0.0.1:18765/api/v1/plugins/cm.fixture/public/play/redirect"
                            .into(),
                    delete_local: true,
                    expected_size_bytes: Some(ev.total_bytes),
                }))
    {
        eprintln!("process-fixture failed to enqueue replace_with_strm action: {err}");
    }
    StatusCode::ACCEPTED
}

async fn admin_echo(
    identity: HostIdentity,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let cookie_leaked = headers.contains_key(header::COOKIE);
    let auth_leaked = headers.contains_key(header::AUTHORIZATION);
    let json = serde_json::json!({
        "user_id": identity.user_id,
        "role": identity.role,
        "cookie_leaked": cookie_leaked,
        "auth_leaked": auth_leaked,
        "body_len": body.len(),
    });
    Json(json).into_response()
}

async fn bad_set_cookie() -> Response {
    ([(header::SET_COOKIE, "evil=1; Path=/")], "bad").into_response()
}

async fn play_redirect(headers: HeaderMap) -> Response {
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("none");
    let target = format!("https://cdn.example.invalid/video?ua={ua}");
    (StatusCode::FOUND, [(header::LOCATION, target)]).into_response()
}

async fn play_stream(headers: HeaderMap) -> Response {
    let data = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if let Some(range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok())
        && let Some(spec) = range.strip_prefix("bytes=")
        && let Some((s, e)) = spec.split_once('-')
        && let (Ok(start), Ok(end)) = (s.parse::<usize>(), e.parse::<usize>())
        && start <= end
        && end < data.len()
    {
        let slice = data[start..=end].to_vec();
        let len = slice.len();
        return (
            StatusCode::PARTIAL_CONTENT,
            [
                (
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{end}/{}", data.len()),
                ),
                (header::CONTENT_LENGTH, len.to_string()),
                (header::CONTENT_TYPE, "application/octet-stream".into()),
            ],
            Body::from(slice),
        )
            .into_response();
    }
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/octet-stream")],
        Body::from(data.to_vec()),
    )
        .into_response()
}

async fn review_barrier(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    use std::path::Path;
    let route = request.uri().path().to_owned();
    if route == "/actions/review-hold/ack" {
        std::fs::write("review-entered", b"1").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !Path::new("review-release").exists() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
    let response = next.run(request).await;
    if route == "/actions/stream" {
        std::fs::write("review-stream", b"1").unwrap();
    }
    if route == "/actions/pending" && Path::new("review-entered").exists() {
        std::fs::write("review-polled", b"1").unwrap();
    }
    if route == "/actions/review-hold/ack" && response.status().is_success() {
        std::fs::write("review-acked", b"1").unwrap();
    }
    response
}
