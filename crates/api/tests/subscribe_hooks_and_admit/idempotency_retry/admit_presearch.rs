use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use api::{ApiState, Store, router};
use axum::http::StatusCode;
use downloader::MemoryDownloader;
use indexer::RegistrySnapshot;
use serde_json::json;

#[path = "admit_restart_fixture.rs"]
mod restart_fixture;

use super::super::plugin_http_support::{HttpEnv, TOKEN, assert_err, assert_ok, req_json};
use super::super::support::{
    StubTorrentServer, minimal_torrent_bytes, nexus_row, seed_site_and_subscribe,
};

struct SwitchableFetcher(Arc<Mutex<String>>);

impl indexer::Fetcher for SwitchableFetcher {
    fn fetch(&self, _req: &indexer::FetchRequest) -> Result<String, indexer::IndexerError> {
        Ok(self.0.lock().unwrap().clone())
    }
}

fn open_switchable_admit_env(
    dir: &std::path::Path,
    fetcher: Arc<SwitchableFetcher>,
    dl: Arc<MemoryDownloader>,
    policy: net_guard::TargetPolicy,
) -> HttpEnv {
    let store = Arc::new(Store::open(dir.join("data")).unwrap());
    let state = ApiState::new_arc(
        store,
        TOKEN.into(),
        RegistrySnapshot::builtin().unwrap(),
        fetcher,
        dl,
    )
    .unwrap()
    .with_plugin_http_policy_override(policy);
    let app = router(state.clone());
    HttpEnv {
        _dir: tempfile::tempdir_in("/tmp").unwrap(),
        app,
        state,
        member_token: String::new(),
    }
}

