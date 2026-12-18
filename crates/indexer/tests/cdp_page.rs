use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use indexer::{
    Browser, BrowserConfig, FetchMethod, FetchRequest, IndexerError, PageSession,
    cdp_page::open_cdp_session,
};
use serde_json::{Value, json};
use tungstenite::Message;

struct Fixture {
    url: String,
    stop: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<String>>>,
    commands: Arc<Mutex<Vec<Value>>>,
    thread: Option<JoinHandle<()>>,
}

impl Fixture {
    fn start(mode: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let url = format!("http://{address}");
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let commands = Arc::new(Mutex::new(Vec::new()));
        let thread_stop = stop.clone();
        let log = requests.clone();
        let cmd_log = commands.clone();
        let thread = thread::spawn(move || {
            let mut workers = Vec::new();
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let log = log.clone();
                        let cmd_log = cmd_log.clone();
                        workers.push(thread::spawn(move || {
                            serve(stream, address, mode, log, cmd_log)
                        }));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("fixture accept: {error}"),
                }
            }
            for worker in workers {
                worker.join().unwrap();
            }
        });
        Self {
            url,
            stop,
            requests,
            commands,
            thread: Some(thread),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
    }
}

fn serve(
    mut stream: TcpStream,
    address: std::net::SocketAddr,
    mode: &str,
    log: Arc<Mutex<Vec<String>>>,
    cmd_log: Arc<Mutex<Vec<Value>>>,
) {
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    let mut peek = [0; 2048];
    let length = loop {
        let length = stream.peek(&mut peek).unwrap();
        if peek[..length].windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            break length;
        }
        thread::sleep(Duration::from_millis(1));
    };
    let request = String::from_utf8_lossy(&peek[..length]);
    if request.starts_with("GET /ws") || request.starts_with("GET /devtools") {
        if mode == "handshake" {
            let mut bytes = [0; 2048];
            while stream.read(&mut bytes).unwrap_or(0) > 0 {}
            return;
        }
        serve_ws(stream, mode, log, cmd_log);
        return;
    }
    let mut bytes = [0; 2048];
    let length = stream.read(&mut bytes).unwrap();
    let request = String::from_utf8_lossy(&bytes[..length]);
    log.lock()
        .unwrap()
        .push(request.lines().next().unwrap().into());
    let body = if request.contains("/json/version") {
        json!({"Browser":"Fixture/1", "webSocketDebuggerUrl":format!("ws://{address}/ws/browser")})
            .to_string()
    } else {
        "true".into()
    };
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

fn doc_response_event(req_id: &str, loader_id: &str, url: &str) -> Value {
    json!({"method":"Network.responseReceived","params":{"requestId":req_id,"type":"Document","frameId":"frame","loaderId":loader_id,"response":{"url":url,"status":200,"headers":{"content-type":"text/html"}}}})
}

fn lifecycle_event(name: &str, loader_id: &str) -> Value {
    json!({"method":"Page.lifecycleEvent","params":{"name":name,"frameId":"frame","loaderId":loader_id}})
}

fn eval_str_result(id: &Value, value: &str) -> Value {
    json!({"id": id, "result": {"result": {"type": "string", "value": value}}})
}

fn ws_events(mode: &str, elapsed_ms: u128, polls: usize, result: Value) -> Vec<Value> {
    match mode {
        "never_load" => vec![json!({"id": 99999, "result": {}}), result],
        "dom_ready_loader_switch" if elapsed_ms < 2500 => vec![
            doc_response_event("r1", "loader-1", "https://site.invalid/1"),
            lifecycle_event("DOMContentLoaded", "loader-1"),
            result,
        ],
        "dom_ready_loader_switch" if elapsed_ms < 4800 => vec![
            doc_response_event("r2", "loader-2", "https://site.invalid/2"),
            lifecycle_event("DOMContentLoaded", "loader-2"),
            result,
        ],
        "dom_ready_loader_switch" => vec![lifecycle_event("load", "loader-2"), result],
        "dom_ready_stalled_subresource" => vec![
            doc_response_event(
                "req-dom-ready-1",
                "loader",
                "https://site.invalid/index.php",
            ),
            lifecycle_event("DOMContentLoaded", "loader"),
            result,
        ],
        "redirect_loader" => vec![
            doc_response_event(
                "req-redirect-1",
                "redirected-loader",
                "https://site.invalid/login",
            ),
            lifecycle_event("load", "redirected-loader"),
            result,
        ],
        _ => vec![
            json!({"method":"Page.lifecycleEvent","params":{"name":"load","frameId":"iframe","loaderId":"iframe-loader"}}),
            lifecycle_event("load", if polls >= 3 { "loader" } else { "stale-loader" }),
            json!({"id": 99999, "result": {}}),
            result,
        ],
    }
}

