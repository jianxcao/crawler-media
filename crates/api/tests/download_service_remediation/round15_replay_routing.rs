use std::io::Write;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use domain::{DownloaderId, SiteId};
use downloader::PathMap;
use serde_json::json;

use super::lifecycle::FakeServer;
use super::plugin_http_support::{HttpEnv, TOKEN, assert_ok, req_json};
use super::round14_pending_lifecycle::{
    BarrierTxState, open_env_on_dir, seed_r14_sub, snapshot_sqlite_dir, start_barrier_tx,
};
use super::support::*;

fn start_static_torrent_server(bytes: Vec<u8>) -> FakeServer {
    FakeServer::start(move |_req, stream| {
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-bittorrent\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.write_all(&bytes);
    })
}

fn save_tx_downloader(
    store: &api::Store,
    id: DownloaderId,
    name: &str,
    url: &str,
    is_default: bool,
    path_maps: Vec<PathMap>,
) {
    let row = store::DownloaderRow {
        id,
        name: name.into(),
        kind: "transmission".into(),
        url: url.into(),
        username: None,
        password: None,
        api_key: None,
        is_default,
        enabled: true,
        category: None,
        path_maps,
    };
    if store.get_downloader(id).unwrap().is_some() {
        store.save_downloader(&row).unwrap();
    } else {
        store.insert_downloader(&row).unwrap();
    }
    if is_default {
        assert!(store.set_default_downloader(id).unwrap());
    }
}

async fn set_default_via_http(env: &HttpEnv, id: DownloaderId) {
    let (st, _, b) = env
        .send(req_json(
            "PATCH",
            &format!("/api/v1/downloaders/{id}"),
            Some(TOKEN),
            &[],
            Some(json!({ "is_default": true })),
        ))
        .await;
    assert_ok(st, &b, StatusCode::OK);
}

fn clear_site_downloader(store: &api::Store, site_id: SiteId) {
    let mut site = store.get_site(site_id).unwrap().unwrap();
    site.downloader_id = None;
    store
        .save_site(&site, store::ManualCredentialWrite::Unchanged)
        .unwrap();
}

struct DualDownloaderFixture {
    dir: tempfile::TempDir,
    data_dir: std::path::PathBuf,
    policy: net_guard::TargetPolicy,
    _srv_t: FakeServer,
    _tx_a: FakeServer,
    _tx_b: FakeServer,
    env: HttpEnv,
    tx_a_state: Arc<Mutex<BarrierTxState>>,
    tx_b_state: Arc<Mutex<BarrierTxState>>,
    site_id: SiteId,
    dl_a: DownloaderId,
    dl_b: DownloaderId,
    sub_id: domain::SubscribeId,
    enc: String,
    expected_hash: String,
}

fn setup_dual_downloader_fixture(tag: &str) -> DualDownloaderFixture {
    let (bytes, hash) = minimal_torrent_bytes("CrashShow.S01E01.1080p.WEB-DL", 4096);
    let srv_t = start_static_torrent_server(bytes);
    let (tx_a, tx_a_state) = start_barrier_tx(hash.clone(), false, false);
    let (tx_b, tx_b_state) = start_barrier_tx(hash.clone(), false, false);
    let tx_a_url = format!("{}/transmission/rpc", tx_a.url());
    let tx_b_url = format!("{}/transmission/rpc", tx_b.url());
    let policy = net_guard::TargetPolicy::production().with_test_loopback_socket(srv_t.addr());
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let data_dir = dir.path().join("data");
    let store = Arc::new(api::Store::open(&data_dir).unwrap());
    let dynamic_dl = Arc::new(api::DynamicDownloader::new(
        store.clone(),
        api::DownloaderEnv::default(),
        dir.path(),
    ));
    let state = api::ApiState::new_arc(
        store,
        TOKEN.into(),
        indexer::RegistrySnapshot::builtin().unwrap(),
        Arc::new(NoopFetcher),
        dynamic_dl,
    )
    .unwrap()
    .with_plugin_http_policy_override(policy.clone());
    let app = api::router(state.clone());
    let (site_id, dl_a, dl_b) = (SiteId::new(), DownloaderId::new(), DownloaderId::new());
    let sub_id = seed_r14_sub(state.store().as_ref(), site_id, dl_a, &tx_a_url);
    save_tx_downloader(
        state.store().as_ref(),
        dl_a,
        "tx-a",
        &tx_a_url,
        false,
        vec![PathMap::new("/dl-a", "/host")],
    );
    save_tx_downloader(
        state.store().as_ref(),
        dl_b,
        "tx-b",
        &tx_b_url,
        false,
        vec![PathMap::new("/dl-b", "/host")],
    );
    let enc = format!("{}/r15-route-{tag}.torrent", srv_t.url());
    let env = HttpEnv {
        _dir: tempfile::tempdir_in("/tmp").unwrap(),
        app,
        state,
        member_token: String::new(),
    };
    DualDownloaderFixture {
        dir,
        data_dir,
        policy,
        _srv_t: srv_t,
        _tx_a: tx_a,
        _tx_b: tx_b,
        env,
        tx_a_state,
        tx_b_state,
        site_id,
        dl_a,
        dl_b,
        sub_id,
        enc,
        expected_hash: hash,
    }
}

