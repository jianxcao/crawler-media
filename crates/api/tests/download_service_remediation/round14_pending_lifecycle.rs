use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use domain::{
    Coverage, DownloaderId, FetchMode, Filter, FilterId, Media, MediaId, MediaKind, Site, SiteId,
    Subscribe, SubscribeId, UserId,
};
use serde_json::json;
use store::DownloadOperationState;

use super::lifecycle::FakeServer;
use super::plugin_http_support::{HttpEnv, TOKEN, assert_ok, req_json};
use super::support::*;

pub(super) struct BarrierTxState {
    pub(super) torrents: Vec<(i64, String, Vec<String>)>,
    pub(super) next_id: i64,
    pub(super) pause_after_add: bool,
    pub(super) drop_before_add: bool,
    pub(super) add_entered: Arc<AtomicBool>,
    pub(super) release_add: Arc<AtomicBool>,
}

pub(super) fn start_barrier_tx(
    expected_hash: String,
    pause_after_add: bool,
    drop_before_add: bool,
) -> (FakeServer, Arc<Mutex<BarrierTxState>>) {
    let st = Arc::new(Mutex::new(BarrierTxState {
        torrents: Vec::new(),
        next_id: 1,
        pause_after_add,
        drop_before_add,
        add_entered: Arc::new(AtomicBool::new(false)),
        release_add: Arc::new(AtomicBool::new(false)),
    }));
    let st_c = Arc::clone(&st);
    let srv = FakeServer::start(move |req, stream| {
        let body_str = String::from_utf8_lossy(&req.body);
        let body = if body_str.contains("session-get") {
            r#"{"result":"success","arguments":{"rpc-version":17,"version":"4.0.6"}}"#.to_string()
        } else if body_str.contains("torrent-add") {
            let (pause, drop_pre, release, id) = {
                let mut g = st_c.lock().unwrap();
                let release = Arc::clone(&g.release_add);
                if g.drop_before_add {
                    g.add_entered.store(true, Ordering::SeqCst);
                    (g.pause_after_add, true, release, 0)
                } else {
                    let labels: Vec<String> =
                        serde_json::from_slice::<serde_json::Value>(&req.body)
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
                    (g.pause_after_add, false, release, id)
                }
            };
            if pause {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while !release.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
            if drop_pre {
                return;
            }
            json!({
                "result": "success",
                "arguments": { "torrent-added": { "id": id, "hashString": expected_hash } }
            })
            .to_string()
        } else if body_str.contains("torrent-get") {
            let g = st_c.lock().unwrap();
            let list: Vec<_> = g
                .torrents
                .iter()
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
            json!({ "result": "success", "arguments": { "torrents": list } }).to_string()
        } else {
            if body_str.contains("torrent-remove") {
                super::round16_wanted_settlement::fixture::remove_tx_torrents(&st_c, &body_str);
            }
            r#"{"result":"success","arguments":{}}"#.to_string()
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: sess-r14\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    });
    (srv, st)
}

pub(super) fn seed_r14_sub(
    store: &api::Store,
    site_id: SiteId,
    dl_id: DownloaderId,
    tx_url: &str,
) -> SubscribeId {
    let admin = store.list_users().unwrap()[0].id;
    let _ = store.insert_site(&Site {
        id: site_id,
        name: "R14Site".into(),
        url: "https://r14.example/".into(),
        profile_id: "demo".into(),
        cookie: None,
        api_key: None,
        rss_url: None,
        proxy: None,
        rate_limit_per_minute: Some(60),
        cdp_url: None,
        downloader_id: Some(dl_id),
        enabled: true,
        maintenance_via: domain::MaintenanceVia::Http,
        browser_search: false,
        timezone: "UTC".into(),
    });
    let _ = store.insert_downloader(&store::DownloaderRow {
        id: dl_id,
        name: "R14Tx".into(),
        kind: "transmission".into(),
        url: tx_url.into(),
        username: None,
        password: None,
        api_key: None,
        category: None,
        path_maps: vec![],
        is_default: false,
        enabled: true,
    });
    let fid = FilterId::new();
    store
        .insert_filter(&Filter {
            id: fid,
            name: "AllowR14".into(),
            atoms: vec![],
            keep_old_versions: false,
        })
        .unwrap();
    let mid = MediaId::new();
    store
        .insert_media(&Media {
            id: mid,
            kind: MediaKind::Tv,
            title: "CrashShow".into(),
            original_title: None,
            aliases: vec![],
            year: Some(2025),
            tmdb_id: None,
            tvdb_id: None,
            douban_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();
    let sub_id = SubscribeId::new();
    store
        .insert_subscribe(&Subscribe {
            id: sub_id,
            user_id: UserId::from_uuid(admin.as_uuid()),
            media_id: mid,
            coverage: Coverage::Tv {
                season: 1,
                episode_from: 1,
                episode_to: None,
            },
            fetch_mode: FetchMode::Search,
            filter_id: fid,
            wash_cut: false,
            wash_cut_filter_id: None,
            full_season_pack: false,
            downloader_id: Some(dl_id),
            tracking_state: "active".into(),
            follow_future: false,
            search_interval_secs: 1800,
            keep_old_versions: false,
            library_id: None,
        })
        .unwrap();
    sub_id
}

pub(super) fn snapshot_sqlite_dir(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("db") {
            let dst_db = dst.join(path.file_name().unwrap());
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.busy_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            conn.execute("VACUUM INTO ?1", [dst_db.to_str().unwrap()])
                .unwrap();
        }
    }
}

pub(super) fn open_env_on_dir(
    data_dir: &Path,
    policy: net_guard::TargetPolicy,
) -> (api::ApiState, axum::Router) {
    let store = Arc::new(api::Store::open(data_dir).unwrap());
    let state = api::ApiState::new_arc(
        store,
        TOKEN.into(),
        indexer::RegistrySnapshot::builtin().unwrap(),
        Arc::new(NoopFetcher),
        Arc::new(RecordingDownloader::new(
            tempfile::tempdir_in("/tmp").unwrap().keep(),
        )),
    )
    .unwrap()
    .with_plugin_http_policy_override(policy);
    let app = api::router(state.clone());
    (state, app)
}

use super::round15_pending::assert_wanted_grab_via_store_and_http;

#[tokio::test]
async fn submitting_crash_snapshot_recovers_confirmed_subscribe_pending() {
    let (valid_bytes, expected_hash) = minimal_torrent_bytes("CrashShow.S01E01.1080p.WEB-DL", 4096);
    let torrent_hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&torrent_hits);
    let bytes_c = valid_bytes.clone();
    let srv_t = FakeServer::start(move |_req, stream| {
        hits_c.fetch_add(1, Ordering::SeqCst);
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-bittorrent\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes_c.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.write_all(&bytes_c);
    });
    let (tx, tx_state) = start_barrier_tx(expected_hash.clone(), true, false);
    let tx_url = format!("{}/transmission/rpc", tx.url());
    let policy = net_guard::TargetPolicy::production().with_test_loopback_socket(srv_t.addr());

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let data_dir = dir.path().join("data");
    let (state, app) = open_env_on_dir(&data_dir, policy.clone());
    let (site_id, dl_id) = (SiteId::new(), DownloaderId::new());
    let sub_id = seed_r14_sub(state.store().as_ref(), site_id, dl_id, &tx_url);
    let enc = format!("{}/crash.torrent", srv_t.url());
    let req_body = json!({
        "subscribe_id": sub_id.to_string(),
        "downloader_id": dl_id.to_string(),
        "site_id": site_id.to_string(),
        "title": "CrashShow.S01E01.1080p.WEB-DL",
        "download_url": enc,
        "size_bytes": 4096
    });
    let key = "r14-crash-submitting-key";

    let app1 = app.clone();
    let body1 = req_body.clone();
    let t1 = tokio::spawn(async move {
        tower::ServiceExt::oneshot(
            app1,
            req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &[("Idempotency-Key", key)],
                Some(body1),
            ),
        )
        .await
        .unwrap()
        .status()
    });

    let add_entered = Arc::clone(&tx_state.lock().unwrap().add_entered);
    let release_add = Arc::clone(&tx_state.lock().unwrap().release_add);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !add_entered.load(Ordering::SeqCst) {
        assert!(
            std::time::Instant::now() < deadline,
            "torrent-add did not arrive"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // Take two consistent snapshots while remote task exists and HTTP reply has not been sent.
    let snap1_dir = dir.path().join("snap1");
    let snap2_dir = dir.path().join("snap2");
    snapshot_sqlite_dir(&data_dir, &snap1_dir);
    snapshot_sqlite_dir(&data_dir, &snap2_dir);

    let title = "CrashShow.S01E01.1080p.WEB-DL";
    release_add.store(true, Ordering::SeqCst);
    assert_eq!(t1.await.unwrap(), StatusCode::OK);
    let live_env = HttpEnv {
        _dir: tempfile::tempdir_in("/tmp").unwrap(),
        app: app.clone(),
        state: state.clone(),
        member_token: String::new(),
    };
    assert_wanted_grab_via_store_and_http(&live_env, sub_id, 1, 1, title).await;

    // Snapshot 1: reconcile -> replay -> reconcile again.
    let (snap1_state, snap1_app) = open_env_on_dir(&snap1_dir, policy.clone());
    let snap1_env = HttpEnv {
        _dir: tempfile::tempdir_in("/tmp").unwrap(),
        app: snap1_app,
        state: snap1_state.clone(),
        member_token: String::new(),
    };
    api::recover_plugin_startup_for_test(&snap1_state).unwrap();
    assert_reconciled_confirmed(&snap1_state, sub_id, &enc, &expected_hash, &tx_state);
    assert_wanted_grab_via_store_and_http(&snap1_env, sub_id, 1, 1, title).await;

    let (st_rep1, _, b_rep1) = snap1_env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", key)],
            Some(req_body.clone()),
        ))
        .await;
    assert_ok(st_rep1, &b_rep1, StatusCode::OK);
    api::recover_plugin_startup_for_test(&snap1_state).unwrap();
    assert_reconciled_confirmed(&snap1_state, sub_id, &enc, &expected_hash, &tx_state);
    assert_wanted_grab_via_store_and_http(&snap1_env, sub_id, 1, 1, title).await;

    // Snapshot 2: replay BEFORE reconcile -> reconcile twice.
    let (snap2_state, snap2_app) = open_env_on_dir(&snap2_dir, policy);
    let snap2_env = HttpEnv {
        _dir: tempfile::tempdir_in("/tmp").unwrap(),
        app: snap2_app,
        state: snap2_state.clone(),
        member_token: String::new(),
    };
    let (st_rep2, _, b_rep2) = snap2_env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", key)],
            Some(req_body),
        ))
        .await;
    assert_ok(st_rep2, &b_rep2, StatusCode::OK);
    api::recover_plugin_startup_for_test(&snap2_state).unwrap();
    api::recover_plugin_startup_for_test(&snap2_state).unwrap();
    assert_reconciled_confirmed(&snap2_state, sub_id, &enc, &expected_hash, &tx_state);
    assert_wanted_grab_via_store_and_http(&snap2_env, sub_id, 1, 1, title).await;
}

