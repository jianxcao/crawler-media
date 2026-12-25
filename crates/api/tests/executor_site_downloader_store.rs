//! Site/Downloader configuration and maintenance never park a Tokio worker on Store.
mod writer_hold {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/support/writer_hold.rs"
    ));
}
mod fixture {
    use api::{ApiState, Store};
    use domain::{DownloaderId, Site, SiteId};
    use downloader::MemoryDownloader;
    use indexer::{FetchRequest, Fetcher, IndexerError, RegistrySnapshot};
    use serde_json::{Value, json};
    use std::sync::Arc;

    struct NoFetch;
    impl Fetcher for NoFetch {
        fn fetch(&self, _: &FetchRequest) -> Result<String, IndexerError> {
            Err(IndexerError::Fetch("offline Site fixture".into()))
        }
    }

    pub struct Fixture {
        pub _tmp: tempfile::TempDir,
        pub state: ApiState,
        pub site: SiteId,
        pub downloader: DownloaderId,
    }
    impl Fixture {
        pub fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let state = ApiState::new(
                Store::open(tmp.path().join("data")).unwrap(),
                "site-downloader-secret".into(),
                RegistrySnapshot::builtin().unwrap(),
                Arc::new(NoFetch),
                Arc::new(MemoryDownloader::new(tmp.path().join("stage"))),
            )
            .unwrap();
            let site = SiteId::new();
            let downloader = DownloaderId::new();
            {
                let handle = state.store();
                let store = handle.as_ref();
                store
                    .insert_site(&Site {
                        id: site,
                        name: "Original Site".into(),
                        url: "https://fixture.invalid/".into(),
                        profile_id: "mteam".into(),
                        cookie: Some("secret-cookie".into()),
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
                    })
                    .unwrap();
                store
                    .insert_downloader(&store::DownloaderRow {
                        id: downloader,
                        name: "Original Downloader".into(),
                        kind: "unsupported".into(),
                        url: "http://fixture.invalid/".into(),
                        username: Some("admin".into()),
                        password: Some("secret-password".into()),
                        api_key: None,
                        category: None,
                        path_maps: vec![],
                        is_default: false,
                        enabled: true,
                    })
                    .unwrap();
            }
            Self {
                _tmp: tmp,
                state,
                site,
                downloader,
            }
        }
        pub fn site_body(&self) -> Value {
            json!({"name":"Changed Site","url":"https://fixture.invalid/","profile_id":"mteam"})
        }
        pub fn downloader_body(&self) -> Value {
            json!({"name":"Changed Downloader","kind":"qbittorrent","url":"http://fixture.invalid/"})
        }
        pub fn site_uri(&self, suffix: &str) -> String {
            format!("/api/v1/sites/{}{suffix}", self.site)
        }
        pub fn downloader_uri(&self, suffix: &str) -> String {
            format!("/api/v1/downloaders/{}{suffix}", self.downloader)
        }
    }

    pub fn route(f: &Fixture, route: usize) -> (&'static str, String, Value, u16) {
        match route {
            0 => ("GET", "/api/v1/sites".into(), Value::Null, 200),
            1 => ("GET", f.site_uri(""), Value::Null, 200),
            2 => ("GET", "/api/v1/downloaders".into(), Value::Null, 200),
            3 => ("GET", f.downloader_uri(""), Value::Null, 200),
            4 => (
                "GET",
                "/api/v1/downloaders/target-prefs".into(),
                Value::Null,
                200,
            ),
            5 => ("POST", "/api/v1/sites".into(), f.site_body(), 201),
            6 => ("PUT", f.site_uri(""), f.site_body(), 200),
            7 => ("PATCH", f.site_uri(""), json!({"name":"Changed Site"}), 200),
            8 => ("DELETE", f.site_uri(""), Value::Null, 200),
            9 => (
                "POST",
                "/api/v1/downloaders".into(),
                f.downloader_body(),
                201,
            ),
            10 => (
                "PATCH",
                f.downloader_uri(""),
                json!({"name":"Changed Downloader"}),
                200,
            ),
            11 => ("DELETE", f.downloader_uri(""), Value::Null, 200),
            12 => (
                "PUT",
                "/api/v1/downloaders/target-prefs/movie".into(),
                json!({"kind":"default"}),
                200,
            ),
            13 => ("POST", f.downloader_uri("/verify"), Value::Null, 400),
            14 => ("POST", f.site_uri("/verify"), Value::Null, 200),
            15 => ("POST", f.site_uri("/login"), Value::Null, 400),
            16 => ("POST", f.site_uri("/check-in"), Value::Null, 400),
            17 => ("GET", "/api/v1/downloaders/tasks".into(), Value::Null, 200),
            18 => (
                "POST",
                "/api/v1/downloaders/tasks/remove".into(),
                json!({"task_id":"missing"}),
                404,
            ),
            19 => (
                "POST",
                "/api/v1/downloaders/tasks/replace".into(),
                json!({"task_id":"missing"}),
                404,
            ),
            _ => (
                "POST",
                "/api/v1/downloaders/submit".into(),
                json!({"download_url":"https://fixture.invalid/torrent","title":"Fixture.2026","downloader_id":f.downloader}),
                400,
            ),
        }
    }
}
mod verification {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::{Receiver, Sender};

