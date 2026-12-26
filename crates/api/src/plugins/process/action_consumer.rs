//! SSE + pull-based action consumer for managed process plugins (`/actions/{stream,pending,id/ack}`).

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use axum::http::Method;
use domain::LibraryId;
use http_body_util::BodyExt;
use serde::{Deserialize, Serialize};
use store::plugins::{PluginActionOutcome, PluginGrant, RecordPluginActionReceipt};

use super::uds_client::{open_sse_stream, send_json_request};
use crate::http::store_wait::{store_read, store_write};
use crate::management::ApiState;
use crate::plugins::hooks_runtime::grant_covers_target_scope;
use crate::strm_transition::{
    ReplaceWithStrmError, ReplaceWithStrmOutcome, ReplaceWithStrmRequest, replace_with_strm,
};

const ACTION_POLL_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_SSE_LINE_BYTES: usize = 64 * 1024;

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
        #[serde(default)]
        library_id: Option<String>,
        #[serde(default)]
        root_id: Option<String>,
        #[serde(default)]
        relative_paths: Vec<String>,
        #[serde(default)]
        paths: Vec<String>,
    },
}

impl ProcessAction {
    fn action_id(&self) -> &str {
        match self {
            Self::ReplaceWithStrm { action_id, .. } | Self::LibraryRefresh { action_id, .. } => {
                action_id.as_str()
            }
        }
    }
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

struct ActionDecision {
    outcome: PluginActionOutcome,
    detail: Option<String>,
    action_kind: &'static str,
    library_id: Option<String>,
    root_id: Option<String>,
    relative_path: Option<String>,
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
    sock: &Path,
    action: ProcessAction,
) {
    let action_id = action.action_id().to_string();
    let pid = plugin_id.to_string();
    let aid = action_id.clone();
    let existing_and_grants = store_read(state, &[store::Db::App], move |store| {
        let existing = store.get_action_receipt(&pid, &aid)?;
        let grants = if existing.is_none() {
            store.get_plugin_grants(&pid)?
        } else {
            Vec::new()
        };
        Ok::<_, store::StoreError>((existing, grants))
    })
    .await;
    let (existing, grants) = match existing_and_grants {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => {
            tracing::warn!(plugin_id, action_id, error = %err, "action receipt read failed; will retry");
            return;
        }
        Err(_) => {
            tracing::debug!(plugin_id, action_id, "action receipt read busy; will retry");
            return;
        }
    };
    if let Some(receipt) = existing {
        let _ = send_ack(sock, &action_id, receipt.outcome.as_str(), receipt.detail).await;
        return;
    }

    let Some(decision) = execute_action(state, &grants, action).await else {
        // Transient busy/IO error: leave action unacked without poisoning receipts.
        return;
    };

    let created_at = store::unix_now_ms().unwrap_or(0);
    let rec_input = RecordPluginActionReceipt {
        plugin_id: plugin_id.to_string(),
        action_id: action_id.clone(),
        action_kind: decision.action_kind.to_string(),
        library_id: decision.library_id,
        root_id: decision.root_id,
        relative_path: decision.relative_path,
        outcome: decision.outcome,
        detail: decision.detail.clone(),
        created_at,
    };
    if let Err(resp) =
        store_write(state, move |store| store.record_action_receipt(&rec_input)).await
    {
        tracing::warn!(plugin_id, action_id, status = %resp.status(), "action receipt write busy");
    }
    let _ = send_ack(sock, &action_id, decision.outcome.as_str(), decision.detail).await;
}

fn has_scoped_command_grant(grants: &[PluginGrant], capability: &str, library_id: &str) -> bool {
    grants.iter().any(|g| {
        g.capability == capability
            && grant_covers_target_scope(&g.scope, None, Some(library_id), None)
    })
}

async fn execute_action(
    state: &ApiState,
    grants: &[PluginGrant],
    action: ProcessAction,
) -> Option<ActionDecision> {
    match action {
        ProcessAction::ReplaceWithStrm {
            action_id,
            library_id,
            root_id,
            relative_path,
            strm_url,
            delete_local,
            expected_size_bytes,
        } => {
            execute_replace_with_strm(
                state,
                grants,
                &action_id,
                library_id,
                root_id,
                relative_path,
                strm_url,
                delete_local,
                expected_size_bytes,
            )
            .await
        }
        ProcessAction::LibraryRefresh {
            library_id,
            root_id,
            relative_paths,
            paths,
            ..
        } => {
            execute_library_refresh(state, grants, library_id, root_id, relative_paths, paths).await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_replace_with_strm(
    state: &ApiState,
    grants: &[PluginGrant],
    action_id: &str,
    library_id: String,
    root_id: Option<String>,
    relative_path: String,
    strm_url: String,
    delete_local: bool,
    expected_size_bytes: Option<u64>,
) -> Option<ActionDecision> {
    if !has_scoped_command_grant(grants, "command:library.replace-with-strm", &library_id) {
        return Some(ActionDecision {
            outcome: PluginActionOutcome::Rejected,
            detail: Some(
                "missing command:library.replace-with-strm grant for target library".into(),
            ),
            action_kind: "replace_with_strm",
            library_id: Some(library_id),
            root_id,
            relative_path: Some(relative_path),
        });
    }
    let Ok(lib) = LibraryId::from_str(&library_id) else {
        return Some(ActionDecision {
            outcome: PluginActionOutcome::Rejected,
            detail: Some("invalid library_id".into()),
            action_kind: "replace_with_strm",
            library_id: Some(library_id),
            root_id,
            relative_path: Some(relative_path),
        });
    };
    let (outcome, detail) = match replace_with_strm(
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
        Ok(ReplaceWithStrmOutcome::Applied { .. }) => (PluginActionOutcome::Applied, None),
        Ok(ReplaceWithStrmOutcome::Duplicate { .. }) => (PluginActionOutcome::Duplicate, None),
        Err(ReplaceWithStrmError::Busy(msg) | ReplaceWithStrmError::Io(msg)) => {
            tracing::warn!(action_id, library_id, error = %msg, "replace_with_strm transient failure; retrying later");
            return None;
        }
        Err(err) => (PluginActionOutcome::Rejected, Some(err.to_string())),
    };
    Some(ActionDecision {
        outcome,
        detail,
        action_kind: "replace_with_strm",
        library_id: Some(library_id),
        root_id,
        relative_path: Some(relative_path),
    })
}

fn is_safe_relative_path(raw: &str) -> bool {
    if raw.is_empty() || raw.contains('\\') || raw.chars().any(char::is_control) {
        return false;
    }
    let p = Path::new(raw);
    !p.is_absolute() && p.components().all(|c| matches!(c, Component::Normal(_)))
}

fn is_safe_abs_path(raw: &str) -> bool {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return false;
    }
    let p = Path::new(raw);
    p.is_absolute() && !p.components().any(|c| matches!(c, Component::ParentDir))
}

/// Resolve a file or directory path inside `root` to the deepest existing directory inside `root`
/// so `ScanWalker::from_targets` always receives directories (even for deleted `.strm` files).
fn resolve_scan_target_dir(root: &Path, candidate: &Path) -> Option<PathBuf> {
    if !candidate.starts_with(root) {
        return None;
    }
    let mut dir = if candidate.is_dir() {
        candidate.to_path_buf()
    } else {
        candidate.parent()?.to_path_buf()
    };
    while !dir.is_dir() && dir.starts_with(root) {
        if let Some(parent) = dir.parent() {
            dir = parent.to_path_buf();
        } else {
            break;
        }
    }
    if dir.starts_with(root) && dir.is_dir() {
        Some(dir)
    } else if root.is_dir() {
        Some(root.to_path_buf())
    } else {
        None
    }
}

fn push_unique_dir(dirs: &mut Vec<PathBuf>, dir: PathBuf) {
    if !dirs.contains(&dir) {
        dirs.push(dir);
    }
}

fn rejected_refresh(
    detail: impl Into<String>,
    library_id: Option<String>,
    root_id: Option<String>,
    relative_path: Option<String>,
) -> ActionDecision {
    ActionDecision {
        outcome: PluginActionOutcome::Rejected,
        detail: Some(detail.into()),
        action_kind: "library_refresh",
        library_id,
        root_id,
        relative_path,
    }
}

async fn execute_library_refresh(
    state: &ApiState,
    grants: &[PluginGrant],
    library_id: Option<String>,
    root_id: Option<String>,
    relative_paths: Vec<String>,
    paths: Vec<String>,
) -> Option<ActionDecision> {
    let lib_trimmed = library_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    match lib_trimmed {
        None if !paths.is_empty() => execute_path_based_refresh(state, grants, paths).await,
        None => Some(rejected_refresh(
            "library_refresh requires library_id or paths",
            None,
            root_id,
            None,
        )),
        Some(lib_id) => {
            execute_explicit_library_refresh(state, grants, lib_id, root_id, relative_paths).await
        }
    }
}

async fn execute_path_based_refresh(
    state: &ApiState,
    grants: &[PluginGrant],
    paths: Vec<String>,
) -> Option<ActionDecision> {
    if paths.iter().any(|p| !is_safe_abs_path(p)) {
        return Some(rejected_refresh(
            "invalid paths entry",
            None,
            None,
            paths.first().cloned(),
        ));
    }
    let roots_res = store_read(state, &[store::Db::Library], |store| {
        store.list_library_roots()
    })
    .await;
    let all_roots = match roots_res {
        Ok(Ok(r)) => r,
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "path-based library_refresh root lookup failed; retrying");
            return None;
        }
        Err(_) => return None,
    };

    let mut targets_by_lib: Vec<(String, Vec<PathBuf>)> = Vec::new();
    for raw in &paths {
        let candidate = Path::new(raw);
        let Some(best_root) = all_roots
            .iter()
            .filter(|r| candidate.starts_with(Path::new(&r.path)))
            .max_by_key(|r| Path::new(&r.path).components().count())
        else {
            continue;
        };
        let root_path = Path::new(&best_root.path);
        let Some(target_dir) = resolve_scan_target_dir(root_path, candidate) else {
            continue;
        };
        if let Some((_, list)) = targets_by_lib
            .iter_mut()
            .find(|(lid, _)| lid == &best_root.library_id)
        {
            push_unique_dir(list, target_dir);
        } else {
            targets_by_lib.push((best_root.library_id.clone(), vec![target_dir]));
        }
    }

    if targets_by_lib.is_empty() {
        return Some(ActionDecision {
            outcome: PluginActionOutcome::Applied,
            detail: Some("no matching library root for paths".into()),
            action_kind: "library_refresh",
            library_id: None,
            root_id: None,
            relative_path: paths.first().cloned(),
        });
    }

    for (lib_id, _) in &targets_by_lib {
        if !has_scoped_command_grant(grants, "command:library.refresh", lib_id) {
            return Some(rejected_refresh(
                format!("missing command:library.refresh grant for library {lib_id}"),
                Some(lib_id.clone()),
                None,
                paths.first().cloned(),
            ));
        }
    }

    let first_lib = targets_by_lib[0].0.clone();
    for (lib_id, targets) in targets_by_lib {
        match state.scan_coordinator.enqueue(state, &lib_id, targets) {
            Ok(_) => {}
            Err(crate::scan_operations::ScanEnqueueError::Busy) => {
                tracing::debug!(library_id = %lib_id, "library_refresh scan queue busy; retrying");
                return None;
            }
            Err(err) => {
                return Some(rejected_refresh(
                    format!("enqueue scan failed: {err:?}"),
                    Some(lib_id),
                    None,
                    paths.first().cloned(),
                ));
            }
        }
    }

    Some(ActionDecision {
        outcome: PluginActionOutcome::Applied,
        detail: None,
        action_kind: "library_refresh",
        library_id: Some(first_lib),
        root_id: None,
        relative_path: paths.first().cloned(),
    })
}

async fn execute_explicit_library_refresh(
    state: &ApiState,
    grants: &[PluginGrant],
    library_id: String,
    root_id: Option<String>,
    relative_paths: Vec<String>,
) -> Option<ActionDecision> {
    let first_rel = relative_paths.first().cloned();
    if !has_scoped_command_grant(grants, "command:library.refresh", &library_id) {
        return Some(rejected_refresh(
            "missing command:library.refresh grant for target library",
            Some(library_id),
            root_id,
            first_rel,
        ));
    }
    if relative_paths.iter().any(|p| !is_safe_relative_path(p)) {
        return Some(rejected_refresh(
            "invalid relative_paths entry",
            Some(library_id),
            root_id,
            first_rel,
        ));
    }
    let lib_chk = library_id.clone();
    let root_chk = root_id.clone();
    let lib_res = store_read(state, &[store::Db::Library], move |store| {
        let Some(lib) = store.get_library(&lib_chk)? else {
            return Ok::<_, store::StoreError>(Err("library not found"));
        };
        let roots = store.list_library_roots()?;
        let selected_root = if let Some(rid) = root_chk.as_deref() {
            match roots.iter().find(|r| r.library_id == lib.id && r.id == rid) {
                Some(r) => Some(PathBuf::from(&r.path)),
                None => return Ok(Err("root_id does not belong to library_id")),
            }
        } else {
            roots
                .iter()
                .find(|r| r.library_id == lib.id)
                .map(|r| PathBuf::from(&r.path))
        };
        Ok(Ok(selected_root))
    })
    .await;
    let selected_root = match lib_res {
        Ok(Ok(Ok(root))) => root,
        Ok(Ok(Err(msg))) => {
            return Some(rejected_refresh(msg, Some(library_id), root_id, first_rel));
        }
        Ok(Err(err)) => {
            tracing::warn!(library_id, error = %err, "library_refresh lookup failed; retrying");
            return None;
        }
        Err(_) => return None,
    };

    let mut targets = Vec::new();
    if !relative_paths.is_empty()
        && let Some(root_path) = selected_root.as_deref()
    {
        for rel in &relative_paths {
            let candidate = root_path.join(rel);
            if let Some(dir) = resolve_scan_target_dir(root_path, &candidate) {
                push_unique_dir(&mut targets, dir);
            }
        }
    }

    let (outcome, detail) = match state.scan_coordinator.enqueue(state, &library_id, targets) {
        Ok(_) => (PluginActionOutcome::Applied, None),
        Err(crate::scan_operations::ScanEnqueueError::Busy) => {
            tracing::debug!(library_id, "library_refresh scan queue busy; retrying");
            return None;
        }
        Err(err) => (
            PluginActionOutcome::Rejected,
            Some(format!("enqueue scan failed: {err:?}")),
        ),
    };
    Some(ActionDecision {
        outcome,
        detail,
        action_kind: "library_refresh",
        library_id: Some(library_id),
        root_id,
        relative_path: first_rel,
    })
}

async fn watch_plugin_action_stream(state: ApiState, plugin_id: String, sock: PathBuf) {
    let _ = drain_pending_actions(&state, &plugin_id).await;
    let Ok(mut body) = open_sse_stream(&sock, "/actions/stream").await else {
        return;
    };
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut overflow = false;
    while let Some(Ok(frame)) = body.frame().await {
        let Ok(data) = frame.into_data() else {
            continue;
        };
        for &byte in data.iter() {
            if byte == b'\n' {
                if !overflow && let Some(action) = parse_sse_action_line(&buf) {
                    process_single_action(&state, &plugin_id, &sock, action).await;
                }
                buf.clear();
                overflow = false;
            } else if !overflow {
                if buf.len() < MAX_SSE_LINE_BYTES {
                    buf.push(byte);
                } else {
                    overflow = true;
                }
            }
        }
    }
}

fn parse_sse_action_line(raw: &[u8]) -> Option<ProcessAction> {
    let line = std::str::from_utf8(raw).ok()?.trim_end_matches('\r');
    let json = line.strip_prefix("data:")?.trim();
    if json.is_empty() {
        return None;
    }
    serde_json::from_str::<ProcessAction>(json).ok()
}

/// Spawn a background supervisor loop maintaining SSE `/actions/stream` watchers
/// plus periodic `/actions/pending` reconciliation for all ready process plugins.
pub fn spawn_action_loop(state: ApiState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let notify = state.plugins().actions_notify().clone();
        let mut watchers: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
        loop {
            watchers.retain(|pid, handle| {
                if handle.is_finished() {
                    return false;
                }
                let still_ready = state.instance_writable()
                    && state
                        .plugins()
                        .process_supervisor()
                        .socket_path_if_ready(pid)
                        .is_some();
                if !still_ready {
                    handle.abort();
                    return false;
                }
                true
            });
            if state.instance_writable() {
                for pid in state.plugins().process_supervisor().running_plugin_ids() {
                    if let Some(sock) = state
                        .plugins()
                        .process_supervisor()
                        .socket_path_if_ready(&pid)
                        && !watchers.contains_key(&pid)
                    {
                        let st = state.clone();
                        let pid_w = pid.clone();
                        watchers.insert(
                            pid.clone(),
                            tokio::spawn(watch_plugin_action_stream(st, pid_w, sock)),
                        );
                    }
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
    sock: &Path,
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
