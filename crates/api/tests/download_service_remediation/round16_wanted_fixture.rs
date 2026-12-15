use std::io::Write;
use std::sync::atomic::Ordering;

use axum::http::StatusCode;
use domain::{DownloaderId, SiteId};
use serde_json::json;

use super::super::lifecycle::FakeServer;
use super::super::plugin_http_support::{HttpEnv, TOKEN, req_json};
use super::super::round14_pending_lifecycle::{
    BarrierTxState, open_env_on_dir, seed_r14_sub, start_barrier_tx,
};
use super::super::support::*;

pub(crate) fn remove_tx_torrents(state: &std::sync::Mutex<BarrierTxState>, body_str: &str) {
    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(body_str)
        && let Some(ids) = parsed["arguments"]["ids"].as_array()
    {
        state.lock().unwrap().torrents.retain(|(id, h, _)| {
            !ids.iter().any(|v| {
                v.as_i64() == Some(*id) || v.as_str().is_some_and(|s| s.eq_ignore_ascii_case(h))
            })
        });
    }
}

pub(crate) fn start_torrent_server(bytes: Vec<u8>) -> FakeServer {
    FakeServer::start(move |_req, stream| {
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-bittorrent\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.write_all(&bytes);
    })
}

pub(crate) struct R17WantedFixture {
    pub(crate) _dir: tempfile::TempDir,
    pub(crate) env: HttpEnv,
    pub(crate) _srv1: FakeServer,
    pub(crate) _srv2: FakeServer,
    pub(crate) _tx1: FakeServer,
    pub(crate) _tx2: FakeServer,
    pub(crate) tx1_state: std::sync::Arc<std::sync::Mutex<BarrierTxState>>,
    pub(crate) tx2_state: std::sync::Arc<std::sync::Mutex<BarrierTxState>>,
    pub(crate) site_id: SiteId,
    pub(crate) sub_id: domain::SubscribeId,
    pub(crate) dl1: DownloaderId,
    pub(crate) dl2: DownloaderId,
    pub(crate) url1: String,
    pub(crate) url2: String,
}

pub(crate) fn setup_r17_wanted_fixture(title1: &str, title2: &str) -> R17WantedFixture {
    let (bytes1, hash1) = minimal_torrent_bytes(title1, 4096);
    let (bytes2, hash2) = minimal_torrent_bytes(title2, 8192);
    let srv1 = start_torrent_server(bytes1);
    let srv2 = start_torrent_server(bytes2);
    let (tx1, tx1_state) = start_barrier_tx(hash1, false, false);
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
            name: "R17Tx2".into(),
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
        app,
        state,
        member_token: String::new(),
    };
    let url1 = srv1.url();
    let url2 = srv2.url();
    R17WantedFixture {
        _dir: dir,
        env,
        _srv1: srv1,
        _srv2: srv2,
        _tx1: tx1,
        _tx2: tx2,
        tx1_state,
        tx2_state,
        site_id,
        sub_id,
        dl1,
        dl2,
        url1,
        url2,
    }
}

pub(crate) async fn submit_with_config_change_rollback(
    f: &R17WantedFixture,
    key: &str,
    title: &str,
    enc: &str,
    next_dl: DownloaderId,
) -> String {
    {
        let mut g = f.tx2_state.lock().unwrap();
        g.torrents.clear();
        g.pause_after_add = true;
        g.add_entered.store(false, Ordering::SeqCst);
        g.release_add.store(false, Ordering::SeqCst);
    }
    let body = json!({
        "subscribe_id": f.sub_id.to_string(),
        "downloader_id": f.dl2.to_string(),
        "site_id": f.site_id.to_string(),
        "title": title,
        "download_url": enc,
        "size_bytes": 8192,
        "force": true
    });
    let app = f.env.app.clone();
    let key_owned = key.to_string();
    let task = tokio::spawn(async move {
        tower::ServiceExt::oneshot(
            app,
            req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &[("Idempotency-Key", key_owned.as_str())],
                Some(body),
            ),
        )
        .await
        .unwrap()
        .status()
    });
    let entered = f.tx2_state.lock().unwrap().add_entered.clone();
    let release = f.tx2_state.lock().unwrap().release_add.clone();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !entered.load(Ordering::SeqCst) {
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let mut sub = f
        .env
        .state
        .store()
        .get_subscribe(f.sub_id)
        .unwrap()
        .unwrap();
    sub.downloader_id = Some(next_dl);
    f.env.state.store().update_subscribe(&sub).unwrap();
    release.store(true, Ordering::SeqCst);
    assert_eq!(task.await.unwrap(), StatusCode::CONFLICT);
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
    ops.into_iter()
        .find(|o| o.idempotency_key == format!("manual-http:{key}"))
        .expect("rolled-back op must exist")
        .operation_id
}
