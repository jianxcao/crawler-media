use super::*;
use std::io::Write;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};

type HookBox = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;
type StubTorrentList = Arc<Mutex<Vec<(i64, String, Vec<String>)>>>;

struct CrashableTxStub {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    torrents: StubTorrentList,
    add_count: Arc<AtomicUsize>,
    on_add: HookBox,
    on_get: HookBox,
    before_remove: HookBox,
    after_remove_before_reply: HookBox,
}

impl CrashableTxStub {
    fn start(expected_hash: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let torrents: StubTorrentList = Arc::new(Mutex::new(Vec::new()));
        let add_count = Arc::new(AtomicUsize::new(0));
        let next_id = Arc::new(AtomicI64::new(1));
        let on_add: HookBox = Arc::new(Mutex::new(None));
        let on_get: HookBox = Arc::new(Mutex::new(None));
        let before_remove: HookBox = Arc::new(Mutex::new(None));
        let after_remove_before_reply: HookBox = Arc::new(Mutex::new(None));

        let (st, ts, ac, nid, oa, og, br, ar) = (
            Arc::clone(&stop),
            Arc::clone(&torrents),
            Arc::clone(&add_count),
            Arc::clone(&next_id),
            Arc::clone(&on_add),
            Arc::clone(&on_get),
            Arc::clone(&before_remove),
            Arc::clone(&after_remove_before_reply),
        );
        std::thread::spawn(move || {
            while !st.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let (ts, ac, nid, oa, og, br, ar, eh) = (
                            Arc::clone(&ts),
                            Arc::clone(&ac),
                            Arc::clone(&nid),
                            Arc::clone(&oa),
                            Arc::clone(&og),
                            Arc::clone(&br),
                            Arc::clone(&ar),
                            expected_hash.clone(),
                        );
                        std::thread::spawn(move || {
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
                            let resp_body = match method {
                                "session-get" => serde_json::json!({
                                    "result": "success",
                                    "arguments": { "rpc-version": 17 }
                                })
                                .to_string(),
                                "torrent-add" => {
                                    let labels: Vec<String> = rpc["arguments"]["labels"]
                                        .as_array()
                                        .into_iter()
                                        .flatten()
                                        .filter_map(|v| v.as_str().map(str::to_string))
                                        .collect();
                                    let mut guard = ts.lock().unwrap();
                                    if let Some((id, h, _)) = guard.first().cloned() {
                                        serde_json::json!({
                                            "result": "success",
                                            "arguments": { "torrent-duplicate": { "id": id, "hashString": h } }
                                        })
                                        .to_string()
                                    } else {
                                        let id = nid.fetch_add(1, Ordering::SeqCst);
                                        guard.push((id, eh.clone(), labels));
                                        ac.fetch_add(1, Ordering::SeqCst);
                                        drop(guard);
                                        if let Some(hook) = oa.lock().unwrap().take() {
                                            hook();
                                        }
                                        serde_json::json!({
                                            "result": "success",
                                            "arguments": { "torrent-added": { "id": id, "hashString": eh } }
                                        })
                                        .to_string()
                                    }
                                }
                                "torrent-set" => {
                                    let labels: Vec<String> = rpc["arguments"]["labels"]
                                        .as_array()
                                        .into_iter()
                                        .flatten()
                                        .filter_map(|v| v.as_str().map(str::to_string))
                                        .collect();
                                    for (_, _, l) in ts.lock().unwrap().iter_mut() {
                                        *l = labels.clone();
                                    }
                                    serde_json::json!({ "result": "success", "arguments": {} })
                                        .to_string()
                                }
                                "torrent-get" => {
                                    if let Some(hook) = og.lock().unwrap().take() {
                                        hook();
                                    }
                                    let rows: Vec<serde_json::Value> = ts
                                        .lock()
                                        .unwrap()
                                        .iter()
                                        .map(|(id, h, labels)| {
                                            serde_json::json!({
                                                "id": id,
                                                "hashString": h,
                                                "error": 0,
                                                "status": 4,
                                                "labels": labels,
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
                                    if let Some(hook) = br.lock().unwrap().take() {
                                        hook();
                                    }
                                    ts.lock().unwrap().clear();
                                    if let Some(hook) = ar.lock().unwrap().take() {
                                        hook();
                                    }
                                    serde_json::json!({ "result": "success", "arguments": {} })
                                        .to_string()
                                }
                                _ => serde_json::json!({ "result": "success", "arguments": {} })
                                    .to_string(),
                            };
                            let http = format!(
                                "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: sess-r11-intent\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                                resp_body.len()
                            );
                            let _ = stream.write_all(http.as_bytes());
                        });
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
            add_count,
            on_add,
            on_get,
            before_remove,
            after_remove_before_reply,
        }
    }

    fn url(&self) -> String {
        format!("http://{}/transmission/rpc", self.addr)
    }
}

impl Drop for CrashableTxStub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path);
        } else {
            std::fs::copy(&src_path, &dst_path).unwrap();
        }
    }
}

#[tokio::test]
async fn rollback_persists_unproven_intent_before_remote_delete_surviving_crashes() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let t_bytes = minimal_torrent_bytes("Rollback.Intent.S01E01.1080p.WEB-DL", 4096);
    let hash = torrent_info_hash(&t_bytes).unwrap();
    let srv = StubTorrentServer::start(t_bytes);
    let stub = CrashableTxStub::start(hash.clone());