fn serve_ws(
    stream: TcpStream,
    mode: &str,
    log: Arc<Mutex<Vec<String>>>,
    cmd_log: Arc<Mutex<Vec<Value>>>,
) {
    if mode == "redirect_loader" {
        // The redirect fixture models immediate CDP events, not TCP delayed
        // ACKs for multiple tiny WebSocket frames. Keep the same 250ms deadline.
        stream.set_nodelay(true).unwrap();
    }
    let mut socket = tungstenite::accept(stream).unwrap();
    let mut cookie = false;
    let mut network = false;
    let mut navigated = false;
    let mut nav_started: Option<Instant> = None;
    let mut polls = 0;
    while let Ok(message) = socket.read() {
        let Message::Text(text) = message else {
            continue;
        };
        let command: Value = serde_json::from_str(&text).unwrap();
        let method = command["method"].as_str().unwrap();
        log.lock().unwrap().push(method.into());
        cmd_log.lock().unwrap().push(command.clone());
        if mode == "silent" && method == "Runtime.evaluate" {
            continue;
        }
        if method == "Network.enable" {
            network = true;
        }
        if method == "Network.setExtraHTTPHeaders" {
            cookie = command["params"]["headers"]["Cookie"] == "session=secret";
        }
        if method == "Network.setCookies"
            && let Some(cookies) = command["params"]["cookies"].as_array()
        {
            cookie = cookies
                .iter()
                .any(|c| c["name"] == "session" && c["value"] == "secret")
                || cookies
                    .iter()
                    .any(|c| c["name"] == "uid" && c["value"] == "1");
        }
        if method == "Page.navigate" {
            navigated = cookie && network;
            nav_started = Some(Instant::now());
        }
        let elapsed_ms = nav_started.map_or(0, |s| s.elapsed().as_millis());
        let result = if method == "Runtime.evaluate" && mode == "success" && !navigated {
            eval_str_result(&command["id"], "<html>unauthenticated</html>")
        } else if mode == "dom_ready_loader_switch" && method == "Runtime.evaluate" {
            let val = if command["params"]["expression"] == "document.readyState" {
                if elapsed_ms >= 4800 {
                    "complete"
                } else {
                    "interactive"
                }
            } else if elapsed_ms >= 4800 {
                "<html>loader-2-complete</html>"
            } else {
                "<html>loader-1-early</html>"
            };
            eval_str_result(&command["id"], val)
        } else {
            response(&command, mode, cookie && network, &mut polls)
        };
        let events = ws_events(mode, elapsed_ms, polls, result);
        for event in events {
            if let Err(error) = socket.send(Message::Text(event.to_string().into())) {
                eprintln!("fixture send: {error}");
                return;
            }
        }
    }
}

