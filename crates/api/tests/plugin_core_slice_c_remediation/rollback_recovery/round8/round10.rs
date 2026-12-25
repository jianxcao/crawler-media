use super::*;
use std::io::Write;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

type OnceHook = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

struct Rpc15ReplayStub {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    session: Arc<Mutex<String>>,
    torrents: Arc<Mutex<Vec<(i64, String)>>>,
    fail_get: Arc<AtomicBool>,
    on_add: OnceHook,
}

impl Rpc15ReplayStub {
    fn start(expected_hash: String, initial_session: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let session = Arc::new(Mutex::new(initial_session.to_string()));
        let torrents: Arc<Mutex<Vec<(i64, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let fail_get = Arc::new(AtomicBool::new(false));
        let on_add: OnceHook = Arc::new(Mutex::new(None));
        let next_id = Arc::new(AtomicI64::new(1));

        let (st, sess, ts, fg, oa, nid) = (
            Arc::clone(&stop),
            Arc::clone(&session),
            Arc::clone(&torrents),
            Arc::clone(&fail_get),
            Arc::clone(&on_add),
            Arc::clone(&next_id),
        );
        std::thread::spawn(move || {
            while !st.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                            .ok();
                        let mut buf = vec![0u8; 65536];
                        let n = std::io::Read::read(&mut stream, &mut buf).unwrap_or(0);
                        let raw = String::from_utf8_lossy(&buf[..n]).into_owned();
                        let body_str = raw.split("\r\n\r\n").nth(1).unwrap_or("{}");
                        let rpc: serde_json::Value = serde_json::from_str(body_str)
                            .unwrap_or_else(|_| serde_json::json!({}));
                        let method = rpc["method"].as_str().unwrap_or("");
                        let cur_sess = sess.lock().unwrap().clone();
                        if method == "torrent-get" && fg.load(Ordering::Relaxed) {
                            let http = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(http.as_bytes());
                            continue;
                        }
                        let resp_body = match method {
                            "session-get" => serde_json::json!({
                                "result": "success",
                                "arguments": { "rpc-version": 15 }
                            })
                            .to_string(),
                            "torrent-add" => {
                                let mut guard = ts.lock().unwrap();
                                if let Some((id, h)) = guard.first().cloned() {
                                    serde_json::json!({
                                        "result": "success",
                                        "arguments": {
                                            "torrent-duplicate": { "id": id, "hashString": h }
                                        }
                                    })
                                    .to_string()
                                } else {
                                    let id = nid.fetch_add(1, Ordering::SeqCst);
                                    guard.push((id, expected_hash.clone()));
                                    drop(guard);
                                    if let Some(hook) = oa.lock().unwrap().take() {
                                        hook();
                                    }
                                    serde_json::json!({
                                        "result": "success",
                                        "arguments": {
                                            "torrent-added": { "id": id, "hashString": expected_hash }
                                        }
                                    })
                                    .to_string()
                                }
                            }
                            "torrent-get" => {
                                let rows: Vec<serde_json::Value> = ts
                                    .lock()
                                    .unwrap()
                                    .iter()
                                    .map(|(id, h)| {
                                        serde_json::json!({
                                            "id": id,
                                            "hashString": h,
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
            session,
            torrents,
            fail_get,
            on_add,
        }
    }

    fn url(&self) -> String {
        format!("http://{}/transmission/rpc", self.addr)
    }
}

impl Drop for Rpc15ReplayStub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

async fn seed_uncertain_rpc15_rollback(
    dir: &tempfile::TempDir,
    srv: &StubTorrentServer,
    hash: &str,
    idem: &str,
) -> (
    HttpEnv,
    Rpc15ReplayStub,
    domain::DownloaderId,
    domain::SiteId,
    SubscribeId,
    serde_json::Value,
    store::DownloadOperationRecord,
) {
    let stub = Rpc15ReplayStub::start(hash.to_string(), "sess-r10-replay");
    let placeholder_dl = Arc::new(MemoryDownloader::new(dir.path().join("unused")));
    let env = make_custom_env(dir, "", placeholder_dl, Some(srv.addr));
    let dl_id = domain::DownloaderId::new();
    env.state
        .store()
        .insert_downloader(&store::DownloaderRow {
            id: dl_id,
            name: "tx-rpc15-replay".into(),
            kind: "transmission".into(),
            url: stub.url(),
            username: None,
            password: None,
            api_key: None,
            category: None,
            path_maps: vec![],
            is_default: false,
            enabled: true,
        })
        .unwrap();
    let site_id = seed_site(&env, "Rpc15ReplaySite", &srv.url(""), "demo");
    let mut site = env.state.store().get_site(site_id).unwrap().unwrap();
    site.downloader_id = Some(dl_id);
    env.state
        .store()
        .save_site(&site, store::ManualCredentialWrite::Unchanged)
        .unwrap();
    let sub_id = create_sub(&env, "tv", "Rpc15 Replay").await;

    let store_for_hook = env.state.store();
    let fg_for_hook = Arc::clone(&stub.fail_get);
    *stub.on_add.lock().unwrap() = Some(Box::new(move || {
        set_sub_season(store_for_hook.as_ref(), sub_id, 3);
        fg_for_hook.store(true, Ordering::Relaxed);
    }));

    let body = json!({
        "download_url": srv.url("replay.torrent"),
        "title": "Rpc15.Replay.S01E01.1080p.WEB-DL",
        "site_id": site_id.to_string(),
        "subscribe_id": sub_id.to_string(),
    });
    let (st1, b1) = post_json(
        &env,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", idem)],
        body.clone(),
    )
    .await;
    assert_err(st1, &b1, StatusCode::CONFLICT, "subscription.changed");

    let op = find_manual_op(env.state.store().as_ref(), &format!("manual-http:{idem}")).unwrap();
    let own = ownership_for_op(env.state.store().as_ref(), &op);
    assert_eq!(own.ownership_state, store::DownloadOwnershipState::Unproven);
    assert_eq!(own.session_id.as_deref(), Some("sess-r10-replay"));
    assert_eq!(own.task_instance_id.as_deref(), Some("1"));

    // Restore original subscription season and reconnect stub.
    set_sub_season(env.state.store().as_ref(), sub_id, 1);
    stub.fail_get.store(false, Ordering::Relaxed);

    (env, stub, dl_id, site_id, sub_id, body, op)
}

#[tokio::test]
async fn rpc15_uncertain_rollback_replay_verifies_persisted_receipt_and_handles_controls() {
    let t_bytes = minimal_torrent_bytes("Rpc15.Replay.S01E01.1080p.WEB-DL", 4096);
    let hash = torrent_info_hash(&t_bytes).unwrap();
    let srv = StubTorrentServer::start(t_bytes);

    // 1. Positive case: same endpoint, same session, same ID 1 -> HTTP 200, reuses original op,
    //    1 remote task, 1 pending entry, ownership restored to Owned.
    let dir1 = tempfile::tempdir_in("/tmp").unwrap();
    let (env1, stub1, _dl1, _site1, sub1, body1, op1) =
        seed_uncertain_rpc15_rollback(&dir1, &srv, &hash, "rpc15-replay-ok").await;
    let (st_ok, b_ok) = post_json(
        &env1,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", "rpc15-replay-ok")],
        body1,
    )
    .await;
    let _ok_data = assert_ok(st_ok, &b_ok, StatusCode::OK);
    let replayed_op =
        find_manual_op(env1.state.store().as_ref(), "manual-http:rpc15-replay-ok").unwrap();
    assert_eq!(replayed_op.operation_id, op1.operation_id);
    assert_eq!(
        env1.state
            .store()
            .list_download_operations(&store::DownloadOperationFilter::default(), None, Some(20))
            .unwrap()
            .items
            .len(),
        1
    );
    assert_eq!(stub1.torrents.lock().unwrap().len(), 1);
    assert_eq!(env1.state.store().load_pending(sub1).unwrap().len(), 1);
    assert_eq!(
        ownership_for_op(env1.state.store().as_ref(), &op1).ownership_state,
        store::DownloadOwnershipState::Owned
    );

    // 2. Control: same session, ID 1 replaced by external ID 2 -> rejected (Foreign), ID 2 intact.
    let dir2 = tempfile::tempdir_in("/tmp").unwrap();
    let (env2, stub2, _dl2, _site2, _sub2, body2, op2) =
        seed_uncertain_rpc15_rollback(&dir2, &srv, &hash, "rpc15-replay-id2").await;
    *stub2.torrents.lock().unwrap() = vec![(2, hash.clone())];
    let (st_id2, b_id2) = post_json(
        &env2,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", "rpc15-replay-id2")],
        body2,
    )
    .await;
    assert_err(
        st_id2,
        &b_id2,
        StatusCode::BAD_REQUEST,
        "downloader.add_failed",
    );
    assert_eq!(
        ownership_for_op(env2.state.store().as_ref(), &op2).ownership_state,
        store::DownloadOwnershipState::Foreign
    );
    assert_eq!(*stub2.torrents.lock().unwrap(), vec![(2, hash.clone())]);

    // 3. Control: session rotated (sess-r10-replay -> sess-rotated) -> retryable 503, keeps Unproven.
    let dir3 = tempfile::tempdir_in("/tmp").unwrap();
    let (env3, stub3, _dl3, _site3, _sub3, body3, op3) =
        seed_uncertain_rpc15_rollback(&dir3, &srv, &hash, "rpc15-replay-rot").await;
    *stub3.session.lock().unwrap() = "sess-rotated".into();
    let (st_rot, b_rot) = post_json(
        &env3,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", "rpc15-replay-rot")],
        body3,
    )
    .await;
    assert_eq!(
        st_rot,
        StatusCode::SERVICE_UNAVAILABLE,
        "session rotation must stay retryable: {b_rot}"
    );
    assert_eq!(
        ownership_for_op(env3.state.store().as_ref(), &op3).ownership_state,
        store::DownloadOwnershipState::Unproven
    );

    // 4. Control: endpoint switched to another stub -> retryable 503, keeps Unproven.
    let dir4 = tempfile::tempdir_in("/tmp").unwrap();
    let (env4, _stub4, dl4, _site4, _sub4, body4, op4) =
        seed_uncertain_rpc15_rollback(&dir4, &srv, &hash, "rpc15-replay-ep").await;
    let stub4_other = Rpc15ReplayStub::start(hash.clone(), "sess-r10-replay");
    stub4_other.torrents.lock().unwrap().push((1, hash.clone()));
    env4.state
        .store()
        .mutate_downloader(dl4, false, |cfg| {
            cfg.url = stub4_other.url();
            Ok(())
        })
        .unwrap();
    let (st_ep, b_ep) = post_json(
        &env4,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", "rpc15-replay-ep")],
        body4,
    )
    .await;
    assert_eq!(
        st_ep,
        StatusCode::SERVICE_UNAVAILABLE,
        "endpoint change must stay retryable: {b_ep}"
    );
    assert_eq!(
        ownership_for_op(env4.state.store().as_ref(), &op4).ownership_state,
        store::DownloadOwnershipState::Unproven
    );
}

#[tokio::test]
async fn rpc15_uncertain_rollback_replay_with_prior_foreign_or_broken_row_succeeds() {
    let t_bytes = minimal_torrent_bytes("Rpc15.Replay.Prior.S01E01.1080p.WEB-DL", 4096);
    let hash = torrent_info_hash(&t_bytes).unwrap();
    let srv = StubTorrentServer::start(t_bytes);

    for (label, prior_state, prior_prov) in [
        (
            "prior-foreign",
            store::DownloadOwnershipState::Foreign,
            store::DownloadProvenanceKind::ExistingForeign,
        ),
        (
            "prior-broken",
            store::DownloadOwnershipState::Broken,
            store::DownloadProvenanceKind::BrokenExisting,
        ),
    ] {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let idem = format!("rpc15-replay-{label}");
        let (env, stub, dl_id, site_id, sub_id, body, op) =
            seed_uncertain_rpc15_rollback(&dir, &srv, &hash, &idem).await;

        // Seed an older operation + Foreign/Broken ownership row on the same (dl_id, info_hash).
        let old_op_id = domain::PluginOperationId::new().to_string();
        let old_tag = format!("cm-op:{old_op_id}");
        env.state
            .store()
            .accept_download_operation(&store::AcceptDownloadOperationInput {
                operation_id: old_op_id.clone(),
                idempotency_key: format!("prior-{label}"),
                source_kind: "manual".into(),
                subscribe_id: Some(sub_id),
                plugin_id: None,
                subject: "manual-http".into(),
                cause_id: "prior-cause".into(),
                site_id: Some(site_id),
                downloader_id: Some(dl_id),
                endpoint_fingerprint: op.endpoint_fingerprint.clone(),
                enclosure: srv.url("replay.torrent"),
                ownership_tag: old_tag.clone(),
                info_hash: Some(hash.clone()),
                bytes_digest: None,
                verified_bytes: None,
                request_digest: format!("digest-{label}"),
                now_utc: 1_700_000_000,
            })
            .unwrap();
        env.state
            .store()
            .record_download_ownership(&store::RecordDownloadOwnershipInput {
                downloader_id: dl_id,
                ownership_tag: old_tag.clone(),
                info_hash: Some(hash.clone()),
                operation_id: old_op_id.clone(),
                subscribe_id: Some(sub_id),
                plugin_id: None,
                subject: "manual-http".into(),
                site_id: Some(site_id),
                enclosure: srv.url("replay.torrent"),
                ownership_state: prior_state,
                provenance_kind: prior_prov,
                verified_bytes: None,
                bytes_digest: None,
                endpoint_fingerprint: op.endpoint_fingerprint.clone(),
                session_id: Some("sess-old".into()),
                task_instance_id: Some("999".into()),
                fresh_creation_proof: None,
                now_utc: 1_700_000_000,
            })
            .unwrap();

        // Replay with original idempotency key -> verified receipt (endpoint, sess, id=1) must return HTTP 200.
        let (st, resp) = post_json(
            &env,
            "/api/v1/downloaders/submit",
            &[("idempotency-key", idem.as_str())],
            body,
        )
        .await;
        assert_ok(st, &resp, StatusCode::OK);
        assert_eq!(env.state.store().load_pending(sub_id).unwrap().len(), 1);
        assert_eq!(stub.torrents.lock().unwrap().len(), 1);
        assert_eq!(
            ownership_for_op(env.state.store().as_ref(), &op).ownership_state,
            store::DownloadOwnershipState::Owned,
            "{label}: verified receipt must restore Owned"
        );
        // Old Foreign/Broken row remains untouched.
        let old_own = env
            .state
            .store()
            .get_download_ownership(dl_id, &old_tag)
            .unwrap()
            .unwrap();
        assert_eq!(old_own.ownership_state, prior_state);
        assert_eq!(old_own.operation_id, old_op_id);
    }
}
