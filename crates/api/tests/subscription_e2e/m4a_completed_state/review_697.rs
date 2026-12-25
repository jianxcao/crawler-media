use super::*;

struct FlakyColdCatalog {
    inner: Arc<crate::m4a_completed_state::FakeCatalog>,
    warm: AtomicBool,
    fail_live: AtomicBool,
    live_calls: AtomicUsize,
}

impl api::catalog::Catalog for FlakyColdCatalog {
    fn search_movie(&self, q: &str) -> Result<Vec<media::CatalogHit>, String> {
        self.inner.search_movie(q)
    }
    fn search_tv(&self, q: &str) -> Result<Vec<media::CatalogHit>, String> {
        self.inner.search_tv(q)
    }
    fn popular_movie(&self) -> Result<Vec<media::CatalogHit>, String> {
        self.inner.popular_movie()
    }
    fn popular_tv(&self) -> Result<Vec<media::CatalogHit>, String> {
        self.inner.popular_tv()
    }
    fn details(&self, k: domain::MediaKind, id: &str) -> Result<Option<domain::Media>, String> {
        self.inner.details(k, id)
    }
    fn metadata(&self, k: domain::MediaKind, id: &str) -> Result<Option<media::ItemMeta>, String> {
        self.inner.metadata(k, id)
    }
    fn tv_completion_details(
        &self,
        id: &str,
        cached_only: bool,
    ) -> Result<Option<media::TvCompletionDetails>, String> {
        if cached_only && !self.warm.load(Ordering::Acquire) {
            return Ok(None);
        }
        if !cached_only {
            self.live_calls.fetch_add(1, Ordering::AcqRel);
            if self.fail_live.load(Ordering::Acquire) {
                return Err("catalog temporarily unavailable".into());
            }
            self.warm.store(true, Ordering::Release);
        }
        self.inner.tv_completion_details(id, cached_only)
    }
    fn completion_season_episodes(
        &self,
        id: &str,
        season: u32,
        cached_only: bool,
    ) -> Result<Option<Vec<media::SeasonEpisode>>, String> {
        if cached_only && !self.warm.load(Ordering::Acquire) {
            return Ok(None);
        }
        if !cached_only {
            self.live_calls.fetch_add(1, Ordering::AcqRel);
            if self.fail_live.load(Ordering::Acquire) {
                return Err("catalog temporarily unavailable".into());
            }
            self.warm.store(true, Ordering::Release);
        }
        self.inner
            .completion_season_episodes(id, season, cached_only)
    }
    fn season_episodes(&self, id: &str, s: u32) -> Result<Vec<media::SeasonEpisode>, String> {
        self.inner.season_episodes(id, s)
    }
}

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

