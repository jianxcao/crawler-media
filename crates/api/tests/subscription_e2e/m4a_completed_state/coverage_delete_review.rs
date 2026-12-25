use super::*;

#[tokio::test]
async fn review_a633_ledger_only_retry() {
    check_ledger_retry(false).await;
    check_ledger_retry(true).await;
}

async fn check_ledger_retry(reject: bool) {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let notice_key = format!("subscribe.completed:{id}");
    assert!(s.get_setting(&notice_key).unwrap().is_some());
    let file = s.list_file_coverage().unwrap().remove(0).file;
    std::fs::remove_file(&file.path).unwrap();
    let db = rusqlite::Connection::open(h.tmp.path().join("data/subscribe.db")).unwrap();
    if reject {
        db.execute_batch(
            "CREATE TRIGGER reject_active BEFORE UPDATE OF tracking_state ON subscribes
        WHEN NEW.tracking_state='active' BEGIN SELECT RAISE(ABORT,'once'); END",
        )
        .unwrap();
    }
    let r = h
        .app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/api/v1/ledger/{}?delete_file=false", file.file_id),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(s.file_coverage_by_id(file.file_id).unwrap().is_none());
    assert!(!file.path.exists());
    if reject {
        assert_eq!(state_of(&h, id), "completed");
        assert!(s.get_setting(&notice_key).unwrap().is_some());
        assert_eq!(
            s.due_subscribe_coverage_reviews(i64::MAX, 10, Some(file.file_id))
                .unwrap()
                .len(),
            1
        );
        db.execute_batch("DROP TRIGGER reject_active").unwrap();
    }
    tick_followups_at(&h, api::job_loop::unix_now() + 86400).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true)),
        "rejected={reject}"
    );
    assert!(s.get_setting(&notice_key).unwrap().is_none());
    assert!(
        s.due_subscribe_coverage_reviews(i64::MAX, 10, Some(file.file_id))
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn ledger_only_file_still_present_keeps_completed() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let notice_key = format!("subscribe.completed:{id}");
    let notice_before = s.get_setting(&notice_key).unwrap();
    let file = s.list_file_coverage().unwrap().remove(0).file;
    assert!(file.path.exists());

    let r = h
        .app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/api/v1/ledger/{}?delete_file=false", file.file_id),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(s.file_coverage_by_id(file.file_id).unwrap().is_none());
    assert!(file.path.exists());
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert_eq!(s.get_setting(&notice_key).unwrap(), notice_before);
    assert!(
        s.due_subscribe_coverage_reviews(i64::MAX, 10, Some(file.file_id))
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn ledger_only_with_other_copy_keeps_completed_and_notice() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let notice_key = format!("subscribe.completed:{id}");
    let notice_before = s.get_setting(&notice_key).unwrap();
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let copy = file
        .path
        .parent()
        .unwrap()
        .join("The Long Watch S01E01 alt.mkv");
    std::fs::write(&copy, probed_video(1080, "h264", false)).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: file.media_id,
            path: copy.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    std::fs::remove_file(&file.path).unwrap();

    let r = h
        .app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/api/v1/ledger/{}?delete_file=false", file.file_id),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert_eq!(s.get_setting(&notice_key).unwrap(), notice_before);
}

#[tokio::test]
async fn ledger_only_review_write_failure_rolls_back_delete() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let db = rusqlite::Connection::open(h.tmp.path().join("data/library.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER abort_review BEFORE INSERT ON pending_subscribe_coverage_reviews
         BEGIN SELECT RAISE(ABORT, 'review failed'); END;",
    )
    .unwrap();

    let r = h
        .app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/api/v1/ledger/{}?delete_file=false", file.file_id),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 500);
    assert!(s.file_coverage_by_id(file.file_id).unwrap().is_some());
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    db.execute_batch("DROP TRIGGER abort_review").unwrap();
}

#[tokio::test]
async fn review_a633_delete_unconfirmed_copy() {
    let (mut h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let notice_key = format!("subscribe.completed:{id}");
    let notice_before = s.get_setting(&notice_key).unwrap();
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let root = tempfile::tempdir().unwrap();
    let lib = s
        .create_library(
            domain::MediaKind::Tv,
            "B",
            &[root.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let other = root.path().join("other.mkv");
    std::fs::write(&other, probed_video(1080, "h264", false)).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: file.media_id,
            path: other.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let target = s
        .list_file_coverage()
        .unwrap()
        .into_iter()
        .find(|r| r.file.path == other)
        .unwrap()
        .file;
    assert_eq!(target.library_id.to_string(), lib.id);
    assert_ne!(file.library_id.to_string(), lib.id);
    let stat = Arc::new(ReviewStat {
        target: file.path.clone(),
        rename: None,
        only_once: true,
        hit: AtomicBool::new(false),
    });
    h.app = api::router(h.state.clone().with_file_stat_read(stat));
    let r = h
        .app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/api/v1/ledger/{}?delete_file=true", target.file_id),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(!other.exists() && file.path.exists());
    tick_followups_at(&h, api::job_loop::unix_now() + 61).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert_eq!(s.get_setting(&notice_key).unwrap(), notice_before);
}

#[tokio::test]
async fn physical_delete_same_library_unconfirmed_copy_defers_then_resolves() {
    let (mut h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let notice_key = format!("subscribe.completed:{id}");
    let notice_before = s.get_setting(&notice_key).unwrap();
    let keep = s.list_file_coverage().unwrap().remove(0).file;
    let extra = keep
        .path
        .parent()
        .unwrap()
        .join("The Long Watch S01E01 extra.mkv");
    std::fs::write(&extra, probed_video(1080, "h264", false)).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: keep.media_id,
            path: extra.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let extra_row = s
        .list_file_coverage()
        .unwrap()
        .into_iter()
        .find(|r| r.file.path == extra)
        .unwrap()
        .file;

    let deny = Arc::new(DynamicDenyStat {
        deny_path: Mutex::new(Some(keep.path.clone())),
    });
    h.state = h.state.with_file_stat_read(deny.clone());
    h.app = api::router(h.state.clone());

    let r = h
        .app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/api/v1/ledger/{}?delete_file=true", extra_row.file_id),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(!extra.exists() && keep.path.exists());
    // Unreadable copy -> deferred, stays completed, notice intact, review pending.
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert_eq!(s.get_setting(&notice_key).unwrap(), notice_before);
    assert_eq!(
        s.due_subscribe_coverage_reviews(i64::MAX, 10, Some(extra_row.file_id))
            .unwrap()
            .len(),
        1
    );

    // Permission restored with intact copy -> stays completed and review ACKed.
    *deny.deny_path.lock().unwrap() = None;
    tick_followups_at(&h, api::job_loop::unix_now() + 61).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert_eq!(s.get_setting(&notice_key).unwrap(), notice_before);
    assert!(
        s.due_subscribe_coverage_reviews(i64::MAX, 10, Some(extra_row.file_id))
            .unwrap()
            .is_empty()
    );

    // Now delete the last copy -> reactivates and clears notice.
    let r = h
        .app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/api/v1/ledger/{}?delete_file=true", keep.file_id),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
    assert!(s.get_setting(&notice_key).unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_a633_switch_default_while_waiting() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let h = Arc::new(h);
    let s = h.state.store();
    let files = h.library_files();
    let dir = Path::new(&files[0]).parent().unwrap();
    let nested = s
        .create_library(
            domain::MediaKind::Tv,
            "nested",
            &[dir.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    s.drain_root_reassignments().unwrap();
    let (release, holder) = hold_writer(s.clone(), store::Db::Subscribe);
    let h2 = h.clone();
    let tick =
        tokio::spawn(async move { tick_followups_at(&h2, api::job_loop::unix_now() + 61).await });
    tokio::time::timeout(Duration::from_secs(4), async {
        while s.writer_waiters(store::Db::Subscribe) == 0 && !tick.is_finished() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    s.set_default_library(&nested.id).unwrap();
    release.send(()).unwrap();
    holder.join().unwrap();
    tick.await.unwrap();
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coverage_review_defers_immediately_on_writer_contention() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let notice_key = format!("subscribe.completed:{id}");
    let s = h.state.store();
    let notice_before = s.get_setting(&notice_key).unwrap();
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let dir = file.path.parent().unwrap();
    let nested = s
        .create_library(
            domain::MediaKind::Tv,
            "nested",
            &[dir.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    s.drain_root_reassignments().unwrap();
    let h = Arc::new(h);

    let (writer_release, holder) = hold_writer(s.clone(), store::Db::Subscribe);
    let h2 = h.clone();
    let t0 = api::job_loop::unix_now();
    let tick = tokio::spawn(async move { tick_followups_at(&h2, t0 + 1).await });
    // Zero-wait admission must finish promptly while the writer is still held.
    tokio::time::timeout(Duration::from_secs(4), tick)
        .await
        .expect("contended coverage review must defer without waiting")
        .unwrap();
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(s.get_setting(&notice_key).unwrap(), notice_before);
    assert!(
        !s.due_subscribe_coverage_reviews(i64::MAX, 10, Some(file.file_id))
            .unwrap()
            .is_empty()
    );

    // Switch default library to the nested library holding the file, then release.
    s.set_default_library(&nested.id).unwrap();
    writer_release.send(()).unwrap();
    holder.join().unwrap();
    tick_followups_at(&h, t0 + 61).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert_eq!(s.get_setting(&notice_key).unwrap(), notice_before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coverage_review_recovers_after_writer_release_when_missing() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let h = Arc::new(h);
    let s = h.state.store();
    let notice_key = format!("subscribe.completed:{id}");
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let dir = file.path.parent().unwrap();
    s.create_library(
        domain::MediaKind::Tv,
        "nested",
        &[dir.to_str().unwrap()],
        "everyone",
        true,
        &[],
    )
    .unwrap();
    s.drain_root_reassignments().unwrap();

    let (writer_release, holder) = hold_writer(s.clone(), store::Db::Subscribe);
    let t0 = api::job_loop::unix_now();
    let h2 = h.clone();
    tokio::time::timeout(
        Duration::from_secs(4),
        tokio::spawn(async move { tick_followups_at(&h2, t0 + 1).await }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(state_of(&h, id), "completed");
    assert!(s.get_setting(&notice_key).unwrap().is_some());
    assert!(
        !s.due_subscribe_coverage_reviews(i64::MAX, 10, Some(file.file_id))
            .unwrap()
            .is_empty()
    );
    writer_release.send(()).unwrap();
    holder.join().unwrap();

    // After backoff expires, target is still missing -> reactivates and clears notice.
    tick_followups_at(&h, t0 + 61).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
    assert!(s.get_setting(&notice_key).unwrap().is_none());
}

#[tokio::test]
async fn coverage_review_holds_across_delete_reservation_rollback() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let notice_key = format!("subscribe.completed:{id}");
    let notice_before = s.get_setting(&notice_key).unwrap();
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let dir = file.path.parent().unwrap();
    s.create_library(
        domain::MediaKind::Tv,
        "nested",
        &[dir.to_str().unwrap()],
        "everyone",
        true,
        &[],
    )
    .unwrap();
    s.drain_root_reassignments().unwrap();

    // Reserve deletion, run review (must defer), then roll back reservation.
    h.state.mark_subscribe_deleting(id);
    let t0 = api::job_loop::unix_now();
    tick_followups_at(&h, t0 + 1).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert_eq!(s.get_setting(&notice_key).unwrap(), notice_before);
    assert!(
        !s.due_subscribe_coverage_reviews(i64::MAX, 10, Some(file.file_id))
            .unwrap()
            .is_empty()
    );
    h.state.clear_subscribe_deleting(id);

    tick_followups_at(&h, t0 + 61).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
    assert!(s.get_setting(&notice_key).unwrap().is_none());
}

#[tokio::test]
async fn coverage_review_defers_when_switched_to_readonly() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let notice_key = format!("subscribe.completed:{id}");
    let notice_before = s.get_setting(&notice_key).unwrap();
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let dir = file.path.parent().unwrap();
    s.create_library(
        domain::MediaKind::Tv,
        "nested",
        &[dir.to_str().unwrap()],
        "everyone",
        true,
        &[],
    )
    .unwrap();
    s.drain_root_reassignments().unwrap();

    let _ = h.state.clone().with_instance_writable(false);
    let t0 = api::job_loop::unix_now();
    let blocked = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/jobs/tick?now={}", t0 + 1),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(blocked.status(), axum::http::StatusCode::CONFLICT);
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert_eq!(s.get_setting(&notice_key).unwrap(), notice_before);
    assert!(
        !s.due_subscribe_coverage_reviews(i64::MAX, 10, Some(file.file_id))
            .unwrap()
            .is_empty()
    );

    let _ = h.state.clone().with_instance_writable(true);
    tick_followups_at(&h, t0 + 61).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
    assert!(s.get_setting(&notice_key).unwrap().is_none());
}

#[path = "review_925_subscriptions.rs"]
mod review_925_subscriptions;
