#[path = "browser_session.rs"]
mod session;

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use domain::{MaintenanceVia, SiteId};
use indexer::{PluginBrowserError, PluginBrowserErrorKind};
use plugin_api::{
    ApiError, BrowserPurpose, ErrorCode, ErrorDetail, GuestRole, PluginTrust, UpstreamKind,
};
use plugin_host::{BrowserSessionPort, HostPorts, Invocation};

use self::session::ObscuraBrowserSession;
use super::ports::{ActiveAuth, ActiveInvocation, StoreHostPorts, api_err, map_store_error};
use super::wasm_runner::resolve_plugin_trust;

const MAX_BROWSER_BYTES: usize = 5 * 1024 * 1024;
const SENSITIVE_RESPONSE_HEADERS: &[&str] = &[
    "set-cookie",
    "cookie",
    "authorization",
    "proxy-authorization",
    "x-api-key",
];

fn check_browser_trust_and_grant(
    ports: &StoreHostPorts,
    ctx: &ActiveInvocation,
    inv: &Invocation,
    purpose: BrowserPurpose,
) -> Result<(), ApiError> {
    let package_source = ctx
        .deps
        .store
        .get_plugin(&inv.plugin_id)
        .map_err(map_store_error)?
        .and_then(|p| {
            ctx.deps
                .store
                .get_plugin_version(&p.plugin_id, &p.package_hash)
                .ok()
                .flatten()
        })
        .map(|v| v.package_source)
        .unwrap_or_default();
    let trust = resolve_plugin_trust(
        &inv.plugin_id,
        &package_source,
        &ctx.deps.admin_trusted_plugins,
    );
    if !matches!(trust, PluginTrust::BuiltIn | PluginTrust::AdminTrusted) {
        return Err(browser_unavailable(
            "browser session requires built-in or admin-trusted plugin",
        ));
    }
    let cap = match purpose {
        BrowserPurpose::Search => "browser:search",
        BrowserPurpose::Maintenance => "browser:maintenance",
    };
    if !ports.authorized(inv, cap) {
        return Err(api_err(
            ErrorCode::PermissionDenied,
            &format!("missing {cap} grant"),
        ));
    }
    Ok(())
}

fn load_gated_browser_site(
    ctx: &ActiveInvocation,
    inv: &Invocation,
    purpose: BrowserPurpose,
) -> Result<
    (
        SiteId,
        store::SiteObservation,
        String,
        store::plugins::PluginStateAuthority,
    ),
    ApiError,
> {
    let ActiveAuth::Runtime {
        authority,
        invocation_site,
        ..
    } = &ctx.auth
    else {
        return Err(api_err(
            ErrorCode::WrongContext,
            "browser port unavailable in lifecycle mode",
        ));
    };
    ctx.deps
        .store
        .validate_plugin_state_authority(authority)
        .map_err(map_store_error)?;
    let site_id = authority
        .site_id()
        .or_else(|| invocation_site.as_ref().map(|(id, _)| *id))
        .ok_or_else(|| {
            api_err(
                ErrorCode::WrongContext,
                "browser session requires bound site_id",
            )
        })?;
    let obs = ctx
        .deps
        .store
        .observe_site(site_id)
        .map_err(map_store_error)?
        .ok_or_else(|| api_err(ErrorCode::NotFound, "bound site not found"))?;
    if !obs.site().enabled {
        return Err(api_err(
            ErrorCode::StaleGeneration,
            "bound site is disabled",
        ));
    }
    let current_epoch = obs.credential_epoch().storage_key().to_string();
    super::ports::validate_invocation_site_version(inv, &obs)?;
    if obs
        .site()
        .proxy
        .as_deref()
        .is_some_and(|p| !p.trim().is_empty())
    {
        return Err(ApiError {
            code: ErrorCode::Unsupported,
            message: "browser session cannot run on site with proxy".into(),
            detail: Some(ErrorDetail::UnsupportedRoute),
            retry_after_ms: None,
            operation_id: None,
        });
    }
    if !ctx.deps.browser.cdp_enabled().unwrap_or(false) {
        return Err(browser_unavailable("global CDP browser is disabled"));
    }
    let site_gate_ok = match purpose {
        BrowserPurpose::Search => obs.site().browser_search,
        BrowserPurpose::Maintenance => obs.site().maintenance_via == MaintenanceVia::Browser,
    };
    if !site_gate_ok {
        return Err(browser_unavailable(
            "site browser policy disabled for purpose",
        ));
    }
    Ok((site_id, obs, current_epoch, authority.clone()))
}