fn assert_reconciled_confirmed(
    state: &api::ApiState,
    sub_id: SubscribeId,
    enc: &str,
    expected_hash: &str,
    tx_state: &Arc<Mutex<BarrierTxState>>,
) {
    let ops = state
        .store()
        .list_download_operations(
            &store::DownloadOperationFilter {
                subscribe_id: Some(sub_id),
                ..Default::default()
            },
            None,
            Some(10),
        )
        .unwrap()
        .items;
    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0].state, DownloadOperationState::Submitted);
    assert_eq!(tx_state.lock().unwrap().torrents.len(), 1);
    let pending = state.store().load_pending(sub_id).unwrap();
    assert_eq!(
        pending.len(),
        1,
        "confirmed Submitting recovery must produce 1 active pending row"
    );
    assert!(
        pending[0].1.submitted_at.is_some(),
        "recovered pending row must have confirmed submitted_at"
    );
    let hashes = state.store().load_pending_info_hashes(sub_id).unwrap();
    assert_eq!(
        hashes.get(enc).map(String::as_str),
        Some(expected_hash),
        "recovered pending info_hash must match remote task hash"
    );
}

#[tokio::test]
async fn submitting_crash_remote_absent_and_foreign_op_controls() {
    let (valid_bytes, expected_hash) = minimal_torrent_bytes("CrashShow.S01E02.1080p.WEB-DL", 4096);
    let bytes_c = valid_bytes.clone();
    let srv_t = FakeServer::start(move |_req, stream| {
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-bittorrent\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes_c.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.write_all(&bytes_c);
    });
    // drop_before_add=true -> remote NEVER creates the torrent, pauses at barrier so we snapshot Submitting.
    let (tx, tx_state) = start_barrier_tx(expected_hash.clone(), true, true);
    let tx_url = format!("{}/transmission/rpc", tx.url());
    let policy = net_guard::TargetPolicy::production().with_test_loopback_socket(srv_t.addr());
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let data_dir = dir.path().join("data");
    let (state, app) = open_env_on_dir(&data_dir, policy.clone());
    let (site_id, dl_id) = (SiteId::new(), DownloaderId::new());
    let sub_id = seed_r14_sub(state.store().as_ref(), site_id, dl_id, &tx_url);
    let enc = format!("{}/absent.torrent", srv_t.url());
    let req_body = json!({
        "subscribe_id": sub_id.to_string(),
        "downloader_id": dl_id.to_string(),
        "site_id": site_id.to_string(),
        "title": "CrashShow.S01E02.1080p.WEB-DL",
        "download_url": enc,
        "size_bytes": 4096
    });
    let app1 = app.clone();
    let body1 = req_body.clone();
    let t1 = tokio::spawn(async move {
        tower::ServiceExt::oneshot(
            app1,
            req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &[("Idempotency-Key", "r14-absent-key")],
                Some(body1),
            ),
        )
        .await
        .unwrap()
        .status()
    });
    let add_entered = Arc::clone(&tx_state.lock().unwrap().add_entered);
    let release_add = Arc::clone(&tx_state.lock().unwrap().release_add);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !add_entered.load(Ordering::SeqCst) {
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let snap_dir = dir.path().join("snap-absent");
    snapshot_sqlite_dir(&data_dir, &snap_dir);
    release_add.store(true, Ordering::SeqCst);
    let _ = t1.await.unwrap();

    // Reopen snapshot: remote has 0 tasks -> reconcile releases op's unconfirmed pending row.
    let (snap_state, _) = open_env_on_dir(&snap_dir, policy);
    api::recover_plugin_startup_for_test(&snap_state).unwrap();
    api::recover_plugin_startup_for_test(&snap_state).unwrap();
    let ops = snap_state
        .store()
        .list_download_operations(
            &store::DownloadOperationFilter {
                subscribe_id: Some(sub_id),
                ..Default::default()
            },
            None,
            Some(10),
        )
        .unwrap()
        .items;
    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0].state, DownloadOperationState::Failed);
    assert!(tx_state.lock().unwrap().torrents.is_empty());
    assert!(snap_state.store().load_pending(sub_id).unwrap().is_empty());

    assert_foreign_op_and_direct_transition_controls(
        &snap_state,
        sub_id,
        site_id,
        dl_id,
        &enc,
        &expected_hash,
    );
}

