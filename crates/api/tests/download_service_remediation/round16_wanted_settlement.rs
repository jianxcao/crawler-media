use std::sync::atomic::Ordering;

use axum::http::StatusCode;
use domain::{DownloaderId, SiteId};
use serde_json::json;

#[path = "round16_wanted_fixture.rs"]
pub(super) mod fixture;

pub(super) use self::fixture::{
    setup_r17_wanted_fixture, start_torrent_server, submit_with_config_change_rollback,
};
use super::plugin_http_support::{HttpEnv, TOKEN, assert_ok, req_json};
use super::round14_pending_lifecycle::{
    open_env_on_dir, seed_r14_sub, snapshot_sqlite_dir, start_barrier_tx,
};
use super::round15_pending::assert_wanted_grab_via_store_and_http;
use super::support::*;

async fn assert_multi_episode_crash_reconcile() {
    let title = "CrashShow.S01E01-E03.1080p.WEB-DL";
    let (bytes, hash) = minimal_torrent_bytes(title, 8192);
    let srv_t = start_torrent_server(bytes);
    let (tx, tx_state) = start_barrier_tx(hash, true, false);
    let tx_url = format!("{}/transmission/rpc", tx.url());
    let policy = net_guard::TargetPolicy::production().with_test_loopback_socket(srv_t.addr());
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let data_dir = dir.path().join("data");
    let (state, app) = open_env_on_dir(&data_dir, policy.clone());
    let (site_id, dl_id) = (SiteId::new(), DownloaderId::new());
    let sub_id = seed_r14_sub(state.store().as_ref(), site_id, dl_id, &tx_url);
    let enc = format!("{}/multi-ep.torrent", srv_t.url());
    let body = json!({
        "subscribe_id": sub_id.to_string(),
        "downloader_id": dl_id.to_string(),
        "site_id": site_id.to_string(),
        "title": title,
        "download_url": enc,
        "size_bytes": 8192
    });
    let app1 = app.clone();
    let req_task = tokio::spawn(async move {
        tower::ServiceExt::oneshot(
            app1,
            req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &[("Idempotency-Key", "r16-multi-ep")],
                Some(body),
            ),
        )
        .await
        .unwrap()
        .status()
    });
    let entered = tx_state.lock().unwrap().add_entered.clone();
    let release = tx_state.lock().unwrap().release_add.clone();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !entered.load(Ordering::SeqCst) {
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let snap_dir = dir.path().join("snap-multi");
    snapshot_sqlite_dir(&data_dir, &snap_dir);
    release.store(true, Ordering::SeqCst);
    assert_eq!(req_task.await.unwrap(), StatusCode::OK);

    let (snap_state, snap_app) = open_env_on_dir(&snap_dir, policy);
    let snap_env = HttpEnv {
        _dir: tempfile::tempdir_in("/tmp").unwrap(),
        app: snap_app,
        state: snap_state.clone(),
        member_token: String::new(),
    };
    api::recover_plugin_startup_for_test(&snap_state).unwrap();
    for ep in 1..=3 {
        assert_wanted_grab_via_store_and_http(&snap_env, sub_id, 1, ep, title).await;
    }
}

