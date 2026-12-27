//! SSE + pull-based action consumer for managed process plugins (`/actions/{stream,pending,id/ack}`).

use std::collections::HashMap;
use std::str::FromStr;
use std::time::Duration;

use axum::http::Method;
use domain::{FileVersion, LedgerId, LibraryId};
use http_body_util::BodyExt;
use plugin_host::Invocation;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use store::plugins::{PluginActionOutcome, PluginGrant, RecordPluginActionReceipt};

mod ack;
mod admission;
mod refresh_targets;
use ack::ack_saved;
use admission::{
    ActionAdmission, InFlightActionGuard, PollGuard, check_action_source_admitted,
    clear_poll_cursor, enter_action_invocation, load_poll_cursor, recheck_before_side_effect,
    store_poll_cursor,
};
use refresh_targets::{execute_explicit_library_refresh, execute_path_based_refresh};

use super::supervisor::ReadyInstance;
use super::uds_client::{open_sse_stream, send_json_request};
use crate::http::store_wait::{store_read, store_write};
use crate::management::ApiState;
use crate::plugins::hooks_runtime::grant_covers_target_scope;
use crate::strm_transition::{
    ReplaceWithStrmError, ReplaceWithStrmOutcome, ReplaceWithStrmRequest, replace_with_strm,
};

const ACTION_POLL_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_SSE_LINE_BYTES: usize = 64 * 1024;
const PENDING_PAGE_LIMIT: usize = 50;
const MAX_PAGES_PER_POLL: usize = 2;

#[derive(Debug, Deserialize)]
struct PendingActionsEnvelope {
    items: Vec<ProcessAction>,
    #[serde(default)]
    next_cursor: Option<String>,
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
        #[serde(default)]
        file_id: Option<String>,
        #[serde(default)]
        file_revision: Option<i64>,
        #[serde(default)]
        source_version: Option<String>,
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

struct ActionDecision {
    outcome: PluginActionOutcome,
    detail: Option<String>,
    action_kind: &'static str,
    library_id: Option<String>,
    root_id: Option<String>,
    relative_path: Option<String>,
}

fn pending_actions_uri(cursor: Option<&str>) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("limit", &PENDING_PAGE_LIMIT.to_string());
    if let Some(cursor) = cursor {
        query.append_pair("cursor", cursor);
    }
    format!("/actions/pending?{}", query.finish())
}

/// Poll pending actions from a ready process plugin and execute authorized ones idempotently.
///
/// Advances up to two cursor-paginated pages per round (limit 50) so blocked actions
/// at the head of the queue cannot starve ready items behind them.
pub async fn drain_pending_actions(state: &ApiState, plugin_id: &str) -> Result<usize, String> {
    let Some(_poll_guard) = PollGuard::try_acquire(plugin_id) else {
        return Ok(0);
    };
    let Some(source) = state
        .plugins
        .process_supervisor()
        .ready_instance_if_ready(plugin_id)
    else {
        clear_poll_cursor(plugin_id);
        return Ok(0);
    };
    let mut cursor = load_poll_cursor(plugin_id, source.spawn_id);
    let mut processed = 0usize;
    for _ in 0..MAX_PAGES_PER_POLL {
        if !matches!(
            check_action_source_admitted(state, plugin_id, &source, None, false).await,
            ActionAdmission::Allowed(_)
        ) {
            break;
        }
        let uri = pending_actions_uri(cursor.as_deref());
        let (status, body) = send_json_request(
            &source.socket_path,
            Method::GET,
            &uri,
            None,
            ACTION_POLL_TIMEOUT,
        )
        .await
        .map_err(|e| e.to_string())?;
        if !status.is_success() {
            if matches!(status.as_u16(), 400 | 422) {
                clear_poll_cursor(plugin_id);
            }
            return Err(format!(
                "GET /actions/pending returned HTTP {}",
                status.as_u16()
            ));
        }
        let pending: PendingActionsEnvelope = serde_json::from_slice(&body)
            .map_err(|e| format!("invalid pending actions JSON: {e}"))?;
        let mut aborted = false;
        for action in pending.items {
            if !process_single_action(state, plugin_id, &source, action).await {
                aborted = true;
                break;
            }
            processed += 1;
        }
        if aborted {
            break;
        }
        let next_cursor = pending.next_cursor;
        if next_cursor.is_some() && next_cursor == cursor {
            tracing::warn!(
                plugin_id,
                cursor = ?cursor,
                "process plugin /actions/pending returned stalled cursor; resetting"
            );
            clear_poll_cursor(plugin_id);
            break;
        }
        cursor = next_cursor;
        store_poll_cursor(plugin_id, source.spawn_id, cursor.clone());
        if cursor.is_none() {
            break;
        }
    }
    Ok(processed)
}