fn assert_foreign_op_and_direct_transition_controls(
    snap_state: &api::ApiState,
    sub_id: SubscribeId,
    site_id: SiteId,
    dl_id: DownloaderId,
    enc: &str,
    expected_hash: &str,
) {
    let owner_op = uuid::Uuid::new_v4().to_string();
    let acc = snap_state
        .store()
        .accept_download_operation(&store::AcceptDownloadOperationInput {
            operation_id: owner_op.clone(),
            idempotency_key: "r14-owner-key".into(),
            source_kind: "manual".into(),
            subscribe_id: Some(sub_id),
            plugin_id: None,
            subject: "user:owner".into(),
            cause_id: "c-owner".into(),
            site_id: Some(site_id),
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            enclosure: enc.to_string(),
            ownership_tag: format!("cm-op:{owner_op}"),
            info_hash: None,
            bytes_digest: None,
            verified_bytes: None,
            request_digest: "dig-owner".into(),
            now_utc: 500,
        })
        .unwrap();
    let owner_sub = snap_state
        .store()
        .transition_download_operation_with_pending(
            &store::TransitionDownloadOperationInput {
                operation_id: owner_op.clone(),
                expected_revision: acc.operation.revision,
                next_state: DownloadOperationState::Submitting,
                downloader_id: Some(dl_id),
                endpoint_fingerprint: None,
                session_id: None,
                task_instance_id: None,
                submit_tags: None,
                requested_paused: Some(false),
                info_hash: Some(expected_hash.to_string()),
                bytes_digest: None,
                verified_bytes: Some(4096),
                outcome_code: None,
                error_message: None,
                submitted_at: None,
                now_utc: 501,
            },
            Some(&store::SubmittingPendingSeed {
                subscribe_id: sub_id,
                score: 10,
                pending: store::PendingDownload {
                    torrent: test_torrent(site_id, None, "CrashShow.S01E02.1080p.WEB-DL", enc),
                    release_override: None,
                    downloader_id: Some(dl_id),
                    submitted_at: Some(0),
                },
                info_hash: None,
                revive_rejected: true,
                pending_replacement: None,
                wanted_units: vec![(Some(1), Some(2))],
            }),
            None,
        )
        .unwrap();
    let foreign_op = uuid::Uuid::new_v4().to_string();
    let f_acc = snap_state
        .store()
        .accept_download_operation(&store::AcceptDownloadOperationInput {
            operation_id: foreign_op.clone(),
            idempotency_key: "r14-foreign-key".into(),
            source_kind: "manual".into(),
            subscribe_id: Some(sub_id),
            plugin_id: None,
            subject: "user:foreign".into(),
            cause_id: "c-foreign".into(),
            site_id: Some(site_id),
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            enclosure: enc.to_string(),
            ownership_tag: format!("cm-op:{foreign_op}"),
            info_hash: None,
            bytes_digest: None,
            verified_bytes: None,
            request_digest: "dig-foreign".into(),
            now_utc: 502,
        })
        .unwrap();
    snap_state
        .store()
        .transition_download_operation(&store::TransitionDownloadOperationInput {
            operation_id: foreign_op,
            expected_revision: f_acc.operation.revision,
            next_state: DownloadOperationState::Failed,
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            submit_tags: None,
            requested_paused: Some(false),
            info_hash: None,
            bytes_digest: None,
            verified_bytes: None,
            outcome_code: Some("failed".into()),
            error_message: Some("foreign failed".into()),
            submitted_at: None,
            now_utc: 503,
        })
        .unwrap();
    let still_unconfirmed = snap_state.store().load_pending(sub_id).unwrap();
    assert_eq!(still_unconfirmed.len(), 1);
    assert_eq!(still_unconfirmed[0].1.submitted_at, None);

    snap_state
        .store()
        .transition_download_operation(&store::TransitionDownloadOperationInput {
            operation_id: owner_op,
            expected_revision: owner_sub.revision,
            next_state: DownloadOperationState::Submitted,
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            submit_tags: None,
            requested_paused: Some(false),
            info_hash: Some(expected_hash.to_string()),
            bytes_digest: None,
            verified_bytes: Some(4096),
            outcome_code: Some("submitted".into()),
            error_message: None,
            submitted_at: Some(504),
            now_utc: 504,
        })
        .unwrap();
    let confirmed = snap_state.store().load_pending(sub_id).unwrap();
    assert_eq!(confirmed.len(), 1);
    assert_eq!(confirmed[0].1.submitted_at, Some(504));
    assert_eq!(
        snap_state
            .store()
            .load_pending_info_hashes(sub_id)
            .unwrap()
            .get(enc)
            .map(String::as_str),
        Some(expected_hash)
    );
}

