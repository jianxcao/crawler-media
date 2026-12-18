#[path = "../builtin_boost/support.rs"]
mod support;

mod item1_close_dispatch;
mod item2_multicomp_isolation;
mod item3_secret_and_enable_scopes;
mod item4_object_kind_trim;

use axum::http::StatusCode;
use serde_json::Value;
use support::plugin_http_support::{HttpEnv, TOKEN, req_json};

pub(crate) async fn send_write(
    env: &HttpEnv,
    method: &str,
    path: impl AsRef<str>,
    rev: i64,
    idem: impl AsRef<str>,
    body: Value,
) -> (StatusCode, Value) {
    let r = format!("\"{rev}\"");
    let req = req_json(
        method,
        path.as_ref(),
        Some(TOKEN),
        &[("if-match", &r), ("idempotency-key", idem.as_ref())],
        Some(body),
    );
    let (st, _, b) = env.send(req).await;
    (st, b)
}
