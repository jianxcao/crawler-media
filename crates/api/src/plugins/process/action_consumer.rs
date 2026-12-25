//! Pull-based action consumer for managed process plugins (`/actions/pending` + `/actions/{id}/ack`).

use std::str::FromStr;
use std::time::Duration;

use axum::http::Method;
use domain::LibraryId;
use serde::{Deserialize, Serialize};
use store::plugins::{PluginActionOutcome, RecordPluginActionReceipt};

use super::uds_client::send_json_request;
use crate::management::ApiState;
use crate::strm_transition::{ReplaceWithStrmOutcome, ReplaceWithStrmRequest, replace_with_strm};

const ACTION_POLL_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Deserialize)]
struct PendingActionsEnvelope {
    items: Vec<ProcessAction>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind")]
enum ProcessAction {
    #[serde(rename = "replace_with_strm")]
    ReplaceWithStrm {
        action_id: String,
        library_id: String,
        #[serde(default)]
        root_id: Option<String>,
        relative_path: String,
        strm_url: String,
        #[serde(default = "default_true")]
        delete_local: bool,
        #[serde(default)]
        expected_size_bytes: Option<u64>,
    },
    #[serde(rename = "library_refresh")]
    LibraryRefresh {
        action_id: String,
        library_id: String,
        #[serde(default)]
        root_id: Option<String>,
        #[serde(default)]
        relative_paths: Vec<String>,
    },
}

fn default_true() -> bool {
    true
}

#[derive(Serialize)]
struct AckPayload<'a> {
    outcome: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

/// Poll pending actions from a ready process plugin and execute authorized ones idempotently.
pub async fn drain_pending_actions(state: &ApiState, plugin_id: &str) -> Result<usize, String> {
    let Some(sock) = state
        .plugins
        .process_supervisor()
        .socket_path_if_ready(plugin_id)
    else {
        return Ok(0);
    };
    let (status, body) = send_json_request(
        &sock,
        Method::GET,
        "/actions/pending",
        None,
        ACTION_POLL_TIMEOUT,
    )
    .await
    .map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!(
            "GET /actions/pending returned HTTP {}",
            status.as_u16()
        ));
    }
    let pending: PendingActionsEnvelope =
        serde_json::from_slice(&body).map_err(|e| format!("invalid pending actions JSON: {e}"))?;
    let mut processed = 0usize;
    for action in pending.items {
        process_single_action(state, plugin_id, &sock, action).await;
        processed += 1;
    }
    Ok(processed)
}

async fn process_single_action(
    state: &ApiState,
    plugin_id: &str,
    sock: &std::path::Path,
    action: ProcessAction,
) {
    let action_id = match &action {
        ProcessAction::ReplaceWithStrm { action_id, .. }
        | ProcessAction::LibraryRefresh { action_id, .. } => action_id.clone(),
    };
    if let Ok(Some(existing)) = state.store.get_action_receipt(plugin_id, &action_id) {
        let _ = send_ack(sock, &action_id, existing.outcome.as_str(), existing.detail).await;
        return;
    }

    let grants = state.store.get_plugin_grants(plugin_id).unwrap_or_default();
    let (outcome, detail, action_kind, lib_id, root_id, rel_path) = match action {
        ProcessAction::ReplaceWithStrm {
            library_id,
            root_id,
            relative_path,
            strm_url,
            delete_local,
            expected_size_bytes,
            ..
        } => {
            let allowed = grants
                .iter()
                .any(|g| g.capability == "command:library.replace-with-strm");
            if !allowed {
                (
                    PluginActionOutcome::Rejected,
                    Some("missing command:library.replace-with-strm grant".into()),
                    "replace_with_strm",
                    Some(library_id),
                    root_id,
                    Some(relative_path),
                )
            } else {
                let parsed_lib = LibraryId::from_str(&library_id);
                let (out, det) = match parsed_lib {
                    Ok(lib) => {
                        match replace_with_strm(
                            state,
                            ReplaceWithStrmRequest {
                                library_id: lib,
                                root_id: root_id.clone(),
                                relative_path: relative_path.clone(),
                                strm_url,
                                delete_local,
                                expected_size_bytes,
                            },
                        )
                        .await
                        {
                            Ok(ReplaceWithStrmOutcome::Applied { .. }) => {
                                (PluginActionOutcome::Applied, None)
                            }
                            Ok(ReplaceWithStrmOutcome::Duplicate { .. }) => {
                                (PluginActionOutcome::Duplicate, None)
                            }
                            Err(err) => (PluginActionOutcome::Rejected, Some(err.to_string())),
                        }
                    }
                    Err(_) => (
                        PluginActionOutcome::Rejected,
                        Some("invalid library_id".into()),
                    ),
                };
                (
                    out,
                    det,
                    "replace_with_strm",
                    Some(library_id),
                    root_id,
                    Some(relative_path),
                )
            }
        }
        ProcessAction::LibraryRefresh {
            library_id,
            root_id,
            relative_paths,
            ..
        } => {
            let allowed = grants
                .iter()
                .any(|g| g.capability == "command:library.refresh");
            let first_rel = relative_paths.first().cloned();
            if !allowed {
                (
                    PluginActionOutcome::Rejected,
                    Some("missing command:library.refresh grant".into()),
                    "library_refresh",
                    Some(library_id),
                    root_id,
                    first_rel,
                )
            } else {
                let _ = enqueue_library_refresh(state, &library_id);
                (
                    PluginActionOutcome::Applied,
                    None,
                    "library_refresh",
                    Some(library_id),
                    root_id,
                    first_rel,
                )
            }
        }
    };

    let created_at = store::unix_now_ms().unwrap_or(0);
    let _ = state
        .store
        .record_action_receipt(&RecordPluginActionReceipt {
            plugin_id: plugin_id.to_string(),
            action_id: action_id.clone(),
            action_kind: action_kind.to_string(),
            library_id: lib_id,
            root_id,
            relative_path: rel_path,
            outcome,
            detail: detail.clone(),
            created_at,
        });
    let _ = send_ack(sock, &action_id, outcome.as_str(), detail).await;
}

fn enqueue_library_refresh(state: &ApiState, library_id: &str) -> Result<(), String> {
    let _ = state
        .store
        .get_library(library_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "library not found".to_string())?;
    state
        .scan_coordinator
        .enqueue(state, library_id, vec![])
        .map(|_| ())
        .map_err(|e| format!("enqueue scan failed ({e:?})"))
}

/// Spawn a background task draining pending actions for all ready process plugins.
pub fn spawn_action_loop(state: ApiState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let notify = state.plugins().actions_notify().clone();
        loop {
            if state.instance_writable() {
                for pid in state.plugins().process_supervisor().running_plugin_ids() {
                    if let Err(err) = drain_pending_actions(&state, &pid).await {
                        tracing::debug!(plugin_id = %pid, error = %err, "action poll skipped");
                    }
                }
            }
            tokio::select! {
                _ = notify.notified() => {},
                _ = tokio::time::sleep(Duration::from_secs(10)) => {},
            }
        }
    })
}

async fn send_ack(
    sock: &std::path::Path,
    action_id: &str,
    outcome: &str,
    detail: Option<String>,
) -> Result<(), String> {
    let body = serde_json::to_vec(&AckPayload { outcome, detail }).map_err(|e| e.to_string())?;
    let path = format!("/actions/{action_id}/ack");
    let (status, _) =
        send_json_request(sock, Method::POST, &path, Some(&body), ACTION_POLL_TIMEOUT)
            .await
            .map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("POST {path} returned HTTP {}", status.as_u16()));
    }
    Ok(())
}