    struct LoginServer {
        url: String,
        entered: Receiver<()>,
        release: Option<Sender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }
    impl LoginServer {
        fn new() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let (entered_tx, entered) = std::sync::mpsc::channel();
            let (release, released) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(10);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "verification did not connect");
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("fixture accept: {error}"),
                    }
                };
                // BSD/macOS may inherit O_NONBLOCK from the listening socket.
                // A read timeout only bounds blocking reads; clear the flag explicitly.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 2048];
                while !request.windows(4).any(|chunk| chunk == b"\r\n\r\n") {
                    let read = stream.read(&mut buffer).unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&buffer[..read]);
                }
                let header_end = request
                    .windows(4)
                    .position(|chunk| chunk == b"\r\n\r\n")
                    .unwrap()
                    + 4;
                let headers = String::from_utf8_lossy(&request[..header_end]);
                let body_len: usize = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().unwrap())
                    })
                    .unwrap_or(0);
                while request.len() < header_end + body_len {
                    let read = stream.read(&mut buffer).unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&buffer[..read]);
                }
                assert!(String::from_utf8_lossy(&request).starts_with("POST /api/v2/auth/login "));
                entered_tx.send(()).unwrap();
                let _ = released.recv_timeout(Duration::from_secs(10));
                stream.write_all(b"HTTP/1.1 200 OK\r\nSet-Cookie: SID=offline\r\nContent-Length: 3\r\nConnection: close\r\n\r\nOk.").unwrap();
            });
            Self {
                url,
                entered,
                release: Some(release),
                thread: Some(thread),
            }
        }
        fn wait(&self) {
            self.entered.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        fn release(&mut self) {
            if let Some(release) = self.release.take() {
                let _ = release.send(());
            }
        }
    }
    impl Drop for LoginServer {
        fn drop(&mut self) {
            self.release();
            if let Some(thread) = self.thread.take()
                && let Err(error) = thread.join()
                && !std::thread::panicking()
            {
                std::panic::resume_unwind(error);
            }
        }
    }

    #[test]
    fn verification_is_offlock_and_does_not_publish_after_config_or_admission_changes() {
        for change in 0..4 {
            let f = Fixture::new();
            let mut server = LoginServer::new();
            {
                let handle = f.state.store();
                let store = handle.as_ref();
                let mut row = store.get_downloader(f.downloader).unwrap().unwrap();
                row.kind = "qbittorrent".into();
                row.url = server.url.clone();
                store.save_downloader(&row).unwrap();
            }
            let app = router(f.state.clone());
            let uri = f.downloader_uri("/verify");
            let response = std::thread::spawn(move || {
                runtime()
                    .block_on(app.oneshot(request("POST", &uri, Value::Null)))
                    .unwrap()
            });
            server.wait();
            {
                let handle = f.state.store();
                handle
                    .writers()
                    .with_writer_timeout(Duration::from_millis(100), store::Db::App, |_| Ok(()))
                    .expect("network verification must not hold App writer");
                let store = handle.as_ref();
                if change == 1 {
                    let mut row = store.get_downloader(f.downloader).unwrap().unwrap();
                    row.url = "https://changed.invalid/".into();
                    store.save_downloader(&row).unwrap();
                }
            }
            let gate = f.state.write_gate();
            let closed = if change == 3 {
                Some(gate.close())
            } else {
                None
            };
            if change == 2 {
                let _ = f.state.clone().with_instance_writable(false);
            }
            server.release();
            let response = response.join().unwrap();
            assert_eq!(
                response.status().as_u16(),
                match change {
                    0 => 200,
                    1 | 2 => 409,
                    _ => 503,
                }
            );
            let verified = f
                .state
                .store()
                .get_setting(&format!("downloader.{}.verified", f.downloader))
                .unwrap();
            assert_eq!(
                verified.as_deref(),
                if change == 0 { Some("true") } else { None }
            );
            drop(closed);
        }
    }

    #[test]
    fn verification_status_is_atomic_when_error_cleanup_fails() {
        let f = Fixture::new();
        let mut server = LoginServer::new();
        let verified_key = format!("downloader.{}.verified", f.downloader);
        let error_key = format!("downloader.{}.last_error", f.downloader);
        {
            let handle = f.state.store();
            let store = handle.as_ref();
            let mut row = store.get_downloader(f.downloader).unwrap().unwrap();
            row.kind = "qbittorrent".into();
            row.url = server.url.clone();
            store.save_downloader(&row).unwrap();
            store.put_setting(&verified_key, "false").unwrap();
            store.put_setting(&error_key, "prior error").unwrap();
        }
        let conn = rusqlite::Connection::open(f._tmp.path().join("data/app.db")).unwrap();
        conn.execute_batch(&format!("CREATE TRIGGER reject_verification_cleanup BEFORE DELETE ON settings WHEN OLD.key='{error_key}' BEGIN SELECT RAISE(ABORT,'injected verification cleanup'); END;")).unwrap();
        let app = router(f.state.clone());
        let uri = f.downloader_uri("/verify");
        let response = std::thread::spawn(move || {
            runtime()
                .block_on(app.oneshot(request("POST", &uri, Value::Null)))
                .unwrap()
        });
        server.wait();
        server.release();
        let response = response.join().unwrap();
        assert_eq!(response.status().as_u16(), 500);
        let handle = f.state.store();
        let store = handle.as_ref();
        assert_eq!(
            store.get_setting(&verified_key).unwrap().as_deref(),
            Some("false")
        );
        assert_eq!(
            store.get_setting(&error_key).unwrap().as_deref(),
            Some("prior error")
        );
    }
}
use api::router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use fixture::{Fixture, route};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};
use tower::ServiceExt;