async fn process_single_action(
    state: &ApiState,
    plugin_id: &str,
    source: &ReadyInstance,
    action: ProcessAction,
) -> bool {
    let action_id = action.action_id().to_string();
    let action_lib = match &action {
        ProcessAction::ReplaceWithStrm { library_id, .. } => Some(library_id.clone()),
        ProcessAction::LibraryRefresh { library_id, .. } => library_id.clone(),
    };
    let Some(_in_flight) = InFlightActionGuard::try_acquire(plugin_id, &action_id) else {
        tracing::debug!(
            plugin_id,
            action_id,
            "action already in flight; skipping duplicate delivery"
        );
        return true;
    };
    let grants =
        match check_action_source_admitted(state, plugin_id, source, action_lib.as_deref(), true)
            .await
        {
            ActionAdmission::Allowed(grants) => grants,
            ActionAdmission::Denied(reason) => {
                tracing::debug!(plugin_id, action_id, reason, "stopping action processing");
                return false;
            }
            ActionAdmission::Retry => return true,
        };
    let pid = plugin_id.to_string();
    let aid = action_id.clone();
    let existing = match store_read(state, &[store::Db::App], move |store| {
        store.get_action_receipt(&pid, &aid)
    })
    .await
    {
        Ok(Ok(existing)) => existing,
        Ok(Err(err)) => {
            tracing::warn!(plugin_id, action_id, error = %err, "action receipt read failed; will retry");
            return true;
        }
        Err(_) => {
            tracing::debug!(plugin_id, action_id, "action receipt read busy; will retry");
            return true;
        }
    };
    if let Some(receipt) = existing {
        if let Err(error) = ack_saved(
            state.plugins().process_supervisor(),
            plugin_id,
            source,
            receipt,
        )
        .await
        {
            tracing::warn!(plugin_id, action_id, %error, "action ack replay pending");
        }
        return true;
    }

    let Some((inv, _inv_guard)) = enter_action_invocation(state, plugin_id, source, action_lib)
    else {
        tracing::debug!(
            plugin_id,
            action_id,
            "action invocation rejected (draining or library cancelled)"
        );
        return false;
    };
    let Some(decision) = execute_action(state, plugin_id, source, &inv, &grants, action).await
    else {
        return true;
    };
    if !recheck_before_side_effect(state, plugin_id, source, &inv, None).await {
        return false;
    }

    let created_at = store::unix_now_ms().unwrap_or(0);
    let rec_input = RecordPluginActionReceipt {
        plugin_id: plugin_id.to_string(),
        action_id: action_id.clone(),
        action_kind: decision.action_kind.to_string(),
        library_id: decision.library_id,
        root_id: decision.root_id,
        relative_path: decision.relative_path,
        outcome: decision.outcome,
        detail: decision.detail,
        created_at,
    };
    let saved = match store_write(state, move |store| store.record_action_receipt(&rec_input)).await
    {
        Ok(Ok(saved)) => saved,
        Ok(Err(error)) => {
            tracing::warn!(plugin_id, action_id, %error, "action receipt write failed");
            return true;
        }
        Err(response) => {
            tracing::warn!(plugin_id, action_id, status = %response.status(), "action receipt busy");
            return true;
        }
    };
    if let Err(error) = ack_saved(
        state.plugins().process_supervisor(),
        plugin_id,
        source,
        saved,
    )
    .await
    {
        tracing::warn!(plugin_id, action_id, %error, "action ack pending");
    }
    true
}

fn has_scoped_command_grant(grants: &[PluginGrant], capability: &str, library_id: &str) -> bool {
    grants.iter().any(|g| {
        g.capability == capability
            && grant_covers_target_scope(&g.scope, None, Some(library_id), None)
    })
}

