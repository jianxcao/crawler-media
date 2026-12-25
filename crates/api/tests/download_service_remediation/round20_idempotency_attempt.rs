use std::sync::atomic::Ordering;

use axum::http::StatusCode;
use serde_json::{Value, json};
use store::{DownloadOperationFilter, DownloadOperationState, DownloadOwnershipState};
use tower::ServiceExt;

use super::plugin_http_support::{TOKEN, req_json};
use super::round14_pending_lifecycle::{open_env_on_dir, snapshot_sqlite_dir};
use super::round16_wanted_settlement::{
    setup_r17_wanted_fixture, submit_with_config_change_rollback,
};

async fn read_json(resp: axum::response::Response) -> (StatusCode, Value) {
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

#[allow(clippy::too_many_arguments)]
async fn submit_manual(
    app: &axum::Router,
    key: &str,
    sub_id: domain::SubscribeId,
    dl_id: domain::DownloaderId,
    site_id: domain::SiteId,
    title: &str,
    enc: &str,
    size_bytes: u64,
) -> (StatusCode, Value) {
    read_json(
        app.clone()
            .oneshot(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &[("Idempotency-Key", key)],
                Some(json!({
                    "subscribe_id": sub_id.to_string(),
                    "downloader_id": dl_id.to_string(),
                    "site_id": site_id.to_string(),
                    "title": title,
                    "download_url": enc,
                    "size_bytes": size_bytes,
                    "force": true
                })),
            ))
            .await
            .unwrap(),
    )
    .await
}

#[tokio::test]
async fn client_key_with_rollback_suffix_is_independent() {
    // Order 1: A submits with "review#rb:1" first, then B ("review") rolls back and retries.
    {
        let f = setup_r17_wanted_fixture(
            "CrashShow.S01E01.1080p.WEB-DL",
            "CrashShow.S01E02.1080p.WEB-DL",
        );
        let enc_a = format!("{}/order1-a.torrent", f.url1);
        let enc_b = format!("{}/order1-b.torrent", f.url2);

        let (st_a, body_a) = submit_manual(
            &f.env.app,
            "review#rb:1",
            f.sub_id,
            f.dl1,
            f.site_id,
            "CrashShow.S01E01.1080p.WEB-DL",
            &enc_a,
            4096,
        )
        .await;
        assert_eq!(st_a, StatusCode::OK, "{body_a}");

        let b_op1_id = submit_with_config_change_rollback(
            &f,
            "review",
            "CrashShow.S01E02.1080p.WEB-DL",
            &enc_b,
            f.dl2,
        )
        .await;
        let store = f.env.state.store();
        let b_op1 = store
            .get_download_operation(&b_op1_id)
            .unwrap()
            .expect("B initial op");
        assert_eq!(
            store
                .get_download_ownership(f.dl2, &b_op1.ownership_tag)
                .unwrap()
                .unwrap()
                .ownership_state,
            DownloadOwnershipState::Deleted
        );

        // Retry B verbatim with "review": must NOT collide with A's "review#rb:1".
        {
            let mut g = f.tx2_state.lock().unwrap();
            g.pause_after_add = false;
            g.add_entered.store(false, Ordering::SeqCst);
            g.release_add.store(true, Ordering::SeqCst);
        }
        let (st_b2, body_b2) = submit_manual(
            &f.env.app,
            "review",
            f.sub_id,
            f.dl2,
            f.site_id,
            "CrashShow.S01E02.1080p.WEB-DL",
            &enc_b,
            8192,
        )
        .await;
        assert_eq!(st_b2, StatusCode::OK, "B retry must succeed: {body_b2}");
        assert_eq!(body_b2["data"]["ok"], true);

        // Replaying A verbatim still returns A's result on dl1.
        let (st_a2, body_a2) = submit_manual(
            &f.env.app,
            "review#rb:1",
            f.sub_id,
            f.dl1,
            f.site_id,
            "CrashShow.S01E01.1080p.WEB-DL",
            &enc_a,
            4096,
        )
        .await;
        assert_eq!(st_a2, StatusCode::OK, "{body_a2}");
        assert_eq!(body_a2, body_a);

        // Pending has one active entry for A (dl1) and one for B (dl2); tx2 has 1 task for B.
        let pending = store.load_pending(f.sub_id).unwrap();
        assert_eq!(pending.len(), 2);
        assert!(
            pending
                .iter()
                .any(|(_, p)| p.torrent.enclosure == enc_a && p.downloader_id == Some(f.dl1))
        );
        assert!(
            pending
                .iter()
                .any(|(_, p)| p.torrent.enclosure == enc_b && p.downloader_id == Some(f.dl2))
        );
        assert_eq!(f.tx2_state.lock().unwrap().torrents.len(), 1);
    }

    // Order 2: B ("rev2") completes rollback retry first, then A submits with "rev2#rb:1".
    {
        let f = setup_r17_wanted_fixture(
            "CrashShow.S01E01.1080p.WEB-DL",
            "CrashShow.S01E02.1080p.WEB-DL",
        );
        let enc_a = format!("{}/order2-a.torrent", f.url1);
        let enc_b = format!("{}/order2-b.torrent", f.url2);

        let b_op1_id = submit_with_config_change_rollback(
            &f,
            "rev2",
            "CrashShow.S01E02.1080p.WEB-DL",
            &enc_b,
            f.dl2,
        )
        .await;
        {
            let mut g = f.tx2_state.lock().unwrap();
            g.pause_after_add = false;
            g.add_entered.store(false, Ordering::SeqCst);
            g.release_add.store(true, Ordering::SeqCst);
        }
        let (st_b2, body_b2) = submit_manual(
            &f.env.app,
            "rev2",
            f.sub_id,
            f.dl2,
            f.site_id,
            "CrashShow.S01E02.1080p.WEB-DL",
            &enc_b,
            8192,
        )
        .await;
        assert_eq!(st_b2, StatusCode::OK, "{body_b2}");

        let (st_a, body_a) = submit_manual(
            &f.env.app,
            "rev2#rb:1",
            f.sub_id,
            f.dl1,
            f.site_id,
            "CrashShow.S01E01.1080p.WEB-DL",
            &enc_a,
            4096,
        )
        .await;
        assert_eq!(
            st_a,
            StatusCode::OK,
            "A with rev2#rb:1 must succeed independently after B retried: {body_a}"
        );
        assert_eq!(body_a["data"]["ok"], true);

        let store = f.env.state.store();
        let ops = store
            .list_download_operations(
                &DownloadOperationFilter {
                    subscribe_id: Some(f.sub_id),
                    ..Default::default()
                },
                None,
                Some(20),
            )
            .unwrap()
            .items;
        let b_ops: Vec<_> = ops
            .iter()
            .filter(|o| o.idempotency_key == "manual-http:rev2")
            .collect();
        let a_ops: Vec<_> = ops
            .iter()
            .filter(|o| o.idempotency_key == "manual-http:rev2#rb:1")
            .collect();
        assert_eq!(b_ops.len(), 2, "B should have attempt 0 and attempt 1");
        assert!(b_ops.iter().any(|o| o.operation_id == b_op1_id));
        assert_eq!(a_ops.len(), 1, "A should have its own single operation");
        assert_eq!(store.load_pending(f.sub_id).unwrap().len(), 2);
        assert_eq!(f.tx2_state.lock().unwrap().torrents.len(), 1);
    }
}

