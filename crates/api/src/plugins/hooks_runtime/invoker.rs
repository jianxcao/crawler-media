use std::collections::HashSet;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use domain::SiteId;
use hooks::{Gate, PluginInvoker};
use plugin_api::{Event, Failure, FilterInput, GateInput, GuestRole, HookContext, Patch};
use plugin_host::{CompiledPolicy, Invocation};
use store::StoreError;
use store::plugins::{
    PluginCommandCause, PluginError, PluginGrant, PluginGrantScope, PluginRecord,
    PluginStateAuthority, PluginSubject, PluginVersionMetadata,
};

use crate::management::ApiState;
use crate::plugins::PluginService;
use crate::plugins::effect::PluginInvocationRole;
use crate::plugins::ports::{
    ActiveAuth, ActiveInvocation, HostDeps, InvocationGuard, StoreHostPorts, api_err,
    map_store_error, parse_site_scope_id, strip_site_prefix,
};

#[derive(Clone)]
pub(crate) enum PolicyAuthority {
    Fixed {
        authority: PluginStateAuthority,
        credential_epoch: Option<String>,
    },
    PerInvocationUnbound,
    PerInvocationSite,
}

fn strip_optional_kind_prefix<'a>(raw: &'a str, kind: &str) -> &'a str {
    let trimmed = raw.trim();
    if trimmed.len() > kind.len()
        && trimmed
            .get(..kind.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(kind))
        && trimmed.as_bytes().get(kind.len()) == Some(&b':')
    {
        trimmed[kind.len() + 1..].trim()
    } else {
        trimmed
    }
}

fn scoped_object_ids_match(kind: &str, granted_id: &str, target_id: &str) -> bool {
    let g = strip_optional_kind_prefix(granted_id, kind);
    let t = strip_optional_kind_prefix(target_id, kind);
    match (uuid::Uuid::parse_str(g), uuid::Uuid::parse_str(t)) {
        (Ok(gu), Ok(tu)) => gu == tu,
        _ => !g.is_empty() && g.eq_ignore_ascii_case(t),
    }
}

pub(crate) fn grant_covers_target_scope(
    scope: &PluginGrantScope,
    site_id: Option<&str>,
    library_id: Option<&str>,
    subscribe_id: Option<&str>,
) -> bool {
    match scope {
        PluginGrantScope::Global => true,
        PluginGrantScope::Site(expected_sid) => site_id
            .and_then(parse_site_scope_id)
            .is_some_and(|sid| sid == *expected_sid),
        PluginGrantScope::Object { kind, id } => match kind.trim() {
            "site" => site_id
                .and_then(parse_site_scope_id)
                .is_some_and(|sid| parse_site_scope_id(id) == Some(sid)),
            "library" => library_id.is_some_and(|lid| scoped_object_ids_match("library", id, lid)),
            "subscribe" => {
                subscribe_id.is_some_and(|sub| scoped_object_ids_match("subscribe", id, sub))
            }
            _ => false,
        },
    }
}

pub(crate) fn hook_grants_cover_context(
    grants: &[PluginGrant],
    hook_id: &str,
    ctx: &HookContext,
) -> bool {
    cap_grants_cover_context(grants, &format!("hooks:{hook_id}"), ctx)
}

fn cap_grants_cover_context(grants: &[PluginGrant], required_cap: &str, ctx: &HookContext) -> bool {
    grants.iter().any(|g| {
        g.capability == required_cap
            && grant_covers_target_scope(
                &g.scope,
                ctx.site_id.as_deref(),
                ctx.library_id.as_deref(),
                ctx.subscribe_id.as_deref(),
            )
    })
}

struct WasmPolicyInvoker {
    plugins: Arc<PluginService>,
    deps: HostDeps,
    plugin: PluginRecord,
    hook_id: String,
    allowed_permissions: HashSet<String>,
    authority_mode: PolicyAuthority,
    compiled: CompiledPolicy,
    trust: plugin_api::PluginTrust,
    default_timeout_ms: u64,
}

