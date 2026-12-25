use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use domain::{
    Coverage, DownloaderId, FetchMode, Filter, FilterId, Media, MediaId, MediaKind, Site, SiteId,
    Subscribe, SubscribeId, UserId,
};
use serde_json::json;
use store::{DownloadOperationState, ReconcileDownloadOperationInput};

use super::lifecycle::FakeServer;
use super::plugin_http_support::{HttpEnv, TOKEN, assert_ok, req_json};
use super::support::*;

struct TxDropState {
    session_id: String,
    torrents: Vec<(i64, String, Vec<String>)>,
    next_id: i64,
    drop_after_add: bool,
    drop_before_add: bool,
    fail_get: bool,
}

fn start_droppable_tx(expected_hash: String) -> (FakeServer, Arc<Mutex<TxDropState>>) {
    let st = Arc::new(Mutex::new(TxDropState {
        session_id: "sess-r12-item5".into(),
        torrents: Vec::new(),
        next_id: 1,
        drop_after_add: false,
        drop_before_add: false,
        fail_get: false,
    }));
    let st_c = Arc::clone(&st);
    let srv = FakeServer::start(move |req, stream| {
        let mut g = st_c.lock().unwrap();
        let sess = g.session_id.clone();
        let body_str = String::from_utf8_lossy(&req.body);
        let body = if body_str.contains("session-get") {
            r#"{"result":"success","arguments":{"rpc-version":17,"version":"4.0.6"}}"#.to_string()
        } else if body_str.contains("torrent-add") {
            if g.drop_before_add {
                g.fail_get = true;
                drop(g);
                return;
            }
            let labels: Vec<String> = serde_json::from_slice::<serde_json::Value>(&req.body)
                .ok()
                .and_then(|v| v.get("arguments")?.get("labels")?.as_array().cloned())
                .unwrap_or_default()
                .into_iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect();
            let id = g.next_id;
            g.next_id += 1;
            g.torrents.push((id, expected_hash.clone(), labels));
            if g.drop_after_add {
                g.fail_get = true;
                drop(g);
                return;
            }
            json!({
                "result": "success",
                "arguments": { "torrent-added": { "id": id, "hashString": expected_hash } }
            })
            .to_string()
        } else if body_str.contains("torrent-get") {
            if g.fail_get {
                drop(g);
                return;
            }
            let list: Vec<_> = g
                .torrents
                .iter()
                .map(|(id, h, labels)| {
                    json!({
                        "id": id,
                        "hashString": h,
                        "name": "DropShow.S01E01.1080p.WEB-DL",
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
            r#"{"result":"success","arguments":{}}"#.to_string()
        };
        drop(g);
        let resp = format!(
            "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: {sess}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    });
    (srv, st)
}

fn seed_tv_subscribe_for_test(
    store: &api::Store,
    site_id: SiteId,
    dl_id: DownloaderId,
    title: &str,
    tx_url: &str,
) -> SubscribeId {
    let admin = store.list_users().unwrap()[0].id;
    let _ = store.insert_site(&Site {
        id: site_id,
        name: "R12Site".into(),
        url: "https://r12.example/".into(),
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
        name: "R12Tx".into(),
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
            name: format!("AllowAll-{title}"),
            atoms: vec![],
            keep_old_versions: false,
        })
        .unwrap();
    let mid = MediaId::new();
    store
        .insert_media(&Media {
            id: mid,
            kind: MediaKind::Tv,
            title: title.into(),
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

type PendingRowInfo = (i64, Option<String>, Option<String>, Option<String>);

fn read_pending_row(
    store: &api::Store,
    sub_id: SubscribeId,
    enclosure: &str,
) -> Option<PendingRowInfo> {
    store
        .with_writer(store::Db::Subscribe, |conn| {
            use rusqlite::OptionalExtension;
            conn.query_row(
                "SELECT submitted_at, info_hash, json_extract(torrent_json, '$.downloader_id'), state
                 FROM pending_downloads
                 WHERE subscribe_id = ?1 AND enclosure = ?2",
                rusqlite::params![sub_id.to_string(), enclosure],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(Into::into)
        })
        .unwrap()
}

#[tokio::test]
async fn unknown_reconcile_settles_subscribe_pending_for_confirmed_and_missing_outcomes() {
    let (bytes, expected_hash) = minimal_torrent_bytes("DropShow.S01E01.1080p.WEB-DL", 4096);
    let srv_t = StubHttpServer::start(bytes);
    let (tx, tx_st) = start_droppable_tx(expected_hash.clone());
    let tx_url = format!("{}/transmission/rpc", tx.url());

    let policy = net_guard::TargetPolicy::production().with_test_loopback_socket(srv_t.addr);
    let env = make_env(
        Arc::new(RecordingDownloader::new(
            tempfile::tempdir().unwrap().keep(),
        )),
        Some(policy),
    );
    let site_id = SiteId::new();
    let dl_id = DownloaderId::new();
    let sub_exists = seed_tv_subscribe_for_test(
        env.state.store().as_ref(),
        site_id,
        dl_id,
        "DropShow",
        &tx_url,
    );
    let enc_exists = srv_t.url("exists.torrent");

    // 1. Add succeeds on remote, response dropped -> Unknown, pending has submitted_at=0, info_hash=None.
    tx_st.lock().unwrap().drop_after_add = true;
    let (st1, _, b1) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r12-item5-exists")],
            Some(json!({
                "subscribe_id": sub_exists.to_string(),
                "downloader_id": dl_id.to_string(),
                "site_id": site_id.to_string(),
                "title": "DropShow.S01E01.1080p.WEB-DL",
                "download_url": enc_exists,
                "size_bytes": 4096
            })),
        ))
        .await;
    assert_ok(st1, &b1, StatusCode::OK);
    let p_before = read_pending_row(env.state.store().as_ref(), sub_exists, &enc_exists)
        .expect("pending row must exist for Unknown");
    assert_eq!(p_before.0, 0);
    assert_eq!(p_before.1, None);

    // 1a. Uncertain query (downloader unreachable) keeps pending held & operation Unknown.
    {
        let mut g = tx_st.lock().unwrap();
        g.drop_after_add = false;
        g.fail_get = true;
    }
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    let p_still_uncertain =
        read_pending_row(env.state.store().as_ref(), sub_exists, &enc_exists).unwrap();
    assert_eq!(p_still_uncertain.0, 0);

    // 1b. Downloader recovers -> reconcile confirms remote task AND settles pending_downloads atomically!
    tx_st.lock().unwrap().fail_get = false;
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    let p_confirmed = read_pending_row(env.state.store().as_ref(), sub_exists, &enc_exists)
        .expect("confirmed pending row must remain");
    assert!(
        p_confirmed.0 > 0,
        "reconciled Submitted must set positive submitted_at: {p_confirmed:?}"
    );
    assert_eq!(
        p_confirmed.1.as_deref(),
        Some(expected_hash.as_str()),
        "reconciled Submitted must set real info_hash: {p_confirmed:?}"
    );
    assert_eq!(
        p_confirmed.2.as_deref(),
        Some(dl_id.to_string().as_str()),
        "reconciled Submitted must keep downloader_id: {p_confirmed:?}"
    );

    // 2. Add drops BEFORE remote adds task -> reconcile confirms missing -> Failed/reconciled_not_found + releases pending!
    let sub_miss = seed_tv_subscribe_for_test(
        env.state.store().as_ref(),
        site_id,
        dl_id,
        "DropShow",
        &tx_url,
    );
    let enc_miss = srv_t.url("missing.torrent");
    {
        let mut g = tx_st.lock().unwrap();
        g.torrents.clear();
        g.drop_before_add = true;
    }
    let (st2, _, b2) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r12-item5-missing")],
            Some(json!({
                "subscribe_id": sub_miss.to_string(),
                "downloader_id": dl_id.to_string(),
                "site_id": site_id.to_string(),
                "title": "DropShow.S01E01.1080p.WEB-DL",
                "download_url": enc_miss,
                "size_bytes": 4096
            })),
        ))
        .await;
    assert_ok(st2, &b2, StatusCode::OK);
    assert!(read_pending_row(env.state.store().as_ref(), sub_miss, &enc_miss).is_some());

    {
        let mut g = tx_st.lock().unwrap();
        g.drop_before_add = false;
        g.fail_get = false;
    }
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    assert!(
        read_pending_row(env.state.store().as_ref(), sub_miss, &enc_miss).is_none(),
        "reconciled_not_found MUST release unconfirmed pending slot!"
    );

    // Retrying with the EXACT SAME idempotency key now succeeds cleanly (NOT 409 slot_taken)!
    let (st2_retry, _, b2_retry) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r12-item5-missing")],
            Some(json!({
                "subscribe_id": sub_miss.to_string(),
                "downloader_id": dl_id.to_string(),
                "site_id": site_id.to_string(),
                "title": "DropShow.S01E01.1080p.WEB-DL",
                "download_url": enc_miss,
                "size_bytes": 4096
            })),
        ))
        .await;
    assert_ok(st2_retry, &b2_retry, StatusCode::OK);
    let p_retried = read_pending_row(env.state.store().as_ref(), sub_miss, &enc_miss)
        .expect("retried submission must record confirmed pending");
    assert!(p_retried.0 > 0);
    assert_eq!(p_retried.1.as_deref(), Some(expected_hash.as_str()));

    // 3. Control: replacement op already took same (subscribe_id, enclosure) -> reconciling old op to Failed keeps new row!
    let sub_keep = seed_tv_subscribe_for_test(
        env.state.store().as_ref(),
        site_id,
        dl_id,
        "DropShow",
        &tx_url,
    );
    let enc_keep = srv_t.url("keep-other.torrent");
    let old_op_id = uuid::Uuid::new_v4().to_string();
    let acc_old = env
        .state
        .store()
        .accept_download_operation(&store::AcceptDownloadOperationInput {
            operation_id: old_op_id.clone(),
            idempotency_key: "r12-keep-old".into(),
            source_kind: "manual".into(),
            subscribe_id: Some(sub_keep),
            plugin_id: None,
            subject: "user:test".into(),
            cause_id: "c1".into(),
            site_id: Some(site_id),
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            enclosure: enc_keep.clone(),
            ownership_tag: format!("cm-op:{old_op_id}"),
            info_hash: None,
            bytes_digest: None,
            verified_bytes: None,
            request_digest: "dig-old".into(),
            now_utc: 100,
        })
        .unwrap();
    let sub_old = env
        .state
        .store()
        .transition_download_operation(&store::TransitionDownloadOperationInput {
            operation_id: old_op_id.clone(),
            expected_revision: acc_old.operation.revision,
            next_state: DownloadOperationState::Submitting,
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            submit_tags: None,
            requested_paused: Some(false),
            info_hash: None,
            bytes_digest: None,
            verified_bytes: None,
            outcome_code: None,
            error_message: None,
            submitted_at: None,
            now_utc: 100,
        })
        .unwrap();
    let unk_old = env
        .state
        .store()
        .transition_download_operation(&store::TransitionDownloadOperationInput {
            operation_id: old_op_id.clone(),
            expected_revision: sub_old.revision,
            next_state: DownloadOperationState::Unknown,
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            submit_tags: None,
            requested_paused: Some(false),
            info_hash: None,
            bytes_digest: None,
            verified_bytes: None,
            outcome_code: Some("unknown".into()),
            error_message: None,
            submitted_at: None,
            now_utc: 101,
        })
        .unwrap();
    // Another op owns the active pending slot now:
    env.state
        .store()
        .with_writer(store::Db::Subscribe, |conn| {
            conn.execute(
                "INSERT INTO pending_downloads (
                    subscribe_id, enclosure, title, score, torrent_json, submitted_at, state, operation_id
                 ) VALUES (?1, ?2, 'OtherOp', 10, '{}', 0, 'active', 'op-other-owner')",
                rusqlite::params![sub_keep.to_string(), enc_keep],
            )?;
            Ok(())
        })
        .unwrap();
    env.state
        .store()
        .reconcile_download_operation_with_outbox(
            &ReconcileDownloadOperationInput {
                operation_id: old_op_id.clone(),
                expected_revision: unk_old.revision,
                resolved_state: DownloadOperationState::Failed,
                info_hash: None,
                session_id: None,
                task_instance_id: None,
                outcome_code: Some("reconciled_not_found".into()),
                error_message: Some("gone".into()),
                ownership: None,
                boost_task_fact: None,
                settle_subscribe_pending: true,
                now_utc: 102,
            },
            None,
        )
        .unwrap();
    assert!(
        read_pending_row(env.state.store().as_ref(), sub_keep, &enc_keep).is_some(),
        "reconciling old op MUST NOT delete a pending slot owned by a replacement operation"
    );

    // 4. Control: non-Subscribe op reconciling to Submitted creates NO pending row, and
    //    duplicate reconcile produces only ONE terminal outbox event.
    let enc_nosub = srv_t.url("nosub.torrent");
    {
        let mut g = tx_st.lock().unwrap();
        g.torrents.clear();
        g.drop_after_add = true;
    }
    let (st_ns, _, b_ns) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r12-item5-nosub")],
            Some(json!({
                "downloader_id": dl_id.to_string(),
                "site_id": site_id.to_string(),
                "title": "NoSubShow.S01E01.1080p.WEB-DL",
                "download_url": enc_nosub,
                "size_bytes": 4096
            })),
        ))
        .await;
    assert_ok(st_ns, &b_ns, StatusCode::OK);
    {
        let mut g = tx_st.lock().unwrap();
        g.drop_after_add = false;
        g.fail_get = false;
    }
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    // Run a second time -> must NOT duplicate terminal outbox events.
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    let (nosub_pending_cnt, nosub_event_cnt): (i64, i64) = env
        .state
        .store()
        .with_writer(store::Db::Subscribe, |conn| {
            let p: i64 = conn.query_row(
                "SELECT COUNT(*) FROM pending_downloads WHERE enclosure = ?1",
                rusqlite::params![enc_nosub],
                |r| r.get(0),
            )?;
            let ev: i64 = conn.query_row(
                "SELECT COUNT(*) FROM plugin_event_outbox WHERE event_domain = 'download' AND event_kind = 'submitted' AND payload_json LIKE ?1",
                rusqlite::params![format!("%{enc_nosub}%")],
                |r| r.get(0),
            )?;
            Ok((p, ev))
        })
        .unwrap();
    assert_eq!(
        nosub_pending_cnt, 0,
        "non-Subscribe reconcile must not create pending rows"
    );
    assert!(
        nosub_event_cnt <= 1,
        "duplicate reconcile must emit at most one terminal outbox event, got {nosub_event_cnt}"
    );
}

#[tokio::test]
async fn startup_reclaims_orphaned_intent_so_original_idempotency_key_delivers_after_restart() {
    let (bytes, expected_hash) = minimal_torrent_bytes("IntentShow.S01E01.1080p.WEB-DL", 4096);
    let release_fetch = Arc::new(AtomicBool::new(false));
    let fetch_entered = Arc::new(AtomicBool::new(false));
    let fetch_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let rel_c = Arc::clone(&release_fetch);
    let ent_c = Arc::clone(&fetch_entered);
    let cnt_c = Arc::clone(&fetch_count);
    let bytes_c = bytes.clone();
    let srv_t = FakeServer::start(move |_req, stream| {
        let idx = cnt_c.fetch_add(1, Ordering::SeqCst);
        ent_c.store(true, Ordering::SeqCst);
        if idx == 0 {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !rel_c.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            // First request belongs to the simulated crashed process: close socket so it never reaches downloader.
            return;
        }
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-bittorrent\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes_c.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.write_all(&bytes_c);
    });
    let (tx, tx_st) = start_droppable_tx(expected_hash.clone());
    let tx_url = format!("{}/transmission/rpc", tx.url());

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let data_dir = dir.path().join("data");
    let dl_mem = Arc::new(RecordingDownloader::new(dir.path().join("stage")));
    let policy = net_guard::TargetPolicy::production().with_test_loopback_socket(srv_t.addr());

    let store1 = Arc::new(api::Store::open(&data_dir).unwrap());
    let state1 = api::ApiState::new_arc(
        store1,
        TOKEN.into(),
        indexer::RegistrySnapshot::builtin().unwrap(),
        Arc::new(NoopFetcher),
        dl_mem.clone(),
    )
    .unwrap()
    .with_plugin_http_policy_override(policy.clone());
    let site_id = SiteId::new();
    let dl_id = DownloaderId::new();
    let sub_id = seed_tv_subscribe_for_test(
        state1.store().as_ref(),
        site_id,
        dl_id,
        "IntentShow",
        &tx_url,
    );
    let enc = format!("{}/intent.torrent", srv_t.url());

    // 1. Start submit request that blocks while fetching torrent bytes (operation stays in Intent!).
    let env1 = HttpEnv {
        _dir: tempfile::tempdir_in("/tmp").unwrap(),
        app: api::router(state1.clone()),
        state: state1.clone(),
        member_token: String::new(),
    };
    let req_body = json!({
        "subscribe_id": sub_id.to_string(),
        "downloader_id": dl_id.to_string(),
        "site_id": site_id.to_string(),
        "title": "IntentShow.S01E01.1080p.WEB-DL",
        "download_url": enc,
        "size_bytes": 4096
    });
    let enc_c = enc.clone();
    let body_c = req_body.clone();
    let first_task = tokio::spawn(async move {
        let _ = env1
            .send(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &[("Idempotency-Key", "r12-item3-intent")],
                Some(body_c),
            ))
            .await;
    });

    // Wait until fetch entered and Intent is persisted in SQLite.
    let wait_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        if fetch_entered.load(Ordering::SeqCst) {
            let found = state1
                .store()
                .list_unresolved_download_operations(None, Some(10))
                .unwrap()
                .items
                .into_iter()
                .any(|o| o.enclosure == enc_c && o.state == DownloadOperationState::Intent);
            if found {
                break;
            }
        }
        assert!(
            std::time::Instant::now() < wait_deadline,
            "timed out waiting for Intent to appear in SQLite"
        );
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }

    // 2. Abort in-flight request + drop API state (simulating process crash before torrent-add).
    first_task.abort();
    // Also seed an unconfirmed pending row owned by that Intent (as /search/admit does) to verify reclamation!
    let intent_op = state1
        .store()
        .list_unresolved_download_operations(None, Some(10))
        .unwrap()
        .items
        .into_iter()
        .find(|o| o.enclosure == enc && o.state == DownloadOperationState::Intent)
        .unwrap();
    state1
        .store()
        .with_writer(store::Db::Subscribe, |conn| {
            conn.execute(
                "INSERT OR REPLACE INTO pending_downloads (
                    subscribe_id, enclosure, title, score, torrent_json, submitted_at, state, operation_id
                 ) VALUES (?1, ?2, 'IntentShow.S01E01', 10, '{}', 0, 'active', ?3)",
                rusqlite::params![sub_id.to_string(), enc, intent_op.operation_id],
            )?;
            Ok(())
        })
        .unwrap();
    drop(state1);
    assert!(tx_st.lock().unwrap().torrents.is_empty());

    // Copy the crashed data_dir snapshot BEFORE unblocking the stalled fetch thread so the
    // old process's blocking thread cannot mutate the restarted process's SQLite files.
    let restarted_dir = tempfile::tempdir_in("/tmp").unwrap();
    let restarted_data = restarted_dir.path().join("data");
    std::fs::create_dir_all(&restarted_data).unwrap();
    for entry in std::fs::read_dir(&data_dir).unwrap() {
        let entry = entry.unwrap();
        let dst = restarted_data.join(entry.file_name());
        if entry.path().is_file() {
            let _ = std::fs::copy(entry.path(), dst);
        }
    }

    // 3. Unblock torrent server and restart API on the crashed snapshot!
    release_fetch.store(true, Ordering::SeqCst);
    let store2 = Arc::new(api::Store::open(&restarted_data).unwrap());
    let state2 = api::ApiState::new_arc(
        store2,
        TOKEN.into(),
        indexer::RegistrySnapshot::builtin().unwrap(),
        Arc::new(NoopFetcher),
        dl_mem,
    )
    .unwrap()
    .with_plugin_http_policy_override(policy);
    let env2 = HttpEnv {
        _dir: tempfile::tempdir_in("/tmp").unwrap(),
        app: api::router(state2.clone()),
        state: state2,
        member_token: String::new(),
    };

    // Orphaned Intent and its unconfirmed pending row MUST have been reclaimed BEFORE request admission!
    let old_op_after = env2
        .state
        .store()
        .get_download_operation(&intent_op.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        old_op_after.state,
        DownloadOperationState::Failed,
        "startup must reclaim orphaned Intent to Failed before serving: {old_op_after:?}"
    );
    assert!(
        read_pending_row(env2.state.store().as_ref(), sub_id, &enc).is_none(),
        "startup must reclaim orphaned Intent's unconfirmed pending row"
    );

    // 4. Resend the exact same request with the ORIGINAL idempotency key -> real delivery!
    let (st_retry, _, b_retry) = env2
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r12-item3-intent")],
            Some(req_body),
        ))
        .await;
    assert_ok(st_retry, &b_retry, StatusCode::OK);
    assert_eq!(
        tx_st.lock().unwrap().torrents.len(),
        1,
        "original idempotency key must produce exactly one real remote task"
    );
    let p_final = read_pending_row(env2.state.store().as_ref(), sub_id, &enc)
        .expect("pending row must be confirmed");
    assert!(p_final.0 > 0, "submitted_at must be positive: {p_final:?}");
    assert_eq!(p_final.1.as_deref(), Some(expected_hash.as_str()));
}
