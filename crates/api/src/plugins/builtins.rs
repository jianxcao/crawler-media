use std::sync::{Arc, Weak};

use domain::{MaintenanceVia, Site, SiteId};
use hooks::{
    CheckInPlugin, HookPipeline, LoginPlugin, NexusPhpPolicy, PluginError, SiteCredentials,
    SiteResponsePolicy,
};
use indexer::{
    Browser, FetchMethod, FetchRequest, Indexer, IndexerError, MaintenanceAction,
    MaintenanceCallContext, MaintenanceDescriptor, MaintenanceOutcome, MaintenanceProvider,
    MaintenanceState, ProviderAvailability, ProviderSource,
};
use parking_lot::Mutex;
use plugin_package::{
    ComponentManifest, MaintenanceManifest, PluginManifest, parse_minisign_public_key,
};
use store::Store;
use store::plugins::{
    PinPluginTrustKey, PluginGrant, PluginGrantScope, PluginLifecycleObservation,
    PluginVersionMetadata,
};
use uuid::Uuid;

use super::ports::{CapturedCookieRecord, StoreHostPorts};
use crate::management::ApiState;

pub const BUILTIN_NEXUSPHP_MAINTENANCE_PLUGIN_ID: &str = "builtin.nexusphp-maintenance";
pub const BUILTIN_NEXUSPHP_MAINTENANCE_PROVIDER_ID: &str =
    "plugin:builtin.nexusphp-maintenance/default";
pub const OFFICIAL_PLUGIN_REPO_PUBLIC_KEY: &str = "untrusted comment: minisign public key 860ADD6B5472C243\nRWRDwnJUa90Khi7jSeMH9D+T2XVsggC75qPaPKucTtXW0e2m0fqxWAbu";

fn nexusphp_manifest_json() -> String {
    let manifest = PluginManifest {
        manifest_version: 1,
        id: BUILTIN_NEXUSPHP_MAINTENANCE_PLUGIN_ID.into(),
        name: "NexusPHP Site Maintenance".into(),
        version: "1.0.0".into(),
        api: plugin_api::API_VERSION.into(),
        license: "Apache-2.0".into(),
        authors: vec!["crawler-media".into()],
        description: "Built-in NexusPHP session verification and check-in provider".into(),
        config_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#.into(),
        state_schema: 1,
        credential_binding: Some("invocation-site".into()),
        http: Vec::new(),
        sites: Vec::new(),
        limits: None,
        components: vec![ComponentManifest {
            id: "builtin".into(),
            entry: "builtin".into(),
            world: plugin_host::MAINTENANCE_WORLD.into(),
            permissions: vec![
                "http".into(),
                "http:site-auth".into(),
                "read:sites".into(),
                "browser:maintenance".into(),
                "maintenance:provide".into(),
                "command:site.maintenance".into(),
                "command:site.check-in".into(),
                "command:site.verify-session".into(),
            ],
            hooks: Vec::new(),
            tasks: Vec::new(),
            indexers: Vec::new(),
            maintenance: vec![MaintenanceManifest {
                id: "default".into(),
                actions: vec!["verify-session".into(), "check-in".into()],
            }],
            endpoints: Vec::new(),
            lists: Vec::new(),
            channels: Vec::new(),
        }],
        ui: None,
    };
    serde_json::to_string(&manifest).unwrap_or_else(|_| "{}".into())
}