#[tokio::test]
async fn admit_replay_succeeds_when_search_empties_or_site_disabled() {
    let title = "The.Matrix.1999.1080p.BluRay.x264";
    let srv = StubTorrentServer::start(minimal_torrent_bytes(title, 4096));
    let url = srv.url("admit-r16.torrent");
    let payload = Arc::new(Mutex::new(nexus_row(title, &url)));
    let dl = Arc::new(MemoryDownloader::new(
        tempfile::tempdir_in("/tmp").unwrap().keep(),
    ));
    let policy = net_guard::TargetPolicy::production().with_test_loopback_socket(srv.addr);
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let env = open_switchable_admit_env(
        dir.path(),
        Arc::new(SwitchableFetcher(Arc::clone(&payload))),
        Arc::clone(&dl),
        policy.clone(),
    );
    let (site_id, sub_id) = seed_site_and_subscribe(&env, &srv.url("")).await;
    let key = [("idempotency-key", "r16-admit-before-search")];
    let body = json!({ "subscribe_id": sub_id.to_string(), "enclosure": url });

    let (st1, _, b1) = env
        .send(req_json(
            "POST",
            "/api/v1/search/admit",
            Some(TOKEN),
            &key,
            Some(body.clone()),
        ))
        .await;
    let first = assert_ok(st1, &b1, StatusCode::OK);
    assert_eq!(dl.submitted().len(), 1);

    // 1. Search page empties -> same key returns original receipt; new key gets torrent.missing.
    *payload.lock().unwrap() = "<table></table>".into();
    let (st2, _, b2) = env
        .send(req_json(
            "POST",
            "/api/v1/search/admit",
            Some(TOKEN),
            &key,
            Some(body.clone()),
        ))
        .await;
    assert_eq!(assert_ok(st2, &b2, StatusCode::OK), first);
    assert_eq!(dl.submitted().len(), 1);
    let (st_new, _, b_new) = env
        .send(req_json(
            "POST",
            "/api/v1/search/admit",
            Some(TOKEN),
            &[("idempotency-key", "r16-admit-new-key")],
            Some(body.clone()),
        ))
        .await;
    assert_err(st_new, &b_new, StatusCode::BAD_REQUEST, "torrent.missing");

    // 2. Site disabled -> same key still replays original receipt.
    let mut site = env.state.store().get_site(site_id).unwrap().unwrap();
    site.enabled = false;
    env.state
        .store()
        .save_site(&site, store::ManualCredentialWrite::Unchanged)
        .unwrap();
    let (st3, _, b3) = env
        .send(req_json(
            "POST",
            "/api/v1/search/admit",
            Some(TOKEN),
            &key,
            Some(body.clone()),
        ))
        .await;
    assert_eq!(assert_ok(st3, &b3, StatusCode::OK), first);

    // 3. Re-enable site with higher filter score -> replay still returns first receipt score.
    site.enabled = true;
    env.state
        .store()
        .save_site(&site, store::ManualCredentialWrite::Unchanged)
        .unwrap();
    *payload.lock().unwrap() = nexus_row(title, &url);
    let sub = env.state.store().get_subscribe(sub_id).unwrap().unwrap();
    let mut filter = env
        .state
        .store()
        .get_filter(sub.filter_id)
        .unwrap()
        .unwrap();
    filter.atoms[0].priority = 999;
    env.state.store().save_filter(&filter).unwrap();
    let (st4, _, b4) = env
        .send(req_json(
            "POST",
            "/api/v1/search/admit",
            Some(TOKEN),
            &key,
            Some(body.clone()),
        ))
        .await;
    assert_eq!(assert_ok(st4, &b4, StatusCode::OK), first);

    // 4. Negative controls: same key with changed release override or enclosure must conflict.
    let mut diff_rel = body.clone();
    diff_rel["release"] = json!({ "resolution": "2160p" });
    let (st_rel, _, b_rel) = env
        .send(req_json(
            "POST",
            "/api/v1/search/admit",
            Some(TOKEN),
            &key,
            Some(diff_rel),
        ))
        .await;
    assert_err(st_rel, &b_rel, StatusCode::BAD_REQUEST, "subscribe.invalid");
    let diff_enc =
        json!({ "subscribe_id": sub_id.to_string(), "enclosure": srv.url("other.torrent") });
    let (st_enc, _, b_enc) = env
        .send(req_json(
            "POST",
            "/api/v1/search/admit",
            Some(TOKEN),
            &key,
            Some(diff_enc),
        ))
        .await;
    assert_err(st_enc, &b_enc, StatusCode::BAD_REQUEST, "subscribe.invalid");

    // 5. Process restart with empty search -> replay still returns first receipt.
    drop(env);
    *payload.lock().unwrap() = "<table></table>".into();
    let restarted = open_switchable_admit_env(
        dir.path(),
        Arc::new(SwitchableFetcher(Arc::clone(&payload))),
        Arc::clone(&dl),
        policy,
    );
    let (st5, _, b5) = restarted
        .send(req_json(
            "POST",
            "/api/v1/search/admit",
            Some(TOKEN),
            &key,
            Some(body),
        ))
        .await;
    assert_eq!(assert_ok(st5, &b5, StatusCode::OK), first);
    assert_eq!(dl.submitted().len(), 1);
}

