use super::*;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

#[derive(Debug)]
struct StaticResolver(Vec<(String, Vec<IpAddr>)>);
impl net_guard::DnsResolver for StaticResolver {
    fn resolve(
        &self,
        host: &str,
        _port: u16,
        _timeout: std::time::Duration,
    ) -> Result<Vec<IpAddr>, NetGuardError> {
        Ok(self
            .0
            .iter()
            .find(|(h, _)| h.eq_ignore_ascii_case(host))
            .map(|(_, ips)| ips.clone())
            .unwrap_or_default())
    }
}

#[test]
fn cdp_endpoints_are_blocked_in_plugin_http_policy() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = store::Store::open(dir.path()).unwrap();
    store
        .insert_site(&domain::Site {
            id: domain::SiteId::new(),
            name: "SiteCdp".into(),
            url: "https://pt.example/".into(),
            profile_id: "nexusphp".into(),
            cookie: None,
            api_key: None,
            rss_url: None,
            proxy: None,
            rate_limit_per_minute: None,
            cdp_url: Some("http://chrome-sidecar:9555".into()),
            downloader_id: None,
            enabled: true,
            maintenance_via: domain::MaintenanceVia::Http,
            browser_search: false,
            timezone: "UTC".into(),
        })
        .unwrap();
    let cfg = indexer::BrowserConfig {
        enabled: true,
        endpoint: Some("http://127.0.0.1:9222".into()),
        managed_endpoint: Some("http://localhost:9333".into()),
    };
    let browser = indexer::Browser::new(cfg);
    let resolver = StaticResolver(vec![(
        "chrome-sidecar".into(),
        vec![IpAddr::V4(Ipv4Addr::new(172, 18, 0, 5))],
    )]);
    let (policy, blocked_cdp) = super::super::super::browser_adapter::block_cdp_endpoints_in_policy(
        TargetPolicy::production(),
        &browser,
        Some(&store),
        Some("http://192.168.10.20:9444"),
        &resolver,
    );
    assert!(policy.is_self_blocked(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9222)));
    assert!(policy.is_self_blocked(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 9222)));
    assert!(policy.is_self_blocked(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9333)));
    assert!(policy.is_self_blocked(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 9333)));
    assert!(policy.is_self_blocked(SocketAddr::new(
        IpAddr::V4(Ipv4Addr::new(192, 168, 10, 20)),
        9444
    )));
    assert!(policy.is_self_blocked(SocketAddr::new(
        IpAddr::V4(Ipv4Addr::new(172, 18, 0, 5)),
        9555
    )));
    let host_target = normalize_url("http://chrome-sidecar:9555/json/list", true).unwrap();
    assert!(blocked_cdp.matches_target(&host_target));
}

#[test]
fn manifest_http_cannot_get_private_exception_for_blocked_cdp_endpoints() {
    let cfg = indexer::BrowserConfig {
        enabled: true,
        endpoint: Some("http://127.0.0.1:9222".into()),
        managed_endpoint: Some("http://localhost:9333".into()),
    };
    let browser = indexer::Browser::new(cfg);
    let resolver = StaticResolver(vec![]);
    let (policy, _) = super::super::super::browser_adapter::block_cdp_endpoints_in_policy(
        TargetPolicy::production().with_benchmark_fake_ip_domains(true),
        &browser,
        None,
        Some("http://192.168.10.20:9444"),
        &resolver,
    );
    for raw in [
        "http://127.0.0.1:9222",
        "http://127.0.0.1:9333",
        "http://[::1]:9333",
        "http://192.168.10.20:9444",
    ] {
        let dest_norm = normalize_url(raw, true).unwrap();
        assert!(
            crate::http_fetcher::private_endpoint_exception_for_norm(
                &dest_norm,
                &policy,
                vec!["/".into()],
            )
            .is_none(),
            "CDP endpoint `{raw}` must never receive a PrivateEndpointException"
        );
    }
}