async fn assert_subscribe_routing_change_replay() {
    let f = setup_dual_downloader_fixture("sub-route");
    let body = json!({
        "subscribe_id": f.sub_id.to_string(),
        "site_id": f.site_id.to_string(),
        "title": "CrashShow.S01E01.1080p.WEB-DL",
        "download_url": f.enc,
        "size_bytes": 4096
    });
    let (st1, _, b1) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r15-route-sub")],
            Some(body.clone()),
        ))
        .await;
    assert_ok(st1, &b1, StatusCode::OK);
    assert_eq!(f.tx_a_state.lock().unwrap().torrents.len(), 1);
    assert_eq!(f.tx_b_state.lock().unwrap().torrents.len(), 0);

    // Reroute subscribe from A to B.
    let mut sub = f
        .env
        .state
        .store()
        .get_subscribe(f.sub_id)
        .unwrap()
        .unwrap();
    sub.downloader_id = Some(f.dl_b);
    f.env.state.store().update_subscribe(&sub).unwrap();

    // Replay identical request omitting downloader_id -> must return 200 and point to A.
    let (st2, _, b2) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r15-route-sub")],
            Some(body.clone()),
        ))
        .await;
    assert_ok(st2, &b2, StatusCode::OK);
    assert_eq!(f.tx_a_state.lock().unwrap().torrents.len(), 1);
    assert_eq!(f.tx_b_state.lock().unwrap().torrents.len(), 0);
    let pending = f.env.state.store().load_pending(f.sub_id).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].1.downloader_id, Some(f.dl_a));

    // Negative control: reusing omitted-downloader key with explicit A must conflict (400).
    let mut explicit_a = body;
    explicit_a["downloader_id"] = json!(f.dl_a.to_string());
    let (st_conf, _, b_conf) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r15-route-sub")],
            Some(explicit_a),
        ))
        .await;
    assert_eq!(st_conf, StatusCode::BAD_REQUEST, "{b_conf}");
}

async fn assert_default_downloader_change_replay() {
    let f = setup_dual_downloader_fixture("default-change");
    clear_site_downloader(f.env.state.store().as_ref(), f.site_id);
    set_default_via_http(&f.env, f.dl_a).await;
    let mut sub = f
        .env
        .state
        .store()
        .get_subscribe(f.sub_id)
        .unwrap()
        .unwrap();
    sub.downloader_id = None;
    f.env.state.store().update_subscribe(&sub).unwrap();

    let body = json!({
        "subscribe_id": f.sub_id.to_string(),
        "site_id": f.site_id.to_string(),
        "title": "CrashShow.S01E01.1080p.WEB-DL",
        "download_url": f.enc,
        "size_bytes": 4096
    });
    let (st1, _, b1) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r15-route-default")],
            Some(body.clone()),
        ))
        .await;
    assert_ok(st1, &b1, StatusCode::OK);
    assert_eq!(f.tx_a_state.lock().unwrap().torrents.len(), 1);
    assert_eq!(f.tx_b_state.lock().unwrap().torrents.len(), 0);

    set_default_via_http(&f.env, f.dl_b).await;
    let (st2, _, b2) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r15-route-default")],
            Some(body),
        ))
        .await;
    assert_ok(st2, &b2, StatusCode::OK);
    assert_eq!(f.tx_a_state.lock().unwrap().torrents.len(), 1);
    assert_eq!(f.tx_b_state.lock().unwrap().torrents.len(), 0);
}

