//! Round 26 retirement, admission, late-delete snapshot, and replay regressions.

#[path = "round26_retire_r5.rs"]
mod r5;
#[path = "round26_retire_r6.rs"]
mod r6;
#[path = "round27_removal.rs"]
mod round27_removal;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use store::{
    AcceptDownloadOperationInput, DownloadOperationState, TransitionDownloadOperationInput,
};
use tower::ServiceExt;

use super::plugin_http_support::{TOKEN, req_json};
use super::round21_downloader_retirement::read_json;
use super::round21_downloader_retirement::round23_delete_target_and_admission::{
    RemoveBarrierTxState, setup_dynamic_two_tx_fixture,
};
use super::writer_hold::WriterHold;

fn wait_until_get_entered(state: &Arc<Mutex<RemoveBarrierTxState>>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !state.lock().unwrap().get_entered.load(Ordering::SeqCst) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for torrent-get"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn seed_unknown_op(
    store: &api::Store,
    dl_id: domain::DownloaderId,
    site_id: domain::SiteId,
    sub_id: domain::SubscribeId,
    hash: &str,
    enc: &str,
    op_id: &str,
) {
    let acc = store
        .accept_download_operation(&AcceptDownloadOperationInput {
            operation_id: op_id.into(),
            idempotency_key: format!("ik-{op_id}"),
            source_kind: "manual".into(),
            subscribe_id: Some(sub_id),
            plugin_id: None,
            subject: "user:test".into(),
            cause_id: "r26".into(),
            site_id: Some(site_id),
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            enclosure: enc.into(),
            ownership_tag: format!("cm-op:{op_id}"),
            info_hash: Some(hash.into()),
            bytes_digest: Some(format!("dig-{op_id}")),
            verified_bytes: Some(4096),
            request_digest: format!("req-{op_id}"),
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
            info_hash: Some(hash.into()),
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
            next_state: DownloadOperationState::Unknown,
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            submit_tags: None,
            requested_paused: None,
            info_hash: Some(hash.into()),
            bytes_digest: Some(format!("dig-{op_id}")),
            verified_bytes: Some(4096),
            outcome_code: None,
            error_message: Some("unknown".into()),
            submitted_at: None,
            now_utc: 1_700_000_002,
        })
        .unwrap();
}