    let placeholder_dl = Arc::new(MemoryDownloader::new(dir.path().join("unused")));
    let env = make_custom_env(&dir, "", placeholder_dl, Some(srv.addr));
    let dl_id = domain::DownloaderId::new();
    env.state
        .store()
        .insert_downloader(&store::DownloaderRow {
            id: dl_id,
            name: "tx-rb-intent".into(),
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
    let site_id = seed_site(&env, "RbIntentSite", &srv.url(""), "demo");
    let mut site = env.state.store().get_site(site_id).unwrap().unwrap();
    site.downloader_id = Some(dl_id);
    env.state
        .store()
        .save_site(&site, store::ManualCredentialWrite::Unchanged)
        .unwrap();
    let sub_id = create_sub(&env, "tv", "Rollback Intent").await;

    let store_for_add = env.state.store();
    *stub.on_add.lock().unwrap() = Some(Box::new(move || {
        set_sub_season(store_for_add.as_ref(), sub_id, 3);
    }));

    // Capture crash snapshots BEFORE remote remove and AFTER remote remove (before HTTP reply).
    let crash_before_rpc = tempfile::tempdir_in("/tmp").unwrap();
    let crash_after_rpc = tempfile::tempdir_in("/tmp").unwrap();
    let src_dir_before = dir.path().to_path_buf();
    let dst_before = crash_before_rpc.path().to_path_buf();
    *stub.before_remove.lock().unwrap() = Some(Box::new(move || {
        copy_dir_recursive(&src_dir_before, &dst_before);
    }));
    let src_dir_after = dir.path().to_path_buf();
    let dst_after = crash_after_rpc.path().to_path_buf();
    *stub.after_remove_before_reply.lock().unwrap() = Some(Box::new(move || {
        copy_dir_recursive(&src_dir_after, &dst_after);
    }));

    let idem = "rb-intent-crash-1";
    let body = json!({
        "download_url": srv.url("intent.torrent"),
        "title": "Rollback.Intent.S01E01.1080p.WEB-DL",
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
    assert!(stub.torrents.lock().unwrap().is_empty());

    // 1. Crash AFTER remote delete succeeded, BEFORE SQLite Deleted finalized:
    //    Restart on crash_after_rpc with live stub (0 tasks) -> replay MUST deliver a real task.
    let env_after = make_custom_env(
        &crash_after_rpc,
        "",
        Arc::new(MemoryDownloader::new(crash_after_rpc.path().join("u2"))),
        Some(srv.addr),
    );
    set_sub_season(env_after.state.store().as_ref(), sub_id, 1);
    let (st_after, b_after) = post_json(
        &env_after,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", idem)],
        body.clone(),
    )
    .await;
    assert_ok(st_after, &b_after, StatusCode::OK);
    let pending_after = env_after.state.store().load_pending(sub_id).unwrap();
    assert_eq!(pending_after.len(), 1);
    assert_eq!(
        stub.torrents.lock().unwrap().len(),
        1,
        "pending row must correspond to an actual live task on Transmission after post-delete crash"
    );
    assert_eq!(
        pending_after[0].1.torrent.enclosure,
        srv.url("intent.torrent")
    );
    assert_eq!(stub.torrents.lock().unwrap()[0].1, hash);

    // 2. Crash BEFORE RPC (pre-delete Unproven written, remote task still exists):
    //    Re-seed remote task with original tag and restart on crash_before_rpc -> reuses existing task.
    let op_orig = env_after
        .state
        .store()
        .list_download_operations(&store::DownloadOperationFilter::default(), None, Some(50))
        .unwrap()
        .items
        .into_iter()
        .find(|op| op.idempotency_key == format!("manual-http:{idem}") && op.attempt == 0)
        .expect("original attempt-0 op");
    *stub.torrents.lock().unwrap() = vec![(
        1,
        hash.clone(),
        vec![
            downloader::TASK_TAG.to_string(),
            op_orig.ownership_tag.clone(),
        ],
    )];
    let adds_before = stub.add_count.load(Ordering::SeqCst);
    let env_before = make_custom_env(
        &crash_before_rpc,
        "",
        Arc::new(MemoryDownloader::new(crash_before_rpc.path().join("u3"))),
        Some(srv.addr),
    );
    set_sub_season(env_before.state.store().as_ref(), sub_id, 1);
    let (st_before, b_before) = post_json(
        &env_before,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", idem)],
        body.clone(),
    )
    .await;
    assert_ok(st_before, &b_before, StatusCode::OK);
    assert_eq!(
        env_before.state.store().load_pending(sub_id).unwrap().len(),
        1
    );
    assert_eq!(stub.torrents.lock().unwrap().len(), 1);
    assert_eq!(
        stub.add_count.load(Ordering::SeqCst),
        adds_before,
        "pre-RPC crash replay must reuse still-present task without duplicate add"
    );

    // 3. Restart AFTER SQLite Deleted finalized (original `dir`, 0 remote tasks):
    stub.torrents.lock().unwrap().clear();
    drop(env);
    let env_done = make_custom_env(
        &dir,
        "",
        Arc::new(MemoryDownloader::new(dir.path().join("u4"))),
        Some(srv.addr),
    );
    set_sub_season(env_done.state.store().as_ref(), sub_id, 1);
    let (st_done, b_done) = post_json(
        &env_done,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", idem)],
        body.clone(),
    )
    .await;
    assert_ok(st_done, &b_done, StatusCode::OK);
    assert_eq!(
        env_done.state.store().load_pending(sub_id).unwrap().len(),
        1
    );
    assert_eq!(stub.torrents.lock().unwrap().len(), 1);

    // 4. Control: task already owned by another operation is preserved when a second op fails fence.
    let sub2 = create_sub(&env_done, "tv", "Rollback Intent").await;
    let store_for_sub2 = env_done.state.store();
    *stub.on_get.lock().unwrap() = Some(Box::new(move || {
        set_sub_season(store_for_sub2.as_ref(), sub2, 3);
    }));
    let body2 = json!({
        "download_url": srv.url("intent.torrent"),
        "title": "Rollback.Intent.S01E01.1080p.WEB-DL",
        "site_id": site_id.to_string(),
        "subscribe_id": sub2.to_string(),
    });
    let (st_reuse_fail, b_reuse_fail) = post_json(
        &env_done,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", "rb-intent-reuse-other-op")],
        body2,
    )
    .await;
    assert_err(
        st_reuse_fail,
        &b_reuse_fail,
        StatusCode::CONFLICT,
        "subscription.changed",
    );
    assert_eq!(
        stub.torrents.lock().unwrap().len(),
        1,
        "existing task owned by another operation must remain intact"
    );
}

fn mutate_sub_episode_to(store: &api::Store, sub_id: domain::SubscribeId, episode_to: Option<u32>) {
    let mut sub = store.get_subscribe(sub_id).unwrap().unwrap();
    sub.coverage = domain::Coverage::Tv {
        season: 1,
        episode_from: 1,
        episode_to,
    };
    store.update_subscribe(&sub).unwrap();
}

async fn run_rollback_barrier_scenario(pause_before_stage: bool) {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let t_bytes = minimal_torrent_bytes("Rollback.Race.S01E01.1080p.WEB-DL", 4096);
    let hash = torrent_info_hash(&t_bytes).unwrap();
    let srv = StubTorrentServer::start(t_bytes);
    let stub = CrashableTxStub::start(hash.clone());

    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let pause_fn: Arc<dyn Fn() + Send + Sync> = {
        let ent = Arc::clone(&entered);
        let rel = Arc::clone(&release);
        Arc::new(move || {
            ent.store(true, Ordering::SeqCst);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !rel.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        })
    };

    let placeholder_dl = Arc::new(MemoryDownloader::new(dir.path().join("unused")));
    let mut env = make_custom_env(&dir, "", placeholder_dl, Some(srv.addr));
    if pause_before_stage {
        env.state = env
            .state
            .with_rollback_before_stage_barrier(Arc::clone(&pause_fn));
        env.app = api::router(env.state.clone());
    } else {
        let p = Arc::clone(&pause_fn);
        *stub.before_remove.lock().unwrap() = Some(Box::new(move || p()));
    }

    let dl_id = domain::DownloaderId::new();
    env.state
        .store()
        .insert_downloader(&store::DownloaderRow {
            id: dl_id,
            name: "tx-rb-race".into(),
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
    let site_id = seed_site(&env, "RbRaceSite", &srv.url(""), "demo");
    let mut site = env.state.store().get_site(site_id).unwrap().unwrap();
    site.downloader_id = Some(dl_id);
    env.state
        .store()
        .save_site(&site, store::ManualCredentialWrite::Unchanged)
        .unwrap();
    let sub_id = create_sub(&env, "tv", "Rollback Race").await;

    // Mutate coverage in a way that still covers S01E01 (so concurrent request 2 passes
    // preflight & computes the exact same request_digest), while failing request 1's fence!
    let store_for_add = env.state.store();
    *stub.on_add.lock().unwrap() = Some(Box::new(move || {
        mutate_sub_episode_to(store_for_add.as_ref(), sub_id, Some(9));
    }));

    let idem = if pause_before_stage {
        "rb-race-before-stage"
    } else {
        "rb-race-before-remove"
    };
    let body = json!({
        "download_url": srv.url("race.torrent"),
        "title": "Rollback.Race.S01E01.1080p.WEB-DL",
        "site_id": site_id.to_string(),
        "subscribe_id": sub_id.to_string(),
    });

    let app1 = env.app.clone();
    let body1 = body.clone();
    let idem1 = idem.to_string();
    let req1 = tokio::spawn(async move {
        let resp = tower::ServiceExt::oneshot(
            app1,
            req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &[("idempotency-key", idem1.as_str())],
                Some(body1),
            ),
        )
        .await
        .unwrap();
        let st = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (st, serde_json::from_slice::<Value>(&bytes).unwrap())
    });

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !entered.load(Ordering::SeqCst) {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for rollback barrier (pause_before_stage={pause_before_stage})"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // While request 1 is paused mid-rollback, send concurrent request 2 with the SAME idempotency key!
    let (st2, b2) = post_json(
        &env,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", idem)],
        body.clone(),
    )
    .await;
    assert_eq!(
        st2,
        StatusCode::SERVICE_UNAVAILABLE,
        "concurrent replay during active rollback (pause_before_stage={pause_before_stage}) must NOT return 200 or confirm pending: {b2}"
    );
    assert!(
        env.state.store().load_pending(sub_id).unwrap().is_empty(),
        "pending_downloads must remain empty during active rollback"
    );

    // Release request 1's rollback -> 409 subscription.changed, remote = 0, pending = 0.
    release.store(true, Ordering::SeqCst);
    let (st1, b1) = req1.await.unwrap();
    assert_err(st1, &b1, StatusCode::CONFLICT, "subscription.changed");
    assert!(
        stub.torrents.lock().unwrap().is_empty(),
        "remote task must be removed by rollback"
    );
    assert!(
        env.state.store().load_pending(sub_id).unwrap().is_empty(),
        "pending must still be empty after rollback completes"
    );

    // Subsequent replay with the same key delivers a REAL live task with matching confirmed pending!
    let (st3, b3) = post_json(
        &env,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", idem)],
        body,
    )
    .await;
    assert_ok(st3, &b3, StatusCode::OK);
    assert_eq!(
        stub.torrents.lock().unwrap().len(),
        1,
        "replay after rollback completes must deliver a real live task"
    );
    let pending = env.state.store().load_pending(sub_id).unwrap();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].1.submitted_at.is_some());
    assert_eq!(stub.torrents.lock().unwrap()[0].1, hash);
}

#[tokio::test]
async fn concurrent_replay_during_active_rollback_never_confirms_deleted_task() {
    // Barrier 1: Submitted published, BEFORE rollback stages Unproven.
    run_rollback_barrier_scenario(true).await;
    // Barrier 2: Unproven staged, BEFORE remote torrent-remove takes effect.
    run_rollback_barrier_scenario(false).await;
}
