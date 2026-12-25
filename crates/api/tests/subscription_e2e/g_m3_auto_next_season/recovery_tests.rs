use axum::http::StatusCode;
use serde_json::json;
use tower::ServiceExt;

use super::super::common::request;
use super::super::fake_catalog::{FakeCatalog, date_in, tv_subscribe};
use super::super::harness::{Harness, TOKEN, probed_video};
use super::super::m4a_completed_state::{search_def_enabled, state_of};
use super::successor_tests::block_next_season_link;
use super::{E01, after_app_failure_fixture, block_notice, tick_followups_at};

#[tokio::test]
async fn cleanup_rechecks_after_writer_contention() {
    use std::{
        sync::{Arc, mpsc},
        time::Duration,
    };
    for interference in ["read_only", "disable_cleanup", "missing_file"] {
        let catalog = FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-1)))]);
        let h = Arc::new(Harness::with_catalog(catalog));
        let id = after_app_failure_fixture(&h, false).await;
        let patch = h
            .app
            .clone()
            .oneshot(request(
                "PATCH",
                &format!("/api/v1/subscriptions/{id}"),
                Some(TOKEN),
                json!({"auto_next_season":false}),
            ))
            .await
            .unwrap();
        assert_eq!(patch.status(), StatusCode::OK);
        let enable = h
            .app
            .clone()
            .oneshot(request(
                "PUT",
                "/api/v1/subscriptions/settings",
                Some(TOKEN),
                json!({"auto_delete_completed":true}),
            ))
            .await
            .unwrap();
        assert_eq!(enable.status(), StatusCode::OK);
        let fault = block_notice(&h, id);
        assert!(h.transfer(id).await.is_err());
        fault.execute_batch("DROP TRIGGER fail_notice").unwrap();
        drop(fault);
        let store = h.state.store();
        let event_id = store
            .pending_subscribe_completion(id)
            .unwrap()
            .unwrap()
            .event_id;
        let (entered, acquired) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let holder_store = store.clone();
        let holder = std::thread::spawn(move || {
            holder_store
                .with_writer(store::Db::Subscribe, |_| {
                    entered.send(()).unwrap();
                    released.recv_timeout(Duration::from_secs(10)).unwrap();
                    Ok(())
                })
                .unwrap();
        });
        acquired.recv_timeout(Duration::from_secs(5)).unwrap();
        let t = api::job_loop::unix_now() + 31;
        let worker_h = h.clone();
        let worker = tokio::spawn(async move { tick_followups_at(&worker_h, t).await });
        tokio::time::timeout(Duration::from_secs(5), async {
            while !worker.is_finished() && store.writer_waiters(store::Db::Subscribe) == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        match interference {
            "read_only" => {
                let _ = h.state.clone().with_instance_writable(false);
            }
            "disable_cleanup" => {
                store
                    .put_setting("subscribe.auto_delete_completed", "0")
                    .unwrap();
            }
            "missing_file" => {
                let files = h.library_files();
                assert_eq!(files.len(), 1);
                std::fs::remove_file(&files[0]).unwrap();
            }
            _ => unreachable!(),
        }
        release.send(()).unwrap();
        holder.join().unwrap();
        worker.await.unwrap();
        assert!(store.get_subscribe(id).unwrap().is_some(), "{interference}");
        assert_eq!(
            store
                .pending_subscribe_completion(id)
                .unwrap()
                .unwrap()
                .event_id,
            event_id
        );

        let _ = h.state.clone().with_instance_writable(true);
        tick_followups_at(&h, t + 30).await;
        assert!(store.pending_subscribe_completion(id).unwrap().is_none());
        match interference {
            "read_only" => assert!(store.get_subscribe(id).unwrap().is_none()),
            "disable_cleanup" => assert_eq!(state_of(&h, id), "completed"),
            "missing_file" => {
                assert_eq!(state_of(&h, id), "active");
                assert_eq!(search_def_enabled(&h, id), Some(true));
            }
            _ => unreachable!(),
        }
    }
}

#[tokio::test]
async fn failed_resume_restores_completion_event() {
    assert_failed_resume_restores_completion(false).await;
    assert_failed_resume_restores_completion(true).await;
}