async fn delete_task_status(
    app: &axum::Router,
    hash: &str,
    dl_id: domain::DownloaderId,
) -> (StatusCode, serde_json::Value) {
    read_json(
        app.clone()
            .oneshot(req_json(
                "DELETE",
                &format!("/api/v1/downloaders/tasks/{hash}?downloader_id={dl_id}"),
                Some(TOKEN),
                &[],
                None,
            ))
            .await
            .unwrap(),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round26_cancelled_retire_keeps_exclusive_admission() {
    let f = setup_dynamic_two_tx_fixture();
    // Part 1: cancel DELETE /downloaders/{A} while reconcile RPC is still running.
    seed_unknown_op(
        f.state.store().as_ref(),
        f.dl_a,
        f.site_id,
        f.sub_id,
        &f.hash,
        &f.enc,
        "r26-r1-rpc",
    );
    f.tx_a_state
        .lock()
        .unwrap()
        .pause_get
        .store(true, Ordering::SeqCst);

    let app_c = f.app.clone();
    let retire_url = format!("/api/v1/downloaders/{}", f.dl_a);
    let retire_handle = tokio::spawn(async move {
        app_c
            .oneshot(req_json("DELETE", &retire_url, Some(TOKEN), &[], None))
            .await
    });
    wait_until_get_entered(&f.tx_a_state);
    retire_handle.abort();
    assert!(retire_handle.await.unwrap_err().is_cancelled());

    let (st_a_busy, b_a_busy) = delete_task_status(&f.app, &f.hash, f.dl_a).await;
    assert_eq!(
        st_a_busy,
        StatusCode::SERVICE_UNAVAILABLE,
        "A locked during RPC: {b_a_busy}"
    );
    let (st_b_ok, b_b_ok) =
        delete_task_status(&f.app, "0000000000000000000000000000000000000000", f.dl_b).await;
    assert_eq!(st_b_ok, StatusCode::OK, "B unaffected: {b_b_ok}");

    f.tx_a_state
        .lock()
        .unwrap()
        .release_get
        .store(true, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(5);
    while delete_task_status(&f.app, &f.hash, f.dl_a).await.0 != StatusCode::OK {
        assert!(
            Instant::now() < deadline,
            "A guard must release after reconcile exits"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Part 2: cancel DELETE /downloaders/{A} while store_write waits on App writer.
    seed_unknown_op(
        f.state.store().as_ref(),
        f.dl_a,
        f.site_id,
        f.sub_id,
        &f.hash,
        &f.enc,
        "r26-r1-write",
    );
    f.tx_a_state
        .lock()
        .unwrap()
        .pause_get
        .store(false, Ordering::SeqCst);
    let app_hold = WriterHold::acquire(f.state.store(), store::Db::App);
    let app_c2 = f.app.clone();
    let retire_url2 = format!("/api/v1/downloaders/{}", f.dl_a);
    let retire_handle2 = tokio::spawn(async move {
        app_c2
            .oneshot(req_json("DELETE", &retire_url2, Some(TOKEN), &[], None))
            .await
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while f
        .state
        .store()
        .get_download_operation("r26-r1-write")
        .unwrap()
        .unwrap()
        .state
        != DownloadOperationState::Failed
    {
        assert!(
            Instant::now() < deadline,
            "reconcile should settle r26-r1-write"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    retire_handle2.abort();
    assert!(retire_handle2.await.unwrap_err().is_cancelled());

    let (st_a_write_busy, b_a_write_busy) = delete_task_status(&f.app, &f.hash, f.dl_a).await;
    assert_eq!(
        st_a_write_busy,
        StatusCode::SERVICE_UNAVAILABLE,
        "A locked on write wait: {b_a_write_busy}"
    );
    let (st_b_ok2, b_b_ok2) =
        delete_task_status(&f.app, "0000000000000000000000000000000000000000", f.dl_b).await;
    assert_eq!(
        st_b_ok2,
        StatusCode::OK,
        "B works while App writer held: {b_b_ok2}"
    );
    drop(app_hold);

    let deadline = Instant::now() + Duration::from_secs(5);
    while f.state.store().get_downloader(f.dl_a).unwrap().is_some() {
        assert!(
            Instant::now() < deadline,
            "retire worker must finish deleting A"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (st_after, _) = read_json(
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
        st_after,
        StatusCode::NOT_FOUND,
        "guard released after worker exits"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round26_retire_guard_releases_on_errors_and_restart_recovers_cleanup() {
    let f = setup_dynamic_two_tx_fixture();
    let retire_url = format!("/api/v1/downloaders/{}", f.dl_a);

    // 1. Worker unable to schedule (http_work exhausted) -> 503 and guard released.
    let mut reservations = Vec::new();
    while let Ok(res) = f.state.http_work.try_reserve() {
        reservations.push(res);
    }
    let (st_sched, _) = read_json(
        f.app
            .clone()
            .oneshot(req_json("DELETE", &retire_url, Some(TOKEN), &[], None))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_sched, StatusCode::SERVICE_UNAVAILABLE);
    drop(reservations);
    assert_eq!(
        delete_task_status(&f.app, &f.hash, f.dl_a).await.0,
        StatusCode::OK
    );

    // 2. Reconcile failure (unreachable endpoint with Unknown op) -> 503 and guard released.
    seed_unknown_op(
        f.state.store().as_ref(),
        f.dl_a,
        f.site_id,
        f.sub_id,
        &f.hash,
        &f.enc,
        "r26-r1-err",
    );
    let orig_url = f.state.store().get_downloader(f.dl_a).unwrap().unwrap().url;
    f.state
        .store()
        .mutate_downloader(f.dl_a, true, |row| {
            row.url = "http://127.0.0.1:1".into();
            Ok(())
        })
        .unwrap();
    let (st_uncertain, _) = read_json(
        f.app
            .clone()
            .oneshot(req_json("DELETE", &retire_url, Some(TOKEN), &[], None))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_uncertain, StatusCode::SERVICE_UNAVAILABLE);
    f.state
        .store()
        .mutate_downloader(f.dl_a, true, |row| {
            row.url = orig_url;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        delete_task_status(&f.app, &f.hash, f.dl_a).await.0,
        StatusCode::OK
    );

    // 3. Writer busy on App DB -> 503 and guard released.
    let app_hold = WriterHold::acquire(f.state.store(), store::Db::App);
    let (st_busy, _) = read_json(
        f.app
            .clone()
            .oneshot(req_json("DELETE", &retire_url, Some(TOKEN), &[], None))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_busy, StatusCode::SERVICE_UNAVAILABLE);
    drop(app_hold);
    assert_eq!(
        delete_task_status(&f.app, &f.hash, f.dl_a).await.0,
        StatusCode::OK
    );

    // 4. Partial delete (App delete succeeds, Subscribe retire hits WriteBusy) -> restart recovers.
    let sub_hold = WriterHold::acquire(f.state.store(), store::Db::Subscribe);
    let (st_partial, _) = read_json(
        f.app
            .clone()
            .oneshot(req_json("DELETE", &retire_url, Some(TOKEN), &[], None))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st_partial, StatusCode::SERVICE_UNAVAILABLE);
    drop(sub_hold);
    assert!(f.state.store().get_downloader(f.dl_a).unwrap().is_none());
    assert!(
        f.state
            .store()
            .list_pending_downloader_cleanups(64)
            .unwrap()
            .contains(&f.dl_a),
        "unfinished cleanup must remain queued for restart recovery"
    );
    let data_dir = f._dir.path().join("data");
    let _keep_dir = f._dir;
    drop(f.app);
    drop(f.state);
    drop(f._srv);
    drop(f._tx_a);
    drop(f._tx_b);
    let reopened = api::Store::open(&data_dir).unwrap();
    reopened
        .recover_downloader_deletions(1_800_000_000)
        .unwrap();
    assert!(
        reopened
            .list_pending_downloader_cleanups(64)
            .unwrap()
            .is_empty(),
        "startup recovery must complete pending downloader cleanup"
    );
}
