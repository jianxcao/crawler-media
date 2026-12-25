//! Round 23 Item 3 TDD: remote task deletion (`delete_task` and `remove_task`) shares
//! per-downloader admission with config retirement (`delete_downloader`), preventing
//! `downloader_retired_at` from racing ahead of an in-flight `torrent-remove` and blocking
//! task deletes from hitting a retiring downloader endpoint.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use serde_json::json;
use store::{
    AcceptDownloadOperationInput, DownloadOperationState, TransitionDownloadOperationInput,
};
use tower::ServiceExt;

use super::super::plugin_http_support::{TOKEN, req_json};
use super::round23_delete_target_and_admission::{
    RemoveBarrierTxState, setup_dynamic_two_tx_fixture, wait_until_remove_entered,
};
use super::{read_json, submit_manual_routed};

fn wait_until_get_entered(state: &Arc<Mutex<RemoveBarrierTxState>>) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !state.lock().unwrap().get_entered.load(Ordering::SeqCst) {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for torrent-get RPC"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_delete_and_config_retirement_exclude_each_other_and_preserve_replay() {
    let f = setup_dynamic_two_tx_fixture();
    let title = "CrashShow.S01E01.1080p.WEB-DL";
    // Route subscription via default downloader (no pinned downloader_id on sub/site).
    let mut sub = f.state.store().get_subscribe(f.sub_id).unwrap().unwrap();
    sub.downloader_id = None;
    f.state.store().update_subscribe(&sub).unwrap();
    let mut site = f.state.store().get_site(f.site_id).unwrap().unwrap();
    site.downloader_id = None;
    f.state
        .store()
        .save_site(&site, store::ManualCredentialWrite::Unchanged)
        .unwrap();

    // 1. Deliver K to A (current default).
    let (st1, b1) = submit_manual_routed(
        &f.app, "r23-i3-k", f.sub_id, None, f.site_id, title, &f.enc, 4096,
    )
    .await;
    assert_eq!(st1, StatusCode::OK, "submit K to A: {b1}");
    assert_eq!(f.tx_a_state.lock().unwrap().torrents.len(), 1);
    assert_eq!(f.tx_b_state.lock().unwrap().torrents.len(), 0);

    // 2. Start deleting the task on A and pause A inside `torrent-remove`.
    f.tx_a_state
        .lock()
        .unwrap()
        .pause_remove
        .store(true, Ordering::SeqCst);
    let del_task_app = f.app.clone();
    let del_task_url = format!(
        "/api/v1/downloaders/tasks/{}?delete_files=false&downloader_id={}",
        f.hash, f.dl_a
    );
    let del_task = tokio::spawn(async move {
        read_json(
            del_task_app
                .oneshot(req_json("DELETE", &del_task_url, Some(TOKEN), &[], None))
                .await
                .unwrap(),
        )
        .await
    });
    wait_until_remove_entered(&f.tx_a_state);

    // 3. While A is deleting the task, retiring A MUST fail with retryable 503 and keep A intact;
    //    meanwhile operations on B MUST succeed immediately.
    let (st_retire_busy, b_retire_busy) = read_json(
        f.app
            .clone()
            .oneshot(req_json(
                "DELETE",
                &format!("/api/v1/downloaders/{}", f.dl_a),
                Some(TOKEN),
                &[],
                None,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        st_retire_busy,
        StatusCode::SERVICE_UNAVAILABLE,
        "retiring A during in-flight task delete must return retryable 503: {b_retire_busy}"
    );
    assert!(
        f.state.store().get_downloader(f.dl_a).unwrap().is_some(),
        "A config must remain intact after 503"
    );

    let (st_b_op, b_b_op) = read_json(
        f.app
            .clone()
            .oneshot(req_json(
                "DELETE",
                &format!(
                    "/api/v1/downloaders/tasks/0000000000000000000000000000000000000000?downloader_id={}",
                    f.dl_b
                ),
                Some(TOKEN),
                &[],
                None,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        st_b_op,
        StatusCode::OK,
        "B must remain usable while A waits on torrent-remove: {b_b_op}"
    );

    // 4. Release A's torrent-remove -> completes 200. Then promote B to default and retire A -> 200.
    f.tx_a_state
        .lock()
        .unwrap()
        .release_remove
        .store(true, Ordering::SeqCst);
    let (st_dt, b_dt) = del_task.await.unwrap();
    assert_eq!(st_dt, StatusCode::OK, "task delete A: {b_dt}");

    let (st_patch, _) = read_json(
        f.app
            .clone()
            .oneshot(req_json(
                "PATCH",
                &format!("/api/v1/downloaders/{}", f.dl_b),
                Some(TOKEN),
                &[],
                Some(json!({ "is_default": true })),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_patch, StatusCode::OK);

    let (st_retire_ok, b_retire_ok) = read_json(
        f.app
            .clone()
            .oneshot(req_json(
                "DELETE",
                &format!("/api/v1/downloaders/{}", f.dl_a),
                Some(TOKEN),
                &[],
                None,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        st_retire_ok,
        StatusCode::OK,
        "retire A after task delete: {b_retire_ok}"
    );

    // 5. Replaying K now retries on B (attempt=1) so B gets 1 torrent instead of silently returning 200 with 0 tasks!
    let (st_replay, b_replay) = submit_manual_routed(
        &f.app, "r23-i3-k", f.sub_id, None, f.site_id, title, &f.enc, 4096,
    )
    .await;
    assert_eq!(st_replay, StatusCode::OK, "replay K onto B: {b_replay}");
    assert_eq!(f.tx_a_state.lock().unwrap().torrents.len(), 0);
    assert_eq!(
        f.tx_b_state.lock().unwrap().torrents.len(),
        1,
        "replaying K after explicit task delete + A retirement must deliver onto B"
    );
    let subject = format!("user:{}", f.state.store().list_users().unwrap()[0].id);
    let latest = f
        .state
        .store()
        .get_download_operation_by_idempotency(&subject, "manual-http:r23-i3-k")
        .unwrap()
        .unwrap();
    assert_eq!(latest.attempt, 1);
    assert_eq!(latest.downloader_id, Some(f.dl_b));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retirement_in_progress_blocks_task_delete_and_remove_task_without_rpc() {
    let f = setup_dynamic_two_tx_fixture();
    let title = "CrashShow.S01E01.1080p.WEB-DL";
    let (st1, _) = submit_manual_routed(
        &f.app,
        "r23-i3-sym",
        f.sub_id,
        Some(f.dl_a),
        f.site_id,
        title,
        &f.enc,
        4096,
    )
    .await;
    assert_eq!(st1, StatusCode::OK);

    // Seed an Unknown op on A so DELETE /api/v1/downloaders/{A} enters torrent-get while holding
    // exclusive DownloaderDeleteGuard(A).
    let now = 1_700_000_000;
    let accepted = f
        .state
        .store()
        .accept_or_retry_download_operation_after(
            &AcceptDownloadOperationInput {
                operation_id: "op-r23-sym-unknown".into(),
                idempotency_key: "r23-sym-unknown".into(),
                source_kind: "manual".into(),
                subscribe_id: None,
                plugin_id: None,
                subject: "user:admin".into(),
                cause_id: "c-sym".into(),
                site_id: Some(f.site_id),
                downloader_id: Some(f.dl_a),
                endpoint_fingerprint: None,
                enclosure: f.enc.clone(),
                ownership_tag: "cm-op:op-r23-sym-unknown".into(),
                info_hash: Some(f.hash.clone()),
                bytes_digest: None,
                verified_bytes: Some(4096),
                request_digest: "dig-sym".into(),
                now_utc: now,
            },
            None,
            None,
        )
        .unwrap();
    let sub_op = f
        .state
        .store()
        .transition_download_operation(&TransitionDownloadOperationInput {
            operation_id: accepted.operation.operation_id.clone(),
            expected_revision: accepted.operation.revision,
            next_state: DownloadOperationState::Submitting,
            downloader_id: Some(f.dl_a),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            submit_tags: None,
            requested_paused: Some(false),
            info_hash: Some(f.hash.clone()),
            bytes_digest: None,
            verified_bytes: Some(4096),
            outcome_code: None,
            error_message: None,
            submitted_at: None,
            now_utc: now + 1,
        })
        .unwrap();
    f.state
        .store()
        .transition_download_operation(&TransitionDownloadOperationInput {
            operation_id: sub_op.operation_id,
            expected_revision: sub_op.revision,
            next_state: DownloadOperationState::Unknown,
            downloader_id: Some(f.dl_a),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            submit_tags: None,
            requested_paused: Some(false),
            info_hash: Some(f.hash.clone()),
            bytes_digest: None,
            verified_bytes: Some(4096),
            outcome_code: Some("timeout".into()),
            error_message: Some("timeout".into()),
            submitted_at: None,
            now_utc: now + 2,
        })
        .unwrap();

    // Pause A inside torrent-get during DELETE /api/v1/downloaders/{A}.
    {
        let g = f.tx_a_state.lock().unwrap();
        g.get_entered.store(false, Ordering::SeqCst);
        g.pause_get.store(true, Ordering::SeqCst);
    }
    let retire_app = f.app.clone();
    let retire_url = format!("/api/v1/downloaders/{}", f.dl_a);
    let retire_task = tokio::spawn(async move {
        read_json(
            retire_app
                .oneshot(req_json("DELETE", &retire_url, Some(TOKEN), &[], None))
                .await
                .unwrap(),
        )
        .await
    });
    wait_until_get_entered(&f.tx_a_state);

    let hits_before = f
        .tx_a_state
        .lock()
        .unwrap()
        .remove_hits
        .load(Ordering::SeqCst);

    // 1. DELETE /downloaders/tasks/{hash}?downloader_id=A -> 503, ZERO torrent-remove RPCs to A!
    let (st_dt, b_dt) = read_json(
        f.app
            .clone()
            .oneshot(req_json(
                "DELETE",
                &format!(
                    "/api/v1/downloaders/tasks/{}?delete_files=false&downloader_id={}",
                    f.hash, f.dl_a
                ),
                Some(TOKEN),
                &[],
                None,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        st_dt,
        StatusCode::SERVICE_UNAVAILABLE,
        "task delete must fail 503 while A is retiring: {b_dt}"
    );

    // 2. POST /downloaders/tasks/remove on A -> 503, ZERO torrent-remove RPCs to A!
    let (st_rm, b_rm) = read_json(
        f.app
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/v1/downloaders/tasks/remove",
                Some(TOKEN),
                &[],
                Some(json!({
                    "task_id": f.pending_action_id(),
                    "delete_files": false,
                })),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        st_rm,
        StatusCode::SERVICE_UNAVAILABLE,
        "remove_task must fail 503 while A is retiring: {b_rm}"
    );
    assert_eq!(
        f.tx_a_state
            .lock()
            .unwrap()
            .remove_hits
            .load(Ordering::SeqCst),
        hits_before,
        "no torrent-remove RPC may reach A while A is retiring"
    );

    // Release retirement -> finishes cleanly, A still has 1 torrent, replaying K returns original receipt.
    f.tx_a_state
        .lock()
        .unwrap()
        .release_get
        .store(true, Ordering::SeqCst);
    let (st_ret, b_ret) = retire_task.await.unwrap();
    assert_eq!(st_ret, StatusCode::OK, "retire A: {b_ret}");
    assert_eq!(f.tx_a_state.lock().unwrap().torrents.len(), 1);

    let (st_ctrl, b_ctrl) = submit_manual_routed(
        &f.app,
        "r23-i3-sym",
        f.sub_id,
        Some(f.dl_a),
        f.site_id,
        title,
        &f.enc,
        4096,
    )
    .await;
    assert_eq!(st_ctrl, StatusCode::OK, "control retired replay: {b_ctrl}");
    assert_eq!(f.tx_b_state.lock().unwrap().torrents.len(), 0);
}
