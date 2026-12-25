use super::*;

async fn remove_ledger(
    h: &crate::m4a_completed_state::Harness,
    path: &std::path::Path,
    files: bool,
) {
    let row = h
        .state
        .store()
        .file_coverage_by_path(&path.display().to_string())
        .unwrap()
        .unwrap();
    let r = h
        .app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/api/v1/ledger/{}?delete_file={files}", row.file.file_id),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(path.exists(), !files);
}

#[tokio::test]
async fn review_5ee_removed_before_tick() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    tick_followups_at(&h, api::job_loop::unix_now() + 1).await;
    let file = s.list_file_coverage().unwrap().remove(0).file;
    remove_ledger(&h, &file.path, false).await;
    let copy = file.path.parent().unwrap().join("S01E01-alt.mkv");
    std::fs::copy(&file.path, &copy).unwrap();
    for (path, episode) in [(&copy, 1), (&file.path, 2)] {
        publish_fixture_file(
            &s,
            &FixtureFile {
                media_id: file.media_id,
                path: path.display().to_string(),
                season: Some(1),
                episode: Some(episode),
                ..Default::default()
            },
        )
        .unwrap();
    }
    assert_eq!(state_of(&h, id), "completed");
    remove_ledger(&h, &file.path, false).await;
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    remove_ledger(&h, &copy, true).await;
    tick_followups_at(&h, api::job_loop::unix_now() + 120).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[tokio::test]
async fn review_5ee_movie_alt() {
    let h = crate::m4a_completed_state::Harness::new();
    h.create_site().await;
    let id = h.create_movie_subscribe(json!({"library_id":null})).await;
    let path = h.seed_owned_movie(id, 1080, "h264", 10);
    let s = h.state.store();
    let mut mv = s.get_subscribe(id).unwrap().unwrap();
    mv.tracking_state = "completed".into();
    s.update_subscribe(&mv).unwrap();
    cancel_queued_search_jobs(&h, id);
    tick_followups_at(&h, api::job_loop::unix_now() + 1).await;
    let other = new_tv_media(
        &s,
        &s.get_media(mv.media_id).unwrap().unwrap(),
        "Other Movie",
    );
    let copy = path.parent().unwrap().join("Other-copy.mkv");
    std::fs::copy(&path, &copy).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: mv.media_id,
            path: copy.display().to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    remove_ledger(&h, &path, false).await;
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: other,
            path: path.display().to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(state_of(&h, id), "completed");
    remove_ledger(&h, &path, false).await;
    remove_ledger(&h, &copy, true).await;
    tick_followups_at(&h, api::job_loop::unix_now() + 120).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[tokio::test]
async fn review_5ee_organize_alias() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let a = s.default_library(domain::MediaKind::Tv).unwrap().unwrap();
    let from = h.library_files()[0].clone();
    let mut facts = s.load_subscribe_facts(id).unwrap();
    let mut fact = facts.get(Some(1), Some(1)).unwrap().clone();
    fact.path = Some(format!(
        "{}/./{}",
        from.parent().unwrap().display(),
        from.file_name().unwrap().to_string_lossy()
    ));
    facts.replace(Some(1), Some(1), fact);
    s.save_subscribe_facts(id, &facts).unwrap();
    let to = a.root_paths[0].join("The Long Watch S01E01 renamed.mkv");
    let r = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/libraries/{}/organize", a.id),
            Some(TOKEN),
            json!({"renames":[{"from":from,"to":to}]}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    tick_followups_at(&h, api::job_loop::unix_now() + 86400).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );

    remove_ledger(&h, &to, false).await;
    tick_followups_at(&h, api::job_loop::unix_now() + 86460).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
}

async fn cold_change(nested: bool) {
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
    if !nested {
        let r = h
            .app
            .clone()
            .oneshot(request(
                "PATCH",
                &format!("/api/v1/subscriptions/{id}"),
                Some(TOKEN),
                json!({"library_id":null}),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
    }
    let video = probed_video(1080, "h264", false);
    h.set_search_rows(&[(E01, 1), (E02, 2)]);
    h.scheduled_search(id).await.unwrap();
    h.qb.complete(0, E01, &[(&format!("{E01}.mkv"), &video)]);
    h.qb.complete(1, E02, &[(&format!("{E02}.mkv"), &video)]);
    h.transfer(id).await.unwrap();
    assert_eq!(state_of(&h, id), "completed");

    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let files = s.list_file_coverage().unwrap();
    assert_eq!(files.len(), 2);
    if nested {
        for row in &files {
            remove_ledger(&h, &row.file.path, false).await;
        }
    }
    let now = api::job_loop::unix_now();
    tick_followups_at(&h, now + 10).await;
    assert_eq!(state_of(&h, id), "completed");
    assert!(s.pending_subscribe_coverage_recheck(id).unwrap().is_none());
    assert!(
        s.due_path_registration_reviews(i64::MAX, 10)
            .unwrap()
            .is_empty()
    );
    let root = tempfile::tempdir().unwrap();
    let target = if nested {
        files[0].file.path.parent().unwrap()
    } else {
        root.path()
    };
    let old = s.default_library(domain::MediaKind::Tv).unwrap().unwrap();
    catalog.warm.store(false, Ordering::Release);
    let new = s
        .create_library(
            domain::MediaKind::Tv,
            "new",
            &[target.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    if !nested {
        s.set_default_library(&new.id).unwrap();
        s.set_default_library(&old.id).unwrap();
    }
    s.drain_root_reassignments().unwrap();
    for gap in [60, 300, 900] {
        tick_followups_at(&h, now + gap).await;
    }
    let expected = if nested {
        ("active".into(), Some(true))
    } else {
        ("completed".into(), Some(false))
    };
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        expected,
        "cache warm={}",
        catalog.warm.load(Ordering::Acquire)
    );
}
#[tokio::test]
async fn review_5ee_cold_root() {
    cold_change(true).await;
}
#[tokio::test]
async fn review_5ee_cold_default() {
    cold_change(false).await;
}