async fn assert_failed_resume_restores_completion(child_recorded: bool) {
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    let h = Harness::with_catalog(catalog);
    let id = after_app_failure_fixture(&h, false).await;
    let (fault, cleanup) = if child_recorded {
        (block_next_season_link(&h, id), "DROP TRIGGER fail_link")
    } else {
        (block_notice(&h, id), "DROP TRIGGER fail_notice")
    };
    assert!(h.transfer(id).await.is_err());
    fault.execute_batch(cleanup).unwrap();
    drop(fault);
    let store = h.state.store();
    let event = store.pending_subscribe_completion(id).unwrap().unwrap();
    let t = api::job_loop::unix_now() + 31;
    assert!(
        store
            .defer_subscribe_completion(&event, t * 1000, || true)
            .unwrap()
    );
    assert_eq!(event.successor_id.is_some(), child_recorded);
    let jobs = rusqlite::Connection::open(h.tmp.path().join("data/jobs.db")).unwrap();
    jobs.execute_batch(
        "CREATE TRIGGER fail_resume BEFORE UPDATE OF enabled ON job_defs
         WHEN NEW.kind='subscribe_search' AND NEW.enabled=1
         BEGIN SELECT RAISE(ABORT,'synthetic Jobs failure'); END",
    )
    .unwrap();
    let patch = h
        .app
        .clone()
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/subscriptions/{id}"),
            Some(TOKEN),
            json!({"tracking_state":"active","auto_next_season":false}),
        ))
        .await
        .unwrap();
    assert_eq!(patch.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(search_def_enabled(&h, id), Some(false));
    assert!(store.subscribe_auto_next_season(id).unwrap());
    let restored = store.pending_subscribe_completion(id).unwrap().unwrap();
    assert_eq!(restored.event_id, event.event_id);
    assert_eq!(restored.successor_id, event.successor_id);
    assert_eq!(restored.successor_created, event.successor_created);
    assert_eq!(restored.catalog, event.catalog);
    assert!(
        store
            .due_subscribe_completions(t * 1000 - 1, 32)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store.due_subscribe_completions(t * 1000, 32).unwrap().len(),
        1
    );
    jobs.execute_batch("DROP TRIGGER fail_resume").unwrap();
    drop(jobs);
    tick_followups_at(&h, t).await;
    tick_followups_at(&h, t + 30).await;
    assert!(store.pending_subscribe_completion(id).unwrap().is_none());
    let subscriptions = store.list_all_subscribes().unwrap();
    assert_eq!(subscriptions.len(), 2);
    if let Some(child) = event.successor_id {
        assert!(subscriptions.iter().any(|sub| sub.id == child));
    }
}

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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_only_while_claiming_notice() {
    use std::sync::{Arc, mpsc};
    use std::time::Duration;
    for db in [store::Db::App, store::Db::Subscribe] {
        let catalog =
            FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
        let h = Arc::new(Harness::with_catalog(catalog.clone()));
        let id = after_app_failure_fixture(&h, false).await;
        let fault = block_notice(&h, id);
        assert!(h.transfer(id).await.is_err());
        fault.execute_batch("DROP TRIGGER fail_notice").unwrap();
        drop(fault);
        let store = h.state.store();
        let event = store.pending_subscribe_completion(id).unwrap().unwrap();
        let (release, released) = mpsc::channel();
        let holder_store = store.clone();
        let holder_done = Arc::new(std::sync::Mutex::new(None));
        let holder_done_bg = holder_done.clone();
        *catalog.on_completion.lock() = Some((
            2,
            Box::new(move |_, _| {
                let (ready, started) = mpsc::channel();
                let s = holder_store.clone();
                let done = holder_done_bg.clone();
                let join = std::thread::spawn(move || {
                    s.with_writer(db, |_| {
                        ready.send(()).unwrap();
                        let _ = released.recv_timeout(Duration::from_secs(8));
                        Ok(())
                    })
                    .unwrap();
                });
                *done.lock().unwrap() = Some(join);
                started.recv_timeout(Duration::from_secs(3)).unwrap();
            }),
        ));
        let h2 = h.clone();
        let t = api::job_loop::unix_now() + 31;
        let tick = tokio::spawn(async move { tick_followups_at(&h2, t).await });
        tokio::time::timeout(Duration::from_secs(4), async {
            while !tick.is_finished() && store.writer_waiters(db) == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        let _ = h.state.clone().with_instance_writable(false);
        release.send(()).unwrap();
        tick.await.unwrap();
        if let Some(join) = holder_done.lock().unwrap().take() {
            join.join().unwrap();
        }
        let marker = store
            .get_setting(&format!("subscribe.completed:{id}"))
            .unwrap();
        let expected_marker = if db == store::Db::App {
            None
        } else {
            Some(event.event_id.to_string())
        };
        assert_eq!(
            (marker, store.list_all_subscribes().unwrap().len()),
            (expected_marker, 1),
            "db={db:?}"
        );
        assert_eq!(
            store
                .pending_subscribe_completion(id)
                .unwrap()
                .unwrap()
                .event_id,
            event.event_id,
            "db={db:?}"
        );
        // Recovery after restoring writability completes with exactly one S02.
        *catalog.on_completion.lock() = None;
        let _ = h.state.clone().with_instance_writable(true);
        tick_followups_at(&h, t + 30).await;
        tick_followups_at(&h, t + 60).await;
        assert!(
            store.pending_subscribe_completion(id).unwrap().is_none(),
            "db={db:?}"
        );
        let subs = store.list_all_subscribes().unwrap();
        let s2: Vec<_> = subs
            .iter()
            .filter(|s| matches!(s.coverage, domain::Coverage::Tv { season: 2, .. }))
            .collect();
        assert_eq!(s2.len(), 1, "db={db:?} subs={subs:?}");
    }
}

async fn delete_library_and_wait(h: &Harness, library_id: &str) {
    let response = h
        .app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/api/v1/libraries/{library_id}"),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let data = super::super::common::json_data(response).await;
    let op = data["operation_id"].as_str().unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(6), async {
        loop {
            let r = h
                .app
                .clone()
                .oneshot(request(
                    "GET",
                    &format!("/api/v1/library-removals/{op}"),
                    Some(TOKEN),
                    json!(null),
                ))
                .await
                .unwrap();
            let data = super::super::common::json_data(r).await;
            if data["state"] == "succeeded" {
                break;
            }
            assert_ne!(data["state"], "failed", "{data}");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn detaching_target_preserves_next_season() {
    use store::test_support::{FixtureFile, publish_fixture_file};
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    let mut h = Harness::with_catalog(catalog.clone());
    let store = h.state.store();
    let first = store
        .default_library(domain::MediaKind::Tv)
        .unwrap()
        .unwrap();
    let other_root = tempfile::tempdir().unwrap();
    let other = store
        .create_library(
            domain::MediaKind::Tv,
            "second",
            &[other_root.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    h.create_site().await;
    let id = tv_subscribe(
        &h,
        json!({"kind":"tv","season":1,"episode_from":1,"episode_to":1}),
        json!({"auto_next_season":true,"library_id":other.id}),
    )
    .await;
    h.set_search_rows(&[(E01, 1)]);
    h.scheduled_search(id).await.unwrap();
    let video = probed_video(1080, "h264", false);
    h.qb.complete(0, E01, &[(&format!("{E01}.mkv"), &video)]);
    let fault = block_notice(&h, id);
    assert!(h.transfer(id).await.is_err());
    fault.execute_batch("DROP TRIGGER fail_notice").unwrap();
    drop(fault);
    let event = store.pending_subscribe_completion(id).unwrap().unwrap();
    let alt = first.root_paths[0].join("The Long Watch S01E01 - alt.mkv");
    std::fs::create_dir_all(alt.parent().unwrap()).unwrap();
    std::fs::write(&alt, &video).unwrap();
    publish_fixture_file(
        &store,
        &FixtureFile {
            media_id: event.media_id,
            path: alt.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(store.list_file_coverage().unwrap().len(), 2);
    delete_library_and_wait(&h, &other.id).await;
    let store = h.state.store();
    assert!(
        store
            .get_subscribe(id)
            .unwrap()
            .unwrap()
            .library_id
            .is_none()
    );
    assert_eq!(store.list_file_coverage().unwrap().len(), 1);
    // Restart before recovery to verify durable retention.
    h.restart(std::sync::Arc::new(
        downloader::QbitDownloader::connect(h.qb.config()).unwrap(),
    ));
    h.state = h.state.clone().with_catalog(catalog.clone());
    h.app = api::router(h.state.clone());
    let store = h.state.store();
    tick_followups_at(&h, api::job_loop::unix_now() + 31).await;
    tick_followups_at(&h, api::job_loop::unix_now() + 62).await;
    assert_eq!(state_of(&h, id), "completed");
    assert!(store.pending_subscribe_completion(id).unwrap().is_none());
    let subs = store.list_all_subscribes().unwrap();
    assert_eq!(subs.len(), 2, "{subs:?}");
    let s2 = subs
        .iter()
        .find(|s| matches!(s.coverage, domain::Coverage::Tv { season: 2, .. }))
        .expect("S02 successor missing");
    assert_eq!(
        s2.library_id, None,
        "S02 must follow current default library"
    );
    // Restart after recovery must not duplicate S02.
    h.restart(std::sync::Arc::new(
        downloader::QbitDownloader::connect(h.qb.config()).unwrap(),
    ));
    h.state = h.state.clone().with_catalog(catalog);
    h.app = api::router(h.state.clone());
    tick_followups_at(&h, api::job_loop::unix_now() + 93).await;
    assert_eq!(h.state.store().list_all_subscribes().unwrap().len(), 2);
}

#[tokio::test]
async fn detaching_target_without_copy_or_with_guards_does_not_create_extra_next_season() {
    // 1. No copy remaining -> reactivates S01, no S02.
    // 2. auto_next_season off -> stays completed, no S02.
    // 3. Existing successor -> no extra S02.
    // 4. Stale policy event -> does not trigger S02.
    for case in [
        "no_copy",
        "auto_next_off",
        "existing_successor",
        "stale_policy",
    ] {
        let catalog =
            FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
        let h = Harness::with_catalog(catalog);
        let store = h.state.store();
        let first = store
            .default_library(domain::MediaKind::Tv)
            .unwrap()
            .unwrap();
        let other_root = tempfile::tempdir().unwrap();
        let other = store
            .create_library(
                domain::MediaKind::Tv,
                "second",
                &[other_root.path().to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        h.create_site().await;
        let auto_next = case != "auto_next_off";
        let id = tv_subscribe(
            &h,
            json!({"kind":"tv","season":1,"episode_from":1,"episode_to":1}),
            json!({"auto_next_season":auto_next,"library_id":other.id}),
        )
        .await;
        h.set_search_rows(&[(E01, 1)]);
        h.scheduled_search(id).await.unwrap();
        let video = probed_video(1080, "h264", false);
        h.qb.complete(0, E01, &[(&format!("{E01}.mkv"), &video)]);
        let fault = block_notice(&h, id);
        assert!(h.transfer(id).await.is_err());
        fault.execute_batch("DROP TRIGGER fail_notice").unwrap();
        drop(fault);
        let event = store.pending_subscribe_completion(id).unwrap().unwrap();
        if case != "no_copy" {
            let alt = first.root_paths[0].join("The Long Watch S01E01 - alt.mkv");
            std::fs::create_dir_all(alt.parent().unwrap()).unwrap();
            std::fs::write(&alt, &video).unwrap();
            store::test_support::publish_fixture_file(
                &store,
                &store::test_support::FixtureFile {
                    media_id: event.media_id,
                    path: alt.display().to_string(),
                    season: Some(1),
                    episode: Some(1),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        if case == "existing_successor" {
            tv_subscribe(
                &h,
                json!({"kind":"tv","season":2,"episode_from":1,"episode_to":null}),
                json!({}),
            )
            .await;
        }
        if case == "stale_policy" {
            let db = rusqlite::Connection::open(h.tmp.path().join("data/subscribe.db")).unwrap();
            db.execute(
                "UPDATE subscribe_completion_pending SET policy_revision = policy_revision - 1 WHERE subscribe_id = ?1",
                [id.to_string()],
            )
            .unwrap();
        }
        delete_library_and_wait(&h, &other.id).await;
        tick_followups_at(&h, api::job_loop::unix_now() + 31).await;
        tick_followups_at(&h, api::job_loop::unix_now() + 62).await;
        let expected_count = if case == "existing_successor" { 2 } else { 1 };
        let expected_state = if case == "no_copy" {
            "active"
        } else {
            "completed"
        };
        assert_eq!(state_of(&h, id), expected_state, "case={case}");
        assert_eq!(
            store.list_all_subscribes().unwrap().len(),
            expected_count,
            "case={case}"
        );
        if case == "stale_policy" {
            assert!(store.pending_subscribe_completion(id).unwrap().is_none());
        }
    }
}
