use std::sync::atomic::Ordering;

use axum::http::StatusCode;
use serde_json::{Value, json};
use store::{
    DownloadOperationState, DownloadOwnershipState, DownloadProvenanceKind,
    RecordDownloadOwnershipInput,
};
use tower::ServiceExt;

use super::super::plugin_http_support::{TOKEN, req_json};
use super::super::round14_pending_lifecycle::{open_env_on_dir, snapshot_sqlite_dir};
use super::round22_pre_delete_reconcile::setup_two_tx_fixture;
use super::{read_json, submit_manual_routed};

async fn send_delete(app: &axum::Router, path: &str) -> (StatusCode, Value) {
    read_json(
        app.clone()
            .oneshot(req_json("DELETE", path, Some(TOKEN), &[], None))
            .await
            .unwrap(),
    )
    .await
}

#[tokio::test]
async fn retire_preserves_confirmed_rollback_explicit_delete_and_verifies_unproven() {
    let title = "CrashShow.S01E01.1080p.WEB-DL";

    // 1) Rollback before delete: submit to A -> PATCH subscribe to B while add paused -> 409 + rollback
    //    -> DELETE A -> replay K must retry on B (attempt 1, tx_b=1, active pending=1).
    {
        let f = setup_two_tx_fixture(title);
        let enc = format!("{}/r22-rb.torrent", f.url);
        f.tx_a
            .lock()
            .unwrap()
            .pause_after_add
            .store(true, Ordering::SeqCst);
        let app_c = f.app.clone();
        let enc_c = enc.clone();
        let (sub_id, site_id) = (f.sub_id, f.site_id);
        let post = tokio::spawn(async move {
            submit_manual_routed(
                &app_c, "r22-rb-k", sub_id, None, site_id, title, &enc_c, 4096,
            )
            .await
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !f.tx_a.lock().unwrap().add_entered.load(Ordering::SeqCst) {
            assert!(std::time::Instant::now() < deadline);
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let (st_patch, b_patch) = read_json(
            f.app
                .clone()
                .oneshot(req_json(
                    "PATCH",
                    &format!("/api/v1/subscriptions/{}", f.sub_id),
                    Some(TOKEN),
                    &[],
                    Some(json!({ "downloader_id": f.dl_b.to_string() })),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st_patch, StatusCode::OK, "{b_patch}");
        f.tx_a
            .lock()
            .unwrap()
            .release_add
            .store(true, Ordering::SeqCst);
        let (st_first, b_first) = post.await.unwrap();
        assert_eq!(st_first, StatusCode::CONFLICT, "{b_first}");
        assert_eq!(f.tx_a.lock().unwrap().torrents.len(), 0);

        let store = f.state.store();
        let subject = format!("user:{}", store.list_users().unwrap()[0].id);
        let op0 = store
            .get_download_operation_by_idempotency(&subject, "manual-http:r22-rb-k")
            .unwrap()
            .unwrap();
        assert_eq!(op0.state, DownloadOperationState::Submitted);
        assert_eq!(
            store
                .get_download_ownership(f.dl_a, &op0.ownership_tag)
                .unwrap()
                .unwrap()
                .ownership_state,
            DownloadOwnershipState::Deleted
        );

        let (st_del, b_del) = send_delete(&f.app, &format!("/api/v1/downloaders/{}", f.dl_a)).await;
        assert_eq!(st_del, StatusCode::OK, "{b_del}");
        let op0_after_del = store
            .get_download_operation(&op0.operation_id)
            .unwrap()
            .unwrap();
        assert!(
            op0_after_del.downloader_retired_at.is_none(),
            "rolled-back op must NOT be marked downloader_retired_at: {op0_after_del:?}"
        );

        // Repeat retire recovery + Store reopen must preserve non-retired state.
        assert_eq!(
            store
                .retire_deleted_downloader_records(f.dl_a, 1_700_000_500)
                .unwrap(),
            0
        );
        let snap = tempfile::tempdir_in("/tmp").unwrap();
        snapshot_sqlite_dir(&f.dir.path().join("data"), snap.path());
        let (re_state, re_app) = open_env_on_dir(snap.path(), f.policy.clone());

        let (st_retry, b_retry) = submit_manual_routed(
            &re_app, "r22-rb-k", f.sub_id, None, f.site_id, title, &enc, 4096,
        )
        .await;
        assert_eq!(st_retry, StatusCode::OK, "{b_retry}");
        assert_eq!(f.tx_a.lock().unwrap().torrents.len(), 0);
        assert_eq!(
            f.tx_b.lock().unwrap().torrents.len(),
            1,
            "replay after rollback + delete A must deliver to B"
        );
        assert_eq!(re_state.store().load_pending(f.sub_id).unwrap().len(), 1);
        let op1 = re_state
            .store()
            .get_download_operation_by_idempotency(&subject, "manual-http:r22-rb-k")
            .unwrap()
            .unwrap();
        assert_eq!(op1.attempt, 1);
        assert_eq!(op1.downloader_id, Some(f.dl_b));
        assert_ne!(op1.operation_id, op0.operation_id);
    }

    // 2) Explicit remote task delete before DELETE A: both creator K1 and existing_owned K2
    //    must retry on B (attempt 1) instead of falsely returning retired A receipts.
    assert_explicit_delete_both_creator_and_reused_retry_on_b(title).await;

    // 3) Unproven rollback before DELETE A: unreachable A -> 503; recovered A verifies absent ->
    //    DELETE A succeeds and replay K retries on B.
    assert_unproven_rollback_verified_before_delete(title).await;

    // 4) Control: remote task STILL present on A -> DELETE A retires both K1 & K2 so replay
    //    returns original receipts with A=1, B=0, attempt=0.
    assert_present_task_retires_creator_and_reused_control(title).await;
}

async fn assert_explicit_delete_both_creator_and_reused_retry_on_b(title: &str) {
    let f = setup_two_tx_fixture(title);
    let enc1 = format!("{}/r22-exp-k1.torrent", f.url);
    let enc2 = format!("{}/r22-exp-k2.torrent", f.url);
    let (st1, b1) = submit_manual_routed(
        &f.app,
        "r22-exp-k1",
        f.sub_id,
        None,
        f.site_id,
        title,
        &enc1,
        4096,
    )
    .await;
    assert_eq!(st1, StatusCode::OK, "{b1}");
    let (st2, b2) = submit_manual_routed(
        &f.app,
        "r22-exp-k2",
        f.sub_id,
        None,
        f.site_id,
        title,
        &enc2,
        4096,
    )
    .await;
    assert_eq!(st2, StatusCode::OK, "{b2}");
    let store = f.state.store();
    let subject = format!("user:{}", store.list_users().unwrap()[0].id);
    let op1 = store
        .get_download_operation_by_idempotency(&subject, "manual-http:r22-exp-k1")
        .unwrap()
        .unwrap();
    let op2 = store
        .get_download_operation_by_idempotency(&subject, "manual-http:r22-exp-k2")
        .unwrap()
        .unwrap();
    assert_eq!(op2.outcome_code.as_deref(), Some("existing_owned"));

    let hash = f.tx_a.lock().unwrap().torrents[0].1.clone();
    let (st_rm, b_rm) = send_delete(
        &f.app,
        &format!("/api/v1/downloaders/tasks/{hash}?downloader_id={}", f.dl_a),
    )
    .await;
    assert_eq!(st_rm, StatusCode::OK, "{b_rm}");
    assert_eq!(f.tx_a.lock().unwrap().torrents.len(), 0);

    let (st_del, b_del) = send_delete(&f.app, &format!("/api/v1/downloaders/{}", f.dl_a)).await;
    assert_eq!(st_del, StatusCode::OK, "{b_del}");
    assert!(
        store
            .get_download_operation(&op1.operation_id)
            .unwrap()
            .unwrap()
            .downloader_retired_at
            .is_none()
    );
    assert!(
        store
            .get_download_operation(&op2.operation_id)
            .unwrap()
            .unwrap()
            .downloader_retired_at
            .is_none()
    );

    let (st_r1, b_r1) = submit_manual_routed(
        &f.app,
        "r22-exp-k1",
        f.sub_id,
        None,
        f.site_id,
        title,
        &enc1,
        4096,
    )
    .await;
    assert_eq!(st_r1, StatusCode::OK, "{b_r1}");
    let (st_r2, b_r2) = submit_manual_routed(
        &f.app,
        "r22-exp-k2",
        f.sub_id,
        None,
        f.site_id,
        title,
        &enc2,
        4096,
    )
    .await;
    assert_eq!(st_r2, StatusCode::OK, "{b_r2}");
    assert_eq!(f.tx_a.lock().unwrap().torrents.len(), 0);
    assert_eq!(f.tx_b.lock().unwrap().torrents.len(), 1);
    assert_eq!(
        store
            .get_download_operation_by_idempotency(&subject, "manual-http:r22-exp-k1")
            .unwrap()
            .unwrap()
            .attempt,
        1
    );
    assert_eq!(
        store
            .get_download_operation_by_idempotency(&subject, "manual-http:r22-exp-k2")
            .unwrap()
            .unwrap()
            .attempt,
        1
    );
    assert_eq!(store.load_pending(f.sub_id).unwrap().len(), 2);
}

async fn assert_unproven_rollback_verified_before_delete(title: &str) {
    let f = setup_two_tx_fixture(title);
    let enc = format!("{}/r22-unproven.torrent", f.url);
    let (st1, b1) = submit_manual_routed(
        &f.app,
        "r22-unp-k",
        f.sub_id,
        None,
        f.site_id,
        title,
        &enc,
        4096,
    )
    .await;
    assert_eq!(st1, StatusCode::OK, "{b1}");
    let store = f.state.store();
    let subject = format!("user:{}", store.list_users().unwrap()[0].id);
    let op = store
        .get_download_operation_by_idempotency(&subject, "manual-http:r22-unp-k")
        .unwrap()
        .unwrap();
    let own = store
        .get_download_ownership(f.dl_a, &op.ownership_tag)
        .unwrap()
        .unwrap();
    // Simulate uncertain rollback: remote torrent is gone, ownership row recorded as Unproven.
    f.tx_a.lock().unwrap().torrents.clear();
    store
        .record_download_ownership(&RecordDownloadOwnershipInput {
            downloader_id: f.dl_a,
            ownership_tag: own.ownership_tag,
            info_hash: own.info_hash,
            operation_id: own.operation_id,
            subscribe_id: own.subscribe_id,
            plugin_id: own.plugin_id,
            subject: own.subject,
            site_id: own.site_id,
            enclosure: own.enclosure,
            ownership_state: DownloadOwnershipState::Unproven,
            provenance_kind: DownloadProvenanceKind::CreatedFresh,
            verified_bytes: own.verified_bytes,
            bytes_digest: own.bytes_digest,
            endpoint_fingerprint: own.endpoint_fingerprint,
            session_id: own.session_id,
            task_instance_id: own.task_instance_id,
            fresh_creation_proof: None,
            now_utc: 1_700_000_050,
        })
        .unwrap();

    // Unreachable A while verifying Unproven rollback -> retryable 503, A config kept.
    f.tx_a
        .lock()
        .unwrap()
        .fail_get_503
        .store(true, Ordering::SeqCst);
    let (st_503, b_503) = send_delete(&f.app, &format!("/api/v1/downloaders/{}", f.dl_a)).await;
    assert_eq!(st_503, StatusCode::SERVICE_UNAVAILABLE, "{b_503}");
    assert!(store.get_downloader(f.dl_a).unwrap().is_some());

    // A recovers -> DELETE verifies Unproven -> Deleted, deletes A, leaves op non-retired.
    f.tx_a
        .lock()
        .unwrap()
        .fail_get_503
        .store(false, Ordering::SeqCst);
    let (st_del, b_del) = send_delete(&f.app, &format!("/api/v1/downloaders/{}", f.dl_a)).await;
    assert_eq!(st_del, StatusCode::OK, "{b_del}");
    assert!(
        store
            .get_download_operation(&op.operation_id)
            .unwrap()
            .unwrap()
            .downloader_retired_at
            .is_none()
    );

    // Replay K now retries on B (attempt 1, tx_b = 1).
    let (st_rep, b_rep) = submit_manual_routed(
        &f.app,
        "r22-unp-k",
        f.sub_id,
        None,
        f.site_id,
        title,
        &enc,
        4096,
    )
    .await;
    assert_eq!(st_rep, StatusCode::OK, "{b_rep}");
    assert_eq!(f.tx_b.lock().unwrap().torrents.len(), 1);
    assert_eq!(
        store
            .get_download_operation_by_idempotency(&subject, "manual-http:r22-unp-k")
            .unwrap()
            .unwrap()
            .attempt,
        1
    );
}

async fn assert_present_task_retires_creator_and_reused_control(title: &str) {
    let f = setup_two_tx_fixture(title);
    let enc1 = format!("{}/r22-ctrl-k1.torrent", f.url);
    let enc2 = format!("{}/r22-ctrl-k2.torrent", f.url);
    let (st1, b1) = submit_manual_routed(
        &f.app,
        "r22-ctrl-k1",
        f.sub_id,
        None,
        f.site_id,
        title,
        &enc1,
        4096,
    )
    .await;
    assert_eq!(st1, StatusCode::OK, "{b1}");
    let (st2, b2) = submit_manual_routed(
        &f.app,
        "r22-ctrl-k2",
        f.sub_id,
        None,
        f.site_id,
        title,
        &enc2,
        4096,
    )
    .await;
    assert_eq!(st2, StatusCode::OK, "{b2}");
    let (st_del, b_del) = send_delete(&f.app, &format!("/api/v1/downloaders/{}", f.dl_a)).await;
    assert_eq!(st_del, StatusCode::OK, "{b_del}");

    let (st_r1, b_r1) = submit_manual_routed(
        &f.app,
        "r22-ctrl-k1",
        f.sub_id,
        None,
        f.site_id,
        title,
        &enc1,
        4096,
    )
    .await;
    assert_eq!(st_r1, StatusCode::OK, "{b_r1}");
    assert_eq!(b_r1, b1);
    let (st_r2, b_r2) = submit_manual_routed(
        &f.app,
        "r22-ctrl-k2",
        f.sub_id,
        None,
        f.site_id,
        title,
        &enc2,
        4096,
    )
    .await;
    assert_eq!(st_r2, StatusCode::OK, "{b_r2}");
    assert_eq!(b_r2, b2);
    assert_eq!(f.tx_a.lock().unwrap().torrents.len(), 1);
    assert_eq!(f.tx_b.lock().unwrap().torrents.len(), 0);
    let store = f.state.store();
    let subject = format!("user:{}", store.list_users().unwrap()[0].id);
    assert_eq!(
        store
            .get_download_operation_by_idempotency(&subject, "manual-http:r22-ctrl-k1")
            .unwrap()
            .unwrap()
            .attempt,
        0
    );
    assert_eq!(
        store
            .get_download_operation_by_idempotency(&subject, "manual-http:r22-ctrl-k2")
            .unwrap()
            .unwrap()
            .attempt,
        0
    );
}