async fn assert_auto_route_and_explicit_conflict_replay() {
    let f = setup_dual_downloader_fixture("auto-and-explicit");
    clear_site_downloader(f.env.state.store().as_ref(), f.site_id);
    set_default_via_http(&f.env, f.dl_a).await;
    let body_auto = json!({
        "site_id": f.site_id.to_string(),
        "title": "CrashShow.S01E01.1080p.WEB-DL",
        "download_url": f.enc,
        "save_path": "/host/shows",
        "auto_route": true,
        "size_bytes": 4096
    });
    let (st_a1, _, b_a1) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r15-route-auto")],
            Some(body_auto.clone()),
        ))
        .await;
    assert_ok(st_a1, &b_a1, StatusCode::OK);
    assert_eq!(f.tx_a_state.lock().unwrap().torrents.len(), 1);
    assert_eq!(f.tx_b_state.lock().unwrap().torrents.len(), 0);

    // Switch default downloader from A (/dl-a) to B (/dl-b) so remapped save_path changes.
    set_default_via_http(&f.env, f.dl_b).await;
    let (st_a2, _, b_a2) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r15-route-auto")],
            Some(body_auto.clone()),
        ))
        .await;
    assert_ok(st_a2, &b_a2, StatusCode::OK);
    assert_eq!(f.tx_a_state.lock().unwrap().torrents.len(), 1);
    assert_eq!(f.tx_b_state.lock().unwrap().torrents.len(), 0);

    // Negative control: same key with auto_route=false must conflict (400).
    let mut diff_mode = body_auto;
    diff_mode["auto_route"] = json!(false);
    let (st_mode, _, b_mode) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r15-route-auto")],
            Some(diff_mode),
        ))
        .await;
    assert_eq!(st_mode, StatusCode::BAD_REQUEST, "{b_mode}");

    // Negative control: explicit A vs explicit B on the same key must conflict (400).
    let body_exp_a = json!({
        "downloader_id": f.dl_a.to_string(),
        "site_id": f.site_id.to_string(),
        "title": "CrashShow.S01E01.1080p.WEB-DL",
        "download_url": f.enc,
        "size_bytes": 4096
    });
    let (st_ea, _, b_ea) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r15-explicit-ab")],
            Some(body_exp_a.clone()),
        ))
        .await;
    assert_ok(st_ea, &b_ea, StatusCode::OK);
    let mut body_exp_b = body_exp_a;
    body_exp_b["downloader_id"] = json!(f.dl_b.to_string());
    let (st_eb, _, b_eb) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r15-explicit-ab")],
            Some(body_exp_b),
        ))
        .await;
    assert_eq!(st_eb, StatusCode::BAD_REQUEST, "{b_eb}");
    assert_eq!(f.tx_b_state.lock().unwrap().torrents.len(), 0);
}

#[tokio::test]
async fn manual_replay_survives_routing_change() {
    assert_subscribe_routing_change_replay().await;
    assert_default_downloader_change_replay().await;
    assert_auto_route_and_explicit_conflict_replay().await;
}

fn submit_body(
    f: &DualDownloaderFixture,
    dl_id: Option<DownloaderId>,
    force: bool,
) -> serde_json::Value {
    let mut body = json!({
        "subscribe_id": f.sub_id.to_string(),
        "site_id": f.site_id.to_string(),
        "title": "CrashShow.S01E01.1080p.WEB-DL",
        "download_url": f.enc,
        "size_bytes": 4096,
        "force": force
    });
    if let Some(id) = dl_id {
        body["downloader_id"] = json!(id.to_string());
    }
    body
}

