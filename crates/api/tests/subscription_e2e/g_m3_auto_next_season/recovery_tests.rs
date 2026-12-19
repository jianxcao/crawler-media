use axum::http::StatusCode;
use serde_json::json;
use tower::ServiceExt;

use super::super::common::request;
use super::super::fake_catalog::{FakeCatalog, date_in, tv_subscribe};
use super::super::harness::{Harness, TOKEN, probed_video};
use super::{E01, after_app_failure_fixture, block_notice, tick_followups_at};

#[tokio::test]
async fn read_only_mid_sweep_does_not_defer() {
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    let h = Harness::with_catalog(catalog.clone());
    let id = after_app_failure_fixture(&h, false).await;
    let fault = block_notice(&h, id);
    assert!(h.transfer(id).await.is_err());
    fault.execute_batch("DROP TRIGGER fail_notice").unwrap();
    drop(fault);

    let state = h.state.clone();
    *catalog.on_completion.lock() = Some((
        2,
        Box::new(move |_, _| {
            let _ = state.with_instance_writable(false);
        }),
    ));
    let now = api::job_loop::unix_now() + 31;
    tick_followups_at(&h, now).await;

    let store = h.state.store();
    assert!(!h.state.instance_writable());
    assert_eq!(
        store
            .due_subscribe_completions(now * 1000, 32)
            .unwrap()
            .len(),
        1,
        "read-only mid-sweep must not push ready_at_ms forward"
    );

    let _ = h.state.clone().with_instance_writable(true);
    tick_followups_at(&h, now).await;
    assert!(store.pending_subscribe_completion(id).unwrap().is_none());
    assert_eq!(store.list_all_subscribes().unwrap().len(), 2);
}

#[tokio::test]
async fn read_only_mid_sweep_keeps_second_due_event_ready_at_original_time() {
    let catalog = FakeCatalog::with_episodes(&[
        (1, 1, Some(date_in(-30))),
        (1, 2, Some(date_in(-20))),
        (2, 1, Some(date_in(-1))),
    ]);
    let h = Harness::with_catalog(catalog.clone());
    let id1 = after_app_failure_fixture(&h, false).await;
    let id2 = tv_subscribe(
        &h,
        json!({ "kind": "tv", "season": 1, "episode_from": 2, "episode_to": 2 }),
        json!({ "auto_next_season": true }),
    )
    .await;
    let e02 = "The.Long.Watch.S01E02.1080p.WEB-DL.x264-GRP";
    h.set_search_rows(&[(e02, 2)]);
    h.scheduled_search(id2).await.unwrap();
    let video = probed_video(1080, "h264", false);
    h.qb.complete(1, e02, &[(&format!("{e02}.mkv"), &video)]);
    let conn = rusqlite::Connection::open(h.tmp.path().join("data/app.db")).unwrap();
    conn.execute_batch(&format!(
        "CREATE TRIGGER fail_notice_1 BEFORE INSERT ON settings
           WHEN NEW.key='subscribe.completed:{id1}'
           BEGIN SELECT RAISE(ABORT,'synthetic App failure'); END;
         CREATE TRIGGER fail_notice_2 BEFORE INSERT ON settings
           WHEN NEW.key='subscribe.completed:{id2}'
           BEGIN SELECT RAISE(ABORT,'synthetic App failure'); END;"
    ))
    .unwrap();
    assert!(h.transfer(id1).await.is_err());
    assert!(h.transfer(id2).await.is_err());
    conn.execute_batch("DROP TRIGGER fail_notice_1; DROP TRIGGER fail_notice_2;")
        .unwrap();
    drop(conn);

    let state = h.state.clone();
    *catalog.on_completion.lock() = Some((
        2,
        Box::new(move |_, _| {
            let _ = state.with_instance_writable(false);
        }),
    ));
    let now = api::job_loop::unix_now() + 31;
    tick_followups_at(&h, now).await;

    let store = h.state.store();
    let due = store.due_subscribe_completions(now * 1000, 32).unwrap();
    assert_eq!(due.len(), 2, "both events must keep original ready_at_ms");
    assert!(due.iter().any(|ev| ev.subscribe_id == id1));
    assert!(due.iter().any(|ev| ev.subscribe_id == id2));
    // Re-running with E01 constant referenced keeps compiler quiet if unused later.
    let _ = E01;
}

