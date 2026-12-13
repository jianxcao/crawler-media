use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener};

use hooks::{HttpPost, PluginError};

use super::AttendanceHttp;

fn loopback_http(addr: SocketAddr) -> AttendanceHttp {
    AttendanceHttp {
        policy: net_guard::TargetPolicy::production().with_test_loopback_socket(addr),
    }
}

#[test]
fn attendance_http_post_302_to_dead_port_returns_unknown_outcome_while_hop0_returns_fetch() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 1024];
        let _ = stream.read(&mut buf);
        drop(listener);
        let _ = stream.write_all(
            b"HTTP/1.1 302 Found\r\nLocation: /done\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        let _ = stream.flush();
        drop(stream);
    });

    let err_redirect = loopback_http(addr)
        .post(&format!("http://{addr}/attendance.php"), "a=1", None, None)
        .unwrap_err();
    srv.join().unwrap();
    assert!(
        matches!(err_redirect, PluginError::UnknownOutcome(_)),
        "POST -> 302 -> ConnectionRefused must return UnknownOutcome, got {err_redirect:?}"
    );

    let dead = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_addr = dead.local_addr().unwrap();
    drop(dead);
    let err_hop0 = loopback_http(dead_addr)
        .post(
            &format!("http://{dead_addr}/attendance.php"),
            "a=1",
            None,
            None,
        )
        .unwrap_err();
    assert!(
        matches!(err_hop0, PluginError::Fetch(_)),
        "Hop-0 POST -> ConnectionRefused must return Fetch, got {err_hop0:?}"
    );
}

fn spawn_single_response(response: Vec<u8>) -> (SocketAddr, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 2048];
        let _ = stream.read(&mut buf);
        let _ = stream.write_all(&response);
        let _ = stream.flush();
        drop(stream);
    });
    (addr, handle)
}

#[test]
fn attendance_http_hop0_post_500_returns_unknown_outcome() {
    let (addr, srv) = spawn_single_response(
        b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\noops"
            .to_vec(),
    );
    let err = loopback_http(addr)
        .post(&format!("http://{addr}/attendance.php"), "a=1", None, None)
        .unwrap_err();
    srv.join().unwrap();
    assert!(
        matches!(err, PluginError::UnknownOutcome(_)),
        "hop-0 POST -> HTTP 500 must return UnknownOutcome, got {err:?}"
    );
}

#[test]
fn attendance_http_hop0_post_403_challenge_returns_fetch_while_plain_403_returns_unknown_outcome() {
    let challenge_body = r#"<div id="cf-challenge-running">Checking your browser</div>"#;
    let challenge_resp = format!(
        "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{challenge_body}",
        challenge_body.len()
    );
    let (addr_c, srv_c) = spawn_single_response(challenge_resp.into_bytes());
    let err_c = loopback_http(addr_c)
        .post(
            &format!("http://{addr_c}/attendance.php"),
            "a=1",
            None,
            None,
        )
        .unwrap_err();
    srv_c.join().unwrap();
    assert!(
        matches!(err_c, PluginError::Fetch(ref msg) if msg.contains("验证码") || msg.contains("登录表单")),
        "hop-0 POST -> 403 CF challenge must return challenge Fetch, got {err_c:?}"
    );

    let (addr_p, srv_p) = spawn_single_response(
        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 9\r\nConnection: close\r\n\r\nForbidden"
            .to_vec(),
    );
    let err_p = loopback_http(addr_p)
        .post(
            &format!("http://{addr_p}/attendance.php"),
            "a=1",
            None,
            None,
        )
        .unwrap_err();
    srv_p.join().unwrap();
    assert!(
        matches!(err_p, PluginError::UnknownOutcome(_)),
        "hop-0 POST -> plain 403 must return UnknownOutcome, got {err_p:?}"
    );
}

