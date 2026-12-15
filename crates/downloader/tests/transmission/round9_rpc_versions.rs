use super::*;
use std::io::Write;
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

struct StatefulTxStub {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    torrents: Arc<parking_lot::Mutex<Vec<StubTorrent>>>,
    requests: Arc<parking_lot::Mutex<Vec<serde_json::Value>>>,
    fail_torrent_set: Arc<AtomicBool>,
    force_duplicate_on_add: Arc<AtomicBool>,
}

#[derive(Clone, Debug)]
struct StubTorrent {
    id: i64,
    hash: String,
    labels: Vec<String>,
}

impl StatefulTxStub {
    fn start(rpc_version: u64, session_id: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let torrents: Arc<parking_lot::Mutex<Vec<StubTorrent>>> =
            Arc::new(parking_lot::Mutex::new(Vec::new()));
        let requests: Arc<parking_lot::Mutex<Vec<serde_json::Value>>> =
            Arc::new(parking_lot::Mutex::new(Vec::new()));
        let fail_torrent_set = Arc::new(AtomicBool::new(false));
        let force_duplicate_on_add = Arc::new(AtomicBool::new(false));
        let next_id = Arc::new(std::sync::atomic::AtomicI64::new(1));

        let (st, ts, reqs, fail_set, dup_add) = (
            Arc::clone(&stop),
            Arc::clone(&torrents),
            Arc::clone(&requests),
            Arc::clone(&fail_torrent_set),
            Arc::clone(&force_duplicate_on_add),
        );
        std::thread::spawn(move || {
            while !st.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                            .ok();
                        let raw = read_http_request(&mut stream);
                        let body_str = raw.split("\r\n\r\n").nth(1).unwrap_or("{}");
                        let rpc: serde_json::Value = serde_json::from_str(body_str)
                            .unwrap_or_else(|_| serde_json::json!({}));
                        reqs.lock().push(rpc.clone());
                        let method = rpc["method"].as_str().unwrap_or("");
                        let args = &rpc["arguments"];

                        let resp_body = match method {
                            "session-get" => serde_json::json!({
                                "result": "success",
                                "arguments": { "rpc-version": rpc_version, "download-dir": "/downloads" }
                            })
                            .to_string(),
                            "torrent-get" => {
                                let ids = args["ids"].as_array();
                                let guard = ts.lock();
                                let rows: Vec<serde_json::Value> = guard
                                    .iter()
                                    .filter(|t| {
                                        ids.is_none_or(|list| {
                                            list.iter().any(|v| {
                                                v.as_i64() == Some(t.id)
                                                    || v.as_str().is_some_and(|h| {
                                                        h.eq_ignore_ascii_case(&t.hash)
                                                    })
                                            })
                                        })
                                    })
                                    .map(|t| {
                                        let mut obj = serde_json::json!({
                                            "id": t.id,
                                            "hashString": t.hash,
                                            "error": 0,
                                            "status": 4,
                                        });
                                        if rpc_version >= 16 {
                                            obj["labels"] = serde_json::json!(t.labels);
                                        }
                                        obj
                                    })
                                    .collect();
                                serde_json::json!({
                                    "result": "success",
                                    "arguments": { "torrents": rows }
                                })
                                .to_string()
                            }
                            "torrent-add" => {
                                let b64 = args["metainfo"].as_str().unwrap_or("");
                                let bytes = base64::Engine::decode(
                                    &base64::engine::general_purpose::STANDARD,
                                    b64,
                                )
                                .unwrap_or_default();
                                let hash = downloader::torrent_info_hash(&bytes)
                                    .unwrap_or_else(|| "unknown".into());
                                let mut guard = ts.lock();
                                if let Some(existing) = guard
                                    .iter()
                                    .find(|t| t.hash.eq_ignore_ascii_case(&hash))
                                    .cloned()
                                {
                                    serde_json::json!({
                                        "result": "success",
                                        "arguments": {
                                            "torrent-duplicate": {
                                                "id": existing.id,
                                                "hashString": existing.hash
                                            }
                                        }
                                    })
                                    .to_string()
                                } else if dup_add.load(Ordering::SeqCst) {
                                    // Simulate race where external task was added between pre-check and torrent-add.
                                    let id = next_id.fetch_add(1, Ordering::SeqCst);
                                    guard.push(StubTorrent {
                                        id,
                                        hash: hash.clone(),
                                        labels: vec!["keep-foreign".into()],
                                    });
                                    serde_json::json!({
                                        "result": "success",
                                        "arguments": {
                                            "torrent-duplicate": {
                                                "id": id,
                                                "hashString": hash
                                            }
                                        }
                                    })
                                    .to_string()
                                } else {
                                    let id = next_id.fetch_add(1, Ordering::SeqCst);
                                    // Per Transmission RPC spec: RPC 16 ignores `labels` on torrent-add;
                                    // RPC 17+ accepts `labels` on torrent-add.
                                    let labels = if rpc_version >= 17 {
                                        args["labels"]
                                            .as_array()
                                            .into_iter()
                                            .flatten()
                                            .filter_map(|v| v.as_str().map(str::to_string))
                                            .collect()
                                    } else {
                                        Vec::new()
                                    };
                                    guard.push(StubTorrent {
                                        id,
                                        hash: hash.clone(),
                                        labels,
                                    });
                                    serde_json::json!({
                                        "result": "success",
                                        "arguments": {
                                            "torrent-added": {
                                                "id": id,
                                                "hashString": hash
                                            }
                                        }
                                    })
                                    .to_string()
                                }
                            }
                            "torrent-set" => {
                                if fail_set.load(Ordering::SeqCst) {
                                    serde_json::json!({
                                        "result": "injected torrent-set failure",
                                        "arguments": {}
                                    })
                                    .to_string()
                                } else {
                                    if rpc_version >= 16
                                        && let Some(new_labels) = args["labels"].as_array()
                                    {
                                        let labels: Vec<String> = new_labels
                                            .iter()
                                            .filter_map(|v| v.as_str().map(str::to_string))
                                            .collect();
                                        let ids = args["ids"].as_array();
                                        let mut guard = ts.lock();
                                        for t in guard.iter_mut() {
                                            let matches = ids.is_none_or(|list| {
                                                list.iter().any(|v| {
                                                    v.as_i64() == Some(t.id)
                                                        || v.as_str().is_some_and(|h| {
                                                            h.eq_ignore_ascii_case(&t.hash)
                                                        })
                                                })
                                            });
                                            if matches {
                                                t.labels = labels.clone();
                                            }
                                        }
                                    }
                                    serde_json::json!({ "result": "success", "arguments": {} })
                                        .to_string()
                                }
                            }
                            _ => serde_json::json!({ "result": "success", "arguments": {} })
                                .to_string(),
                        };

                        let http = format!(
                            "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: {session_id}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                            resp_body.len()
                        );
                        let _ = stream.write_all(http.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            stop,
            torrents,
            requests,
            fail_torrent_set,
            force_duplicate_on_add,
        }
    }

    fn url(&self) -> String {
        format!("http://{}/transmission/rpc", self.addr)
    }
}

impl Drop for StatefulTxStub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn read_http_request(stream: &mut std::net::TcpStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_end = None;
    let mut content_len = 0usize;
    loop {
        match std::io::Read::read(stream, &mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let hdr = String::from_utf8_lossy(&buf[..pos]);
                    for line in hdr.lines() {
                        if let Some(rest) = line
                            .strip_prefix("Content-Length:")
                            .or_else(|| line.strip_prefix("content-length:"))
                        {
                            content_len = rest.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && buf.len() >= end + content_len
                {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

#[test]
fn rpc_v16_applies_and_verifies_labels_after_add_and_preserves_duplicate_foreign_labels() {
    let parsed = parse_verified_torrent(SAMPLE_TORRENT).unwrap();

    // 1. RPC 16 normal add: torrent-add ignores labels, torrent-set applies labels on numeric ID.
    let stub16 = StatefulTxStub::start(16, "sess-16");
    let dl16 = TransmissionDownloader::connect(TransmissionConfig {
        url: stub16.url(),
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();
    assert!(dl16.supports_labels());
    let opts = default_options();
    let res = dl16.submit_verified(&sample_payload(), &opts).unwrap();
    assert!(
        matches!(
            res,
            ClientSubmitResult::Added {
                already_owned: false,
                receipt: Some(downloader::CreationReceipt {
                    session_id: Some(ref s),
                    task_instance_id: Some(ref id),
                    ..
                }),
                ..
            } if s == "sess-16" && id == "1"
        ),
        "RPC 16 add must succeed with creation receipt: {res:?}"
    );
    let q = dl16
        .query_task_status(&parsed.info_hash, &opts.ownership_tag)
        .unwrap();
    assert!(q.exists);
    assert!(
        q.owned_by_tag,
        "RPC 16 task must carry ownership tag after submit_verified"
    );
    assert_eq!(q.session_id.as_deref(), Some("sess-16"));
    assert_eq!(q.task_instance_id.as_deref(), Some("1"));

    // Verify torrent-set used numeric id [1] rather than hash.
    let set_req = stub16
        .requests
        .lock()
        .iter()
        .find(|r| r["method"] == "torrent-set" && r["arguments"].get("labels").is_some())
        .cloned()
        .expect("RPC 16 must issue torrent-set with labels");
    assert_eq!(set_req["arguments"]["ids"], serde_json::json!([1]));

    // 2. RPC 16 torrent-set failure -> UnknownOutcome preserving CreationReceipt for recovery.
    let stub16_fail = StatefulTxStub::start(16, "sess-16-fail");
    stub16_fail.fail_torrent_set.store(true, Ordering::SeqCst);
    let dl16_fail = TransmissionDownloader::connect(TransmissionConfig {
        url: stub16_fail.url(),
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();
    let fail_res = dl16_fail.submit_verified(&sample_payload(), &opts).unwrap();
    assert!(
        matches!(
            fail_res,
            ClientSubmitResult::UnknownOutcome {
                receipt: Some(downloader::CreationReceipt {
                    session_id: Some(ref s),
                    task_instance_id: Some(ref id),
                    ..
                }),
                ..
            } if s == "sess-16-fail" && id == "1"
        ),
        "RPC 16 label-write failure must return UnknownOutcome with creation receipt: {fail_res:?}"
    );

    // 3. RPC 16 torrent-duplicate must NOT modify existing foreign task labels.
    let stub16_dup = StatefulTxStub::start(16, "sess-16-dup");
    stub16_dup
        .force_duplicate_on_add
        .store(true, Ordering::SeqCst);
    let dl16_dup = TransmissionDownloader::connect(TransmissionConfig {
        url: stub16_dup.url(),
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();
    let dup_res = dl16_dup.submit_verified(&sample_payload(), &opts).unwrap();
    assert!(matches!(
        dup_res,
        ClientSubmitResult::ForeignDuplicate { .. }
    ));
    assert_eq!(
        stub16_dup.torrents.lock()[0].labels,
        vec!["keep-foreign".to_string()],
        "RPC 16 torrent-duplicate must leave existing foreign task labels untouched"
    );

    // 4. RPC 17 sets labels directly on torrent-add without needing a separate label torrent-set.
    let stub17 = StatefulTxStub::start(17, "sess-17");
    let dl17 = TransmissionDownloader::connect(TransmissionConfig {
        url: stub17.url(),
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();
    assert!(dl17.supports_labels());
    let res17 = dl17.submit_verified(&sample_payload(), &opts).unwrap();
    assert!(matches!(
        res17,
        ClientSubmitResult::Added {
            already_owned: false,
            ..
        }
    ));
    let q17 = dl17
        .query_task_status(&parsed.info_hash, &opts.ownership_tag)
        .unwrap();
    assert!(q17.owned_by_tag);
    assert!(
        !stub17
            .requests
            .lock()
            .iter()
            .any(|r| r["method"] == "torrent-set" && r["arguments"].get("labels").is_some()),
        "RPC 17 must set labels in torrent-add directly"
    );

    // 5. RPC 15 has supports_labels=false and sends neither torrent-add labels nor torrent-set labels.
    let stub15 = StatefulTxStub::start(15, "sess-15");
    let dl15 = TransmissionDownloader::connect(TransmissionConfig {
        url: stub15.url(),
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();
    assert!(!dl15.supports_labels());
    let res15 = dl15.submit_verified(&sample_payload(), &opts).unwrap();
    assert!(matches!(
        res15,
        ClientSubmitResult::Added {
            already_owned: false,
            receipt: Some(downloader::CreationReceipt {
                session_id: Some(ref s),
                task_instance_id: Some(ref id),
                ..
            }),
            ..
        } if s == "sess-15" && id == "1"
    ));
    let add15 = stub15
        .requests
        .lock()
        .iter()
        .find(|r| r["method"] == "torrent-add")
        .cloned()
        .unwrap();
    assert!(add15["arguments"].get("labels").is_none());
}

struct SessionSwitchStub {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    active_session: Arc<parking_lot::Mutex<String>>,
    torrents: Arc<parking_lot::Mutex<Vec<StubTorrent>>>,
    remove_calls: Arc<parking_lot::Mutex<Vec<serde_json::Value>>>,
}

impl SessionSwitchStub {
    fn start(initial_session: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let active_session = Arc::new(parking_lot::Mutex::new(initial_session.to_string()));
        let torrents: Arc<parking_lot::Mutex<Vec<StubTorrent>>> =
            Arc::new(parking_lot::Mutex::new(Vec::new()));
        let remove_calls: Arc<parking_lot::Mutex<Vec<serde_json::Value>>> =
            Arc::new(parking_lot::Mutex::new(Vec::new()));

        let (st, sess, ts, rems) = (
            Arc::clone(&stop),
            Arc::clone(&active_session),
            Arc::clone(&torrents),
            Arc::clone(&remove_calls),
        );
        std::thread::spawn(move || {
            while !st.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                            .ok();
                        let raw = read_http_request(&mut stream);
                        let cur_sess = sess.lock().clone();
                        let sent_sess = raw
                            .lines()
                            .find_map(|l| {
                                l.strip_prefix("X-Transmission-Session-Id:")
                                    .or_else(|| l.strip_prefix("x-transmission-session-id:"))
                            })
                            .map(str::trim);
                        if sent_sess != Some(cur_sess.as_str()) {
                            let body = "<h1>409: Conflict</h1>";
                            let http = format!(
                                "HTTP/1.1 409 Conflict\r\nX-Transmission-Session-Id: {cur_sess}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(http.as_bytes());
                            continue;
                        }
                        let body_str = raw.split("\r\n\r\n").nth(1).unwrap_or("{}");
                        let rpc: serde_json::Value = serde_json::from_str(body_str)
                            .unwrap_or_else(|_| serde_json::json!({}));
                        let method = rpc["method"].as_str().unwrap_or("");
                        let args = &rpc["arguments"];
                        let resp_body = match method {
                            "session-get" => serde_json::json!({
                                "result": "success",
                                "arguments": { "rpc-version": 15 }
                            })
                            .to_string(),
                            "torrent-get" => {
                                let rows: Vec<serde_json::Value> = ts
                                    .lock()
                                    .iter()
                                    .map(|t| {
                                        serde_json::json!({
                                            "id": t.id,
                                            "hashString": t.hash,
                                            "error": 0,
                                            "status": 4,
                                        })
                                    })
                                    .collect();
                                serde_json::json!({
                                    "result": "success",
                                    "arguments": { "torrents": rows }
                                })
                                .to_string()
                            }
                            "torrent-remove" => {
                                rems.lock().push(args.clone());
                                if let Some(ids) = args["ids"].as_array() {
                                    let mut g = ts.lock();
                                    for v in ids {
                                        if let Some(id) = v.as_i64() {
                                            g.retain(|t| t.id != id);
                                        }
                                    }
                                }
                                serde_json::json!({ "result": "success", "arguments": {} })
                                    .to_string()
                            }
                            _ => serde_json::json!({ "result": "success", "arguments": {} })
                                .to_string(),
                        };
                        let http = format!(
                            "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: {cur_sess}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                            resp_body.len()
                        );
                        let _ = stream.write_all(http.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            stop,
            active_session,
            torrents,
            remove_calls,
        }
    }

    fn url(&self) -> String {
        format!("http://{}/transmission/rpc", self.addr)
    }
}

impl Drop for SessionSwitchStub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[test]
fn session_rollover_refuses_stale_numeric_id_delete_and_preserves_new_session_task() {
    let stub = SessionSwitchStub::start("sess-A");
    let hash_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
    let hash_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string();
    stub.torrents.lock().push(StubTorrent {
        id: 7,
        hash: hash_a.clone(),
        labels: vec![],
    });

    let dl = TransmissionDownloader::connect(TransmissionConfig {
        url: stub.url(),
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();
    let q_a = dl.query_task_status(&hash_a, "cm-op:a").unwrap();
    assert_eq!(q_a.task_instance_id.as_deref(), Some("7"));
    assert_eq!(q_a.session_id.as_deref(), Some("sess-A"));

    // Daemon restarts into Session B where a DIFFERENT torrent reuses numeric ID 7.
    *stub.active_session.lock() = "sess-B".into();
    *stub.torrents.lock() = vec![StubTorrent {
        id: 7,
        hash: hash_b.clone(),
        labels: vec![],
    }];

    // Deleting ID 7 from Session A gets a 409 challenge with sess-B and MUST abort without retrying.
    let err = dl.delete_task_instance(&hash_a, "7", q_a.session_id.as_deref(), false);
    assert!(
        err.is_err(),
        "instance delete across session rollover must fail instead of retrying on 409"
    );
    assert_eq!(
        stub.torrents.lock().len(),
        1,
        "Session B task reusing ID 7 must survive stale Session A delete"
    );
    assert_eq!(stub.torrents.lock()[0].hash, hash_b);
    assert!(
        stub.remove_calls.lock().is_empty(),
        "no torrent-remove may execute in Session B for Session A's ID 7"
    );

    // Even after another request refreshed the shared client's cached token to sess-B,
    // deleting with stale sess-A evidence must STILL fail immediately without touching Session B.
    let q_b = dl.query_task_status(&hash_b, "cm-op:b").unwrap();
    assert_eq!(q_b.session_id.as_deref(), Some("sess-B"));
    assert_eq!(q_b.task_instance_id.as_deref(), Some("7"));
    let err_cached = dl.delete_task_instance(&hash_a, "7", q_a.session_id.as_deref(), false);
    assert!(
        err_cached.is_err(),
        "stale session evidence must be rejected even when shared client token is now sess-B"
    );
    assert!(stub.remove_calls.lock().is_empty());
    assert_eq!(stub.torrents.lock().len(), 1);

    // Positive control: deleting Session B's own verified instance with sess-B succeeds
    // and preserves delete-local-data=false.
    dl.delete_task_instance(&hash_b, "7", q_b.session_id.as_deref(), false)
        .unwrap();
    assert!(stub.torrents.lock().is_empty());
    let calls = stub.remove_calls.lock();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["ids"], serde_json::json!([7]));
    assert_eq!(calls[0]["delete-local-data"], serde_json::json!(false));
}