async fn assert_sequential_submissions_and_rollback_undo() {
    let title1 = "CrashShow.S01E01.1080p.WEB-DL";
    let title2 = "CrashShow.S01E01.2160p.WEB-DL";
    let (bytes1, hash1) = minimal_torrent_bytes(title1, 4096);
    let (bytes2, hash2) = minimal_torrent_bytes(title2, 8192);
    let srv1 = start_torrent_server(bytes1);
    let srv2 = start_torrent_server(bytes2);
    let (tx1, _) = start_barrier_tx(hash1, false, false);
    let (tx2, tx2_state) = start_barrier_tx(hash2, false, false);
    let tx1_url = format!("{}/transmission/rpc", tx1.url());
    let tx2_url = format!("{}/transmission/rpc", tx2.url());
    let policy = net_guard::TargetPolicy::production()
        .with_test_loopback_socket(srv1.addr())
        .with_test_loopback_socket(srv2.addr());
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (state, app) = open_env_on_dir(&dir.path().join("data"), policy);
    let (site_id, dl1, dl2) = (SiteId::new(), DownloaderId::new(), DownloaderId::new());
    let sub_id = seed_r14_sub(state.store().as_ref(), site_id, dl1, &tx1_url);
    state
        .store()
        .insert_downloader(&store::DownloaderRow {
            id: dl2,
            name: "R16Tx2".into(),
            kind: "transmission".into(),
            url: tx2_url,
            username: None,
            password: None,
            api_key: None,
            category: None,
            path_maps: vec![],
            is_default: false,
            enabled: true,
        })
        .unwrap();
    let env = HttpEnv {
        _dir: tempfile::tempdir_in("/tmp").unwrap(),
        app: app.clone(),
        state: state.clone(),
        member_token: String::new(),
    };
    let enc1 = format!("{}/v1.torrent", srv1.url());
    let enc2 = format!("{}/v2.torrent", srv2.url());
    let body1 = json!({
        "subscribe_id": sub_id.to_string(),
        "downloader_id": dl1.to_string(),
        "site_id": site_id.to_string(),
        "title": title1,
        "download_url": enc1,
        "size_bytes": 4096
    });
    let (st1, _, b1) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r16-seq-1")],
            Some(body1.clone()),
        ))
        .await;
    assert_ok(st1, &b1, StatusCode::OK);
    let first_grabbed_at = state
        .store()
        .load_wanted_history(sub_id)
        .unwrap()
        .get(&(Some(1), Some(1)))
        .unwrap()
        .grabbed_at
        .unwrap();

    // Second submission for same S01E01 with force=true updates grab_title while keeping grabbed_at.
    let body2 = json!({
        "subscribe_id": sub_id.to_string(),
        "downloader_id": dl2.to_string(),
        "site_id": site_id.to_string(),
        "title": title2,
        "download_url": enc2,
        "size_bytes": 8192,
        "force": true
    });
    let (st2, _, b2) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r16-seq-2")],
            Some(body2),
        ))
        .await;
    assert_ok(st2, &b2, StatusCode::OK);

    // Replaying older op1 and running startup recovery again must preserve title2 and first_grabbed_at.
    let (st_rep, _, b_rep) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r16-seq-1")],
            Some(body1),
        ))
        .await;
    assert_ok(st_rep, &b_rep, StatusCode::OK);
    api::recover_plugin_startup_for_test(&state).unwrap();
    let hist = state.store().load_wanted_history(sub_id).unwrap();
    let entry = hist.get(&(Some(1), Some(1))).unwrap();
    assert_eq!(entry.grab_title.as_deref(), Some(title2));
    assert_eq!(entry.grabbed_at, Some(first_grabbed_at));

    // Rollback control: config change during submit rolls back exclusive wanted record for S01E02.
    {
        let mut g = tx2_state.lock().unwrap();
        g.torrents.clear();
        g.pause_after_add = true;
        g.add_entered.store(false, Ordering::SeqCst);
        g.release_add.store(false, Ordering::SeqCst);
    }
    let body_rb = json!({
        "subscribe_id": sub_id.to_string(),
        "downloader_id": dl2.to_string(),
        "site_id": site_id.to_string(),
        "title": "CrashShow.S01E02.1080p.WEB-DL",
        "download_url": format!("{}/ep2-rb.torrent", srv2.url()),
        "size_bytes": 8192
    });
    let app_rb = app.clone();
    let rb_task = tokio::spawn(async move {
        tower::ServiceExt::oneshot(
            app_rb,
            req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &[("Idempotency-Key", "r16-rb-ep2")],
                Some(body_rb),
            ),
        )
        .await
        .unwrap()
        .status()
    });
    let entered = tx2_state.lock().unwrap().add_entered.clone();
    let release = tx2_state.lock().unwrap().release_add.clone();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !entered.load(Ordering::SeqCst) {
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let mut sub = state.store().get_subscribe(sub_id).unwrap().unwrap();
    sub.downloader_id = Some(dl2);
    state.store().update_subscribe(&sub).unwrap();
    release.store(true, Ordering::SeqCst);
    assert_eq!(rb_task.await.unwrap(), StatusCode::CONFLICT);
    assert!(
        !state
            .store()
            .load_wanted_history(sub_id)
            .unwrap()
            .contains_key(&(Some(1), Some(2))),
        "rolled-back submit must undo exclusive wanted history for S01E02"
    );
}