#[test]
fn attendance_http_get_500_with_logout_link_returns_fetch_and_503_challenge_surfaces_challenge() {
    let body_500 = r#"<html><a href="logout.php">Logout</a><p>Server Error</p></html>"#;
    let resp_500 = format!(
        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_500}",
        body_500.len()
    );
    let (addr_500, srv_500) = spawn_single_response(resp_500.into_bytes());
    let err_500 = loopback_http(addr_500)
        .get(&format!("http://{addr_500}/index.php"), Some("uid=1"), None)
        .unwrap_err();
    srv_500.join().unwrap();
    assert!(
        matches!(err_500, PluginError::Fetch(_)),
        "GET -> 500 with logout.php must return Fetch (never Ok), got {err_500:?}"
    );

    let body_503 = "<html><title>Just a moment...</title></html>";
    let resp_503 = format!(
        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_503}",
        body_503.len()
    );
    let (addr_503, srv_503) = spawn_single_response(resp_503.into_bytes());
    let err_503 = loopback_http(addr_503)
        .get(&format!("http://{addr_503}/index.php"), Some("uid=1"), None)
        .unwrap_err();
    srv_503.join().unwrap();
    assert!(
        matches!(err_503, PluginError::Fetch(ref msg) if msg.contains("验证码") || msg.contains("登录表单")),
        "GET -> 503 challenge must surface challenge Fetch, got {err_503:?}"
    );
}

#[test]
fn resolve_attendance_redirect_https_downgrade_respects_mutating_sent() {
    let current = net_guard::normalize_url("https://site.example/attendance.php", true).unwrap();
    let policy = net_guard::TargetPolicy::production();
    let mut headers = ureq::http::HeaderMap::new();
    headers.insert(
        "location",
        ureq::http::HeaderValue::from_static("http://site.example/done"),
    );

    let err_post =
        super::resolve_guarded_redirect(&current, &policy, &headers, 302, "POST", 0, true)
            .unwrap_err();
    assert!(
        matches!(err_post, PluginError::UnknownOutcome(_)),
        "https -> http downgrade with mutating_sent=true must return UnknownOutcome, got {err_post:?}"
    );

    let err_get =
        super::resolve_guarded_redirect(&current, &policy, &headers, 302, "GET", 0, false)
            .unwrap_err();
    assert!(
        matches!(err_get, PluginError::Fetch(_)),
        "https -> http downgrade with mutating_sent=false must return Fetch, got {err_get:?}"
    );
}

#[test]
fn attendance_http_post_302_to_get_500_returns_unknown_outcome() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = std::thread::spawn(move || {
        for idx in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let resp: &[u8] = if idx == 0 {
                b"HTTP/1.1 302 Found\r\nLocation: /done\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            } else {
                b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 3\r\nConnection: close\r\n\r\nerr"
            };
            let _ = stream.write_all(resp);
            let _ = stream.flush();
        }
    });
    let err = loopback_http(addr)
        .post(&format!("http://{addr}/attendance.php"), "a=1", None, None)
        .unwrap_err();
    srv.join().unwrap();
    assert!(
        matches!(err, PluginError::UnknownOutcome(_)),
        "POST -> 302 -> GET 500 must return UnknownOutcome, got {err:?}"
    );
}

