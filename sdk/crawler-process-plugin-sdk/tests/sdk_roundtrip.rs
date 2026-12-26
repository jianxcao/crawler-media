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
    hub.enqueue(PluginAction::LibraryRefresh(LibraryRefreshAction {
        action_id: "act-1".into(),
        library_id: Some("lib-1".into()),
        root_id: Some("root-1".into()),
        relative_paths: vec!["Movies/Demo".into()],
        paths: Vec::new(),
    }));
    hub.enqueue(PluginAction::LibraryRefresh(LibraryRefreshAction {
        action_id: "act-2".into(),
        paths: vec!["/strm/disk/media/tv/Show/E01.strm".into()],
        ..Default::default()
    }));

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
