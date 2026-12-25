use super::*;

#[test]
fn cdp_page_session_goto_completes_when_redirect_replaces_initial_loader_id() {
    let fixture = Fixture::start("redirect_loader");
    let page = open_authed_page(&fixture, "https://site.invalid/challenge");
    page.set_deadline(Instant::now() + Duration::from_millis(250));
    page.goto("https://site.invalid/challenge")
        .expect("follow redirected loaderId");
    assert_eq!(page.content().unwrap(), "<html>authenticated</html>");
}

#[test]
fn cdp_plugin_page_open_clamps_websocket_handshake_to_caller_deadline() {
    use indexer::CdpPluginPage;

    let fixture = Fixture::start("handshake");
    let start = Instant::now();
    let res = CdpPluginPage::open(
        &fixture.url,
        Instant::now() + Duration::from_millis(250),
        Duration::from_secs(2),
    );
    assert!(res.is_err(), "stalled WS handshake must fail");
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn cdp_page_session_goto_honors_caller_deadline_beyond_default_5s() {
    let fixture = Fixture::start("slow_navigate");
    let page = open_authed_page(&fixture, "https://site.invalid/attendance.php");
    page.set_deadline(Instant::now() + Duration::from_secs(8));
    page.goto("https://site.invalid/attendance.php")
        .expect("honor 8s deadline");
    assert_eq!(page.content().unwrap(), "<html>authenticated</html>");
}

#[test]
fn cdp_page_session_goto_completes_after_dom_content_loaded_grace_when_subresources_stall() {
    let fixture = Fixture::start("dom_ready_stalled_subresource");
    let page = open_authed_page(&fixture, "https://site.invalid/index.php");
    page.set_deadline(Instant::now() + Duration::from_secs(10));
    let started = Instant::now();
    page.goto("https://site.invalid/index.php")
        .expect("proceed after DOMContentLoaded grace");
    assert!(
        started.elapsed() < Duration::from_secs(7),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(page.content().unwrap(), "<html>authenticated</html>");
}

#[test]
fn cdp_page_session_goto_resets_dom_ready_grace_when_active_loader_switches() {
    let fixture = Fixture::start("dom_ready_loader_switch");
    let page = open_authed_page(&fixture, "https://site.invalid/1");
    page.set_deadline(Instant::now() + Duration::from_secs(10));
    let started = Instant::now();
    page.goto("https://site.invalid/1")
        .expect("goto must wait for loader-2");
    assert!(
        started.elapsed() >= Duration::from_millis(4700),
        "loader switch must reset DOMContentLoaded grace timer; returned early in {:?}",
        started.elapsed()
    );
    assert_eq!(page.content().unwrap(), "<html>loader-2-complete</html>");
}
