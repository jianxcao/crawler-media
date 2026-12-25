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
    (h, id, inner, catalog)
}

#[tokio::test]
async fn review_0d_republish_before_tick() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    h.set_search_rows(&[]);
    let s = h.state.store();
    tick_followups_at(&h, api::job_loop::unix_now() + 1).await;
    let file = s.list_file_coverage().unwrap().remove(0).file;
    remove_ledger(&h, &file.path, false).await;
    let copy = file.path.parent().unwrap().join("S01E01-alt.mkv");
    std::fs::copy(&file.path, &copy).unwrap();
    for (path, episode) in [
        (&copy, 1),
        (&file.path, 1),
        (&file.path, 2),
        (&file.path, 1),
    ] {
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
    assert!(
        s.load_subscribe_fact_rows(id)
            .unwrap()
            .iter()
            .any(|fact| fact.season == 1
                && fact.episode == 1
                && fact.path == file.path.display().to_string()),
        "surviving republished path P fact must be retained"
    );
    remove_ledger(&h, &copy, true).await;
    tick_followups_at(&h, api::job_loop::unix_now() + 120).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );

    // Deleting P physically and advancing past coverage_due_ms must reactivate.
    std::fs::remove_file(&file.path).unwrap();
    tick_followups_at(&h, api::job_loop::unix_now() + 86400).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[tokio::test]
async fn review_0d_catalog_only() {
    let (h, id, inner, catalog) = setup_open_window_completed(false, true).await;
    cancel_queued_search_jobs(&h, id);
    let now = api::job_loop::unix_now();
    for gap in [10, 60] {
        tick_followups_at(&h, now + gap).await;
    }
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    let notice_key = format!("subscribe.completed:{id}");
    let notice_before = h.state.store().get_setting(&notice_key).unwrap();
    inner.set_status(Some("Returning Series"));
    *inner.series_counts.lock() = (Some(1), Some(3));
    *inner.season_counts.lock() = vec![(1, Some(3))];
    catalog.warm.store(false, Ordering::Release);
    for gap in [86400, 172800] {
        tick_followups_at(&h, now + gap).await;
    }
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
    let identity = jobs::JobIdentity::subscribe_search(id);
    let enabled_defs = h
        .state
        .jobs
        .acquire()
        .unwrap()
        .list_defs()
        .unwrap()
        .into_iter()
        .filter(|d| d.scope == identity.scope && d.kind == identity.kind && d.enabled)
        .count();
    assert_eq!(enabled_defs, 1, "expected exactly one enabled search job");
    assert!(
        h.state
            .store()
            .pending_subscribe_completion(id)
            .unwrap()
            .is_none()
    );
    assert_ne!(notice_before, None);
}

