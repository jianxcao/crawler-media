//! Safe single path-segment percent encoding and HTTP Ack dispatch for process plugin actions.

use axum::http::Method;
use serde::Serialize;
use store::plugins::PluginActionReceiptRecord;

use super::super::supervisor::{ProcessSupervisor, ReadyInstance};
use super::{ACTION_POLL_TIMEOUT, send_json_request};

#[derive(Serialize)]
struct AckPayload<'a> {
    outcome: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

/// Encode `action_id` as a single RFC 3986 path segment inside `/actions/{id}/ack`.
pub(super) fn ack_path(action_id: &str) -> Result<String, String> {
    if action_id.is_empty()
        || matches!(action_id, "." | "..")
        || action_id.chars().any(char::is_control)
    {
        return Err("invalid action_id for ack path".into());
    }
    let mut encoded = String::with_capacity(action_id.len());
    for &byte in action_id.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut encoded, "%{byte:02X}");
        }
    }
    Ok(format!("/actions/{encoded}/ack"))
}

pub(super) async fn ack_saved(
    supervisor: &ProcessSupervisor,
    plugin_id: &str,
    source: &ReadyInstance,
    receipt: PluginActionReceiptRecord,
) -> Result<(), String> {
    let Some(current) = supervisor.ready_instance_if_ready(plugin_id) else {
        return Err("process plugin no longer ready for ack".into());
    };
    if current.spawn_id != source.spawn_id {
        return Err("process plugin instance replaced before ack".into());
    }
    send_ack(
        &current.socket_path,
        &receipt.action_id,
        receipt.outcome.as_str(),
        receipt.detail,
    )
    .await
}

async fn send_ack(
    sock: &std::path::Path,
    action_id: &str,
    outcome: &str,
    detail: Option<String>,
) -> Result<(), String> {
    let body = serde_json::to_vec(&AckPayload { outcome, detail }).map_err(|e| e.to_string())?;
    let path = ack_path(action_id)?;
    let (status, _) =
        send_json_request(sock, Method::POST, &path, Some(&body), ACTION_POLL_TIMEOUT)
            .await
            .map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("POST {path} returned HTTP {}", status.as_u16()));
    }
    Ok(())
}