#[test]
fn store_policies_enable_benchmark_fake_ip_and_sync_browser_user_agent() {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;

    use indexer::{FetchMethod, FetchRequest, Fetcher as _};

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(store::Store::open(dir.path().join("data")).unwrap());

    let site = domain::Site {
        id: domain::SiteId::new(),
        name: "HDArea".into(),
        url: "https://hdarea.club".into(),
        profile_id: "hdarea".into(),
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
        timezone: "Asia/Shanghai".into(),
    };

    let checkin_policy = super::site_target_policy_from_parts(None, None, &site, None);
    let fetcher = crate::http_fetcher::HttpFetcher::with_store(store.clone());
    let fetcher_policy = fetcher.policy_for_request("https://hdarea.club/torrents.php");

    let domain_target = net_guard::normalize_url("https://hdarea.club/torrents.php", true).unwrap();
    let fake_sock = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 18, 0, 32)), 443);
    let lan_sock = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 50, 2)), 443);
    let literal_target =
        net_guard::normalize_url("https://198.18.0.32/torrents.php", true).unwrap();

    for pol in [&checkin_policy, &fetcher_policy] {
        assert!(pol.validate_socket_addr(&domain_target, fake_sock).is_ok());
        assert!(pol.validate_socket_addr(&domain_target, lan_sock).is_err());
        assert!(
            pol.validate_socket_addr(&literal_target, fake_sock)
                .is_err()
        );
    }

    // Custom browser UA set in settings propagates to HttpFetcher & AttendanceHttp requests.
    let custom_ua = "Mozilla/5.0 (X11; Linux x86_64) Chrome/146.0.0.0 TestUA";
    store
        .put_setting(crate::settings_keys::GLOBAL_USER_AGENT, custom_ua)
        .unwrap();
    crate::user_agent::sync_user_agent(&store);
    assert_eq!(crate::http_fetcher::effective_site_user_agent(), custom_ua);

    let (addr_f, srv_f) = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let h = std::thread::spawn(move || {
            let mut captured = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                captured.push(String::from_utf8_lossy(&buf[..n]).into_owned());
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
                let _ = stream.flush();
            }
            captured
        });
        (addr, h)
    };

    let test_fetcher = crate::http_fetcher::HttpFetcher::with_policy(
        net_guard::TargetPolicy::production().with_test_loopback_socket(addr_f),
    );
    let body = test_fetcher
        .fetch(&FetchRequest {
            key: "ua-test".into(),
            url: format!("http://{addr_f}/index.php"),
            method: FetchMethod::Get,
            body: None,
            cookie: None,
            api_key: None,
            proxy: None,
            cdp_url: None,
        })
        .unwrap();
    assert_eq!(body, "ok");

    let att_resp = loopback_http(addr_f)
        .get(&format!("http://{addr_f}/attendance.php"), None, None)
        .unwrap();
    assert!(att_resp.ends_with("ok"));

    let reqs = srv_f.join().unwrap();
    for raw_req in &reqs {
        assert!(
            raw_req.contains(custom_ua),
            "expected User-Agent `{custom_ua}` in request headers, got: {raw_req}"
        );
    }

    // Restore process-wide ACTIVE_USER_AGENT cleanly so sibling unit tests are unaffected.
    store
        .put_setting(
            crate::settings_keys::GLOBAL_USER_AGENT,
            crate::user_agent::DEFAULT_USER_AGENT,
        )
        .unwrap();
    crate::user_agent::sync_user_agent(&store);
    assert_ne!(
        crate::http_fetcher::effective_site_user_agent(),
        crate::user_agent::DEFAULT_USER_AGENT
    );
}

#[test]
fn repo_http_policy_enables_benchmark_fake_ip_domains() {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(store::Store::open(dir.path().join("data")).unwrap());
    let dl = Arc::new(downloader::MemoryDownloader::new(dir.path().join("dl")));
    let snap = indexer::RegistrySnapshot::builtin().unwrap();
    let fetcher = Arc::new(crate::http_fetcher::HttpFetcher::new());
    let api_state =
        crate::ApiState::new_arc(store, "repo-policy-test".into(), snap, fetcher, dl).unwrap();
    let repo_policy =
        crate::plugins::repositories::build_repo_http_policy(&api_state, 2 * 1024 * 1024);

    let domain_target = net_guard::normalize_url(
        "https://raw.githubusercontent.com/org/repo/main/index.json",
        false,
    )
    .unwrap();
    let literal_target = net_guard::normalize_url("https://198.18.0.24/index.json", false).unwrap();
    let fake_sock = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 18, 0, 24)), 443);
    let lan_sock = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 50, 2)), 443);

    assert!(
        repo_policy
            .validate_socket_addr(&domain_target, fake_sock)
            .is_ok()
    );
    assert!(
        repo_policy
            .validate_socket_addr(&domain_target, lan_sock)
            .is_err()
    );
    assert!(
        repo_policy
            .validate_socket_addr(&literal_target, fake_sock)
            .is_err()
    );
}

#[test]
fn attendance_http_hop0_post_404_returns_fetch_while_redirect_then_404_returns_unknown_outcome() {
    let (addr_404, srv_404) = spawn_single_response(
        b"HTTP/1.1 404 Not Found\r\nContent-Length: 3\r\nConnection: close\r\n\r\n404".to_vec(),
    );
    let err_hop0 = loopback_http(addr_404)
        .post(
            &format!("http://{addr_404}/attendance.php"),
            "a=1",
            None,
            None,
        )
        .unwrap_err();
    srv_404.join().unwrap();
    assert!(
        matches!(err_hop0, PluginError::Fetch(_)),
        "hop-0 POST -> 404 must return Fetch so sites without attendance.php do not freeze unknown, got {err_hop0:?}"
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = std::thread::spawn(move || {
        for idx in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let resp: &[u8] = if idx == 0 {
                b"HTTP/1.1 302 Found\r\nLocation: /done\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            } else {
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 3\r\nConnection: close\r\n\r\n404"
            };
            let _ = stream.write_all(resp);
            let _ = stream.flush();
        }
    });
    let err_redirect = loopback_http(addr)
        .post(&format!("http://{addr}/attendance.php"), "a=1", None, None)
        .unwrap_err();
    srv.join().unwrap();
    assert!(
        matches!(err_redirect, PluginError::UnknownOutcome(_)),
        "POST -> 302 -> GET 404 must return UnknownOutcome, got {err_redirect:?}"
    );
}