async fn execute_action(
    state: &ApiState,
    plugin_id: &str,
    source: &ReadyInstance,
    inv: &Invocation,
    grants: &[PluginGrant],
    action: ProcessAction,
) -> Option<ActionDecision> {
    match action {
        ProcessAction::ReplaceWithStrm {
            action_id,
            library_id,
            root_id,
            file_id,
            file_revision,
            source_version,
            relative_path,
            strm_url,
            delete_local,
            expected_size_bytes,
        } => {
            execute_replace_with_strm(
                state,
                plugin_id,
                source,
                inv,
                grants,
                &action_id,
                library_id,
                root_id,
                file_id,
                file_revision,
                source_version,
                relative_path,
                strm_url,
                delete_local,
                expected_size_bytes,
            )
            .await
        }
        ProcessAction::LibraryRefresh {
            action_id,
            library_id,
            root_id,
            relative_paths,
            paths,
        } => {
            execute_library_refresh(
                state,
                plugin_id,
                source,
                inv,
                &action_id,
                grants,
                library_id,
                root_id,
                relative_paths,
                paths,
            )
            .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_replace_with_strm(
    state: &ApiState,
    plugin_id: &str,
    source: &ReadyInstance,
    inv: &Invocation,
    grants: &[PluginGrant],
    action_id: &str,
    library_id: String,
    root_id: Option<String>,
    file_id: Option<String>,
    file_revision: Option<i64>,
    source_version: Option<String>,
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
    let (Some(raw_file_id), Some(revision), Some(src_ver)) =
        (file_id, file_revision, source_version)
    else {
        return Some(ActionDecision {
            outcome: PluginActionOutcome::Rejected,
            detail: Some(
                "replace_with_strm requires file_id, file_revision, and source_version".into(),
            ),
            action_kind: "replace_with_strm",
            library_id: Some(library_id),
            root_id,
            relative_path: Some(relative_path),
        });
    };
    let Ok(expected_file_id) = LedgerId::from_str(raw_file_id.trim()) else {
        return Some(ActionDecision {
            outcome: PluginActionOutcome::Rejected,
            detail: Some("invalid file_id".into()),
            action_kind: "replace_with_strm",
            library_id: Some(library_id),
            root_id,
            relative_path: Some(relative_path),
        });
    };
    if revision <= 0 || src_ver.trim().is_empty() {
        return Some(ActionDecision {
            outcome: PluginActionOutcome::Rejected,
            detail: Some("invalid file_revision or source_version".into()),
            action_kind: "replace_with_strm",
            library_id: Some(library_id),
            root_id,
            relative_path: Some(relative_path),
        });
    }
    if !recheck_before_side_effect(state, plugin_id, source, inv, Some(&library_id)).await {
        return None;
    }
    let (outcome, detail) = match replace_with_strm(
        state,
        ReplaceWithStrmRequest {
            library_id: lib,
            root_id: root_id.clone(),
            relative_path: relative_path.clone(),
            expected_file_id,
            expected_version: FileVersion {
                revision,
                source_version: src_ver,
            },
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

fn hash_opt_str(hasher: &mut Sha256, value: Option<&str>) {
    match value {
        Some(v) => {
            hasher.update([1u8]);
            hasher.update((v.len() as u64).to_be_bytes());
            hasher.update(v.as_bytes());
        }
        None => hasher.update([0u8]),
    }
}

fn hash_sorted_unique(hasher: &mut Sha256, values: &[String]) {
    let mut sorted = values.to_vec();
    sorted.sort();
    sorted.dedup();
    hasher.update((sorted.len() as u64).to_be_bytes());
    for item in &sorted {
        hasher.update((item.len() as u64).to_be_bytes());
        hasher.update(item.as_bytes());
    }
}

pub(super) fn refresh_request_digest(
    library_id: Option<&str>,
    root_id: Option<&str>,
    relative_paths: &[String],
    paths: &[String],
) -> String {
    let mut hasher = Sha256::new();
    let mode = if library_id.is_some() {
        b"explicit" as &[u8]
    } else {
        b"paths" as &[u8]
    };
    hasher.update((mode.len() as u64).to_be_bytes());
    hasher.update(mode);
    hash_opt_str(&mut hasher, library_id);
    hash_opt_str(&mut hasher, root_id);
    hash_sorted_unique(&mut hasher, relative_paths);
    hash_sorted_unique(&mut hasher, paths);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn execute_library_refresh(
    state: &ApiState,
    plugin_id: &str,
    source: &ReadyInstance,
    inv: &Invocation,
    action_id: &str,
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
    if lib_trimmed.is_some() && !paths.is_empty() {
        return Some(rejected_refresh(
            "library_refresh cannot specify both library_id and paths",
            lib_trimmed,
            root_id,
            None,
        ));
    }
    if lib_trimmed.is_none() && (root_id.is_some() || !relative_paths.is_empty()) {
        return Some(rejected_refresh(
            "library_refresh root_id and relative_paths require library_id",
            None,
            root_id,
            relative_paths.first().cloned(),
        ));
    }
    let request_digest = refresh_request_digest(
        lib_trimmed.as_deref(),
        root_id.as_deref(),
        &relative_paths,
        &paths,
    );
    let pid_chk = plugin_id.to_string();
    let aid_chk = action_id.to_string();
    let prior = match store_read(state, &[store::Db::Library], move |store| {
        store.get_plugin_refresh_action(&pid_chk, &aid_chk)
    })
    .await
    {
        Ok(Ok(rec)) => rec,
        Ok(Err(err)) => {
            tracing::warn!(plugin_id, action_id, error = %err, "library_refresh action replay read failed; retrying");
            return None;
        }
        Err(_) => {
            tracing::debug!(
                plugin_id,
                action_id,
                "library_refresh action replay read busy; retrying"
            );
            return None;
        }
    };
    if let Some(rec) = prior {
        let first_path = relative_paths
            .first()
            .cloned()
            .or_else(|| paths.first().cloned());
        if rec.request_digest == request_digest {
            return Some(ActionDecision {
                outcome: PluginActionOutcome::Applied,
                detail: rec.detail,
                action_kind: "library_refresh",
                library_id: rec.primary_library_id,
                root_id,
                relative_path: first_path,
            });
        }
        return Some(rejected_refresh(
            "conflicting library_refresh replay targets",
            rec.primary_library_id,
            root_id,
            first_path,
        ));
    }
    match lib_trimmed {
        None if !paths.is_empty() => {
            execute_path_based_refresh(
                state,
                plugin_id,
                source,
                inv,
                action_id,
                &request_digest,
                grants,
                paths,
            )
            .await
        }
        None => Some(rejected_refresh(
            "library_refresh requires library_id or paths",
            None,
            root_id,
            None,
        )),
        Some(lib_id) => {
            execute_explicit_library_refresh(
                state,
                plugin_id,
                source,
                inv,
                action_id,
                &request_digest,
                grants,
                lib_id,
                root_id,
                relative_paths,
            )
            .await
        }
    }
}

async fn watch_plugin_action_stream(state: ApiState, plugin_id: String, source: ReadyInstance) {
    let _ = drain_pending_actions(&state, &plugin_id).await;
    let Ok(mut body) = open_sse_stream(&source.socket_path, "/actions/stream").await else {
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
                if !overflow
                    && let Some(action) = parse_sse_action_line(&buf)
                    && !process_single_action(&state, &plugin_id, &source, action).await
                {
                    return;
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
                let mut resync_roots = false;
                for pid in state.plugins().process_supervisor().running_plugin_ids() {
                    if let Some(source) = state
                        .plugins()
                        .process_supervisor()
                        .ready_instance_if_ready(&pid)
                    {
                        if state.plugins().process_supervisor().take_roots_dirty(&pid) {
                            resync_roots = true;
                        }
                        if !watchers.contains_key(&pid) {
                            let st = state.clone();
                            let pid_w = pid.clone();
                            watchers.insert(
                                pid.clone(),
                                tokio::spawn(watch_plugin_action_stream(st, pid_w, source)),
                            );
                        }
                    }
                    if let Err(err) = drain_pending_actions(&state, &pid).await {
                        tracing::debug!(plugin_id = %pid, error = %err, "action poll skipped");
                    }
                }
                if resync_roots {
                    super::lifecycle::notify_process_plugins_libraries_updated(&state).await;
                }
            }
            tokio::select! {
                _ = notify.notified() => {},
                _ = tokio::time::sleep(Duration::from_secs(10)) => {},
            }
        }
    })
}
