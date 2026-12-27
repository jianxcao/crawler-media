//! Per-action admission checks, non-blocking poll guard, and `Invocation` tracking.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::Duration;

use parking_lot::Mutex;
use plugin_host::Invocation;
use store::plugins::{PluginGrant, PluginLifecycle};

use super::super::supervisor::ReadyInstance;
use crate::http::store_wait::store_read;
use crate::management::ApiState;
use crate::plugins::in_flight::OwnedInFlightGuard;

static ACTIVE_POLLS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));
static IN_FLIGHT_ACTIONS: LazyLock<Mutex<HashSet<(String, String)>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

struct PollCursorState {
    spawn_id: u64,
    cursor: Option<String>,
}

static PLUGIN_POLL_CURSORS: LazyLock<Mutex<HashMap<String, PollCursorState>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) fn load_poll_cursor(plugin_id: &str, spawn_id: u64) -> Option<String> {
    let mut map = PLUGIN_POLL_CURSORS.lock();
    let state = map.get(plugin_id)?;
    if state.spawn_id == spawn_id {
        state.cursor.clone()
    } else {
        map.remove(plugin_id);
        None
    }
}

pub(super) fn store_poll_cursor(plugin_id: &str, spawn_id: u64, cursor: Option<String>) {
    let mut map = PLUGIN_POLL_CURSORS.lock();
    if let Some(cursor) = cursor {
        map.insert(
            plugin_id.to_string(),
            PollCursorState {
                spawn_id,
                cursor: Some(cursor),
            },
        );
    } else {
        map.remove(plugin_id);
    }
}

pub(super) fn clear_poll_cursor(plugin_id: &str) {
    PLUGIN_POLL_CURSORS.lock().remove(plugin_id);
}

pub(super) struct InFlightActionGuard {
    key: (String, String),
}

impl InFlightActionGuard {
    pub(super) fn try_acquire(plugin_id: &str, action_id: &str) -> Option<Self> {
        let key = (plugin_id.to_string(), action_id.to_string());
        let mut guard = IN_FLIGHT_ACTIONS.lock();
        if !guard.insert(key.clone()) {
            return None;
        }
        drop(guard);
        Some(Self { key })
    }
}

impl Drop for InFlightActionGuard {
    fn drop(&mut self) {
        IN_FLIGHT_ACTIONS.lock().remove(&self.key);
    }
}

/// Non-blocking RAII guard ensuring at most one pending-action poll runs per plugin
/// without ever holding a lock across `.await` or network IO.
pub(super) struct PollGuard {
    plugin_id: String,
}

impl PollGuard {
    pub(super) fn try_acquire(plugin_id: &str) -> Option<Self> {
        let mut guard = ACTIVE_POLLS.lock();
        if !guard.insert(plugin_id.to_string()) {
            return None;
        }
        drop(guard);
        Some(Self {
            plugin_id: plugin_id.to_string(),
        })
    }
}

impl Drop for PollGuard {
    fn drop(&mut self) {
        ACTIVE_POLLS.lock().remove(&self.plugin_id);
    }
}

#[derive(Debug)]
pub(super) enum ActionAdmission {
    Allowed(Vec<PluginGrant>),
    /// The plugin source is valid, but the target library is missing or no longer accepts work.
    TargetRemoved,
    Denied(&'static str),
    Retry,
}

/// Verify inside a short read snapshot that the plugin is still enabled on the exact
/// `generation` + `package_hash` published by `source`, and that the supervisor still
/// exposes the same `spawn_id`.
pub(super) async fn check_action_source_admitted(
    state: &ApiState,
    plugin_id: &str,
    source: &ReadyInstance,
    library_id: Option<&str>,
    load_grants: bool,
) -> ActionAdmission {
    if !state.instance_writable() {
        return ActionAdmission::Denied("instance is read-only");
    }
    let current = state
        .plugins()
        .process_supervisor()
        .ready_instance_if_ready(plugin_id);
    if current.as_ref().map(|inst| inst.spawn_id) != Some(source.spawn_id) {
        return ActionAdmission::Denied("process plugin instance replaced or stopped");
    }
    let pid = plugin_id.to_string();
    let expected_gen = source.generation;
    let expected_hash = source.package_hash.clone();
    let lib_chk = library_id.map(str::to_string);
    let dbs: &[store::Db] = if lib_chk.is_some() {
        &[store::Db::Library, store::Db::App]
    } else {
        &[store::Db::App]
    };
    let read = store_read(state, dbs, move |store| {
        let Some(plugin) = store.get_plugin(&pid)? else {
            return Ok::<_, store::StoreError>(ActionAdmission::Denied("plugin not installed"));
        };
        if plugin.lifecycle != PluginLifecycle::Enabled || !plugin.desired_enabled {
            return Ok(ActionAdmission::Denied("plugin is disabled or draining"));
        }
        if plugin.generation != expected_gen || plugin.package_hash != expected_hash {
            return Ok(ActionAdmission::Denied(
                "plugin generation or package changed",
            ));
        }
        if let Some(lid) = lib_chk.as_deref()
            && !store.library_accepts_work(lid)?
        {
            return Ok(ActionAdmission::TargetRemoved);
        }
        let grants = if load_grants {
            store.get_plugin_grants(&pid)?
        } else {
            Vec::new()
        };
        Ok(ActionAdmission::Allowed(grants))
    })
    .await;
    match read {
        Ok(Ok(admission)) => admission,
        Ok(Err(err)) => {
            tracing::warn!(plugin_id, error = %err, "action admission read failed; retrying");
            ActionAdmission::Retry
        }
        Err(_) => ActionAdmission::Retry,
    }
}

pub(super) fn enter_action_invocation(
    state: &ApiState,
    plugin_id: &str,
    source: &ReadyInstance,
    library_id: Option<String>,
) -> Option<(Invocation, OwnedInFlightGuard)> {
    let mut inv = Invocation::new(plugin_id.to_string(), Duration::from_secs(30));
    inv.generation = u64::try_from(source.generation).unwrap_or(1);
    inv.library_id = library_id;
    let guard = state
        .plugins()
        .in_flight()
        .try_enter_owned(plugin_id, source.generation, &inv)
        .ok()?;
    Some((inv, guard))
}

pub(super) async fn recheck_before_side_effect(
    state: &ApiState,
    plugin_id: &str,
    source: &ReadyInstance,
    inv: &Invocation,
    library_id: Option<&str>,
) -> bool {
    if inv.cancelled() {
        return false;
    }
    matches!(
        check_action_source_admitted(state, plugin_id, source, library_id, false).await,
        ActionAdmission::Allowed(_)
    ) && !inv.cancelled()
}