fn ensure_builtin_plugin(
    store: &Store,
    version: PluginVersionMetadata,
    grants: Vec<PluginGrant>,
) -> Result<(), String> {
    if store
        .get_plugin(&version.plugin_id)
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return Ok(());
    }
    let record = store
        .register_plugin_version(&version, 0)
        .map_err(|e| e.to_string())?;
    let record = if !grants.is_empty() {
        store
            .grant_plugin_permissions(
                &record.plugin_id,
                &record.package_hash,
                record.revision,
                &grants,
            )
            .map_err(|e| e.to_string())?
    } else {
        record
    };
    let op_id = Uuid::new_v4();
    let snap = store
        .begin_plugin_enable_checked(&record.plugin_id, record.revision, op_id)
        .map_err(|e| e.to_string())?;
    store
        .finalize_plugin_lifecycle_checked(
            &PluginLifecycleObservation {
                plugin_id: snap.plugin.plugin_id.clone(),
                revision: snap.plugin.revision,
                generation: snap.plugin.generation,
                operation_id: op_id,
                workers_exited: true,
                unknown_effects_reconciled: true,
                validation_succeeded: true,
            },
            None,
        )
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn seed_official_repo_trust_key(store: &Store) {
    let parsed = match parse_minisign_public_key(OFFICIAL_PLUGIN_REPO_PUBLIC_KEY) {
        Ok(k) => k,
        Err(err) => {
            tracing::error!(error = %err, "Invalid embedded official plugin trust key");
            return;
        }
    };
    let mut after: Option<String> = None;
    loop {
        let page = match store.list_plugin_trust_keys(after.as_deref(), Some(200)) {
            Ok(p) => p,
            Err(err) => {
                tracing::warn!(error = %err, "Failed to list trust keys while seeding official key");
                return;
            }
        };
        if page.items.iter().any(|k| k.key.key_id == parsed.key_id) {
            return;
        }
        match page.next_cursor {
            Some(next) if after.as_deref() != Some(next.as_str()) => after = Some(next),
            _ => break,
        }
    }
    if let Err(err) = store.pin_plugin_trust_key(&PinPluginTrustKey {
        key_id: parsed.key_id.clone(),
        label: "crawler-media Official Plugins".into(),
        public_key: OFFICIAL_PLUGIN_REPO_PUBLIC_KEY.into(),
        fingerprint: parsed.fingerprint,
        actor: "system".into(),
    }) && !matches!(
        err,
        store::StoreError::Plugin(store::plugins::PluginError::Conflict)
    ) {
        tracing::warn!(error = %err, key_id = %parsed.key_id, "Failed to seed official plugin trust key");
    }
}

pub(crate) fn bootstrap_builtin_plugins(state: &ApiState) {
    let maint_ver = PluginVersionMetadata {
        plugin_id: BUILTIN_NEXUSPHP_MAINTENANCE_PLUGIN_ID.into(),
        package_hash: "builtin:nexusphp-maintenance:1.0.0".into(),
        version: "1.0.0".into(),
        manifest_json: nexusphp_manifest_json(),
        config_schema_json: r#"{"type":"object","properties":{},"additionalProperties":false}"#
            .into(),
        state_schema: "1".into(),
        artifact_path: String::new(),
        signing_key_id: None,
        signature_status: "builtin".into(),
        ui_metadata_ref: None,
        credential_bound: true,
    };
    let maint_grants = [
        "http",
        "http:site-auth",
        "read:sites",
        "maintenance:provide",
        "command:site.maintenance",
        "command:site.check-in",
        "command:site.verify-session",
    ]
    .into_iter()
    .map(|cap| PluginGrant {
        capability: cap.into(),
        scope: PluginGrantScope::Global,
        sensitive: false,
    })
    .collect();
    if let Err(err) = ensure_builtin_plugin(&state.store, maint_ver, maint_grants) {
        tracing::error!(error = %err, "Failed to bootstrap builtin.nexusphp-maintenance plugin");
    }
    seed_official_repo_trust_key(&state.store);
}

pub(crate) struct BuiltinNexusPhpMaintenanceProvider {
    descriptor: MaintenanceDescriptor,
    indexer: Weak<Indexer>,
    browser: Arc<Browser>,
    store: Arc<Store>,
    ports: Arc<StoreHostPorts>,
}

impl BuiltinNexusPhpMaintenanceProvider {
    pub(crate) fn new(
        plugin_generation: u64,
        indexer: Weak<Indexer>,
        browser: Arc<Browser>,
        store: Arc<Store>,
        ports: Arc<StoreHostPorts>,
    ) -> Self {
        Self {
            descriptor: MaintenanceDescriptor {
                id: BUILTIN_NEXUSPHP_MAINTENANCE_PROVIDER_ID.into(),
                source: ProviderSource::PluginWasm {
                    plugin_id: BUILTIN_NEXUSPHP_MAINTENANCE_PLUGIN_ID.into(),
                    component_id: "builtin".into(),
                    version: "1.0.0".into(),
                    plugin_generation,
                },
                actions: vec![MaintenanceAction::VerifySession, MaintenanceAction::CheckIn],
                availability: ProviderAvailability::Enabled,
            },
            indexer,
            browser,
            store,
            ports,
        }
    }
}

struct CapturedSiteCredentials {
    site: Site,
    saved_cookie: Mutex<Option<String>>,
}

