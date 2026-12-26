use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;

use axum::Json;
use axum::Router;
use axum::routing::{get, post};
use crawler_process_plugin_sdk::{
    ActionAckOutcome, ActionAckRequest, ActionHub, HealthResponse, HostEvent, LibraryRefreshAction,
    ListenTarget, PluginAction, PluginRuntimeEnv, serve_with_shutdown,
};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use tokio::net::UnixStream;
use tokio::sync::oneshot;

#[test]
fn env_parses_unix_and_standalone_tcp_modes() {
    let mut vars = BTreeMap::new();
    vars.insert("CM_PLUGIN_ID".into(), "cm.pan115".into());
    vars.insert("CM_PLUGIN_SOCK".into(), "/tmp/cm-psock/abc.sock".into());
    vars.insert(
        "CM_LIBRARY_ROOTS_JSON".into(),
        r#"[{"library_id":"l1","name":"Movies","roots":[{"root_id":"r1","path":"/media"}]}]"#
            .into(),
    );
    let env = PluginRuntimeEnv::parse(&vars, &[]).unwrap();
    assert_eq!(
        env.listen,
        ListenTarget::Unix("/tmp/cm-psock/abc.sock".into())
    );
    assert_eq!(env.library_roots.len(), 1);
    assert_eq!(env.library_roots[0].roots[0].root_id, "r1");

    let standalone = PluginRuntimeEnv::parse(
        &BTreeMap::new(),
        &["--listen".into(), "127.0.0.1:19999".into()],
    )
    .unwrap();
    assert_eq!(
        standalone.listen,
        ListenTarget::Tcp("127.0.0.1:19999".parse().unwrap())
    );
}

#[tokio::test]
async fn unix_socket_server_sets_0600_and_serves_health_events_and_actions() {
    let tmp = tempfile::tempdir().unwrap();
    let sock_path = tmp.path().join("test.sock");
    let hub = ActionHub::default();
    hub.try_enqueue(PluginAction::LibraryRefresh(LibraryRefreshAction {
        action_id: "act-1".into(),
        library_id: Some("lib-1".into()),
        root_id: Some("root-1".into()),
        relative_paths: vec!["Movies/Demo".into()],
        paths: Vec::new(),
    }))
    .unwrap();
    hub.try_enqueue(PluginAction::LibraryRefresh(LibraryRefreshAction {
        action_id: "act-2".into(),
        paths: vec!["/strm/disk/media/tv/Show/E01.strm".into()],
        ..Default::default()
    }))
    .unwrap();

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(HealthResponse::ok("1.0.0", 0)) }),
        )
        .route(
            "/events",
            post(|Json(_ev): Json<HostEvent>| async { axum::http::StatusCode::ACCEPTED }),
        )
        .merge(hub.router());

    let (tx, rx) = oneshot::channel::<()>();
    let target = ListenTarget::Unix(sock_path.clone());
    let server = tokio::spawn(async move {
        serve_with_shutdown(&target, router, async {
            let _ = rx.await;
        })
        .await
        .unwrap();
    });

    for _ in 0..50 {
        if sock_path.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    // GET /actions/pending over UDS
    let pending_body = uds_request(&sock_path, "GET", "/actions/pending?limit=10", None).await;
    assert!(pending_body.contains("act-1"));
    assert!(pending_body.contains("act-2"));
    let pending_val: serde_json::Value = serde_json::from_str(&pending_body).unwrap();
    let act2 = pending_val["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["action_id"] == "act-2")
        .unwrap();
    assert!(act2.get("library_id").is_none());
    assert_eq!(act2["paths"][0], "/strm/disk/media/tv/Show/E01.strm");

    // POST /actions/act-1/ack over UDS
    let ack_json = serde_json::to_vec(&ActionAckRequest {
        outcome: ActionAckOutcome::Applied,
        detail: None,
    })
    .unwrap();
    let _ = uds_request(
        &sock_path,
        "POST",
        "/actions/act-1/ack",
        Some(ack_json.clone()),
    )
    .await;
    let _ = uds_request(&sock_path, "POST", "/actions/act-2/ack", Some(ack_json)).await;
    assert!(hub.pending(10).is_empty());

    let _ = tx.send(());
    server.await.unwrap();
    assert!(
        !sock_path.exists(),
        "socket must be removed on clean shutdown"
    );
}

async fn uds_request(
    sock: &std::path::Path,
    method: &str,
    uri: &str,
    body: Option<Vec<u8>>,
) -> String {
    let stream = UnixStream::connect(sock).await.unwrap();
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let mut builder = hyper::Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost");
    let body_bytes = if let Some(b) = body {
        builder = builder.header("content-type", "application/json");
        Bytes::from(b)
    } else {
        Bytes::new()
    };
    let req = builder.body(Full::new(body_bytes)).unwrap();
    let resp = sender.send_request(req).await.unwrap();
    assert!(resp.status().is_success(), "status={}", resp.status());
    let collected = resp.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(collected.to_vec()).unwrap()
}

#[tokio::test]
async fn review_fcd_conflicting_enqueue() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("actions.sock");
    let hub = ActionHub::default();
    let action = |path: &str| {
        PluginAction::LibraryRefresh(LibraryRefreshAction {
            action_id: "pending-1".into(),
            paths: vec![path.into()],
            ..Default::default()
        })
    };
    hub.try_enqueue(action("/library/A")).unwrap();
    let router = hub.router();
    let target = ListenTarget::Unix(sock.clone());
    let (tx, rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        serve_with_shutdown(&target, router, async {
            let _ = rx.await;
        })
        .await
        .unwrap();
    });
    for _ in 0..50 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let stream = UnixStream::connect(&sock).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    let driver = tokio::spawn(conn);
    let req = hyper::Request::get("/actions/stream")
        .header("host", "localhost")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let mut body = sender.send_request(req).await.unwrap().into_body();
    let second = hub.try_enqueue(action("/library/B"));
    let mut delivered = String::new();
    if second.is_ok() {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !delivered.contains("\n\n") {
                let frame = body.frame().await.unwrap().unwrap().into_data().unwrap();
                delivered.push_str(&String::from_utf8_lossy(&frame));
            }
        })
        .await
        .unwrap();
    }
    let pending = hub.pending(10);
    drop(body);
    drop(sender);
    driver.abort();
    let _ = tx.send(());
    server.await.unwrap();
    assert_eq!(pending, vec![action("/library/A")]);
    assert!(
        second.is_err(),
        "pending=A, second accepted, SSE={delivered}"
    );
}