fn request(method: &str, uri: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", "Bearer site-downloader-secret")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}
fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}
fn holder(f: &Fixture, readonly: bool) -> std::thread::JoinHandle<()> {
    let store = f.state.store();
    let state = f.state.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let _guard = crate::writer_hold::WriterHold::acquire(store.clone(), store::Db::App);
        tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        if readonly {
            let _ = state.with_instance_writable(false);
        }
    });
    rx.recv_timeout(Duration::from_secs(3)).unwrap();
    thread
}

#[test]
fn site_downloader_routes_keep_executor_responsive() {
    let mut blocked = Vec::new();
    for index in 0..21 {
        let f = Fixture::new();
        let (method, uri, body, expected) = route(&f, index);
        let app = router(f.state.clone());
        let held = holder(&f, false);
        let (response, elapsed) = runtime().block_on(async {
            let started = Instant::now();
            tokio::join!(app.oneshot(request(method, &uri, body)), async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                started.elapsed()
            })
        });
        held.join().unwrap();
        assert_eq!(
            response.unwrap().status().as_u16(),
            expected,
            "{method} {uri}"
        );
        if elapsed >= Duration::from_millis(200) {
            blocked.push(format!("{method} {uri}: {elapsed:?}"));
        }
    }
    assert!(
        blocked.is_empty(),
        "Store blocked executor:\n{}",
        blocked.join("\n")
    );
}

