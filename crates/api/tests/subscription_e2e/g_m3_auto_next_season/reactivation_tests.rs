use std::{
    sync::{Arc, mpsc},
    time::Duration,
};

use super::super::fake_catalog::{FakeCatalog, date_in};
use super::super::harness::{Harness, probed_video};
use super::super::m4a_completed_state::{search_def_enabled, state_of};
use super::{after_app_failure_fixture, block_notice, tick_followups_at};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_only_reactivation_keeps_completed_and_event() {
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    let h = Arc::new(Harness::with_catalog(catalog));
    let id = after_app_failure_fixture(&h, false).await;
    let fault = block_notice(&h, id);
    assert!(h.transfer(id).await.is_err());
    fault.execute_batch("DROP TRIGGER fail_notice").unwrap();
    drop(fault);
    std::fs::remove_file(&h.library_files()[0]).unwrap();

    let s = h.state.store();
    let (ready, start) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let sc = s.clone();
    let holder = std::thread::spawn(move || {
        sc.with_writer(store::Db::Subscribe, |_| {
            ready.send(()).unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(8));
            Ok(())
        })
        .unwrap()
    });
    start.recv().unwrap();
    let h2 = h.clone();
    let tick =
        tokio::spawn(async move { tick_followups_at(&h2, api::job_loop::unix_now() + 31).await });
    tokio::time::timeout(Duration::from_secs(4), async {
        while s.writer_waiters(store::Db::Subscribe) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    let _ = h.state.clone().with_instance_writable(false);
    release.send(()).unwrap();
    holder.join().unwrap();
    let _ = tick.await;

    assert_eq!(
        (
            state_of(&h, id),
            s.pending_subscribe_completion(id).unwrap().is_some()
        ),
        ("completed".into(), true)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_reactivation_loses_admission() {
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    catalog.set_status(Some("Ended"));
    *catalog.series_counts.lock() = (Some(2), Some(2));
    *catalog.season_counts.lock() = vec![(1, Some(1)), (2, Some(1))];
    let h = Arc::new(Harness::with_catalog(catalog));
    let id = after_app_failure_fixture(&h, true).await;
    let fault = block_notice(&h, id);
    assert!(h.transfer(id).await.is_err());
    fault.execute_batch("DROP TRIGGER fail_notice").unwrap();
    drop(fault);
    let s = h.state.store();
    let event_before = s.pending_subscribe_completion(id).unwrap().unwrap();
    assert!(
        event_before.catalog.is_some(),
        "open-window completion event must bind a catalog target"
    );
    let notice_key = format!("subscribe.completed:{id}");
    let notice_token = event_before.event_id.to_string();
    s.put_setting(&notice_key, &notice_token).unwrap();

    // Change the catalog target revision so resume_completion takes the
    // reactivate_changed_catalog branch.
    let lib_db = rusqlite::Connection::open(h.tmp.path().join("data/library.db")).unwrap();
    lib_db
        .execute(
            "UPDATE media SET metadata_revision = metadata_revision + 1 WHERE media_id = ?1",
            [event_before.media_id.to_string()],
        )
        .unwrap();
    drop(lib_db);

    let (ready, start) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let sc = s.clone();
    let holder = std::thread::spawn(move || {
        sc.with_writer(store::Db::Subscribe, |_| {
            ready.send(()).unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(8));
            Ok(())
        })
        .unwrap()
    });
    start.recv().unwrap();
    let h2 = h.clone();
    let tick =
        tokio::spawn(async move { tick_followups_at(&h2, api::job_loop::unix_now() + 31).await });
    tokio::time::timeout(Duration::from_secs(4), async {
        while s.writer_waiters(store::Db::Subscribe) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    let _ = h.state.clone().with_instance_writable(false);
    release.send(()).unwrap();
    holder.join().unwrap();
    let _ = tick.await;

    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(
        s.pending_subscribe_completion(id)
            .unwrap()
            .unwrap()
            .event_id,
        event_before.event_id
    );
    assert_eq!(
        s.get_setting(&notice_key).unwrap().as_deref(),
        Some(notice_token.as_str())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notice_cleanup_resumes_after_app_contention() {
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    let h = Arc::new(Harness::with_catalog(catalog));
    let id = after_app_failure_fixture(&h, false).await;
    h.transfer(id).await.unwrap();
    assert_eq!(state_of(&h, id), "completed");
    let s = h.state.store();
    let notice_key = format!("subscribe.completed:{id}");
    let token_1 = s
        .get_setting(&notice_key)
        .unwrap()
        .expect("round 1 notice token");
    assert!(!token_1.is_empty());

    // Lose the file and hold the App writer so Subscribe commits active while
    // App refuses notice cleanup (with_write_admission waits up to 1s).
    let file_path = h.library_files()[0].clone();
    let file_bytes = std::fs::read(&file_path).unwrap();
    std::fs::remove_file(&file_path).unwrap();

    let (ready, start) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let sc = s.clone();
    let holder = std::thread::spawn(move || {
        sc.with_writer(store::Db::App, |_| {
            ready.send(()).unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(5));
            Ok(())
        })
        .unwrap()
    });
    start.recv().unwrap();
    let h2 = h.clone();
    let search = tokio::spawn(async move { h2.scheduled_search(id).await.unwrap() });
    tokio::time::timeout(Duration::from_secs(4), async {
        while s.writer_waiters(store::Db::App) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    // Wait long enough for App writer admission timeout (1s) to reject cleanup.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    // Assert BEFORE releasing App writer (otherwise run_search's own
    // publish_completion(Incomplete) clears the notice right after release).
    assert_eq!(state_of(&h, id), "active");
    assert_eq!(search_def_enabled(&h, id), Some(true));
    assert_eq!(
        s.get_setting(&notice_key).unwrap().as_deref(),
        Some(token_1.as_str()),
        "notice must remain while App writer refused admission"
    );
    assert!(
        s.subscribe_notice_cleanup_pending(id).unwrap(),
        "durable notice cleanup intent must remain pending in Subscribe DB"
    );
    release.send(()).unwrap();
    holder.join().unwrap();
    search.await.unwrap();

    // Next recovery tick resumes and clears the stale notice and durable flag once.
    tick_followups_at(&h, api::job_loop::unix_now() + 31).await;
    assert!(
        s.get_setting(&notice_key).unwrap().is_none(),
        "stale notice must be cleared once App is writable again"
    );
    assert!(!s.subscribe_notice_cleanup_pending(id).unwrap());

    // Restore the file and complete the next round; the new notice must remain intact.
    std::fs::write(&file_path, &file_bytes).unwrap();
    h.transfer(id).await.unwrap();
    assert_eq!(state_of(&h, id), "completed");
    let token_2 = s
        .get_setting(&notice_key)
        .unwrap()
        .expect("round 2 notice token");
    assert_ne!(token_1, token_2);

    // Subsequent ticks must not touch the next round's notice.
    tick_followups_at(&h, api::job_loop::unix_now() + 62).await;
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(
        s.get_setting(&notice_key).unwrap().as_deref(),
        Some(token_2.as_str())
    );

    // Unused helper import guard.
    let _ = probed_video;
}

#[tokio::test]
async fn notice_round_token_prevents_cross_round_dedup() {
    let h = Harness::with_catalog(FakeCatalog::with_episodes(&[
        (1, 1, Some(date_in(-30))),
        (2, 1, Some(date_in(-1))),
    ]));
    let id = after_app_failure_fixture(&h, false).await;
    h.transfer(id).await.unwrap();
    let key = format!("subscribe.completed:{id}");
    let s = h.state.store();
    let token_1 = s
        .get_setting(&key)
        .unwrap()
        .expect("round 1 must write notice token");
    assert!(!token_1.is_empty());

    // Lose file and reject deleting round 1's notice marker.
    let path = h.library_files()[0].clone();
    let bytes = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let db = rusqlite::Connection::open(h.tmp.path().join("data/app.db")).unwrap();
    db.execute_batch(&format!(
        "CREATE TRIGGER reject_notice_delete BEFORE DELETE ON settings WHEN OLD.key='{key}'
         BEGIN SELECT RAISE(ABORT,'transient failure'); END"
    ))
    .unwrap();
    let _ = h.scheduled_search(id).await;
    assert_eq!(state_of(&h, id), "active");
    assert!(s.subscribe_notice_cleanup_pending(id).unwrap());

    // Allow delete later, restore file, and block UPDATE on settings so round 2
    // cannot silently dedup against round 1's stale token.
    db.execute_batch("DROP TRIGGER reject_notice_delete")
        .unwrap();
    db.execute_batch(&format!(
        "CREATE TRIGGER reject_notice_update BEFORE UPDATE ON settings WHEN NEW.key='{key}'
         BEGIN SELECT RAISE(ABORT,'update blocked'); END"
    ))
    .unwrap();
    std::fs::write(&path, &bytes).unwrap();
    let _ = h.transfer(id).await;
    assert_eq!(state_of(&h, id), "completed");
    assert!(
        s.pending_subscribe_completion(id).unwrap().is_some(),
        "new notice acknowledged while App UPDATE blocked"
    );

    // Drop UPDATE trigger and replay: round 2 claims a distinct event token.
    db.execute_batch("DROP TRIGGER reject_notice_update")
        .unwrap();
    tick_followups_at(&h, api::job_loop::unix_now() + 62).await;
    assert!(s.pending_subscribe_completion(id).unwrap().is_none());
    let token_2 = s
        .get_setting(&key)
        .unwrap()
        .expect("round 2 must write notice token");
    assert_ne!(
        token_1, token_2,
        "distinct completion rounds need distinct tokens"
    );

    // Late conditional delete of round 1's token must NOT remove round 2's token.
    assert!(!s.delete_setting_if_value(&key, &token_1).unwrap());
    assert_eq!(
        s.get_setting(&key).unwrap().as_deref(),
        Some(token_2.as_str())
    );

    // Normal consecutive completion clears round 2 and records round 3.
    std::fs::remove_file(&path).unwrap();
    let _ = h.scheduled_search(id).await;
    assert_eq!(state_of(&h, id), "active");
    assert!(s.get_setting(&key).unwrap().is_none());
    std::fs::write(&path, &bytes).unwrap();
    h.transfer(id).await.unwrap();
    let token_3 = s
        .get_setting(&key)
        .unwrap()
        .expect("round 3 must write notice token");
    assert_ne!(token_2, token_3);
}
