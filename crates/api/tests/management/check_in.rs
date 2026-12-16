use std::collections::HashMap;
use std::sync::Arc;

use api::router;
use axum::http::StatusCode;
use downloader::MemoryDownloader;
use parking_lot::Mutex;
use serde_json::Value;
use tower::ServiceExt;

use super::common::*;

#[tokio::test]
async fn jobs_list_excludes_core_check_in_def() {
    let tmp = tempfile::tempdir().unwrap();
    let app = router(state(
        tmp.path(),
        Arc::new(Fixtures {
            requests: Mutex::new(Vec::new()),
            bodies: HashMap::new(),
        }),
        Arc::new(MemoryDownloader::new(tmp.path().join("stage"))),
    ));
    let response = app
        .oneshot(request(
            "GET",
            "/api/v1/jobs",
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let defs = json_data(response).await;
    let defs = defs.as_array().unwrap();
    assert!(
        !defs.iter().any(|row| row["kind"] == "check_in"),
        "scheduled check-in belongs solely to plugins, not core jobs: {defs:?}"
    );
}

#[tokio::test]
async fn missing_cookie_check_in_returns_actionable_error() {
    let tmp = tempfile::tempdir().unwrap();
    let app = router(state(
        tmp.path(),
        Arc::new(Fixtures {
            requests: Mutex::new(Vec::new()),
            bodies: HashMap::new(),
        }),
        Arc::new(MemoryDownloader::new(tmp.path().join("stage"))),
    ));
    let mut site = site_payload();
    site["cookie"] = Value::Null;
    site["url"] = Value::String("http://127.0.0.1:1".into());
    let created = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/sites",
            Some("management-secret"),
            site,
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let site_id = json_data(created).await["id"].as_str().unwrap().to_string();

    let response = app
        .oneshot(request(
            "POST",
            &format!("/api/v1/sites/{site_id}/check-in"),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error = json_error(response).await;
    let msg = error["message"].as_str().unwrap();
    assert!(
        msg.contains("Cookie") || msg.contains("凭据"),
        "缺 Cookie 必须给出可操作失败，而不是假装连接远端: {msg}"
    );
}

#[tokio::test]
async fn site_check_in_endpoint_runs_plugin() {
    let tmp = tempfile::tempdir().unwrap();
    let app = router(state(
        tmp.path(),
        Arc::new(Fixtures {
            requests: Mutex::new(Vec::new()),
            bodies: HashMap::new(),
        }),
        Arc::new(MemoryDownloader::new(tmp.path().join("stage"))),
    ));
    let site = create_site(&app).await;
    let response = app
        .oneshot(request(
            "POST",
            &format!("/api/v1/sites/{}/check-in", site["id"].as_str().unwrap()),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = json_body(response).await;
    assert_eq!(body["ok"], false);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("Cookie"),
        "占位站点不得报告签到成功: {body}"
    );
}

#[tokio::test]
async fn site_login_endpoint_runs_plugin() {
    let tmp = tempfile::tempdir().unwrap();
    let app = router(state(
        tmp.path(),
        Arc::new(Fixtures {
            requests: Mutex::new(Vec::new()),
            bodies: HashMap::new(),
        }),
        Arc::new(MemoryDownloader::new(tmp.path().join("stage"))),
    ));
    let site = create_site(&app).await;
    let response = app
        .oneshot(request(
            "POST",
            &format!("/api/v1/sites/{}/login", site["id"].as_str().unwrap()),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = json_body(response).await;
    assert_eq!(body["ok"], false);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("Cookie"),
        "空登录请求不得伪造会话: {body}"
    );
}

#[tokio::test]
async fn site_actions_reject_unknown_site() {
    let tmp = tempfile::tempdir().unwrap();
    let app = router(state(
        tmp.path(),
        Arc::new(Fixtures {
            requests: Mutex::new(Vec::new()),
            bodies: HashMap::new(),
        }),
        Arc::new(MemoryDownloader::new(tmp.path().join("stage"))),
    ));
    let response = app
        .oneshot(request(
            "POST",
            "/api/v1/sites/00000000-0000-0000-0000-0000000000ff/check-in",
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn browser_maintenance_falls_back_to_http_when_browser_fails() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = stop.clone();
    std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        while !stop_c.load(Ordering::Relaxed) {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.set_nonblocking(false);
                let mut buf = [0; 1024];
                let _ = stream.read(&mut buf);
                let body =
                    "<html><body><p>签到成功</p><a href=\"logout.php\">Logout</a></body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let downloader = Arc::new(MemoryDownloader::new(tmp.path().join("stage")));
    let state = state(
        tmp.path(),
        Arc::new(Fixtures {
            requests: Mutex::new(Vec::new()),
            bodies: HashMap::new(),
        }),
        downloader,
    );

    let site = domain::Site {
        id: domain::SiteId::new(),
        name: "test-site".into(),
        url: format!("http://127.0.0.1:{port}/"),
        profile_id: "demo".into(),
        cookie: Some("old=1".into()),
        api_key: None,
        rss_url: None,
        proxy: None,
        rate_limit_per_minute: None,
        cdp_url: Some("http://127.0.0.1:9222".into()),
        downloader_id: None,
        enabled: true,
        maintenance_via: domain::MaintenanceVia::Browser,
        browser_search: false,
        timezone: "UTC".into(),
    };
    state.store().insert_site(&site).unwrap();
    state
        .store()
        .put_setting(api::settings_keys::CDP_ENABLED, "1")
        .unwrap();

    let app = router(state);
    let response = app
        .oneshot(request(
            "POST",
            &format!("/api/v1/sites/{}/check-in", site.id),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();

    stop.store(true, Ordering::Relaxed);
    let status = response.status();
    let body = json_body(response).await;
    assert_eq!(status, StatusCode::OK, "response was: {body}");
}

#[tokio::test]
async fn site_check_in_returns_deduplicated_already_completed_status() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let hits = Arc::new(AtomicUsize::new(0));
    let stop_c = stop.clone();
    let hits_c = hits.clone();
    std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        while !stop_c.load(Ordering::Relaxed) {
            if let Ok((mut stream, _)) = listener.accept() {
                hits_c.fetch_add(1, Ordering::SeqCst);
                let _ = stream.set_nonblocking(false);
                let mut buf = [0; 1024];
                let _ = stream.read(&mut buf);
                let body =
                    "<html><body><p>签到成功</p><a href=\"logout.php\">Logout</a></body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let app_state = state(
        tmp.path(),
        Arc::new(Fixtures {
            requests: Mutex::new(Vec::new()),
            bodies: HashMap::new(),
        }),
        Arc::new(MemoryDownloader::new(tmp.path().join("stage"))),
    );
    let site = domain::Site {
        id: domain::SiteId::new(),
        name: "dedup-site".into(),
        url: format!("http://127.0.0.1:{port}/"),
        profile_id: "demo".into(),
        cookie: Some("uid=1; pass=valid".into()),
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
    };
    app_state.store().insert_site(&site).unwrap();
    let app = router(app_state);

    let r1 = app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/sites/{}/check-in", site.id),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let b1 = json_body(r1).await;
    assert_eq!(b1["data"]["deduplicated"], false);

    let r2 = app
        .oneshot(request(
            "POST",
            &format!("/api/v1/sites/{}/check-in", site.id),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    stop.store(true, Ordering::Relaxed);
    assert_eq!(r2.status(), StatusCode::OK);
    let b2 = json_body(r2).await;
    assert_eq!(b2["data"]["deduplicated"], true);
    assert_eq!(b2["data"]["status"], "already-completed");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}
