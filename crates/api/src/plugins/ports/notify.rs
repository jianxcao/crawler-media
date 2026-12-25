//! `HostPorts::notify_emit_event` implementation backed by committed `plugin_outbox` records.

use std::sync::atomic::Ordering;

use plugin_api::{ApiError, ErrorCode, GuestRole};

use super::{StoreHostPorts, api_err, map_store_error, parse_site_scope_id};
use crate::plugins::effect::PluginInvocationRole;

const MAX_NOTIFY_CHANNELS: usize = 32;
const MAX_EMITS_PER_INVOCATION: usize = 1;

fn validate_notify_invocation_guards(inv: &plugin_host::Invocation) -> Result<(), ApiError> {
    if inv.role != GuestRole::Notify {
        return Err(api_err(
            ErrorCode::WrongContext,
            "notify.emit-event is restricted to notify hook contexts",
        ));
    }
    if inv.cancelled() {
        return Err(api_err(ErrorCode::Cancelled, "plugin invocation cancelled"));
    }
    if inv.expired() {
        return Err(api_err(
            ErrorCode::DeadlineExceeded,
            "plugin invocation deadline expired",
        ));
    }
    Ok(())
}

fn parse_notify_channels(
    channel_ids: &[String],
) -> Result<Vec<domain::NotificationChannelId>, ApiError> {
    let mut parsed_channels = Vec::with_capacity(channel_ids.len());
    for raw in channel_ids {
        let cid = raw
            .parse::<domain::NotificationChannelId>()
            .map_err(|_| api_err(ErrorCode::InvalidArgument, "invalid channel id"))?;
        parsed_channels.push(cid);
    }
    Ok(parsed_channels)
}

fn load_and_authorize_outbox_event(
    store: &store::Store,
    authority: &store::plugins::PluginStateAuthority,
    plugin_id: &str,
    delivered_event_id: Option<&str>,
    trimmed_id: &str,
) -> Result<store::plugin_events::OutboxEventRecord, ApiError> {
    let mut found = None;
    for db in crate::plugins::events::OUTBOX_DBS {
        if let Some(rec) = store
            .get_outbox_event(db, trimmed_id)
            .map_err(map_store_error)?
        {
            found = Some((db, rec));
            break;
        }
    }
    let Some((db, outbox)) = found else {
        return Err(api_err(ErrorCode::NotFound, "outbox event not found"));
    };
    if delivered_event_id.is_none()
        && store
            .get_delivery_receipt(db, trimmed_id, plugin_id)
            .map_err(map_store_error)?
            .is_none()
    {
        return Err(api_err(
            ErrorCode::PermissionDenied,
            "plugin has no delivery receipt for this outbox event",
        ));
    }
    if let Some(bound_site) = authority.site_id() {
        let (event_site, _, _) = crate::plugins::events::extract_event_scope(&outbox);
        if event_site.as_deref().and_then(parse_site_scope_id) != Some(bound_site) {
            return Err(api_err(
                ErrorCode::PermissionDenied,
                "outbox event site does not match site-scoped plugin authority",
            ));
        }
    }
    if !crate::plugins::events::plugin_holds_dual_event_grants_for_event(store, plugin_id, &outbox)
        .map_err(map_store_error)?
    {
        return Err(api_err(
            ErrorCode::PermissionDenied,
            "plugin lacks scoped grants for this outbox event",
        ));
    }
    Ok(outbox)
}

fn publish_notify_outbox_event(
    hub: &crate::notifications::NotificationHub,
    plugin_id: &str,
    outbox: &store::plugin_events::OutboxEventRecord,
    parsed_channels: &[domain::NotificationChannelId],
) -> String {
    // Fixed safe host template: NEVER include raw `outbox.payload_json`.
    let dedupe_key = format!("plugin:{plugin_id}:outbox:{}", outbox.event_id);
    let msg = crate::notifications::events::plugin_alert_deduped(
        plugin_id,
        &format!("plugin.event.{}", outbox.event_kind),
        format!("插件事件通知：{}", outbox.event_kind),
        format!(
            "来源插件：{plugin_id}\n实体类型：{}\n实体标识：{}\n事件编号：{}",
            outbox.entity_type, outbox.entity_id, outbox.event_id
        ),
        dedupe_key,
    );
    let delivery_event_id = msg.event_id.clone();
    if parsed_channels.is_empty() {
        hub.publish(msg);
    } else {
        hub.publish_to_channels(msg, parsed_channels);
    }
    delivery_event_id
}

