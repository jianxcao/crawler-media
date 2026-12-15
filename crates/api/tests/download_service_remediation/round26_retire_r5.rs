//! Round 26 Item 5: late delete receipts must only settle pre-delete snapshot targets.

use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::json;
use store::{
    BoostProtectionState, BoostTaskState, DownloadOwnershipState, DownloadProvenanceKind,
    RecordDownloadOwnershipInput, UpsertBoostTaskFactInput,
};
use tower::ServiceExt;

use super::super::plugin_http_support::{TOKEN, req_json};
use super::super::round21_downloader_retirement::round23_delete_target_and_admission::{
    RemoveBarrierTxState, setup_dynamic_two_tx_fixture,
};
use super::super::round21_downloader_retirement::{read_json, submit_manual_routed};

fn wait_until_remove_done(state: &std::sync::Arc<std::sync::Mutex<RemoveBarrierTxState>>) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !state
        .lock()
        .unwrap()
        .remove_done_entered
        .load(Ordering::SeqCst)
    {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for remove_done"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn clone_subscribe(store: &api::Store, base: domain::SubscribeId) -> domain::SubscribeId {
    let mut sub = store.get_subscribe(base).unwrap().unwrap();
    sub.id = domain::SubscribeId::new();
    sub.downloader_id = None;
    store.insert_subscribe(&sub).unwrap();
    sub.id
}