pub(super) fn open_browser_session(
    ports: &StoreHostPorts,
    inv: &Invocation,
    purpose: BrowserPurpose,
) -> Result<Box<dyn BrowserSessionPort>, ApiError> {
    if inv.role == GuestRole::Lifecycle {
        return Err(api_err(
            ErrorCode::WrongContext,
            "browser port is forbidden during lifecycle validation",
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
    let role_ok = matches!(
        (inv.role, purpose),
        (GuestRole::Indexer, BrowserPurpose::Search)
            | (GuestRole::Maintenance, BrowserPurpose::Maintenance)
    );
    if !role_ok {
        return Err(api_err(
            ErrorCode::WrongContext,
            "browser purpose does not match invocation role",
        ));
    }

    let ctx = ports.lookup(inv)?;
    let ctx_role_ok = matches!(
        (ctx.role, purpose),
        (
            super::effect::PluginInvocationRole::Indexer,
            BrowserPurpose::Search
        ) | (
            super::effect::PluginInvocationRole::Maintenance,
            BrowserPurpose::Maintenance
        )
    );
    if !ctx_role_ok {
        return Err(api_err(
            ErrorCode::WrongContext,
            "browser purpose does not match invocation role",
        ));
    }
    check_browser_trust_and_grant(ports, &ctx, inv, purpose)?;
    let (site_id, obs, current_epoch, authority) = load_gated_browser_site(&ctx, inv, purpose)?;

    let site_norm = validate_browser_site_target(&ctx, &obs)?;
    let mut lease = ctx
        .deps
        .browser
        .open_plugin_session(&obs.site().url, obs.site().cdp_url.as_deref(), inv.deadline)
        .map_err(map_browser_err)?;

    if let Some(cookie) = obs
        .site()
        .cookie
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        && let Err(err) = lease.set_cookies(&obs.site().url, cookie)
    {
        let _ = lease.close_verified();
        return Err(map_browser_err(err));
    }

    Ok(Box::new(ObscuraBrowserSession {
        ports: Arc::new(ports.clone_handle()),
        store: ctx.deps.store.clone(),
        authority,
        site_id,
        site_url: obs.site().url.clone(),
        site_origin: site_norm.origin,
        credential_epoch: current_epoch,
        site_revision: inv.site_revision,
        purpose,
        deadline: inv.deadline,
        invocation: inv.clone(),
        lease,
        next_seq: 1,
        element_handles: HashMap::new(),
        nav_responses: HashMap::new(),
        post_nav_or_click: false,
        has_navigated: false,
    }))
}

fn blocked_browser_addr(msg: impl Into<String>) -> ApiError {
    ApiError {
        code: ErrorCode::PermissionDenied,
        message: msg.into(),
        detail: Some(ErrorDetail::BlockedAddress),
        retry_after_ms: None,
        operation_id: None,
    }
}

pub(super) struct BlockedCdpTargets {
    pub(super) host_ports: Vec<(String, u16)>,
}

impl BlockedCdpTargets {
    pub(super) fn matches_target(&self, target: &net_guard::NormalizedTarget) -> bool {
        let host_lc = target
            .origin
            .host
            .trim_end_matches('.')
            .to_ascii_lowercase();
        self.host_ports
            .iter()
            .any(|(cdp_host, cdp_port)| *cdp_port == target.port && *cdp_host == host_lc)
    }
}

pub(super) fn block_downloader_endpoints_in_policy(
    mut policy: net_guard::TargetPolicy,
    blocked: &mut BlockedCdpTargets,
    store: &store::Store,
    downloader: Option<&dyn downloader::Downloader>,
    resolver: &dyn net_guard::DnsResolver,
) -> (net_guard::TargetPolicy, BlockedCdpTargets) {
    let mut raw_urls: Vec<String> = match store.list_downloaders() {
        Ok(rows) => rows
            .into_iter()
            .map(|r| r.url)
            .filter(|u| !u.trim().is_empty())
            .collect(),
        Err(error) => {
            tracing::warn!(%error, "读取下载器列表以屏蔽下载器端点失败");
            Vec::new()
        }
    };
    if let Some(dl) = downloader {
        if let Some(dyn_dl) = dl
            .as_any()
            .and_then(|a| a.downcast_ref::<crate::dynamic_downloader::DynamicDownloader>())
        {
            if let Some(url) = dyn_dl.env().qb_url.as_deref()
                && !url.trim().is_empty()
            {
                raw_urls.push(url.to_string());
            }
        } else if let Some(ep) = dl.endpoint() {
            let stripped = ep
                .strip_prefix("qbittorrent|")
                .or_else(|| ep.strip_prefix("transmission|"))
                .unwrap_or(&ep);
            if !stripped.trim().is_empty() {
                raw_urls.push(stripped.to_string());
            }
        }
    }
    policy = block_endpoint_urls_in_policy(policy, &mut blocked.host_ports, raw_urls, resolver);
    (
        policy,
        BlockedCdpTargets {
            host_ports: std::mem::take(&mut blocked.host_ports),
        },
    )
}

fn block_endpoint_urls_in_policy(
    mut policy: net_guard::TargetPolicy,
    host_ports: &mut Vec<(String, u16)>,
    raw_endpoints: Vec<String>,
    resolver: &dyn net_guard::DnsResolver,
) -> net_guard::TargetPolicy {
    for raw in raw_endpoints {
        let Some(norm) = normalize_cdp_endpoint(&raw) else {
            continue;
        };
        let host_lc = norm.origin.host.trim_end_matches('.').to_ascii_lowercase();
        let hp = (host_lc.clone(), norm.port);
        if !host_ports.contains(&hp) {
            host_ports.push(hp);
        }
        if let Some(ip) = norm.host_is_ip {
            policy = block_cdp_ip(policy, ip, norm.port);
        } else if host_lc == "localhost" || host_lc.ends_with(".localhost") {
            policy = block_loopback_port(policy, norm.port);
        } else if let Ok(ips) = resolver.resolve(
            &norm.host_ascii,
            norm.port,
            std::time::Duration::from_millis(500),
        ) {
            for ip in ips {
                policy = block_cdp_ip(policy, ip, norm.port);
            }
        }
    }
    policy
}

pub(super) fn block_cdp_endpoints_in_policy(
    policy: net_guard::TargetPolicy,
    browser: &indexer::Browser,
    store: Option<&store::Store>,
    extra_site_cdp: Option<&str>,
    resolver: &dyn net_guard::DnsResolver,
) -> (net_guard::TargetPolicy, BlockedCdpTargets) {
    let mut raw_endpoints: Vec<String> = Vec::new();
    if let Ok(cfg) = browser.effective_config() {
        if let Some(ep) = cfg.endpoint.as_deref()
            && !ep.trim().is_empty()
        {
            raw_endpoints.push(ep.to_string());
        }
        if let Some(ep) = cfg.managed_endpoint.as_deref()
            && !ep.trim().is_empty()
        {
            raw_endpoints.push(ep.to_string());
        }
    }
    if let Some(store) = store {
        match store.list_sites() {
            Ok(sites) => {
                for site in sites {
                    if let Some(ep) = site.cdp_url.as_deref()
                        && !ep.trim().is_empty()
                    {
                        raw_endpoints.push(ep.to_string());
                    }
                }
            }
            Err(error) => {
                tracing::warn!(%error, "读取站点列表以屏蔽 CDP 端点失败，继续屏蔽全局与当前站点 CDP");
            }
        }
    }
    if let Some(ep) = extra_site_cdp
        && !ep.trim().is_empty()
    {
        raw_endpoints.push(ep.to_string());
    }
    let mut host_ports: Vec<(String, u16)> = Vec::new();
    let policy = block_endpoint_urls_in_policy(policy, &mut host_ports, raw_endpoints, resolver);
    (policy, BlockedCdpTargets { host_ports })
}

fn block_cdp_ip(
    mut policy: net_guard::TargetPolicy,
    ip: IpAddr,
    port: u16,
) -> net_guard::TargetPolicy {
    policy = policy.with_blocked_self(SocketAddr::new(ip, port));
    if ip.is_loopback() {
        policy = block_loopback_port(policy, port);
    }
    policy
}

fn block_loopback_port(mut policy: net_guard::TargetPolicy, port: u16) -> net_guard::TargetPolicy {
    policy = policy.with_blocked_self(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    policy.with_blocked_self(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port))
}

fn normalize_cdp_endpoint(raw: &str) -> Option<net_guard::NormalizedTarget> {
    let parsed = url::Url::parse(raw.trim()).ok()?;
    let scheme = match parsed.scheme() {
        "ws" => "http",
        "wss" => "https",
        other => other,
    };
    let host = parsed.host_str()?;
    let bare = match parsed.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    };
    net_guard::normalize_url(&bare, true).ok()
}

fn is_rfc2606_test_host(host_lc: &str) -> bool {
    matches!(host_lc, "example" | "invalid" | "test")
        || host_lc.ends_with(".example")
        || host_lc.ends_with(".invalid")
        || host_lc.ends_with(".test")
}

fn validate_browser_site_target(
    ctx: &ActiveInvocation,
    obs: &store::SiteObservation,
) -> Result<net_guard::NormalizedTarget, ApiError> {
    validate_browser_site_target_with_resolver(ctx, obs, &net_guard::SystemDnsResolver)
}

pub(super) fn validate_browser_site_target_with_resolver(
    ctx: &ActiveInvocation,
    obs: &store::SiteObservation,
    resolver: &dyn net_guard::DnsResolver,
) -> Result<net_guard::NormalizedTarget, ApiError> {
    let site_url = &obs.site().url;
    let site_norm = net_guard::normalize_url(site_url, true).map_err(|e| match e {
        net_guard::NetGuardError::BlockedAddress(msg) => blocked_browser_addr(msg),
        other => browser_unavailable(&other.to_string()),
    })?;
    let host_lc = site_norm
        .origin
        .host
        .trim_end_matches('.')
        .to_ascii_lowercase();

    let mut policy = ctx
        .deps
        .plugin_http_policy_override
        .clone()
        .unwrap_or_else(|| {
            net_guard::TargetPolicy::production().with_benchmark_fake_ip_domains(true)
        });
    if let Some(self_addr) = ctx.deps.self_listen {
        policy = policy.with_blocked_self(self_addr);
    }
    let (next_policy, mut blocked_cdp) = block_cdp_endpoints_in_policy(
        policy,
        &ctx.deps.browser,
        Some(ctx.deps.store.as_ref()),
        obs.site().cdp_url.as_deref(),
        resolver,
    );
    if blocked_cdp.matches_target(&site_norm) {
        return Err(blocked_browser_addr("browser target matches CDP endpoint"));
    }
    let (next_policy, blocked_all) = block_downloader_endpoints_in_policy(
        next_policy,
        &mut blocked_cdp,
        ctx.deps.store.as_ref(),
        Some(ctx.deps.downloader.as_ref()),
        resolver,
    );
    policy = next_policy;
    if blocked_all.matches_target(&site_norm) {
        return Err(blocked_browser_addr(
            "browser target matches downloader endpoint",
        ));
    }

    policy.validate_target(&site_norm).map_err(|e| match e {
        net_guard::NetGuardError::BlockedAddress(msg) => blocked_browser_addr(msg),
        other => blocked_browser_addr(other.to_string()),
    })?;
    if let Some(ip) = site_norm.host_is_ip {
        policy
            .validate_socket_addr(&site_norm, SocketAddr::new(ip, site_norm.port))
            .map_err(|e| match e {
                net_guard::NetGuardError::BlockedAddress(msg) => blocked_browser_addr(msg),
                other => blocked_browser_addr(other.to_string()),
            })?;
    } else {
        validate_browser_hostname_target(&site_norm, &host_lc, &policy, ctx, resolver)?;
    }
    Ok(site_norm)
}

fn validate_browser_hostname_target(
    site_norm: &net_guard::NormalizedTarget,
    host_lc: &str,
    policy: &net_guard::TargetPolicy,
    ctx: &ActiveInvocation,
    resolver: &dyn net_guard::DnsResolver,
) -> Result<(), ApiError> {
    let is_localhost = host_lc == "localhost" || host_lc.ends_with(".localhost");
    let is_non_public_name = host_lc.ends_with(".local")
        || host_lc.ends_with(".internal")
        || (!is_localhost && !host_lc.contains('.'));
    if is_non_public_name || (is_localhost && ctx.deps.plugin_http_policy_override.is_none()) {
        return Err(blocked_browser_addr(format!(
            "private hostname `{}:{}` is blocked",
            site_norm.origin.host, site_norm.port
        )));
    }
    if is_localhost {
        for ip in [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ] {
            let sock = SocketAddr::new(ip, site_norm.port);
            if policy.is_self_blocked(sock) {
                return Err(blocked_browser_addr(format!(
                    "self or CDP address `{sock}` is blocked"
                )));
            }
        }
        let v4_ok = policy
            .validate_socket_addr(
                site_norm,
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), site_norm.port),
            )
            .is_ok();
        let v6_ok = policy
            .validate_socket_addr(
                site_norm,
                SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), site_norm.port),
            )
            .is_ok();
        if !v4_ok && !v6_ok {
            return Err(blocked_browser_addr(format!(
                "loopback hostname `{}:{}` is blocked",
                site_norm.origin.host, site_norm.port
            )));
        }
        return Ok(());
    }

    match resolver.resolve(
        &site_norm.host_ascii,
        site_norm.port,
        policy.limits.resolve_timeout,
    ) {
        Ok(ips) if ips.is_empty() => Err(blocked_browser_addr(format!(
            "dns returned no addresses for `{}`",
            site_norm.host_ascii
        ))),
        Ok(ips) => {
            for ip in ips {
                policy
                    .validate_socket_addr(site_norm, SocketAddr::new(ip, site_norm.port))
                    .map_err(|e| match e {
                        net_guard::NetGuardError::BlockedAddress(msg) => blocked_browser_addr(msg),
                        other => blocked_browser_addr(other.to_string()),
                    })?;
            }
            Ok(())
        }
        Err(err) if is_rfc2606_test_host(host_lc) => {
            tracing::debug!(
                host = %site_norm.host_ascii,
                error = %err,
                "Allowing unresolved RFC 2606 test host during browser target validation"
            );
            Ok(())
        }
        Err(err) => Err(ApiError {
            code: ErrorCode::Upstream,
            message: format!("browser target dns resolution failed: {err}"),
            detail: Some(ErrorDetail::Upstream(UpstreamKind::Network)),
            retry_after_ms: None,
            operation_id: None,
        }),
    }
}