pub(super) fn notify_emit_event(
    ports: &StoreHostPorts,
    inv: &plugin_host::Invocation,
    event_id: &str,
    channel_ids: &[String],
) -> Result<String, ApiError> {
    validate_notify_invocation_guards(inv)?;
    let entry = ports.lookup_entry(inv)?;
    let ctx = entry.ctx;
    if ctx.role != PluginInvocationRole::Notify {
        return Err(api_err(
            ErrorCode::WrongContext,
            "notify.emit-event is restricted to notify hook contexts",
        ));
    }
    if !plugin_host::HostPorts::authorized(ports, inv, "notify:send") {
        return Err(api_err(ErrorCode::PermissionDenied, "permission denied"));
    }
    let trimmed_id = event_id.trim();
    if trimmed_id.is_empty() {
        return Err(api_err(
            ErrorCode::InvalidArgument,
            "event_id must not be empty",
        ));
    }
    if channel_ids.len() > MAX_NOTIFY_CHANNELS {
        return Err(api_err(
            ErrorCode::InvalidArgument,
            "too many notification channels (max 32)",
        ));
    }
    let authority = ports.runtime_authority(&ctx)?;
    ctx.deps
        .store
        .validate_plugin_state_authority(authority)
        .map_err(map_store_error)?;
    let plugin_id = authority.plugin_id().to_string();

    if let Some(bound_id) = ctx.delivered_event_id.as_deref()
        && trimmed_id != bound_id.trim()
    {
        return Err(api_err(
            ErrorCode::PermissionDenied,
            "event_id does not match the delivered outbox event",
        ));
    }
    if entry.notify_emits.load(Ordering::Acquire) >= MAX_EMITS_PER_INVOCATION {
        return Err(api_err(
            ErrorCode::QuotaExceeded,
            "notify.emit-event limit reached for this invocation",
        ));
    }

    let parsed_channels = parse_notify_channels(channel_ids)?;
    let outbox = load_and_authorize_outbox_event(
        &ctx.deps.store,
        authority,
        &plugin_id,
        ctx.delivered_event_id.as_deref(),
        trimmed_id,
    )?;

    let Some(hub) = ctx.deps.notifications.upgrade() else {
        return Err(api_err(
            ErrorCode::Unsupported,
            "notification hub unavailable",
        ));
    };
    if entry
        .notify_emits
        .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err(api_err(
            ErrorCode::QuotaExceeded,
            "notify.emit-event limit reached for this invocation",
        ));
    }
    Ok(publish_notify_outbox_event(
        &hub,
        &plugin_id,
        &outbox,
        &parsed_channels,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::ports::{ActiveAuth, ActiveInvocation, HostDeps};
    use store::plugin_events::{EmitOutboxEventInput, OutboxDb, SeedSubscriberDeliveriesInput};
    use store::plugins::{
        PluginCommandCause, PluginGrant, PluginGrantScope, PluginLifecycleObservation,
        PluginSubject, PluginVersionMetadata,
    };

    fn setup_notify_plugin(
        store: &store::Store,
        pid: &str,
        credential_bound: bool,
        grants: Vec<PluginGrant>,
    ) -> store::plugins::PluginRecord {
        let p = store
            .register_plugin_version(
                &PluginVersionMetadata {
                    plugin_id: pid.into(),
                    package_hash: format!("{pid}:h1"),
                    version: "1.0.0".into(),
                    manifest_json: "{}".into(),
                    config_schema_json: "{}".into(),
                    state_schema: "1".into(),
                    artifact_path: format!("plugins/{pid}/v1/hook.wasm"),
                    package_source: "development".into(),
                    ui_metadata_ref: None,
                    credential_bound,
                },
                0,
            )
            .unwrap();
        let p = store
            .replace_plugin_grants(&p.plugin_id, &p.package_hash, p.revision, &grants)
            .unwrap();
        let op = store
            .begin_plugin_lifecycle(&p.plugin_id, p.revision, uuid::Uuid::new_v4(), true)
            .unwrap();
        store
            .finalize_plugin_lifecycle(&PluginLifecycleObservation {
                plugin_id: op.plugin_id,
                operation_id: op.active_operation_id.unwrap(),
                revision: op.revision,
                generation: op.generation,
                workers_exited: true,
                unknown_effects_reconciled: true,
                validation_succeeded: true,
            })
            .unwrap()
    }

    fn emit_evt(store: &store::Store, id: &str, site_id: Option<domain::SiteId>, now_ms: i64) {
        store
            .emit_outbox_event(
                OutboxDb::App,
                &EmitOutboxEventInput {
                    event_id: id.into(),
                    schema_version: 1,
                    event_domain: "transfer".into(),
                    event_kind: "transfer.completed".into(),
                    entity_type: "media".into(),
                    entity_id: id.into(),
                    entity_sequence: Some(1),
                    entity_revision: 1,
                    cause_id: "c".into(),
                    subject: "sys".into(),
                    site_id: site_id.map(|s| s.to_string()),
                    subscribe_id: None,
                    library_id: None,
                    handles_json: "[]".into(),
                    payload_json: "{}".into(),
                    occurred_at: now_ms,
                    created_at: now_ms,
                },
            )
            .unwrap();
    }

    fn register_notify(
        ports: &StoreHostPorts,
        state: &crate::management::ApiState,
        plugin: &store::plugins::PluginRecord,
        authority: store::plugins::PluginStateAuthority,
        grants: Vec<PluginGrant>,
        delivered_event_id: Option<String>,
    ) -> (plugin_host::Invocation, super::super::InvocationGuard) {
        let mut inv =
            plugin_host::Invocation::new(&plugin.plugin_id, std::time::Duration::from_secs(5));
        inv.role = GuestRole::Notify;
        inv.generation = u64::try_from(plugin.generation).unwrap();
        let guard = ports.register(
            inv.id().to_string(),
            ActiveInvocation {
                deps: HostDeps::from_state(state),
                auth: ActiveAuth::Runtime {
                    authority,
                    grants,
                    invocation_site: None,
                },
                subject: PluginSubject::User(domain::UserId::new()),
                cause: PluginCommandCause::root("notify-test"),
                role: PluginInvocationRole::Notify,
                manifest_http: std::sync::Arc::new(Vec::new()),
                max_response_bytes: None,
                max_io_ms: None,
                delivered_event_id,
            },
        );
        (inv, guard)
    }

    #[test]
    fn notify_emit_event_blocks_cross_event_idor_cross_site_and_revoked_authority() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let store = std::sync::Arc::new(store::Store::open(dir.path().join("data")).unwrap());
        let dl = std::sync::Arc::new(downloader::MemoryDownloader::new(dir.path().join("dl")));
        let state = crate::management::ApiState::new_arc(
            store.clone(),
            "tok".into(),
            indexer::RegistrySnapshot::builtin().unwrap(),
            std::sync::Arc::new(super::super::tests::NoopFetcher),
            dl,
        )
        .unwrap();
        let now_ms = store::unix_now_ms().unwrap();
        let site_a = domain::SiteId::new();
        let site_b = domain::SiteId::new();
        for sid in [site_a, site_b] {
            store
                .insert_site(&domain::Site {
                    id: sid,
                    name: sid.to_string(),
                    url: "https://pt.example/".into(),
                    profile_id: "demo".into(),
                    cookie: None,
                    api_key: None,
                    rss_url: None,
                    proxy: None,
                    rate_limit_per_minute: None,
                    cdp_url: None,
                    downloader_id: None,
                    enabled: true,
                    maintenance_via: domain::MaintenanceVia::Http,
                    browser_search: false,
                    timezone: "UTC".into(),
                })
                .unwrap();
        }
        emit_evt(&store, "evt-a", Some(site_a), now_ms);
        emit_evt(&store, "evt-b", Some(site_b), now_ms);

        let grants = vec![
            PluginGrant {
                capability: "hooks:transfer.completed".into(),
                scope: PluginGrantScope::Global,
                sensitive: false,
            },
            PluginGrant {
                capability: "events:transfer.completed".into(),
                scope: PluginGrantScope::Global,
                sensitive: false,
            },
            PluginGrant {
                capability: "notify:send".into(),
                scope: PluginGrantScope::Global,
                sensitive: false,
            },
        ];
        let plugin = setup_notify_plugin(&store, "org.example.idor", true, grants.clone());
        let obs_a = store.observe_site(site_a).unwrap().unwrap();
        let auth_a = store
            .issue_plugin_state_authority(&plugin, Some(&obs_a))
            .unwrap();
        let ports = StoreHostPorts::default();

        // Cross-event IDOR: bound to evt-a, tries to emit evt-b.
        let (inv, _g) = register_notify(
            &ports,
            &state,
            &plugin,
            auth_a.clone(),
            grants.clone(),
            Some("evt-a".into()),
        );
        let err = notify_emit_event(&ports, &inv, "evt-b", &[]).unwrap_err();
        assert_eq!(err.code, ErrorCode::PermissionDenied);
        drop(_g);

        // Cross-site IDOR: site_a-scoped plugin with delivery receipt for evt-b.
        store
            .seed_event_fanout(
                OutboxDb::App,
                &SeedSubscriberDeliveriesInput {
                    event_id: "evt-b".into(),
                    plugin_ids: vec![plugin.plugin_id.clone()],
                    next_attempt_at: now_ms,
                    now_ms,
                },
            )
            .unwrap();
        let (inv2, _g2) = register_notify(&ports, &state, &plugin, auth_a, grants.clone(), None);
        let err2 = notify_emit_event(&ports, &inv2, "evt-b", &[]).unwrap_err();
        assert_eq!(err2.code, ErrorCode::PermissionDenied);
        drop(_g2);

        // Revoked/stale authority after invocation began.
        let auth_a2 = store
            .issue_plugin_state_authority(&plugin, Some(&obs_a))
            .unwrap();
        let (inv3, _g3) = register_notify(
            &ports,
            &state,
            &plugin,
            auth_a2,
            grants,
            Some("evt-a".into()),
        );
        store
            .begin_plugin_lifecycle(
                &plugin.plugin_id,
                plugin.revision,
                uuid::Uuid::new_v4(),
                false,
            )
            .unwrap();
        let err3 = notify_emit_event(&ports, &inv3, "evt-a", &[]).unwrap_err();
        assert_eq!(err3.code, ErrorCode::StaleGeneration);
    }
}
