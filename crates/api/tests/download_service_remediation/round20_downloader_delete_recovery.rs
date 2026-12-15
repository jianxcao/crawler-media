use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use axum::http::StatusCode;
use domain::DownloaderId;
use serde_json::{Value, json};
use store::{
    AcceptDownloadOperationInput, BoostProtectionState, BoostReservationStage, BoostTaskState,
    DeleteDownloaderStatus, DownloadOperationFilter, DownloadOperationState,
    DownloadOwnershipState, DownloadProvenanceKind, RecordDownloadOwnershipInput,
    ReserveBoostProvisionalInput, TransitionDownloadOperationInput, UpsertBoostTaskFactInput,
};
use tower::ServiceExt;

use super::lifecycle::FakeServer;
use super::plugin_http_support::{TOKEN, req_json};
use super::round14_pending_lifecycle::{open_env_on_dir, snapshot_sqlite_dir};
use super::round16_wanted_settlement::{fixture::R17WantedFixture, setup_r17_wanted_fixture};
use super::writer_hold::WriterHold;

async fn read_json(resp: axum::response::Response) -> (StatusCode, Value) {
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

async fn submit_two_downloaders(f: &R17WantedFixture, prefix: &str) -> (String, String, String) {
    let enc1 = format!("{}/{prefix}-other.torrent", f.url1);
    let enc2 = format!("{}/{prefix}-target.torrent", f.url2);
    for (suffix, dl, title, enc, size) in [
        ("other", f.dl1, "CrashShow.S01E01.1080p.WEB-DL", &enc1, 4096),
        (
            "target",
            f.dl2,
            "CrashShow.S01E02.1080p.WEB-DL",
            &enc2,
            8192,
        ),
    ] {
        let key = format!("{prefix}-{suffix}");
        let (st, body) = read_json(
            f.env
                .app
                .clone()
                .oneshot(req_json(
                    "POST",
                    "/api/v1/downloaders/submit",
                    Some(TOKEN),
                    &[("Idempotency-Key", key.as_str())],
                    Some(json!({
                        "subscribe_id": f.sub_id.to_string(),
                        "downloader_id": dl.to_string(),
                        "site_id": f.site_id.to_string(),
                        "title": title,
                        "download_url": enc,
                        "size_bytes": size,
                        "force": true
                    })),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
    }
    let store = f.env.state.store();
    let dl1_op = store
        .list_download_operations(
            &DownloadOperationFilter {
                downloader_id: Some(f.dl1),
                ..Default::default()
            },
            None,
            Some(10),
        )
        .unwrap()
        .items
        .remove(0);
    let dl2_op = store
        .list_download_operations(
            &DownloadOperationFilter {
                downloader_id: Some(f.dl2),
                ..Default::default()
            },
            None,
            Some(10),
        )
        .unwrap()
        .items
        .remove(0);
    (
        dl1_op.ownership_tag,
        dl2_op.ownership_tag,
        dl2_op.operation_id,
    )
}

async fn send_delete(app: &axum::Router, id: DownloaderId) -> (StatusCode, Value) {
    read_json(
        app.clone()
            .oneshot(req_json(
                "DELETE",
                &format!("/api/v1/downloaders/{id}"),
                Some(TOKEN),
                &[],
                None,
            ))
            .await
            .unwrap(),
    )
    .await
}

fn seed_dl2_boost_and_retained_rows(
    store: &store::Store,
    dl2: DownloaderId,
    site_id: domain::SiteId,
    op_id: &str,
) {
    let entries = [
        (
            "cm-op:r20-active",
            "r20-active-fact",
            "1111111111111111111111111111111111111111",
            BoostTaskState::Downloading,
            2000i64,
            0i64,
        ),
        (
            "cm-op:r20-retained",
            "r20-retained-fact",
            "2222222222222222222222222222222222222222",
            BoostTaskState::RetainedOnly,
            0,
            12345,
        ),
        (
            "cm-op:r20-planned",
            "r20-planned-fact",
            "3333333333333333333333333333333333333333",
            BoostTaskState::CleanupPlanned,
            0,
            23456,
        ),
    ];
    for (tag, fact_id, hash, state, occupied, retained) in entries {
        store
            .record_download_ownership(&RecordDownloadOwnershipInput {
                downloader_id: dl2,
                ownership_tag: tag.into(),
                info_hash: Some(hash.into()),
                operation_id: op_id.into(),
                subscribe_id: None,
                plugin_id: Some("org.example.boost".into()),
                subject: "plugin:org.example.boost".into(),
                site_id: Some(site_id),
                enclosure: format!("https://pt.example/{fact_id}.torrent"),
                ownership_state: DownloadOwnershipState::Owned,
                provenance_kind: DownloadProvenanceKind::CreatedFresh,
                verified_bytes: Some(occupied.max(retained)),
                bytes_digest: None,
                endpoint_fingerprint: None,
                session_id: None,
                task_instance_id: None,
                fresh_creation_proof: None,
                now_utc: 100,
            })
            .unwrap();
        store
            .upsert_boost_task_fact(&UpsertBoostTaskFactInput {
                task_fact_id: fact_id.into(),
                plugin_id: "org.example.boost".into(),
                quota_key: "q-r20-crash".into(),
                downloader_id: dl2,
                ownership_tag: tag.into(),
                info_hash: hash.into(),
                site_id: Some(site_id),
                state,
                occupied_bytes: occupied,
                retained_bytes: retained,
                hr_active: Some(false),
                hr_until: None,
                hold_until: None,
                free_until: None,
                protection_state: BoostProtectionState::Eligible,
                protection_reason: None,
                observed_at: 100,
                expected_revision: None,
                now_utc: 100,
            })
            .unwrap();
    }
    store
        .reserve_boost_provisional(&ReserveBoostProvisionalInput {
            reservation_id: "r20-res-1".into(),
            operation_id: op_id.into(),
            quota_key: "q-r20-crash".into(),
            plugin_id: "org.example.boost".into(),
            site_id: Some(site_id),
            downloader_id: dl2,
            info_hash: Some("4444444444444444444444444444444444444444".into()),
            estimated_bytes: 5000,
            expires_at: Some(9_999_999_999),
            now_utc: 100,
        })
        .unwrap();
}

fn assert_cleaned_dl2_state(
    store: &store::Store,
    sub_id: domain::SubscribeId,
    dl1: DownloaderId,
    dl2: DownloaderId,
    dl1_tag: &str,
    dl2_tag: &str,
) {
    assert!(store.get_downloader(dl2).unwrap().is_none());
    assert!(
        store
            .list_pending_downloader_cleanups(10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .get_download_ownership(dl2, dl2_tag)
            .unwrap()
            .unwrap()
            .ownership_state,
        DownloadOwnershipState::Deleted
    );
    assert_eq!(
        store
            .get_download_ownership(dl2, "cm-op:r20-active")
            .unwrap()
            .unwrap()
            .ownership_state,
        DownloadOwnershipState::Deleted
    );
    for (tag, fact_id, expected_state, expected_bytes) in [
        (
            "cm-op:r20-retained",
            "r20-retained-fact",
            BoostTaskState::RetainedOnly,
            12345i64,
        ),
        (
            "cm-op:r20-planned",
            "r20-planned-fact",
            BoostTaskState::CleanupPlanned,
            23456i64,
        ),
    ] {
        assert_eq!(
            store
                .get_download_ownership(dl2, tag)
                .unwrap()
                .unwrap()
                .ownership_state,
            DownloadOwnershipState::Owned
        );
        let fact = store.get_boost_task_fact(fact_id).unwrap().unwrap();
        assert_eq!(fact.state, expected_state);
        assert_eq!(fact.retained_bytes, expected_bytes);
    }
    let active_fact = store
        .get_boost_task_fact("r20-active-fact")
        .unwrap()
        .unwrap();
    assert_eq!(active_fact.state, BoostTaskState::Cleaned);
    assert_eq!(active_fact.occupied_bytes, 0);
    let quota = store
        .get_boost_snapshot_facts("q-r20-crash", &[dl2])
        .unwrap();
    assert_eq!(quota.used_bytes, 0);
    assert_eq!(quota.reserved_bytes, 0);
    assert_eq!(quota.retained_file_bytes, 12345 + 23456);
    assert_eq!(store.load_pending(sub_id).unwrap().len(), 1);
    assert_eq!(store.load_pending_state(sub_id, "orphan").unwrap().len(), 1);
    assert_eq!(
        store
            .get_download_ownership(dl1, dl1_tag)
            .unwrap()
            .unwrap()
            .ownership_state,
        DownloadOwnershipState::Owned
    );
}

#[tokio::test]
async fn delete_downloader_resumes_after_subscribe_writer_busy() {
    let f = setup_r17_wanted_fixture(
        "CrashShow.S01E01.1080p.WEB-DL",
        "CrashShow.S01E02.1080p.WEB-DL",
    );
    let (dl1_tag, dl2_tag, dl2_op_id) = submit_two_downloaders(&f, "r20-busy").await;
    let store = f.env.state.store();
    assert_eq!(
        store
            .get_download_ownership(f.dl2, &dl2_tag)
            .unwrap()
            .unwrap()
            .ownership_state,
        DownloadOwnershipState::Owned
    );
    seed_dl2_boost_and_retained_rows(store.as_ref(), f.dl2, f.site_id, &dl2_op_id);

    // Hold Subscribe writer -> DELETE returns 503 runtime.busy after app.db deletion committed.
    let hold = WriterHold::acquire(store.clone(), store::Db::Subscribe);
    let (busy_status, busy_body) = send_delete(&f.env.app, f.dl2).await;
    assert_eq!(busy_status, StatusCode::SERVICE_UNAVAILABLE, "{busy_body}");
    assert_eq!(busy_body["error"]["code"], "runtime.busy", "{busy_body}");
    assert!(store.get_downloader(f.dl2).unwrap().is_none());
    drop(hold);

    // Retry DELETE after releasing Subscribe writer -> completes cleanup and returns 200.
    let (retry_status, retry_body) = send_delete(&f.env.app, f.dl2).await;
    assert_eq!(retry_status, StatusCode::OK, "{retry_body}");
    assert_eq!(retry_body["data"]["deleted"], true, "{retry_body}");
    assert_eq!(retry_body["data"]["orphaned_pending"], 1, "{retry_body}");
    assert_cleaned_dl2_state(store.as_ref(), f.sub_id, f.dl1, f.dl2, &dl1_tag, &dl2_tag);

    // Never-existed ID and already-completed ID both return 404 downloader.missing.
    for id in [DownloaderId::new(), f.dl2] {
        let (st, body) = send_delete(&f.env.app, id).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"]["code"], "downloader.missing", "{body}");
    }
}

#[tokio::test]
async fn delete_downloader_crash_recovery_and_concurrent_retries() {
    let f = setup_r17_wanted_fixture(
        "CrashShow.S01E01.1080p.WEB-DL",
        "CrashShow.S01E02.1080p.WEB-DL",
    );
    let (dl1_tag, dl2_tag, dl2_op_id) = submit_two_downloaders(&f, "r20-crash").await;
    let store = f.env.state.store();
    for (suffix, val) in [
        ("api_key", "secret-k"),
        ("verified", "true"),
        ("last_error", "err-x"),
    ] {
        store
            .put_setting(&format!("downloader.{}.{suffix}", f.dl2), val)
            .unwrap();
    }
    seed_dl2_boost_and_retained_rows(store.as_ref(), f.dl2, f.site_id, &dl2_op_id);

    // Crash breakpoint 1: app.db deletion committed, Subscribe cleanup not run yet.
    assert_eq!(
        store.delete_downloader(f.dl2).unwrap(),
        DeleteDownloaderStatus::Deleted
    );
    for suffix in ["api_key", "verified", "last_error"] {
        assert!(
            store
                .get_setting(&format!("downloader.{}.{suffix}", f.dl2))
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(
        store.list_pending_downloader_cleanups(10).unwrap(),
        vec![f.dl2]
    );

    let snap1 = tempfile::tempdir_in("/tmp").unwrap();
    snapshot_sqlite_dir(&f._dir.path().join("data"), snap1.path());
    let (state1, _) = open_env_on_dir(snap1.path(), net_guard::TargetPolicy::production());
    let loop_handle = api::spawn_job_loop(state1.clone());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !state1
        .store()
        .list_pending_downloader_cleanups(10)
        .unwrap()
        .is_empty()
    {
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    loop_handle.shutdown().await.unwrap();
    assert_cleaned_dl2_state(
        state1.store().as_ref(),
        f.sub_id,
        f.dl1,
        f.dl2,
        &dl1_tag,
        &dl2_tag,
    );

    // Crash breakpoint 2: Subscribe cleanup committed, app.db cleanup marker still present.
    assert_eq!(
        store.retire_deleted_downloader_records(f.dl2, 200).unwrap(),
        1
    );
    let rev_own = store
        .get_download_ownership(f.dl2, &dl2_tag)
        .unwrap()
        .unwrap()
        .revision;
    let rev_fact = store
        .get_boost_task_fact("r20-active-fact")
        .unwrap()
        .unwrap()
        .revision;
    let res = store
        .get_boost_reservation_by_operation(&dl2_op_id)
        .unwrap()
        .unwrap();
    assert_eq!(res.stage, BoostReservationStage::Released);
    let rev_res = res.revision;

    let snap2 = tempfile::tempdir_in("/tmp").unwrap();
    snapshot_sqlite_dir(&f._dir.path().join("data"), snap2.path());
    let (state2, app2) = open_env_on_dir(snap2.path(), net_guard::TargetPolicy::production());
    let mut handles = Vec::new();
    for _ in 0..4 {
        let app_c = app2.clone();
        let dl2 = f.dl2;
        handles.push(tokio::spawn(async move { send_delete(&app_c, dl2).await }));
    }
    let mut ok_count = 0usize;
    for h in handles {
        let (st, body) = h.await.unwrap();
        assert!(
            matches!(
                st,
                StatusCode::OK | StatusCode::NOT_FOUND | StatusCode::SERVICE_UNAVAILABLE
            ),
            "{st}: {body}"
        );
        if st == StatusCode::OK {
            ok_count += 1;
            assert_eq!(body["data"]["orphaned_pending"], 0, "{body}");
        }
    }
    assert!(ok_count >= 1);
    assert_cleaned_dl2_state(
        state2.store().as_ref(),
        f.sub_id,
        f.dl1,
        f.dl2,
        &dl1_tag,
        &dl2_tag,
    );
    assert_eq!(
        state2
            .store()
            .get_download_ownership(f.dl2, &dl2_tag)
            .unwrap()
            .unwrap()
            .revision,
        rev_own
    );
    assert_eq!(
        state2
            .store()
            .get_boost_task_fact("r20-active-fact")
            .unwrap()
            .unwrap()
            .revision,
        rev_fact
    );
    assert_eq!(
        state2
            .store()
            .get_boost_reservation_by_operation(&dl2_op_id)
            .unwrap()
            .unwrap()
            .revision,
        rev_res
    );
}

#[tokio::test]
async fn deletion_waits_for_accepted_delivery_to_settle() {
    let f = setup_r17_wanted_fixture(
        "CrashShow.S01E01.1080p.WEB-DL",
        "CrashShow.S01E02.1080p.WEB-DL",
    );
    let enc2 = format!("{}/r21-in-flight.torrent", f.url2);
    {
        let mut g = f.tx2_state.lock().unwrap();
        g.torrents.clear();
        g.pause_after_add = true;
        g.add_entered.store(false, Ordering::SeqCst);
        g.release_add.store(false, Ordering::SeqCst);
    }

    // 1) Start POST to dl2 (A) and pause after Transmission accepts the torrent.
    let app_post = f.env.app.clone();
    let enc2_c = enc2.clone();
    let (sub_id, dl2, site_id) = (f.sub_id, f.dl2, f.site_id);
    let post_task = tokio::spawn(async move {
        read_json(
            app_post
                .oneshot(req_json(
                    "POST",
                    "/api/v1/downloaders/submit",
                    Some(TOKEN),
                    &[("Idempotency-Key", "r21-excl-a")],
                    Some(json!({
                        "subscribe_id": sub_id.to_string(),
                        "downloader_id": dl2.to_string(),
                        "site_id": site_id.to_string(),
                        "title": "CrashShow.S01E02.1080p.WEB-DL",
                        "download_url": enc2_c,
                        "size_bytes": 8192,
                        "force": true
                    })),
                ))
                .await
                .unwrap(),
        )
        .await
    });
    let entered = f.tx2_state.lock().unwrap().add_entered.clone();
    let release = f.tx2_state.lock().unwrap().release_add.clone();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !entered.load(Ordering::SeqCst) {
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // Snapshot while dl2 has a persisted Submitting row (after Transmission accepted, before HTTP reply).
    let snap_submitting = tempfile::tempdir_in("/tmp").unwrap();
    snapshot_sqlite_dir(&f._dir.path().join("data"), snap_submitting.path());

    // 2) While dl2 is in-flight: DELETE dl2 must fail with 503 runtime.busy and keep dl2 config;
    //    meanwhile deleting unrelated dl1 (B) must succeed concurrently.
    let (st_busy, body_busy) = send_delete(&f.env.app, f.dl2).await;
    assert_eq!(st_busy, StatusCode::SERVICE_UNAVAILABLE, "{body_busy}");
    assert_eq!(body_busy["error"]["code"], "runtime.busy", "{body_busy}");
    assert!(
        f.env.state.store().get_downloader(f.dl2).unwrap().is_some(),
        "dl2 config must remain intact while delivery is in-flight"
    );
    let (st_other, body_other) = send_delete(&f.env.app, f.dl1).await;
    assert_eq!(
        st_other,
        StatusCode::OK,
        "parallel delete of unrelated dl1 must succeed: {body_other}"
    );

    // 3) Release dl2 RPC -> POST returns 200 with Submitted + Owned; next DELETE dl2 succeeds with 1 orphan.
    release.store(true, Ordering::SeqCst);
    let (st_post, body_post) = post_task.await.unwrap();
    assert_eq!(
        st_post,
        StatusCode::OK,
        "settled POST must return 200: {body_post}"
    );
    let store = f.env.state.store();
    let op = store
        .list_download_operations(
            &DownloadOperationFilter {
                downloader_id: Some(f.dl2),
                ..Default::default()
            },
            None,
            Some(10),
        )
        .unwrap()
        .items
        .remove(0);
    assert_eq!(op.state, DownloadOperationState::Submitted);
    assert_eq!(
        store
            .get_download_ownership(f.dl2, &op.ownership_tag)
            .unwrap()
            .unwrap()
            .ownership_state,
        DownloadOwnershipState::Owned
    );
    assert_eq!(f.tx2_state.lock().unwrap().torrents.len(), 1);

    let (st_del, body_del) = send_delete(&f.env.app, f.dl2).await;
    assert_eq!(st_del, StatusCode::OK, "{body_del}");
    assert_eq!(body_del["data"]["orphaned_pending"], 1, "{body_del}");
    assert_eq!(
        store.load_pending_state(f.sub_id, "orphan").unwrap().len(),
        1
    );
    assert_eq!(f.tx2_state.lock().unwrap().torrents.len(), 1);

    // 4) Restart case: reopen snapshot with persisted Submitting row while dl2 config is still available
    //    and tx2 still holds the accepted torrent -> DELETE dl2 reconciles Submitting -> Submitted first!
    let policy = net_guard::TargetPolicy::production()
        .with_test_loopback_socket(f._srv1.addr())
        .with_test_loopback_socket(f._srv2.addr());
    let (reopened_state, reopened_app) = open_env_on_dir(snap_submitting.path(), policy);
    let (st_rdel, body_rdel) = send_delete(&reopened_app, f.dl2).await;
    assert_eq!(st_rdel, StatusCode::OK, "{body_rdel}");
    assert_eq!(body_rdel["data"]["orphaned_pending"], 1, "{body_rdel}");
    let r_op = reopened_state
        .store()
        .get_download_operation(&op.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        r_op.state,
        DownloadOperationState::Submitted,
        "persisted Submitting op must reconcile to Submitted before deleting dl2"
    );

    // 5) Delete-first ordering: DELETE acquires exclusive admission first while config is still
    //    in app.db, then POST targeting that downloader must be rejected with 0 adds on remote.
    assert_delete_first_blocks_new_delivery().await;
}

async fn assert_delete_first_blocks_new_delivery() {
    let f2 = setup_r17_wanted_fixture(
        "CrashShow.S01E01.1080p.WEB-DL",
        "CrashShow.S01E02.1080p.WEB-DL",
    );
    let get_entered = Arc::new(AtomicBool::new(false));
    let release_get = Arc::new(AtomicBool::new(false));
    let add_hits = Arc::new(AtomicUsize::new(0));
    let (ge_c, rg_c, ah_c) = (
        Arc::clone(&get_entered),
        Arc::clone(&release_get),
        Arc::clone(&add_hits),
    );
    let tx_srv = FakeServer::start(move |req, stream| {
        let body_str = String::from_utf8_lossy(&req.body);
        let body = if body_str.contains("session-get") {
            r#"{"result":"success","arguments":{"rpc-version":17,"version":"4.0.6"}}"#.to_string()
        } else if body_str.contains("torrent-get") {
            ge_c.store(true, Ordering::SeqCst);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !rg_c.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            r#"{"result":"success","arguments":{"torrents":[]}}"#.to_string()
        } else if body_str.contains("torrent-add") {
            ah_c.fetch_add(1, Ordering::SeqCst);
            r#"{"result":"success","arguments":{"torrent-added":{"id":1,"hashString":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}}"#.to_string()
        } else {
            r#"{"result":"success","arguments":{}}"#.to_string()
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: s1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    });
    let dl_target = DownloaderId::new();
    let store = f2.env.state.store();
    store
        .insert_downloader(&store::DownloaderRow {
            id: dl_target,
            name: "R21DelFirst".into(),
            kind: "transmission".into(),
            url: format!("{}/transmission/rpc", tx_srv.url()),
            username: None,
            password: None,
            api_key: None,
            category: None,
            path_maps: vec![],
            is_default: false,
            enabled: true,
        })
        .unwrap();
    let accepted = store
        .accept_download_operation(&AcceptDownloadOperationInput {
            operation_id: "r21-del-first-op".into(),
            idempotency_key: "r21-del-first-lk".into(),
            source_kind: "manual".into(),
            subscribe_id: None,
            plugin_id: None,
            subject: "CrashShow.S01E02.1080p.WEB-DL".into(),
            cause_id: "test".into(),
            site_id: Some(f2.site_id),
            downloader_id: Some(dl_target),
            endpoint_fingerprint: None,
            enclosure: format!("{}/r21-del-first-seed.torrent", f2.url2),
            ownership_tag: "cm-op:r21-del-first-op".into(),
            info_hash: Some("1111111111111111111111111111111111111111".into()),
            bytes_digest: None,
            verified_bytes: None,
            request_digest: "r21-del-first-digest".into(),
            now_utc: 1_700_000_000,
        })
        .unwrap();
    store
        .transition_download_operation(&TransitionDownloadOperationInput {
            operation_id: accepted.operation.operation_id,
            expected_revision: accepted.operation.revision,
            next_state: DownloadOperationState::Submitting,
            downloader_id: Some(dl_target),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            submit_tags: None,
            requested_paused: None,
            info_hash: None,
            bytes_digest: None,
            verified_bytes: None,
            outcome_code: None,
            error_message: None,
            submitted_at: None,
            now_utc: 1_700_000_001,
        })
        .unwrap();
    let del_app = f2.env.app.clone();
    let del_task = tokio::spawn(async move { send_delete(&del_app, dl_target).await });
    let wait_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !get_entered.load(Ordering::SeqCst) {
        assert!(std::time::Instant::now() < wait_deadline);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let enc_zero = format!("{}/r21-del-first.torrent", f2.url2);
    let submit_payload = json!({
        "subscribe_id": f2.sub_id.to_string(),
        "downloader_id": dl_target.to_string(),
        "site_id": f2.site_id.to_string(),
        "title": "CrashShow.S01E02.1080p.WEB-DL",
        "download_url": enc_zero,
        "size_bytes": 8192,
        "force": true
    });
    let (st_blocked, body_blocked) = read_json(
        f2.env
            .app
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &[("Idempotency-Key", "r21-del-first")],
                Some(submit_payload.clone()),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        st_blocked,
        StatusCode::SERVICE_UNAVAILABLE,
        "delivery after delete claimed admission must fail busy: {body_blocked}"
    );
    assert_eq!(
        body_blocked["error"]["code"], "runtime.busy",
        "{body_blocked}"
    );
    assert_eq!(
        add_hits.load(Ordering::SeqCst),
        0,
        "dl_target must receive 0 adds when delete won admission first"
    );
    release_get.store(true, Ordering::SeqCst);
    let (st_done, body_done) = del_task.await.unwrap();
    assert_eq!(st_done, StatusCode::OK, "{body_done}");
    let (st_after, body_after) = read_json(
        f2.env
            .app
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &[("Idempotency-Key", "r21-del-after")],
                Some(submit_payload),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_after, StatusCode::NOT_FOUND, "{body_after}");
    assert_eq!(add_hits.load(Ordering::SeqCst), 0);
}
