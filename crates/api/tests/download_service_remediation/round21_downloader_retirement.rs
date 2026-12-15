#[path = "round22_pre_delete_reconcile.rs"]
mod round22_pre_delete_reconcile;
#[path = "round22_retire_preserves_rollback.rs"]
mod round22_retire_preserves_rollback;
#[path = "round23_delete_target_and_admission.rs"]
pub(super) mod round23_delete_target_and_admission;
#[path = "round23_retire_admission.rs"]
mod round23_retire_admission;
#[path = "round23_unproven_query_scale.rs"]
mod round23_unproven_query_scale;

use axum::http::StatusCode;
use serde_json::{Value, json};
use store::DownloadOperationState;
use tower::ServiceExt;

use super::plugin_http_support::{TOKEN, req_json};
use super::round14_pending_lifecycle::{BarrierTxState, open_env_on_dir, snapshot_sqlite_dir};
use super::round16_wanted_settlement::setup_r17_wanted_fixture;

pub(super) async fn read_json(resp: axum::response::Response) -> (StatusCode, Value) {
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn submit_manual_routed(
    app: &axum::Router,
    key: &str,
    sub_id: domain::SubscribeId,
    dl_id: Option<domain::DownloaderId>,
    site_id: domain::SiteId,
    title: &str,
    enc: &str,
    size_bytes: u64,
) -> (StatusCode, Value) {
    let mut payload = json!({
        "subscribe_id": sub_id.to_string(),
        "site_id": site_id.to_string(),
        "title": title,
        "download_url": enc,
        "size_bytes": size_bytes,
        "force": true
    });
    if let Some(id) = dl_id {
        payload["downloader_id"] = json!(id.to_string());
    }
    read_json(
        app.clone()
            .oneshot(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &[("Idempotency-Key", key)],
                Some(payload),
            ))
            .await
            .unwrap(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn assert_retired_replays_preserve_original(
    app: &axum::Router,
    state: &api::ApiState,
    sub_id: domain::SubscribeId,
    site_id: domain::SiteId,
    tx1_state: &std::sync::Mutex<BarrierTxState>,
    tx2_state: &std::sync::Mutex<BarrierTxState>,
    enc_k1: &str,
    enc_k2: &str,
    body_k1_orig: &Value,
    body_k2_orig: &Value,
    op_k1_id: &str,
    op_k2_id: &str,
    label: &str,
) {
    let (st1, b1) = submit_manual_routed(
        app,
        "r21-retire-k1",
        sub_id,
        None,
        site_id,
        "CrashShow.S01E01.1080p.WEB-DL",
        enc_k1,
        4096,
    )
    .await;
    assert_eq!(st1, StatusCode::OK, "{label} K1 replay: {b1}");
    assert_eq!(&b1, body_k1_orig, "{label} K1 body mismatch");

    let (st2, b2) = submit_manual_routed(
        app,
        "r21-retire-k2",
        sub_id,
        None,
        site_id,
        "CrashShow.S01E01.1080p.WEB-DL",
        enc_k2,
        4096,
    )
    .await;
    assert_eq!(st2, StatusCode::OK, "{label} K2 replay: {b2}");
    assert_eq!(&b2, body_k2_orig, "{label} K2 body mismatch");

    assert_eq!(
        tx1_state.lock().unwrap().torrents.len(),
        1,
        "{label}: A must still hold exactly 1 torrent"
    );
    assert_eq!(
        tx2_state.lock().unwrap().torrents.len(),
        0,
        "{label}: B must receive 0 duplicate torrents when replaying retired A keys"
    );

    let store = state.store();
    assert!(
        store.load_pending(sub_id).unwrap().is_empty(),
        "{label}: active pending must not be resurrected for retired downloader"
    );
    assert_eq!(
        store.load_pending_state(sub_id, "orphan").unwrap().len(),
        2,
        "{label}: both pending rows must remain orphan"
    );
    let subject = format!("user:{}", store.list_users().unwrap()[0].id);
    for (key, expected_op_id) in [
        ("manual-http:r21-retire-k1", op_k1_id),
        ("manual-http:r21-retire-k2", op_k2_id),
    ] {
        let latest = store
            .get_download_operation_by_idempotency(&subject, key)
            .unwrap()
            .unwrap();
        assert_eq!(latest.attempt, 0, "{label}: {key} attempt must remain 0");
        assert_eq!(
            latest.operation_id, expected_op_id,
            "{label}: {key} must keep original operation_id"
        );
        assert_eq!(latest.state, DownloadOperationState::Submitted);
        assert!(latest.info_hash.is_some());
        assert!(latest.downloader_retired_at.is_some());
    }
}

#[allow(clippy::too_many_arguments)]
async fn assert_solo_creator_replay_after_delete(
    data_dir: &std::path::Path,
    policy: net_guard::TargetPolicy,
    sub_id: domain::SubscribeId,
    site_id: domain::SiteId,
    dl1: domain::DownloaderId,
    tx1_state: &std::sync::Mutex<BarrierTxState>,
    tx2_state: &std::sync::Mutex<BarrierTxState>,
    enc_k1: &str,
    body_k1: &Value,
) {
    let snap_solo = tempfile::tempdir_in("/tmp").unwrap();
    snapshot_sqlite_dir(data_dir, snap_solo.path());
    let (solo_state, solo_app) = open_env_on_dir(snap_solo.path(), policy);
    let (st_sdel, b_sdel) = read_json(
        solo_app
            .clone()
            .oneshot(req_json(
                "DELETE",
                &format!("/api/v1/downloaders/{dl1}"),
                Some(TOKEN),
                &[],
                None,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_sdel, StatusCode::OK, "{b_sdel}");
    let (st_srep, b_srep) = submit_manual_routed(
        &solo_app,
        "r21-retire-k1",
        sub_id,
        None,
        site_id,
        "CrashShow.S01E01.1080p.WEB-DL",
        enc_k1,
        4096,
    )
    .await;
    assert_eq!(st_srep, StatusCode::OK, "{b_srep}");
    assert_eq!(&b_srep, body_k1);
    assert_eq!(tx1_state.lock().unwrap().torrents.len(), 1);
    assert_eq!(
        tx2_state.lock().unwrap().torrents.len(),
        0,
        "solo creator replay after deleting A must create 0 tasks on B"
    );
    assert!(solo_state.store().load_pending(sub_id).unwrap().is_empty());
    assert_eq!(
        solo_state
            .store()
            .load_pending_state(sub_id, "orphan")
            .unwrap()
            .len(),
        1
    );
}

#[allow(clippy::too_many_arguments)]
async fn assert_pre_commit_reopen_and_idempotent_recovery(
    data_dir: &std::path::Path,
    policy: net_guard::TargetPolicy,
    sub_id: domain::SubscribeId,
    site_id: domain::SiteId,
    dl1: domain::DownloaderId,
    tx1_state: &std::sync::Mutex<BarrierTxState>,
    tx2_state: &std::sync::Mutex<BarrierTxState>,
    enc_k1: &str,
    enc_k2: &str,
    body_k1: &Value,
    body_k2: &Value,
    op_k1_id: &str,
    op_k2_id: &str,
) {
    let snap_pre = tempfile::tempdir_in("/tmp").unwrap();
    snapshot_sqlite_dir(data_dir, snap_pre.path());
    let (pre_state, pre_app) = open_env_on_dir(snap_pre.path(), policy.clone());
    assert_eq!(
        pre_state.store().delete_downloader(dl1).unwrap(),
        store::DeleteDownloaderStatus::Deleted
    );
    drop(pre_app);
    drop(pre_state);

    let (rec_state, rec_app) = open_env_on_dir(snap_pre.path(), policy);
    assert_eq!(
        rec_state
            .store()
            .recover_downloader_deletions(1_700_000_100)
            .unwrap(),
        1
    );
    let rev_k1_before = rec_state
        .store()
        .get_download_operation(op_k1_id)
        .unwrap()
        .unwrap()
        .revision;
    assert_eq!(
        rec_state
            .store()
            .retire_deleted_downloader_records(dl1, 1_700_000_200)
            .unwrap(),
        0
    );
    assert_eq!(
        rec_state
            .store()
            .get_download_operation(op_k1_id)
            .unwrap()
            .unwrap()
            .revision,
        rev_k1_before,
        "repeat retirement recovery must not bump revision of already-retired op"
    );
    assert_retired_replays_preserve_original(
        &rec_app,
        &rec_state,
        sub_id,
        site_id,
        tx1_state,
        tx2_state,
        enc_k1,
        enc_k2,
        body_k1,
        body_k2,
        op_k1_id,
        op_k2_id,
        "pre-commit-reopen",
    )
    .await;
}

#[tokio::test]
async fn replay_after_downloader_retirement_preserves_original_delivery() {
    let f = setup_r17_wanted_fixture(
        "CrashShow.S01E01.1080p.WEB-DL",
        "CrashShow.S01E02.1080p.WEB-DL",
    );
    let mut site = f.env.state.store().get_site(f.site_id).unwrap().unwrap();
    site.downloader_id = Some(f.dl2);
    f.env
        .state
        .store()
        .save_site(&site, store::ManualCredentialWrite::Unchanged)
        .unwrap();
    let enc_k1 = format!("{}/retire-k1.torrent", f.url1);
    let enc_k2 = format!("{}/retire-k2.torrent", f.url1);
    let enc_b = format!("{}/retire-b.torrent", f.url2);
    let policy = net_guard::TargetPolicy::production()
        .with_test_loopback_socket(f._srv1.addr())
        .with_test_loopback_socket(f._srv2.addr());

    let (st1, body_k1) = submit_manual_routed(
        &f.env.app,
        "r21-retire-k1",
        f.sub_id,
        None,
        f.site_id,
        "CrashShow.S01E01.1080p.WEB-DL",
        &enc_k1,
        4096,
    )
    .await;
    assert_eq!(st1, StatusCode::OK, "{body_k1}");
    assert_solo_creator_replay_after_delete(
        &f._dir.path().join("data"),
        policy.clone(),
        f.sub_id,
        f.site_id,
        f.dl1,
        &f.tx1_state,
        &f.tx2_state,
        &enc_k1,
        &body_k1,
    )
    .await;

    let (st2, body_k2) = submit_manual_routed(
        &f.env.app,
        "r21-retire-k2",
        f.sub_id,
        None,
        f.site_id,
        "CrashShow.S01E01.1080p.WEB-DL",
        &enc_k2,
        4096,
    )
    .await;
    assert_eq!(st2, StatusCode::OK, "{body_k2}");
    assert_eq!(f.tx1_state.lock().unwrap().torrents.len(), 1);
    assert_eq!(f.tx2_state.lock().unwrap().torrents.len(), 0);

    let store = f.env.state.store();
    let subject = format!("user:{}", store.list_users().unwrap()[0].id);
    let op_k1 = store
        .get_download_operation_by_idempotency(&subject, "manual-http:r21-retire-k1")
        .unwrap()
        .unwrap();
    let op_k2 = store
        .get_download_operation_by_idempotency(&subject, "manual-http:r21-retire-k2")
        .unwrap()
        .unwrap();
    assert_eq!(op_k1.downloader_id, Some(f.dl1));
    assert_eq!(op_k2.downloader_id, Some(f.dl1));
    assert_eq!(op_k2.outcome_code.as_deref(), Some("existing_owned"));

    assert_pre_commit_reopen_and_idempotent_recovery(
        &f._dir.path().join("data"),
        policy.clone(),
        f.sub_id,
        f.site_id,
        f.dl1,
        &f.tx1_state,
        &f.tx2_state,
        &enc_k1,
        &enc_k2,
        &body_k1,
        &body_k2,
        &op_k1.operation_id,
        &op_k2.operation_id,
    )
    .await;

    let (st_del, body_del) = read_json(
        f.env
            .app
            .clone()
            .oneshot(req_json(
                "DELETE",
                &format!("/api/v1/downloaders/{}", f.dl1),
                Some(TOKEN),
                &[],
                None,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_del, StatusCode::OK, "{body_del}");
    assert_retired_replays_preserve_original(
        &f.env.app,
        &f.env.state,
        f.sub_id,
        f.site_id,
        &f.tx1_state,
        &f.tx2_state,
        &enc_k1,
        &enc_k2,
        &body_k1,
        &body_k2,
        &op_k1.operation_id,
        &op_k2.operation_id,
        "live-after-delete",
    )
    .await;

    let snap_post = tempfile::tempdir_in("/tmp").unwrap();
    snapshot_sqlite_dir(&f._dir.path().join("data"), snap_post.path());
    let (post_state, post_app) = open_env_on_dir(snap_post.path(), policy);
    assert_retired_replays_preserve_original(
        &post_app,
        &post_state,
        f.sub_id,
        f.site_id,
        &f.tx1_state,
        &f.tx2_state,
        &enc_k1,
        &enc_k2,
        &body_k1,
        &body_k2,
        &op_k1.operation_id,
        &op_k2.operation_id,
        "post-commit-reopen",
    )
    .await;

    // New key targeting B succeeds, and explicit remote task delete still allows retry.
    let (st_b, body_b) = submit_manual_routed(
        &f.env.app,
        "r21-retire-k3-b",
        f.sub_id,
        Some(f.dl2),
        f.site_id,
        "CrashShow.S01E02.1080p.WEB-DL",
        &enc_b,
        8192,
    )
    .await;
    assert_eq!(st_b, StatusCode::OK, "{body_b}");
    assert_eq!(f.tx2_state.lock().unwrap().torrents.len(), 1);
    let b_hash = f.tx2_state.lock().unwrap().torrents[0].1.clone();
    let (st_rm, body_rm) = read_json(
        f.env
            .app
            .clone()
            .oneshot(req_json(
                "DELETE",
                &format!("/api/v1/downloaders/tasks/{b_hash}?downloader_id={}", f.dl2),
                Some(TOKEN),
                &[],
                None,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_rm, StatusCode::OK, "{body_rm}");
    assert_eq!(f.tx2_state.lock().unwrap().torrents.len(), 0);
    let (st_b_retry, body_b_retry) = submit_manual_routed(
        &f.env.app,
        "r21-retire-k3-b",
        f.sub_id,
        Some(f.dl2),
        f.site_id,
        "CrashShow.S01E02.1080p.WEB-DL",
        &enc_b,
        8192,
    )
    .await;
    assert_eq!(
        st_b_retry,
        StatusCode::OK,
        "explicit remote task delete must still allow resubmission: {body_b_retry}"
    );
    assert_eq!(f.tx2_state.lock().unwrap().torrents.len(), 1);
    let b_latest = store
        .get_download_operation_by_idempotency(&subject, "manual-http:r21-retire-k3-b")
        .unwrap()
        .unwrap();
    assert_eq!(b_latest.attempt, 1);
}
