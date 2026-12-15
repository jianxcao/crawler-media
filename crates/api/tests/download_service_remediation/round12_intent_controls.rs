use std::io::Write;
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

fn start_simple_tx(
    expected_hash: String,
) -> (FakeServer, Arc<Mutex<Vec<String>>>, Arc<AtomicUsize>) {
    let torrents = Arc::new(Mutex::new(Vec::<String>::new()));
    let gets = Arc::new(AtomicUsize::new(0));
    let t_c = Arc::clone(&torrents);
    let g_c = Arc::clone(&gets);
    let srv = FakeServer::start(move |req, stream| {
        let body_str = String::from_utf8_lossy(&req.body);
        let body = if body_str.contains("session-get") {
            r#"{"result":"success","arguments":{"rpc-version":17,"version":"4.0.6"}}"#.to_string()
        } else if body_str.contains("torrent-add") {
            let mut g = t_c.lock().unwrap();
            let id = g.len() as i64 + 1;
            g.push(expected_hash.clone());
            json!({
                "result": "success",
                "arguments": { "torrent-added": { "id": id, "hashString": expected_hash } }
            })
            .to_string()
        } else if body_str.contains("torrent-get") {
            g_c.fetch_add(1, Ordering::SeqCst);
            let g = t_c.lock().unwrap();
            let list: Vec<_> = g
                .iter()
                .enumerate()
                .map(|(idx, h)| {
                    json!({
                        "id": idx as i64 + 1,
                        "hashString": h,
                        "name": "CtrlShow.S01E01.1080p.WEB-DL",
                        "status": 4,
                        "error": 0,
                        "percentDone": 0.5,
                        "totalSize": 4096,
                        "labels": []
                    })
                })
                .collect();
            json!({ "result": "success", "arguments": { "torrents": list } }).to_string()
        } else {
            r#"{"result":"success","arguments":{}}"#.to_string()
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: sess-ctrl\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    });
    (srv, torrents, gets)
}

fn seed_sub(store: &api::Store, site_id: SiteId, dl_id: DownloaderId, tx_url: &str) -> SubscribeId {
    let admin = store.list_users().unwrap()[0].id;
    let _ = store.insert_site(&Site {
        id: site_id,
        name: "CtrlSite".into(),
        url: "https://ctrl.example/".into(),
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
        name: "CtrlTx".into(),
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
            name: "AllowCtrl".into(),
            atoms: vec![],
            keep_old_versions: false,
        })
        .unwrap();
    let mid = MediaId::new();
    store
        .insert_media(&Media {
            id: mid,
            kind: MediaKind::Tv,
            title: "CtrlShow".into(),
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

#[tokio::test]
async fn live_intent_concurrent_same_key_single_delivery_digest_conflict_and_submitting_preserved()
{
    let (bytes, expected_hash) = minimal_torrent_bytes("CtrlShow.S01E01.1080p.WEB-DL", 4096);
    let release_fetch = Arc::new(AtomicBool::new(false));
    let fetch_entered = Arc::new(AtomicBool::new(false));
    let rel_c = Arc::clone(&release_fetch);
    let ent_c = Arc::clone(&fetch_entered);
    let bytes_c = bytes.clone();
    let srv_t = FakeServer::start(move |_req, stream| {
        ent_c.store(true, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !rel_c.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-bittorrent\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes_c.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.write_all(&bytes_c);
    });
    let (tx, tx_torrents, tx_gets) = start_simple_tx(expected_hash.clone());
    let tx_url = format!("{}/transmission/rpc", tx.url());
    let policy = net_guard::TargetPolicy::production().with_test_loopback_socket(srv_t.addr());
    let env = make_env(
        Arc::new(RecordingDownloader::new(
            tempfile::tempdir_in("/tmp").unwrap().keep(),
        )),
        Some(policy.clone()),
    );
    let site_id = SiteId::new();
    let dl_id = DownloaderId::new();
    let sub_id = seed_sub(env.state.store().as_ref(), site_id, dl_id, &tx_url);
    let enc = format!("{}/live.torrent", srv_t.url());

    // 1. Live request enters Intent and blocks fetching torrent bytes.
    let body_same = json!({
        "subscribe_id": sub_id.to_string(),
        "downloader_id": dl_id.to_string(),
        "site_id": site_id.to_string(),
        "title": "CtrlShow.S01E01.1080p.WEB-DL",
        "download_url": enc,
        "size_bytes": 4096
    });
    let app1 = env.app.clone();
    let body1 = body_same.clone();
    let t1 = tokio::spawn(async move {
        let resp = tower::ServiceExt::oneshot(
            app1,
            req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &[("Idempotency-Key", "r12-live-key")],
                Some(body1),
            ),
        )
        .await
        .unwrap();
        resp.status()
    });

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !fetch_entered.load(Ordering::SeqCst) {
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // 2. Concurrent same-key request while live fetch is active must NOT cause a second delivery,
    //    and a different digest with the same key must still fail with conflict!
    let (st_dup, _, b_dup) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r12-live-key")],
            Some(body_same.clone()),
        ))
        .await;
    assert_ok(st_dup, &b_dup, StatusCode::OK);

    let (st_diff, _, b_diff) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r12-live-key")],
            Some(json!({
                "subscribe_id": sub_id.to_string(),
                "downloader_id": dl_id.to_string(),
                "site_id": site_id.to_string(),
                "title": "CtrlShow.S01E02.1080p.WEB-DL",
                "download_url": format!("{}/other.torrent", srv_t.url()),
                "size_bytes": 4096
            })),
        ))
        .await;
    assert_eq!(
        st_diff,
        StatusCode::BAD_REQUEST,
        "different digest on active Intent key must conflict: {b_diff}"
    );

    // Release active fetch -> finishes cleanly with exactly 1 remote task!
    release_fetch.store(true, Ordering::SeqCst);
    assert_eq!(t1.await.unwrap(), StatusCode::OK);
    assert_eq!(
        tx_torrents.lock().unwrap().len(),
        1,
        "concurrent same-key requests during active fetch must produce only 1 remote task"
    );

    // 3. Startup recovery: provisional boost reservation owned by orphaned Intent IS released,
    //    while a `Submitting` operation is NOT reclaimed as Intent and still queries downloader!
    let dir2 = tempfile::tempdir_in("/tmp").unwrap();
    let data2 = dir2.path().join("data");
    let store_pre = api::Store::open(&data2).unwrap();
    store_pre
        .insert_downloader(&store::DownloaderRow {
            id: dl_id,
            name: "CtrlTx".into(),
            kind: "transmission".into(),
            url: tx_url.clone(),
            username: None,
            password: None,
            api_key: None,
            category: None,
            path_maps: vec![],
            is_default: false,
            enabled: true,
        })
        .unwrap();

    let orphan_intent_id = uuid::Uuid::new_v4().to_string();
    let acc_i = store_pre
        .accept_download_operation(&store::AcceptDownloadOperationInput {
            operation_id: orphan_intent_id.clone(),
            idempotency_key: "r12-boost-orphan".into(),
            source_kind: "plugin".into(),
            subscribe_id: None,
            plugin_id: Some("builtin.boost".into()),
            subject: "plugin:builtin.boost".into(),
            cause_id: "c-boost".into(),
            site_id: Some(site_id),
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            enclosure: "https://ctrl.example/b.torrent".into(),
            ownership_tag: format!("cm-op:{orphan_intent_id}"),
            info_hash: None,
            bytes_digest: None,
            verified_bytes: None,
            request_digest: "dig-boost".into(),
            now_utc: 100,
        })
        .unwrap();
    let _ = acc_i;
    store_pre
        .reserve_boost_provisional(&store::ReserveBoostProvisionalInput {
            reservation_id: "res-orphan-intent".into(),
            operation_id: orphan_intent_id.clone(),
            plugin_id: "builtin.boost".into(),
            quota_key: format!("builtin.boost:{dl_id}"),
            site_id: Some(site_id),
            downloader_id: dl_id,
            info_hash: None,
            estimated_bytes: 4096,
            expires_at: None,
            now_utc: 100,
        })
        .unwrap();

    let sub_op_id = uuid::Uuid::new_v4().to_string();
    let acc_s = store_pre
        .accept_download_operation(&store::AcceptDownloadOperationInput {
            operation_id: sub_op_id.clone(),
            idempotency_key: "r12-submitting-keep".into(),
            source_kind: "manual".into(),
            subscribe_id: None,
            plugin_id: None,
            subject: "user:test".into(),
            cause_id: "c-sub".into(),
            site_id: Some(site_id),
            downloader_id: Some(dl_id),
            endpoint_fingerprint: Some(format!("transmission|{tx_url}")),
            enclosure: "https://ctrl.example/sub.torrent".into(),
            ownership_tag: format!("cm-op:{sub_op_id}"),
            info_hash: Some(expected_hash.clone()),
            bytes_digest: None,
            verified_bytes: Some(4096),
            request_digest: "dig-sub".into(),
            now_utc: 100,
        })
        .unwrap();
    store_pre
        .transition_download_operation(&store::TransitionDownloadOperationInput {
            operation_id: sub_op_id.clone(),
            expected_revision: acc_s.operation.revision,
            next_state: DownloadOperationState::Submitting,
            downloader_id: Some(dl_id),
            endpoint_fingerprint: Some(format!("transmission|{tx_url}")),
            session_id: None,
            task_instance_id: None,
            submit_tags: None,
            requested_paused: Some(false),
            info_hash: Some(expected_hash.clone()),
            bytes_digest: None,
            verified_bytes: Some(4096),
            outcome_code: None,
            error_message: None,
            submitted_at: None,
            now_utc: 101,
        })
        .unwrap();
    drop(store_pre);

    let gets_before = tx_gets.load(Ordering::SeqCst);
    let store_re = Arc::new(api::Store::open(&data2).unwrap());
    let state_re = api::ApiState::new_arc(
        store_re,
        TOKEN.into(),
        indexer::RegistrySnapshot::builtin().unwrap(),
        Arc::new(NoopFetcher),
        Arc::new(RecordingDownloader::new(dir2.path().join("stage"))),
    )
    .unwrap();
    let _env_re = HttpEnv {
        _dir: dir2,
        app: api::router(state_re.clone()),
        state: state_re.clone(),
        member_token: String::new(),
    };

    // Orphaned Intent reclaimed + its provisional boost reservation released!
    let orphan_after = state_re
        .store()
        .get_download_operation(&orphan_intent_id)
        .unwrap()
        .unwrap();
    assert_eq!(orphan_after.state, DownloadOperationState::Failed);
    let res_stage: String = state_re
        .store()
        .with_writer(store::Db::Subscribe, |conn| {
            conn.query_row(
                "SELECT stage FROM boost_reservations WHERE reservation_id = 'res-orphan-intent'",
                [],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .unwrap();
    assert_eq!(
        res_stage, "released",
        "provisional boost reservation owned by orphaned Intent must be released"
    );

    // Submitting op was NOT reclaimed as Intent!
    let sub_before_rec = state_re
        .store()
        .get_download_operation(&sub_op_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        sub_before_rec.state,
        DownloadOperationState::Submitting,
        "Submitting operation must NOT be reclaimed as Intent"
    );
    // And startup reconcile STILL queries downloader for it!
    api::recover_plugin_startup_for_test(&state_re).unwrap();
    assert!(
        tx_gets.load(Ordering::SeqCst) > gets_before,
        "Submitting operation must still query downloader during reconciliation"
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum R13ReplayMode {
    FirstInvalidThenValid,
    FirstValid,
    UnknownThenReconcile,
}

fn start_r13_torrent_server(
    mode: R13ReplayMode,
    valid_bytes: Vec<u8>,
) -> (FakeServer, Arc<AtomicBool>, Arc<AtomicBool>) {
    let release_fetch = Arc::new(AtomicBool::new(false));
    let fetch_entered = Arc::new(AtomicBool::new(false));
    let req_count = Arc::new(AtomicUsize::new(0));
    let (rel_c, ent_c) = (Arc::clone(&release_fetch), Arc::clone(&fetch_entered));
    let srv = FakeServer::start(move |_req, stream| {
        let n = req_count.fetch_add(1, Ordering::SeqCst);
        ent_c.store(true, Ordering::SeqCst);
        if n == 0 {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !rel_c.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        let payload: &[u8] = if mode == R13ReplayMode::FirstInvalidThenValid && n == 0 {
            b"not-a-valid-bencode-torrent"
        } else {
            &valid_bytes
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-bittorrent\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.write_all(payload);
    });
    (srv, fetch_entered, release_fetch)
}

type RecordedTxTorrents = Arc<Mutex<Vec<(String, Vec<String>)>>>;

fn start_r13_tx_server(
    expected_hash: String,
    drop_first_add: bool,
) -> (FakeServer, RecordedTxTorrents) {
    let drop_next = Arc::new(AtomicBool::new(drop_first_add));
    let torrents = Arc::new(Mutex::new(Vec::<(String, Vec<String>)>::new()));
    let t_c = Arc::clone(&torrents);
    let srv = FakeServer::start(move |req, stream| {
        let body_str = String::from_utf8_lossy(&req.body);
        let body = if body_str.contains("session-get") {
            r#"{"result":"success","arguments":{"rpc-version":17,"version":"4.0.6"}}"#.to_string()
        } else if body_str.contains("torrent-add") {
            let labels: Vec<String> = serde_json::from_slice::<serde_json::Value>(&req.body)
                .ok()
                .and_then(|v| v.get("arguments")?.get("labels")?.as_array().cloned())
                .map(|arr| {
                    arr.into_iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let mut g = t_c.lock().unwrap();
            let id = g.len() as i64 + 1;
            g.push((expected_hash.clone(), labels));
            drop(g);
            if drop_next.swap(false, Ordering::SeqCst) {
                return;
            }
            json!({
                "result": "success",
                "arguments": { "torrent-added": { "id": id, "hashString": expected_hash } }
            })
            .to_string()
        } else if body_str.contains("torrent-get") {
            let g = t_c.lock().unwrap();
            let list: Vec<_> = g
                .iter()
                .enumerate()
                .map(|(idx, (h, labels))| {
                    json!({
                        "id": idx as i64 + 1,
                        "hashString": h,
                        "name": "CtrlShow.S01E01.1080p.WEB-DL",
                        "status": 4,
                        "error": 0,
                        "percentDone": 0.5,
                        "totalSize": 4096,
                        "labels": labels,
                    })
                })
                .collect();
            json!({ "result": "success", "arguments": { "torrents": list } }).to_string()
        } else {
            r#"{"result":"success","arguments":{}}"#.to_string()
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: sess-r13\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    });
    (srv, torrents)
}

async fn verify_unknown_pending_ownership_and_reconcile(
    env: &HttpEnv,
    sub_id: SubscribeId,
    site_id: SiteId,
    dl_id: DownloaderId,
    enc: &str,
    req_body: &serde_json::Value,
) {
    let pending_unk = env.state.store().load_pending(sub_id).unwrap();
    assert_eq!(pending_unk.len(), 1);
    assert_eq!(
        pending_unk[0].1.submitted_at, None,
        "real Unknown outcome must keep unconfirmed pending until reconcile"
    );
    // Different Idempotency-Key on the same subscribe must be rejected while slot is held.
    let (st_slot, _, b_slot) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r13-other-key")],
            Some(req_body.clone()),
        ))
        .await;
    assert_eq!(st_slot, StatusCode::CONFLICT, "{b_slot}");
    assert_eq!(b_slot["error"]["code"], "subscribe.slot_taken");

    // Another operation failing on the same subscribe + enclosure must NOT delete op1's pending row.
    let other_op_id = uuid::Uuid::new_v4().to_string();
    let other = env
        .state
        .store()
        .accept_download_operation(&store::AcceptDownloadOperationInput {
            operation_id: other_op_id.clone(),
            idempotency_key: "r13-foreign-op".into(),
            source_kind: "manual".into(),
            subscribe_id: Some(sub_id),
            plugin_id: None,
            subject: "user:foreign".into(),
            cause_id: "c-foreign".into(),
            site_id: Some(site_id),
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            enclosure: enc.into(),
            ownership_tag: format!("cm-op:{other_op_id}"),
            info_hash: None,
            bytes_digest: None,
            verified_bytes: None,
            request_digest: "dig-foreign".into(),
            now_utc: 200,
        })
        .unwrap();
    env.state
        .store()
        .transition_download_operation(&store::TransitionDownloadOperationInput {
            operation_id: other_op_id,
            expected_revision: other.operation.revision,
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
            outcome_code: Some("foreign_failed".into()),
            error_message: Some("unrelated failure".into()),
            submitted_at: None,
            now_utc: 201,
        })
        .unwrap();
    let still_held = env.state.store().load_pending(sub_id).unwrap();
    assert_eq!(
        still_held.len(),
        1,
        "another operation's failure must not delete the owning operation's unconfirmed pending row"
    );
    assert_eq!(still_held[0].1.submitted_at, None);

    // Public reconcile on the owning Unknown op confirms its pending row.
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    let pending_rec = env.state.store().load_pending(sub_id).unwrap();
    assert_eq!(pending_rec.len(), 1);
    assert!(pending_rec[0].1.submitted_at.is_some());
}

async fn run_r13_replay_case(mode: R13ReplayMode, key: &str, path_name: &str) {
    let (valid_bytes, expected_hash) = minimal_torrent_bytes("CtrlShow.S01E01.1080p.WEB-DL", 4096);
    let (srv_t, fetch_entered, release_fetch) = start_r13_torrent_server(mode, valid_bytes);
    let (tx, tx_torrents) =
        start_r13_tx_server(expected_hash, mode == R13ReplayMode::UnknownThenReconcile);
    let tx_url = format!("{}/transmission/rpc", tx.url());
    let policy = net_guard::TargetPolicy::production().with_test_loopback_socket(srv_t.addr());
    let env = make_env(
        Arc::new(RecordingDownloader::new(
            tempfile::tempdir_in("/tmp").unwrap().keep(),
        )),
        Some(policy),
    );
    let (site_id, dl_id) = (SiteId::new(), DownloaderId::new());
    let sub_id = seed_sub(env.state.store().as_ref(), site_id, dl_id, &tx_url);
    let enc = format!("{}/{path_name}", srv_t.url());
    let req_body = json!({
        "subscribe_id": sub_id.to_string(),
        "downloader_id": dl_id.to_string(),
        "site_id": site_id.to_string(),
        "title": "CtrlShow.S01E01.1080p.WEB-DL",
        "download_url": enc,
        "size_bytes": 4096
    });
    let (app1, body1, key1) = (env.app.clone(), req_body.clone(), key.to_string());
    let t1 = tokio::spawn(async move {
        tower::ServiceExt::oneshot(
            app1,
            req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &[("Idempotency-Key", key1.as_str())],
                Some(body1),
            ),
        )
        .await
        .unwrap()
        .status()
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !fetch_entered.load(Ordering::SeqCst) {
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let (st_rep, _, b_rep) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", key)],
            Some(req_body.clone()),
        ))
        .await;
    assert_ok(st_rep, &b_rep, StatusCode::OK);

    let (st_diff, _, _) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", key)],
            Some(json!({
                "subscribe_id": sub_id.to_string(),
                "downloader_id": dl_id.to_string(),
                "site_id": site_id.to_string(),
                "title": "CtrlShow.S01E02.1080p.WEB-DL",
                "download_url": format!("{}/diff-{path_name}", srv_t.url()),
                "size_bytes": 4096
            })),
        ))
        .await;
    assert_eq!(st_diff, StatusCode::BAD_REQUEST);

    release_fetch.store(true, Ordering::SeqCst);
    let st1 = t1.await.unwrap();
    match mode {
        R13ReplayMode::FirstInvalidThenValid => {
            assert_eq!(st1, StatusCode::BAD_REQUEST);
            assert!(tx_torrents.lock().unwrap().is_empty());
            assert!(env.state.store().load_pending(sub_id).unwrap().is_empty());
            let (retry_status, _, b_retry) = env
                .send(req_json(
                    "POST",
                    "/api/v1/downloaders/submit",
                    Some(TOKEN),
                    &[("Idempotency-Key", key)],
                    Some(req_body),
                ))
                .await;
            assert_eq!(retry_status, StatusCode::OK, "{b_retry}");
            assert_eq!(tx_torrents.lock().unwrap().len(), 1);
            let pending = env.state.store().load_pending(sub_id).unwrap();
            assert_eq!(pending.len(), 1);
            assert!(pending[0].1.submitted_at.is_some());
        }
        R13ReplayMode::FirstValid => {
            assert_eq!(st1, StatusCode::OK);
            assert_eq!(tx_torrents.lock().unwrap().len(), 1);
            let pending = env.state.store().load_pending(sub_id).unwrap();
            assert_eq!(pending.len(), 1);
            assert!(pending[0].1.submitted_at.is_some());
        }
        R13ReplayMode::UnknownThenReconcile => {
            assert_eq!(st1, StatusCode::OK);
            verify_unknown_pending_ownership_and_reconcile(
                &env, sub_id, site_id, dl_id, &enc, &req_body,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn live_replay_then_invalid_torrent_allows_retry() {
    run_r13_replay_case(
        R13ReplayMode::FirstInvalidThenValid,
        "r13-item1-invalid",
        "inv.torrent",
    )
    .await;
    run_r13_replay_case(R13ReplayMode::FirstValid, "r13-item1-valid", "ok.torrent").await;
    run_r13_replay_case(
        R13ReplayMode::UnknownThenReconcile,
        "r13-item1-unknown",
        "unk.torrent",
    )
    .await;
}
