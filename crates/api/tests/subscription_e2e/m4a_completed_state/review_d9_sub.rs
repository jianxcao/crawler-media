use super::*;

#[tokio::test]
async fn review_d9_s1_file_still_present_keeps_completed() {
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
    assert!(file.path.exists());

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
    assert!(
        file.path.exists(),
        "unregistered surviving file must not be deleted"
    );
    assert_eq!(s.load_subscribe_fact_rows(id).unwrap().len(), 1);
    assert!(s.pending_subscribe_coverage_recheck(id).unwrap().is_none());
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert_eq!(s.get_setting(&notice_key).unwrap(), notice_before);
}

#[tokio::test]
async fn review_d9_s1_unknown_io_keeps_fact_and_completed() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let file = s.list_file_coverage().unwrap().remove(0).file;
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

    let stat = Arc::new(crate::m4a_completed_state::coverage_recovery::ReviewStat {
        target: file.path.clone(),
        rename: None,
        only_once: false,
        hit: AtomicBool::new(false),
    });
    let state_with_io_err = h.state.clone().with_file_stat_read(stat);
    let app = api::router(state_with_io_err);
    let r = app
        .oneshot(request(
            "POST",
            &format!("/api/v1/subscriptions/{id}/season-cleanup"),
            Some(TOKEN),
            json!({"seasons":[1],"delete_library_files":true,"delete_torrents":false}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(s.load_subscribe_fact_rows(id).unwrap().len(), 1);
    assert!(s.pending_subscribe_coverage_recheck(id).unwrap().is_none());
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
}

#[tokio::test]
async fn review_d9_s2_year_alias_change_and_resumed_airing() {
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
    let notice_key = format!("subscribe.completed:{id}");
    let notice_before = h.state.store().get_setting(&notice_key).unwrap();
    let s = h.state.store();
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let sub = s.get_subscribe(id).unwrap().unwrap();
    let old_cat = s.subscribe_completion_catalog(file.media_id).unwrap();

    // Year + alias correction bumps metadata_revision while show stays ended and complete.
    s.enqueue_subscribe_coverage_recheck(&sub, old_cat.as_ref(), 0)
        .unwrap();
    let mut media = s.get_media(file.media_id).unwrap().unwrap();
    media.year = Some(2026);
    media.aliases.push("Alt Title".into());
    s.update_media_identity(s.media_revision(file.media_id).unwrap().unwrap(), &media)
        .unwrap();
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert_eq!(s.get_setting(&notice_key).unwrap(), notice_before);
    assert!(s.pending_subscribe_completion(id).unwrap().is_none());

    // Actual resumed airing must reactivate to active without creating completion notices.
    let sub = s.get_subscribe(id).unwrap().unwrap();
    let cat_before = s.subscribe_completion_catalog(file.media_id).unwrap();
    s.enqueue_subscribe_coverage_recheck(&sub, cat_before.as_ref(), 0)
        .unwrap();
    inner.set_status(Some("Returning Series"));
    tick_followups_at(&h, api::job_loop::unix_now() + 120).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
    assert!(s.pending_subscribe_completion(id).unwrap().is_none());
}

#[tokio::test]
async fn review_d9_s2_merge_freeze_defers_recheck_until_cleared() {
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
    let s = h.state.store();
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let sub = s.get_subscribe(id).unwrap().unwrap();
    let cat = s.subscribe_completion_catalog(file.media_id).unwrap();
    s.enqueue_subscribe_coverage_recheck(&sub, cat.as_ref(), 0)
        .unwrap();

    // Freeze media and change status -> recheck must defer and stay completed.
    s.with_writer(store::Db::Library, |conn| {
        conn.execute(
            "UPDATE media SET identity_state = 'merging', metadata_revision = metadata_revision + 1 WHERE media_id = ?1",
            [file.media_id.to_string()],
        )?;
        Ok(())
    })
    .unwrap();
    inner.set_status(Some("Returning Series"));
    let live_before = catalog.live_calls.load(Ordering::Acquire);
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(catalog.live_calls.load(Ordering::Acquire), live_before);
    assert_eq!(state_of(&h, id), "completed");
    assert!(s.pending_subscribe_coverage_recheck(id).unwrap().is_some());

    // Unfreeze -> after retry backoff, recheck observes Returning Series and reactivates.
    s.with_writer(store::Db::Library, |conn| {
        conn.execute(
            "UPDATE media SET identity_state = 'confirmed' WHERE media_id = ?1",
            [file.media_id.to_string()],
        )?;
        Ok(())
    })
    .unwrap();
    tick_followups_at(&h, api::job_loop::unix_now() + 180).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[tokio::test]
async fn review_d9_s3_same_unit_other_media_multi_ep_and_alt_copy() {
    // 1. Same path re-registered as a multi-episode file covering E01+E02 -> stays completed.
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let file = s.list_file_coverage().unwrap().remove(0).file;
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
    let scope = store::library_write::WriteScope {
        library_id: file.library_id,
        config_revision: s
            .library_config_revision(&file.library_id.to_string())
            .unwrap(),
    };
    let mut multi_file = file.clone();
    multi_file.file_id = domain::LedgerId::new();
    let multi_units = [
        domain::UnitKey {
            season: 1,
            episode: 1,
        },
        domain::UnitKey {
            season: 1,
            episode: 2,
        },
    ];
    s.publish_files(
        &scope,
        &[store::library_write::FilePublication {
            file: &multi_file,
            units: &multi_units,
            expected_version: None,
            nfo_observation: None,
            probe_required: false,
        }],
        api::job_loop::unix_now().saturating_mul(1_000),
    )
    .unwrap();
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert!(
        s.due_path_registration_reviews(i64::MAX, 10)
            .unwrap()
            .is_empty()
    );

    // 2. Alternate copy of E01 exists while original path is re-registered as E02 -> stays completed.
    let copy = file.path.parent().unwrap().join("S01E01-alt.mkv");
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
    let current = s
        .file_coverage_by_path(&file.path.display().to_string())
        .unwrap()
        .unwrap()
        .file;
    s.delete_files(current.library_id, &[current.file_id])
        .unwrap();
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
    tick_followups_at(&h, api::job_loop::unix_now() + 120).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );

    // 3. Re-register original path to a different Media with no alt copy -> reactivates.
    let alt_row = s
        .file_coverage_by_path(&copy.display().to_string())
        .unwrap()
        .unwrap()
        .file;
    let r = h
        .app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/api/v1/ledger/{}?delete_file=true", alt_row.file_id),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let cur2 = s
        .file_coverage_by_path(&file.path.display().to_string())
        .unwrap()
        .unwrap()
        .file;
    s.delete_files(cur2.library_id, &[cur2.file_id]).unwrap();
    let other_media = new_tv_media(&s, &s.get_media(file.media_id).unwrap().unwrap(), "Other");
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: other_media,
            path: file.path.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    tick_followups_at(&h, api::job_loop::unix_now() + 180).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[tokio::test]
async fn review_284_alt_copy_removed() {
    // 1. Same path re-registered as a multi-episode file covering E01+E02 -> stays completed.
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let file = s.list_file_coverage().unwrap().remove(0).file;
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
    let scope = store::library_write::WriteScope {
        library_id: file.library_id,
        config_revision: s
            .library_config_revision(&file.library_id.to_string())
            .unwrap(),
    };
    let mut multi_file = file.clone();
    multi_file.file_id = domain::LedgerId::new();
    let multi_units = [
        domain::UnitKey {
            season: 1,
            episode: 1,
        },
        domain::UnitKey {
            season: 1,
            episode: 2,
        },
    ];
    s.publish_files(
        &scope,
        &[store::library_write::FilePublication {
            file: &multi_file,
            units: &multi_units,
            expected_version: None,
            nfo_observation: None,
            probe_required: false,
        }],
        api::job_loop::unix_now().saturating_mul(1_000),
    )
    .unwrap();
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert!(
        s.due_path_registration_reviews(i64::MAX, 10)
            .unwrap()
            .is_empty()
    );
    // Multi-episode file still covers E01, so the saved E01 fact is preserved.
    assert!(
        s.load_subscribe_fact_rows(id)
            .unwrap()
            .iter()
            .any(|fact| fact.season == 1
                && fact.episode == 1
                && fact.path == file.path.display().to_string())
    );

    // 2. Alternate copy of E01 exists while original path is re-registered as E02 -> stays completed,
    //    AND stale E01 -> P fact is already removed.
    let copy = file.path.parent().unwrap().join("S01E01-alt.mkv");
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
    let current = s
        .file_coverage_by_path(&file.path.display().to_string())
        .unwrap()
        .unwrap()
        .file;
    s.delete_files(current.library_id, &[current.file_id])
        .unwrap();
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
    tick_followups_at(&h, api::job_loop::unix_now() + 120).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert!(
        !s.load_subscribe_fact_rows(id)
            .unwrap()
            .iter()
            .any(|fact| fact.season == 1
                && fact.episode == 1
                && fact.path == file.path.display().to_string()),
        "stale E01 -> P fact must be removed while alternate copy Q keeps subscribe completed"
    );

    for (path, delete_file) in [(&file.path, false), (&copy, true)] {
        let row = s
            .file_coverage_by_path(&path.display().to_string())
            .unwrap()
            .unwrap();
        let r = h
            .app
            .clone()
            .oneshot(request(
                "DELETE",
                &format!(
                    "/api/v1/ledger/{}?delete_file={delete_file}",
                    row.file.file_id
                ),
                Some(TOKEN),
                json!(null),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
    }
    assert!(file.path.exists() && !copy.exists());
    tick_followups_at(&h, api::job_loop::unix_now() + 180).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[path = "review_5ee.rs"]
mod review_5ee;

#[path = "review_697.rs"]
mod review_697;

#[path = "review_0d.rs"]
mod review_0d;

#[path = "review_38.rs"]
mod review_38;