#[tokio::test]
async fn read_only_while_waiting_on_subscribe_writer_does_not_defer() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    let h = Harness::with_catalog(catalog);
    let id = after_app_failure_fixture(&h, false).await;
    let fault = block_notice(&h, id);
    assert!(h.transfer(id).await.is_err());
    fault.execute_batch("DROP TRIGGER fail_notice").unwrap();
    drop(fault);

    let store = h.state.store();
    let event = store.pending_subscribe_completion(id).unwrap().unwrap();
    let now = api::job_loop::unix_now() + 31;
    let writable = Arc::new(AtomicBool::new(true));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let holder_store = store.clone();
    let holder = std::thread::spawn(move || {
        holder_store
            .with_writer(store::Db::Subscribe, |_| {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            })
            .unwrap();
    });
    entered_rx.recv().unwrap();

    let worker_store = store.clone();
    let worker_event = event.clone();
    let worker_writable = writable.clone();
    let worker = std::thread::spawn(move || {
        worker_store.defer_subscribe_completion(&worker_event, (now + 30) * 1000, || {
            worker_writable.load(Ordering::SeqCst)
        })
    });
    std::thread::sleep(std::time::Duration::from_millis(50));
    writable.store(false, Ordering::SeqCst);
    release_tx.send(()).unwrap();

    holder.join().unwrap();
    assert!(!worker.join().unwrap().unwrap());
    let due = store.due_subscribe_completions(now * 1000, 32).unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].event_id, event.event_id);
}

#[tokio::test]
async fn completed_restart_recovery_respects_full_backoff_window() {
    use std::sync::Arc;
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    let mut h = Harness::with_catalog(catalog.clone());
    let id = after_app_failure_fixture(&h, false).await;
    let enable = h
        .app
        .clone()
        .oneshot(request(
            "PUT",
            "/api/v1/subscriptions/settings",
            Some(TOKEN),
            json!({ "auto_delete_completed": true }),
        ))
        .await
        .unwrap();
    assert_eq!(enable.status(), StatusCode::OK);

    let fault = block_notice(&h, id);
    assert!(h.transfer(id).await.is_err());
    let pending = h
        .state
        .store()
        .pending_subscribe_completion(id)
        .unwrap()
        .unwrap();
    fault.execute_batch("DROP TRIGGER fail_notice").unwrap();
    drop(fault);

    h.restart(Arc::new(
        downloader::QbitDownloader::connect(h.qb.config()).unwrap(),
    ));
    h.state = h.state.clone().with_catalog(catalog.clone());
    h.app = api::router(h.state.clone());

    let fail_once = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let flag = fail_once.clone();
    *catalog.observe_episodes.lock() = Some(Arc::new(move |_| {
        if flag.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err("transient next-season failure".into());
        }
        Ok(())
    }));

    let t = api::job_loop::unix_now() + 31;
    tick_followups_at(&h, t).await;
    let store = h.state.store();
    assert_eq!(
        store
            .pending_subscribe_completion(id)
            .unwrap()
            .unwrap()
            .event_id,
        pending.event_id
    );
    assert!(
        store
            .due_subscribe_completions((t + 29) * 1000, 32)
            .unwrap()
            .is_empty(),
        "ordinary failure must stay deferred at t + 29"
    );
    assert_eq!(
        store
            .due_subscribe_completions((t + 30) * 1000, 32)
            .unwrap()
            .len(),
        1,
        "deferred event must become due at t + 30"
    );

    tick_followups_at(&h, t + 30).await;
    assert!(store.get_subscribe(id).unwrap().is_none());
    assert!(store.pending_subscribe_completion(id).unwrap().is_none());
    let others = store.list_all_subscribes().unwrap();
    assert_eq!(others.len(), 1);
    assert!(matches!(
        others[0].coverage,
        domain::Coverage::Tv { season: 2, .. }
    ));
}
