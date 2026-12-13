#[path = "management/common.rs"]
mod common;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;

use api::{ApiState, router};
use axum::http::StatusCode;
use downloader::MemoryDownloader;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tower::ServiceExt;

const LOGIN_FORM: &str =
    "<html><form action='takelogin.php'><input name='password'/></form></html>";

fn app(root: &std::path::Path) -> (axum::Router, ApiState) {
    let overlay = root.join("profiles");
    std::fs::create_dir_all(&overlay).unwrap();
    std::fs::write(overlay.join("pterclub.yaml"), "id: pterclub\nframework: nexusphp\nlogin_success_css: '#session-confirmed'\nsearch:\n  path: /torrents.php\n  query_param: search\n").unwrap();
    let state = ApiState::new(
        api::Store::open(root.join("data")).unwrap(),
        "management-secret".into(),
        indexer::RegistrySnapshot::load_with_overlay(Some(&overlay)).unwrap(),
        Arc::new(common::Fixtures {
            requests: Mutex::new(Vec::new()),
            bodies: HashMap::new(),
        }),
        Arc::new(MemoryDownloader::new(root.join("stage"))),
    )
    .unwrap();
    (router(state.clone()), state)
}

struct FakeServer {
    address: std::net::SocketAddr,
    job: Option<std::thread::JoinHandle<String>>,
}

impl FakeServer {
    fn unblock(&self) {
        if let Ok(mut stream) = std::net::TcpStream::connect_timeout(
            &self.address,
            std::time::Duration::from_millis(100),
        ) {
            let _ = stream.write_all(b"GET /__cancel HTTP/1.1\r\nHost: fixture\r\n\r\n");
        }
    }

    fn join(mut self) -> std::thread::Result<String> {
        self.unblock();
        self.job.take().unwrap().join()
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        if self.job.is_some() {
            self.unblock();
            let _ = self.job.take().unwrap().join();
        }
    }
}

fn fake_http(body: &'static str, headers: &'static str) -> (String, FakeServer) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let url = format!("http://{address}/");
    let job = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut request = Vec::new();
        let mut buffer = [0; 1024];
        loop {
            let count = stream.read(&mut buffer).unwrap();
            if count == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..count]);
            if request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                break;
            }
        }
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
            body.len()
        )
        .unwrap();
        String::from_utf8(request).unwrap()
    });
    (
        url,
        FakeServer {
            address,
            job: Some(job),
        },
    )
}