async fn read_one_sse_frame(body: &mut hyper::body::Incoming) -> String {
    let mut delivered = String::new();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !delivered.contains("\n\n") {
            let frame = body.frame().await.unwrap().unwrap().into_data().unwrap();
            delivered.push_str(&String::from_utf8_lossy(&frame));
        }
    })
    .await
    .unwrap();
    delivered
}

#[tokio::test]
async fn review_fcd_action_enqueue_controls() {
    use crawler_process_plugin_sdk::{ActionStore, EnqueueOutcome, MemoryActionStore};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let make_refresh = |id: &str, path: &str| {
        PluginAction::LibraryRefresh(LibraryRefreshAction {
            action_id: id.into(),
            paths: vec![path.into()],
            ..Default::default()
        })
    };

    // 1. Identical duplicate, conflicting path, and conflicting kind emit NO SSE frame
    //    (proven via a fresh boundary action arriving as the very next frame) and do not move cursor.
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("controls.sock");
    let hub = ActionHub::default();
    let target = ListenTarget::Unix(sock.clone());
    let router = hub.router();
    let (tx, rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        serve_with_shutdown(&target, router, async {
            let _ = rx.await;
        })
        .await
        .unwrap();
    });
    for _ in 0..50 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let stream = UnixStream::connect(&sock).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    let driver = tokio::spawn(conn);
    let req = hyper::Request::get("/actions/stream")
        .header("host", "localhost")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let mut body = sender.send_request(req).await.unwrap().into_body();

    hub.try_enqueue(make_refresh("id-1", "/library/A")).unwrap();
    let frame1 = read_one_sse_frame(&mut body).await;
    assert!(
        frame1.contains("id-1") && frame1.contains("/library/A"),
        "{frame1}"
    );
    let page_before = hub.pending_page(None, 10);

    // Duplicate exact match succeeds idempotently without changing cursor.
    hub.try_enqueue(make_refresh("id-1", "/library/A")).unwrap();
    assert_eq!(hub.pending_page(None, 10), page_before);

    // Conflicting path returns error without leaking raw path.
    let err_path = hub
        .try_enqueue(make_refresh("id-1", "/library/B"))
        .unwrap_err();
    assert!(err_path.contains("conflicting"), "{err_path}");
    assert!(!err_path.contains("/library/B"), "{err_path}");

    // Conflicting action kind with same id is rejected.
    let wrong_kind =
        PluginAction::ReplaceWithStrm(crawler_process_plugin_sdk::ReplaceWithStrmAction {
            action_id: "id-1".into(),
            library_id: "lib-1".into(),
            root_id: None,
            file_id: None,
            file_revision: None,
            source_version: None,
            relative_path: "a.mkv".into(),
            strm_url: "https://example.invalid/a".into(),
            delete_local: false,
            expected_size_bytes: None,
        });
    assert!(
        hub.try_enqueue(wrong_kind)
            .unwrap_err()
            .contains("conflicting")
    );

    // Fresh boundary action must be the very next frame on the SSE stream.
    hub.try_enqueue(make_refresh("boundary-2", "/library/Z"))
        .unwrap();
    let frame2 = read_one_sse_frame(&mut body).await;
    assert!(
        frame2.contains("boundary-2") && frame2.contains("/library/Z"),
        "expected boundary frame immediately, got: {frame2}"
    );
    drop(body);
    drop(sender);
    driver.abort();
    let _ = tx.send(());
    server.await.unwrap();

    // 2. Disconnected consumer reads initial action back from pending.
    let pending = hub.pending(10);
    assert_eq!(
        pending,
        vec![
            make_refresh("id-1", "/library/A"),
            make_refresh("boundary-2", "/library/Z"),
        ]
    );

    // 3. Concurrent conflicting enqueue produces exactly one winner matching pending & SSE.
    let tmp_c = tempfile::tempdir().unwrap();
    let sock_c = tmp_c.path().join("conc.sock");
    let conc_hub = Arc::new(ActionHub::default());
    let target_c = ListenTarget::Unix(sock_c.clone());
    let router_c = conc_hub.router();
    let (tx_c, rx_c) = oneshot::channel::<()>();
    let server_c = tokio::spawn(async move {
        serve_with_shutdown(&target_c, router_c, async {
            let _ = rx_c.await;
        })
        .await
        .unwrap();
    });
    for _ in 0..50 {
        if sock_c.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let stream_c = UnixStream::connect(&sock_c).await.unwrap();
    let (mut sender_c, conn_c) = hyper::client::conn::http1::handshake(TokioIo::new(stream_c))
        .await
        .unwrap();
    let driver_c = tokio::spawn(conn_c);
    let mut body_c = sender_c
        .send_request(
            hyper::Request::get("/actions/stream")
                .header("host", "localhost")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await
        .unwrap()
        .into_body();
    let h1 = Arc::clone(&conc_hub);
    let h2 = Arc::clone(&conc_hub);
    let (r1, r2) = tokio::join!(
        tokio::spawn(async move { h1.try_enqueue(make_refresh("race-1", "/library/X")) }),
        tokio::spawn(async move { h2.try_enqueue(make_refresh("race-1", "/library/Y")) }),
    );
    let r1 = r1.unwrap();
    let r2 = r2.unwrap();
    assert_eq!(r1.is_ok() as u8 + r2.is_ok() as u8, 1);
    let winner_path = if r1.is_ok() {
        "/library/X"
    } else {
        "/library/Y"
    };
    let expected = make_refresh("race-1", winner_path);
    assert_eq!(conc_hub.pending(10), vec![expected.clone()]);
    let race_frame = read_one_sse_frame(&mut body_c).await;
    assert!(race_frame.contains(winner_path), "{race_frame}");
    conc_hub
        .try_enqueue(make_refresh("race-boundary", "/library/W"))
        .unwrap();
    let race_boundary = read_one_sse_frame(&mut body_c).await;
    assert!(race_boundary.contains("race-boundary"), "{race_boundary}");
    drop(body_c);
    drop(sender_c);
    driver_c.abort();
    let _ = tx_c.send(());
    server_c.await.unwrap();

    // 4. Failing custom ActionStore never broadcasts on SSE.
    struct FailingStore {
        fail: AtomicBool,
        inner: MemoryActionStore,
    }
    impl ActionStore for FailingStore {
        fn try_push(&self, action: PluginAction) -> Result<EnqueueOutcome, String> {
            if self.fail.load(Ordering::SeqCst) {
                return Err("disk full".into());
            }
            self.inner.try_push(action)
        }
        fn ack(&self, action_id: &str, ack: &crawler_process_plugin_sdk::ActionAckRequest) -> bool {
            self.inner.ack(action_id, ack)
        }
        fn pending_page(
            &self,
            after_cursor: Option<&str>,
            limit: usize,
        ) -> crawler_process_plugin_sdk::PendingActionsPage {
            self.inner.pending_page(after_cursor, limit)
        }
    }
    let tmp_f = tempfile::tempdir().unwrap();
    let sock_f = tmp_f.path().join("fail.sock");
    let store = Arc::new(FailingStore {
        fail: AtomicBool::new(true),
        inner: MemoryActionStore::default(),
    });
    let fail_hub = ActionHub::new(store.clone());
    let target_f = ListenTarget::Unix(sock_f.clone());
    let router_f = fail_hub.router();
    let (tx_f, rx_f) = oneshot::channel::<()>();
    let server_f = tokio::spawn(async move {
        serve_with_shutdown(&target_f, router_f, async {
            let _ = rx_f.await;
        })
        .await
        .unwrap();
    });
    for _ in 0..50 {
        if sock_f.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let stream_f = UnixStream::connect(&sock_f).await.unwrap();
    let (mut sender_f, conn_f) = hyper::client::conn::http1::handshake(TokioIo::new(stream_f))
        .await
        .unwrap();
    let driver_f = tokio::spawn(conn_f);
    let mut body_f = sender_f
        .send_request(
            hyper::Request::get("/actions/stream")
                .header("host", "localhost")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await
        .unwrap()
        .into_body();
    assert_eq!(
        fail_hub
            .try_enqueue(make_refresh("fail-1", "/library/F"))
            .unwrap_err(),
        "disk full"
    );
    assert!(fail_hub.pending(10).is_empty());
    store.fail.store(false, Ordering::SeqCst);
    fail_hub
        .try_enqueue(make_refresh("ok-2", "/library/G"))
        .unwrap();
    let ok_frame = read_one_sse_frame(&mut body_f).await;
    assert!(
        ok_frame.contains("ok-2") && !ok_frame.contains("fail-1"),
        "{ok_frame}"
    );
    drop(body_f);
    drop(sender_f);
    driver_f.abort();
    let _ = tx_f.send(());
    server_f.await.unwrap();
}