fn response(command: &Value, mode: &str, authenticated: bool, polls: &mut usize) -> Value {
    let method = command["method"].as_str().unwrap();
    if mode == "cookies_error" && method == "Network.getCookies" {
        return json!({"id": command["id"], "error": {"code": -1, "message": "cookies error"}});
    }
    let result = match method {
        "Page.navigate" if mode == "no_page" => {
            return json!({"id": command["id"], "error": {"code": -32601, "message": "No page for session"}});
        }
        "Target.createBrowserContext" if mode == "context_timeout" => {
            return json!({"id": command["id"], "error": {"code": -32000, "message": "temporarily unavailable"}});
        }
        "Target.createBrowserContext" if mode == "no_context" => {
            return json!({"id": command["id"], "error": {"code": -32601, "message": "unknown method"}});
        }
        "Target.createBrowserContext" => json!({"browserContextId": "ctx"}),
        "Target.createTarget" => json!({"targetId": "fixture"}),
        "Target.attachToTarget" if command["params"]["flatten"] == true => {
            json!({"sessionId": "sess-1"})
        }
        "Target.attachToTarget" => {
            return json!({"id": command["id"], "error": {"code": -32000, "message": "flatten required"}});
        }
        "Page.navigate" if !authenticated || mode == "navigation" => {
            json!({"errorText":"navigation rejected"})
        }
        "Page.navigate" if mode == "slow_navigate" => {
            std::thread::sleep(Duration::from_millis(5200));
            json!({"frameId":"frame", "loaderId":"loader"})
        }
        "Page.navigate" => json!({"frameId":"frame", "loaderId":"loader"}),
        "Runtime.evaluate" if mode == "evaluation" => {
            json!({"exceptionDetails":{"text":"script failed"}})
        }
        "Runtime.evaluate" if command["params"]["expression"] == "document.readyState" => {
            *polls += 1;
            let state = if mode == "redirect_loader" {
                // This fixture already emitted the redirected loader's load
                // event. Don't inject the generic delayed-readiness polls;
                // goto must still match that event to the active loader.
                "complete"
            } else if mode == "dom_ready_stalled_subresource" {
                "interactive"
            } else if mode == "loading" || (mode != "success" && *polls < 3) {
                "loading"
            } else {
                "complete"
            };
            json!({"result":{"type":"string","value":state}})
        }
        "Runtime.evaluate" if mode == "missing_html" => json!({"result":{"type":"undefined"}}),
        "Runtime.evaluate" => {
            json!({"result":{"type":"string","value":"<html>authenticated</html>"}})
        }
        "Network.getCookies" if mode == "no_cookies" => {
            json!({"cookies": []})
        }
        "Network.getCookies" if mode == "dedup_cookies" => {
            json!({"cookies": [
                {"name": "sid", "value": "old", "path": "/"},
                {"name": "uid", "value": "1", "path": "/"},
                {"name": "sid", "value": "new", "path": "/forum"},
            ]})
        }
        "Network.getCookies" => {
            json!({"cookies": [
                {"name": "zebra", "value": "100"},
                {"name": "alpha", "value": "200"},
            ]})
        }
        _ => json!({}),
    };
    if mode == "protocol" && method == "Network.enable" {
        json!({"id":command["id"],"error":{"code":-1,"message":"disabled"}})
    } else {
        json!({"id":command["id"],"result":result})
    }
}

fn open_authed_page(fixture: &Fixture, site_url: &str) -> indexer::cdp_page::CdpPageSession {
    let page = open_cdp_session(&fixture.url).unwrap();
    page.set_site_cookies(site_url, "session=secret").unwrap();
    page
}

#[test]
fn cookie_navigation_and_content_share_authenticated_connection() {
    let fixture = Fixture::start("success");
    let page = open_authed_page(&fixture, "https://site.invalid/search");
    page.goto("https://site.invalid/search").unwrap();
    assert_eq!(page.content().unwrap(), "<html>authenticated</html>");
    drop(page);
    let requests = fixture.requests.lock().unwrap();
    assert!(requests.iter().any(|r| r == "Target.closeTarget"));
    assert!(requests.iter().filter(|r| *r == "Runtime.evaluate").count() >= 4);
}

#[test]
fn navigation_and_evaluation_failures_are_not_success() {
    for mode in ["navigation", "evaluation", "missing_html"] {
        let fixture = Fixture::start(mode);
        let page = open_authed_page(&fixture, "https://site.invalid/search");
        let result = if mode == "missing_html" {
            page.content().map(|_| ())
        } else {
            page.goto("https://site.invalid/search")
        };
        assert!(result.is_err(), "{mode} must fail");
    }
}

#[test]
fn initialization_failure_cleans_up_created_target() {
    let fixture = Fixture::start("protocol");
    assert!(open_cdp_session(&fixture.url).is_err());
    assert!(
        fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|r| r == "Target.closeTarget")
    );
}

#[test]
fn document_readiness_has_a_finite_deadline() {
    let fixture = Fixture::start("loading");
    let page = open_authed_page(&fixture, "https://site.invalid/search");
    let start = Instant::now();
    assert!(page.goto("https://site.invalid/search").is_err());
    assert!(start.elapsed() >= Duration::from_secs(4));
    assert!(start.elapsed() < Duration::from_secs(7));
}