fn browser_unavailable(msg: &str) -> ApiError {
    ApiError {
        code: ErrorCode::Unsupported,
        message: msg.into(),
        detail: Some(ErrorDetail::BrowserIsolationUnavailable),
        retry_after_ms: None,
        operation_id: None,
    }
}

fn map_browser_err(err: PluginBrowserError) -> ApiError {
    match err.kind {
        PluginBrowserErrorKind::Busy => api_err(ErrorCode::Busy, &err.message),
        PluginBrowserErrorKind::Incompatible | PluginBrowserErrorKind::Setup => {
            browser_unavailable(&err.message)
        }
        PluginBrowserErrorKind::InvalidArgument => {
            api_err(ErrorCode::InvalidArgument, &err.message)
        }
        PluginBrowserErrorKind::NotFound => api_err(ErrorCode::NotFound, &err.message),
        PluginBrowserErrorKind::PostNavUnknown => api_err(ErrorCode::UnknownOutcome, &err.message),
        PluginBrowserErrorKind::Transport => ApiError {
            code: ErrorCode::Upstream,
            message: err.message,
            detail: Some(ErrorDetail::Upstream(UpstreamKind::Network)),
            retry_after_ms: None,
            operation_id: None,
        },
    }
}

#[cfg(test)]
mod dns_ssrf_tests {
    use super::*;
    use std::time::Duration;

