use super::*;

#[tokio::test]
async fn review_a285_late_ack() {
    let (h, a_sub) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, a_sub);
    let s = h.state.store();
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let media_a = file.media_id;
    let media_b = new_tv_media(&s, &s.get_media(media_a).unwrap().unwrap(), "B");
    s.reassign_files(
        &store::library_write::ReassignFiles {
            files: vec![(file.file_id, file.version.clone())],
            from: media_a,
            to: media_b,
            expected_media_revision: s.media_revision(media_a).unwrap().unwrap(),
        },
        1000,
    )
    .unwrap();
    let mut sub_b = s.get_subscribe(a_sub).unwrap().unwrap();
    sub_b.media_id = media_b;
    let b_sub = seed_completed_sub(&s, &sub_b, None, 1, 1);
    s.reassign_files(
        &store::library_write::ReassignFiles {
            files: vec![(file.file_id, file.version.clone())],
            from: media_b,
            to: media_a,
            expected_media_revision: s.media_revision(media_b).unwrap().unwrap(),
        },
        1001,
    )
    .unwrap();

    let old = s
        .due_subscribe_coverage_reviews(i64::MAX, 10, Some(file.file_id))
        .unwrap()
        .into_iter()
        .find(|r| r.media_id == media_a)
        .unwrap();
    assert_eq!(
        s.file_coverage_by_id(file.file_id)
            .unwrap()
            .unwrap()
            .file
            .media_id,
        media_a
    );
    s.reassign_files(
        &store::library_write::ReassignFiles {
            files: vec![(file.file_id, file.version.clone())],
            from: media_a,
            to: media_b,
            expected_media_revision: s.media_revision(media_a).unwrap().unwrap(),
        },
        1002,
    )
    .unwrap();
    s.acknowledge_subscribe_coverage_review(&old).unwrap();
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(
        (state_of(&h, a_sub), state_of(&h, b_sub)),
        ("active".into(), "completed".into())
    );
}

#[tokio::test]
async fn review_a285_recheck_should_not_delete() {
    check_delete(false).await;
    check_delete(true).await;
}
async fn check_delete(cold: bool) {
    use crate::m4a_completed_state::{E01, E02, FakeCatalog, Harness, date_in, tv_subscribe};
    let yesterday = date_in(-1);
    let inner =
        FakeCatalog::with_episodes(&[(1, 1, Some(yesterday.clone())), (1, 2, Some(yesterday))]);
    *inner.series_counts.lock() = (Some(1), Some(2));
    *inner.season_counts.lock() = vec![(1, Some(2))];
    inner.set_status(Some("Ended"));
    let catalog = Arc::new(ColdCacheCatalog {
        inner: inner.clone(),
        warm: AtomicBool::new(false),
        live_calls: AtomicUsize::new(0),
    });
    let h = Harness::with_catalog(catalog.clone());
    h.create_site().await;
    let window = json!({ "kind": "tv", "season": 1, "episode_from": 1, "episode_to": null });
    let id = tv_subscribe(&h, window, json!({ "follow_future": false })).await;
    let video = probed_video(1080, "h264", false);
    h.set_search_rows(&[(E01, 1), (E02, 2)]);
    h.scheduled_search(id).await.unwrap();
    h.qb.complete(0, E01, &[(&format!("{E01}.mkv"), &video)]);
    h.qb.complete(1, E02, &[(&format!("{E02}.mkv"), &video)]);
    h.transfer(id).await.unwrap();
    assert_eq!(state_of(&h, id), "completed");

    // Simulate evicted cache when deleting S01E99 -> queues completion recheck, no direct live call.
    let s = h.state.store();
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let extra_path = file.path.parent().unwrap().join("S01E99.mkv");
    std::fs::write(&extra_path, &video).unwrap();
    let extra = publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: file.media_id,
            path: extra_path.display().to_string(),
            season: Some(1),
            episode: Some(99),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(s.pending_subscribe_completion(id).unwrap().is_none());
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
    catalog.warm.store(!cold, Ordering::Release);
    let live_before = catalog.live_calls.load(Ordering::Acquire);
    let r = h
        .app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/api/v1/ledger/{}?delete_file=true", extra.file_id),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(catalog.live_calls.load(Ordering::Acquire), live_before);

    assert_eq!(state_of(&h, id), "completed");

    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert!(
        s.get_subscribe(id).unwrap().is_some(),
        "old completion replayed, cold={cold}"
    );
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(search_def_enabled(&h, id), Some(false));
}

