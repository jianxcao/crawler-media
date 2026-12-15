use super::*;
use std::io::Write;
use std::net::TcpListener;
use std::sync::atomic::Ordering;

#[tokio::test]
async fn recreated_hash_uses_new_operation_tag_for_rollback_and_fresh_ownership_on_labeled_client()
{
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let t_bytes = minimal_torrent_bytes("Recreate.Labeled.S01E01.1080p.WEB-DL", 4096);
    let hash = torrent_info_hash(&t_bytes).unwrap();
    let srv = StubTorrentServer::start(t_bytes);

    let dl = Arc::new(
        MutatingManualDownloader::new(dir.path().join("stage")).with_endpoint("memory|dl-a"),
    );
    let env = make_custom_env(&dir, "", dl.clone(), Some(srv.addr));
    let site_id = seed_site(&env, "RecreateLabeledSite", &srv.url(""), "demo");
    let sub_id = create_sub(&env, "tv", "Recreate Labeled").await;

    let body = json!({
        "download_url": srv.url("recreate-1.torrent"),
        "title": "Recreate.Labeled.S01E01.1080p.WEB-DL",
        "site_id": site_id.to_string(),
        "subscribe_id": sub_id.to_string(),
    });

    // 1. Initial submission creates H -> historical Owned row exists.
    let (st1, b1) = post_json(
        &env,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", "recreate-lbl-1")],
        json!({
            "download_url": srv.url("recreate-1.torrent"),
            "title": "Recreate.Labeled.S01E01.1080p.WEB-DL",
            "site_id": site_id.to_string(),
        }),
    )
    .await;
    assert_ok(st1, &b1, StatusCode::OK);
    let op1 = find_manual_op(env.state.store().as_ref(), "manual-http:recreate-lbl-1").unwrap();
    assert_eq!(
        ownership_for_op(env.state.store().as_ref(), &op1).ownership_state,
        store::DownloadOwnershipState::Owned
    );

    // 2. Control: while original remote task still exists, another op reuses it preserving original ownership.
    let (st_reuse, b_reuse) = post_json(
        &env,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", "recreate-lbl-reuse")],
        json!({
            "download_url": srv.url("recreate-1.torrent"),
            "title": "Recreate.Labeled.S01E01.1080p.WEB-DL",
            "site_id": site_id.to_string(),
        }),
    )
    .await;
    assert_ok(st_reuse, &b_reuse, StatusCode::OK);
    let op_reuse =
        find_manual_op(env.state.store().as_ref(), "manual-http:recreate-lbl-reuse").unwrap();
    assert_eq!(op_reuse.outcome_code.as_deref(), Some("existing_owned"));
    assert!(
        dl.inner
            .query_task_status(&hash, &op1.ownership_tag)
            .unwrap()
            .owned_by_tag
    );

    // 3. Delete remote task while keeping historical Owned in SQLite, then resubmit with sub mutation.
    dl.inner.delete_task(&hash, false).unwrap();
    assert!(
        !dl.inner
            .query_task_status(&hash, &op1.ownership_tag)
            .unwrap()
            .exists
    );
    *dl.mutate_sub.lock().unwrap() = Some((env.state.store(), sub_id));
    let (st2, b2) = post_json(
        &env,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", "recreate-lbl-2")],
        body.clone(),
    )
    .await;
    assert_err(st2, &b2, StatusCode::CONFLICT, "subscription.changed");
    let op2 = find_manual_op(env.state.store().as_ref(), "manual-http:recreate-lbl-2").unwrap();
    assert!(
        !dl.inner
            .query_task_status(&hash, &op2.ownership_tag)
            .unwrap()
            .exists,
        "second freshly created task must be rolled back and removed"
    );
    assert_eq!(
        ownership_for_op(env.state.store().as_ref(), &op2).ownership_state,
        store::DownloadOwnershipState::Deleted,
        "op2 ownership must be Deleted after rollback"
    );

    // 4. Normal recreate without mutation -> already_owned: false, new op has fresh Owned record + remote tag.
    set_sub_season(env.state.store().as_ref(), sub_id, 1);
    let (st3, b3) = post_json(
        &env,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", "recreate-lbl-3")],
        json!({
            "download_url": srv.url("recreate-1.torrent"),
            "title": "Recreate.Labeled.S01E01.1080p.WEB-DL",
            "site_id": site_id.to_string(),
        }),
    )
    .await;
    assert_ok(st3, &b3, StatusCode::OK);
    let op3 = find_manual_op(env.state.store().as_ref(), "manual-http:recreate-lbl-3").unwrap();
    assert_eq!(op3.outcome_code.as_deref(), Some("submitted"));
    assert!(
        dl.inner
            .query_task_status(&hash, &op3.ownership_tag)
            .unwrap()
            .owned_by_tag,
        "freshly recreated remote task must carry op3's ownership tag"
    );
    let own3 = ownership_for_op(env.state.store().as_ref(), &op3);
    assert_eq!(own3.ownership_state, store::DownloadOwnershipState::Owned);
    assert_eq!(
        own3.provenance_kind,
        store::DownloadProvenanceKind::CreatedFresh
    );
}