#[tokio::test]
async fn admit_replay_backfill_preserves_original_submitted_at_and_controls() {
    let title = "The.Matrix.1999.1080p.BluRay.x264";
    let srv = StubTorrentServer::start(minimal_torrent_bytes(title, 4096));
    let url = srv.url("admit-r17-ts.torrent");
    let payload = Arc::new(Mutex::new(nexus_row(title, &url)));
    let dl = Arc::new(MemoryDownloader::new(
        tempfile::tempdir_in("/tmp").unwrap().keep(),
    ));
    let policy = net_guard::TargetPolicy::production().with_test_loopback_socket(srv.addr);
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let env = open_switchable_admit_env(
        dir.path(),
        Arc::new(SwitchableFetcher(Arc::clone(&payload))),
        Arc::clone(&dl),
        policy,
    );
    let (_site_id, sub_id) = seed_site_and_subscribe(&env, &srv.url("")).await;
    let key = [("idempotency-key", "r17-admit-preserve-ts")];
    let body = json!({ "subscribe_id": sub_id.to_string(), "enclosure": url });

    // 1) Initial admit succeeds and records original submitted_at.
    let (st1, _, b1) = env
        .send(req_json(
            "POST",
            "/api/v1/search/admit",
            Some(TOKEN),
            &key,
            Some(body.clone()),
        ))
        .await;
    let first = assert_ok(st1, &b1, StatusCode::OK);
    assert_eq!(dl.submitted().len(), 1);
    let before = env
        .state
        .store()
        .load_pending(sub_id)
        .unwrap()
        .into_iter()
        .find(|(_, p)| p.torrent.enclosure == url)
        .expect("initial admit must persist pending row")
        .1
        .submitted_at
        .expect("initial admit pending must have submitted_at");

    // 2) Delete pending row, cross a second boundary, and replay -> must keep original submitted_at!
    env.state.store().delete_pending(sub_id, &url).unwrap();
    assert!(env.state.store().load_pending(sub_id).unwrap().is_empty());
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

    let (st2, _, b2) = env
        .send(req_json(
            "POST",
            "/api/v1/search/admit",
            Some(TOKEN),
            &key,
            Some(body.clone()),
        ))
        .await;
    assert_eq!(assert_ok(st2, &b2, StatusCode::OK), first);
    assert_eq!(dl.submitted().len(), 1);
    let after = env
        .state
        .store()
        .load_pending(sub_id)
        .unwrap()
        .into_iter()
        .find(|(_, p)| p.torrent.enclosure == url)
        .expect("replay must backfill missing pending row")
        .1
        .submitted_at;
    assert_eq!(
        after,
        Some(before),
        "replayed admit backfill must preserve original submitted_at instead of using unix_now()"
    );

    // 3) Control A: active row already exists -> replay preserves it unchanged.
    let (st3, _, b3) = env
        .send(req_json(
            "POST",
            "/api/v1/search/admit",
            Some(TOKEN),
            &key,
            Some(body.clone()),
        ))
        .await;
    assert_eq!(assert_ok(st3, &b3, StatusCode::OK), first);
    let active_after = env.state.store().load_pending(sub_id).unwrap();
    assert_eq!(active_after.len(), 1);
    assert_eq!(active_after[0].1.submitted_at, Some(before));

    // 4) Control B: original row already imported -> replay preserves imported state.
    env.state
        .store()
        .mark_pending_imported(sub_id, std::slice::from_ref(&url))
        .unwrap();
    assert!(env.state.store().load_pending(sub_id).unwrap().is_empty());
    let (st4, _, b4) = env
        .send(req_json(
            "POST",
            "/api/v1/search/admit",
            Some(TOKEN),
            &key,
            Some(body.clone()),
        ))
        .await;
    assert_eq!(assert_ok(st4, &b4, StatusCode::OK), first);
    assert!(env.state.store().load_pending(sub_id).unwrap().is_empty());
    assert_eq!(dl.submitted().len(), 1);

    // 5) Control C: operation still Unknown -> replay backfills zero timestamp (None) and stays 0 on repeat.
    let sub = env.state.store().get_subscribe(sub_id).unwrap().unwrap();
    let ops = env
        .state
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
    let confirmed_op = ops
        .iter()
        .find(|o| o.idempotency_key == "admit-http:r17-admit-preserve-ts")
        .unwrap();
    let receipt_json = confirmed_op.admit_receipt_json.clone().unwrap();
    env.state
        .store()
        .with_writer(store::Db::Subscribe, |conn| {
            conn.execute(
                "UPDATE download_operations
                 SET state = 'unknown', submitted_at = NULL
                 WHERE operation_id = ?1",
                rusqlite::params![confirmed_op.operation_id],
            )?;
            conn.execute(
                "DELETE FROM pending_downloads WHERE subscribe_id = ?1 AND enclosure = ?2",
                rusqlite::params![sub_id.to_string(), url],
            )?;
            Ok(())
        })
        .unwrap();
    assert_eq!(sub.id, sub_id);
    assert!(!receipt_json.is_empty());
    for _ in 0..2 {
        let (st_u, _, b_u) = env
            .send(req_json(
                "POST",
                "/api/v1/search/admit",
                Some(TOKEN),
                &key,
                Some(body.clone()),
            ))
            .await;
        assert_eq!(assert_ok(st_u, &b_u, StatusCode::OK), first);
        let rows = env.state.store().load_pending(sub_id).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1.submitted_at, None);
    }

    // 6) Control D: confirmed Submitted op missing persisted submitted_at -> returns 500 error.
    env.state
        .store()
        .with_writer(store::Db::Subscribe, |conn| {
            conn.execute(
                "UPDATE download_operations
                 SET state = 'submitted', submitted_at = NULL
                 WHERE operation_id = ?1",
                rusqlite::params![confirmed_op.operation_id],
            )?;
            conn.execute(
                "DELETE FROM pending_downloads WHERE subscribe_id = ?1 AND enclosure = ?2",
                rusqlite::params![sub_id.to_string(), url],
            )?;
            Ok(())
        })
        .unwrap();
    let (st_bad, _, _b_bad) = env
        .send(req_json(
            "POST",
            "/api/v1/search/admit",
            Some(TOKEN),
            &key,
            Some(body),
        ))
        .await;
    assert_eq!(st_bad, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(env.state.store().load_pending(sub_id).unwrap().is_empty());
}

