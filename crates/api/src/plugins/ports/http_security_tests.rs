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

#[test]
fn downloader_endpoints_are_blocked_in_base_policy() {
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
    let dl_id = domain::DownloaderId::new();
    store
        .insert_downloader(&store::DownloaderRow {
            id: dl_id,
            name: "qBit".into(),
            kind: "qbittorrent".into(),
            url: "http://192.168.10.30:8080".into(),
            username: None,
            password: None,
            api_key: Some("secret".into()),
            category: None,
            path_maps: vec![],
            is_default: true,
            enabled: true,
        })
        .unwrap();
    let ctx = ActiveInvocation {
        deps: super::super::HostDeps::from_state(&state),
        auth: ActiveAuth::Lifecycle {
            plugin_id: "org.example.dlblock".into(),
            config: None,
        },
        subject: store::plugins::PluginSubject::User(domain::UserId::new()),
        cause: store::plugins::PluginCommandCause::root("dl-block"),
        role: crate::plugins::PluginInvocationRole::Task,
        manifest_http: std::sync::Arc::new(Vec::new()),
        max_response_bytes: None,
        max_io_ms: None,
        delivered_event_id: None,
    };
    let (policy, blocked) = base_policy(&ctx, None);
    let sock = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 10, 30)), 8080);
    assert!(
        policy.is_self_blocked(sock),
        "downloader endpoint socket must be blocked in plugin HTTP policy"
    );
    let target = normalize_url("http://192.168.10.30:8080/api/v2/app/version", true).unwrap();
    assert!(
        blocked.matches_target(&target),
        "downloader endpoint host:port must match blocked targets"
    );
}

#[test]
fn env_and_userinfo_downloader_endpoints_are_blocked_in_base_policy() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = std::sync::Arc::new(store::Store::open(dir.path().join("data")).unwrap());
    let env = crate::runtime_downloader::DownloaderEnv {
        qb_url: Some("http://user:pass@192.168.10.31:8081".into()),
        ..Default::default()
    };
    let dl: std::sync::Arc<dyn downloader::Downloader> = std::sync::Arc::new(
        crate::dynamic_downloader::DynamicDownloader::new(store.clone(), env, dir.path()),
    );
    let state = crate::management::ApiState::new_arc(
        store.clone(),
        "tok".into(),
        indexer::RegistrySnapshot::builtin().unwrap(),
        std::sync::Arc::new(super::super::tests::NoopFetcher),
        dl,
    )
    .unwrap();
    store
        .insert_downloader(&store::DownloaderRow {
            id: domain::DownloaderId::new(),
            name: "qBit-userinfo".into(),
            kind: "qbittorrent".into(),
            url: "http://user:pass@192.168.10.30:8080".into(),
            username: None,
            password: None,
            api_key: Some("secret".into()),
            category: None,
            path_maps: vec![],
            is_default: true,
            enabled: true,
        })
        .unwrap();
    let ctx = ActiveInvocation {
        deps: super::super::HostDeps::from_state(&state),
        auth: ActiveAuth::Lifecycle {
            plugin_id: "org.example.dlblock.userinfo".into(),
            config: None,
        },
        subject: store::plugins::PluginSubject::User(domain::UserId::new()),
        cause: store::plugins::PluginCommandCause::root("dl-block-userinfo"),
        role: crate::plugins::PluginInvocationRole::Task,
        manifest_http: std::sync::Arc::new(Vec::new()),
        max_response_bytes: None,
        max_io_ms: None,
        delivered_event_id: None,
    };
    let (policy, blocked) = base_policy(&ctx, None);
    let resolver = StaticResolver(vec![]);
    for (ip, port, url) in [
        (
            Ipv4Addr::new(192, 168, 10, 30),
            8080,
            "http://192.168.10.30:8080/api/v2/app/version",
        ),
        (
            Ipv4Addr::new(192, 168, 10, 31),
            8081,
            "http://192.168.10.31:8081/api/v2/app/version",
        ),
    ] {
        let sock = SocketAddr::new(IpAddr::V4(ip), port);
        assert!(
            policy.is_self_blocked(sock),
            "downloader endpoint `{sock}` must be blocked in plugin HTTP policy"
        );
        let target = normalize_url(url, true).unwrap();
        assert!(
            blocked.matches_target(&target),
            "downloader endpoint `{url}` must match blocked targets"
        );
        let sid = domain::SiteId::new();
        store
            .insert_site(&domain::Site {
                id: sid,
                name: format!("dl-browser-{port}"),
                url: url.into(),
                profile_id: "nexusphp".into(),
                cookie: None,
                api_key: None,
                rss_url: None,
                proxy: None,
                rate_limit_per_minute: None,
                cdp_url: None,
                downloader_id: None,
                enabled: true,
                maintenance_via: domain::MaintenanceVia::Http,
                browser_search: true,
                timezone: "UTC".into(),
            })
            .unwrap();
        let obs = store.observe_site(sid).unwrap().unwrap();
        let err = super::super::super::browser_adapter::validate_browser_site_target_with_resolver(
            &ctx, &obs, &resolver,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::PermissionDenied, "{url}: {err:?}");
        assert_eq!(
            err.detail,
            Some(ErrorDetail::BlockedAddress),
            "{url}: {err:?}"
        );
    }
}