type OnceHook = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

struct Rpc15RecreateStub {
    addr: std::net::SocketAddr,
    stop: Arc<std::sync::atomic::AtomicBool>,
    torrents: Arc<Mutex<Vec<(i64, String)>>>,
    removed_ids: Arc<Mutex<Vec<i64>>>,
    on_add: OnceHook,
}

impl Rpc15RecreateStub {
    fn start(expected_hash: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let torrents: Arc<Mutex<Vec<(i64, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let next_id = Arc::new(std::sync::atomic::AtomicI64::new(1));
        let removed_ids: Arc<Mutex<Vec<i64>>> = Arc::new(Mutex::new(Vec::new()));
        let on_add: OnceHook = Arc::new(Mutex::new(None));

        let (st, ts, nid, rem, oa) = (
            Arc::clone(&stop),
            Arc::clone(&torrents),
            Arc::clone(&next_id),
            Arc::clone(&removed_ids),
            Arc::clone(&on_add),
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
                        let body = if raw.contains("session-get") {
                            r#"{"result":"success","arguments":{"rpc-version":15}}"#.to_string()
                        } else if raw.contains("torrent-add") {
                            let mut g = ts.lock().unwrap();
                            if let Some((id, h)) = g
                                .iter()
                                .find(|(_, h)| h.eq_ignore_ascii_case(&expected_hash))
                                .cloned()
                            {
                                format!(
                                    r#"{{"result":"success","arguments":{{"torrent-duplicate":{{"id":{id},"hashString":"{h}"}}}}}}"#
                                )
                            } else {
                                let id = nid.fetch_add(1, Ordering::SeqCst);
                                g.push((id, expected_hash.clone()));
                                drop(g);
                                if let Some(hook) = oa.lock().unwrap().take() {
                                    hook();
                                }
                                format!(
                                    r#"{{"result":"success","arguments":{{"torrent-added":{{"id":{id},"hashString":"{expected_hash}"}}}}}}"#
                                )
                            }
                        } else if raw.contains("torrent-remove") {
                            if let Some(json_str) = raw.split("\r\n\r\n").nth(1)
                                && let Ok(v) = serde_json::from_str::<serde_json::Value>(json_str)
                                && let Some(ids) = v["arguments"]["ids"].as_array()
                            {
                                let mut g = ts.lock().unwrap();
                                for id_val in ids {
                                    if let Some(id) = id_val.as_i64() {
                                        rem.lock().unwrap().push(id);
                                        g.retain(|(tid, _)| *tid != id);
                                    }
                                }
                            }
                            r#"{"result":"success","arguments":{}}"#.to_string()
                        } else if raw.contains("torrent-get") {
                            let rows: Vec<String> = ts
                                .lock()
                                .unwrap()
                                .iter()
                                .map(|(id, h)| {
                                    format!(
                                        r#"{{"id":{id},"hashString":"{h}","error":0,"status":4}}"#
                                    )
                                })
                                .collect();
                            format!(
                                r#"{{"result":"success","arguments":{{"torrents":[{}]}}}}"#,
                                rows.join(",")
                            )
                        } else {
                            r#"{"result":"success","arguments":{}}"#.to_string()
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: rpc15-s1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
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
            removed_ids,
            on_add,
        }
    }

    fn url(&self) -> String {
        format!("http://{}/transmission/rpc", self.addr)
    }
}

impl Drop for Rpc15RecreateStub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[tokio::test]
async fn recreated_hash_uses_new_operation_evidence_and_rollback_on_rpc15_stub() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let t_bytes = minimal_torrent_bytes("Recreate.Rpc15.S01E01.1080p.WEB-DL", 4096);
    let hash = torrent_info_hash(&t_bytes).unwrap();
    let srv = StubTorrentServer::start(t_bytes);
    let rpc15 = Rpc15RecreateStub::start(hash.clone());
    let dl = Arc::new(
        downloader::TransmissionDownloader::connect(downloader::TransmissionConfig {
            url: rpc15.url(),
            username: None,
            password: None,
            path_maps: vec![],
        })
        .unwrap(),
    );
    let env = make_custom_env(&dir, "", dl, Some(srv.addr));
    let site_id = seed_site(&env, "RecreateRpc15Site", &srv.url(""), "demo");
    let sub_id = create_sub(&env, "tv", "Recreate Rpc15").await;

    // 1. First submit creates ID 1 with receipt (endpoint, rpc15-s1, 1).
    let body = json!({
        "download_url": srv.url("rpc15-recreate.torrent"),
        "title": "Recreate.Rpc15.S01E01.1080p.WEB-DL",
        "site_id": site_id.to_string(),
        "subscribe_id": sub_id.to_string(),
    });
    let (st1, b1) = post_json(
        &env,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", "recreate-r15-1")],
        json!({
            "download_url": srv.url("rpc15-recreate.torrent"),
            "title": "Recreate.Rpc15.S01E01.1080p.WEB-DL",
            "site_id": site_id.to_string(),
        }),
    )
    .await;
    assert_ok(st1, &b1, StatusCode::OK);
    let op1 = find_manual_op(env.state.store().as_ref(), "manual-http:recreate-r15-1").unwrap();
    let own1 = ownership_for_op(env.state.store().as_ref(), &op1);
    assert_eq!(own1.task_instance_id.as_deref(), Some("1"));
    assert_eq!(own1.session_id.as_deref(), Some("rpc15-s1"));

    // 2. Control while ID 1 still exists: repeat submit reuses ID 1 keeping original Owned row.
    let (st_reuse, b_reuse) = post_json(
        &env,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", "recreate-r15-reuse")],
        json!({
            "download_url": srv.url("rpc15-recreate.torrent"),
            "title": "Recreate.Rpc15.S01E01.1080p.WEB-DL",
            "site_id": site_id.to_string(),
        }),
    )
    .await;
    assert_ok(st_reuse, &b_reuse, StatusCode::OK);
    let op_reuse =
        find_manual_op(env.state.store().as_ref(), "manual-http:recreate-r15-reuse").unwrap();
    assert_eq!(op_reuse.outcome_code.as_deref(), Some("existing_owned"));

    // 3. Delete remote ID 1 keeping historical Owned, then submit with sub mutation -> rollback removes ID 2.
    rpc15.torrents.lock().unwrap().clear();
    let st_store = env.state.store();
    *rpc15.on_add.lock().unwrap() = Some(Box::new(move || {
        set_sub_season(st_store.as_ref(), sub_id, 3);
    }));
    let (st2, b2) = post_json(
        &env,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", "recreate-r15-2")],
        body,
    )
    .await;
    assert_err(st2, &b2, StatusCode::CONFLICT, "subscription.changed");
    let op2 = find_manual_op(env.state.store().as_ref(), "manual-http:recreate-r15-2").unwrap();
    assert!(
        rpc15.torrents.lock().unwrap().is_empty(),
        "second RPC 15 task (ID 2) must be removed on rollback"
    );
    assert_eq!(rpc15.removed_ids.lock().unwrap().as_slice(), &[2]);
    assert_eq!(
        ownership_for_op(env.state.store().as_ref(), &op2).ownership_state,
        store::DownloadOwnershipState::Deleted
    );

    // 4. Normal recreate without mutation -> already_owned: false, ID 3 persisted on op3's Owned row.
    set_sub_season(env.state.store().as_ref(), sub_id, 1);
    let (st3, b3) = post_json(
        &env,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", "recreate-r15-3")],
        json!({
            "download_url": srv.url("rpc15-recreate.torrent"),
            "title": "Recreate.Rpc15.S01E01.1080p.WEB-DL",
            "site_id": site_id.to_string(),
        }),
    )
    .await;
    assert_ok(st3, &b3, StatusCode::OK);
    let op3 = find_manual_op(env.state.store().as_ref(), "manual-http:recreate-r15-3").unwrap();
    assert_eq!(op3.outcome_code.as_deref(), Some("submitted"));
    assert_eq!(op3.task_instance_id.as_deref(), Some("3"));
    let own3 = ownership_for_op(env.state.store().as_ref(), &op3);
    assert_eq!(own3.ownership_state, store::DownloadOwnershipState::Owned);
    assert_eq!(own3.task_instance_id.as_deref(), Some("3"));
    assert_eq!(own3.session_id.as_deref(), Some("rpc15-s1"));
}
