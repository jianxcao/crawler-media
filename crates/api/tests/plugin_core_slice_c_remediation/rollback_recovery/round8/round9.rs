#[path = "../../../support/lifecycle.rs"]
mod lifecycle;

use super::*;
use std::io::Write;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

#[derive(Clone, Debug)]
struct LabeledStubTask {
    id: i64,
    hash: String,
    labels: Vec<String>,
    files: Vec<String>,
}

type OnceHook = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;
type QueryMutateHook = Arc<Mutex<Option<Box<dyn FnOnce(&mut Vec<LabeledStubTask>) + Send>>>>;

struct LabeledTxToctouStub {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    torrents: Arc<Mutex<Vec<LabeledStubTask>>>,
    remove_args: Arc<Mutex<Vec<serde_json::Value>>>,
    on_add: OnceHook,
    after_rollback_query: QueryMutateHook,
}

impl LabeledTxToctouStub {
    fn start(expected_hash: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let torrents: Arc<Mutex<Vec<LabeledStubTask>>> = Arc::new(Mutex::new(Vec::new()));
        let remove_args: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let on_add: OnceHook = Arc::new(Mutex::new(None));
        let after_rollback_query: QueryMutateHook = Arc::new(Mutex::new(None));
        let next_id = Arc::new(AtomicI64::new(1));

        let (st, ts, rems, oa, arq, nid) = (
            Arc::clone(&stop),
            Arc::clone(&torrents),
            Arc::clone(&remove_args),
            Arc::clone(&on_add),
            Arc::clone(&after_rollback_query),
            Arc::clone(&next_id),
        );
        std::thread::spawn(move || {
            while !st.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let Some(request) = lifecycle::read_request(&mut stream) else {
                            continue;
                        };
                        let Ok(rpc) = serde_json::from_slice::<serde_json::Value>(&request.body)
                        else {
                            lifecycle::respond(&mut stream, "400 Bad Request", "", b"");
                            continue;
                        };
                        let method = rpc["method"].as_str().unwrap_or("");
                        let args = &rpc["arguments"];
                        let resp_body = match method {
                            "session-get" => serde_json::json!({
                                "result": "success",
                                "arguments": {
                                    "rpc-version": 17,
                                    "download-dir": "/downloads",
                                    "incomplete-dir-enabled": false,
                                }
                            })
                            .to_string(),
                            "free-space" if args["path"] == "/downloads" => serde_json::json!({
                                "result": "success",
                                "arguments": { "path": "/downloads", "size-bytes": 1_000_000 }
                            })
                            .to_string(),
                            "torrent-add" => {
                                let id = nid.fetch_add(1, Ordering::SeqCst);
                                let labels: Vec<String> = args["labels"]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .filter_map(|v| v.as_str().map(str::to_string))
                                    .collect();
                                ts.lock().unwrap().push(LabeledStubTask {
                                    id,
                                    hash: expected_hash.clone(),
                                    labels,
                                    files: vec!["ours.mkv".into()],
                                });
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
                            "torrent-get" => {
                                let mut guard = ts.lock().unwrap();
                                let rows: Vec<serde_json::Value> = guard
                                    .iter()
                                    .map(|t| {
                                        serde_json::json!({
                                            "id": t.id,
                                            "hashString": t.hash,
                                            "error": 0,
                                            "status": 4,
                                            "labels": t.labels,
                                        })
                                    })
                                    .collect();
                                if !rows.is_empty()
                                    && let Some(hook) = arq.lock().unwrap().take()
                                {
                                    hook(&mut guard);
                                }
                                serde_json::json!({
                                    "result": "success",
                                    "arguments": { "torrents": rows }
                                })
                                .to_string()
                            }
                            "torrent-remove" => {
                                rems.lock().unwrap().push(args.clone());
                                if let Some(ids) = args["ids"].as_array() {
                                    let mut guard = ts.lock().unwrap();
                                    for v in ids {
                                        if let Some(id) = v.as_i64() {
                                            guard.retain(|t| t.id != id);
                                        } else if let Some(h) = v.as_str() {
                                            guard.retain(|t| !t.hash.eq_ignore_ascii_case(h));
                                        }
                                    }
                                }
                                serde_json::json!({ "result": "success", "arguments": {} })
                                    .to_string()
                            }
                            _ => {
                                serde_json::json!({ "result": "method not found", "arguments": {} })
                                    .to_string()
                            }
                        };
                        let http = format!(
                            "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: sess-17-toctou\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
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
            remove_args,
            on_add,
            after_rollback_query,
        }
    }

    fn url(&self) -> String {
        format!("http://{}/transmission/rpc", self.addr)
    }
}

impl Drop for LabeledTxToctouStub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[tokio::test]
async fn labeled_transmission_rollback_binds_delete_to_verified_instance_and_protects_replacement()
{
    let t_bytes = minimal_torrent_bytes("Labeled.Toctou.S01E01.1080p.WEB-DL", 4096);
    let hash = torrent_info_hash(&t_bytes).unwrap();
    let srv = StubTorrentServer::start(t_bytes);

    // Case 1: Between rollback query (returns H/ID 1 with our tag) and delete,
    // ID 1 is removed and an external same-hash ID 2 is created -> ID 2 MUST survive.
    let dir1 = tempfile::tempdir_in("/tmp").unwrap();
    let stub1 = LabeledTxToctouStub::start(hash.clone());
    let dl1 = Arc::new(
        downloader::TransmissionDownloader::connect(downloader::TransmissionConfig {
            url: stub1.url(),
            username: None,
            password: None,
            path_maps: vec![],
        })
        .unwrap(),
    );
    let env1 = make_custom_env(&dir1, "", dl1, Some(srv.addr));
    let site1 = seed_site(&env1, "ToctouSite1", &srv.url(""), "demo");
    let sub1 = create_sub(&env1, "tv", "Labeled Toctou").await;
    let st_store1 = env1.state.store();
    *stub1.on_add.lock().unwrap() = Some(Box::new(move || {
        set_sub_season(st_store1.as_ref(), sub1, 3);
    }));
    let hash_for_hook = hash.clone();
    *stub1.after_rollback_query.lock().unwrap() = Some(Box::new(move |tasks| {
        tasks.retain(|t| t.id != 1);
        tasks.push(LabeledStubTask {
            id: 2,
            hash: hash_for_hook,
            labels: vec!["external-owner".into()],
            files: vec!["external-file.mkv".into()],
        });
    }));

    let body1 = json!({
        "download_url": srv.url("toctou1.torrent"),
        "title": "Labeled.Toctou.S01E01.1080p.WEB-DL",
        "site_id": site1.to_string(),
        "subscribe_id": sub1.to_string(),
    });
    let (st1, b1) = post_json(
        &env1,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", "toctou-lbl-1")],
        body1,
    )
    .await;
    assert_err(st1, &b1, StatusCode::CONFLICT, "subscription.changed");

    let live1 = stub1.torrents.lock().unwrap().clone();
    assert_eq!(
        live1.len(),
        1,
        "external replacement ID 2 must remain in remote queue, got: {live1:?}"
    );
    assert_eq!(live1[0].id, 2);
    assert_eq!(live1[0].labels, vec!["external-owner".to_string()]);
    assert_eq!(live1[0].files, vec!["external-file.mkv".to_string()]);
    let rems1 = stub1.remove_args.lock().unwrap().clone();
    assert_eq!(rems1.len(), 1);
    assert_eq!(rems1[0]["ids"], json!([1]));
    assert_eq!(rems1[0]["delete-local-data"], json!(false));
    let op1 = find_manual_op(env1.state.store().as_ref(), "manual-http:toctou-lbl-1").unwrap();
    assert_eq!(
        ownership_for_op(env1.state.store().as_ref(), &op1).ownership_state,
        store::DownloadOwnershipState::Deleted
    );

    // Case 2: Positive control — unreplaced labeled ID 1 is removed cleanly via instance delete.
    let dir2 = tempfile::tempdir_in("/tmp").unwrap();
    let stub2 = LabeledTxToctouStub::start(hash.clone());
    let dl2 = Arc::new(
        downloader::TransmissionDownloader::connect(downloader::TransmissionConfig {
            url: stub2.url(),
            username: None,
            password: None,
            path_maps: vec![],
        })
        .unwrap(),
    );
    let env2 = make_custom_env(&dir2, "", dl2, Some(srv.addr));
    let site2 = seed_site(&env2, "ToctouSite2", &srv.url(""), "demo");
    let sub2 = create_sub(&env2, "tv", "Labeled Toctou").await;
    let st_store2 = env2.state.store();
    *stub2.on_add.lock().unwrap() = Some(Box::new(move || {
        set_sub_season(st_store2.as_ref(), sub2, 3);
    }));
    let body2 = json!({
        "download_url": srv.url("toctou2.torrent"),
        "title": "Labeled.Toctou.S01E01.1080p.WEB-DL",
        "site_id": site2.to_string(),
        "subscribe_id": sub2.to_string(),
    });
    let (st2, b2) = post_json(
        &env2,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", "toctou-lbl-2")],
        body2,
    )
    .await;
    assert_err(st2, &b2, StatusCode::CONFLICT, "subscription.changed");
    assert!(
        stub2.torrents.lock().unwrap().is_empty(),
        "unreplaced labeled ID 1 must be removed"
    );
    let rems2 = stub2.remove_args.lock().unwrap().clone();
    assert_eq!(rems2.len(), 1);
    assert_eq!(rems2[0]["ids"], json!([1]));
    assert_eq!(rems2[0]["delete-local-data"], json!(false));
    let op2 = find_manual_op(env2.state.store().as_ref(), "manual-http:toctou-lbl-2").unwrap();
    assert_eq!(
        ownership_for_op(env2.state.store().as_ref(), &op2).ownership_state,
        store::DownloadOwnershipState::Deleted
    );
}

struct CrashAtSubmitBoostDownloader {
    inner: MemoryDownloader,
    endpoint_id: String,
    crash_on_submit: AtomicBool,
    on_submit_check: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl CrashAtSubmitBoostDownloader {
    fn new(stage: PathBuf, endpoint: &str) -> Self {
        Self {
            inner: MemoryDownloader::new(stage),
            endpoint_id: endpoint.to_string(),
            crash_on_submit: AtomicBool::new(true),
            on_submit_check: Mutex::new(None),
        }
    }
}

impl Downloader for CrashAtSubmitBoostDownloader {
    fn disk_free_space_for_submit(
        &self,
        save_path: Option<&str>,
        category: Option<&str>,
    ) -> Result<Vec<downloader::DiskSpaceInfo>, DownloaderError> {
        self.inner.disk_free_space_for_submit(save_path, category)
    }
    fn disk_free_space(&self) -> Result<downloader::DiskSpaceInfo, DownloaderError> {
        self.inner.disk_free_space()
    }
    fn submit_verified(
        &self,
        payload: &SubmitPayload,
        options: &SubmitOptions,
    ) -> Result<ClientSubmitResult, DownloaderError> {
        if let Some(check) = self.on_submit_check.lock().unwrap().take() {
            check();
        }
        if self.crash_on_submit.load(Ordering::SeqCst) {
            panic!("simulated crash right after Boost Submitting commit");
        }
        self.inner.submit_verified(payload, options)
    }
    fn query_task_status(
        &self,
        info_hash: &str,
        ownership_tag: &str,
    ) -> Result<downloader::ClientTaskQuery, DownloaderError> {
        self.inner.query_task_status(info_hash, ownership_tag)
    }
    fn completed_files(&self, t: &Torrent) -> Result<Vec<PathBuf>, DownloaderError> {
        self.inner.completed_files(t)
    }
    fn delete_task(&self, info_hash: &str, delete_files: bool) -> Result<(), DownloaderError> {
        self.inner.delete_task(info_hash, delete_files)
    }
    fn endpoint(&self) -> Option<String> {
        Some(self.endpoint_id.clone())
    }
}

fn make_boost_plan(
    site_id: domain::SiteId,
    dl_id: domain::DownloaderId,
    url: String,
) -> downloader::FrozenDownloadPlan {
    let torrent = domain::Torrent {
        site_id,
        title: "Boost.Endpoint.S01E01.1080p.WEB-DL".into(),
        enclosure: url.clone(),
        size_bytes: Some(4096),
        seeders: Some(10),
        free: true,
        hr: Some(false),
        id: None,
        leechers: None,
        snatched: None,
        upload_time: None,
        detail_url: None,
        category: None,
        imdb_id: None,
        poster_url: None,
        free_2x: false,
        free_until: None,
    };
    downloader::FrozenDownloadPlan {
        source: downloader::TorrentSource::from_site_enclosure(&url).unwrap(),
        purpose: downloader::SubmissionPurpose::Boost,
        subscribe_id: None,
        subscribe_generation: None,
        policy_revision: None,
        media_id: None,
        score: None,
        downloader_id: Some(dl_id),
        frozen_endpoint: None,
        torrent,
        save_path: None,
        category: None,
        tags: vec![],
        paused: false,
        upload_limit: None,
        download_limit: None,
        sequential: false,
        first_last_piece: false,
        budget_key: Some(format!("builtin.boost:{dl_id}")),
        plan_digest: None,
        force: false,
        release_override: None,
    }
}

fn make_boost_ctx(op_id: domain::PluginOperationId, key: &str) -> downloader::DownloadOpContext {
    downloader::DownloadOpContext {
        operation_id: op_id,
        idempotency_key: key.into(),
        subject: "system".into(),
        cause_id: format!("c-{key}"),
        plugin_id: Some("builtin.boost".into()),
        generation: None,
        config_revision: None,
        dry_run: false,
    }
}

#[tokio::test]
async fn boost_submitting_persists_resolved_endpoint_for_default_and_db_downloaders() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let t_bytes = minimal_torrent_bytes("Boost.Endpoint.S01E01.1080p.WEB-DL", 4096);
    let srv = StubTorrentServer::start(t_bytes.clone());

    // Part 1: Env default downloader (nil UUID) -> client provides endpoint A.
    let a = Arc::new(CrashAtSubmitBoostDownloader::new(
        dir.path().join("stage-a"),
        "memory|boost-a",
    ));
    let b = Arc::new(
        MutatingManualDownloader::new(dir.path().join("stage-b")).with_endpoint("memory|boost-b"),
    );
    let router = Arc::new(SwitchingRouterDownloader::new(a.clone(), true));
    let env = make_custom_env(&dir, "", router.clone(), Some(srv.addr));
    let site_id = seed_site(&env, "BoostEpSite", &srv.url(""), "demo");

    let op_id = domain::PluginOperationId::new();
    let op_id_str = op_id.to_string();
    let store_for_check = env.state.store();
    let op_id_for_check = op_id_str.clone();
    let observed_in_submit = Arc::new(Mutex::new(None));
    let obs_c = Arc::clone(&observed_in_submit);
    *a.on_submit_check.lock().unwrap() = Some(Box::new(move || {
        // Verify SQLite transaction committed endpoint A BEFORE remote submit_verified runs.
        let op = store_for_check
            .get_download_operation(&op_id_for_check)
            .unwrap()
            .unwrap();
        let res = store_for_check
            .get_boost_reservation_by_operation(&op_id_for_check)
            .unwrap()
            .unwrap();
        *obs_c.lock().unwrap() = Some((op.state, op.endpoint_fingerprint, res.stage));
    }));

    let nil_dl = domain::DownloaderId::from_uuid(uuid::Uuid::nil());
    let plan = make_boost_plan(site_id, nil_dl, srv.url("boost-ep.torrent"));
    let op_ctx = make_boost_ctx(op_id, "boost-ep-nil-1");

    let svc = api::ApiDownloadService::new(env.state.clone());
    let join_res = tokio::task::spawn_blocking(move || svc.submit_sync(plan, op_ctx)).await;
    assert!(
        join_res.is_err(),
        "simulated crash must unwind before settling"
    );

    let (st_before_remote, ep_before_remote, res_before_remote) = observed_in_submit
        .lock()
        .unwrap()
        .clone()
        .expect("on_submit_check must run");
    assert_eq!(st_before_remote, store::DownloadOperationState::Submitting);
    assert_eq!(
        ep_before_remote.as_deref(),
        Some("memory|boost-a"),
        "resolved endpoint A must be committed in Submitting before remote call"
    );
    assert_eq!(res_before_remote, store::BoostReservationStage::Final);

    let outbox_count = || {
        env.state
            .store()
            .list_outbox_events(
                store::OutboxDb::Subscribe,
                &Default::default(),
                None,
                Some(100),
            )
            .unwrap()
            .items
            .len()
    };
    assert_eq!(outbox_count(), 0);

    // Switch default downloader to empty B -> recovery must NOT fail op or release reservation.
    router.switch_to(b.clone());
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    let op_after_b = env
        .state
        .store()
        .get_download_operation(&op_id_str)
        .unwrap()
        .unwrap();
    assert_eq!(op_after_b.state, store::DownloadOperationState::Submitting);
    assert_eq!(
        op_after_b.endpoint_fingerprint.as_deref(),
        Some("memory|boost-a")
    );
    let res_after_b = env
        .state
        .store()
        .get_boost_reservation_by_operation(&op_id_str)
        .unwrap()
        .unwrap();
    assert_eq!(res_after_b.stage, store::BoostReservationStage::Final);
    assert_eq!(outbox_count(), 0);

    // Switch back to endpoint A -> recovery verifies absence on A, fails op, releases reservation, emits outbox.
    router.switch_to(a.clone());
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    let op_after_a = env
        .state
        .store()
        .get_download_operation(&op_id_str)
        .unwrap()
        .unwrap();
    assert_eq!(op_after_a.state, store::DownloadOperationState::Failed);
    assert_eq!(
        op_after_a.outcome_code.as_deref(),
        Some("reconciled_not_found")
    );
    let res_after_a = env
        .state
        .store()
        .get_boost_reservation_by_operation(&op_id_str)
        .unwrap()
        .unwrap();
    assert_eq!(res_after_a.stage, store::BoostReservationStage::Released);
    assert_eq!(outbox_count(), 1);

    // Part 2: DB-configured downloader row -> endpoint persisted at Submitting too.
    let hash = torrent_info_hash(&t_bytes).unwrap();
    let tx_a = LabeledTxToctouStub::start(hash);
    let db_dl_id = domain::DownloaderId::new();
    let tx_a_url = tx_a.url();
    let expected_tx_ep = format!("transmission|{}", tx_a_url.trim_end_matches('/'));
    env.state
        .store()
        .insert_downloader(&store::DownloaderRow {
            id: db_dl_id,
            name: "boost-tx-a".into(),
            kind: "transmission".into(),
            url: tx_a_url,
            username: None,
            password: None,
            api_key: None,
            category: None,
            path_maps: vec![],
            is_default: false,
            enabled: true,
        })
        .unwrap();
    let op_db_id = domain::PluginOperationId::new();
    let op_db_str = op_db_id.to_string();
    let db_plan = make_boost_plan(site_id, db_dl_id, srv.url("boost-db-ep.torrent"));
    let db_ctx = make_boost_ctx(op_db_id, "boost-ep-db-1");
    let db_store_check = env.state.store();
    let db_op_check = op_db_str.clone();
    let db_obs = Arc::new(Mutex::new(None));
    let db_obs_c = Arc::clone(&db_obs);
    *tx_a.on_add.lock().unwrap() = Some(Box::new(move || {
        let op = db_store_check
            .get_download_operation(&db_op_check)
            .unwrap()
            .unwrap();
        let res = db_store_check
            .get_boost_reservation_by_operation(&db_op_check)
            .unwrap()
            .unwrap();
        *db_obs_c.lock().unwrap() = Some((op.state, op.endpoint_fingerprint, res.stage));
    }));
    let db_out = api::ApiDownloadService::new(env.state.clone())
        .submit_sync(db_plan, db_ctx)
        .unwrap();
    assert!(
        matches!(db_out, api::DownloadOutcome::Submitted { .. }),
        "{db_out:?}",
    );
    let (db_st, db_ep, db_res) = db_obs.lock().unwrap().clone().unwrap();
    assert_eq!(db_st, store::DownloadOperationState::Submitting);
    assert_eq!(db_ep.as_deref(), Some(expected_tx_ep.as_str()));
    assert_eq!(db_res, store::BoostReservationStage::Final);
}