    #[derive(Debug)]
    struct MapDnsResolver(HashMap<String, Result<Vec<IpAddr>, String>>);

    impl net_guard::DnsResolver for MapDnsResolver {
        fn resolve(
            &self,
            host: &str,
            _port: u16,
            _timeout: Duration,
        ) -> Result<Vec<IpAddr>, net_guard::NetGuardError> {
            match self.0.get(&host.to_ascii_lowercase()) {
                Some(Ok(ips)) => Ok(ips.clone()),
                Some(Err(msg)) => Err(net_guard::NetGuardError::Transport(msg.clone())),
                None => Err(net_guard::NetGuardError::Transport("nxdomain".into())),
            }
        }
    }

    struct NoopFetcher;
    impl indexer::Fetcher for NoopFetcher {
        fn fetch(&self, _: &indexer::FetchRequest) -> Result<String, indexer::IndexerError> {
            Err(indexer::IndexerError::Fetch("noop".into()))
        }
    }

    fn make_ctx_and_obs(
        url: &str,
        policy_override: Option<net_guard::TargetPolicy>,
    ) -> (tempfile::TempDir, ActiveInvocation, store::SiteObservation) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::Store::open(dir.path().join("data")).unwrap());
        let dl = Arc::new(downloader::MemoryDownloader::new(dir.path().join("dl")));
        let mut state = crate::ApiState::new_arc(
            store.clone(),
            "tok".into(),
            indexer::RegistrySnapshot::builtin().unwrap(),
            Arc::new(NoopFetcher),
            dl,
        )
        .unwrap();
        if let Some(pol) = policy_override {
            state = state.with_plugin_http_policy_override(pol);
        }
        let sid = SiteId::new();
        let site = domain::Site {
            id: sid,
            name: "DnsTest".into(),
            url: url.into(),
            profile_id: "p".into(),
            cookie: None,
            api_key: None,
            rss_url: None,
            proxy: None,
            rate_limit_per_minute: None,
            cdp_url: None,
            downloader_id: None,
            enabled: true,
            maintenance_via: MaintenanceVia::Http,
            browser_search: true,
            timezone: "UTC".into(),
        };
        store.insert_site(&site).unwrap();
        let obs = store.observe_site(sid).unwrap().unwrap();
        let ctx = ActiveInvocation {
            deps: super::super::ports::HostDeps::from_state(&state),
            auth: ActiveAuth::Lifecycle {
                plugin_id: "org.example.dns".into(),
                config: None,
            },
            subject: store::plugins::PluginSubject::User(domain::UserId::new()),
            cause: store::plugins::PluginCommandCause::root("dns-test"),
            role: super::super::effect::PluginInvocationRole::Indexer,
            manifest_http: Arc::new(Vec::new()),
            max_response_bytes: None,
            max_io_ms: None,
            delivered_event_id: None,
        };
        (dir, ctx, obs)
    }

    #[test]
    fn browser_target_dns_resolution_blocks_private_loopback_metadata_and_mixed_ips() {
        let mut map = HashMap::new();
        map.insert(
            "rebind-loopback.org".into(),
            Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]),
        );
        map.insert(
            "rebind-rfc1918.org".into(),
            Ok(vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))]),
        );
        map.insert(
            "rebind-meta.org".into(),
            Ok(vec![IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))]),
        );
        map.insert(
            "mixed-public-private.org".into(),
            Ok(vec![
                IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)),
            ]),
        );
        map.insert(
            "rebind.example".into(),
            Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]),
        );
        map.insert(
            "public-site.org".into(),
            Ok(vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))]),
        );
        map.insert(
            "fakeip-site.org".into(),
            Ok(vec![IpAddr::V4(Ipv4Addr::new(198, 18, 0, 22))]),
        );
        let resolver = MapDnsResolver(map);

        for url in [
            "https://rebind-loopback.org/",
            "https://rebind-rfc1918.org/",
            "https://rebind-meta.org/",
            "https://mixed-public-private.org/",
            "https://rebind.example/",
        ] {
            let (_d, ctx, obs) = make_ctx_and_obs(url, None);
            let err =
                validate_browser_site_target_with_resolver(&ctx, &obs, &resolver).unwrap_err();
            assert_eq!(err.code, ErrorCode::PermissionDenied, "{url}: {err:?}");
            assert_eq!(
                err.detail,
                Some(ErrorDetail::BlockedAddress),
                "{url}: {err:?}"
            );
        }

        // Public IP and Fake-IP (under default production policy) are allowed.
        for url in ["https://public-site.org/", "https://fakeip-site.org/"] {
            let (_d, ctx, obs) = make_ctx_and_obs(url, None);
            assert!(
                validate_browser_site_target_with_resolver(&ctx, &obs, &resolver).is_ok(),
                "{url} must be allowed"
            );
        }

        // Test loopback override is respected for resolved loopback target.
        let lb_policy = net_guard::TargetPolicy::production()
            .with_test_loopback_socket(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8443));
        let (_d, ctx_lb, obs_lb) =
            make_ctx_and_obs("https://rebind-loopback.org:8443/", Some(lb_policy));
        assert!(validate_browser_site_target_with_resolver(&ctx_lb, &obs_lb, &resolver).is_ok());

        // Real unresolvable domain fails closed with Upstream; RFC 2606 .example tolerates offline NXDOMAIN.
        let (_d, ctx_nx, obs_nx) = make_ctx_and_obs("https://does-not-exist.org/", None);
        let err_nx =
            validate_browser_site_target_with_resolver(&ctx_nx, &obs_nx, &resolver).unwrap_err();
        assert_eq!(err_nx.code, ErrorCode::Upstream);

        let (_d, ctx_ex, obs_ex) = make_ctx_and_obs("https://offline.example/", None);
        assert!(validate_browser_site_target_with_resolver(&ctx_ex, &obs_ex, &resolver).is_ok());
    }
}
