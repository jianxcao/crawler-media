//! JSON event envelope formatting and async UDS delivery for managed process plugins.

use std::path::Path;

use plugin_package::PluginRuntime;
use store::Store;
use store::plugin_events::ClaimedOutboxDelivery;
use store::plugins::PluginLifecycle;

use super::lifecycle::parse_manifest;
use crate::plugins::PluginService;
use crate::plugins::hooks_runtime::grant_covers_target_scope;

pub enum ProcessEventOutcome {
    Delivered,
    Retry(String),
    Rejected(String),
}

pub(crate) enum PreparedProcessEvent {
    Send(Vec<u8>),
    Immediate(ProcessEventOutcome),
}

/// Inspect `plugin_id` synchronously without holding locks across IO.
/// Returns `None` for WASM plugins (or missing plugins).
pub(crate) fn prepare_process_plugin_event(
    store: &Store,
    plugin_id: &str,
    item: &ClaimedOutboxDelivery,
) -> Option<PreparedProcessEvent> {
    let plugin = store.get_plugin(plugin_id).ok()??;
    let version = store
        .get_plugin_version(plugin_id, &plugin.package_hash)
        .ok()??;
    let manifest = parse_manifest(&version).ok()?;
    if manifest.runtime != PluginRuntime::Process {
        return None;
    }
    if plugin.lifecycle != PluginLifecycle::Enabled || !plugin.desired_enabled {
        return Some(PreparedProcessEvent::Immediate(
            ProcessEventOutcome::Rejected("plugin is disabled".into()),
        ));
    }
    let grants = match store.get_plugin_grants(plugin_id) {
        Ok(g) => g,
        Err(e) => {
            return Some(PreparedProcessEvent::Immediate(ProcessEventOutcome::Retry(
                e.to_string(),
            )));
        }
    };
    let event_cap = format!("events:{}", item.event.event_kind);
    let site_id = item.event.site_id.as_deref();
    let library_id = item.event.library_id.as_deref();
    let subscribe_id = item.event.subscribe_id.as_deref();
    let allowed = grants.iter().any(|g| {
        g.capability == event_cap
            && grant_covers_target_scope(&g.scope, site_id, library_id, subscribe_id)
    });
    if !allowed {
        return Some(PreparedProcessEvent::Immediate(
            ProcessEventOutcome::Rejected(format!("missing scoped `{event_cap}` grant")),
        ));
    }

    let mut envelope = match serde_json::from_str::<serde_json::Value>(&item.event.payload_json) {
        Ok(serde_json::Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    envelope.insert(
        "event_kind".into(),
        serde_json::Value::String(item.event.event_kind.clone()),
    );
    envelope.insert(
        "event_id".into(),
        serde_json::Value::String(item.event.event_id.clone()),
    );
    envelope.insert(
        "schema_version".into(),
        serde_json::Value::Number(item.event.schema_version.max(1).into()),
    );
    envelope.insert(
        "occurred_at".into(),
        serde_json::Value::Number(item.event.occurred_at.max(0).into()),
    );

    if item.event.event_kind == "transfer.completed" {
        enrich_transfer_completed(store, &grants, &mut envelope);
    }

    match serde_json::to_vec(&serde_json::Value::Object(envelope)) {
        Ok(body) => Some(PreparedProcessEvent::Send(body)),
        Err(e) => Some(PreparedProcessEvent::Immediate(
            ProcessEventOutcome::Rejected(e.to_string()),
        )),
    }
}

fn enrich_transfer_completed(
    store: &Store,
    grants: &[store::plugins::PluginGrant],
    envelope: &mut serde_json::Map<String, serde_json::Value>,
) {
    // Never leak host absolute paths unless the recipient holds scoped `library:read`.
    envelope.remove("local_path");
    let Some(lib_id) = envelope.get("library_id").and_then(|v| v.as_str()) else {
        return;
    };
    let lib_id = lib_id.to_string();
    let rel_path = envelope
        .get("relative_path")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let can_read_lib = grants.iter().any(|g| {
        g.capability == "library:read"
            && grant_covers_target_scope(&g.scope, None, Some(&lib_id), None)
    });
    let Ok(all_roots) = store.list_library_roots() else {
        return;
    };
    let lib_roots: Vec<_> = all_roots
        .into_iter()
        .filter(|r| r.enabled && r.library_id == lib_id)
        .collect();
    if lib_roots.is_empty() {
        return;
    }
    let requested_root_id = envelope
        .get("root_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let matched = match requested_root_id {
        Some(rid) => lib_roots.iter().find(|r| r.id == rid),
        None => (lib_roots.len() == 1).then(|| &lib_roots[0]),
    };
    if let Some(root) = matched {
        envelope.insert("root_id".into(), serde_json::Value::String(root.id.clone()));
        if can_read_lib
            && let Some(rel) = rel_path.as_deref()
            && !rel.is_empty()
            && !Path::new(rel).is_absolute()
        {
            envelope.insert(
                "local_path".into(),
                serde_json::Value::String(root.path.join(rel).to_string_lossy().into_owned()),
            );
        }
    }
}

/// Async delivery entrypoint for process plugins (no `Handle::block_on`).
pub(crate) async fn send_prepared_process_event(
    plugins: &PluginService,
    plugin_id: &str,
    body: &[u8],
) -> ProcessEventOutcome {
    match plugins
        .process_supervisor()
        .push_event(plugin_id, body)
        .await
    {
        Ok(()) => {
            plugins.wake_actions();
            ProcessEventOutcome::Delivered
        }
        Err(err) => ProcessEventOutcome::Retry(err.to_string()),
    }
}

/// Async test seam delivering one claimed outbox item to a process plugin.
#[doc(hidden)]
pub async fn deliver_to_process_plugin_for_test(
    store: std::sync::Arc<Store>,
    plugins: &PluginService,
    plugin_id: &str,
    item: &ClaimedOutboxDelivery,
) -> Option<ProcessEventOutcome> {
    let pid = plugin_id.to_string();
    let item_c = item.clone();
    let prepared =
        tokio::task::spawn_blocking(move || prepare_process_plugin_event(&store, &pid, &item_c))
            .await
            .ok()??;
    match prepared {
        PreparedProcessEvent::Send(body) => {
            Some(send_prepared_process_event(plugins, plugin_id, &body).await)
        }
        PreparedProcessEvent::Immediate(outcome) => Some(outcome),
    }
}