async fn create(app: &axum::Router, url: &str, cookie: Value) -> domain::SiteId {
    let mut payload = common::site_payload();
    payload["url"] = json!(url);
    payload["profile_id"] = json!("pterclub");
    payload["cookie"] = cookie;
    let response = app
        .clone()
        .oneshot(common::request(
            "POST",
            "/api/v1/sites",
            Some("management-secret"),
            payload,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    common::json_data(response).await["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
}

async fn action(app: &axum::Router, id: domain::SiteId, action: &str) -> axum::response::Response {
    app.clone()
        .oneshot(common::request(
            "POST",
            &format!("/api/v1/sites/{id}/{action}"),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap()
}

#[tokio::test]
async fn actual_http_login_and_check_in_reject_login_forms_without_mutating_credentials() {
    for operation in ["login", "check-in"] {
        let root = tempfile::tempdir().unwrap();
        let (app, state) = app(root.path());
        let (url, server) = fake_http(LOGIN_FORM, "Set-Cookie: uid=unverified\r\n");
        let id = create(&app, &url, json!("uid=old; pass=secret")).await;
        let response = action(&app, id, operation).await;
        server.join().unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{operation}");
        assert_eq!(common::json_body(response).await["ok"], false);
        assert_eq!(
            state
                .store()
                .get_site(id)
                .unwrap()
                .unwrap()
                .cookie
                .as_deref(),
            Some("uid=old; pass=secret")
        );
    }
}

#[tokio::test]
async fn actual_http_check_in_confirms_success_and_preserves_all_rotated_cookie_headers() {
    let root = tempfile::tempdir().unwrap();
    let (app, state) = app(root.path());
    let (url, server) = fake_http(
        "<html>您今天已经签到过了</html>",
        "Set-Cookie: session=fresh; Path=/\r\nSet-Cookie: token=fresh; Path=/\r\n",
    );
    let id = create(&app, &url, json!("uid=old; pass=secret")).await;
    let response = action(&app, id, "check-in").await;
    let request = server.join().unwrap();
    assert!(request.starts_with("POST /attendance.php"));
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(common::json_data(response).await["ok"], true);
    let cookie = state.store().get_site(id).unwrap().unwrap().cookie.unwrap();
    for expected in ["uid=old", "pass=secret", "session=fresh", "token=fresh"] {
        assert!(cookie.contains(expected), "{cookie} lacks {expected}");
    }
}

#[tokio::test]
async fn actual_http_login_verifies_existing_session_using_profile_success_selector() {
    let root = tempfile::tempdir().unwrap();
    let (app, state) = app(root.path());
    let (url, server) = fake_http("<html><div id='session-confirmed'></div></html>", "");
    let id = create(&app, &url, json!("uid=old; pass=secret")).await;
    let response = action(&app, id, "login").await;
    let request = server.join().unwrap();
    assert!(
        request.starts_with("GET /index.php"),
        "must verify, not submit an empty login: {request}"
    );
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        state
            .store()
            .get_site(id)
            .unwrap()
            .unwrap()
            .cookie
            .as_deref(),
        Some("uid=old; pass=secret")
    );
}

#[tokio::test]
async fn scheduled_job_retries_when_actual_http_returns_a_login_form() {
    let root = tempfile::tempdir().unwrap();
    let (app, _) = app(root.path());
    let (url, server) = fake_http(LOGIN_FORM, "");
    create(&app, &url, json!("uid=old; pass=secret")).await;
    let mut ran = false;
    for now in [1, 31, 61, 91, 121, 151, 181, 211] {
        let response = app
            .clone()
            .oneshot(common::request(
                "POST",
                &format!("/api/v1/jobs/tick?now={now}"),
                Some("management-secret"),
                Value::Null,
            ))
            .await
            .unwrap();
        let body = common::json_data(response).await;
        if body["kinds"]
            .as_array()
            .unwrap()
            .iter()
            .any(|kind| kind == "check_in")
        {
            ran = true;
            break;
        }
    }
    assert!(ran, "Check-in Job did not run");
    server.join().unwrap();
    let jobs = rusqlite::Connection::open(root.path().join("data/jobs.db")).unwrap();
    let (status, error): (String, String) = jobs.query_row("SELECT status, error FROM jobs WHERE kind = 'check_in' ORDER BY run_after DESC LIMIT 1", [], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
    assert_eq!(status, "queued");
    assert!(error.contains("登录表单"), "{error}");
}

#[tokio::test]
async fn missing_login_credentials_return_actionable_error_without_http_submission() {
    let root = tempfile::tempdir().unwrap();
    let (app, _) = app(root.path());
    let id = create(&app, "http://127.0.0.1:1/", Value::Null).await;
    let response = action(&app, id, "login").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error = common::json_error(response).await;
    assert!(
        error["message"].as_str().unwrap().contains("Cookie"),
        "{error}"
    );
}

#[tokio::test]
async fn verify_site_reprobes_live_after_completion_and_fails_when_cookie_breaks() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let root = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(api::Store::open(root.path().join("data")).unwrap());
    let state = ApiState::new_arc(
        store.clone(),
        "management-secret".into(),
        indexer::RegistrySnapshot::builtin().unwrap(),
        Arc::new(api::HttpFetcher::with_store(store)),
        Arc::new(MemoryDownloader::new(root.path().join("stage"))),
    )
    .unwrap();
    let app = router(state);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = hits.clone();
    let server = std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            if req.starts_with("GET /__stop ") || n == 0 {
                break;
            }
            hits_bg.fetch_add(1, Ordering::SeqCst);
            let body = if req.contains("uid=good") {
                "<html><body><a href='logout.php'>退出</a></body></html>"
            } else {
                LOGIN_FORM
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    let stop_server = || {
        if let Ok(mut s) =
            std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(100))
        {
            let _ = s.write_all(b"GET /__stop HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        }
    };

    let id = create(&app, &format!("http://{addr}/"), json!("uid=good; pass=ok")).await;
    let v1 = action(&app, id, "verify").await;
    assert_eq!(v1.status(), StatusCode::OK);
    assert_eq!(common::json_data(v1).await["ok"], true);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Break the cookie and verify again -> must probe live and fail instead of returning cached ok:true.
    let patched = app
        .clone()
        .oneshot(common::request(
            "PATCH",
            &format!("/api/v1/sites/{id}"),
            Some("management-secret"),
            json!({ "cookie": "uid=broken; pass=expired" }),
        ))
        .await
        .unwrap();
    assert_eq!(patched.status(), StatusCode::OK);

    let v2 = action(&app, id, "verify").await;
    stop_server();
    server.join().unwrap();
    assert_eq!(v2.status(), StatusCode::OK);
    let v2_data = common::json_data(v2).await;
    assert_eq!(
        v2_data["ok"], false,
        "expected live verify failure: {v2_data}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn plugin_status_and_explicit_provider_respect_supports_check_in_and_native_api() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(api::Store::open(root.path().join("data")).unwrap());
    let state = ApiState::new_arc(
        store.clone(),
        "management-secret".into(),
        indexer::RegistrySnapshot::builtin().unwrap(),
        Arc::new(api::HttpFetcher::with_store(store)),
        Arc::new(MemoryDownloader::new(root.path().join("stage"))),
    )
    .unwrap();
    let app = router(state);

    // 1. Audiences (supports_check_in = false): plugin-status must omit check-in, and explicit provider check-in must be rejected.
    let aud_res = app
        .clone()
        .oneshot(common::request(
            "POST",
            "/api/v1/sites",
            Some("management-secret"),
            json!({
                "name": "AudiencesGate",
                "url": "https://audiences.me",
                "profile_id": "audiences",
                "cookie": "c_secure_uid=1"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(aud_res.status(), StatusCode::CREATED);
    let aud_id = common::json_data(aud_res).await["id"]
        .as_str()
        .unwrap()
        .to_string();

    let aud_status_res = app
        .clone()
        .oneshot(common::request(
            "GET",
            &format!("/api/v1/sites/{aud_id}/plugin-status"),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(aud_status_res.status(), StatusCode::OK);
    let etag = aud_status_res
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let aud_status = common::json_data(aud_status_res).await;
    assert_eq!(
        aud_status["maintenance_provider"]["actions"],
        json!(["verify-session"])
    );

    let act_req = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/api/v1/sites/{aud_id}/plugin-actions"))
        .header("authorization", "Bearer management-secret")
        .header("content-type", "application/json")
        .header("if-match", etag)
        .header("idempotency-key", "aud-explicit-ci-1")
        .body(axum::body::Body::from(
            json!({
                "action": "check-in",
                "provider_id": "plugin:builtin.nexusphp-maintenance/default"
            })
            .to_string(),
        ))
        .unwrap();
    let act_res = app.clone().oneshot(act_req).await.unwrap();
    assert_eq!(act_res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        common::json_error(act_res).await["code"],
        "site.maintenance_unsupported"
    );

    // 2. HDArea with API key: plugin-status must report native.api check-in provider.
    let hda_res = app
        .clone()
        .oneshot(common::request(
            "POST",
            "/api/v1/sites",
            Some("management-secret"),
            json!({
                "name": "HDAreaStatus",
                "url": "https://hdarea.club",
                "profile_id": "hdarea",
                "api_key": "0123456789abcdef0123456789abcdef"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(hda_res.status(), StatusCode::CREATED);
    let hda_id = common::json_data(hda_res).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let hda_status_res = app
        .oneshot(common::request(
            "GET",
            &format!("/api/v1/sites/{hda_id}/plugin-status"),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(hda_status_res.status(), StatusCode::OK);
    let hda_status = common::json_data(hda_status_res).await;
    assert_eq!(
        hda_status["maintenance_provider"]["plugin_id"],
        "native.api"
    );
    assert_eq!(
        hda_status["maintenance_provider"]["actions"],
        json!(["check-in"])
    );
}
