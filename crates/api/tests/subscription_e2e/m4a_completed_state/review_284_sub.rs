use super::*;

#[tokio::test]
async fn review_284_edit_after_cleanup() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    tick_followups_at(&h, api::job_loop::unix_now() + 1).await;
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
    assert!(s.pending_subscribe_coverage_recheck(id).unwrap().is_some());
    let r = h
        .app
        .clone()
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/subscriptions/{id}"),
            Some(TOKEN),
            json!({"search_interval_secs":3600}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
    let def = h
        .state
        .jobs
        .acquire()
        .unwrap()
        .def_for_identity(jobs::JobIdentity::subscribe_search(id))
        .unwrap()
        .unwrap();
    assert_eq!(def.schedule, Some(jobs::Schedule::Interval { secs: 3600 }));
    tick_followups_at(&h, api::job_loop::unix_now() + 120).await;
    assert_eq!(s.get_setting(&notice_key).unwrap(), None);
}

#[tokio::test]
async fn review_284_stale_ack() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    tick_followups_at(&h, api::job_loop::unix_now() + 1).await;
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
    let before = s.pending_subscribe_coverage_recheck(id).unwrap().unwrap();

    let r = h
        .app
        .clone()
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/subscriptions/{id}"),
            Some(TOKEN),
            json!({"search_interval_secs":3600}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let after = s.pending_subscribe_coverage_recheck(id).unwrap().unwrap();
    assert_ne!(before.recheck_id, after.recheck_id);
    assert!(after.policy_revision > before.policy_revision);
    assert!(
        !s.acknowledge_subscribe_coverage_recheck(&before, || Ok(()))
            .unwrap()
    );
    assert_eq!(
        s.pending_subscribe_coverage_recheck(id).unwrap(),
        Some(after)
    );
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[tokio::test]
async fn review_284_same_season() {
    let (h, id, files) = two_episode_ledger_deleted_fixture().await;
    let s = h.state.store();
    let e1 = &files
        .iter()
        .find(|r| r.units[0].episode_coordinates() == Some((1, 1)))
        .unwrap()
        .file;
    let e2 = &files
        .iter()
        .find(|r| r.units[0].episode_coordinates() == Some((1, 2)))
        .unwrap()
        .file;
    std::fs::remove_file(&e1.path).unwrap();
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
    assert!(e2.path.exists());
    let facts = s.load_subscribe_fact_rows(id).unwrap();
    assert_eq!(facts.len(), 1);
    assert_eq!((facts[0].season, facts[0].episode), (1, 2));
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[tokio::test]
async fn review_284_same_season_unknown() {
    let (h, id, files) = two_episode_ledger_deleted_fixture().await;
    let s = h.state.store();
    let e1 = &files
        .iter()
        .find(|r| r.units[0].episode_coordinates() == Some((1, 1)))
        .unwrap()
        .file;
    let e2 = &files
        .iter()
        .find(|r| r.units[0].episode_coordinates() == Some((1, 2)))
        .unwrap()
        .file;
    std::fs::remove_file(&e1.path).unwrap();
    let stat = Arc::new(crate::m4a_completed_state::coverage_recovery::ReviewStat {
        target: e2.path.clone(),
        rename: None,
        only_once: false,
        hit: AtomicBool::new(false),
    });
    let state_with_io_err = h.state.clone().with_file_stat_read(stat);
    let app = api::router(state_with_io_err);
    let r = app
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
    let facts = s.load_subscribe_fact_rows(id).unwrap();
    assert_eq!(facts.len(), 1);
    assert_eq!((facts[0].season, facts[0].episode), (1, 2));
    assert!(s.pending_subscribe_coverage_recheck(id).unwrap().is_some());
    let tick = app
        .oneshot(request(
            "POST",
            &format!("/api/v1/jobs/tick?now={}", api::job_loop::unix_now() + 60),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(tick.status(), 200);
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert!(s.pending_subscribe_coverage_recheck(id).unwrap().is_some());
}

#[tokio::test]
async fn review_284_path_spelling() {
    // 1. `/./` spelling
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    tick_followups_at(&h, api::job_loop::unix_now() + 1).await;
    let s = h.state.store();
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
    let mut facts = s.load_subscribe_facts(id).unwrap();
    let mut fact = facts.get(Some(1), Some(1)).unwrap().clone();
    fact.path = Some(format!(
        "{}/./{}",
        file.path.parent().unwrap().display(),
        file.path.file_name().unwrap().to_string_lossy()
    ));
    facts.replace(Some(1), Some(1), fact);
    s.save_subscribe_facts(id, &facts).unwrap();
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
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );

    // 2. NFC vs NFD spelling (and case difference stays distinct)
    let (h2, id2) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h2, id2);
    tick_followups_at(&h2, api::job_loop::unix_now() + 1).await;
    let s2 = h2.state.store();
    let file2 = s2.list_file_coverage().unwrap().remove(0).file;
    let parent = file2.path.parent().unwrap();
    let nfc_path = parent.join("Cafe\u{00e9}.S01E01.mkv");
    let nfd_path = parent.join("Cafe\u{0065}\u{0301}.S01E01.mkv");
    let upper_path = parent.join("CAFE\u{00c9}.S01E01.mkv");
    std::fs::write(&nfc_path, probed_video(1080, "h264", false)).unwrap();
    let r = h2
        .app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/api/v1/ledger/{}?delete_file=false", file2.file_id),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let mut facts2 = s2.load_subscribe_facts(id2).unwrap();
    let mut fact2 = facts2.get(Some(1), Some(1)).unwrap().clone();
    fact2.path = Some(nfd_path.display().to_string());
    facts2.replace(Some(1), Some(1), fact2);
    s2.save_subscribe_facts(id2, &facts2).unwrap();
    let upper_key = s2.recorded_path_key(&upper_path.display().to_string());
    let nfc_key = s2.recorded_path_key(&nfc_path.display().to_string());
    assert_ne!(upper_key, nfc_key, "case must remain distinct");
    assert!(
        s2.subscribes_for_fact_path_page(&upper_key, None, 10)
            .unwrap()
            .is_empty()
    );
    publish_fixture_file(
        &s2,
        &FixtureFile {
            media_id: file2.media_id,
            path: nfc_path.display().to_string(),
            season: Some(1),
            episode: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    tick_followups_at(&h2, api::job_loop::unix_now() + 60).await;
    assert_eq!(
        (state_of(&h2, id2), search_def_enabled(&h2, id2)),
        ("active".into(), Some(true))
    );
}

async fn two_episode_ledger_deleted_fixture() -> (
    crate::m4a_completed_state::Harness,
    domain::SubscribeId,
    Vec<domain::FileCoverage>,
) {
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
    let h = Harness::with_catalog(catalog);
    h.create_site().await;
    let window = json!({ "kind": "tv", "season": 1, "episode_from": 1, "episode_to": 2 });
    let id = tv_subscribe(&h, window, json!({ "follow_future": false })).await;
    let video = probed_video(1080, "h264", false);
    h.set_search_rows(&[(E01, 1), (E02, 2)]);
    h.scheduled_search(id).await.unwrap();
    h.qb.complete(0, E01, &[(&format!("{E01}.mkv"), &video)]);
    h.qb.complete(1, E02, &[(&format!("{E02}.mkv"), &video)]);
    h.transfer(id).await.unwrap();
    assert_eq!(state_of(&h, id), "completed");
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    tick_followups_at(&h, api::job_loop::unix_now() + 1).await;
    let files = s.list_file_coverage().unwrap();
    assert_eq!(files.len(), 2);
    for row in &files {
        let file = &row.file;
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
    }
    tick_followups_at(&h, api::job_loop::unix_now() + 2).await;
    assert_eq!(state_of(&h, id), "completed");
    assert!(s.pending_subscribe_coverage_recheck(id).unwrap().is_none());
    (h, id, files)
}
