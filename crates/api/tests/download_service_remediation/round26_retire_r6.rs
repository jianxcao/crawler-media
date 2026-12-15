//! Round 26 Item 6: replay pending backfill must re-verify live operation state inside Subscribe tx.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use domain::Torrent;
use serde_json::json;
use store::{
    AcceptDownloadOperationInput, DownloadOperationState, DownloadOwnershipState,
    DownloadProvenanceKind, PendingDownload, ReconcileDownloadOperationInput,
    RecordDownloadOwnershipInput, ReplayedPendingInput, ReplayedPendingOutcome,
    TransitionDownloadOperationInput,
};
use tower::ServiceExt;

use super::super::lifecycle::FakeServer;
use super::super::plugin_http_support::{TOKEN, req_json};
use super::super::round14_pending_lifecycle::seed_r14_sub;
use super::super::round16_wanted_settlement::fixture::start_torrent_server;
use super::super::round21_downloader_retirement::read_json;
use super::super::round21_downloader_retirement::round23_delete_target_and_admission::setup_dynamic_two_tx_fixture;
use super::super::support::minimal_torrent_bytes;

#[allow(clippy::too_many_arguments)]
fn seed_op_in_state(
    store: &api::Store,
    dl_id: domain::DownloaderId,
    site_id: domain::SiteId,
    sub_id: domain::SubscribeId,
    op_id: &str,
    idem_key: &str,
    enc: &str,
    hash: Option<&str>,
    target: DownloadOperationState,
    submitted_at: Option<i64>,
) -> store::DownloadOperationRecord {
    let acc = store
        .accept_download_operation(&AcceptDownloadOperationInput {
            operation_id: op_id.into(),
            idempotency_key: idem_key.into(),
            source_kind: "manual".into(),
            subscribe_id: Some(sub_id),
            plugin_id: None,
            subject: "user:test".into(),
            cause_id: "r26-r6".into(),
            site_id: Some(site_id),
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            enclosure: enc.into(),
            ownership_tag: format!("cm-op:{op_id}"),
            info_hash: hash.map(str::to_string),
            bytes_digest: Some(format!("dig-{op_id}")),
            verified_bytes: Some(4096),
            request_digest: format!("req-{idem_key}"),
            now_utc: 1_700_000_000,
        })
        .unwrap();
    let sub = store
        .transition_download_operation(&TransitionDownloadOperationInput {
            operation_id: acc.operation.operation_id,
            expected_revision: acc.operation.revision,
            next_state: DownloadOperationState::Submitting,
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            submit_tags: None,
            requested_paused: None,
            info_hash: hash.map(str::to_string),
            bytes_digest: Some(format!("dig-{op_id}")),
            verified_bytes: Some(4096),
            outcome_code: None,
            error_message: None,
            submitted_at: None,
            now_utc: 1_700_000_001,
        })
        .unwrap();
    store
        .transition_download_operation(&TransitionDownloadOperationInput {
            operation_id: sub.operation_id,
            expected_revision: sub.revision,
            next_state: target,
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            submit_tags: None,
            requested_paused: None,
            info_hash: hash.map(str::to_string),
            bytes_digest: Some(format!("dig-{op_id}")),
            verified_bytes: Some(4096),
            outcome_code: None,
            error_message: (target == DownloadOperationState::Unknown).then(|| "unknown".into()),
            submitted_at,
            now_utc: 1_700_000_002,
        })
        .unwrap()
}

fn make_torrent(site_id: domain::SiteId, enc: &str) -> Torrent {
    Torrent {
        id: None,
        site_id,
        title: "CrashShow.S01E01.1080p.WEB-DL".into(),
        enclosure: enc.into(),
        size_bytes: Some(4096),
        seeders: Some(10),
        free: false,
        free_2x: false,
        free_until: None,
        hr: Some(false),
        imdb_id: None,
        leechers: None,
        snatched: None,
        upload_time: None,
        detail_url: None,
        category: None,
        poster_url: None,
    }
}

type RecordedTorrents = Arc<Mutex<Vec<(i64, String, Vec<String>)>>>;