async fn assert_retire_and_replay_routing(
    f: &super::super::round21_downloader_retirement::round23_delete_target_and_admission::DynamicTwoTxFixture,
    sub2: domain::SubscribeId,
    title: &str,
) {
    let (st_retire, b_retire) = read_json(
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
    assert_eq!(st_retire, StatusCode::OK, "{b_retire}");
    let (st_def, _) = read_json(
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
    assert_eq!(st_def, StatusCode::OK);
    let subject = format!("user:{}", f.state.store().list_users().unwrap()[0].id);
    let (st_r2, b_r2) = submit_manual_routed(
        &f.app,
        "r26-r5-k2",
        sub2,
        None,
        f.site_id,
        title,
        &f.enc,
        4096,
    )
    .await;
    assert_eq!(st_r2, StatusCode::OK, "replay k2 after retiring A: {b_r2}");
    let op_k2_after = f
        .state
        .store()
        .get_download_operation_by_idempotency(&subject, "manual-http:r26-r5-k2")
        .unwrap()
        .unwrap();
    assert_eq!(
        op_k2_after.attempt, 0,
        "surviving k2 must not allocate new attempt"
    );
    assert_eq!(op_k2_after.downloader_id, Some(f.dl_a));
    assert_eq!(
        f.tx_b_state.lock().unwrap().torrents.len(),
        1,
        "replaying surviving k2 must NOT resubmit to B"
    );
    let (st_r1, b_r1) = submit_manual_routed(
        &f.app,
        "r26-r5-k1",
        f.sub_id,
        None,
        f.site_id,
        title,
        &f.enc,
        4096,
    )
    .await;
    assert_eq!(
        st_r1,
        StatusCode::OK,
        "deleted k1 may resubmit to B: {b_r1}"
    );
    let op_k1_after = f
        .state
        .store()
        .get_download_operation_by_idempotency(&subject, "manual-http:r26-r5-k1")
        .unwrap()
        .unwrap();
    assert_eq!(
        op_k1_after.attempt, 1,
        "deleted k1 must allocate a new attempt on B"
    );
    assert_eq!(op_k1_after.downloader_id, Some(f.dl_b));
}

fn seed_new_boost_fact(
    store: &api::Store,
    dl_id: domain::DownloaderId,
    site_id: domain::SiteId,
    tag: &str,
    hash: &str,
) {
    store
        .upsert_boost_task_fact(&UpsertBoostTaskFactInput {
            task_fact_id: "tf-r26-r5-new".into(),
            plugin_id: "builtin.boost".into(),
            quota_key: format!("builtin.boost:{dl_id}"),
            downloader_id: dl_id,
            ownership_tag: tag.into(),
            info_hash: hash.into(),
            site_id: Some(site_id),
            state: BoostTaskState::Seeding,
            occupied_bytes: 4096,
            retained_bytes: 0,
            hr_active: Some(false),
            hr_until: None,
            hold_until: None,
            free_until: None,
            protection_state: BoostProtectionState::Eligible,
            protection_reason: None,
            observed_at: 1_700_000_010,
            expected_revision: None,
            now_utc: 1_700_000_010,
        })
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round26_late_delete_receipt_preserves_new_owner() {
    let f = setup_dynamic_two_tx_fixture();
    let title = "CrashShow.S01E01.1080p.WEB-DL";
    let mut sub1 = f.state.store().get_subscribe(f.sub_id).unwrap().unwrap();
    sub1.downloader_id = None;
    f.state.store().update_subscribe(&sub1).unwrap();
    let mut site = f.state.store().get_site(f.site_id).unwrap().unwrap();
    site.downloader_id = None;
    f.state
        .store()
        .save_site(&site, store::ManualCredentialWrite::Unchanged)
        .unwrap();
    let sub_piggy1 = clone_subscribe(f.state.store().as_ref(), f.sub_id);
    let sub_piggy2 = clone_subscribe(f.state.store().as_ref(), f.sub_id);
    let sub2 = clone_subscribe(f.state.store().as_ref(), f.sub_id);
    let sub_b = clone_subscribe(f.state.store().as_ref(), f.sub_id);

    // 1. Deliver H to A (creator k1 + two piggybacked ops) and also to B (other downloader same H).
    for (key, sid, dl) in [
        ("r26-r5-k1", f.sub_id, None),
        ("r26-r5-p1", sub_piggy1, None),
        ("r26-r5-p2", sub_piggy2, None),
        ("r26-r5-b", sub_b, Some(f.dl_b)),
    ] {
        assert_eq!(
            submit_manual_routed(&f.app, key, sid, dl, f.site_id, title, &f.enc, 4096)
                .await
                .0,
            StatusCode::OK
        );
    }
    let subject = format!("user:{}", f.state.store().list_users().unwrap()[0].id);
    let op1 = f
        .state
        .store()
        .get_download_operation_by_idempotency(&subject, "manual-http:r26-r5-k1")
        .unwrap()
        .unwrap();
    let op_p1 = f
        .state
        .store()
        .get_download_operation_by_idempotency(&subject, "manual-http:r26-r5-p1")
        .unwrap()
        .unwrap();
    let op_p2 = f
        .state
        .store()
        .get_download_operation_by_idempotency(&subject, "manual-http:r26-r5-p2")
        .unwrap()
        .unwrap();

    // 2. Start DELETE on A; stub removes original instance, unlocks state, delays HTTP reply.
    f.tx_a_state
        .lock()
        .unwrap()
        .remove_then_pause
        .store(true, Ordering::SeqCst);
    let del_app = f.app.clone();
    let del_url = format!(
        "/api/v1/downloaders/tasks/{}?delete_files=false&downloader_id={}",
        f.hash, f.dl_a
    );
    let del_handle = tokio::spawn(async move {
        read_json(
            del_app
                .oneshot(req_json("DELETE", &del_url, Some(TOKEN), &[], None))
                .await
                .unwrap(),
        )
        .await
    });
    wait_until_remove_done(&f.tx_a_state);
    assert!(f.tx_a_state.lock().unwrap().torrents.is_empty());

    // 3. Re-submit H to A with new key k2 and independent sub2, plus a new boost fact on A.
    let (st2, b2) = submit_manual_routed(
        &f.app,
        "r26-r5-k2",
        sub2,
        None,
        f.site_id,
        title,
        &f.enc,
        4096,
    )
    .await;
    assert_eq!(st2, StatusCode::OK, "resubmit k2 to A: {b2}");
    let op2 = f
        .state
        .store()
        .get_download_operation_by_idempotency(&subject, "manual-http:r26-r5-k2")
        .unwrap()
        .unwrap();
    seed_new_boost_fact(
        f.state.store().as_ref(),
        f.dl_a,
        f.site_id,
        &op2.ownership_tag,
        &f.hash,
    );

    // 4. Release delayed old delete receipt -> settles only k1 & piggybacks; preserves k2, tf-new, and B.
    f.tx_a_state
        .lock()
        .unwrap()
        .release_remove
        .store(true, Ordering::SeqCst);
    assert_eq!(del_handle.await.unwrap().0, StatusCode::OK);
    for tag in [
        &op1.ownership_tag,
        &op_p1.ownership_tag,
        &op_p2.ownership_tag,
    ] {
        assert_eq!(
            f.state
                .store()
                .get_download_ownership(f.dl_a, tag)
                .unwrap()
                .unwrap()
                .ownership_state,
            DownloadOwnershipState::Deleted
        );
    }
    assert_eq!(
        f.state
            .store()
            .get_download_ownership(f.dl_a, &op2.ownership_tag)
            .unwrap()
            .unwrap()
            .ownership_state,
        DownloadOwnershipState::Owned,
        "late delete receipt must NOT mark concurrent new owner k2 as Deleted"
    );
    assert_eq!(f.tx_a_state.lock().unwrap().torrents.len(), 1);
    assert_eq!(
        f.state
            .store()
            .get_boost_task_fact("tf-r26-r5-new")
            .unwrap()
            .unwrap()
            .state,
        BoostTaskState::Seeding
    );
    assert_eq!(f.tx_b_state.lock().unwrap().torrents.len(), 1);

    // 5. Retire A and switch default to B -> k2 replay does not double-submit; deleted k1 can resubmit.
    assert_retire_and_replay_routing(&f, sub2, title).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round26_late_delete_controls_rev_change_and_remove_task() {
    let f = setup_dynamic_two_tx_fixture();
    let title = "CrashShow.S01E01.1080p.WEB-DL";
    assert_eq!(
        submit_manual_routed(
            &f.app,
            "r26-r5-rev",
            f.sub_id,
            Some(f.dl_a),
            f.site_id,
            title,
            &f.enc,
            4096
        )
        .await
        .0,
        StatusCode::OK
    );
    let subject = format!("user:{}", f.state.store().list_users().unwrap()[0].id);
    let op1 = f
        .state
        .store()
        .get_download_operation_by_idempotency(&subject, "manual-http:r26-r5-rev")
        .unwrap()
        .unwrap();
    let orig_own = f
        .state
        .store()
        .get_download_ownership(f.dl_a, &op1.ownership_tag)
        .unwrap()
        .unwrap();

    // Pause remove_task after remote removal; bump same tag's revision AND submit new owner on sub2.
    f.tx_a_state
        .lock()
        .unwrap()
        .remove_then_pause
        .store(true, Ordering::SeqCst);
    let rm_app = f.app.clone();
    let task_id = f.pending_action_id();
    let rm_handle = tokio::spawn(async move {
        read_json(
            rm_app
                .oneshot(req_json(
                    "POST",
                    "/api/v1/downloaders/tasks/remove",
                    Some(TOKEN),
                    &[],
                    Some(json!({ "task_id": task_id, "delete_files": false })),
                ))
                .await
                .unwrap(),
        )
        .await
    });
    wait_until_remove_done(&f.tx_a_state);

    // Bump revision on orig_own while delete receipt is in flight.
    f.state
        .store()
        .record_download_ownership(&RecordDownloadOwnershipInput {
            downloader_id: f.dl_a,
            ownership_tag: orig_own.ownership_tag.clone(),
            info_hash: orig_own.info_hash.clone(),
            operation_id: orig_own.operation_id.clone(),
            subscribe_id: orig_own.subscribe_id,
            plugin_id: orig_own.plugin_id.clone(),
            subject: orig_own.subject.clone(),
            site_id: orig_own.site_id,
            enclosure: orig_own.enclosure.clone(),
            ownership_state: DownloadOwnershipState::Owned,
            provenance_kind: DownloadProvenanceKind::CreatedFresh,
            verified_bytes: orig_own.verified_bytes,
            bytes_digest: orig_own.bytes_digest.clone(),
            endpoint_fingerprint: orig_own.endpoint_fingerprint.clone(),
            session_id: orig_own.session_id.clone(),
            task_instance_id: orig_own.task_instance_id.clone(),
            fresh_creation_proof: None,
            now_utc: 1_700_000_500,
        })
        .unwrap();
    let sub2 = clone_subscribe(f.state.store().as_ref(), f.sub_id);
    assert_eq!(
        submit_manual_routed(
            &f.app,
            "r26-r5-rm-new",
            sub2,
            Some(f.dl_a),
            f.site_id,
            title,
            &f.enc,
            4096
        )
        .await
        .0,
        StatusCode::OK
    );
    let op2 = f
        .state
        .store()
        .get_download_operation_by_idempotency(&subject, "manual-http:r26-r5-rm-new")
        .unwrap()
        .unwrap();

    f.tx_a_state
        .lock()
        .unwrap()
        .release_remove
        .store(true, Ordering::SeqCst);
    let (st_rm, b_rm) = rm_handle.await.unwrap();
    assert_eq!(st_rm, StatusCode::OK, "{b_rm}");

    let after_orig = f
        .state
        .store()
        .get_download_ownership(f.dl_a, &orig_own.ownership_tag)
        .unwrap()
        .unwrap();
    assert_eq!(
        after_orig.ownership_state,
        DownloadOwnershipState::Owned,
        "concurrently bumped revision must be preserved"
    );
    assert_eq!(
        f.state
            .store()
            .get_download_ownership(f.dl_a, &op2.ownership_tag)
            .unwrap()
            .unwrap()
            .ownership_state,
        DownloadOwnershipState::Owned,
        "new owner created during remove_task must stay Owned"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round26_late_delete_subscription_and_duplicate_receipt_preserve_new_owner() {
    let title = "CrashShow.S01E01.1080p.WEB-DL";
    let f2 = setup_dynamic_two_tx_fixture();
    assert_eq!(
        submit_manual_routed(
            &f2.app,
            "r26-r5-sub1",
            f2.sub_id,
            Some(f2.dl_a),
            f2.site_id,
            title,
            &f2.enc,
            4096
        )
        .await
        .0,
        StatusCode::OK
    );
    let subj2 = format!("user:{}", f2.state.store().list_users().unwrap()[0].id);
    let op_s1 = f2
        .state
        .store()
        .get_download_operation_by_idempotency(&subj2, "manual-http:r26-r5-sub1")
        .unwrap()
        .unwrap();
    f2.tx_a_state
        .lock()
        .unwrap()
        .remove_then_pause
        .store(true, Ordering::SeqCst);
    let sub_del_app = f2.app.clone();
    let sub_del_url = format!("/api/v1/subscriptions/{}?delete_torrents=true", f2.sub_id);
    let sub_del_h = tokio::spawn(async move {
        read_json(
            sub_del_app
                .oneshot(req_json("DELETE", &sub_del_url, Some(TOKEN), &[], None))
                .await
                .unwrap(),
        )
        .await
    });
    wait_until_remove_done(&f2.tx_a_state);
    let sub_new = clone_subscribe(f2.state.store().as_ref(), f2.sub_id);
    assert_eq!(
        submit_manual_routed(
            &f2.app,
            "r26-r5-sub2",
            sub_new,
            Some(f2.dl_a),
            f2.site_id,
            title,
            &f2.enc,
            4096
        )
        .await
        .0,
        StatusCode::OK
    );
    let op_s2 = f2
        .state
        .store()
        .get_download_operation_by_idempotency(&subj2, "manual-http:r26-r5-sub2")
        .unwrap()
        .unwrap();
    f2.tx_a_state
        .lock()
        .unwrap()
        .release_remove
        .store(true, Ordering::SeqCst);
    assert_eq!(sub_del_h.await.unwrap().0, StatusCode::OK);
    assert_eq!(
        f2.state
            .store()
            .get_download_ownership(f2.dl_a, &op_s1.ownership_tag)
            .unwrap()
            .unwrap()
            .ownership_state,
        DownloadOwnershipState::Deleted
    );
    assert_eq!(
        f2.state
            .store()
            .get_download_ownership(f2.dl_a, &op_s2.ownership_tag)
            .unwrap()
            .unwrap()
            .ownership_state,
        DownloadOwnershipState::Owned,
        "subscription delete late receipt must preserve concurrent new owner"
    );
}