#[test]
fn handshake_timeout_is_bounded_setup_error_and_creates_nothing() {
    let fixture = Fixture::start("handshake");
    let start = Instant::now();
    let err = match open_cdp_session(&fixture.url) {
        Err(e) => e,
        Ok(_) => panic!("must fail"),
    };
    assert!(matches!(err, IndexerError::BrowserSetup(_)), "{err:?}");
    assert!(start.elapsed() < Duration::from_secs(7));
    assert!(
        !fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|r| r == "Target.createTarget")
    );
}

#[test]
fn page_commands_use_the_flat_session_and_navigate_minus_32601_is_setup() {
    let fixture = Fixture::start("success");
    {
        let page = open_cdp_session(&fixture.url).unwrap();
        page.set_site_cookies("https://site.invalid/search", "session=secret")
            .unwrap();
        page.goto("https://site.invalid/search").unwrap();
    }
    let cmds = fixture.commands.lock().unwrap().clone();
    for c in &cmds {
        let m = c["method"].as_str().unwrap();
        let page_level =
            m.starts_with("Page.") || m.starts_with("Network.") || m.starts_with("Runtime.");
        if page_level {
            assert_eq!(
                c["sessionId"], "sess-1",
                "{m} must carry the flat sessionId"
            );
        } else {
            assert!(c.get("sessionId").is_none(), "{m} is browser-level");
        }
    }
    let fixture = Fixture::start("no_page");
    let page = open_cdp_session(&fixture.url).unwrap();
    let err = page.goto("https://site.invalid/").unwrap_err();
    assert!(matches!(err, IndexerError::BrowserSetup(_)), "{err:?}");
}

#[test]
fn transient_context_error_is_not_marked_incompatible() {
    let fixture = Fixture::start("context_timeout");
    let err = match open_cdp_session(&fixture.url) {
        Err(e) => e,
        Ok(_) => panic!("must fail"),
    };
    assert!(
        !err.to_string()
            .contains(indexer::cdp_page::INCOMPATIBLE_PREFIX),
        "{err}"
    );
}

