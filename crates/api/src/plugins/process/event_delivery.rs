//! JSON event envelope formatting and UDS delivery for managed process plugins.

use plugin_package::PluginRuntime;
use store::Store;
use store::plugin_events::ClaimedOutboxDelivery;
use store::plugins::PluginLifecycle;

use super::lifecycle::parse_manifest;
use crate::plugins::PluginService;

pub enum ProcessEventOutcome {
    Delivered,
    Retry(String),
    Rejected(String),
}

/// Attempt to deliver `item` over UDS if `plugin_id` is a `runtime = "process"` plugin.
/// Returns `None` for WASM plugins (or missing plugins).
pub fn try_deliver_to_process_plugin(
    store: &Store,
    plugins: &PluginService,
    plugin_id: &str,
    item: &ClaimedOutboxDelivery,
) -> Option<ProcessEventOutcome> {
    let plugin = store.get_plugin(plugin_id).ok()??;
    let version = store
        .get_plugin_version(plugin_id, &plugin.package_hash)
        .ok()??;
    let manifest = parse_manifest(&version).ok()?;
    if manifest.runtime != PluginRuntime::Process {
        return None;
    }
    if plugin.lifecycle != PluginLifecycle::Enabled || !plugin.desired_enabled {
        return Some(ProcessEventOutcome::Rejected("plugin is disabled".into()));
    }
    let event_cap = format!("events:{}", item.event.event_kind);
    let grants = match store.get_plugin_grants(plugin_id) {
        Ok(g) => g,
        Err(e) => return Some(ProcessEventOutcome::Retry(e.to_string())),
    };
    if !grants.iter().any(|g| g.capability == event_cap) {
        return Some(ProcessEventOutcome::Rejected(format!(
            "missing `{event_cap}` grant"
        )));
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
    let body = match serde_json::to_vec(&serde_json::Value::Object(envelope)) {
        Ok(b) => b,
        Err(e) => return Some(ProcessEventOutcome::Rejected(e.to_string())),
    };
    let handle = match tokio::runtime::Handle::try_current() {
        Ok(h) => h,
        Err(e) => return Some(ProcessEventOutcome::Retry(e.to_string())),
    };
    let res = handle.block_on(plugins.process_supervisor().push_event(plugin_id, &body));
    match res {
        Ok(()) => {
            plugins.wake_actions();
            Some(ProcessEventOutcome::Delivered)
        }
        Err(err) => Some(ProcessEventOutcome::Retry(err.to_string())),
    }
}