async fn assert_force_switch_success_and_reject_controls() {
    let f = setup_dual_downloader_fixture("r16-switch");
    let (st1, _, b1) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r16-a-first")],
            Some(submit_body(&f, Some(f.dl_a), false)),
        ))
        .await;
    assert_ok(st1, &b1, StatusCode::OK);
    assert_eq!(f.tx_a_state.lock().unwrap().torrents.len(), 1);
    assert_eq!(f.tx_b_state.lock().unwrap().torrents.len(), 0);

    // Control 1: B rejects as existing_foreign -> pending remains owned by A.
    {
        let mut g = f.tx_b_state.lock().unwrap();
        g.torrents = vec![(900, f.expected_hash.clone(), Vec::new())];
        g.next_id = 901;
    }
    let (st_rej, _, b_rej) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r16-b-foreign")],
            Some(submit_body(&f, Some(f.dl_b), true)),
        ))
        .await;
    assert_eq!(st_rej, StatusCode::BAD_REQUEST, "{b_rej}");
    let pending_after_rej = f.env.state.store().load_pending(f.sub_id).unwrap();
    assert_eq!(pending_after_rej.len(), 1);
    assert_eq!(pending_after_rej[0].1.downloader_id, Some(f.dl_a));
    assert!(pending_after_rej[0].1.submitted_at.is_some());

    // Main case: B accepts cleanly -> single confirmed active row switches to B.
    f.tx_b_state.lock().unwrap().torrents.clear();
    let (st2, _, b2) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r16-b-accept")],
            Some(submit_body(&f, Some(f.dl_b), true)),
        ))
        .await;
    assert_ok(st2, &b2, StatusCode::OK);
    assert_eq!(f.tx_a_state.lock().unwrap().torrents.len(), 1);
    assert_eq!(f.tx_b_state.lock().unwrap().torrents.len(), 1);
    let pending = f.env.state.store().load_pending(f.sub_id).unwrap();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].1.submitted_at.is_some());
    assert_eq!(
        pending[0].1.downloader_id,
        Some(f.dl_b),
        "force resubmit accepted by B must switch active pending downloader_id to B"
    );
}

