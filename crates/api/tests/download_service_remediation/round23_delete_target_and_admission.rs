//! Round 23 Items 2 & 3 TDD:
//! - Item 2: resolve `(downloader_id, frozen_client)` once before delete_task / remove_task RPC
//!   and reuse the exact same pair through remote removal and local accounting.
//! - Item 3: remote task removal shares per-downloader admission with config retirement.

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use domain::{DownloaderId, SiteId, SubscribeId};
use serde_json::{Value, json};
use store::{
    BoostProtectionState, BoostTaskState, DownloadOperationState, DownloadOwnershipState,
    UpsertBoostTaskFactInput,
};
use tower::ServiceExt;

use super::super::lifecycle::FakeServer;
use super::super::plugin_http_support::{TOKEN, req_json};
use super::super::round14_pending_lifecycle::seed_r14_sub;
use super::super::round16_wanted_settlement::fixture::start_torrent_server;
use super::super::support::minimal_torrent_bytes;
use super::{read_json, submit_manual_routed};

struct EmptyFetcher;
impl indexer::Fetcher for EmptyFetcher {
    fn fetch(&self, _req: &indexer::FetchRequest) -> Result<String, indexer::IndexerError> {
        Ok("<table></table>".into())
    }
}

#[derive(Default)]
pub(in crate::download_service_remediation) struct RemoveBarrierTxState {
    pub(in crate::download_service_remediation) torrents: Vec<(i64, String, Vec<String>)>,
    pub(in crate::download_service_remediation) next_id: i64,
    pub(in crate::download_service_remediation) pause_get: AtomicBool,
    pub(in crate::download_service_remediation) fail_get: AtomicBool,
    pub(in crate::download_service_remediation) get_entered: AtomicBool,
    pub(in crate::download_service_remediation) release_get: AtomicBool,
    pub(in crate::download_service_remediation) pause_remove: AtomicBool,
    pub(in crate::download_service_remediation) remove_entered: AtomicBool,
    pub(in crate::download_service_remediation) remove_then_pause: AtomicBool,
    pub(in crate::download_service_remediation) remove_done_entered: AtomicBool,
    pub(in crate::download_service_remediation) release_remove: AtomicBool,
    pub(in crate::download_service_remediation) remove_hits: AtomicUsize,
    forbid_mock_removal: AtomicBool,
}