#[test]
fn non_dynamic_downloader_endpoint_prefix_and_userinfo_are_blocked() {
    struct StubEndpointDownloader(String);
    impl downloader::Downloader for StubEndpointDownloader {
        fn submit_verified(
            &self,
            _: &downloader::SubmitPayload,
            _: &downloader::SubmitOptions,
        ) -> Result<downloader::ClientSubmitResult, downloader::DownloaderError> {
            Err(downloader::DownloaderError::Message("stub".into()))
        }
        fn completed_files(
            &self,
            _: &domain::Torrent,
        ) -> Result<Vec<std::path::PathBuf>, downloader::DownloaderError> {
            Ok(vec![])
        }
        fn endpoint(&self) -> Option<String> {
            Some(self.0.clone())
        }
    }
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = store::Store::open(dir.path().join("data")).unwrap();
    let resolver = StaticResolver(vec![]);
    for (endpoint, ip, port) in [
        (
            "qbittorrent|http://user:pass@192.168.10.32:8082",
            Ipv4Addr::new(192, 168, 10, 32),
            8082,
        ),
        (
            "transmission|http://user:pass@192.168.10.33:9091",
            Ipv4Addr::new(192, 168, 10, 33),
            9091,
        ),
    ] {
        let dl = StubEndpointDownloader(endpoint.into());
        let mut blocked = super::super::super::browser_adapter::BlockedCdpTargets {
            host_ports: Vec::new(),
        };
        let (policy, blocked) =
            super::super::super::browser_adapter::block_downloader_endpoints_in_policy(
                TargetPolicy::production(),
                &mut blocked,
                &store,
                Some(&dl),
                &resolver,
            );
        assert!(
            policy.is_self_blocked(SocketAddr::new(IpAddr::V4(ip), port)),
            "{endpoint} must be blocked"
        );
        let target = normalize_url(&format!("http://{ip}:{port}/"), true).unwrap();
        assert!(blocked.matches_target(&target), "{endpoint} must match");
    }
}

#[test]
fn http_timeouts_clamped_to_deadline_and_manifest_io_ms() {
    let mut policy = TargetPolicy::production();
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    clamp_policy_timeouts(&mut policy, deadline, Some(200)).unwrap();
    let max_200 = std::time::Duration::from_millis(200);
    assert!(policy.limits.global_timeout <= max_200);
    assert!(policy.limits.connect_timeout <= max_200);
    assert!(policy.limits.resolve_timeout <= max_200);

    let expired = std::time::Instant::now() - std::time::Duration::from_millis(1);
    let err = clamp_policy_timeouts(&mut policy, expired, Some(5_000)).unwrap_err();
    assert_eq!(err.code, ErrorCode::DeadlineExceeded);
}