#[test]
fn api_check_in_post_redirect_and_truncated_body_return_unknown_outcome_and_freeze_receipt() {
    use std::sync::Arc;

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(store::Store::open(dir.path().join("data")).unwrap());
    let dl = Arc::new(downloader::MemoryDownloader::new(dir.path().join("dl")));
    let snap = indexer::RegistrySnapshot::builtin().unwrap();
    let profile = snap.profile("hdarea").unwrap();
    let fetcher = Arc::new(crate::http_fetcher::HttpFetcher::with_store(store.clone()));
    let state =
        crate::ApiState::new_arc(store.clone(), "secret".into(), snap, fetcher, dl).unwrap();

    // 1. POST -> 302 -> dead port must return UnknownOutcome and freeze receipt as Unknown.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 2048];
        let _ = stream.read(&mut buf);
        drop(listener);
        let _ = stream.write_all(
            b"HTTP/1.1 302 Found\r\nLocation: /done\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        let _ = stream.flush();
    });
    let site = domain::Site {
        id: domain::SiteId::new(),
        name: "HDAreaRedirect".into(),
        url: format!("http://{addr}"),
        profile_id: "hdarea".into(),
        cookie: None,
        api_key: Some("0123456789abcdef0123456789abcdef".into()),
        rss_url: None,
        proxy: None,
        rate_limit_per_minute: None,
        cdp_url: None,
        downloader_id: None,
        enabled: true,
        maintenance_via: domain::MaintenanceVia::Http,
        browser_search: false,
        timezone: "UTC".into(),
    };
    store.insert_site(&site).unwrap();
    let observed = store.observe_site(site.id).unwrap().unwrap();
    let res = crate::site_maintenance::perform_check_in(&state, &observed);
    srv.join().unwrap();
    let err = res.err();
    assert!(
        matches!(
            err,
            Some(crate::site_maintenance::MaintenanceError::Unknown(_))
        ),
        "API check-in POST -> 302 -> dead port must produce MaintenanceError::Unknown, got {err:?}"
    );
    let receipts = store
        .list_site_maintenance_receipts(
            &store::SiteMaintenanceReceiptFilter {
                site_id: Some(site.id),
                action: Some(store::SiteMaintenanceAction::CheckIn),
                state: None,
            },
            None,
            Some(10),
        )
        .unwrap();
    assert_eq!(receipts.items.len(), 1);
    assert_eq!(
        receipts.items[0].state,
        store::SiteMaintenanceState::Unknown
    );

    // 2. POST -> 200 with truncated body must return PluginError::UnknownOutcome.
    let (trunc_addr, trunc_srv) = spawn_single_response(
        b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"ok\"".to_vec(),
    );
    let mut site2 = site;
    site2.id = domain::SiteId::new();
    site2.url = format!("http://{trunc_addr}");
    let err = super::perform_api_check_in(&state, &site2, &profile).unwrap_err();
    trunc_srv.join().unwrap();
    assert!(
        matches!(err, PluginError::UnknownOutcome(_)),
        "API check-in truncated body after POST must return UnknownOutcome, got {err:?}"
    );
}

#[test]
fn uses_api_check_in_respects_supports_check_in_false() {
    let snap = indexer::RegistrySnapshot::builtin().unwrap();
    let mut profile = (*snap.profile("hdarea").unwrap()).clone();
    profile.supports_check_in = Some(false);
    let site = domain::Site {
        id: domain::SiteId::new(),
        name: "HDAreaDisabled".into(),
        url: "https://hdarea.club".into(),
        profile_id: "hdarea".into(),
        cookie: None,
        api_key: Some("0123456789abcdef0123456789abcdef".into()),
        rss_url: None,
        proxy: None,
        rate_limit_per_minute: None,
        cdp_url: None,
        downloader_id: None,
        enabled: true,
        maintenance_via: domain::MaintenanceVia::Http,
        browser_search: false,
        timezone: "UTC".into(),
    };
    assert!(!super::uses_api_check_in(&profile, &site));
}