impl WasmPolicyInvoker {
    fn resolve_invocation_authority(
        &self,
        ctx: &HookContext,
    ) -> Result<Option<(PluginStateAuthority, Option<String>)>, Failure> {
        match &self.authority_mode {
            PolicyAuthority::Fixed {
                authority,
                credential_epoch,
            } => match self.deps.store.validate_plugin_state_authority(authority) {
                Ok(()) => Ok(Some((authority.clone(), credential_epoch.clone()))),
                Err(StoreError::Plugin(PluginError::StaleAuthority | PluginError::Denied)) => {
                    Ok(None)
                }
                Err(err) => Err(Failure::Guest(map_store_error(err))),
            },
            PolicyAuthority::PerInvocationUnbound => {
                match self
                    .deps
                    .store
                    .issue_plugin_state_authority(&self.plugin, None)
                {
                    Ok(authority) => Ok(Some((authority, None))),
                    Err(StoreError::Plugin(PluginError::StaleAuthority | PluginError::Denied)) => {
                        Ok(None)
                    }
                    Err(err) => Err(Failure::Guest(map_store_error(err))),
                }
            }
            PolicyAuthority::PerInvocationSite => {
                let Some(raw_site) = ctx
                    .site_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(None);
                };
                let Ok(sid) = SiteId::from_str(strip_site_prefix(raw_site)) else {
                    return Ok(None);
                };
                let Some(obs) = self
                    .deps
                    .store
                    .observe_site(sid)
                    .map_err(map_store_error)
                    .map_err(Failure::Guest)?
                else {
                    return Ok(None);
                };
                if !obs.site().enabled {
                    return Ok(None);
                }
                let epoch = obs.credential_epoch().storage_key().to_string();
                match self
                    .deps
                    .store
                    .issue_plugin_state_authority(&self.plugin, Some(&obs))
                {
                    Ok(authority) => Ok(Some((authority, Some(epoch)))),
                    Err(StoreError::Plugin(PluginError::StaleAuthority | PluginError::Denied)) => {
                        Ok(None)
                    }
                    Err(err) => Err(Failure::Guest(map_store_error(err))),
                }
            }
        }
    }

    fn prepare_invocation(
        &self,
        role: GuestRole,
        policy_role: PluginInvocationRole,
        ctx: &HookContext,
        delivered_event_id: Option<String>,
    ) -> Result<Option<(Invocation, InvocationGuard)>, Failure> {
        let mut grants = self
            .deps
            .store
            .get_plugin_grants(&self.plugin.plugin_id)
            .map_err(|e| Failure::Trap(e.to_string()))?;
        grants.retain(|g| self.allowed_permissions.contains(&g.capability));
        if !hook_grants_cover_context(&grants, &self.hook_id, ctx) {
            return Ok(None);
        }
        if role == GuestRole::Notify
            && !cap_grants_cover_context(&grants, &format!("events:{}", self.hook_id), ctx)
        {
            return Ok(None);
        }
        let Some((authority, cred_epoch)) = self.resolve_invocation_authority(ctx)? else {
            return Ok(None);
        };
        let (manifest_http, max_response_bytes, max_io_ms) =
            StoreHostPorts::load_manifest_http_limits(
                &self.deps.store,
                &self.plugin.plugin_id,
                &self.plugin.package_hash,
            );
        let budget = Duration::from_millis(self.default_timeout_ms.max(100));
        let mut guest_inv = Invocation::new(self.plugin.plugin_id.clone(), budget);
        guest_inv.generation = u64::try_from(authority.generation()).unwrap_or(0);
        guest_inv.config_revision = u64::try_from(self.plugin.config_revision).unwrap_or(0);
        guest_inv.subject = ctx.subject.clone();
        guest_inv.site_id = authority
            .site_id()
            .map(|id| id.to_string())
            .or_else(|| ctx.site_id.clone());
        guest_inv.credential_epoch = cred_epoch;
        guest_inv.subscribe_id = ctx.subscribe_id.clone();
        guest_inv.library_id = ctx.library_id.clone();
        if !ctx.cause_id.is_empty() {
            guest_inv.cause_id = ctx.cause_id.clone();
        }
        guest_inv.trust = self.trust;
        guest_inv.role = role;

        let flight = self.plugins.in_flight().try_enter_owned(
            &self.plugin.plugin_id,
            authority.generation(),
            &guest_inv,
        )?;
        let invocation_site = StoreHostPorts::try_resolve_optional_site(&self.deps, &guest_inv)
            .map_err(Failure::Guest)?;

        let subject = PluginSubject::Task {
            plugin_id: self.plugin.plugin_id.clone(),
            task_id: format!("hook:{}", ctx.invocation_id),
        };
        let cause = PluginCommandCause::root(guest_inv.cause_id.clone());
        let guard = self.plugins.ports().register_with_flight(
            guest_inv.id().to_string(),
            ActiveInvocation {
                deps: self.deps.clone(),
                auth: ActiveAuth::Runtime {
                    authority,
                    grants,
                    invocation_site,
                },
                subject,
                cause,
                role: policy_role,
                manifest_http,
                max_response_bytes,
                max_io_ms,
                delivered_event_id,
            },
            Some(flight),
        );
        Ok(Some((guest_inv, guard)))
    }
}