impl CapturedSiteCredentials {
    fn new(site: Site) -> Self {
        Self {
            site,
            saved_cookie: Mutex::new(None),
        }
    }

    fn take_cookie(&self) -> Option<String> {
        self.saved_cookie.lock().take()
    }
}

impl SiteCredentials for CapturedSiteCredentials {
    fn load(&self, id: SiteId) -> Result<Site, PluginError> {
        if id != self.site.id {
            return Err(PluginError::NotFound);
        }
        Ok(self.site.clone())
    }

    fn save(&self, site: &Site) -> Result<(), PluginError> {
        if site.id != self.site.id {
            return Err(PluginError::NotFound);
        }
        *self.saved_cookie.lock() = site.cookie.clone();
        Ok(())
    }
}

fn browser_endpoint_resolves(browser: &Browser, site: &Site) -> Result<bool, PluginError> {
    let config = browser
        .effective_config()
        .map_err(|e| PluginError::Fetch(format!("Browser 配置错误: {e}")))?;
    let resolved = config
        .resolve(site.cdp_url.as_deref())
        .map_err(|e| PluginError::Fetch(format!("Browser 端点配置错误: {e}")))?;
    Ok(resolved.is_some())
}

fn record_merged_cookie_token(
    store: &Store,
    ports: &StoreHostPorts,
    site: &Site,
    initial_obs: &store::SiteObservation,
    merged_cookie: Option<String>,
) -> Option<String> {
    let cookie = merged_cookie?;
    let after_obs = store.observe_site(site.id).ok().flatten()?;
    if !after_obs.site().enabled || after_obs.credential_epoch() != initial_obs.credential_epoch() {
        return None;
    }
    let origin = net_guard::normalize_url(&site.url, true).ok()?.origin;
    Some(ports.record_captured_cookies(CapturedCookieRecord {
        site_id: site.id,
        credential_epoch: initial_obs.credential_epoch().storage_key().to_string(),
        origin,
        set_cookies: Vec::new(),
        merged_cookie: Some(cookie),
    }))
}

fn is_unverified_check_in_response(msg: &str) -> bool {
    msg.contains("无法验证 Site Check-in")
}

fn is_auth_expired_message(msg: &str) -> bool {
    if is_unverified_check_in_response(msg) {
        return false;
    }
    msg.contains("Cookie") || msg.contains("登录状态") || msg.contains("Login required")
}

fn classify_plugin_error(
    err: PluginError,
    action: MaintenanceAction,
    browser_attempted: bool,
) -> Result<MaintenanceOutcome, IndexerError> {
    let msg = err.to_string();
    match err {
        PluginError::UnknownOutcome(_) => {
            if action == MaintenanceAction::CheckIn {
                return Err(IndexerError::UnknownOutcome(msg));
            }
            return Err(IndexerError::Fetch(msg));
        }
        PluginError::BrowserPreNavigation(_) => return Err(IndexerError::BrowserSetup(msg)),
        _ => {}
    }
    let lower = msg.to_ascii_lowercase();
    if msg.contains("安全验证")
        || msg.contains("验证码")
        || msg.contains("登录表单")
        || lower.contains("challenge")
        || lower.contains("captcha")
    {
        return Ok(MaintenanceOutcome {
            state: MaintenanceState::Challenge,
            evidence: msg,
            session_capture: None,
        });
    }
    if is_auth_expired_message(&msg) {
        return Ok(MaintenanceOutcome {
            state: MaintenanceState::AuthExpired,
            evidence: msg,
            session_capture: None,
        });
    }
    if browser_attempted && action == MaintenanceAction::CheckIn {
        return Err(IndexerError::UnknownOutcome(msg));
    }
    Err(IndexerError::Fetch(msg))
}

