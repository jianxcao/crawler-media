use axum::http::StatusCode;
use serde_json::{Value, json};
use store::{DownloadOwnershipRecord, DownloadOwnershipState};
use tower::ServiceExt;

use super::super::super::round21_downloader_retirement::round23_delete_target_and_admission::DynamicTwoTxFixture;
use super::{TOKEN, read_json, req_json, setup_dynamic_two_tx_fixture, submit_manual_routed};

async fn submit_standalone(f: &DynamicTwoTxFixture, key: &str) -> DownloadOwnershipRecord {
    let url = format!("http://{}/{key}.torrent", f._srv.addr());
    let (status, body) = read_json(
        f.app
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &[("Idempotency-Key", key)],
                Some(json!({
                    "download_url": url,
                    "downloader_id": f.dl_a.to_string(),
                    "site_id": f.site_id.to_string(),
                    "title": "CrashShow.S01E01.1080p.WEB-DL",
                })),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let store = f.state.store();
    let operations = store
        .list_download_operations(&Default::default(), None, Some(20))
        .unwrap()
        .items;
    let operation = operations
        .iter()
        .find(|op| op.idempotency_key == format!("manual-http:{key}"))
        .unwrap();
    assert!(operation.subscribe_id.is_none());
    let receipt = store
        .get_download_ownership(f.dl_a, &operation.ownership_tag)
        .unwrap()
        .unwrap();
    assert_eq!(receipt.ownership_state, DownloadOwnershipState::Owned);
    receipt
}

async fn send(
    f: &DynamicTwoTxFixture,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    read_json(
        f.app
            .clone()
            .oneshot(req_json(method, path, Some(TOKEN), &[], body))
            .await
            .unwrap(),
    )
    .await
}

async fn check_subscription_cleanup_cannot_adopt_standalone_owner(season_only: bool) {
    let f = setup_dynamic_two_tx_fixture();
    let (status, body) = submit_manual_routed(
        &f.app,
        "bound-subscribe-task",
        f.sub_id,
        Some(f.dl_a),
        f.site_id,
        "CrashShow.S01E01.1080p.WEB-DL",
        &f.enc,
        4096,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let store = f.state.store();
    store
        .mark_pending_imported(f.sub_id, std::slice::from_ref(&f.enc))
        .unwrap();

    // The old remote task has been removed independently of this app. A
    // separately submitted live task happens to have the same metainfo hash.
    let first = f.tx_a_state.lock().unwrap().torrents.remove(0);
    let b = submit_standalone(&f, "independent-new-task").await;
    let live = f.tx_a_state.lock().unwrap().torrents.clone();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].1, first.1);
    assert_ne!(live[0].0, first.0);

    let (status, body) = if season_only {
        send(
            &f,
            "POST",
            &format!("/api/v1/subscriptions/{}/season-cleanup", f.sub_id),
            Some(json!({ "seasons": [1], "delete_torrents": true })),
        )
        .await
    } else {
        send(
            &f,
            "DELETE",
            &format!("/api/v1/subscriptions/{}?delete_torrents=true", f.sub_id),
            None,
        )
        .await
    };
    assert_eq!(
        f.tx_a_state.lock().unwrap().torrents.as_slice(),
        live.as_slice(),
        "the independent task must survive cleanup: {status} {body}"
    );
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(
        body["error"]["code"],
        "subscription.downloader_cleanup_failed"
    );
    assert!(store.get_subscribe(f.sub_id).unwrap().is_some());
    assert_eq!(
        store
            .load_pending_state(f.sub_id, "imported")
            .unwrap()
            .len(),
        1
    );
    let after = store
        .get_download_ownership(f.dl_a, &b.ownership_tag)
        .unwrap()
        .unwrap();
    assert_eq!(after.revision, b.revision);
    assert_eq!(after.ownership_state, DownloadOwnershipState::Owned);
}

#[tokio::test]
async fn removal_scope_subscription_cannot_adopt_an_independent_live_task() {
    check_subscription_cleanup_cannot_adopt_standalone_owner(false).await;
}

#[tokio::test]
async fn removal_scope_season_cleanup_cannot_adopt_an_independent_live_task() {
    check_subscription_cleanup_cannot_adopt_standalone_owner(true).await;
}

#[tokio::test]
async fn removal_scope_direct_delete_settles_only_its_frozen_endpoint() {
    let f = setup_dynamic_two_tx_fixture();
    let a = submit_standalone(&f, "first-endpoint").await;
    let (status, body) = send(
        &f,
        "PATCH",
        &format!("/api/v1/downloaders/{}", f.dl_a),
        Some(json!({ "url": f._tx_b.url() })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let b = submit_standalone(&f, "second-endpoint").await;
    assert_ne!(a.endpoint_fingerprint, b.endpoint_fingerprint);
    assert_eq!(a.info_hash, b.info_hash);
    let a_live = f.tx_a_state.lock().unwrap().torrents.clone();
    assert_eq!(a_live.len(), 1);
    assert_eq!(f.tx_b_state.lock().unwrap().torrents.len(), 1);

    let (status, body) = send(
        &f,
        "DELETE",
        &format!(
            "/api/v1/downloaders/tasks/{}?downloader_id={}",
            f.hash, f.dl_a
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        f.tx_a_state.lock().unwrap().torrents.as_slice(),
        a_live.as_slice()
    );
    assert!(f.tx_b_state.lock().unwrap().torrents.is_empty());
    let store = f.state.store();
    let current = |owner: &DownloadOwnershipRecord| {
        store
            .get_download_ownership(f.dl_a, &owner.ownership_tag)
            .unwrap()
            .unwrap()
    };
    assert_eq!(current(&a).ownership_state, DownloadOwnershipState::Owned);
    assert_eq!(current(&a).revision, a.revision);
    assert_eq!(current(&b).ownership_state, DownloadOwnershipState::Deleted);
}