fn start_fail_once_tx(title: &'static str, hash: String) -> (FakeServer, RecordedTorrents) {
    let fail_add_once = Arc::new(AtomicBool::new(true));
    let torrents = Arc::new(Mutex::new(Vec::<(i64, String, Vec<String>)>::new()));
    let torrents_c = torrents.clone();
    let srv = FakeServer::start(move |req, stream| {
        let body_str = String::from_utf8_lossy(&req.body);
        if body_str.contains("torrent-add") && fail_add_once.swap(false, Ordering::SeqCst) {
            return;
        }
        let body = if body_str.contains("session-get") {
            r#"{"result":"success","arguments":{"rpc-version":17,"version":"4.0.6"}}"#.to_string()
        } else if body_str.contains("torrent-add") {
            let labels: Vec<String> = serde_json::from_slice::<serde_json::Value>(&req.body)
                .ok()
                .and_then(|v| v.get("arguments")?.get("labels")?.as_array().cloned())
                .unwrap_or_default()
                .into_iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect();
            let mut g = torrents_c.lock().unwrap();
            let id = g.len() as i64 + 1;
            g.push((id, hash.clone(), labels));
            json!({"result":"success","arguments":{"torrent-added":{"id":id,"hashString":hash}}})
                .to_string()
        } else if body_str.contains("torrent-get") {
            let g = torrents_c.lock().unwrap();
            let list: Vec<_> = g
                .iter()
                .map(|(id, h, labels)| {
                    json!({
                        "id": id, "hashString": h, "name": title, "downloadDir": "/downloads",
                        "status": 6, "error": 0, "percentDone": 1.0, "totalSize": 4096, "labels": labels
                    })
                })
                .collect();
            json!({"result":"success","arguments":{"torrents":list}}).to_string()
        } else {
            r#"{"result":"success","arguments":{}}"#.to_string()
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: s-r26\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    });
    (srv, torrents)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round26_replay_does_not_restore_failed_pending() {
    let f = setup_dynamic_two_tx_fixture();
    let store = f.state.store();
    let op = seed_op_in_state(
        store.as_ref(),
        f.dl_a,
        f.site_id,
        f.sub_id,
        "r26-r6-u1",
        "ik-r26-r6-u1",
        &f.enc,
        None,
        DownloadOperationState::Unknown,
        None,
    );
    let stale_pending = PendingDownload {
        torrent: make_torrent(f.site_id, &f.enc),
        release_override: None,
        downloader_id: Some(f.dl_a),
        submitted_at: Some(0),
    };
    assert_eq!(
        store
            .ensure_replayed_pending_submission(&ReplayedPendingInput {
                subscribe_id: f.sub_id,
                score: 10,
                pending: &stale_pending,
                info_hash: None,
                operation_id: Some(&op.operation_id),
                is_unknown: true,
                submitted_at: 0,
            })
            .unwrap(),
        ReplayedPendingOutcome::Inserted
    );
    store
        .reconcile_download_operation(&ReconcileDownloadOperationInput {
            operation_id: op.operation_id.clone(),
            expected_revision: op.revision,
            resolved_state: DownloadOperationState::Failed,
            info_hash: None,
            session_id: None,
            task_instance_id: None,
            outcome_code: Some("reconcile_absent".into()),
            error_message: Some("remote absent".into()),
            ownership: None,
            boost_task_fact: None,
            settle_subscribe_pending: true,
            now_utc: 1_700_000_010,
        })
        .unwrap();
    assert!(store.load_pending(f.sub_id).unwrap().is_empty());

    assert_eq!(
        store
            .ensure_replayed_pending_submission(&ReplayedPendingInput {
                subscribe_id: f.sub_id,
                score: 10,
                pending: &stale_pending,
                info_hash: None,
                operation_id: Some(&op.operation_id),
                is_unknown: true,
                submitted_at: 0,
            })
            .unwrap(),
        ReplayedPendingOutcome::StaleOperation
    );
    assert_eq!(
        store
            .get_download_operation(&op.operation_id)
            .unwrap()
            .unwrap()
            .state,
        DownloadOperationState::Failed
    );
    assert!(store.load_pending(f.sub_id).unwrap().is_empty());

    // Normal replay of valid Submitted op restores lost pending and preserves terminal state.
    let enc_ok = "https://pt.example/r26-r6-ok.torrent";
    let op_ok = seed_op_in_state(
        store.as_ref(),
        f.dl_a,
        f.site_id,
        f.sub_id,
        "r26-r6-ok",
        "ik-r26-r6-ok",
        enc_ok,
        Some(&f.hash),
        DownloadOperationState::Submitted,
        Some(1_700_000_123),
    );
    let ok_pending = PendingDownload {
        torrent: make_torrent(f.site_id, enc_ok),
        release_override: None,
        downloader_id: Some(f.dl_a),
        submitted_at: Some(1_700_000_123),
    };
    let ok_input = ReplayedPendingInput {
        subscribe_id: f.sub_id,
        score: 10,
        pending: &ok_pending,
        info_hash: Some(&f.hash),
        operation_id: Some(&op_ok.operation_id),
        is_unknown: false,
        submitted_at: 1_700_000_123,
    };
    assert_eq!(
        store.ensure_replayed_pending_submission(&ok_input).unwrap(),
        ReplayedPendingOutcome::Inserted
    );
    store
        .mark_pending_imported(f.sub_id, &[enc_ok.to_string()])
        .unwrap();
    assert_eq!(
        store.ensure_replayed_pending_submission(&ok_input).unwrap(),
        ReplayedPendingOutcome::PreservedTerminal
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round26_http_admit_replay_barrier_does_not_restore_failed_pending() {
    struct StaticHtmlFetcher(String);
    impl indexer::Fetcher for StaticHtmlFetcher {
        fn fetch(&self, _: &indexer::FetchRequest) -> Result<String, indexer::IndexerError> {
            Ok(self.0.clone())
        }
    }
    let title = "CrashShow.S01E01.1080p.WEB-DL";
    let (t_bytes, hash) = minimal_torrent_bytes(title, 4096);
    let srv_t = start_torrent_server(t_bytes);
    let enc = format!("{}/r26-admit.torrent", srv_t.url());
    let html = format!(
        r#"<!DOCTYPE html><html><body><table class="torrents"><tr class="torrent"><td><a class="name" title="{title}" href="details.php?id=1">x</a></td><td><a class="download" href="{enc}"></a></td><td class="size">4.00 GB</td><td class="seeders">42</td><td class="leechers">7</td><td class="snatched">180</td><td class="upload_time">2024-01-15 08:30</td><td class="category">TV</td></tr></table></body></html>"#
    );
    let (tx_srv, torrents) = start_fail_once_tx(title, hash);

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let data_dir = dir.path().join("data");
    let store = Arc::new(api::Store::open(&data_dir).unwrap());
    let dl_id = domain::DownloaderId::new();
    let site_id = domain::SiteId::new();
    let dyn_dl = Arc::new(api::DynamicDownloader::new(
        store.clone(),
        api::DownloaderEnv::default(),
        &data_dir,
    ));
    let policy = net_guard::TargetPolicy::production().with_test_loopback_socket(srv_t.addr());

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let entered_tx = Mutex::new(Some(entered_tx));
    let release_rx = Mutex::new(release_rx);
    let arm_barrier = Arc::new(AtomicBool::new(false));
    let arm_c = arm_barrier.clone();

    let state = api::ApiState::new_arc(
        store.clone(),
        TOKEN.into(),
        indexer::RegistrySnapshot::builtin().unwrap(),
        Arc::new(StaticHtmlFetcher(html)),
        dyn_dl,
    )
    .unwrap()
    .with_plugin_http_policy_override(policy)
    .with_admit_replay_before_pending_barrier(Arc::new(move || {
        if arm_c.load(Ordering::SeqCst) {
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10));
        }
    }));
    let sub_id = seed_r14_sub(&store, site_id, dl_id, &tx_srv.url());
    let mut site_row = store.get_site(site_id).unwrap().unwrap();
    site_row.url = srv_t.url();
    site_row.profile_id = "demo".into();
    store
        .save_site(&site_row, store::ManualCredentialWrite::Unchanged)
        .unwrap();
    let app = api::router(state.clone());
    let body = json!({ "subscribe_id": sub_id.to_string(), "enclosure": enc });
    let key = [("idempotency-key", "r26-admit-k")];

    let (st1, b1) = read_json(
        app.clone()
            .oneshot(req_json(
                "POST",
                "/api/v1/search/admit",
                Some(TOKEN),
                &key,
                Some(body.clone()),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st1, StatusCode::OK, "Unknown admit returns 200: {b1}");
    let subject = format!("user:{}", store.list_users().unwrap()[0].id);
    let op = store
        .get_download_operation_by_idempotency(&subject, "admit-http:r26-admit-k")
        .unwrap()
        .unwrap();
    assert_eq!(op.state, DownloadOperationState::Unknown);

    arm_barrier.store(true, Ordering::SeqCst);
    let app_c = app.clone();
    let body_c = body.clone();
    let replay_h = tokio::spawn(async move {
        read_json(
            app_c
                .oneshot(req_json(
                    "POST",
                    "/api/v1/search/admit",
                    Some(TOKEN),
                    &key,
                    Some(body_c),
                ))
                .await
                .unwrap(),
        )
        .await
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("admit replay should hit barrier");
    store
        .reconcile_download_operation(&ReconcileDownloadOperationInput {
            operation_id: op.operation_id.clone(),
            expected_revision: op.revision,
            resolved_state: DownloadOperationState::Failed,
            info_hash: None,
            session_id: None,
            task_instance_id: None,
            outcome_code: Some("reconcile_absent".into()),
            error_message: Some("absent".into()),
            ownership: None,
            boost_task_fact: None,
            settle_subscribe_pending: true,
            now_utc: 1_700_000_050,
        })
        .unwrap();
    assert!(store.load_pending(sub_id).unwrap().is_empty());
    let _ = release_tx.send(());

    let (st_stale, b_stale) = replay_h.await.unwrap();
    assert_eq!(
        st_stale,
        StatusCode::CONFLICT,
        "stale admit replay must return 409: {b_stale}"
    );
    assert_eq!(
        store
            .get_download_operation(&op.operation_id)
            .unwrap()
            .unwrap()
            .state,
        DownloadOperationState::Failed
    );
    assert!(store.load_pending(sub_id).unwrap().is_empty());
    assert!(torrents.lock().unwrap().is_empty());

    arm_barrier.store(false, Ordering::SeqCst);
    let (st_retry, b_retry) = read_json(
        app.oneshot(req_json(
            "POST",
            "/api/v1/search/admit",
            Some(TOKEN),
            &key,
            Some(body),
        ))
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(
        st_retry,
        StatusCode::OK,
        "fresh retry after Failed must succeed: {b_retry}"
    );
    assert_eq!(torrents.lock().unwrap().len(), 1);
    assert!(
        store.load_pending(sub_id).unwrap()[0]
            .1
            .submitted_at
            .is_some()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round26_replay_state_transitions_and_controls() {
    let f = setup_dynamic_two_tx_fixture();
    let store = f.state.store();

    // 1. Unknown -> Submitted before replay backfill -> uses persisted submitted_at & info_hash.
    let enc_s = "https://pt.example/r26-r6-u2s.torrent";
    let op_u2s = seed_op_in_state(
        store.as_ref(),
        f.dl_a,
        f.site_id,
        f.sub_id,
        "r26-r6-u2s",
        "ik-r26-r6-u2s",
        enc_s,
        None,
        DownloadOperationState::Unknown,
        None,
    );
    store
        .reconcile_download_operation(&ReconcileDownloadOperationInput {
            operation_id: op_u2s.operation_id.clone(),
            expected_revision: op_u2s.revision,
            resolved_state: DownloadOperationState::Submitted,
            info_hash: Some(f.hash.clone()),
            session_id: None,
            task_instance_id: None,
            outcome_code: Some("reconcile_present".into()),
            error_message: None,
            ownership: None,
            boost_task_fact: None,
            settle_subscribe_pending: false,
            now_utc: 1_700_000_777,
        })
        .unwrap();
    let stale_u = PendingDownload {
        torrent: make_torrent(f.site_id, enc_s),
        release_override: None,
        downloader_id: None,
        submitted_at: Some(0),
    };
    assert_eq!(
        store
            .ensure_replayed_pending_submission(&ReplayedPendingInput {
                subscribe_id: f.sub_id,
                score: 10,
                pending: &stale_u,
                info_hash: None,
                operation_id: Some(&op_u2s.operation_id),
                is_unknown: true,
                submitted_at: 0,
            })
            .unwrap(),
        ReplayedPendingOutcome::Inserted
    );
    let rows = store.load_pending(f.sub_id).unwrap();
    assert_eq!(rows[0].1.submitted_at, Some(1_700_000_777));
    assert_eq!(rows[0].1.downloader_id, Some(f.dl_a));
    assert_eq!(
        store
            .load_pending_info_hashes(f.sub_id)
            .unwrap()
            .get(enc_s)
            .map(String::as_str),
        Some(f.hash.as_str())
    );

    // 2. Another round owns the same enclosure -> AlreadyActive without overwriting.
    let op_other = seed_op_in_state(
        store.as_ref(),
        f.dl_a,
        f.site_id,
        f.sub_id,
        "r26-r6-other",
        "ik-r26-r6-other",
        enc_s,
        Some(&f.hash),
        DownloadOperationState::Submitted,
        Some(1_700_000_999),
    );
    assert_eq!(
        store
            .ensure_replayed_pending_submission(&ReplayedPendingInput {
                subscribe_id: f.sub_id,
                score: 10,
                pending: &stale_u,
                info_hash: Some(&f.hash),
                operation_id: Some(&op_other.operation_id),
                is_unknown: false,
                submitted_at: 1_700_000_999,
            })
            .unwrap(),
        ReplayedPendingOutcome::AlreadyActive
    );
    assert_eq!(
        store.load_pending(f.sub_id).unwrap()[0].1.submitted_at,
        Some(1_700_000_777)
    );

    // 3. Rolled-back/deleted ownership & superseded attempt -> StaleOperation.
    let enc_sup = "https://pt.example/r26-r6-sup.torrent";
    let op_a0 = seed_op_in_state(
        store.as_ref(),
        f.dl_a,
        f.site_id,
        f.sub_id,
        "r26-r6-a0",
        "ik-r26-r6-sup",
        enc_sup,
        Some(&f.hash),
        DownloadOperationState::Submitted,
        Some(1_700_000_200),
    );
    store
        .record_download_ownership(&RecordDownloadOwnershipInput {
            downloader_id: f.dl_a,
            ownership_tag: op_a0.ownership_tag.clone(),
            info_hash: Some(f.hash.clone()),
            operation_id: op_a0.operation_id.clone(),
            subscribe_id: Some(f.sub_id),
            plugin_id: None,
            subject: op_a0.subject.clone(),
            site_id: Some(f.site_id),
            enclosure: enc_sup.into(),
            ownership_state: DownloadOwnershipState::Deleted,
            provenance_kind: DownloadProvenanceKind::CreatedFresh,
            verified_bytes: Some(4096),
            bytes_digest: op_a0.bytes_digest.clone(),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            fresh_creation_proof: None,
            now_utc: 1_700_000_210,
        })
        .unwrap();
    let sup_pending = PendingDownload {
        torrent: make_torrent(f.site_id, enc_sup),
        release_override: None,
        downloader_id: Some(f.dl_a),
        submitted_at: Some(1_700_000_200),
    };
    let sup_in = ReplayedPendingInput {
        subscribe_id: f.sub_id,
        score: 10,
        pending: &sup_pending,
        info_hash: Some(&f.hash),
        operation_id: Some(&op_a0.operation_id),
        is_unknown: false,
        submitted_at: 1_700_000_200,
    };
    assert_eq!(
        store.ensure_replayed_pending_submission(&sup_in).unwrap(),
        ReplayedPendingOutcome::StaleOperation
    );
    let acc_a1 = store
        .accept_or_retry_download_operation_after(
            &AcceptDownloadOperationInput {
                operation_id: "r26-r6-a1".into(),
                idempotency_key: "ik-r26-r6-sup".into(),
                source_kind: "manual".into(),
                subscribe_id: Some(f.sub_id),
                plugin_id: None,
                subject: "user:test".into(),
                cause_id: "r26-r6".into(),
                site_id: Some(f.site_id),
                downloader_id: Some(f.dl_a),
                endpoint_fingerprint: None,
                enclosure: enc_sup.into(),
                ownership_tag: "cm-op:r26-r6-a1".into(),
                info_hash: Some(f.hash.clone()),
                bytes_digest: Some("dig-r26-r6-a1".into()),
                verified_bytes: Some(4096),
                request_digest: "req-ik-r26-r6-sup".into(),
                now_utc: 1_700_000_215,
            },
            Some(&op_a0.operation_id),
            None,
        )
        .unwrap();
    assert!(!acc_a1.replayed && acc_a1.operation.attempt == 1);
    assert_eq!(
        store.ensure_replayed_pending_submission(&sup_in).unwrap(),
        ReplayedPendingOutcome::StaleOperation
    );

    // 4. Retired downloader replay -> StaleOperation.
    let enc_ret = "https://pt.example/r26-r6-ret.torrent";
    let op_ret = seed_op_in_state(
        store.as_ref(),
        f.dl_a,
        f.site_id,
        f.sub_id,
        "r26-r6-ret",
        "ik-r26-r6-ret",
        enc_ret,
        Some(&f.hash),
        DownloadOperationState::Submitted,
        Some(1_700_000_300),
    );
    store
        .retire_deleted_downloader_records(f.dl_a, 1_700_000_350)
        .unwrap();
    let ret_pending = PendingDownload {
        torrent: make_torrent(f.site_id, enc_ret),
        release_override: None,
        downloader_id: Some(f.dl_a),
        submitted_at: Some(1_700_000_300),
    };
    assert_eq!(
        store
            .ensure_replayed_pending_submission(&ReplayedPendingInput {
                subscribe_id: f.sub_id,
                score: 10,
                pending: &ret_pending,
                info_hash: Some(&f.hash),
                operation_id: Some(&op_ret.operation_id),
                is_unknown: false,
                submitted_at: 1_700_000_300,
            })
            .unwrap(),
        ReplayedPendingOutcome::StaleOperation
    );
}