#[test]
fn missing_command_response_times_out_and_invalidates_connection() {
    let fixture = Fixture::start("silent");
    let page = open_cdp_session(&fixture.url).unwrap();
    let start = Instant::now();
    assert!(page.content().is_err());
    assert!(start.elapsed() < Duration::from_secs(7));
    let start = Instant::now();
    assert!(page.content().is_err());
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn site_cookies_are_bound_to_the_site_host_not_sent_as_extra_headers() {
    let fixture = Fixture::start("success");
    let page = open_cdp_session(&fixture.url).unwrap();
    page.set_site_cookies("http://127.0.0.1:8080/index.php", "uid=1; pass=abc")
        .unwrap();

    let requests = fixture.requests.lock().unwrap();
    assert!(requests.iter().any(|r| r == "Network.setCookies"));
    assert!(!requests.iter().any(|r| r == "Network.setExtraHTTPHeaders"));

    let commands = fixture.commands.lock().unwrap();
    let set_cookie_cmd = commands
        .iter()
        .find(|c| c["method"] == "Network.setCookies")
        .unwrap();
    let cookies = set_cookie_cmd["params"]["cookies"].as_array().unwrap();
    assert_eq!(cookies.len(), 2);
    assert_eq!(cookies[0]["name"], "uid");
    assert_eq!(cookies[0]["value"], "1");
    assert_eq!(cookies[0]["url"], "http://127.0.0.1:8080/");
    assert_eq!(cookies[0]["secure"], false);
    assert_eq!(cookies[1]["name"], "pass");
    assert_eq!(cookies[1]["value"], "abc");
    assert_eq!(cookies[1]["url"], "http://127.0.0.1:8080/");
}

#[test]
fn https_site_cookies_are_marked_secure() {
    let fixture = Fixture::start("success");
    let page = open_cdp_session(&fixture.url).unwrap();
    page.set_site_cookies("https://tracker.example/index.php", "uid=1")
        .unwrap();

    let commands = fixture.commands.lock().unwrap();
    let set_cookie_cmd = commands
        .iter()
        .find(|c| c["method"] == "Network.setCookies")
        .unwrap();
    let cookies = set_cookie_cmd["params"]["cookies"].as_array().unwrap();
    assert_eq!(cookies[0]["secure"], true);
    assert_eq!(cookies[0]["url"], "https://tracker.example/");
}

#[test]
fn cookie_readback_requests_cookies_for_the_current_page_url() {
    let fixture = Fixture::start("success");
    let page = open_cdp_session(&fixture.url).unwrap();
    let header = page
        .cookie_header("https://tracker.example/index.php")
        .unwrap();
    assert_eq!(header, "alpha=200; zebra=100");

    let commands = fixture.commands.lock().unwrap();
    let get_cookie_cmd = commands
        .iter()
        .find(|c| c["method"] == "Network.getCookies")
        .unwrap();
    let urls = get_cookie_cmd["params"]["urls"].as_array().unwrap();
    assert_eq!(urls, &vec![json!("https://tracker.example/index.php")]);
}

#[test]
fn cookie_readback_deduplicates_same_name_across_paths() {
    let fixture = Fixture::start("dedup_cookies");
    let page = open_cdp_session(&fixture.url).unwrap();
    let header = page
        .cookie_header("https://tracker.example/index.php")
        .unwrap();
    // sid was old (path /) then new (path /forum). BTreeMap dedup preserves the latest value.
    // Only site-wide (path=/) cookies are read back; /forum is ignored.
    assert_eq!(header, "sid=old; uid=1");
}

#[test]
fn readback_failure_yields_none_and_keeps_the_html() {
    let fixture = Fixture::start("cookies_error");
    let browser = Browser::with_opener(BrowserConfig::enabled_for_test(), {
        let fixture_url = fixture.url.clone();
        move |_cdp| open_cdp_session(&fixture_url).map(|s| Arc::new(s) as Arc<dyn PageSession>)
    });
    let req = FetchRequest {
        key: "test".into(),
        url: format!("{}/search", fixture.url),
        method: FetchMethod::Get,
        body: None,
        cookie: Some("session=secret".into()),
        api_key: None,
        proxy: None,
        cdp_url: Some(fixture.url.clone()),
    };
    let rendered = browser.render(&req).unwrap();
    assert_eq!(rendered.html, "<html>authenticated</html>");
    assert_eq!(rendered.cookie_header, None);
}

#[test]
fn default_page_session_cookie_header_is_an_error_not_a_fake_session() {
    struct MinimalPage;
    impl PageSession for MinimalPage {
        fn goto(&self, _: &str) -> Result<(), IndexerError> {
            Ok(())
        }
        fn set_site_cookies(&self, _: &str, _: &str) -> Result<(), IndexerError> {
            Ok(())
        }
        fn content(&self) -> Result<String, IndexerError> {
            Ok("".into())
        }
    }

    let page = MinimalPage;
    assert!(page.cookie_header("http://example.com").is_err());
    let src = include_str!("../src/browser.rs");
    assert!(!src.contains("session=browser"));
}

#[test]
fn browser_session_never_deletes_or_clears_cookies() {
    let fixture = Fixture::start("success");
    let page = open_authed_page(&fixture, "https://site.invalid/search");
    page.goto("https://site.invalid/search").unwrap();
    let _ = page.content().unwrap();
    let _ = page.cookie_header("https://site.invalid/search").unwrap();
    drop(page);

    let requests = fixture.requests.lock().unwrap();
    assert!(!requests.iter().any(|r| r == "Network.deleteCookies"));
    assert!(!requests.iter().any(|r| r == "Network.clearBrowserCookies"));
    assert!(!requests.iter().any(|r| r == "Storage.clearCookies"));
}

#[test]
fn each_session_runs_in_its_own_browser_context_and_disposes_it() {
    let fixture = Fixture::start("success");
    drop(open_authed_page(&fixture, "https://site.invalid/"));
    let cmds = fixture.commands.lock().unwrap().clone();
    let create = cmds
        .iter()
        .find(|c| c["method"] == "Target.createTarget")
        .expect("createTarget");
    assert_eq!(create["params"]["browserContextId"], "ctx");
    assert_target_and_context_closed(&cmds, "drop must dispose browser context");
}

#[test]
fn endpoint_without_browser_contexts_is_incompatible_setup_error() {
    let fixture = Fixture::start("no_context");
    let err = match open_cdp_session(&fixture.url) {
        Err(e) => e,
        Ok(_) => panic!("must fail"),
    };
    match err {
        IndexerError::BrowserSetup(m) => {
            assert!(m.starts_with(indexer::cdp_page::INCOMPATIBLE_PREFIX), "{m}")
        }
        other => panic!("expected BrowserSetup, got {other:?}"),
    }
}

fn assert_target_and_context_closed(cmds: &[Value], msg: &str) {
    assert!(
        cmds.iter().any(|c| c["method"] == "Target.closeTarget"),
        "{msg} (closeTarget): {cmds:?}"
    );
    assert!(
        cmds.iter()
            .any(|c| c["method"] == "Target.disposeBrowserContext"
                && c["params"]["browserContextId"] == "ctx"),
        "{msg} (disposeBrowserContext): {cmds:?}"
    );
}

#[test]
fn post_nav_deadline_timeout_still_closes_target_and_disposes_context() {
    let fixture = Fixture::start("never_load");
    let page = open_authed_page(&fixture, "https://site.invalid/attendance.php");
    page.set_deadline(Instant::now() + Duration::from_millis(120));
    let err = page
        .goto("https://site.invalid/attendance.php")
        .unwrap_err();
    assert!(
        err.to_string().contains("operation deadline exceeded"),
        "expected deadline timeout error, got {err:?}"
    );
    drop(page);

    let cmds = fixture.commands.lock().unwrap();
    assert!(cmds.iter().any(|c| c["method"] == "Page.navigate"));
    assert_target_and_context_closed(&cmds, "timeout after Page.navigate must clean up");
}

#[test]
fn exchange_deadline_timeout_on_hanging_evaluate_still_closes_target_and_disposes_context() {
    use indexer::{CdpPluginPage, PluginBrowserErrorKind, PluginBrowserPage};

    let fixture = Fixture::start("silent");
    let page = open_authed_page(&fixture, "https://site.invalid/search");
    page.set_deadline(Instant::now() + Duration::from_millis(120));
    let err = page.goto("https://site.invalid/search").unwrap_err();
    assert!(
        err.to_string().contains("operation deadline exceeded"),
        "{err:?}"
    );
    drop(page);

    let cmds = fixture.commands.lock().unwrap().clone();
    assert!(cmds.iter().any(|c| c["method"] == "Runtime.evaluate"));
    assert_target_and_context_closed(&cmds, "hanging Runtime.evaluate timeout must clean up");

    let fixture2 = Fixture::start("silent");
    let mut plugin_page = CdpPluginPage::open(
        &fixture2.url,
        Instant::now() + Duration::from_millis(400),
        Duration::from_secs(2),
    )
    .unwrap();
    plugin_page.mark_post_nav_sent();
    assert_eq!(
        plugin_page.eval_json("document.title").unwrap_err().kind,
        PluginBrowserErrorKind::PostNavUnknown
    );
    plugin_page
        .close_verified()
        .expect("close_verified must clean up after exchange timeout");
    assert_target_and_context_closed(
        &fixture2.commands.lock().unwrap(),
        "close_verified must clean up",
    );
}

#[test]
fn plugin_page_pre_send_deadline_timeout_keeps_pre_nav_transport_kind_and_cleans_up() {
    use indexer::{CdpPluginPage, PluginBrowserErrorKind, PluginBrowserPage};

    let fixture = Fixture::start("success");
    let mut plugin_page = CdpPluginPage::open(
        &fixture.url,
        Instant::now() + Duration::from_millis(450),
        Duration::from_secs(2),
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(500));

    let nav_err = plugin_page
        .navigate("https://site.invalid/search", "load")
        .unwrap_err();
    assert_eq!(
        nav_err.kind,
        PluginBrowserErrorKind::Transport,
        "{nav_err:?}"
    );
    assert!(
        !fixture
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| c["method"] == "Page.navigate")
    );

    plugin_page
        .close_verified()
        .expect("close_verified must clean up after pre-send timeout");
    assert_target_and_context_closed(
        &fixture.commands.lock().unwrap(),
        "pre-send timeout must clean up",
    );
}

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