async fn setup_open_window_completed(
    fail_live: bool,
    auto_delete: bool,
    bind_default: bool,
) -> (
    crate::m4a_completed_state::Harness,
    domain::SubscribeId,
    Arc<crate::m4a_completed_state::FakeCatalog>,
    Arc<FlakyColdCatalog>,
) {
    use crate::m4a_completed_state::{E01, E02, FakeCatalog, Harness, date_in, tv_subscribe};
    let yesterday = date_in(-1);
    let inner =
        FakeCatalog::with_episodes(&[(1, 1, Some(yesterday.clone())), (1, 2, Some(yesterday))]);
    *inner.series_counts.lock() = (Some(1), Some(2));
    *inner.season_counts.lock() = vec![(1, Some(2))];
    inner.set_status(Some("Ended"));
    let catalog = Arc::new(FlakyColdCatalog {
        inner: inner.clone(),
        warm: AtomicBool::new(false),
        fail_live: AtomicBool::new(fail_live),
        live_calls: AtomicUsize::new(0),
    });
    let h = Harness::with_catalog(catalog.clone());
    h.create_site().await;
    let window = json!({ "kind": "tv", "season": 1, "episode_from": 1, "episode_to": null });
    let id = tv_subscribe(&h, window, json!({ "follow_future": false })).await;
    if bind_default {
        let r = h
            .app
            .clone()
            .oneshot(request(
                "PATCH",
                &format!("/api/v1/subscriptions/{id}"),
                Some(TOKEN),
                json!({"library_id": null}),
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
    if auto_delete {
        let put = h
            .app
            .clone()
            .oneshot(request(
                "PUT",
                "/api/v1/subscriptions/settings",
                Some(TOKEN),
                json!({"auto_delete_completed": true}),
            ))
            .await
            .unwrap();
        assert_eq!(put.status(), 200);
    }
    (h, id, inner, catalog)
}

async fn switch_default_a_b_a(s: &store::Store) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let old = s.default_library(domain::MediaKind::Tv).unwrap().unwrap();
    let new = s
        .create_library(
            domain::MediaKind::Tv,
            "new",
            &[root.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    s.set_default_library(&new.id).unwrap();
    s.set_default_library(&old.id).unwrap();
    root
}

#[tokio::test]
async fn review_697_cold_notice() {
    let (h, id, _inner, catalog) = setup_open_window_completed(false, true, true).await;
    let s = h.state.store();
    let now = api::job_loop::unix_now();
    tick_followups_at(&h, now + 10).await;
    assert_eq!(state_of(&h, id), "completed");
    assert!(s.pending_subscribe_coverage_recheck(id).unwrap().is_none());
    assert!(
        s.due_path_registration_reviews(i64::MAX, 10)
            .unwrap()
            .is_empty()
    );
    let policy_before = s.subscribe_policy_revision(id).unwrap();
    let notice = format!("subscribe.completed:{id}");
    let notice_before = s.get_setting(&notice).unwrap();
    catalog.warm.store(false, Ordering::Release);
    let _tmp = switch_default_a_b_a(&s).await;
    s.drain_root_reassignments().unwrap();
    for gap in [60, 300, 900] {
        tick_followups_at(&h, now + gap).await;
    }
    assert!(
        s.get_subscribe(id).unwrap().is_some(),
        "subscription was deleted"
    );
    assert_eq!(s.get_setting(&notice).unwrap(), notice_before);
    assert_eq!(s.subscribe_policy_revision(id).unwrap(), policy_before);
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
}

#[tokio::test]
async fn review_697_deleted_explicit_library_complete_default() {
    let (h, id, _inner, catalog) = setup_open_window_completed(false, true, false).await;
    let s = h.state.store();
    let now = api::job_loop::unix_now();
    tick_followups_at(&h, now + 10).await;
    let notice = format!("subscribe.completed:{id}");
    let notice_before = s.get_setting(&notice).unwrap();
    let default_lib = s.default_library(domain::MediaKind::Tv).unwrap().unwrap();
    let explicit_root = tempfile::tempdir().unwrap();
    let explicit_lib = s
        .create_library(
            domain::MediaKind::Tv,
            "explicit-b",
            &[explicit_root.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let explicit_id: domain::LibraryId = explicit_lib.id.parse().unwrap();
    assert_ne!(default_lib.id, explicit_lib.id);
    // Point the subscription explicitly to library B while default library A keeps both episodes.
    s.with_writer(store::Db::Subscribe, |db| {
        db.execute(
            "UPDATE subscribes SET library_id = ?2 WHERE id = ?1",
            rusqlite::params![id.to_string(), explicit_lib.id],
        )?;
        Ok(())
    })
    .unwrap();
    catalog.warm.store(false, Ordering::Release);
    assert_eq!(s.detach_subscribes_from_library(explicit_id).unwrap(), 1);
    assert_eq!(s.due_detached_reviews(i64::MAX, 8).unwrap().len(), 1);
    let policy_before_review = s.subscribe_policy_revision(id).unwrap();
    let notice_before_review = s.get_setting(&notice).unwrap();
    assert_eq!(notice_before_review, notice_before);

    for gap in [60, 300, 900] {
        tick_followups_at(&h, now + gap).await;
    }
    assert!(
        s.get_subscribe(id).unwrap().is_some(),
        "subscription was deleted after detaching explicit library"
    );
    assert_eq!(s.get_setting(&notice).unwrap(), notice_before_review);
    assert_eq!(
        s.subscribe_policy_revision(id).unwrap(),
        policy_before_review
    );
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert!(s.due_detached_reviews(i64::MAX, 8).unwrap().is_empty());
    assert!(s.pending_subscribe_coverage_recheck(id).unwrap().is_none());
}

#[tokio::test]
async fn review_697_cold_default_catalog_temp_unavailable_then_recovers() {
    let (h, id, _inner, catalog) = setup_open_window_completed(false, true, true).await;
    let s = h.state.store();
    let now = api::job_loop::unix_now();
    tick_followups_at(&h, now + 10).await;
    let policy_before = s.subscribe_policy_revision(id).unwrap();
    let notice = format!("subscribe.completed:{id}");
    let notice_before = s.get_setting(&notice).unwrap();

    catalog.fail_live.store(true, Ordering::Release);
    catalog.warm.store(false, Ordering::Release);
    let _tmp = switch_default_a_b_a(&s).await;
    s.drain_root_reassignments().unwrap();
    tick_followups_at(&h, now + 60).await;

    assert!(s.get_subscribe(id).unwrap().is_some());
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert_eq!(s.get_setting(&notice).unwrap(), notice_before);
    assert_eq!(s.subscribe_policy_revision(id).unwrap(), policy_before);
    assert!(s.pending_subscribe_coverage_recheck(id).unwrap().is_some());

    catalog.fail_live.store(false, Ordering::Release);
    tick_followups_at(&h, now + 180).await;
    assert!(s.get_subscribe(id).unwrap().is_some());
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert_eq!(s.get_setting(&notice).unwrap(), notice_before);
    assert_eq!(s.subscribe_policy_revision(id).unwrap(), policy_before);
    assert!(s.pending_subscribe_coverage_recheck(id).unwrap().is_none());
}

#[tokio::test]
async fn review_697_cold_default_catalog_confirms_missing() {
    let (h, id, inner, catalog) = setup_open_window_completed(false, true, true).await;
    let s = h.state.store();
    let now = api::job_loop::unix_now();
    tick_followups_at(&h, now + 10).await;
    assert_eq!(state_of(&h, id), "completed");
    let notice = format!("subscribe.completed:{id}");
    let notice_before = s.get_setting(&notice).unwrap();

    // First hold live catalog unavailable while switching default so we observe
    // the cold handoff kept completed with notice intact.
    catalog.fail_live.store(true, Ordering::Release);
    catalog.warm.store(false, Ordering::Release);
    let _tmp = switch_default_a_b_a(&s).await;
    s.drain_root_reassignments().unwrap();
    tick_followups_at(&h, now + 60).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert_eq!(s.get_setting(&notice).unwrap(), notice_before);
    assert!(s.pending_subscribe_coverage_recheck(id).unwrap().is_some());

    // Now live catalog recovers and reports a newly aired missing episode E03.
    inner.set_status(Some("Returning Series"));
    *inner.series_counts.lock() = (Some(1), Some(3));
    *inner.season_counts.lock() = vec![(1, Some(3))];
    catalog.fail_live.store(false, Ordering::Release);
    tick_followups_at(&h, now + 180).await;
    assert!(s.get_subscribe(id).unwrap().is_some());
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
    assert!(s.pending_subscribe_coverage_recheck(id).unwrap().is_none());
}

#[tokio::test]
async fn review_697_republish_before_tick() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    tick_followups_at(&h, api::job_loop::unix_now() + 1).await;
    let file = s.list_file_coverage().unwrap().remove(0).file;
    remove_ledger(&h, &file.path, false).await;
    let copy = file.path.parent().unwrap().join("S01E01-alt.mkv");
    std::fs::copy(&file.path, &copy).unwrap();
    for (path, episode) in [(&copy, 1), (&file.path, 2), (&file.path, 1)] {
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
        ("completed".into(), Some(false))
    );
}

#[tokio::test]
async fn review_697_alias_reassign() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    h.set_search_rows(&[]);
    let s = h.state.store();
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
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let copy = from.parent().unwrap().join("S01E01-alt.mkv");
    std::fs::copy(&from, &copy).unwrap();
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
    tick_followups_at(&h, api::job_loop::unix_now() + 1).await;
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
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(state_of(&h, id), "completed");
    assert!(s.load_subscribe_fact_rows(id).unwrap().is_empty());
    remove_ledger(&h, &from, false).await;
    tick_followups_at(&h, api::job_loop::unix_now() + 120).await;
    remove_ledger(&h, &copy, true).await;
    tick_followups_at(&h, api::job_loop::unix_now() + 180).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}