#[test]
fn site_downloader_mutations_recheck_admission_after_lock_wait() {
    for index in 5..13 {
        let f = Fixture::new();
        let (method, uri, body, _) = route(&f, index);
        let app = router(f.state.clone());
        let held = holder(&f, true);
        let response = runtime()
            .block_on(app.oneshot(request(method, &uri, body)))
            .unwrap();
        held.join().unwrap();
        assert_eq!(response.status().as_u16(), 409, "{method} {uri}");
        let store = f.state.store();
        let guard = store.as_ref();
        assert_eq!(guard.list_sites().unwrap().len(), 1);
        assert_eq!(
            guard.get_site(f.site).unwrap().unwrap().name,
            "Original Site"
        );
        assert_eq!(guard.list_downloaders().unwrap().len(), 1);
        assert_eq!(
            guard.get_downloader(f.downloader).unwrap().unwrap().name,
            "Original Downloader"
        );
        assert!(
            guard
                .get_setting("download.target_prefs")
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn site_patch_rejects_snapshot_superseded_by_concurrent_disable() {
    let site = update_site_after_conflict("PATCH", json!({"name":"Renamed Site"}));
    assert!(!site.enabled);
}

#[test]
fn site_put_rejects_snapshot_superseded_by_concurrent_cookie_refresh() {
    let site = update_site_after_conflict(
        "PUT",
        json!({"name":"Renamed Site","url":"https://fixture.invalid/","profile_id":"mteam"}),
    );
    assert_eq!(site.cookie.as_deref(), Some("refreshed-cookie"));
}

fn update_site_after_conflict(method: &str, body: Value) -> domain::Site {
    let fixture = Fixture::new();
    let store = fixture.state.store();
    let site_id = fixture.site;
    let (ready_tx, ready_rx) = mpsc::channel();
    let (update_tx, update_rx) = mpsc::channel();
    let writer = {
        let store = Arc::clone(&store);
        std::thread::spawn(move || {
            store
                .writers()
                .with_app(|app| {
                    ready_tx.send(()).unwrap();
                    update_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    let mut site = app.get_site(site_id)?.unwrap();
                    site.enabled = false;
                    site.cookie = Some("refreshed-cookie".into());
                    assert!(app.save_site(&site, store::ManualCredentialWrite::Replace)?);
                    Ok(())
                })
                .unwrap();
        })
    };
    ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    let pool = store.reader_pool(store::Db::App);
    let initially_idle = pool.available();
    let reads = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&reads);
    pool.set_query_progress_observer(Some(Arc::new(move || {
        observed.fetch_add(1, Ordering::SeqCst);
    })));

    let app = router(fixture.state.clone());
    let uri = fixture.site_uri("");
    let update = || request(method, &uri, body.clone());
    runtime().block_on(async {
        let release_writer = async {
            // Wait for auth, role, and the update's own read to finish.
            tokio::time::timeout(Duration::from_secs(3), async {
                while reads.load(Ordering::SeqCst) < 3 || pool.available() < initially_idle {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap();
            pool.set_query_progress_observer(None);
            update_tx.send(()).unwrap();
            writer.join().unwrap();
        };
        let (response, ()) = tokio::join!(app.clone().oneshot(update()), release_writer);
        assert_eq!(response.unwrap().status(), StatusCode::CONFLICT);
        let site = store.get_site(site_id).unwrap().unwrap();
        assert_eq!(site.name, "Original Site");
        assert!(!site.enabled);
        assert_eq!(site.cookie.as_deref(), Some("refreshed-cookie"));

        let response = app.oneshot(update()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let site = store.get_site(site_id).unwrap().unwrap();
        assert_eq!(site.name, "Renamed Site");
        site
    })
}