async fn assert_force_switch_crash_reconcile_and_concurrent_import() {
    // Control 2: B accepts remotely, process crashes before reply -> reconcile switches to B.
    let f = setup_dual_downloader_fixture("r16-crash-import");
    let (st1, _, b1) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r16-a-base")],
            Some(submit_body(&f, Some(f.dl_a), false)),
        ))
        .await;
    assert_ok(st1, &b1, StatusCode::OK);

    {
        let mut g = f.tx_b_state.lock().unwrap();
        g.pause_after_add = true;
        g.drop_before_add = false;
        g.add_entered.store(false, Ordering::SeqCst);
        g.release_add.store(false, Ordering::SeqCst);
    }
    let app_b = f.env.app.clone();
    let body_b = submit_body(&f, Some(f.dl_b), true);
    let req_b = tokio::spawn(async move {
        tower::ServiceExt::oneshot(
            app_b,
            req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &[("Idempotency-Key", "r16-b-paused")],
                Some(body_b),
            ),
        )
        .await
        .unwrap()
        .status()
    });
    let entered = f.tx_b_state.lock().unwrap().add_entered.clone();
    let release = f.tx_b_state.lock().unwrap().release_add.clone();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !entered.load(Ordering::SeqCst) {
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(f.tx_a_state.lock().unwrap().torrents.len(), 1);
    assert_eq!(f.tx_b_state.lock().unwrap().torrents.len(), 1);

    // Snapshot while B is in Submitting (remote task already added on B).
    let snap_dir = f.dir.path().join("snap-b-accepted");
    snapshot_sqlite_dir(&f.data_dir, &snap_dir);

    // A imports before B's reply. Preserve A's terminal projection and
    // retain B's confirmed remote receipt even though B cannot reopen it.
    let store = f.env.state.store();
    let (_, a) = store
        .observe_pending(Some(f.sub_id))
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(a.pending.downloader_id, Some(f.dl_a));
    assert!(
        store
            .settle_observed_collection(f.sub_id, &a, false)
            .unwrap()
    );
    release.store(true, Ordering::SeqCst);
    assert_eq!(req_b.await.unwrap(), StatusCode::OK);
    let imported = store
        .pending_operation_owners(f.sub_id, "imported")
        .unwrap();
    assert_eq!(imported.get(&f.enc), Some(a.operation_id.as_ref().unwrap()));
    assert!(store.load_pending(f.sub_id).unwrap().is_empty());
    let b = store
        .find_download_ownership_by_hash(f.dl_b, &f.expected_hash)
        .unwrap();
    assert_eq!(b.len(), 1);
    assert_eq!(b[0].ownership_state, store::DownloadOwnershipState::Owned);
    let op_b = store
        .get_download_operation(&b[0].operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(op_b.state, store::DownloadOperationState::Submitted);

    // Recover snapshot: B accepted remotely -> reconcile must switch active pending to B.
    let (snap_state, _) = open_env_on_dir(&snap_dir, f.policy.clone());
    api::recover_plugin_startup_for_test(&snap_state).unwrap();
    let recovered = snap_state.store().load_pending(f.sub_id).unwrap();
    assert_eq!(recovered.len(), 1);
    assert!(recovered[0].1.submitted_at.is_some());
    assert_eq!(
        recovered[0].1.downloader_id,
        Some(f.dl_b),
        "restart reconciliation after B accepted must switch pending downloader_id to B"
    );
}

#[tokio::test]
async fn force_resubmit_switches_pending_to_accepting_downloader() {
    assert_force_switch_success_and_reject_controls().await;
    assert_force_switch_crash_reconcile_and_concurrent_import().await;
}

fn read_pending_row_meta(
    store: &api::Store,
    sub_id: domain::SubscribeId,
    enc: &str,
) -> Option<(String, i64, Option<String>, Option<String>)> {
    store
        .with_writer(store::Db::Subscribe, |conn| {
            use rusqlite::OptionalExtension;
            conn.query_row(
                "SELECT state, submitted_at, info_hash, operation_id FROM pending_downloads
                 WHERE subscribe_id = ?1 AND enclosure = ?2",
                rusqlite::params![sub_id.to_string(), enc],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(Into::into)
        })
        .unwrap()
}

async fn run_force_switch_rollback_case(initial_imported: bool) {
    let tag = if initial_imported {
        "r17-rb-imp"
    } else {
        "r17-rb-act"
    };
    let f = setup_dual_downloader_fixture(tag);
    let (st1, _, b1) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", &format!("{tag}-a"))],
            Some(submit_body(&f, Some(f.dl_a), false)),
        ))
        .await;
    assert_ok(st1, &b1, StatusCode::OK);
    if initial_imported {
        f.env
            .state
            .store()
            .mark_pending_imported(f.sub_id, std::slice::from_ref(&f.enc))
            .unwrap();
    }
    let orig_meta = read_pending_row_meta(f.env.state.store().as_ref(), f.sub_id, &f.enc).unwrap();
    let expected_state = if initial_imported {
        "imported"
    } else {
        "active"
    };
    assert_eq!(orig_meta.0, expected_state);

    {
        let mut g = f.tx_b_state.lock().unwrap();
        g.pause_after_add = true;
        g.drop_before_add = false;
        g.add_entered.store(false, Ordering::SeqCst);
        g.release_add.store(false, Ordering::SeqCst);
    }
    let app_b = f.env.app.clone();
    let body_b = submit_body(&f, Some(f.dl_b), true);
    let key_b = format!("{tag}-b");
    let key_b_req = key_b.clone();
    let req_b = tokio::spawn(async move {
        let resp = tower::ServiceExt::oneshot(
            app_b,
            req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &[("Idempotency-Key", key_b_req.as_str())],
                Some(body_b),
            ),
        )
        .await
        .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let val: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        (status, val)
    });
    let entered = f.tx_b_state.lock().unwrap().add_entered.clone();
    let release = f.tx_b_state.lock().unwrap().release_add.clone();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !entered.load(Ordering::SeqCst) {
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // Mutate subscribe downloader config while B is awaiting HTTP reply -> forces 409 rollback.
    let mut sub = f
        .env
        .state
        .store()
        .get_subscribe(f.sub_id)
        .unwrap()
        .unwrap();
    sub.downloader_id = Some(f.dl_b);
    f.env.state.store().update_subscribe(&sub).unwrap();
    release.store(true, Ordering::SeqCst);

    let (st_b, body_b_resp) = req_b.await.unwrap();
    assert_eq!(st_b, StatusCode::CONFLICT, "{body_b_resp}");
    assert_eq!(body_b_resp["error"]["code"], "subscription.changed");
    assert_eq!(f.tx_a_state.lock().unwrap().torrents.len(), 1);

    let restored = read_pending_row_meta(f.env.state.store().as_ref(), f.sub_id, &f.enc);
    assert_eq!(
        restored,
        Some(orig_meta.clone()),
        "rollback of force-switched B must restore previous {expected_state} row A"
    );
    if !initial_imported {
        let active = f.env.state.store().load_pending(f.sub_id).unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].1.downloader_id, Some(f.dl_a));
    } else {
        assert!(
            f.env
                .state
                .store()
                .load_pending(f.sub_id)
                .unwrap()
                .is_empty()
        );
    }

    // Idempotent repeat cleanup of rolled-back B must preserve A, and restart recovery keeps A.
    let ops = f
        .env
        .state
        .store()
        .list_download_operations(
            &store::DownloadOperationFilter {
                subscribe_id: Some(f.sub_id),
                ..Default::default()
            },
            None,
            Some(20),
        )
        .unwrap()
        .items;
    let op_b = ops
        .into_iter()
        .find(|o| o.idempotency_key == format!("manual-http:{key_b}"))
        .expect("rolled-back B op must exist");
    f.env
        .state
        .store()
        .delete_pending_for_operation(f.sub_id, &f.enc, &op_b.operation_id)
        .unwrap();
    assert_eq!(
        read_pending_row_meta(f.env.state.store().as_ref(), f.sub_id, &f.enc),
        Some(orig_meta.clone())
    );
    let snap_dir = f.dir.path().join(format!("snap-after-{tag}"));
    snapshot_sqlite_dir(&f.data_dir, &snap_dir);
    let (reopened, _) = open_env_on_dir(&snap_dir, f.policy.clone());
    api::recover_plugin_startup_for_test(&reopened).unwrap();
    assert_eq!(
        read_pending_row_meta(reopened.store().as_ref(), f.sub_id, &f.enc),
        Some(orig_meta)
    );
}