#[tokio::test]
async fn review_a285_nested_library() {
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

    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[tokio::test]
async fn review_a285_season_cleanup() {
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
    let r = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/subscriptions/{id}/season-cleanup"),
            Some(TOKEN),
            json!({"seasons":[1],"delete_library_files":true,"delete_torrents":false}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(!copy.exists() && file.path.exists());
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert_eq!(s.get_setting(&notice_key).unwrap(), notice_before);
}

#[tokio::test]
async fn review_a285_republish() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let file = s.list_file_coverage().unwrap().remove(0).file;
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
    let row = s.file_coverage_by_id(file.file_id).unwrap().unwrap();
    assert_eq!(row.units.len(), 1);
    assert_eq!(row.units[0].episode_coordinates(), Some((1, 2)));
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[tokio::test]
async fn review_d9_missing_only() {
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
    std::fs::remove_file(&file.path).unwrap();
    let r = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/subscriptions/{id}/season-cleanup"),
            Some(TOKEN),
            json!({"seasons":[1],"delete_library_files":true,"delete_torrents":false}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[tokio::test]
async fn review_d9_title_change() {
    let cold = true;
    use crate::m4a_completed_state::{E01, E02, FakeCatalog, Harness, date_in, tv_subscribe};
    let yesterday = date_in(-1);
    let inner =
        FakeCatalog::with_episodes(&[(1, 1, Some(yesterday.clone())), (1, 2, Some(yesterday))]);
    *inner.series_counts.lock() = (Some(1), Some(2));
    *inner.season_counts.lock() = vec![(1, Some(2))];
    inner.set_status(Some("Ended"));
    let catalog = Arc::new(ColdCacheCatalog {
        inner: inner.clone(),
        warm: AtomicBool::new(false),
        live_calls: AtomicUsize::new(0),
    });
    let h = Harness::with_catalog(catalog.clone());
    h.create_site().await;
    let window = json!({ "kind": "tv", "season": 1, "episode_from": 1, "episode_to": null });
    let id = tv_subscribe(&h, window, json!({ "follow_future": false })).await;
    let video = probed_video(1080, "h264", false);
    h.set_search_rows(&[(E01, 1), (E02, 2)]);
    h.scheduled_search(id).await.unwrap();
    h.qb.complete(0, E01, &[(&format!("{E01}.mkv"), &video)]);
    h.qb.complete(1, E02, &[(&format!("{E02}.mkv"), &video)]);
    h.transfer(id).await.unwrap();
    assert_eq!(state_of(&h, id), "completed");

    // Simulate evicted cache when deleting S01E99 -> queues completion recheck, no direct live call.
    let s = h.state.store();
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let extra_path = file.path.parent().unwrap().join("S01E99.mkv");
    std::fs::write(&extra_path, &video).unwrap();
    let extra = publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: file.media_id,
            path: extra_path.display().to_string(),
            season: Some(1),
            episode: Some(99),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(s.pending_subscribe_completion(id).unwrap().is_none());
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
    catalog.warm.store(!cold, Ordering::Release);
    let live_before = catalog.live_calls.load(Ordering::Acquire);
    let r = h
        .app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/api/v1/ledger/{}?delete_file=true", extra.file_id),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(catalog.live_calls.load(Ordering::Acquire), live_before);

    assert_eq!(state_of(&h, id), "completed");

    let mut media = s.get_media(file.media_id).unwrap().unwrap();
    media.title.push_str(" title correction");
    s.update_media_identity(s.media_revision(file.media_id).unwrap().unwrap(), &media)
        .unwrap();
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert!(
        s.get_subscribe(id).unwrap().is_some(),
        "old completion replayed, cold={cold}"
    );
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(search_def_enabled(&h, id), Some(false));
}

#[tokio::test]
async fn review_d9_new_ledger() {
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
    let replacement = publish_fixture_file(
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
    let row = s.file_coverage_by_id(replacement.file_id).unwrap().unwrap();
    assert_eq!(row.units.len(), 1);
    assert_eq!(row.units[0].episode_coordinates(), Some((1, 2)));
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[path = "review_284_sub.rs"]
mod review_284_sub;
#[path = "review_d9_sub.rs"]
mod review_d9_sub;