fn start_remove_barrier_tx(
    expected_hash: String,
) -> (FakeServer, Arc<Mutex<RemoveBarrierTxState>>) {
    let st = Arc::new(Mutex::new(RemoveBarrierTxState {
        next_id: 1,
        ..Default::default()
    }));
    let st_c = Arc::clone(&st);
    let srv = FakeServer::start(move |req, stream| {
        let body_str = String::from_utf8_lossy(&req.body);
        let body = if body_str.contains("session-get") {
            r#"{"result":"success","arguments":{"rpc-version":17,"version":"4.0.6"}}"#.to_string()
        } else if body_str.contains("torrent-add") {
            let mut g = st_c.lock().unwrap();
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
            json!({
                "result": "success",
                "arguments": { "torrent-added": { "id": id, "hashString": expected_hash } }
            })
            .to_string()
        } else if body_str.contains("torrent-get") {
            let should_pause = {
                let g = st_c.lock().unwrap();
                g.get_entered.store(true, Ordering::SeqCst);
                g.pause_get.load(Ordering::SeqCst)
            };
            if should_pause {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while !st_c.lock().unwrap().release_get.load(Ordering::SeqCst)
                    && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
            let g = st_c.lock().unwrap();
            if g.fail_get.load(Ordering::SeqCst) {
                r#"{"result":"rpc query failed"}"#.to_string()
            } else {
                let list: Vec<Value> = g
                    .torrents
                    .iter()
                    .map(|(id, h, labels)| {
                        json!({
                            "id": id,
                            "hashString": h,
                            "name": "CrashShow.S01E01.1080p.WEB-DL",
                            "downloadDir": "/downloads",
                            "status": 6,
                            "error": 0,
                            "percentDone": 1.0,
                            "totalSize": 4096,
                            "downloadedEver": 4096,
                            "uploadedEver": 0,
                            "rateDownload": 0,
                            "rateUpload": 0,
                            "labels": labels,
                            "files": [{ "name": "CrashShow.S01E01.mkv", "length": 4096, "bytesCompleted": 4096 }],
                            "fileStats": [{ "wanted": true, "bytesCompleted": 4096 }],
                        })
                    })
                    .collect();
                json!({ "result": "success", "arguments": { "torrents": list } }).to_string()
            }
        } else if body_str.contains("torrent-remove") {
            let (should_pause, should_remove_first) = {
                let g = st_c.lock().unwrap();
                g.remove_hits.fetch_add(1, Ordering::SeqCst);
                g.remove_entered.store(true, Ordering::SeqCst);
                (
                    g.pause_remove.load(Ordering::SeqCst),
                    g.remove_then_pause.load(Ordering::SeqCst),
                )
            };
            let remove_matching = |state: &mut RemoveBarrierTxState| {
                if !state.forbid_mock_removal.load(Ordering::SeqCst)
                    && let Ok(parsed) = serde_json::from_str::<Value>(&body_str)
                    && let Some(ids) = parsed["arguments"]["ids"].as_array()
                {
                    state.torrents.retain(|(id, h, _)| {
                        !ids.iter().any(|v| {
                            v.as_i64() == Some(*id)
                                || v.as_str().is_some_and(|s| s.eq_ignore_ascii_case(h))
                        })
                    });
                }
            };
            if should_remove_first {
                {
                    let mut g = st_c.lock().unwrap();
                    remove_matching(&mut g);
                    g.remove_done_entered.store(true, Ordering::SeqCst);
                }
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while !st_c.lock().unwrap().release_remove.load(Ordering::SeqCst)
                    && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            } else {
                if should_pause {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                    while !st_c.lock().unwrap().release_remove.load(Ordering::SeqCst)
                        && std::time::Instant::now() < deadline
                    {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                }
                remove_matching(&mut st_c.lock().unwrap());
            }
            r#"{"result":"success","arguments":{}}"#.to_string()
        } else {
            r#"{"result":"success","arguments":{}}"#.to_string()
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: s-r23\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    });
    (srv, st)
}

pub(in crate::download_service_remediation) struct DynamicTwoTxFixture {
    pub(in crate::download_service_remediation) _dir: tempfile::TempDir,
    pub(in crate::download_service_remediation) state: api::ApiState,
    pub(in crate::download_service_remediation) app: axum::Router,
    pub(in crate::download_service_remediation) _srv: FakeServer,
    pub(in crate::download_service_remediation) _tx_a: FakeServer,
    pub(in crate::download_service_remediation) _tx_b: FakeServer,
    pub(in crate::download_service_remediation) tx_a_state: Arc<Mutex<RemoveBarrierTxState>>,
    pub(in crate::download_service_remediation) tx_b_state: Arc<Mutex<RemoveBarrierTxState>>,
    pub(in crate::download_service_remediation) dl_a: DownloaderId,
    pub(in crate::download_service_remediation) dl_b: DownloaderId,
    pub(in crate::download_service_remediation) site_id: SiteId,
    pub(in crate::download_service_remediation) sub_id: SubscribeId,
    pub(in crate::download_service_remediation) hash: String,
    pub(in crate::download_service_remediation) enc: String,
}

impl DynamicTwoTxFixture {
    pub(in crate::download_service_remediation) fn pending_action_id(&self) -> String {
        let owners = self
            .state
            .store()
            .pending_operation_owners(self.sub_id, "active")
            .unwrap();
        format!("pending:{}:{}", self.sub_id, owners[&self.enc])
    }
}

pub(in crate::download_service_remediation) fn setup_dynamic_two_tx_fixture() -> DynamicTwoTxFixture
{
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let data_dir = dir.path().join("data");
    let (t_bytes, hash) = minimal_torrent_bytes("CrashShow.S01E01.1080p.WEB-DL", 4096);
    let srv = start_torrent_server(t_bytes);
    let srv_addr = srv.addr();
    let (tx_a, tx_a_state) = start_remove_barrier_tx(hash.clone());
    let (tx_b, tx_b_state) = start_remove_barrier_tx(hash.clone());

    let store = Arc::new(api::Store::open(&data_dir).unwrap());
    let dynamic_dl = Arc::new(api::DynamicDownloader::new(
        store.clone(),
        api::DownloaderEnv::default(),
        &data_dir,
    ));
    let policy = net_guard::TargetPolicy::production().with_test_loopback_socket(srv_addr);
    let state = api::ApiState::new_arc(
        store.clone(),
        TOKEN.into(),
        indexer::RegistrySnapshot::builtin().unwrap(),
        Arc::new(EmptyFetcher),
        dynamic_dl,
    )
    .unwrap()
    .with_plugin_http_policy_override(policy);
    let dl_a = DownloaderId::new();
    let dl_b = DownloaderId::new();
    let site_id = SiteId::new();
    let sub_id = seed_r14_sub(&store, site_id, dl_a, &tx_a.url());
    store
        .mutate_downloader(dl_a, true, |r| {
            r.is_default = true;
            Ok(())
        })
        .unwrap();
    store
        .insert_downloader(&store::DownloaderRow {
            id: dl_b,
            name: "R23TxB".into(),
            kind: "transmission".into(),
            url: tx_b.url(),
            username: None,
            password: None,
            api_key: None,
            category: None,
            path_maps: vec![],
            is_default: false,
            enabled: true,
        })
        .unwrap();
    let app = api::router(state.clone());
    DynamicTwoTxFixture {
        _dir: dir,
        state,
        app,
        _srv: srv,
        _tx_a: tx_a,
        _tx_b: tx_b,
        tx_a_state,
        tx_b_state,
        dl_a,
        dl_b,
        site_id,
        sub_id,
        hash,
        enc: format!("http://127.0.0.1:{}/r23-ep1.torrent", srv_addr.port()),
    }
}

pub(super) fn ownership_states(
    store: &api::Store,
    dl_id: DownloaderId,
    hash: &str,
) -> Vec<DownloadOwnershipState> {
    store
        .find_download_ownership_by_hash(dl_id, hash)
        .unwrap()
        .into_iter()
        .map(|r| r.ownership_state)
        .collect()
}

pub(in crate::download_service_remediation) fn wait_until_remove_entered(
    state: &Arc<Mutex<RemoveBarrierTxState>>,
) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !state.lock().unwrap().remove_entered.load(Ordering::SeqCst) {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for torrent-remove RPC"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_task_binds_default_target_across_midflight_patch_and_controls() {
    let f = setup_dynamic_two_tx_fixture();
    let title = "CrashShow.S01E01.1080p.WEB-DL";

    // Submit the same hash to both A (K-A) and B (K-B).
    let (st_a, b_a) = submit_manual_routed(
        &f.app,
        "r23-i2-ka",
        f.sub_id,
        Some(f.dl_a),
        f.site_id,
        title,
        &f.enc,
        4096,
    )
    .await;
    assert_eq!(st_a, StatusCode::OK, "submit A: {b_a}");
    let (st_b, b_b) = submit_manual_routed(
        &f.app,
        "r23-i2-kb",
        f.sub_id,
        Some(f.dl_b),
        f.site_id,
        title,
        &f.enc,
        4096,
    )
    .await;
    assert_eq!(st_b, StatusCode::OK, "submit B: {b_b}");
    assert_eq!(f.tx_a_state.lock().unwrap().torrents.len(), 1);
    assert_eq!(f.tx_b_state.lock().unwrap().torrents.len(), 1);

    // Seed a 4,096B boost fact on B to verify B's boost quota stays untouched.
    let own_b = f
        .state
        .store()
        .find_download_ownership_by_hash(f.dl_b, &f.hash)
        .unwrap()[0]
        .clone();
    let quota_b = format!("builtin.boost:{}", f.dl_b);
    f.state
        .store()
        .upsert_boost_task_fact(&UpsertBoostTaskFactInput {
            task_fact_id: "tf-r23-b".into(),
            plugin_id: "builtin.boost".into(),
            quota_key: quota_b.clone(),
            downloader_id: f.dl_b,
            ownership_tag: own_b.ownership_tag,
            info_hash: f.hash.clone(),
            site_id: Some(f.site_id),
            state: BoostTaskState::Seeding,
            occupied_bytes: 4096,
            retained_bytes: 0,
            hr_active: Some(false),
            hr_until: None,
            hold_until: None,
            free_until: None,
            protection_state: BoostProtectionState::Eligible,
            protection_reason: None,
            observed_at: 1_700_000_000,
            expected_revision: None,
            now_utc: 1_700_000_000,
        })
        .unwrap();

    // Pause A inside torrent-remove, invoke DELETE omitting downloader_id, then PATCH default -> B.
    f.tx_a_state
        .lock()
        .unwrap()
        .pause_remove
        .store(true, Ordering::SeqCst);
    let del_app = f.app.clone();
    let del_url = format!("/api/v1/downloaders/tasks/{}?delete_files=false", f.hash);
    let del_task = tokio::spawn(async move {
        read_json(
            del_app
                .oneshot(req_json("DELETE", &del_url, Some(TOKEN), &[], None))
                .await
                .unwrap(),
        )
        .await
    });
    wait_until_remove_entered(&f.tx_a_state);

    let (st_patch, b_patch) = read_json(
        f.app
            .clone()
            .oneshot(req_json(
                "PATCH",
                &format!("/api/v1/downloaders/{}", f.dl_b),
                Some(TOKEN),
                &[],
                Some(json!({ "is_default": true })),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_patch, StatusCode::OK, "patch default -> B: {b_patch}");

    f.tx_a_state
        .lock()
        .unwrap()
        .release_remove
        .store(true, Ordering::SeqCst);
    let (st_del, b_del) = del_task.await.unwrap();
    assert_eq!(st_del, StatusCode::OK, "delete task: {b_del}");

    // Remote: A=0, B=1; Local ownership: A=Deleted, B=Owned; B boost quota still 4096.
    assert_eq!(f.tx_a_state.lock().unwrap().torrents.len(), 0);
    assert_eq!(f.tx_b_state.lock().unwrap().torrents.len(), 1);
    assert_eq!(
        ownership_states(&f.state.store(), f.dl_a, &f.hash),
        vec![DownloadOwnershipState::Deleted],
        "A must be recorded Deleted"
    );
    assert_eq!(
        ownership_states(&f.state.store(), f.dl_b, &f.hash),
        vec![DownloadOwnershipState::Owned],
        "B must remain Owned"
    );
    let snap_b = f
        .state
        .store()
        .get_boost_snapshot_facts(&quota_b, &[f.dl_b])
        .unwrap();
    assert_eq!(snap_b.used_bytes, 4096, "B boost quota must stay untouched");

    // Replays: K-A retries (attempt 1 on A), K-B replays original receipt (attempt 0, no new add on B).
    let (st_rb, _) = submit_manual_routed(
        &f.app,
        "r23-i2-kb",
        f.sub_id,
        Some(f.dl_b),
        f.site_id,
        title,
        &f.enc,
        4096,
    )
    .await;
    assert_eq!(st_rb, StatusCode::OK);
    assert_eq!(f.tx_b_state.lock().unwrap().torrents.len(), 1);
    let (st_ra, _) = submit_manual_routed(
        &f.app,
        "r23-i2-ka",
        f.sub_id,
        Some(f.dl_a),
        f.site_id,
        title,
        &f.enc,
        4096,
    )
    .await;
    assert_eq!(st_ra, StatusCode::OK);
    assert_eq!(f.tx_a_state.lock().unwrap().torrents.len(), 1);
    let subject = format!("user:{}", f.state.store().list_users().unwrap()[0].id);
    let op_a = f
        .state
        .store()
        .get_download_operation_by_idempotency(&subject, "manual-http:r23-i2-ka")
        .unwrap()
        .unwrap();
    let op_b = f
        .state
        .store()
        .get_download_operation_by_idempotency(&subject, "manual-http:r23-i2-kb")
        .unwrap()
        .unwrap();
    assert_eq!(op_a.attempt, 1);
    assert_eq!(op_a.state, DownloadOperationState::Submitted);
    assert_eq!(op_b.attempt, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_task_pins_confirmed_delivery_when_default_changes() {
    let f = setup_dynamic_two_tx_fixture();
    let title = "CrashShow.S01E01.1080p.WEB-DL";
    // The last delivery owns the pending slot. Keep A's actual receipt rather
    // than replacing the row with an anonymous legacy enclosure.
    for (downloader, key) in [(f.dl_b, "r23-rm-kb"), (f.dl_a, "r23-rm-ka")] {
        let (status, body) = submit_manual_routed(
            &f.app,
            key,
            f.sub_id,
            Some(downloader),
            f.site_id,
            title,
            &f.enc,
            4096,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "submit {downloader}: {body}");
    }
    let store = f.state.store();
    let (_, pending) = store
        .observe_pending(Some(f.sub_id))
        .unwrap()
        .pop()
        .unwrap();
    let operation = store
        .get_download_operation(
            pending
                .operation_id
                .as_deref()
                .expect("confirmed pending owner"),
        )
        .unwrap()
        .unwrap();
    assert_eq!(operation.downloader_id, Some(f.dl_a));
    assert_eq!(operation.task_instance_id.as_deref(), Some("1"));
    assert_eq!(operation.session_id.as_deref(), Some("s-r23"));

    f.tx_a_state
        .lock()
        .unwrap()
        .pause_remove
        .store(true, Ordering::SeqCst);
    let task_id = f.pending_action_id();
    let rm_app = f.app.clone();
    let rm_task = tokio::spawn(async move {
        read_json(
            rm_app
                .oneshot(req_json(
                    "POST",
                    "/api/v1/downloaders/tasks/remove",
                    Some(TOKEN),
                    &[],
                    Some(json!({ "task_id": task_id, "delete_files": false })),
                ))
                .await
                .unwrap(),
        )
        .await
    });
    wait_until_remove_entered(&f.tx_a_state);

    let (st_patch, _) = read_json(
        f.app
            .clone()
            .oneshot(req_json(
                "PATCH",
                &format!("/api/v1/downloaders/{}", f.dl_b),
                Some(TOKEN),
                &[],
                Some(json!({ "is_default": true })),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_patch, StatusCode::OK);

    f.tx_a_state
        .lock()
        .unwrap()
        .release_remove
        .store(true, Ordering::SeqCst);
    let (st_rm, b_rm) = rm_task.await.unwrap();
    assert_eq!(st_rm, StatusCode::OK, "remove_task: {b_rm}");

    assert_eq!(f.tx_a_state.lock().unwrap().torrents.len(), 0);
    assert_eq!(f.tx_b_state.lock().unwrap().torrents.len(), 1);
    assert_eq!(
        ownership_states(&f.state.store(), f.dl_a, &f.hash),
        vec![DownloadOwnershipState::Deleted]
    );
    assert_eq!(
        ownership_states(&f.state.store(), f.dl_b, &f.hash),
        vec![DownloadOwnershipState::Owned]
    );

    // Explicit downloader_id=B control while default is B (stable default) deletes B cleanly.
    let del_b_url = format!(
        "/api/v1/downloaders/tasks/{}?delete_files=false&downloader_id={}",
        f.hash, f.dl_b
    );
    let (st_del_b, b_del_b) = read_json(
        f.app
            .clone()
            .oneshot(req_json("DELETE", &del_b_url, Some(TOKEN), &[], None))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_del_b, StatusCode::OK, "explicit B: {b_del_b}");
    assert_eq!(f.tx_b_state.lock().unwrap().torrents.len(), 0);
    assert_eq!(
        ownership_states(&f.state.store(), f.dl_b, &f.hash),
        vec![DownloadOwnershipState::Deleted]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_task_refuses_a_live_transmission_pending_without_an_owner() {
    let f = setup_dynamic_two_tx_fixture();
    let (status, body) = submit_manual_routed(
        &f.app,
        "r23-rm-ownerless",
        f.sub_id,
        Some(f.dl_a),
        f.site_id,
        "CrashShow.S01E01.1080p.WEB-DL",
        &f.enc,
        4096,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "submit A: {body}");

    // Recreate the old confirmed-but-anonymous pending shape without adopting
    // the recorded operation or granting the fixture any destructive effect.
    let store = f.state.store();
    let (score, mut pending) = store.load_pending(f.sub_id).unwrap().pop().unwrap();
    pending.downloader_id = None;
    store.delete_pending(f.sub_id, &f.enc).unwrap();
    store.merge_pending(f.sub_id, &[(score, pending)]).unwrap();
    let (_, observed) = store
        .observe_pending(Some(f.sub_id))
        .unwrap()
        .pop()
        .unwrap();
    assert!(observed.operation_id.is_none());
    {
        let tx = f.tx_a_state.lock().unwrap();
        assert_eq!(tx.torrents.len(), 1);
        tx.forbid_mock_removal.store(true, Ordering::SeqCst);
    }

    let (status, body) = read_json(
        f.app
            .clone()
            .oneshot(req_json(
                "GET",
                "/api/v1/downloaders/tasks",
                Some(TOKEN),
                &[],
                None,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let pending = body["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| {
            row["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("display:"))
        })
        .expect("legacy pending row remains visible");
    assert_eq!(pending["actionable"], false);
    assert!(
        store
            .observed_pending_is_current(f.sub_id, &observed)
            .unwrap()
    );
    assert_eq!(
        ownership_states(&store, f.dl_a, &f.hash),
        vec![DownloadOwnershipState::Owned]
    );
    let tx = f.tx_a_state.lock().unwrap();
    assert_eq!(tx.remove_hits.load(Ordering::SeqCst), 0);
    assert_eq!(tx.torrents.len(), 1);
}