#[tokio::test]
async fn rollback_replay_boundaries_conflict_restart_concurrency_and_superseded_key() {
    let f = setup_r17_wanted_fixture(
        "CrashShow.S01E01.1080p.WEB-DL",
        "CrashShow.S01E02.1080p.WEB-DL",
    );
    let enc_a = format!("{}/bound-a.torrent", f.url1);
    let enc_b = format!("{}/bound-b.torrent", f.url2);

    // 1) Roll back B on key "rb-bound", then verify changed payload on same key still returns 400 conflict.
    let b_op0_id = submit_with_config_change_rollback(
        &f,
        "rb-bound",
        "CrashShow.S01E02.1080p.WEB-DL",
        &enc_b,
        f.dl2,
    )
    .await;
    {
        let mut g = f.tx2_state.lock().unwrap();
        g.pause_after_add = false;
        g.add_entered.store(false, Ordering::SeqCst);
        g.release_add.store(true, Ordering::SeqCst);
    }
    let (st_conflict, body_conflict) = submit_manual(
        &f.env.app,
        "rb-bound",
        f.sub_id,
        f.dl2,
        f.site_id,
        "CrashShow.S01E02.1080p.WEB-DL",
        &enc_b,
        999_999,
    )
    .await;
    assert_eq!(st_conflict, StatusCode::BAD_REQUEST, "{body_conflict}");
    assert_eq!(body_conflict["error"]["code"], "downloader.add_failed");
    assert!(f.tx2_state.lock().unwrap().torrents.is_empty());

    // 2) Reopen Store after rollback and fire 4 concurrent identical retries of B -> single new attempt & single remote task.
    let snap = tempfile::tempdir_in("/tmp").unwrap();
    snapshot_sqlite_dir(&f._dir.path().join("data"), snap.path());
    let policy = net_guard::TargetPolicy::production()
        .with_test_loopback_socket(f._srv1.addr())
        .with_test_loopback_socket(f._srv2.addr());
    let (reopened_state, reopened_app) = open_env_on_dir(snap.path(), policy);

    let mut handles = Vec::new();
    for _ in 0..4 {
        let app_c = reopened_app.clone();
        let enc_c = enc_b.clone();
        let (sub_id, dl2, site_id) = (f.sub_id, f.dl2, f.site_id);
        handles.push(tokio::spawn(async move {
            submit_manual(
                &app_c,
                "rb-bound",
                sub_id,
                dl2,
                site_id,
                "CrashShow.S01E02.1080p.WEB-DL",
                &enc_c,
                8192,
            )
            .await
        }));
    }
    let mut ok_count = 0usize;
    for h in handles {
        let (st, body) = h.await.unwrap();
        assert!(
            st == StatusCode::OK
                || (st == StatusCode::SERVICE_UNAVAILABLE
                    && matches!(
                        body["error"]["code"].as_str(),
                        Some("downloader.unavailable" | "runtime.busy")
                    )),
            "concurrent identical retry must succeed or return retryable 503: {st} {body}"
        );
        if st == StatusCode::OK {
            ok_count += 1;
        }
    }
    assert!(ok_count >= 1, "at least one concurrent retry must succeed");
    let (st_after, body_after) = submit_manual(
        &reopened_app,
        "rb-bound",
        f.sub_id,
        f.dl2,
        f.site_id,
        "CrashShow.S01E02.1080p.WEB-DL",
        &enc_b,
        8192,
    )
    .await;
    assert_eq!(st_after, StatusCode::OK, "{body_after}");
    let mut b_ops: Vec<_> = reopened_state
        .store()
        .list_download_operations(
            &DownloadOperationFilter {
                subscribe_id: Some(f.sub_id),
                ..Default::default()
            },
            None,
            Some(20),
        )
        .unwrap()
        .items
        .into_iter()
        .filter(|o| o.idempotency_key == "manual-http:rb-bound")
        .collect();
    b_ops.sort_by_key(|o| o.attempt);
    assert_eq!(
        b_ops.len(),
        2,
        "concurrent retries must allocate exactly one new attempt"
    );
    assert_eq!(b_ops[0].operation_id, b_op0_id);
    assert_eq!(b_ops[0].attempt, 0);
    assert_eq!(b_ops[1].attempt, 1);
    assert_eq!(b_ops[1].state, DownloadOperationState::Submitted);
    assert_eq!(f.tx2_state.lock().unwrap().torrents.len(), 1);

    // 3) Independent client key containing "#superseded:" stays isolated from a retried failed operation.
    let failed_key = "r20-fail-key";
    let (st_fail, _) = submit_manual(
        &reopened_app,
        failed_key,
        f.sub_id,
        f.dl1,
        f.site_id,
        "CrashShow.S01E01.1080p.WEB-DL",
        "http://127.0.0.1:9/unallowed.torrent",
        4096,
    )
    .await;
    assert_ne!(st_fail, StatusCode::OK);
    let failed_op0 = reopened_state
        .store()
        .get_download_operation_by_idempotency(
            &format!(
                "user:{}",
                reopened_state.store().list_users().unwrap()[0].id
            ),
            &format!("manual-http:{failed_key}"),
        )
        .unwrap()
        .expect("failed attempt 0 must be persisted");
    assert_eq!(failed_op0.state, DownloadOperationState::Failed);
    assert_eq!(failed_op0.attempt, 0);

    let superseded_client_key = format!("{failed_key}#superseded:{}", failed_op0.operation_id);
    let (st_sup, body_sup) = submit_manual(
        &reopened_app,
        &superseded_client_key,
        f.sub_id,
        f.dl1,
        f.site_id,
        "CrashShow.S01E01.1080p.WEB-DL",
        &enc_a,
        4096,
    )
    .await;
    assert_eq!(
        st_sup,
        StatusCode::OK,
        "client key with #superseded: must be independent: {body_sup}"
    );
    let sup_op = reopened_state
        .store()
        .get_download_operation_by_idempotency(
            &format!(
                "user:{}",
                reopened_state.store().list_users().unwrap()[0].id
            ),
            &format!("manual-http:{superseded_client_key}"),
        )
        .unwrap()
        .expect("independent #superseded: key op");
    assert_eq!(sup_op.attempt, 0);
    assert_eq!(sup_op.state, DownloadOperationState::Submitted);
    assert_ne!(sup_op.operation_id, failed_op0.operation_id);
    let orig_failed = reopened_state
        .store()
        .get_download_operation(&failed_op0.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        orig_failed.idempotency_key,
        format!("manual-http:{failed_key}")
    );
    assert_eq!(orig_failed.attempt, 0);
    assert_eq!(orig_failed.state, DownloadOperationState::Failed);
}
