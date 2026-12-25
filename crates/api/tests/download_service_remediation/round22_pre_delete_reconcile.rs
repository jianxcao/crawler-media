use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use domain::{DownloaderId, SiteId, SubscribeId};
use serde_json::{Value, json};
use store::{
    AcceptDownloadOperationInput, DownloadOperationState, TransitionDownloadOperationInput,
};
use tower::ServiceExt;

use super::super::lifecycle::FakeServer;
use super::super::plugin_http_support::{TOKEN, req_json};
use super::super::round14_pending_lifecycle::{open_env_on_dir, seed_r14_sub, snapshot_sqlite_dir};
use super::super::round16_wanted_settlement::fixture::start_torrent_server;
use super::super::support::{fake_transmission_matches, minimal_torrent_bytes};
use super::{read_json, submit_manual_routed};

#[derive(Default)]
pub(super) struct ControllableTxState {
    pub(super) torrents: Vec<(i64, String, Vec<String>)>,
    pub(super) next_id: i64,
    pub(super) fail_get_503: AtomicBool,
    pub(super) drop_after_add: AtomicBool,
    pub(super) pause_after_add: AtomicBool,
    pub(super) add_entered: AtomicBool,
    pub(super) release_add: AtomicBool,
    pub(super) pause_get: AtomicBool,
    pub(super) get_entered: AtomicBool,
    pub(super) release_get: AtomicBool,
    pub(super) add_hits: AtomicUsize,
}