#[tokio::test]
async fn manual_settlement_records_multi_episode_and_preserves_newer_title() {
    assert_multi_episode_crash_reconcile().await;
    assert_sequential_submissions_and_rollback_undo().await;
}

async fn assert_interleaved_two_episode_and_multi_ep_rollback() {
    let e1_v1 = "CrashShow.S01E01.1080p.WEB-DL";
    let e2_v1 = "CrashShow.S01E02.1080p.WEB-DL";
    let e1_v2 = "CrashShow.S01E01.2160p.WEB-DL";
    let multi = "CrashShow.S01E01-E04.2160p.WEB-DL";
    let f = setup_r17_wanted_fixture(e1_v1, e1_v2);
    let (bytes_e2, hash_e2) = minimal_torrent_bytes(e2_v1, 4096);
    let srv_e2 = start_torrent_server(bytes_e2);
    let _ = hash_e2;

    // 1) Submit S01E01 v1 on dl1.
    let (st1, _, b1) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r17-e1-v1")],
            Some(json!({
                "subscribe_id": f.sub_id.to_string(),
                "downloader_id": f.dl1.to_string(),
                "site_id": f.site_id.to_string(),
                "title": e1_v1,
                "download_url": format!("{}/e1-v1.torrent", f.url1),
                "size_bytes": 4096
            })),
        ))
        .await;
    assert_ok(st1, &b1, StatusCode::OK);

    // 2) Submit S01E02 on dl2 (interleaved newer pending in same subscribe).
    let (st2, _, b2) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r17-e2-v1")],
            Some(json!({
                "subscribe_id": f.sub_id.to_string(),
                "downloader_id": f.dl2.to_string(),
                "site_id": f.site_id.to_string(),
                "title": e2_v1,
                "download_url": format!("{}/e2-v1.torrent", f.url2),
                "size_bytes": 8192
            })),
        ))
        .await;
    assert_ok(st2, &b2, StatusCode::OK);
    let _ = srv_e2;

    let before = f.env.state.store().load_wanted_history(f.sub_id).unwrap();
    let e1_before = before.get(&(Some(1), Some(1))).unwrap().clone();
    let e2_before = before.get(&(Some(1), Some(2))).unwrap().clone();
    assert_eq!(e1_before.grab_title.as_deref(), Some(e1_v1));
    assert_eq!(e2_before.grab_title.as_deref(), Some(e2_v1));

    // 3) Force-submit another enclosure for S01E01 and trigger post-submit 409 rollback.
    let enc_e1_v2 = format!("{}/e1-v2.torrent", f.url2);
    let op_rb_e1 =
        submit_with_config_change_rollback(&f, "r17-e1-v2-rb", e1_v2, &enc_e1_v2, f.dl2).await;

    assert_wanted_grab_via_store_and_http(&f.env, f.sub_id, 1, 1, e1_v1).await;
    assert_wanted_grab_via_store_and_http(&f.env, f.sub_id, 1, 2, e2_v1).await;
    let after = f.env.state.store().load_wanted_history(f.sub_id).unwrap();
    assert_eq!(
        after.get(&(Some(1), Some(1))).unwrap().grabbed_at,
        e1_before.grabbed_at
    );
    assert_eq!(
        after.get(&(Some(1), Some(2))).unwrap().grabbed_at,
        e2_before.grabbed_at
    );

    // Repeat rollback is idempotent.
    f.env
        .state
        .store()
        .delete_pending_for_operation(f.sub_id, &enc_e1_v2, &op_rb_e1)
        .unwrap();
    let after_rep = f.env.state.store().load_wanted_history(f.sub_id).unwrap();
    assert_eq!(
        after_rep
            .get(&(Some(1), Some(1)))
            .unwrap()
            .grab_title
            .as_deref(),
        Some(e1_v1)
    );
    assert_eq!(
        after_rep.get(&(Some(1), Some(1))).unwrap().grabbed_at,
        e1_before.grabbed_at
    );

    // 4) Multi-episode Release rollback: S01E01 & S01E02 have prior grabs, S01E03 has search+reject,
    //    S01E04 is brand new -> rollback restores E01/E02, clears E03 grab while keeping search+reject,
    //    and deletes E04.
    f.env
        .state
        .store()
        .touch_wanted_searches(f.sub_id, &[(Some(1), Some(3))], 1_700_000_100)
        .unwrap();
    f.env
        .state
        .store()
        .record_wanted_reject(f.sub_id, Some(1), Some(3), "rejected-720p", 1_700_000_101)
        .unwrap();
    let enc_multi = format!("{}/multi-rb.torrent", f.url2);
    let op_rb_multi =
        submit_with_config_change_rollback(&f, "r17-multi-rb", multi, &enc_multi, f.dl1).await;
    let hist_multi = f.env.state.store().load_wanted_history(f.sub_id).unwrap();
    assert_eq!(
        hist_multi
            .get(&(Some(1), Some(1)))
            .unwrap()
            .grab_title
            .as_deref(),
        Some(e1_v1)
    );
    assert_eq!(
        hist_multi.get(&(Some(1), Some(1))).unwrap().grabbed_at,
        e1_before.grabbed_at
    );
    assert_eq!(
        hist_multi
            .get(&(Some(1), Some(2)))
            .unwrap()
            .grab_title
            .as_deref(),
        Some(e2_v1)
    );
    assert_eq!(
        hist_multi.get(&(Some(1), Some(2))).unwrap().grabbed_at,
        e2_before.grabbed_at
    );
    let e3 = hist_multi.get(&(Some(1), Some(3))).unwrap();
    assert_eq!(e3.grab_title, None);
    assert_eq!(e3.grabbed_at, None);
    assert_eq!(e3.search_attempts, 1);
    assert_eq!(e3.last_reject_reason.as_deref(), Some("rejected-720p"));
    assert!(!hist_multi.contains_key(&(Some(1), Some(4))));
    f.env
        .state
        .store()
        .delete_pending_for_operation(f.sub_id, &enc_multi, &op_rb_multi)
        .unwrap();
    assert_eq!(
        f.env.state.store().load_wanted_history(f.sub_id).unwrap(),
        hist_multi
    );

    // 5) Third submission succeeds before a late rollback of op2 -> op3 title & grabbed_at preserved.
    {
        let mut g = f.tx2_state.lock().unwrap();
        g.torrents.clear();
        g.pause_after_add = false;
    }
    let enc_v2_ok = format!("{}/e1-v2-ok.torrent", f.url2);
    let (st_v2, _, b_v2) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r17-e1-v2-ok")],
            Some(json!({
                "subscribe_id": f.sub_id.to_string(),
                "downloader_id": f.dl2.to_string(),
                "site_id": f.site_id.to_string(),
                "title": e1_v2,
                "download_url": enc_v2_ok,
                "size_bytes": 8192,
                "force": true
            })),
        ))
        .await;
    assert_ok(st_v2, &b_v2, StatusCode::OK);
    let op_v2 = f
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
        .items
        .into_iter()
        .find(|o| o.idempotency_key == "manual-http:r17-e1-v2-ok")
        .unwrap()
        .operation_id;
    let e1_v3 = "CrashShow.S01E01.REMUX.WEB-DL";
    {
        f.tx2_state.lock().unwrap().torrents.clear();
    }
    let (st_v3, _, b_v3) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r17-e1-v3-ok")],
            Some(json!({
                "subscribe_id": f.sub_id.to_string(),
                "downloader_id": f.dl2.to_string(),
                "site_id": f.site_id.to_string(),
                "title": e1_v3,
                "download_url": format!("{}/e1-v3-ok.torrent", f.url2),
                "size_bytes": 8192,
                "force": true
            })),
        ))
        .await;
    assert_ok(st_v3, &b_v3, StatusCode::OK);
    f.env
        .state
        .store()
        .delete_pending_for_operation(f.sub_id, &enc_v2_ok, &op_v2)
        .unwrap();
    assert_wanted_grab_via_store_and_http(&f.env, f.sub_id, 1, 1, e1_v3).await;
    assert_eq!(
        f.env
            .state
            .store()
            .load_wanted_history(f.sub_id)
            .unwrap()
            .get(&(Some(1), Some(1)))
            .unwrap()
            .grabbed_at,
        e1_before.grabbed_at
    );
}

