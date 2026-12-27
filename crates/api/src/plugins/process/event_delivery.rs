//! JSON event envelope formatting and async UDS delivery for managed process plugins.

use std::path::Path;
use std::time::Duration;

use plugin_host::Invocation;
use plugin_package::PluginRuntime;
use store::plugin_events::ClaimedOutboxDelivery;
use store::plugins::PluginLifecycle;
use store::{Db, Store};

use super::lifecycle::parse_manifest;
use crate::plugins::PluginService;
use crate::plugins::events::extract_event_scope;
use crate::plugins::hooks_runtime::grant_covers_target_scope;

pub enum ProcessEventOutcome {
    Delivered,
    /// Plugin is enabled and currently `Starting`/`Backoff`; delivery was not attempted.
    WaitingForReady,
    Retry(String),
    Rejected(String),
}

pub(crate) enum PreparedProcessEvent {
    Send {
        generation: i64,
        library_id: Option<String>,
        body: Vec<u8>,
    },
    Immediate(ProcessEventOutcome),
}

/// Inspect `plugin_id` synchronously inside a single consistent `Library + App`
/// read snapshot without holding locks across IO. Returns `None` for WASM or missing plugins.
pub(crate) fn prepare_process_plugin_event(
    store: &Store,
    plugin_id: &str,
    item: &ClaimedOutboxDelivery,
) -> Option<PreparedProcessEvent> {
    let snap = store.with_read_snapshot(&[Db::Library, Db::App], Duration::from_secs(1), || {
        prepare_inner(store, plugin_id, item)
    });
    match snap {
        Ok(res) => res,
        Err(err) => {
            // Never downgrade a snapshot/store read failure into a rootless `Send`.
            Some(PreparedProcessEvent::Immediate(ProcessEventOutcome::Retry(
                err.to_string(),
            )))
        }
    }
}