impl BuiltinNexusPhpMaintenanceProvider {
    fn ensure_live_authority_and_site(
        &self,
        site: &Site,
    ) -> Result<store::SiteObservation, IndexerError> {
        let expected_gen = match &self.descriptor.source {
            ProviderSource::PluginWasm {
                plugin_generation, ..
            } => *plugin_generation,
            _ => 0,
        };
        let live_plugin = self
            .store
            .get_plugin(BUILTIN_NEXUSPHP_MAINTENANCE_PLUGIN_ID)
            .map_err(|e| IndexerError::Fetch(e.to_string()))?
            .ok_or_else(|| IndexerError::Fetch("maintenance plugin missing".into()))?;
        if live_plugin.lifecycle != store::plugins::PluginLifecycle::Enabled
            || !live_plugin.desired_enabled
            || u64::try_from(live_plugin.generation).ok() != Some(expected_gen)
        {
            return Err(IndexerError::Fetch(
                "maintenance plugin is no longer enabled at expected generation".into(),
            ));
        }
        let initial_obs = self
            .store
            .observe_site(site.id)
            .map_err(|e| IndexerError::Fetch(e.to_string()))?
            .ok_or_else(|| IndexerError::Fetch("maintenance target site missing".into()))?;
        if !initial_obs.site().enabled {
            return Err(IndexerError::Fetch(
                "maintenance target site is disabled".into(),
            ));
        }
        let grants = self
            .store
            .get_plugin_grants(BUILTIN_NEXUSPHP_MAINTENANCE_PLUGIN_ID)
            .map_err(|e| IndexerError::Fetch(e.to_string()))?;
        super::ports::ensure_provider_role_grant(
            plugin_api::GuestRole::Maintenance,
            &grants,
            Some(site.id),
        )
        .map_err(|e| IndexerError::Fetch(e.to_string()))?;
        Ok(initial_obs)
    }
    fn profile_policy(&self, site: &Site) -> (NexusPhpPolicy, String) {
        let (login_css, check_in_path) = self
            .indexer
            .upgrade()
            .and_then(|idx| idx.snapshot().profile(&site.profile_id))
            .map(|p| {
                (
                    p.login_success_css.clone(),
                    p.effective_check_in_path().to_string(),
                )
            })
            .unwrap_or_else(|| (None, "/attendance.php".to_string()));
        let policy = NexusPhpPolicy::new(login_css).with_check_in_path(&check_in_path);
        (policy, check_in_path)
    }

    fn run_verify_session(
        &self,
        ctx: &MaintenanceCallContext<'_>,
        site: &Site,
        policy: &NexusPhpPolicy,
        bus: &HookPipeline,
        creds: &CapturedSiteCredentials,
    ) -> (Result<(), PluginError>, bool) {
        if site.cookie.as_deref().is_none_or(|c| c.trim().is_empty()) {
            return (
                Err(PluginError::Fetch("请人工登录并配置有效 Cookie".into())),
                false,
            );
        }
        let via_http = || {
            let req = FetchRequest {
                key: format!("verify:{}", site.id),
                url: site.url.clone(),
                method: FetchMethod::Get,
                body: None,
                cookie: site.cookie.clone(),
                api_key: site.api_key.clone(),
                proxy: site.proxy.clone(),
                cdp_url: site.cdp_url.clone(),
            };
            let body = ctx
                .fetcher
                .fetch(site, &req)
                .map_err(|e| PluginError::Fetch(e.to_string()))?;
            policy.authenticated(site, &body)
        };
        let mut fell_back_to_http = false;
        let res = match site.maintenance_via {
            MaintenanceVia::Http => via_http(),
            MaintenanceVia::Browser => crate::site_maintenance::run_with_browser_fallback(
                site,
                "verify-session",
                browser_endpoint_resolves(&self.browser, site),
                || {
                    LoginPlugin::browser(bus, creds, &self.browser)
                        .with_policy(policy)
                        .login(site.id)
                },
                |_| {
                    fell_back_to_http = true;
                    via_http()
                },
            ),
        };
        (res, fell_back_to_http)
    }

    fn run_check_in(
        &self,
        site: &Site,
        policy: &NexusPhpPolicy,
        check_in_path: &str,
        bus: &HookPipeline,
        creds: &CapturedSiteCredentials,
    ) -> (Result<(), PluginError>, bool) {
        let (override_policy, self_listen) = self.ports.site_http_policy_parts();
        let http = crate::check_in::attendance_http_from_parts(
            override_policy.as_ref(),
            self_listen,
            site,
        );
        let via_http = |fallback: bool| {
            let plugin = CheckInPlugin::http(bus, creds, &http)
                .with_policy(policy)
                .with_check_in_path(check_in_path.to_string());
            if fallback {
                plugin.without_gate()
            } else {
                plugin
            }
            .check_in(site.id)
        };
        let mut fell_back_to_http = false;
        let res = match site.maintenance_via {
            MaintenanceVia::Http => via_http(false),
            MaintenanceVia::Browser => crate::site_maintenance::run_with_browser_fallback(
                site,
                "check_in",
                browser_endpoint_resolves(&self.browser, site),
                || {
                    CheckInPlugin::browser(bus, creds, &self.browser)
                        .with_policy(policy)
                        .with_check_in_path(check_in_path.to_string())
                        .check_in(site.id)
                },
                |fb| {
                    fell_back_to_http = true;
                    via_http(fb)
                },
            ),
        };
        (res, fell_back_to_http)
    }
}

