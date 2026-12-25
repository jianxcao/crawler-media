use super::*;

#[tokio::test]
async fn review_925_kept_path_survives_later_copy_delete() {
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
    let copy_id = s
        .list_file_coverage()
        .unwrap()
        .into_iter()
        .find(|c| c.file.path == copy)
        .unwrap()
        .file
        .file_id;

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
            "DELETE",
            &format!("/api/v1/ledger/{copy_id}?delete_file=true"),
            Some(TOKEN),
            json!(null),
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
async fn review_925_cleanup_untracked_season() {
    let (mut h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let notice_key = format!("subscribe.completed:{id}");
    let notice_before = s.get_setting(&notice_key).unwrap();
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let copy = file
        .path
        .parent()
        .unwrap()
        .join("The Long Watch S02E01.mkv");
    std::fs::write(&copy, probed_video(1080, "h264", false)).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: file.media_id,
            path: copy.display().to_string(),
            season: Some(2),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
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
            "POST",
            &format!("/api/v1/subscriptions/{id}/season-cleanup"),
            Some(TOKEN),
            json!({"seasons":[2],"delete_library_files":true,"delete_torrents":false}),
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
async fn review_925_reassign_twice() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let mut sub = s.get_subscribe(id).unwrap().unwrap();
    let move_to = |name: &str| {
        let file = s.list_file_coverage().unwrap().remove(0).file;
        let mut target = s.get_media(file.media_id).unwrap().unwrap();
        target.id = domain::MediaId::new();
        target.title = name.into();
        target.aliases.clear();
        target.tmdb_id = None;
        s.insert_media(&target).unwrap();
        assert_eq!(
            s.reassign_files(
                &store::library_write::ReassignFiles {
                    files: vec![(file.file_id, file.version.clone())],
                    from: file.media_id,
                    to: target.id,
                    expected_media_revision: s.media_revision(file.media_id).unwrap().unwrap(),
                },
                1000
            )
            .unwrap(),
            1
        );
        target.id
    };
    sub.media_id = move_to("B");
    let b = seed_completed_sub(&s, &sub, None, 1, 1);
    move_to("C");
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(
        (state_of(&h, id), state_of(&h, b)),
        ("active".into(), "active".into())
    );
}

#[tokio::test]
async fn review_925_detached_edit() {
    check_detached(false).await;
    check_detached(true).await;
}

async fn check_detached(edit: bool) {
    let (h, id) = completed_default_fixture().await;
    let s = h.state.store();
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
    let copy = root.path().join("S01E02.mkv");
    std::fs::write(&copy, probed_video(1080, "h264", false)).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: file.media_id,
            path: copy.display().to_string(),
            season: Some(1),
            episode: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    let template = s.get_subscribe(id).unwrap().unwrap();
    let b = seed_completed_sub(&s, &template, Some(lib.id.parse().unwrap()), 1, 2);
    assert_eq!(
        s.detach_subscribes_from_library(lib.id.parse().unwrap())
            .unwrap(),
        1
    );
    assert_eq!(s.due_detached_reviews(i64::MAX, 8).unwrap().len(), 1);
    if edit {
        let r = h
            .app
            .clone()
            .oneshot(request(
                "PATCH",
                &format!("/api/v1/subscriptions/{b}"),
                Some(TOKEN),
                json!({"auto_next_season":true}),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
    }
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(state_of(&h, b), "active", "edited={edit}");
}

#[tokio::test]
async fn review_925_outside_catalog() {
    use super::super::super::{E01, E02, FakeCatalog, Harness, date_in, tv_subscribe};
    let yesterday = date_in(-1);
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(yesterday.clone())), (1, 2, Some(yesterday))]);
    *catalog.series_counts.lock() = (Some(2), Some(5));
    *catalog.season_counts.lock() = vec![(1, Some(2)), (2, Some(3))];
    catalog.set_status(Some("Returning Series"));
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
    assert_eq!(
        state_of(&h, id),
        "active",
        "returning series with open window must stay active"
    );
    assert_eq!(search_def_enabled(&h, id), Some(true));

    // Once TMDB marks the show Ended, the next search round must converge to completed
    // (even when air_gate skips site search) and disable its scheduled search JobDef.
    catalog.set_status(Some("Ended"));
    let before = h.search_requests();
    h.scheduled_search(id).await.unwrap();
    assert_eq!(h.search_requests(), before);
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(search_def_enabled(&h, id), Some(false));

    let s = h.state.store();
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let copy = file.path.parent().unwrap().join("S01E99.mkv");
    std::fs::write(&copy, video).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: file.media_id,
            path: copy.display().to_string(),
            season: Some(1),
            episode: Some(99),
            ..Default::default()
        },
    )
    .unwrap();
    let extra = s
        .file_coverage_by_path(&copy.to_string_lossy())
        .unwrap()
        .unwrap()
        .file;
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
    assert!(!copy.exists());
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(search_def_enabled(&h, id), Some(false));
}

#[tokio::test]
async fn review_925_scan_rebind() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let mut target = s.get_media(file.media_id).unwrap().unwrap();
    target.id = domain::MediaId::new();
    target.title = "Scan target".into();
    target.aliases.clear();
    target.tmdb_id = None;
    s.insert_media(&target).unwrap();
    s.rebind_scanned_ledger(file.file_id, target.id).unwrap();
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[path = "review_925_extra.rs"]
mod review_925_extra;