fn prepare_inner(
    store: &Store,
    plugin_id: &str,
    item: &ClaimedOutboxDelivery,
) -> Option<PreparedProcessEvent> {
    let plugin = match store.get_plugin(plugin_id) {
        Ok(Some(p)) => p,
        Ok(None) => return None,
        Err(e) => {
            return Some(PreparedProcessEvent::Immediate(ProcessEventOutcome::Retry(
                e.to_string(),
            )));
        }
    };
    let version = match store.get_plugin_version(plugin_id, &plugin.package_hash) {
        Ok(Some(v)) => v,
        Ok(None) => return None,
        Err(e) => {
            return Some(PreparedProcessEvent::Immediate(ProcessEventOutcome::Retry(
                e.to_string(),
            )));
        }
    };
    let manifest = parse_manifest(&version).ok()?;
    if manifest.runtime != PluginRuntime::Process {
        return None;
    }
    if plugin.lifecycle != PluginLifecycle::Enabled || !plugin.desired_enabled {
        return Some(PreparedProcessEvent::Immediate(
            ProcessEventOutcome::Rejected("plugin is disabled".into()),
        ));
    }
    let (site_id, library_id, subscribe_id) = extract_event_scope(&item.event);
    if let Some(lid) = library_id.as_deref() {
        match store.library_accepts_work(lid) {
            Ok(true) => {}
            Ok(false) => {
                return Some(PreparedProcessEvent::Immediate(
                    ProcessEventOutcome::Rejected("target library is not accepting work".into()),
                ));
            }
            Err(e) => {
                return Some(PreparedProcessEvent::Immediate(ProcessEventOutcome::Retry(
                    e.to_string(),
                )));
            }
        }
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
    let allowed = grants.iter().any(|g| {
        g.capability == event_cap
            && grant_covers_target_scope(
                &g.scope,
                site_id.as_deref(),
                library_id.as_deref(),
                subscribe_id.as_deref(),
            )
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

    if item.event.event_kind == "transfer.completed"
        && let Err(err) = enrich_transfer_completed(store, &grants, &mut envelope)
    {
        return Some(PreparedProcessEvent::Immediate(ProcessEventOutcome::Retry(
            err,
        )));
    }

    match serde_json::to_vec(&serde_json::Value::Object(envelope)) {
        Ok(body) => Some(PreparedProcessEvent::Send {
            generation: plugin.generation,
            library_id,
            body,
        }),
        Err(e) => Some(PreparedProcessEvent::Immediate(
            ProcessEventOutcome::Rejected(e.to_string()),
        )),
    }
}

fn enrich_transfer_completed(
    store: &Store,
    grants: &[store::plugins::PluginGrant],
    envelope: &mut serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    // Never leak host absolute paths unless the recipient holds scoped `library:read`.
    envelope.remove("local_path");
    let Some(lib_id) = envelope
        .get("library_id")
        .and_then(|v| v.as_str())
        .map(str::to_string)
    else {
        return Ok(());
    };
    let rel_path = envelope
        .get("relative_path")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let can_read_lib = grants.iter().any(|g| {
        g.capability == "library:read"
            && grant_covers_target_scope(&g.scope, None, Some(&lib_id), None)
    });
    let all_roots = store.list_library_roots().map_err(|e| e.to_string())?;
    let lib_roots: Vec<_> = all_roots
        .into_iter()
        .filter(|r| r.enabled && r.library_id == lib_id)
        .collect();
    if lib_roots.is_empty() {
        return Ok(());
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
    Ok(())
}

async fn wait_until_cancelled(inv: &Invocation) {
    while !inv.cancelled() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Async delivery entrypoint for process plugins (no `Handle::block_on`).
pub(crate) async fn send_prepared_process_event(
    store: &Store,
    plugins: &PluginService,
    plugin_id: &str,
    generation: i64,
    library_id: Option<String>,
    body: &[u8],
) -> ProcessEventOutcome {
    let supervisor = plugins.process_supervisor();
    let instance = match supervisor.delivery_state(plugin_id) {
        super::supervisor::DeliveryState::Ready(inst) => inst,
        super::supervisor::DeliveryState::Waiting => {
            return ProcessEventOutcome::WaitingForReady;
        }
        super::supervisor::DeliveryState::Unavailable(reason) => {
            return ProcessEventOutcome::Retry(format!(
                "process plugin `{plugin_id}` is not ready: {reason}"
            ));
        }
    };
    if instance.generation != generation {
        return ProcessEventOutcome::Retry(format!(
            "process plugin `{plugin_id}` generation changed before send"
        ));
    }
    let mut inv = Invocation::new(plugin_id.to_string(), Duration::from_secs(10));
    inv.generation = u64::try_from(generation).unwrap_or(1);
    inv.library_id = library_id.clone();
    let _guard = match plugins
        .in_flight()
        .try_enter_owned(plugin_id, generation, &inv)
    {
        Ok(guard) => guard,
        Err(plugin_api::Failure::Cancelled) => {
            return ProcessEventOutcome::Rejected("target library was cancelled".into());
        }
        Err(_) => {
            return ProcessEventOutcome::Retry(format!(
                "process plugin `{plugin_id}` dispatch closed"
            ));
        }
    };
    let send_res = tokio::select! {
        res = supervisor.push_event_to_instance(plugin_id, &instance, body) => res,
        _ = wait_until_cancelled(&inv) => {
            return if library_id.is_some() {
                ProcessEventOutcome::Rejected("target library cancelled during delivery".into())
            } else {
                ProcessEventOutcome::Retry("plugin dispatch cancelled during delivery".into())
            };
        }
    };
    match send_res {
        Ok(()) => {
            if inv.cancelled() {
                return if library_id.is_some() {
                    ProcessEventOutcome::Rejected("target library cancelled after delivery".into())
                } else {
                    ProcessEventOutcome::Retry("plugin dispatch cancelled after delivery".into())
                };
            }
            if let Some(lid) = library_id.as_deref()
                && matches!(store.library_accepts_work(lid), Ok(false))
            {
                return ProcessEventOutcome::Rejected(
                    "target library no longer accepting work".into(),
                );
            }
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
    let prep_store = store.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        prepare_process_plugin_event(&prep_store, &pid, &item_c)
    })
    .await
    .ok()??;
    match prepared {
        PreparedProcessEvent::Send {
            generation,
            library_id,
            body,
        } => Some(
            send_prepared_process_event(&store, plugins, plugin_id, generation, library_id, &body)
                .await,
        ),
        PreparedProcessEvent::Immediate(outcome) => Some(outcome),
    }
}