async fn assert_b_success_and_late_rollback_after_c() {
    let f = setup_dual_downloader_fixture("r17-late-c");
    let (st1, _, b1) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r17-c-a")],
            Some(submit_body(&f, Some(f.dl_a), false)),
        ))
        .await;
    assert_ok(st1, &b1, StatusCode::OK);
    let (st2, _, b2) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r17-c-b")],
            Some(submit_body(&f, Some(f.dl_b), true)),
        ))
        .await;
    assert_ok(st2, &b2, StatusCode::OK);
    let meta_b = read_pending_row_meta(f.env.state.store().as_ref(), f.sub_id, &f.enc).unwrap();
    let op_b = meta_b.3.clone().unwrap();

    // C supersedes B (back onto A with fresh force resubmit).
    f.tx_a_state.lock().unwrap().torrents.clear();
    let (st3, _, b3) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r17-c-c")],
            Some(submit_body(&f, Some(f.dl_a), true)),
        ))
        .await;
    assert_ok(st3, &b3, StatusCode::OK);
    let meta_c = read_pending_row_meta(f.env.state.store().as_ref(), f.sub_id, &f.enc).unwrap();
    assert_ne!(meta_c.3, meta_b.3);

    // Late rollback call for B must NOT touch C.
    f.env
        .state
        .store()
        .delete_pending_for_operation(f.sub_id, &f.enc, &op_b)
        .unwrap();
    assert_eq!(
        read_pending_row_meta(f.env.state.store().as_ref(), f.sub_id, &f.enc),
        Some(meta_c)
    );
}

#[tokio::test]
async fn force_switch_rollback_restores_previous_pending() {
    run_force_switch_rollback_case(false).await;
    run_force_switch_rollback_case(true).await;
    assert_b_success_and_late_rollback_after_c().await;
}