#[tokio::test]
async fn replaying_imported_manual_download_keeps_terminal_pending() {
    let (valid_bytes, expected_hash) = minimal_torrent_bytes("CrashShow.S01E01.1080p.WEB-DL", 4096);
    let bytes_c = valid_bytes.clone();
    let srv_t = FakeServer::start(move |_req, stream| {
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-bittorrent\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes_c.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.write_all(&bytes_c);
    });
    let (tx, tx_state) = start_barrier_tx(expected_hash, false, false);
    let tx_url = format!("{}/transmission/rpc", tx.url());
    let policy = net_guard::TargetPolicy::production().with_test_loopback_socket(srv_t.addr());
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (state, app) = open_env_on_dir(&dir.path().join("data"), policy);
    let env = HttpEnv {
        _dir: tempfile::tempdir_in("/tmp").unwrap(),
        app,
        state: state.clone(),
        member_token: String::new(),
    };
    let (site_id, dl_id) = (SiteId::new(), DownloaderId::new());
    let sub_id = seed_r14_sub(state.store().as_ref(), site_id, dl_id, &tx_url);
    let enc = format!("{}/term.torrent", srv_t.url());
    let body = json!({
        "subscribe_id": sub_id.to_string(),
        "downloader_id": dl_id.to_string(),
        "site_id": site_id.to_string(),
        "title": "CrashShow.S01E01.1080p.WEB-DL",
        "download_url": enc,
        "size_bytes": 4096
    });
    let key = "r14-item2-imported";

    // 1. Initial submit -> confirmed active pending.
    let (st1, _, b1) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", key)],
            Some(body.clone()),
        ))
        .await;
    assert_ok(st1, &b1, StatusCode::OK);
    assert_eq!(state.store().load_pending(sub_id).unwrap().len(), 1);
    assert_eq!(tx_state.lock().unwrap().torrents.len(), 1);

    // 2. Order A: replay while still active, then mark_pending_imported -> ends in terminal imported.
    let (st_mid, _, b_mid) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", key)],
            Some(body.clone()),
        ))
        .await;
    assert_ok(st_mid, &b_mid, StatusCode::OK);
    state
        .store()
        .mark_pending_imported(sub_id, std::slice::from_ref(&enc))
        .unwrap();

    // 3. Order B: mark_pending_imported already committed -> same-key replay MUST preserve imported!
    let (replay_status, _, b_rep) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", key)],
            Some(body.clone()),
        ))
        .await;
    assert_eq!(replay_status, StatusCode::OK, "{b_rep}");
    assert!(
        state.store().load_pending(sub_id).unwrap().is_empty(),
        "replaying imported manual download must NOT resurrect active pending"
    );
    assert_eq!(
        state
            .store()
            .load_pending_state(sub_id, "imported")
            .unwrap()
            .len(),
        1
    );
    assert!(state.store().list_all_pending_routed().unwrap().is_empty());
    assert_eq!(tx_state.lock().unwrap().torrents.len(), 1);

    // 4. Admin-rejected download: same-key replay MUST preserve rejected state too!
    state
        .store()
        .mark_pending_rejected(sub_id, std::slice::from_ref(&enc))
        .unwrap();
    let (rep_rej, _, b_rej) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", key)],
            Some(body.clone()),
        ))
        .await;
    assert_eq!(rep_rej, StatusCode::OK, "{b_rej}");
    assert!(state.store().load_pending(sub_id).unwrap().is_empty());
    assert_eq!(
        state
            .store()
            .load_pending_state(sub_id, "rejected")
            .unwrap()
            .len(),
        1
    );
    assert!(state.store().list_all_pending_routed().unwrap().is_empty());

    // 5. Explicit new request with new key + force=true still starts download and revives active row.
    let mut forced = body;
    forced["force"] = json!(true);
    let (st_new, _, b_new) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r14-item2-explicit-new-force")],
            Some(forced),
        ))
        .await;
    assert_ok(st_new, &b_new, StatusCode::OK);
    assert_eq!(state.store().load_pending(sub_id).unwrap().len(), 1);
    assert_eq!(state.store().list_all_pending_routed().unwrap().len(), 1);
}
