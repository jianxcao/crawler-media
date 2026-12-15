//! Round 27 Subscriptions removal regressions (Tasks 1 & 2).

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use store::DownloadOwnershipState;
use tower::ServiceExt;

use super::super::plugin_http_support::{TOKEN, req_json};
use super::super::round21_downloader_retirement::round23_delete_target_and_admission::{
    RemoveBarrierTxState, setup_dynamic_two_tx_fixture,
};
use super::super::round21_downloader_retirement::{read_json, submit_manual_routed};

fn wait_until_remove_done(state: &Arc<Mutex<RemoveBarrierTxState>>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !state
        .lock()
        .unwrap()
        .remove_done_entered
        .load(Ordering::SeqCst)
    {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for remove_done"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn reopen_dynamic_app(
    data_dir: &std::path::Path,
    srv_addr: std::net::SocketAddr,
) -> (Arc<api::Store>, axum::Router) {
    struct EmptyFetcher;
    impl indexer::Fetcher for EmptyFetcher {
        fn fetch(&self, _: &indexer::FetchRequest) -> Result<String, indexer::IndexerError> {
            Ok("<table></table>".into())
        }
    }
    let policy = net_guard::TargetPolicy::production().with_test_loopback_socket(srv_addr);
    let reopened = Arc::new(api::Store::open(data_dir).unwrap());
    let dyn_dl = Arc::new(api::DynamicDownloader::new(
        reopened.clone(),
        api::DownloaderEnv::default(),
        data_dir,
    ));
    let restarted = api::ApiState::new_arc(
        reopened.clone(),
        TOKEN.into(),
        indexer::RegistrySnapshot::builtin().unwrap(),
        Arc::new(EmptyFetcher),
        dyn_dl,
    )
    .unwrap()
    .with_plugin_http_policy_override(policy);
    let app = api::router(restarted);
    (reopened, app)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round27_retry_preserves_readded_torrent() {
    let f = setup_dynamic_two_tx_fixture();
    let title = "CrashShow.S01E01.1080p.WEB-DL";
    let (st, b) = submit_manual_routed(
        &f.app,
        "r27-s1-init",
        f.sub_id,
        Some(f.dl_a),
        f.site_id,
        title,
        &f.enc,
        4096,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(f.tx_a_state.lock().unwrap().torrents.len(), 1);

    // Pause right after Transmission removes the original torrent, then flip read-only -> 409.
    f.tx_a_state
        .lock()
        .unwrap()
        .remove_then_pause
        .store(true, Ordering::SeqCst);
    let del_url = format!("/api/v1/subscriptions/{}?delete_torrents=true", f.sub_id);
    let app_c = f.app.clone();
    let url_c = del_url.clone();
    let handle = tokio::spawn(async move {
        read_json(
            app_c
                .oneshot(req_json("DELETE", &url_c, Some(TOKEN), &[], None))
                .await
                .unwrap(),
        )
        .await
    });
    wait_until_remove_done(&f.tx_a_state);
    assert!(f.tx_a_state.lock().unwrap().torrents.is_empty());
    let _ = f.state.clone().with_instance_writable(false);
    f.tx_a_state
        .lock()
        .unwrap()
        .release_remove
        .store(true, Ordering::SeqCst);

    let (st_ro, body_ro) = handle.await.unwrap();
    assert_eq!(st_ro, StatusCode::CONFLICT, "{body_ro}");
    assert_eq!(body_ro["error"]["code"], "instance.read_only", "{body_ro}");

    // Reopen Store + DynamicDownloader, add foreign instance (99, H, []) and an independent file.
    let independent_path = f._dir.path().join("independent_99.mkv");
    let original_bytes = vec![0x99u8; 4096];
    std::fs::write(&independent_path, &original_bytes).unwrap();
    {
        let mut g = f.tx_a_state.lock().unwrap();
        g.remove_then_pause.store(false, Ordering::SeqCst);
        g.torrents.push((99, f.hash.clone(), Vec::new()));
    }
    let hits_before = f
        .tx_a_state
        .lock()
        .unwrap()
        .remove_hits
        .load(Ordering::SeqCst);

    let (reopened, app2) = reopen_dynamic_app(&f._dir.path().join("data"), f._srv.addr());
    let (st_retry, body_retry) = read_json(
        app2.clone()
            .oneshot(req_json("DELETE", &del_url, Some(TOKEN), &[], None))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        st_retry,
        StatusCode::BAD_GATEWAY,
        "retry must refuse deleting unlabelled re-added foreign instance 99: {body_retry}"
    );
    assert_eq!(
        body_retry["error"]["code"], "subscription.downloader_cleanup_failed",
        "{body_retry}"
    );
    assert_eq!(
        f.tx_a_state
            .lock()
            .unwrap()
            .remove_hits
            .load(Ordering::SeqCst),
        hits_before,
        "must not issue torrent-remove for foreign instance 99"
    );
    {
        let g = f.tx_a_state.lock().unwrap();
        assert!(
            g.torrents
                .iter()
                .any(|(id, h, _)| *id == 99 && h == &f.hash),
            "foreign instance 99 must remain on A: {:?}",
            g.torrents
        );
    }
    assert_eq!(std::fs::read(&independent_path).unwrap(), original_bytes);
    let owns = reopened
        .find_download_ownership_by_hash(f.dl_a, &f.hash)
        .unwrap();
    assert_eq!(owns.len(), 1);
    assert_eq!(owns[0].ownership_state, DownloadOwnershipState::Owned);
    assert!(reopened.get_subscribe(f.sub_id).unwrap().is_some());

    // Endpoint switch control: reconfigure dl_a's URL to point to B (holding H with original tag!).
    let orig_tag = owns[0].ownership_tag.clone();
    f.tx_b_state
        .lock()
        .unwrap()
        .torrents
        .push((77, f.hash.clone(), vec![orig_tag]));
    let b_url = reopened.get_downloader(f.dl_b).unwrap().unwrap().url;
    reopened
        .mutate_downloader(f.dl_a, false, |row| {
            row.url = b_url.clone();
            Ok(())
        })
        .unwrap();
    let b_hits_before = f
        .tx_b_state
        .lock()
        .unwrap()
        .remove_hits
        .load(Ordering::SeqCst);
    let (_reopened3, app3) = reopen_dynamic_app(&f._dir.path().join("data"), f._srv.addr());
    let (st_ep, body_ep) = read_json(
        app3.oneshot(req_json("DELETE", &del_url, Some(TOKEN), &[], None))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        st_ep,
        StatusCode::BAD_GATEWAY,
        "endpoint switch from A to B must refuse removal: {body_ep}"
    );
    assert_eq!(
        f.tx_b_state
            .lock()
            .unwrap()
            .remove_hits
            .load(Ordering::SeqCst),
        b_hits_before
    );
    assert!(
        f.tx_b_state
            .lock()
            .unwrap()
            .torrents
            .iter()
            .any(|(id, h, _)| *id == 77 && h == &f.hash),
        "B must stay untouched when dl_a URL switched to B"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round27_retry_imported_after_read_only() {
    for is_imported in [true, false] {
        let f = setup_dynamic_two_tx_fixture();
        let title = "CrashShow.S01E01.1080p.WEB-DL";
        let (st, b) = submit_manual_routed(
            &f.app,
            if is_imported {
                "r27-s2-imported"
            } else {
                "r27-s2-active"
            },
            f.sub_id,
            Some(f.dl_a),
            f.site_id,
            title,
            &f.enc,
            4096,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{b}");
        assert_eq!(f.tx_a_state.lock().unwrap().torrents.len(), 1);

        if is_imported {
            f.state
                .store()
                .mark_pending_imported(f.sub_id, std::slice::from_ref(&f.enc))
                .unwrap();
            assert_eq!(
                f.state
                    .store()
                    .load_pending_state(f.sub_id, "imported")
                    .unwrap()
                    .len(),
                1
            );
        }

        // First DELETE removes remote torrent on A, then read-only blocks local settlement -> 409.
        f.tx_a_state
            .lock()
            .unwrap()
            .remove_then_pause
            .store(true, Ordering::SeqCst);
        let del_url = format!("/api/v1/subscriptions/{}?delete_torrents=true", f.sub_id);
        let app_c = f.app.clone();
        let url_c = del_url.clone();
        let handle = tokio::spawn(async move {
            read_json(
                app_c
                    .oneshot(req_json("DELETE", &url_c, Some(TOKEN), &[], None))
                    .await
                    .unwrap(),
            )
            .await
        });
        wait_until_remove_done(&f.tx_a_state);
        assert!(f.tx_a_state.lock().unwrap().torrents.is_empty());
        let _ = f.state.clone().with_instance_writable(false);
        f.tx_a_state
            .lock()
            .unwrap()
            .release_remove
            .store(true, Ordering::SeqCst);

        let (st_ro, body_ro) = handle.await.unwrap();
        assert_eq!(st_ro, StatusCode::CONFLICT, "{body_ro}");
        assert_eq!(body_ro["error"]["code"], "instance.read_only", "{body_ro}");
        if is_imported {
            assert_eq!(
                f.state
                    .store()
                    .load_pending_state(f.sub_id, "imported")
                    .unwrap()
                    .len(),
                1
            );
        } else {
            assert_eq!(f.state.store().load_pending(f.sub_id).unwrap().len(), 1);
        }

        // Reopen Store + DynamicDownloader with remote A still empty -> retry settles cleanly
        // WITHOUT issuing another torrent-remove RPC.
        f.tx_a_state
            .lock()
            .unwrap()
            .remove_then_pause
            .store(false, Ordering::SeqCst);
        let remove_hits_before = f
            .tx_a_state
            .lock()
            .unwrap()
            .remove_hits
            .load(Ordering::SeqCst);
        let (reopened, app2) = reopen_dynamic_app(&f._dir.path().join("data"), f._srv.addr());
        let (st_ok, body_ok) = read_json(
            app2.oneshot(req_json("DELETE", &del_url, Some(TOKEN), &[], None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            st_ok,
            StatusCode::OK,
            "is_imported={is_imported} retry must succeed: {body_ok}"
        );
        assert_eq!(body_ok["data"]["removed_from_client"], 1, "{body_ok}");
        assert_eq!(
            f.tx_a_state
                .lock()
                .unwrap()
                .remove_hits
                .load(Ordering::SeqCst),
            remove_hits_before,
            "confirmed-absent target must not send another torrent-remove RPC"
        );
        assert!(
            reopened
                .load_pending_state(f.sub_id, "imported")
                .unwrap()
                .is_empty()
        );
        assert!(reopened.load_pending(f.sub_id).unwrap().is_empty());
        assert!(reopened.get_subscribe(f.sub_id).unwrap().is_none());
        let owns = reopened
            .find_download_ownership_by_hash(f.dl_a, &f.hash)
            .unwrap();
        assert_eq!(owns.len(), 1);
        assert_eq!(owns[0].ownership_state, DownloadOwnershipState::Deleted);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round27_imported_shared_reference_protects_remote_and_isolates_other_downloader() {
    let f = setup_dynamic_two_tx_fixture();
    let title = "CrashShow.S01E01.1080p.WEB-DL";
    let (st, b) = submit_manual_routed(
        &f.app,
        "r27-s2-ctrl-sub1",
        f.sub_id,
        Some(f.dl_a),
        f.site_id,
        title,
        &f.enc,
        4096,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    f.state
        .store()
        .mark_pending_imported(f.sub_id, std::slice::from_ref(&f.enc))
        .unwrap();

    // Surviving subscription on dl_a (imported, distinct enclosure, same hash).
    let mut sub2 = f.state.store().get_subscribe(f.sub_id).unwrap().unwrap();
    sub2.id = domain::SubscribeId::new();
    f.state.store().insert_subscribe(&sub2).unwrap();
    let enc2 = format!("http://127.0.0.1:{}/r27-sub2.torrent", f._srv.addr().port());
    let (st2, b2) = submit_manual_routed(
        &f.app,
        "r27-s2-ctrl-sub2",
        sub2.id,
        Some(f.dl_a),
        f.site_id,
        title,
        &enc2,
        4096,
    )
    .await;
    assert_eq!(st2, StatusCode::OK, "{b2}");
    f.state
        .store()
        .mark_pending_imported(sub2.id, std::slice::from_ref(&enc2))
        .unwrap();

    // Another subscription referencing the same hash on a DIFFERENT downloader (dl_b).
    let mut sub_b = f.state.store().get_subscribe(f.sub_id).unwrap().unwrap();
    sub_b.id = domain::SubscribeId::new();
    sub_b.downloader_id = Some(f.dl_b);
    f.state.store().insert_subscribe(&sub_b).unwrap();
    let enc_b = format!(
        "http://127.0.0.1:{}/r27-sub-b.torrent",
        f._srv.addr().port()
    );
    let (stb, bb) = submit_manual_routed(
        &f.app,
        "r27-s2-ctrl-sub-b",
        sub_b.id,
        Some(f.dl_b),
        f.site_id,
        title,
        &enc_b,
        4096,
    )
    .await;
    assert_eq!(stb, StatusCode::OK, "{bb}");
    assert_eq!(f.tx_b_state.lock().unwrap().torrents.len(), 1);

    // Deleting sub1 is protected by sub2's imported reference -> remote on A stays.
    let a_hits_before = f
        .tx_a_state
        .lock()
        .unwrap()
        .remove_hits
        .load(Ordering::SeqCst);
    let del_sub1 = format!("/api/v1/subscriptions/{}?delete_torrents=true", f.sub_id);
    let (st_d1, body_d1) = read_json(
        f.app
            .clone()
            .oneshot(req_json("DELETE", &del_sub1, Some(TOKEN), &[], None))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_d1, StatusCode::OK, "{body_d1}");
    assert_eq!(body_d1["data"]["removed_from_client"], 0, "{body_d1}");
    assert_eq!(
        f.tx_a_state
            .lock()
            .unwrap()
            .remove_hits
            .load(Ordering::SeqCst),
        a_hits_before,
        "shared imported reference on sub2 must protect remote task on A"
    );
    assert!(!f.tx_a_state.lock().unwrap().torrents.is_empty());
    assert_eq!(
        f.state
            .store()
            .load_pending_state(sub2.id, "imported")
            .unwrap()
            .len(),
        1
    );

    // Deleting sub2 removes A's torrent while leaving different downloader B untouched.
    let del_sub2 = format!("/api/v1/subscriptions/{}?delete_torrents=true", sub2.id);
    let (st_d2, body_d2) = read_json(
        f.app
            .oneshot(req_json("DELETE", &del_sub2, Some(TOKEN), &[], None))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_d2, StatusCode::OK, "{body_d2}");
    assert_eq!(body_d2["data"]["removed_from_client"], 1, "{body_d2}");
    assert!(f.tx_a_state.lock().unwrap().torrents.is_empty());
    assert_eq!(
        f.tx_b_state.lock().unwrap().torrents.len(),
        1,
        "different downloader B must remain untouched"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round27_imported_uncertain_remote_blocks_settlement_until_confirmed_absent() {
    let f = setup_dynamic_two_tx_fixture();
    let title = "CrashShow.S01E01.1080p.WEB-DL";
    let (st, b) = submit_manual_routed(
        &f.app,
        "r27-s2-uncertain",
        f.sub_id,
        Some(f.dl_a),
        f.site_id,
        title,
        &f.enc,
        4096,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    f.state
        .store()
        .mark_pending_imported(f.sub_id, std::slice::from_ref(&f.enc))
        .unwrap();

    f.tx_a_state
        .lock()
        .unwrap()
        .remove_then_pause
        .store(true, Ordering::SeqCst);
    let del_url = format!("/api/v1/subscriptions/{}?delete_torrents=true", f.sub_id);
    let app_c = f.app.clone();
    let url_c = del_url.clone();
    let h = tokio::spawn(async move {
        read_json(
            app_c
                .oneshot(req_json("DELETE", &url_c, Some(TOKEN), &[], None))
                .await
                .unwrap(),
        )
        .await
    });
    wait_until_remove_done(&f.tx_a_state);
    let _ = f.state.clone().with_instance_writable(false);
    f.tx_a_state
        .lock()
        .unwrap()
        .release_remove
        .store(true, Ordering::SeqCst);
    let (st_ro, _) = h.await.unwrap();
    assert_eq!(st_ro, StatusCode::CONFLICT);

    // Uncertain remote state (torrent-get fails) must NOT treat the target as Absent.
    {
        let g = f.tx_a_state.lock().unwrap();
        g.remove_then_pause.store(false, Ordering::SeqCst);
        g.fail_get.store(true, Ordering::SeqCst);
    }
    let (reopened_err, app_err) = reopen_dynamic_app(&f._dir.path().join("data"), f._srv.addr());
    let (st_err, body_err) = read_json(
        app_err
            .clone()
            .oneshot(req_json("DELETE", &del_url, Some(TOKEN), &[], None))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_err, StatusCode::BAD_GATEWAY, "{body_err}");
    assert_eq!(
        reopened_err
            .load_pending_state(f.sub_id, "imported")
            .unwrap()
            .len(),
        1
    );
    assert!(reopened_err.get_subscribe(f.sub_id).unwrap().is_some());

    // Once remote query recovers and confirms absence, retry settles with 0 extra remove RPCs.
    f.tx_a_state
        .lock()
        .unwrap()
        .fail_get
        .store(false, Ordering::SeqCst);
    let a_hits_after_fail = f
        .tx_a_state
        .lock()
        .unwrap()
        .remove_hits
        .load(Ordering::SeqCst);
    let (st_ok, body_ok) = read_json(
        app_err
            .oneshot(req_json("DELETE", &del_url, Some(TOKEN), &[], None))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_ok, StatusCode::OK, "{body_ok}");
    assert_eq!(
        f.tx_a_state
            .lock()
            .unwrap()
            .remove_hits
            .load(Ordering::SeqCst),
        a_hits_after_fail
    );
    assert!(reopened_err.get_subscribe(f.sub_id).unwrap().is_none());
}

#[path = "round30_removal_scope.rs"]
mod removal_scope;