impl PluginInvoker for WasmPolicyInvoker {
    fn filter_typed(&self, input: &FilterInput) -> Result<Vec<Patch>, Failure> {
        let host = self.plugins.wasm_host()?;
        let Some((guest_inv, _guard)) = self.prepare_invocation(
            GuestRole::Filter,
            PluginInvocationRole::Filter,
            &input.context,
            None,
        )?
        else {
            return Ok(Vec::new());
        };
        let res = host.invoke_filter(&self.compiled, guest_inv, input.clone());
        if res.is_err() {
            self.plugins
                .in_flight()
                .record_error(&self.plugin.plugin_id);
        }
        res
    }

    fn gate_typed(&self, input: &GateInput) -> Result<Gate, String> {
        let host = self.plugins.wasm_host().map_err(|e| e.to_string())?;
        let Some((guest_inv, _guard)) = self
            .prepare_invocation(
                GuestRole::Gate,
                PluginInvocationRole::Gate,
                &input.context,
                None,
            )
            .map_err(|e| e.to_string())?
        else {
            return Ok(Gate::Abstain);
        };
        let res = host.invoke_gate(&self.compiled, guest_inv, input.clone());
        if res.is_err() {
            self.plugins
                .in_flight()
                .record_error(&self.plugin.plugin_id);
        }
        res.map_err(|e| e.to_string())
    }

    fn notify_typed(&self, event: &Event) -> Result<(), String> {
        self.notify_typed_result(event).map_err(|e| e.to_string())
    }

