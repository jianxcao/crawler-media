use super::*;

#[tokio::test]
async fn review_b0_auto_delete() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    h.set_search_rows(&[]);
    let s = h.state.store();
    let now = api::job_loop::unix_now();
    tick_followups_at(&h, now + 1).await;
    let file = s.list_file_coverage().unwrap().remove(0).file;
    remove_ledger(&h, &file.path, false).await;
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: file.media_id,
            path: file.path.display().to_string(),
            season: Some(1),
            episode: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    let r = h
        .app
        .clone()
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/subscriptions/{id}"),
            Some(TOKEN),
            json!({"tracking_state":"active"}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    cancel_queued_search_jobs(&h, id);

    remove_ledger(&h, &file.path, false).await;
    let put = h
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
    assert_eq!(put.status(), 200);
    assert_eq!(state_of(&h, id), "active");
    h.scheduled_search(id).await.unwrap();
    let current = s.get_subscribe(id).unwrap();
    assert_eq!(
        current.as_ref().map(|sub| sub.tracking_state.as_str()),
        Some("active")
    );
    assert_eq!(search_def_enabled(&h, id), Some(true));
}

#[tokio::test]
async fn review_b0_auto_delete_off_keeps_search_enabled() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    h.set_search_rows(&[]);
    let s = h.state.store();
    let now = api::job_loop::unix_now();
    tick_followups_at(&h, now + 1).await;
    let file = s.list_file_coverage().unwrap().remove(0).file;
    remove_ledger(&h, &file.path, false).await;
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: file.media_id,
            path: file.path.display().to_string(),
            season: Some(1),
            episode: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    let r = h
        .app
        .clone()
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/subscriptions/{id}"),
            Some(TOKEN),
            json!({"tracking_state":"active"}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    cancel_queued_search_jobs(&h, id);
    remove_ledger(&h, &file.path, false).await;
    h.scheduled_search(id).await.unwrap();
    assert_eq!(state_of(&h, id), "active");
    assert_eq!(search_def_enabled(&h, id), Some(true));
}

#[tokio::test]
async fn review_b0_e01_over_e02_keeps_new_e01() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    h.set_search_rows(&[]);
    let s = h.state.store();
    let now = api::job_loop::unix_now();
    tick_followups_at(&h, now + 1).await;
    let file = s.list_file_coverage().unwrap().remove(0).file;
    remove_ledger(&h, &file.path, false).await;
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: file.media_id,
            path: file.path.display().to_string(),
            season: Some(1),
            episode: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    let key = s.recorded_path_key(&file.path.display().to_string());
    let old_e02 = s
        .due_path_registration_reviews(i64::MAX, 10)
        .unwrap()
        .into_iter()
        .find(|r| r.path_key == key)
        .unwrap();
    remove_ledger(&h, &file.path, false).await;
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: file.media_id,
            path: file.path.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        !s.acknowledge_path_registration_review(&old_e02.path_key, old_e02.generation)
            .unwrap()
    );
    remove_ledger(&h, &file.path, false).await;
    tick_followups_at(&h, now + 60).await;
    assert_eq!(s.load_subscribe_fact_rows(id).unwrap().len(), 1);
    assert_eq!(s.load_subscribe_fact_rows(id).unwrap()[0].episode, 1);
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
}

#[tokio::test]
async fn review_b0_merge_event() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let now = api::job_loop::unix_now();
    tick_followups_at(&h, now + 1).await;
    let mut active = s.get_subscribe(id).unwrap().unwrap();
    let loser = active.media_id;
    active.tracking_state = "active".into();
    s.update_subscribe(&active).unwrap();
    let old = s
        .accept_subscribe_completion(&active, None, now * 1000)
        .unwrap()
        .unwrap();
    assert_eq!(state_of(&h, id), "completed");
    let survivor = new_tv_media(&s, &s.get_media(loser).unwrap().unwrap(), "B");
    let op = s
        .begin_media_merge(
            &store::playback::MediaMergeRequest {
                request_id: "00000000-0000-0000-0001-0000000000c2".into(),
                survivor,
                loser,
                survivor_revision: s.media_revision(survivor).unwrap().unwrap(),
                loser_revision: s.media_revision(loser).unwrap().unwrap(),
                refresh_targets: Default::default(),
            },
            1000,
        )
        .unwrap();
    assert_eq!(s.advance_media_merge(&op, 1200).unwrap().state, "succeeded");

    s.acknowledge_subscribe_completion(&old, || Ok(())).unwrap();
    let pending = s.pending_subscribe_completion(id).unwrap().unwrap();
    assert_eq!(
        (pending.event_id, pending.media_id),
        (old.event_id, survivor)
    );
    assert!(!s.subscribe_completion_is_current(&old).unwrap());
    assert_eq!(s.list_file_coverage().unwrap()[0].file.media_id, survivor);
    tick_followups_at(&h, now + 60).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
}