#[tokio::test]
async fn readmitting_rejected_enclosure_recovers_new_hash_after_restart() {
    use restart_fixture::*;

    let title = "The.Matrix.1999.1080p.BluRay.x264";
    let torrent_bytes = minimal_torrent_bytes(title, 4096);
    let hash_b = downloader::torrent_info_hash(&torrent_bytes).unwrap();
    let hash_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    assert_ne!(hash_a, hash_b);

    let srv = StubTorrentServer::start(torrent_bytes);
    let url = srv.url("admit-r19-rej.torrent");
    let payload = Arc::new(Mutex::new(nexus_row(title, &url)));
    let fetcher = Arc::new(SwitchableFetcher(Arc::clone(&payload)));
    let (tx, tx_state) = start_admit_tx(hash_b.clone(), true);
    let policy = net_guard::TargetPolicy::production().with_test_loopback_socket(srv.addr);
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let data_dir = dir.path().join("data");
    let env = open_admit_env_on_dir(&data_dir, Arc::clone(&fetcher), policy.clone());
    let (_site_id, sub_id) = seed_site_and_subscribe(&env, &srv.url("")).await;
    let dl_id = bind_sub_to_tx(env.state.store().as_ref(), sub_id, &tx.url());
    seed_rejected_pending_row(
        env.state.store().as_ref(),
        sub_id,
        dl_id,
        &url,
        title,
        "op-a-rejected",
        hash_a,
    );

    // 1) Re-admit rejected enclosure with pause after downloader accepts B -> snapshot -> restart recovery.
    let key_b = "r19-admit-b";
    let body = json!({ "subscribe_id": sub_id.to_string(), "enclosure": url });
    let app_b = env.app.clone();
    let body_b = body.clone();
    let req_b = tokio::spawn(async move {
        let resp = tower::ServiceExt::oneshot(
            app_b,
            req_json(
                "POST",
                "/api/v1/search/admit",
                Some(TOKEN),
                &[("idempotency-key", key_b)],
                Some(body_b),
            ),
        )
        .await
        .unwrap();
        let status = resp.status();
        let body = String::from_utf8_lossy(
            &axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .into_owned();
        (status, body)
    });
    let entered = tx_state.lock().unwrap().add_entered.clone();
    let release = tx_state.lock().unwrap().release_add.clone();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !entered.load(Ordering::SeqCst) {
        if req_b.is_finished() {
            let (st, txt) = req_b.await.unwrap();
            panic!("req_b finished before reaching downloader: {st} {txt}");
        }
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let snap_dir = dir.path().join("snap-restart");
    snapshot_sqlite_dir(&data_dir, &snap_dir);
    let snap_takeover_dir = dir.path().join("snap-takeover");
    snapshot_sqlite_dir(&data_dir, &snap_takeover_dir);
    release.store(true, Ordering::SeqCst);
    let (st_b, txt_b) = req_b.await.unwrap();
    assert_eq!(st_b, StatusCode::OK, "{txt_b}");

    // Reopen snapshot and run startup recovery -> B becomes Submitted, pending confirms with hash_b & op B.
    let snap_env = open_admit_env_on_dir(&snap_dir, Arc::clone(&fetcher), policy.clone());
    api::recover_plugin_startup_for_test(&snap_env.state).unwrap();
    let op_b = snap_env
        .state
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
        .items
        .into_iter()
        .find(|o| o.idempotency_key == format!("admit-http:{key_b}"))
        .expect("op B must exist");
    assert_eq!(op_b.state, store::DownloadOperationState::Submitted);
    assert!(op_b.submitted_at.is_some());
    let (st_row, ts_row, hash_row, op_row) =
        read_pending_meta(snap_env.state.store().as_ref(), sub_id, &url).unwrap();
    assert_eq!(st_row, "active");
    assert!(
        ts_row > 0,
        "recovered pending must have confirmed submitted_at"
    );
    assert_eq!(hash_row.as_deref(), Some(hash_b.as_str()));
    assert_eq!(op_row.as_deref(), Some(op_b.operation_id.as_str()));

    // Repeat startup recovery & HTTP idempotency replay stay idempotent with 1 remote task.
    api::recover_plugin_startup_for_test(&snap_env.state).unwrap();
    assert_eq!(
        read_pending_meta(snap_env.state.store().as_ref(), sub_id, &url),
        Some((st_row, ts_row, hash_row, op_row))
    );
    let (st_rep, _, b_rep) = snap_env
        .send(req_json(
            "POST",
            "/api/v1/search/admit",
            Some(TOKEN),
            &[("idempotency-key", key_b)],
            Some(body),
        ))
        .await;
    assert_ok(st_rep, &b_rep, StatusCode::OK);
    assert_eq!(tx_state.lock().unwrap().torrents.len(), 1);

    // 2) Control: concurrent op C takes over enclosure before B settles on restart -> C is preserved.
    let takeover_env =
        open_admit_env_on_dir(&snap_takeover_dir, Arc::clone(&fetcher), policy.clone());
    takeover_env
        .state
        .store()
        .with_writer(store::Db::Subscribe, |conn| {
            conn.execute(
                "UPDATE pending_downloads
                 SET state = 'active', submitted_at = 1700000500, info_hash = 'cccccccccccccccccccccccccccccccccccccccc', operation_id = 'op-c-winner'
                 WHERE subscribe_id = ?1 AND enclosure = ?2",
                rusqlite::params![sub_id.to_string(), url],
            )?;
            Ok(())
        })
        .unwrap();
    api::recover_plugin_startup_for_test(&takeover_env.state).unwrap();
    let meta_c = read_pending_meta(takeover_env.state.store().as_ref(), sub_id, &url).unwrap();
    assert_eq!(meta_c.0, "active");
    assert_eq!(meta_c.1, 1_700_000_500);
    assert_eq!(
        meta_c.2.as_deref(),
        Some("cccccccccccccccccccccccccccccccccccccccc")
    );
    assert_eq!(meta_c.3.as_deref(), Some("op-c-winner"));

    // 3) Control: explicit remote rejection of B preserves A's rejected state & hash_a.
    let url_rej = srv.url("admit-r19-rej-fail.torrent");
    *payload.lock().unwrap() = nexus_row(title, &url_rej);
    seed_rejected_pending_row(
        env.state.store().as_ref(),
        sub_id,
        dl_id,
        &url_rej,
        title,
        "op-a-rej2",
        hash_a,
    );
    {
        let mut g = tx_state.lock().unwrap();
        g.torrents.clear();
        g.pause_after_add = false;
        g.reject_add = true;
    }
    let (st_fail, _, _b_fail) = env
        .send(req_json(
            "POST",
            "/api/v1/search/admit",
            Some(TOKEN),
            &[("idempotency-key", "r19-admit-rej-b")],
            Some(json!({ "subscribe_id": sub_id.to_string(), "enclosure": url_rej })),
        ))
        .await;
    assert!(!st_fail.is_success());
    let meta_a = read_pending_meta(env.state.store().as_ref(), sub_id, &url_rej).unwrap();
    assert_eq!(meta_a.0, "rejected");
    assert_eq!(meta_a.2.as_deref(), Some(hash_a));
    assert_eq!(meta_a.3.as_deref(), Some("op-a-rej2"));

    // 4) Control: brand-new first admit without prior A also recovers hash_b after restart.
    let url_fresh = srv.url("admit-r19-fresh.torrent");
    *payload.lock().unwrap() = nexus_row(title, &url_fresh);
    {
        let mut g = tx_state.lock().unwrap();
        g.torrents.clear();
        g.reject_add = false;
        g.pause_after_add = true;
        g.add_entered.store(false, Ordering::SeqCst);
        g.release_add.store(false, Ordering::SeqCst);
    }
    let app_f = env.app.clone();
    let url_f = url_fresh.clone();
    let req_f = tokio::spawn(async move {
        tower::ServiceExt::oneshot(
            app_f,
            req_json(
                "POST",
                "/api/v1/search/admit",
                Some(TOKEN),
                &[("idempotency-key", "r19-admit-fresh")],
                Some(json!({ "subscribe_id": sub_id.to_string(), "enclosure": url_f })),
            ),
        )
        .await
        .unwrap()
        .status()
    });
    let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !entered.load(Ordering::SeqCst) {
        assert!(std::time::Instant::now() < deadline2);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let snap_fresh_dir = dir.path().join("snap-fresh");
    snapshot_sqlite_dir(&data_dir, &snap_fresh_dir);
    release.store(true, Ordering::SeqCst);
    assert_eq!(req_f.await.unwrap(), StatusCode::OK);
    let fresh_env = open_admit_env_on_dir(&snap_fresh_dir, fetcher, policy);
    api::recover_plugin_startup_for_test(&fresh_env.state).unwrap();
    let meta_f = read_pending_meta(fresh_env.state.store().as_ref(), sub_id, &url_fresh).unwrap();
    assert_eq!(meta_f.0, "active");
    assert!(meta_f.1 > 0);
    assert_eq!(meta_f.2.as_deref(), Some(hash_b.as_str()));
}

#[tokio::test]
async fn admit_client_key_with_rollback_suffix_is_independent() {
    use restart_fixture::{SubMutatingMemDownloader, open_admit_env_with_dl};

    let title_a = "The.Matrix.1999.1080p.BluRay.x264";
    let title_b = "The.Matrix.1999.2160p.UHD.BluRay";
    let srv_a = StubTorrentServer::start(minimal_torrent_bytes(title_a, 4096));
    let srv_b = StubTorrentServer::start(minimal_torrent_bytes(title_b, 8192));
    let url_a = srv_a.url("r20-admit-a.torrent");
    let url_b = srv_b.url("r20-admit-b.torrent");
    let combined_html = format!(
        "{}\n{}",
        nexus_row(title_a, &url_a),
        nexus_row(title_b, &url_b)
    );

    for (order, key_b, key_a) in [(1, "review", "review#rb:1"), (2, "rev2", "rev2#rb:1")] {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let dl = Arc::new(SubMutatingMemDownloader::new(dir.path().join("stage")));
        let fetcher = Arc::new(SwitchableFetcher(Arc::new(Mutex::new(
            combined_html.clone(),
        ))));
        let policy = net_guard::TargetPolicy::production()
            .with_test_loopback_socket(srv_a.addr)
            .with_test_loopback_socket(srv_b.addr);
        let env = open_admit_env_with_dl(&dir.path().join("data"), fetcher, dl.clone(), policy);
        let (_site_id, sub_id) = seed_site_and_subscribe(&env, &srv_a.url("")).await;
        let body_a = json!({ "subscribe_id": sub_id.to_string(), "enclosure": url_a });
        let body_b = json!({ "subscribe_id": sub_id.to_string(), "enclosure": url_b });

        if order == 1 {
            let (st_a, _, b_a) = env
                .send(req_json(
                    "POST",
                    "/api/v1/search/admit",
                    Some(TOKEN),
                    &[("idempotency-key", key_a)],
                    Some(body_a.clone()),
                ))
                .await;
            assert_ok(st_a, &b_a, StatusCode::OK);
        }

        // Trigger clean rollback for B via subscribe config mutation during add.
        let store_mut = env.state.store();
        *dl.on_add.lock().unwrap() = Some(Box::new(move || {
            let mut sub = store_mut.get_subscribe(sub_id).unwrap().unwrap();
            sub.downloader_id = Some(domain::DownloaderId::new());
            store_mut.update_subscribe(&sub).unwrap();
        }));
        let (st_rb, _, b_rb) = env
            .send(req_json(
                "POST",
                "/api/v1/search/admit",
                Some(TOKEN),
                &[("idempotency-key", key_b)],
                Some(body_b.clone()),
            ))
            .await;
        assert_err(st_rb, &b_rb, StatusCode::CONFLICT, "subscription.changed");
        let mut sub_restore = env.state.store().get_subscribe(sub_id).unwrap().unwrap();
        sub_restore.downloader_id = None;
        env.state.store().update_subscribe(&sub_restore).unwrap();

        // Retry B verbatim -> must succeed even when key_a == "{key_b}#rb:1".
        let (st_b2, _, b_b2) = env
            .send(req_json(
                "POST",
                "/api/v1/search/admit",
                Some(TOKEN),
                &[("idempotency-key", key_b)],
                Some(body_b.clone()),
            ))
            .await;
        assert_ok(st_b2, &b_b2, StatusCode::OK);

        if order == 2 {
            // Submit A with "{key_b}#rb:1" after B completed rollback retry -> must succeed.
            let (st_a, _, b_a) = env
                .send(req_json(
                    "POST",
                    "/api/v1/search/admit",
                    Some(TOKEN),
                    &[("idempotency-key", key_a)],
                    Some(body_a.clone()),
                ))
                .await;
            assert_ok(st_a, &b_a, StatusCode::OK);
        }

        // Replaying A and B both succeed with 2 distinct active remote tasks (one per link).
        let (st_ra, _, b_ra) = env
            .send(req_json(
                "POST",
                "/api/v1/search/admit",
                Some(TOKEN),
                &[("idempotency-key", key_a)],
                Some(body_a),
            ))
            .await;
        assert_ok(st_ra, &b_ra, StatusCode::OK);
        let (st_rb2, _, b_rb2) = env
            .send(req_json(
                "POST",
                "/api/v1/search/admit",
                Some(TOKEN),
                &[("idempotency-key", key_b)],
                Some(body_b),
            ))
            .await;
        assert_ok(st_rb2, &b_rb2, StatusCode::OK);
        assert_eq!(
            downloader::Downloader::task_snapshots(dl.as_ref())
                .unwrap()
                .len(),
            2
        );
        assert_eq!(env.state.store().load_pending(sub_id).unwrap().len(), 2);
    }
}