    fn notify_typed_result(&self, event: &Event) -> Result<(), Failure> {
        let host = self.plugins.wasm_host()?;
        // Recheck grants and authority immediately before dispatch. The read scope
        // preserves admission failures even when a nested port maps them to denial;
        // no reader lease or read scope crosses the actual guest invocation.
        let prepared = self
            .deps
            .store
            .with_read_scope(
                Duration::from_millis(self.default_timeout_ms.max(100)),
                || {
                    self.prepare_invocation(
                        GuestRole::Notify,
                        PluginInvocationRole::Notify,
                        &event.context,
                        Some(event.id.clone()),
                    )
                },
            )
            .map_err(|err| match err {
                StoreError::ReadBusy
                | StoreError::ReadClosed
                | StoreError::ReadDeadline
                | StoreError::ReadCancelled => Failure::Busy,
                other => Failure::Guest(map_store_error(other)),
            })??;
        let Some((guest_inv, _guard)) = prepared else {
            return Err(Failure::Guest(api_err(
                plugin_api::ErrorCode::PermissionDenied,
                "event delivery grant or authority unavailable",
            )));
        };
        let res = host.invoke_notify(&self.compiled, guest_inv, event.clone());
        if res.is_err() {
            self.plugins
                .in_flight()
                .record_error(&self.plugin.plugin_id);
        }
        res
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_wasm_hook_invoker(
    plugins: &Arc<PluginService>,
    deps: &HostDeps,
    host: &plugin_host::PluginHost,
    plugin: &PluginRecord,
    version: &PluginVersionMetadata,
    comp: &plugin_package::ComponentManifest,
    hook_id: &str,
    authority_mode: PolicyAuthority,
    trust: plugin_api::PluginTrust,
    timeout_ms: u64,
) -> Option<Arc<dyn hooks::PluginInvoker>> {
    if version.plugin_id != plugin.plugin_id || version.package_hash != plugin.package_hash {
        return None;
    }
    let Ok(compiled) =
        plugins
            .cache()
            .get_or_load_policy(deps.store.data_dir(), host, version, &comp.entry)
    else {
        tracing::warn!(
            plugin_id = %plugin.plugin_id,
            hook_id = %hook_id,
            "failed to load policy component for hook"
        );
        return None;
    };
    Some(Arc::new(WasmPolicyInvoker {
        plugins: plugins.clone(),
        deps: deps.clone(),
        plugin: plugin.clone(),
        hook_id: hook_id.to_string(),
        allowed_permissions: comp.permissions.iter().cloned().collect(),
        authority_mode,
        compiled,
        trust,
        default_timeout_ms: timeout_ms,
    }))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_hook_invoker(
    state: &ApiState,
    host: &plugin_host::PluginHost,
    plugin: &PluginRecord,
    version: &PluginVersionMetadata,
    comp: &plugin_package::ComponentManifest,
    hook_id: &str,
    authority_mode: PolicyAuthority,
    trust: plugin_api::PluginTrust,
    timeout_ms: u64,
) -> Option<Arc<dyn hooks::PluginInvoker>> {
    let deps = HostDeps::from_state(state);
    resolve_wasm_hook_invoker(
        &state.plugins,
        &deps,
        host,
        plugin,
        version,
        comp,
        hook_id,
        authority_mode,
        trust,
        timeout_ms,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use domain::{DownloaderId, MaintenanceVia, Site};
    use plugin_host::HostPorts;
    use store::download_operations::{
        BoostProtectionState, BoostTaskState, UpsertBoostTaskFactInput,
    };
    use store::plugins::PluginLifecycleObservation;

    struct DummyFetcher;
    impl indexer::Fetcher for DummyFetcher {
        fn fetch(&self, _req: &indexer::FetchRequest) -> Result<String, indexer::IndexerError> {
            Err(indexer::IndexerError::Fetch("unused".into()))
        }
    }

    fn seed_test_site(store: &store::Store, name: &str) -> SiteId {
        let id = SiteId::new();
        store
            .insert_site(&Site {
                id,
                name: name.into(),
                url: format!("https://{name}.example/"),
                profile_id: "demo".into(),
                cookie: Some("uid=1".into()),
                api_key: None,
                rss_url: None,
                proxy: None,
                rate_limit_per_minute: None,
                cdp_url: None,
                downloader_id: None,
                enabled: true,
                maintenance_via: MaintenanceVia::Http,
                browser_search: false,
                timezone: "UTC".into(),
            })
            .unwrap();
        id
    }

    fn enable_policy_plugin(
        store: &store::Store,
        plugin_id: &str,
        credential_bound: bool,
    ) -> PluginRecord {
        const POLICY_WASM: &[u8] =
            include_bytes!("../../../../plugin-host/tests/fixtures/policy.wasm");
        let rel = format!("plugins/pkg/{plugin_id}/v1/policy.wasm");
        let full = store.data_dir().join(&rel);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(&full, POLICY_WASM).unwrap();
        let p = store
            .register_plugin_version(
                &PluginVersionMetadata {
                    plugin_id: plugin_id.into(),
                    package_hash: format!("{plugin_id}:h1"),
                    version: "1.0.0".into(),
                    manifest_json: "{}".into(),
                    config_schema_json: "{}".into(),
                    state_schema: "1".into(),
                    artifact_path: rel,

                    package_source: "development".into(),
                    ui_metadata_ref: None,
                    credential_bound,
                },
                0,
            )
            .unwrap();
        let grants = [
            PluginGrant {
                capability: "hooks:download.before".into(),
                scope: PluginGrantScope::Global,
                sensitive: false,
            },
            PluginGrant {
                capability: "read:boost".into(),
                scope: PluginGrantScope::Global,
                sensitive: false,
            },
        ];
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

    fn seed_site_b_boost_task(
        store: &store::Store,
        pid: &str,
        dl_id: DownloaderId,
        site_b: SiteId,
    ) {
        let now = 1_700_000_000i64;
        let tag = format!("cm-op:{pid}-b");
        let hash = "1111111111111111111111111111111111111111".to_string();
        let op_id = format!("op-{pid}-b");
        store
            .accept_download_operation(&store::AcceptDownloadOperationInput {
                operation_id: op_id.clone(),
                idempotency_key: format!("ik-{pid}-b"),
                source_kind: "boost".into(),
                subscribe_id: None,
                plugin_id: Some(pid.into()),
                subject: pid.into(),
                cause_id: "seed".into(),
                site_id: Some(site_b),
                downloader_id: Some(dl_id),
                endpoint_fingerprint: None,
                enclosure: format!("https://pt.example/{pid}.torrent"),
                ownership_tag: tag.clone(),
                info_hash: Some(hash.clone()),
                bytes_digest: Some(format!("dig-{pid}")),
                verified_bytes: Some(10_000),
                request_digest: format!("req-{pid}"),
                now_utc: now,
            })
            .unwrap();
        store
            .record_download_ownership(&store::RecordDownloadOwnershipInput {
                downloader_id: dl_id,
                ownership_tag: tag.clone(),
                info_hash: Some(hash.clone()),
                operation_id: op_id,
                subscribe_id: None,
                plugin_id: Some(pid.into()),
                subject: pid.into(),
                site_id: Some(site_b),
                enclosure: format!("https://pt.example/{pid}.torrent"),
                ownership_state: store::DownloadOwnershipState::Owned,
                provenance_kind: store::DownloadProvenanceKind::CreatedFresh,
                verified_bytes: Some(10_000),
                bytes_digest: Some(format!("dig-{pid}")),
                endpoint_fingerprint: None,
                session_id: None,
                task_instance_id: None,
                fresh_creation_proof: None,
                now_utc: now,
            })
            .unwrap();
        store
            .upsert_boost_task_fact(&UpsertBoostTaskFactInput {
                task_fact_id: format!("tf-{pid}-b"),
                plugin_id: pid.into(),
                quota_key: format!("boost:{pid}:{dl_id}"),
                downloader_id: dl_id,
                ownership_tag: tag,
                info_hash: hash,
                site_id: Some(site_b),
                state: BoostTaskState::Seeding,
                occupied_bytes: 10_000,
                retained_bytes: 0,
                hr_active: Some(false),
                hr_until: None,
                hold_until: None,
                free_until: None,
                protection_state: BoostProtectionState::Eligible,
                protection_reason: None,
                observed_at: now,
                expected_revision: None,
                now_utc: now,
            })
            .unwrap();
    }

    #[test]
    fn round31_notify_grant_read_failure_is_retryable_but_actual_denial_is_permanent() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let state = ApiState::new_arc(
            Arc::new(store::Store::open(dir.path().join("data")).unwrap()),
            "tok".into(),
            indexer::RegistrySnapshot::builtin().unwrap(),
            Arc::new(DummyFetcher),
            Arc::new(downloader::MemoryDownloader::new(dir.path().join("dl"))),
        )
        .unwrap();
        let plugin = enable_policy_plugin(&state.store, "org.example.notify", false);
        let authority = state
            .store
            .issue_plugin_state_authority(&plugin, None)
            .unwrap();
        let invoker = WasmPolicyInvoker {
            plugins: state.plugins.clone(),
            deps: HostDeps::from_state(&state),
            plugin,
            hook_id: "download.after".into(),
            allowed_permissions: HashSet::from([
                "hooks:download.after".into(),
                "events:download.after".into(),
            ]),
            authority_mode: PolicyAuthority::Fixed {
                authority,
                credential_epoch: None,
            },
            compiled: state
                .plugins
                .wasm_host()
                .unwrap()
                .load(
                    include_bytes!("../../../../plugin-host/tests/fixtures/policy.wasm"),
                    plugin_api::HOOK_WORLD,
                )
                .unwrap(),
            trust: plugin_api::PluginTrust::Untrusted,
            default_timeout_ms: 500,
        };
        let event = Event {
            schema_version: 1,
            context: crate::plugins::hooks_runtime::base_hook_context(None, None, 500),
            id: "event-notify-read".into(),
            kind: "download.after".into(),
            occurred_at: 1,
            handles: vec![],
            revision: 1,
            payload: plugin_api::EventPayload::DownloadAfter(plugin_api::DownloadAfterEvent {
                operation_id: "op-notify-read".into(),
                downloader_id: None,
                info_hash: None,
                outcome: "submitted".into(),
                verified_total_bytes: None,
            }),
        };
        // The plugin really lacks the event grant. A read outage, however, is
        // not proof of that denial and must not be checkpointed as permanent.
        let denied = invoker.notify_typed_result(&event).unwrap_err();
        assert!(matches!(
            hooks::classify_notify_failure(&denied),
            hooks::NotifyErrorDisposition::Permanent
        ));
        state.store.reader_pool(store::Db::App).close();
        let unreadable = invoker.notify_typed_result(&event).unwrap_err();
        assert!(matches!(
            hooks::classify_notify_failure(&unreadable),
            hooks::NotifyErrorDisposition::Retryable { .. }
        ));
    }

    #[test]
    fn unbound_download_before_sees_cross_site_and_manual_budget_without_site_clamping() {
        const POLICY_WASM: &[u8] =
            include_bytes!("../../../../plugin-host/tests/fixtures/policy.wasm");
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let store = Arc::new(store::Store::open(dir.path().join("data")).unwrap());
        let dl = Arc::new(downloader::MemoryDownloader::new(dir.path().join("dl")));
        let state = ApiState::new_arc(
            store,
            "tok".into(),
            indexer::RegistrySnapshot::builtin().unwrap(),
            Arc::new(DummyFetcher),
            dl,
        )
        .unwrap();

        let site_a = seed_test_site(&state.store, "site-a");
        let site_b = seed_test_site(&state.store, "site-b");
        let dl_id = DownloaderId::new();
        let plugin = enable_policy_plugin(&state.store, "cm.boost", false);
        let bound_plugin = enable_policy_plugin(&state.store, "org.example.sitebound", true);
        seed_site_b_boost_task(&state.store, &plugin.plugin_id, dl_id, site_b);
        seed_site_b_boost_task(&state.store, &bound_plugin.plugin_id, dl_id, site_b);

        let compiled = state
            .plugins
            .wasm_host()
            .unwrap()
            .load(POLICY_WASM, plugin_api::HOOK_WORLD)
            .unwrap();
        let perms = HashSet::from(["hooks:download.before".into(), "read:boost".into()]);
        let unbound_invoker = WasmPolicyInvoker {
            plugins: state.plugins.clone(),
            deps: HostDeps::from_state(&state),
            plugin,
            hook_id: "download.before".into(),
            allowed_permissions: perms.clone(),
            authority_mode: PolicyAuthority::PerInvocationUnbound,
            compiled: compiled.clone(),
            trust: plugin_api::PluginTrust::AdminTrusted,
            default_timeout_ms: 500,
        };

        // Cross-site subscribe (Site A) and manual downloads (nil site_id / None) must see Site B budget.
        for ctx_site in [
            Some(site_a.to_string()),
            Some(SiteId::from_uuid(uuid::Uuid::nil()).to_string()),
            None,
        ] {
            let ctx = crate::plugins::hooks_runtime::base_hook_context(ctx_site, None, 500);
            let (guest_inv, _guard) = unbound_invoker
                .prepare_invocation(GuestRole::Gate, PluginInvocationRole::Gate, &ctx, None)
                .unwrap()
                .expect("unbound gate invocation must be prepared");
            let snap = state
                .plugins
                .ports()
                .boost_snapshot(&guest_inv, &[], &[dl_id.to_string()])
                .unwrap();
            assert_eq!(snap.used_bytes, 10_000);
            assert_eq!(snap.tasks.len(), 1);
            assert_eq!(snap.disk.status, "unknown");
            assert_eq!(snap.disk.available_bytes, None);
        }

        // Site-bound plugin still clamps to invocation site_a (cannot see Site B tasks).
        let bound_invoker = WasmPolicyInvoker {
            plugins: state.plugins.clone(),
            deps: HostDeps::from_state(&state),
            plugin: bound_plugin,
            hook_id: "download.before".into(),
            allowed_permissions: perms,
            authority_mode: PolicyAuthority::PerInvocationSite,
            compiled,
            trust: plugin_api::PluginTrust::Untrusted,
            default_timeout_ms: 500,
        };
        let ctx_a =
            crate::plugins::hooks_runtime::base_hook_context(Some(site_a.to_string()), None, 500);
        let (bound_inv, _bguard) = bound_invoker
            .prepare_invocation(GuestRole::Gate, PluginInvocationRole::Gate, &ctx_a, None)
            .unwrap()
            .expect("site-bound gate invocation must be prepared");
        let bound_snap = state
            .plugins
            .ports()
            .boost_snapshot(&bound_inv, &[], &[dl_id.to_string()])
            .unwrap();
        assert_eq!(bound_snap.used_bytes, 0);
        assert!(bound_snap.tasks.is_empty());
    }
}