impl MaintenanceProvider for BuiltinNexusPhpMaintenanceProvider {
    fn descriptor(&self) -> &MaintenanceDescriptor {
        &self.descriptor
    }

    fn run(
        &self,
        ctx: &MaintenanceCallContext<'_>,
        site: &Site,
        action: MaintenanceAction,
        _job_id: &str,
    ) -> Result<MaintenanceOutcome, IndexerError> {
        self.run_maintenance(ctx, site, action, None)
    }

    fn run_at_site_version(
        &self,
        ctx: &MaintenanceCallContext<'_>,
        site: &Site,
        action: MaintenanceAction,
        _job_id: &str,
        version: indexer::ProviderSiteVersion<'_>,
    ) -> Result<MaintenanceOutcome, IndexerError> {
        self.run_maintenance(ctx, site, action, Some(version))
    }
}

impl BuiltinNexusPhpMaintenanceProvider {
    fn run_maintenance(
        &self,
        ctx: &MaintenanceCallContext<'_>,
        site: &Site,
        action: MaintenanceAction,
        version: Option<indexer::ProviderSiteVersion<'_>>,
    ) -> Result<MaintenanceOutcome, IndexerError> {
        let initial_obs = self.ensure_live_authority_and_site(site)?;
        if version.is_some_and(|version| {
            initial_obs.revision() != version.revision
                || initial_obs.credential_epoch().storage_key() != version.credential_epoch
        }) {
            return Err(IndexerError::Fetch(
                "Site changed during maintenance".into(),
            ));
        }
        let (policy, check_in_path) = self.profile_policy(site);
        let bus = HookPipeline::new();
        let creds = CapturedSiteCredentials::new(site.clone());

        let (result, fell_back_to_http) = match action {
            MaintenanceAction::VerifySession => {
                self.run_verify_session(ctx, site, &policy, &bus, &creds)
            }
            MaintenanceAction::CheckIn => {
                self.run_check_in(site, &policy, &check_in_path, &bus, &creds)
            }
        };

        let browser_attempted =
            site.maintenance_via == MaintenanceVia::Browser && !fell_back_to_http;
        match result {
            Ok(()) => {
                let capture = record_merged_cookie_token(
                    &self.store,
                    &self.ports,
                    site,
                    &initial_obs,
                    creds.take_cookie(),
                );
                Ok(MaintenanceOutcome {
                    state: MaintenanceState::Completed,
                    evidence: action.as_str().into(),
                    session_capture: capture,
                })
            }
            Err(err) => classify_plugin_error(err, action, browser_attempted),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_plugin_error_maps_unverified_browser_checkin_to_unknown_outcome_not_auth_expired() {
        let unverified = PluginError::Fetch(
            "无法验证 Site Check-in 成功或已签到；请检查 Cookie 与站点签到响应".into(),
        );
        let browser_res = classify_plugin_error(unverified, MaintenanceAction::CheckIn, true);
        assert!(
            matches!(browser_res, Err(IndexerError::UnknownOutcome(_))),
            "unrecognized browser check-in response must map to UnknownOutcome, got {browser_res:?}"
        );

        let unverified_http = PluginError::Fetch(
            "无法验证 Site Check-in 成功或已签到；请检查 Cookie 与站点签到响应".into(),
        );
        let http_res = classify_plugin_error(unverified_http, MaintenanceAction::CheckIn, false);
        assert!(
            matches!(http_res, Err(IndexerError::Fetch(_))),
            "unrecognized HTTP check-in response must map to Fetch (not AuthExpired), got {http_res:?}"
        );

        let auth_err =
            PluginError::Fetch("无法验证 Site 登录状态；请更新 Cookie 或人工登录后重试".into());
        let auth_res = classify_plugin_error(auth_err, MaintenanceAction::VerifySession, true);
        assert!(
            matches!(
                auth_res,
                Ok(MaintenanceOutcome {
                    state: MaintenanceState::AuthExpired,
                    ..
                })
            ),
            "real auth failure must still map to AuthExpired, got {auth_res:?}"
        );
    }
}
