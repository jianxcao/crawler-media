use super::*;

#[tokio::test]
async fn round38_pending_coverage_recovery_follows_media_merge() {
    let h = Harness::new();
    let id = round35_completed_pair(&h).await;
    let store = h.state.store();
    let path = round35_second_path(&h);
    let file = store
        .file_coverage_by_path(&path.to_string_lossy())
        .unwrap()
        .unwrap()
        .file;
    let loser = file.media_id;
    {
        let guard = h.state.subscribe_guard(id);
        let _lock = guard.lock();
        h.state.mark_subscribe_deleting(id);
    }
    let extras = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/reidentify/extras",
            Some(TOKEN),
            json!({"file_ids":[file.file_id.to_string()]}),
        ))
        .await
        .unwrap();
    assert_eq!(extras.status(), StatusCode::OK);
    {
        let guard = h.state.subscribe_guard(id);
        let _lock = guard.lock();
        h.state.clear_subscribe_deleting(id);
    }
    let reviews = || {
        store
            .due_subscribe_coverage_reviews(i64::MAX, 16, None)
            .unwrap()
    };
    let before = reviews();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].media_id, loser);
    assert_eq!(state_of(&h, id), "completed");

    let survivor = domain::MediaId::new();
    store
        .insert_media(&domain::Media {
            id: survivor,
            kind: domain::MediaKind::Tv,
            title: "Coverage merge survivor".into(),
            year: None,
            original_title: None,
            aliases: vec![],
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();
    let operation_id = uuid::Uuid::new_v4().to_string();
    let accepted = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/media/merges",
            Some(TOKEN),
            json!({
                "request_id": operation_id,
                "survivor": survivor,
                "loser": loser,
                "survivor_revision": store.media_revision(survivor).unwrap().unwrap(),
                "loser_revision": store.media_revision(loser).unwrap().unwrap()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::ACCEPTED);
    let now = api::job_loop::unix_now();
    api::storage_operations::advance_media_merges(&h.state, now * 1000);
    assert_eq!(
        store.media_operation_status(&operation_id).unwrap().state,
        "succeeded"
    );
    assert_eq!(store.get_subscribe(id).unwrap().unwrap().media_id, survivor);

    tick_coverage_recovery(&h, now + 31, false).await;
    assert!(reviews().is_empty(), "the due event should be acknowledged");
    assert_eq!(
        state_of(&h, id),
        "active",
        "acknowledgment must not lose the original subscription"
    );
    assert_eq!(search_def_enabled(&h, id), Some(true));
}

#[tokio::test]
async fn round38_coverage_notice_waits_for_reactivation_and_retries_app_write() {
    let h = Harness::new();
    let id = round35_completed_pair(&h).await;
    let store = h.state.store();
    let notice = format!("subscribe.completed:{id}");
    let notice_token = store
        .get_setting(&notice)
        .unwrap()
        .expect("completed subscription must hold its event notice token");
    let data = h.tmp.path().join("data");
    let subscribe = rusqlite::Connection::open(data.join("subscribe.db")).unwrap();
    let app = rusqlite::Connection::open(data.join("app.db")).unwrap();
    subscribe
        .execute_batch(&format!(
            "CREATE TRIGGER round38_fail_reactivation BEFORE UPDATE OF tracking_state ON subscribes
         WHEN OLD.id='{id}' AND NEW.tracking_state='active'
         BEGIN SELECT RAISE(ABORT,'synthetic Subscribe failure'); END"
        ))
        .unwrap();

    let path = round35_second_path(&h);
    let file = store
        .file_coverage_by_path(&path.to_string_lossy())
        .unwrap()
        .unwrap()
        .file;
    let response = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/reidentify/extras",
            Some(TOKEN),
            json!({"file_ids":[file.file_id.to_string()]}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(
        store.get_setting(&notice).unwrap().as_deref(),
        Some(notice_token.as_str())
    );
    let queued = || {
        store
            .due_subscribe_coverage_reviews(i64::MAX, 16, None)
            .unwrap()
            .len()
    };
    assert_eq!(queued(), 1);

    subscribe
        .execute_batch("DROP TRIGGER round38_fail_reactivation")
        .unwrap();
    app.execute_batch(&format!(
        "CREATE TRIGGER round38_fail_notice BEFORE DELETE ON settings WHEN OLD.key='{notice}'
         BEGIN SELECT RAISE(ABORT,'synthetic App failure'); END"
    ))
    .unwrap();
    let now = api::job_loop::unix_now() + 31;
    tick_coverage_recovery(&h, now, false).await;
    assert_eq!(state_of(&h, id), "active");
    assert_eq!(
        store.get_setting(&notice).unwrap().as_deref(),
        Some(notice_token.as_str())
    );
    assert_eq!(queued(), 1);

    app.execute_batch("DROP TRIGGER round38_fail_notice")
        .unwrap();
    tick_coverage_recovery(&h, now + 31, false).await;
    assert_eq!(state_of(&h, id), "active");
    assert_eq!(search_def_enabled(&h, id), Some(true));
    assert_eq!(store.get_setting(&notice).unwrap(), None);
    assert_eq!(queued(), 0);
}