pub(super) fn start_controllable_tx(
    expected_hash: String,
) -> (FakeServer, Arc<Mutex<ControllableTxState>>) {
    let st = Arc::new(Mutex::new(ControllableTxState {
        next_id: 1,
        ..Default::default()
    }));
    let st_c = Arc::clone(&st);
    let srv = FakeServer::start(move |req, stream| {
        let body_str = String::from_utf8_lossy(&req.body);
        if body_str.contains("torrent-get") {
            let (should_pause, fail_503) = {
                let g = st_c.lock().unwrap();
                g.get_entered.store(true, Ordering::SeqCst);
                (
                    g.pause_get.load(Ordering::SeqCst),
                    g.fail_get_503.load(Ordering::SeqCst),
                )
            };
            if should_pause {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while !st_c.lock().unwrap().release_get.load(Ordering::SeqCst)
                    && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
            if fail_503 || st_c.lock().unwrap().fail_get_503.load(Ordering::SeqCst) {
                let resp = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(resp.as_bytes());
                return;
            }
            let g = st_c.lock().unwrap();
            let rpc: Value = serde_json::from_slice(&req.body).unwrap();
            let ids = &rpc["arguments"]["ids"];
            let list: Vec<Value> = g
                .torrents
                .iter()
                .filter(|(id, h, _)| fake_transmission_matches(ids, *id, h))
                .map(|(id, h, labels)| {
                    json!({
                        "id": id,
                        "hashString": h,
                        "name": "CrashShow.S01E01.1080p.WEB-DL",
                        "status": 4,
                        "error": 0,
                        "percentDone": 0.5,
                        "totalSize": 4096,
                        "downloadedEver": 2048,
                        "uploadedEver": 0,
                        "rateDownload": 0,
                        "rateUpload": 0,
                        "labels": labels,
                    })
                })
                .collect();
            let body =
                json!({ "result": "success", "arguments": { "torrents": list } }).to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: s-r22\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            return;
        }
        let body = if body_str.contains("session-get") {
            r#"{"result":"success","arguments":{"rpc-version":17,"version":"4.0.6"}}"#.to_string()
        } else if body_str.contains("torrent-add") {
            let (pause, drop_reply, id) = {
                let mut g = st_c.lock().unwrap();
                g.add_hits.fetch_add(1, Ordering::SeqCst);
                let labels: Vec<String> = serde_json::from_slice::<Value>(&req.body)
                    .ok()
                    .and_then(|v| v.get("arguments")?.get("labels")?.as_array().cloned())
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect();
                let id = g.next_id;
                g.next_id += 1;
                g.torrents.push((id, expected_hash.clone(), labels));
                g.add_entered.store(true, Ordering::SeqCst);
                (
                    g.pause_after_add.load(Ordering::SeqCst),
                    g.drop_after_add.load(Ordering::SeqCst),
                    id,
                )
            };
            if pause {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while !st_c.lock().unwrap().release_add.load(Ordering::SeqCst)
                    && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
            if drop_reply {
                return;
            }
            json!({
                "result": "success",
                "arguments": { "torrent-added": { "id": id, "hashString": expected_hash } }
            })
            .to_string()
        } else if body_str.contains("torrent-remove") {
            if let Ok(parsed) = serde_json::from_str::<Value>(&body_str)
                && let Some(ids) = parsed["arguments"]["ids"].as_array()
            {
                st_c.lock().unwrap().torrents.retain(|(id, h, _)| {
                    !ids.iter().any(|v| {
                        v.as_i64() == Some(*id)
                            || v.as_str().is_some_and(|s| s.eq_ignore_ascii_case(h))
                    })
                });
            }
            r#"{"result":"success","arguments":{}}"#.to_string()
        } else {
            r#"{"result":"success","arguments":{}}"#.to_string()
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: s-r22\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    });
    (srv, st)
}

pub(super) struct TwoTxFixture {
    pub(super) dir: tempfile::TempDir,
    pub(super) state: api::ApiState,
    pub(super) app: axum::Router,
    pub(super) _srv: FakeServer,
    pub(super) _tx_a: FakeServer,
    pub(super) _tx_b: FakeServer,
    pub(super) tx_a: Arc<Mutex<ControllableTxState>>,
    pub(super) tx_b: Arc<Mutex<ControllableTxState>>,
    pub(super) site_id: SiteId,
    pub(super) sub_id: SubscribeId,
    pub(super) dl_a: DownloaderId,
    #[allow(dead_code)]
    pub(super) dl_b: DownloaderId,
    pub(super) url: String,
    pub(super) policy: net_guard::TargetPolicy,
}

pub(super) fn setup_two_tx_fixture(title: &str) -> TwoTxFixture {
    let (bytes, hash) = minimal_torrent_bytes(title, 4096);
    let srv = start_torrent_server(bytes);
    let (tx_a_srv, tx_a) = start_controllable_tx(hash.clone());
    let (tx_b_srv, tx_b) = start_controllable_tx(hash);
    let policy = net_guard::TargetPolicy::production().with_test_loopback_socket(srv.addr());
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (state, app) = open_env_on_dir(&dir.path().join("data"), policy.clone());
    let (site_id, dl_a, dl_b) = (SiteId::new(), DownloaderId::new(), DownloaderId::new());
    let sub_id = seed_r14_sub(
        state.store().as_ref(),
        site_id,
        dl_a,
        &format!("{}/transmission/rpc", tx_a_srv.url()),
    );
    state
        .store()
        .insert_downloader(&store::DownloaderRow {
            id: dl_b,
            name: "R22TxB".into(),
            kind: "transmission".into(),
            url: format!("{}/transmission/rpc", tx_b_srv.url()),
            username: None,
            password: None,
            api_key: None,
            category: None,
            path_maps: vec![],
            is_default: false,
            enabled: true,
        })
        .unwrap();
    let mut site = state.store().get_site(site_id).unwrap().unwrap();
    site.downloader_id = Some(dl_b);
    state
        .store()
        .save_site(&site, store::ManualCredentialWrite::Unchanged)
        .unwrap();
    let url = srv.url();
    TwoTxFixture {
        dir,
        state,
        app,
        _srv: srv,
        _tx_a: tx_a_srv,
        _tx_b: tx_b_srv,
        tx_a,
        tx_b,
        site_id,
        sub_id,
        dl_a,
        dl_b,
        url,
        policy,
    }
}

async fn send_delete(app: &axum::Router, id: DownloaderId) -> (StatusCode, Value) {
    read_json(
        app.clone()
            .oneshot(req_json(
                "DELETE",
                &format!("/api/v1/downloaders/{id}"),
                Some(TOKEN),
                &[],
                None,
            ))
            .await
            .unwrap(),
    )
    .await
}

#[tokio::test]
async fn delete_blocks_until_submitting_and_unknown_reconcile_settle() {
    let title = "CrashShow.S01E01.1080p.WEB-DL";

    // 1) Persisted Submitting after restart: transient 503 on A -> DELETE returns 503,
    //    keeps A config & Submitting op; once A recovers, next DELETE returns 200 and
    //    replaying K returns original receipt with 1 task on A, 0 on B, attempt 0.
    {
        let f = setup_two_tx_fixture(title);
        let enc = format!("{}/r22-submitting.torrent", f.url);
        f.tx_a
            .lock()
            .unwrap()
            .pause_after_add
            .store(true, Ordering::SeqCst);
        let app_c = f.app.clone();
        let enc_c = enc.clone();
        let (sub_id, site_id) = (f.sub_id, f.site_id);
        let post = tokio::spawn(async move {
            submit_manual_routed(
                &app_c,
                "r22-k-sub",
                sub_id,
                None,
                site_id,
                title,
                &enc_c,
                4096,
            )
            .await
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !f.tx_a.lock().unwrap().add_entered.load(Ordering::SeqCst) {
            assert!(std::time::Instant::now() < deadline);
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let snap = tempfile::tempdir_in("/tmp").unwrap();
        snapshot_sqlite_dir(&f.dir.path().join("data"), snap.path());
        f.tx_a
            .lock()
            .unwrap()
            .release_add
            .store(true, Ordering::SeqCst);
        let (st_orig, body_orig) = post.await.unwrap();
        assert_eq!(st_orig, StatusCode::OK, "{body_orig}");
        assert_eq!(f.tx_a.lock().unwrap().torrents.len(), 1);

        let (re_state, re_app) = open_env_on_dir(snap.path(), f.policy.clone());
        let subject = format!("user:{}", re_state.store().list_users().unwrap()[0].id);
        let op_before = re_state
            .store()
            .get_download_operation_by_idempotency(&subject, "manual-http:r22-k-sub")
            .unwrap()
            .unwrap();
        assert_eq!(op_before.state, DownloadOperationState::Submitting);

        // A's torrent-get temporarily returns 503 -> DELETE must fail retryably (503) and keep A.
        f.tx_a
            .lock()
            .unwrap()
            .fail_get_503
            .store(true, Ordering::SeqCst);
        let (st_503, body_503) = send_delete(&re_app, f.dl_a).await;
        assert_eq!(
            st_503,
            StatusCode::SERVICE_UNAVAILABLE,
            "transient query error must block deletion: {body_503}"
        );
        assert!(
            re_state.store().get_downloader(f.dl_a).unwrap().is_some(),
            "A config must stay intact when pre-delete reconcile is uncertain"
        );
        let op_still = re_state
            .store()
            .get_download_operation(&op_before.operation_id)
            .unwrap()
            .unwrap();
        assert_eq!(op_still.state, DownloadOperationState::Submitting);

        // Once A recovers, DELETE reconciles Submitting -> Submitted and retires A.
        f.tx_a
            .lock()
            .unwrap()
            .fail_get_503
            .store(false, Ordering::SeqCst);
        let (st_ok, body_ok) = send_delete(&re_app, f.dl_a).await;
        assert_eq!(st_ok, StatusCode::OK, "{body_ok}");
        let op_done = re_state
            .store()
            .get_download_operation(&op_before.operation_id)
            .unwrap()
            .unwrap();
        assert_eq!(op_done.state, DownloadOperationState::Submitted);
        assert!(op_done.downloader_retired_at.is_some());

        // Replay K -> returns original receipt, A=1, B=0, attempt=0, active pending=0.
        let (st_rep, body_rep) = submit_manual_routed(
            &re_app,
            "r22-k-sub",
            f.sub_id,
            None,
            f.site_id,
            title,
            &enc,
            4096,
        )
        .await;
        assert_eq!(st_rep, StatusCode::OK, "{body_rep}");
        assert_eq!(body_rep, body_orig);
        assert_eq!(f.tx_a.lock().unwrap().torrents.len(), 1);
        assert_eq!(f.tx_b.lock().unwrap().torrents.len(), 0);
        assert!(re_state.store().load_pending(f.sub_id).unwrap().is_empty());
        let latest = re_state
            .store()
            .get_download_operation_by_idempotency(&subject, "manual-http:r22-k-sub")
            .unwrap()
            .unwrap();
        assert_eq!(latest.attempt, 0);
    }

    // 2) Unknown after lost reply: A has recovered -> same DELETE reconciles Unknown -> Submitted;
    //    replaying K keeps A=1, B=0, attempt=0.
    {
        let f = setup_two_tx_fixture(title);
        let enc = format!("{}/r22-unknown.torrent", f.url);
        f.tx_a
            .lock()
            .unwrap()
            .drop_after_add
            .store(true, Ordering::SeqCst);
        let (st_unk, body_unk) = submit_manual_routed(
            &f.app,
            "r22-k-unk",
            f.sub_id,
            None,
            f.site_id,
            title,
            &enc,
            4096,
        )
        .await;
        assert_eq!(st_unk, StatusCode::OK, "{body_unk}");
        assert_eq!(f.tx_a.lock().unwrap().torrents.len(), 1);
        let subject = format!("user:{}", f.state.store().list_users().unwrap()[0].id);
        let op_unk = f
            .state
            .store()
            .get_download_operation_by_idempotency(&subject, "manual-http:r22-k-unk")
            .unwrap()
            .unwrap();
        assert_eq!(op_unk.state, DownloadOperationState::Unknown);

        let (st_del, body_del) = send_delete(&f.app, f.dl_a).await;
        assert_eq!(st_del, StatusCode::OK, "{body_del}");
        let op_after = f
            .state
            .store()
            .get_download_operation(&op_unk.operation_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            op_after.state,
            DownloadOperationState::Submitted,
            "Unknown op must reconcile to Submitted in the same DELETE"
        );
        assert!(op_after.downloader_retired_at.is_some());

        let (st_rep, body_rep) = submit_manual_routed(
            &f.app,
            "r22-k-unk",
            f.sub_id,
            None,
            f.site_id,
            title,
            &enc,
            4096,
        )
        .await;
        assert_eq!(st_rep, StatusCode::OK, "{body_rep}");
        assert_eq!(f.tx_a.lock().unwrap().torrents.len(), 1);
        assert_eq!(f.tx_b.lock().unwrap().torrents.len(), 0);
        let latest = f
            .state
            .store()
            .get_download_operation_by_idempotency(&subject, "manual-http:r22-k-unk")
            .unwrap()
            .unwrap();
        assert_eq!(latest.attempt, 0);
    }

    // 3) Pagination boundary (>64 ops on page 2) + genuinely absent remote + CleanupPending path.
    assert_pre_delete_pagination_and_cleanup_pending(title).await;
}

async fn assert_pre_delete_pagination_and_cleanup_pending(title: &str) {
    let f = setup_two_tx_fixture(title);
    let enc = format!("{}/r22-page2.torrent", f.url);
    f.tx_a
        .lock()
        .unwrap()
        .drop_after_add
        .store(true, Ordering::SeqCst);
    let (st_p2, body_p2) = submit_manual_routed(
        &f.app,
        "r22-k-page2",
        f.sub_id,
        None,
        f.site_id,
        title,
        &enc,
        4096,
    )
    .await;
    assert_eq!(st_p2, StatusCode::OK, "{body_p2}");
    let subject = format!("user:{}", f.state.store().list_users().unwrap()[0].id);
    let op_p2 = f
        .state
        .store()
        .get_download_operation_by_idempotency(&subject, "manual-http:r22-k-page2")
        .unwrap()
        .unwrap();
    assert_eq!(op_p2.state, DownloadOperationState::Unknown);

    // Seed 66 newer Unknown ops (genuinely absent on tx_a) so op_p2 falls onto page 2 (>64).
    let base_ts = op_p2.updated_at + 100;
    let store = f.state.store();
    for i in 0..66usize {
        let op_id = format!("r22-filler-{i:03}");
        let acc = store
            .accept_download_operation(&AcceptDownloadOperationInput {
                operation_id: op_id.clone(),
                idempotency_key: format!("r22-filler-key-{i:03}"),
                source_kind: "manual".into(),
                subscribe_id: None,
                plugin_id: None,
                subject: subject.clone(),
                cause_id: "test".into(),
                site_id: Some(f.site_id),
                downloader_id: Some(f.dl_a),
                endpoint_fingerprint: None,
                enclosure: format!("{}/filler-{i}.torrent", f.url),
                ownership_tag: format!("cm-op:{op_id}"),
                info_hash: Some(format!("{i:040x}")),
                bytes_digest: None,
                verified_bytes: None,
                request_digest: format!("digest-{i}"),
                now_utc: base_ts + i as i64,
            })
            .unwrap();
        let sub = store
            .transition_download_operation(&TransitionDownloadOperationInput {
                operation_id: acc.operation.operation_id,
                expected_revision: acc.operation.revision,
                next_state: DownloadOperationState::Submitting,
                downloader_id: Some(f.dl_a),
                endpoint_fingerprint: None,
                session_id: None,
                task_instance_id: None,
                submit_tags: None,
                requested_paused: None,
                info_hash: Some(format!("{i:040x}")),
                bytes_digest: None,
                verified_bytes: None,
                outcome_code: None,
                error_message: None,
                submitted_at: None,
                now_utc: base_ts + i as i64 + 1,
            })
            .unwrap();
        store
            .transition_download_operation(&TransitionDownloadOperationInput {
                operation_id: sub.operation_id,
                expected_revision: sub.revision,
                next_state: DownloadOperationState::Unknown,
                downloader_id: Some(f.dl_a),
                endpoint_fingerprint: None,
                session_id: None,
                task_instance_id: None,
                submit_tags: None,
                requested_paused: None,
                info_hash: None,
                bytes_digest: None,
                verified_bytes: None,
                outcome_code: Some("unknown".into()),
                error_message: Some("lost reply".into()),
                submitted_at: None,
                now_utc: base_ts + i as i64 + 2,
            })
            .unwrap();
    }

    let (st_del, body_del) = send_delete(&f.app, f.dl_a).await;
    assert_eq!(st_del, StatusCode::OK, "{body_del}");
    let p2_after = store
        .get_download_operation(&op_p2.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        p2_after.state,
        DownloadOperationState::Submitted,
        "page-2 Unknown op must reconcile to Submitted before delete"
    );
    let absent_after = store
        .get_download_operation("r22-filler-000")
        .unwrap()
        .unwrap();
    assert_eq!(
        absent_after.state,
        DownloadOperationState::Failed,
        "genuinely absent op must settle to Failed"
    );

    let (st_rep, body_rep) = submit_manual_routed(
        &f.app,
        "r22-k-page2",
        f.sub_id,
        None,
        f.site_id,
        title,
        &enc,
        4096,
    )
    .await;
    assert_eq!(st_rep, StatusCode::OK, "{body_rep}");
    assert_eq!(f.tx_a.lock().unwrap().torrents.len(), 1);
    assert_eq!(f.tx_b.lock().unwrap().torrents.len(), 0);
    assert_eq!(
        store
            .get_download_operation_by_idempotency(&subject, "manual-http:r22-k-page2")
            .unwrap()
            .unwrap()
            .attempt,
        0
    );

    // CleanupPending restart path: config already deleted in app.db with cleanup record pending -> DELETE completes 200.
    let f2 = setup_two_tx_fixture(title);
    assert_eq!(
        f2.state.store().delete_downloader(f2.dl_a).unwrap(),
        store::DeleteDownloaderStatus::Deleted
    );
    let (st_cp, body_cp) = send_delete(&f2.app, f2.dl_a).await;
    assert_eq!(
        st_cp,
        StatusCode::OK,
        "CleanupPending resume must succeed: {body_cp}"
    );
}

#[tokio::test]
async fn pre_delete_reconcile_honors_read_only_and_write_gate_admission() {
    let title = "CrashShow.S01E01.1080p.WEB-DL";
    for maintenance in [false, true] {
        let f = setup_two_tx_fixture(title);
        let enc_a = format!("{}/r22-ro-a.torrent", f.url);
        let enc_b = format!("{}/r22-ro-b.torrent", f.url);
        f.tx_a
            .lock()
            .unwrap()
            .pause_after_add
            .store(true, Ordering::SeqCst);
        let app_c = f.app.clone();
        let enc_c = enc_a.clone();
        let (sub_id, site_id) = (f.sub_id, f.site_id);
        let post = tokio::spawn(async move {
            submit_manual_routed(
                &app_c, "r22-ro-k", sub_id, None, site_id, title, &enc_c, 4096,
            )
            .await
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !f.tx_a.lock().unwrap().add_entered.load(Ordering::SeqCst) {
            assert!(std::time::Instant::now() < deadline);
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let snap = tempfile::tempdir_in("/tmp").unwrap();
        snapshot_sqlite_dir(&f.dir.path().join("data"), snap.path());
        f.tx_a
            .lock()
            .unwrap()
            .release_add
            .store(true, Ordering::SeqCst);
        let (st_orig, body_orig) = post.await.unwrap();
        assert_eq!(st_orig, StatusCode::OK, "{body_orig}");

        let (re_state, re_app) = open_env_on_dir(snap.path(), f.policy.clone());
        let subject = format!("user:{}", re_state.store().list_users().unwrap()[0].id);
        let op_before = re_state
            .store()
            .get_download_operation_by_idempotency(&subject, "manual-http:r22-ro-k")
            .unwrap()
            .unwrap();
        assert_eq!(op_before.state, DownloadOperationState::Submitting);
        let rev_before = op_before.revision;
        assert!(
            re_state
                .store()
                .get_download_ownership(f.dl_a, &op_before.ownership_tag)
                .unwrap()
                .is_none()
        );
        let pending_before = re_state.store().load_pending(f.sub_id).unwrap();

        // Pause DELETE inside torrent-get on A.
        {
            let g = f.tx_a.lock().unwrap();
            g.pause_get.store(true, Ordering::SeqCst);
            g.get_entered.store(false, Ordering::SeqCst);
            g.release_get.store(false, Ordering::SeqCst);
        }
        let del_app = re_app.clone();
        let dl_a = f.dl_a;
        let del_task = tokio::spawn(async move {
            let resp = del_app
                .oneshot(req_json(
                    "DELETE",
                    &format!("/api/v1/downloaders/{dl_a}"),
                    Some(TOKEN),
                    &[],
                    None,
                ))
                .await
                .unwrap();
            let status = resp.status();
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            (status, retry_after, body)
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !f.tx_a.lock().unwrap().get_entered.load(Ordering::SeqCst) {
            assert!(std::time::Instant::now() < deadline);
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        // While A is waiting on remote RPC, downloader B can write normally (no writer lock held).
        let (st_b, body_b) = submit_manual_routed(
            &re_app,
            "r22-ro-b-parallel",
            f.sub_id,
            Some(f.dl_b),
            f.site_id,
            title,
            &enc_b,
            4096,
        )
        .await;
        assert_eq!(
            st_b,
            StatusCode::OK,
            "parallel write on B must succeed: {body_b}"
        );
        assert_eq!(f.tx_b.lock().unwrap().torrents.len(), 1);

        // Close admission while DELETE's torrent-get is in flight, then release RPC.
        let gate = re_state.write_gate();
        let closed_gate = if maintenance {
            Some(gate.close())
        } else {
            let _ = re_state.clone().with_instance_writable(false);
            None
        };
        f.tx_a
            .lock()
            .unwrap()
            .release_get
            .store(true, Ordering::SeqCst);

        let (st_del, retry_after, body_del) = del_task.await.unwrap();
        if maintenance {
            assert_eq!(st_del, StatusCode::SERVICE_UNAVAILABLE, "{body_del}");
            assert_eq!(retry_after.as_deref(), Some("1"));
        } else {
            assert_eq!(st_del, StatusCode::CONFLICT, "{body_del}");
            assert_eq!(
                body_del["error"]["code"], "instance.read_only",
                "{body_del}"
            );
        }

        // Verify zero mutations occurred on A's config, operation, ownership, or pending.
        assert!(re_state.store().get_downloader(f.dl_a).unwrap().is_some());
        let op_after = re_state
            .store()
            .get_download_operation(&op_before.operation_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            op_after.state,
            DownloadOperationState::Submitting,
            "maintenance={maintenance}: op must remain Submitting after admission refusal"
        );
        assert_eq!(
            op_after.revision, rev_before,
            "maintenance={maintenance}: op revision must remain unchanged"
        );
        assert!(
            re_state
                .store()
                .get_download_ownership(f.dl_a, &op_before.ownership_tag)
                .unwrap()
                .is_none(),
            "maintenance={maintenance}: ownership row must not be written"
        );
        let pending_a_after: Vec<_> = re_state
            .store()
            .load_pending(f.sub_id)
            .unwrap()
            .into_iter()
            .filter(|(_, p)| p.torrent.enclosure == enc_a)
            .collect();
        let pending_a_before: Vec<_> = pending_before
            .into_iter()
            .filter(|(_, p)| p.torrent.enclosure == enc_a)
            .collect();
        assert_eq!(pending_a_after.len(), pending_a_before.len());

        // Reopen admission -> DELETE now settles Submitting -> Submitted and deletes A.
        drop(closed_gate);
        let _ = re_state.clone().with_instance_writable(true);
        f.tx_a
            .lock()
            .unwrap()
            .pause_get
            .store(false, Ordering::SeqCst);
        let (st_ok, body_ok) = send_delete(&re_app, f.dl_a).await;
        assert_eq!(st_ok, StatusCode::OK, "{body_ok}");
        let op_final = re_state
            .store()
            .get_download_operation(&op_before.operation_id)
            .unwrap()
            .unwrap();
        assert_eq!(op_final.state, DownloadOperationState::Submitted);
        assert!(op_final.downloader_retired_at.is_some());
    }
}