#[tokio::test]
async fn review_0d_catalog_only_temp_unavailable_then_recovers() {
    let (h, id, inner, catalog) = setup_open_window_completed(false, true).await;
    cancel_queued_search_jobs(&h, id);
    let now = api::job_loop::unix_now();
    tick_followups_at(&h, now + 10).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    let policy_before = h.state.store().subscribe_policy_revision(id).unwrap();
    inner.set_status(Some("Returning Series"));
    *inner.series_counts.lock() = (Some(1), Some(3));
    *inner.season_counts.lock() = vec![(1, Some(3))];
    catalog.warm.store(false, Ordering::Release);
    catalog.fail_live.store(true, Ordering::Release);
    tick_followups_at(&h, now + 86400).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert!(
        h.state
            .store()
            .pending_subscribe_coverage_recheck(id)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        h.state.store().subscribe_policy_revision(id).unwrap(),
        policy_before
    );

    catalog.fail_live.store(false, Ordering::Release);
    tick_followups_at(&h, now + 86460).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
    assert!(
        h.state
            .store()
            .pending_subscribe_coverage_recheck(id)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn review_0d_catalog_only_still_ended_stays_completed() {
    let (h, id, _inner, catalog) = setup_open_window_completed(false, true).await;
    cancel_queued_search_jobs(&h, id);
    let now = api::job_loop::unix_now();
    tick_followups_at(&h, now + 10).await;
    catalog.warm.store(false, Ordering::Release);
    let live_before = catalog.live_calls.load(Ordering::Acquire);
    tick_followups_at(&h, now + 86400).await;
    assert!(catalog.live_calls.load(Ordering::Acquire) > live_before);
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert!(
        h.state
            .store()
            .pending_subscribe_coverage_recheck(id)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn review_0d_unregistered_missing() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let now = api::job_loop::unix_now();
    let file = h.state.store().list_file_coverage().unwrap().remove(0).file;
    remove_ledger(&h, &file.path, false).await;
    tick_followups_at(&h, now + 60).await;
    assert_eq!(state_of(&h, id), "completed");
    std::fs::remove_file(&file.path).unwrap();
    for gap in [86400, 172800] {
        tick_followups_at(&h, now + gap).await;
    }
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
    assert!(
        h.state
            .store()
            .load_subscribe_fact_rows(id)
            .unwrap()
            .is_empty(),
        "confirmed missing saved fact row must be removed on reactivation"
    );
}

#[tokio::test]
async fn review_0d_unregistered_unknown_io_keeps_fact_and_completed() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let now = api::job_loop::unix_now();
    let file = h.state.store().list_file_coverage().unwrap().remove(0).file;
    remove_ledger(&h, &file.path, false).await;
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
            &format!("/api/v1/jobs/tick?now={}", now + 86400),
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
    assert_eq!(
        h.state.store().load_subscribe_fact_rows(id).unwrap().len(),
        1
    );
    assert!(
        h.state
            .store()
            .pending_subscribe_coverage_recheck(id)
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn review_0d_reassign_before_tick() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    tick_followups_at(&h, api::job_loop::unix_now() + 1).await;
    let file = s.list_file_coverage().unwrap().remove(0).file;
    remove_ledger(&h, &file.path, false).await;
    let copy = file.path.parent().unwrap().join("S01E01-alt.mkv");
    std::fs::copy(&file.path, &copy).unwrap();
    let b = new_tv_media(&s, &s.get_media(file.media_id).unwrap().unwrap(), "B");
    for (path, media_id) in [(&copy, file.media_id), (&file.path, b)] {
        publish_fixture_file(
            &s,
            &FixtureFile {
                media_id,
                path: path.display().to_string(),
                season: Some(1),
                episode: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
    }
    let other = s
        .list_file_coverage()
        .unwrap()
        .into_iter()
        .find(|r| r.file.media_id == b)
        .unwrap()
        .file;
    s.reassign_files(
        &store::library_write::ReassignFiles {
            files: vec![(other.file_id, other.version.clone())],
            from: b,
            to: file.media_id,
            expected_media_revision: s.media_revision(b).unwrap().unwrap(),
        },
        1000,
    )
    .unwrap();
    assert_eq!(state_of(&h, id), "completed");
    remove_ledger(&h, &file.path, false).await;
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert!(
        s.load_subscribe_fact_rows(id)
            .unwrap()
            .iter()
            .any(|fact| fact.season == 1
                && fact.episode == 1
                && fact.path == file.path.display().to_string()),
        "A must retain saved fact P after reassign B -> A"
    );
    assert!(
        s.list_file_coverage()
            .unwrap()
            .iter()
            .all(|r| r.file.media_id != b),
        "B must have no coverage"
    );
    remove_ledger(&h, &copy, true).await;
    tick_followups_at(&h, api::job_loop::unix_now() + 120).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
}

#[tokio::test]
async fn review_1d_catalog() {
    let (h, id, inner, catalog) = setup_open_window_completed(false, true).await;
    h.set_search_rows(&[]);
    let now = api::job_loop::unix_now();
    for gap in [10, 60] {
        tick_followups_at(&h, now + gap).await;
    }
    let s = h.state.store();
    let file = s
        .list_file_coverage()
        .unwrap()
        .into_iter()
        .find(|r| r.units.iter().any(|u| u.episode == 1))
        .unwrap()
        .file;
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
    inner.set_status(Some("Returning Series"));
    *inner.series_counts.lock() = (Some(1), Some(3));
    *inner.season_counts.lock() = vec![(1, Some(3))];
    catalog.warm.store(false, Ordering::Release);
    for gap in [86400, 172800] {
        tick_followups_at(&h, now + gap).await;
    }
    assert_eq!(state_of(&h, id), "active");
    let rows = s.load_subscribe_fact_rows(id).unwrap();
    remove_ledger(&h, &file.path, false).await;
    inner.set_status(Some("Ended"));
    *inner.series_counts.lock() = (Some(1), Some(2));
    *inner.season_counts.lock() = vec![(1, Some(2))];
    catalog.warm.store(false, Ordering::Release);
    h.scheduled_search(id).await.unwrap();
    assert!(
        !rows.iter().any(|r| r.episode == 1),
        "state={} evidence={rows:?}",
        state_of(&h, id)
    );
    assert_eq!(state_of(&h, id), "active");
}