#[tokio::test]
async fn wanted_rollback_restores_exact_episode_owner_without_cross_episode_bleed() {
    assert_interleaved_two_episode_and_multi_ep_rollback().await;
}

#[tokio::test]
async fn replaying_cleared_pending_preserves_later_episode_grab() {
    let title_a = "CrashShow.S01E01.1080p.WEB-DL";
    let title_b = "CrashShow.S01E01.2160p.WEB-DL";
    let f = setup_r17_wanted_fixture(title_a, title_b);
    let enc_a = format!("{}/rep-a.torrent", f.url1);
    let enc_b = format!("{}/rep-b.torrent", f.url2);
    let body_a = json!({
        "subscribe_id": f.sub_id.to_string(),
        "downloader_id": f.dl1.to_string(),
        "site_id": f.site_id.to_string(),
        "title": title_a,
        "download_url": enc_a,
        "size_bytes": 4096
    });
    let (st_a, _, ba) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r18-rep-a")],
            Some(body_a.clone()),
        ))
        .await;
    assert_ok(st_a, &ba, StatusCode::OK);
    let orig_a_ts = f
        .env
        .state
        .store()
        .load_pending(f.sub_id)
        .unwrap()
        .into_iter()
        .find(|(_, p)| p.torrent.enclosure == enc_a)
        .unwrap()
        .1
        .submitted_at
        .unwrap();
    let orig_e1_grabbed_at = f
        .env
        .state
        .store()
        .load_wanted_history(f.sub_id)
        .unwrap()
        .get(&(Some(1), Some(1)))
        .unwrap()
        .grabbed_at
        .unwrap();

    // Force-submit newer B on dl2 with a different enclosure.
    let (st_b, _, bb) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r18-rep-b")],
            Some(json!({
                "subscribe_id": f.sub_id.to_string(),
                "downloader_id": f.dl2.to_string(),
                "site_id": f.site_id.to_string(),
                "title": title_b,
                "download_url": enc_b,
                "size_bytes": 8192,
                "force": true
            })),
        ))
        .await;
    assert_ok(st_b, &bb, StatusCode::OK);
    let tx2_count_before = f.tx2_state.lock().unwrap().torrents.len();

    // Delete A's pending row; confirm wanted still holds B, then replay A twice.
    f.env
        .state
        .store()
        .delete_pending(f.sub_id, &enc_a)
        .unwrap();
    assert_wanted_grab_via_store_and_http(&f.env, f.sub_id, 1, 1, title_b).await;
    for _ in 0..2 {
        let (st_rep, _, b_rep) = f
            .env
            .send(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &[("Idempotency-Key", "r18-rep-a")],
                Some(body_a.clone()),
            ))
            .await;
        assert_ok(st_rep, &b_rep, StatusCode::OK);
        let restored_a = f
            .env
            .state
            .store()
            .load_pending(f.sub_id)
            .unwrap()
            .into_iter()
            .find(|(_, p)| p.torrent.enclosure == enc_a)
            .expect("replayed A must backfill pending row")
            .1;
        assert_eq!(restored_a.submitted_at, Some(orig_a_ts));
        assert_wanted_grab_via_store_and_http(&f.env, f.sub_id, 1, 1, title_b).await;
        let e1 = f
            .env
            .state
            .store()
            .load_wanted_history(f.sub_id)
            .unwrap()
            .remove(&(Some(1), Some(1)))
            .unwrap();
        assert_eq!(e1.grabbed_at, Some(orig_e1_grabbed_at));
        assert_eq!(f.tx2_state.lock().unwrap().torrents.len(), tx2_count_before);
    }

    // Control 1: Auto-subscribe grab (NULL grab_operation_id) must also be preserved on replay.
    f.env
        .state
        .store()
        .record_wanted_grab(
            f.sub_id,
            Some(1),
            Some(1),
            "CrashShow.S01E01.AUTO",
            orig_e1_grabbed_at,
        )
        .unwrap();
    f.env
        .state
        .store()
        .delete_pending(f.sub_id, &enc_a)
        .unwrap();
    let (st_auto, _, b_auto) = f
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r18-rep-a")],
            Some(body_a),
        ))
        .await;
    assert_ok(st_auto, &b_auto, StatusCode::OK);
    assert_wanted_grab_via_store_and_http(&f.env, f.sub_id, 1, 1, "CrashShow.S01E01.AUTO").await;

    // Control 2: Multi-episode A (E01-E02), B takes E01, E02 has search-only history ->
    // replaying A keeps B on E01, backfills A on E02, and retains E02's search_attempts.
    let multi_title = "CrashShow.S01E01-E02.1080p.WEB-DL";
    let f2 = setup_r17_wanted_fixture(multi_title, title_b);
    let enc_m = format!("{}/rep-multi.torrent", f2.url1);
    let body_m = json!({
        "subscribe_id": f2.sub_id.to_string(),
        "downloader_id": f2.dl1.to_string(),
        "site_id": f2.site_id.to_string(),
        "title": multi_title,
        "download_url": enc_m,
        "size_bytes": 4096
    });
    let (stm, _, bm) = f2
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r18-rep-multi")],
            Some(body_m.clone()),
        ))
        .await;
    assert_ok(stm, &bm, StatusCode::OK);
    let (stb2, _, bb2) = f2
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r18-rep-b2")],
            Some(json!({
                "subscribe_id": f2.sub_id.to_string(),
                "downloader_id": f2.dl2.to_string(),
                "site_id": f2.site_id.to_string(),
                "title": title_b,
                "download_url": format!("{}/rep-b2.torrent", f2.url2),
                "size_bytes": 8192,
                "force": true
            })),
        ))
        .await;
    assert_ok(stb2, &bb2, StatusCode::OK);
    f2.env
        .state
        .store()
        .delete_pending(f2.sub_id, &enc_m)
        .unwrap();
    f2.env
        .state
        .store()
        .with_writer(store::Db::Subscribe, |conn| {
            conn.execute(
                "UPDATE subscribe_wanted
                 SET search_attempts = 2, grab_title = NULL, grabbed_at = NULL, grab_operation_id = NULL
                 WHERE subscribe_id = ?1 AND season = 1 AND episode = 2",
                rusqlite::params![f2.sub_id.to_string()],
            )?;
            Ok(())
        })
        .unwrap();
    let (stm2, _, bm2) = f2
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("Idempotency-Key", "r18-rep-multi")],
            Some(body_m),
        ))
        .await;
    assert_ok(stm2, &bm2, StatusCode::OK);
    let hist2 = f2.env.state.store().load_wanted_history(f2.sub_id).unwrap();
    assert_eq!(
        hist2
            .get(&(Some(1), Some(1)))
            .unwrap()
            .grab_title
            .as_deref(),
        Some(title_b)
    );
    let e2 = hist2.get(&(Some(1), Some(2))).unwrap();
    assert_eq!(e2.grab_title.as_deref(), Some(multi_title));
    assert_eq!(e2.search_attempts, 2);
}
