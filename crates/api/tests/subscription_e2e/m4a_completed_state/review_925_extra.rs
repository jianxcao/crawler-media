use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

fn new_tv_media(s: &store::Store, template: &domain::Media, title: &str) -> domain::MediaId {
    let mut target = template.clone();
    target.id = domain::MediaId::new();
    target.title = title.into();
    target.aliases.clear();
    target.tmdb_id = None;
    s.insert_media(&target).unwrap();
    target.id
}

#[tokio::test]
async fn review_925_reassign_a_b_a() {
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
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(
        (state_of(&h, a_sub), state_of(&h, b_sub)),
        ("completed".into(), "active".into())
    );
}

#[tokio::test]
async fn review_925_detached_backoff_rebind_rollback_and_stale_ack() {
    let (h, id) = completed_default_fixture().await;
    let s = h.state.store();
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let root_b = tempfile::tempdir().unwrap();
    let lib_b = s
        .create_library(
            domain::MediaKind::Tv,
            "B",
            &[root_b.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let copy_b = root_b.path().join("S01E02.mkv");
    std::fs::write(&copy_b, probed_video(1080, "h264", false)).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: file.media_id,
            path: copy_b.display().to_string(),
            season: Some(1),
            episode: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    let template = s.get_subscribe(id).unwrap().unwrap();
    let sub_id = seed_completed_sub(&s, &template, Some(lib_b.id.parse().unwrap()), 1, 2);
    s.detach_subscribes_from_library(lib_b.id.parse().unwrap())
        .unwrap();
    let initial = s.due_detached_reviews(i64::MAX, 8).unwrap().remove(0);

    // Defer into backoff, then PATCH auto_next_season -> revision advances, ready_at_ms preserved.
    let retry_at = api::job_loop::unix_now().saturating_mul(1_000) + 60_000;
    assert!(
        s.defer_detached_review(sub_id, initial.policy_revision, retry_at)
            .unwrap()
    );
    let r = h
        .app
        .clone()
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/subscriptions/{sub_id}"),
            Some(TOKEN),
            json!({"auto_next_season": true}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    // Stale ACK with old revision must NOT remove refreshed review.
    assert!(
        !s.ack_detached_review(sub_id, initial.policy_revision)
            .unwrap()
    );
    assert!(s.due_detached_reviews(retry_at - 1, 8).unwrap().is_empty());
    let refreshed = s.due_detached_reviews(retry_at, 8).unwrap().remove(0);
    assert!(refreshed.policy_revision > initial.policy_revision);

    // Rollback of an incompatible edit restores the pending detached review and ready_at_ms.
    let mut wash = s.get_subscribe(sub_id).unwrap().unwrap();
    wash.wash_cut = true;
    let edit = s.update_nonoverlapping_subscribe(&wash, None).unwrap();
    assert!(s.due_detached_reviews(i64::MAX, 8).unwrap().is_empty());
    s.rollback_subscribe_edit(&edit).unwrap();
    assert!(s.due_detached_reviews(retry_at - 1, 8).unwrap().is_empty());
    let restored = s.due_detached_reviews(retry_at, 8).unwrap().remove(0);
    assert!(restored.policy_revision > refreshed.policy_revision);

    // Replay after backoff reactivates and clears pending detached review.
    tick_followups_at(&h, retry_at / 1_000 + 1).await;
    assert_eq!(
        (state_of(&h, sub_id), search_def_enabled(&h, sub_id)),
        ("active".into(), Some(true))
    );
    assert!(s.due_detached_reviews(i64::MAX, 8).unwrap().is_empty());
}

#[tokio::test]
async fn review_925_detached_rebind_clears_review() {
    let (h, id) = completed_default_fixture().await;
    let s = h.state.store();
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let root_b = tempfile::tempdir().unwrap();
    let root_c = tempfile::tempdir().unwrap();
    let lib_b = s
        .create_library(
            domain::MediaKind::Tv,
            "B",
            &[root_b.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let lib_c = s
        .create_library(
            domain::MediaKind::Tv,
            "C",
            &[root_c.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let copy_c = root_c.path().join("S01E02.mkv");
    std::fs::write(&copy_c, probed_video(1080, "h264", false)).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: file.media_id,
            path: copy_c.display().to_string(),
            season: Some(1),
            episode: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    let template = s.get_subscribe(id).unwrap().unwrap();
    let sub_id = seed_completed_sub(&s, &template, Some(lib_b.id.parse().unwrap()), 1, 2);
    s.detach_subscribes_from_library(lib_b.id.parse().unwrap())
        .unwrap();
    let old = s.due_detached_reviews(i64::MAX, 8).unwrap().remove(0);

    let mut bound = s.get_subscribe(sub_id).unwrap().unwrap();
    bound.library_id = Some(lib_c.id.parse().unwrap());
    s.update_nonoverlapping_subscribe(&bound, None).unwrap();
    assert!(s.due_detached_reviews(i64::MAX, 8).unwrap().is_empty());
    assert!(!s.ack_detached_review(sub_id, old.policy_revision).unwrap());
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(state_of(&h, sub_id), "completed");
}

#[tokio::test]
async fn review_925_scan_rebind_edge_cases() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let notice_key = format!("subscribe.completed:{id}");
    let notice_before = s.get_setting(&notice_key).unwrap();
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let target = new_tv_media(&s, &s.get_media(file.media_id).unwrap().unwrap(), "Scan B");

    // Unchanged owner creates no review.
    s.rebind_scanned_ledger(file.file_id, file.media_id)
        .unwrap();
    assert!(
        s.due_subscribe_coverage_reviews(i64::MAX, 10, Some(file.file_id))
            .unwrap()
            .is_empty()
    );

    // Review insert failure rolls back ownership move.
    let db = rusqlite::Connection::open(h.tmp.path().join("data/library.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER abort_scan_review BEFORE INSERT ON pending_subscribe_coverage_reviews
         BEGIN SELECT RAISE(ABORT, 'fail scan review'); END;",
    )
    .unwrap();
    assert!(s.rebind_scanned_ledger(file.file_id, target).is_err());
    assert_eq!(
        s.file_coverage_by_id(file.file_id)
            .unwrap()
            .unwrap()
            .file
            .media_id,
        file.media_id
    );
    db.execute_batch("DROP TRIGGER abort_scan_review").unwrap();

    // Alternate copy keeps completed and original notice when one copy is rebound.
    let alt = file.path.parent().unwrap().join("S01E01 alt.mkv");
    std::fs::write(&alt, probed_video(1080, "h264", false)).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: file.media_id,
            path: alt.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    s.rebind_scanned_ledger(file.file_id, target).unwrap();
    assert_eq!(
        s.due_subscribe_coverage_reviews(i64::MAX, 10, Some(file.file_id))
            .unwrap()
            .len(),
        1
    );
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(s.get_setting(&notice_key).unwrap(), notice_before);
    assert!(
        s.due_subscribe_coverage_reviews(i64::MAX, 10, Some(file.file_id))
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn review_925_saved_path_unreadable_missing_and_reassigned() {
    let (mut h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let notice_key = format!("subscribe.completed:{id}");
    let notice_before = s.get_setting(&notice_key).unwrap();
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let copy = file.path.parent().unwrap().join("S01E01 alt.mkv");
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
        .file_coverage_by_path(&copy.to_string_lossy())
        .unwrap()
        .unwrap()
        .file
        .file_id;
    let deny = Arc::new(DynamicDenyStat {
        deny_path: Mutex::new(Some(file.path.clone())),
    });
    h.state = h.state.with_file_stat_read(deny.clone());
    h.app = api::router(h.state.clone());

    // Unreadable saved path behind registered copy must defer, keeping saved fact.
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
        s.due_subscribe_coverage_reviews(i64::MAX, 10, Some(file.file_id))
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        s.load_subscribe_facts(id)
            .unwrap()
            .get(Some(1), Some(1))
            .and_then(|f| f.path.as_deref()),
        Some(file.path.to_string_lossy().as_ref())
    );

    // Once readable again and still present, review ACKs and preserves saved path.
    *deny.deny_path.lock().unwrap() = None;
    tick_followups_at(&h, api::job_loop::unix_now() + 61).await;
    assert!(
        s.due_subscribe_coverage_reviews(i64::MAX, 10, Some(file.file_id))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        s.load_subscribe_facts(id)
            .unwrap()
            .get(Some(1), Some(1))
            .and_then(|f| f.path.as_deref()),
        Some(file.path.to_string_lossy().as_ref())
    );

    // Missing saved path is evicted even when alternate copy wins facts.
    let other_path = file.path.parent().unwrap().join("S01E01 third.mkv");
    std::fs::write(&other_path, probed_video(1080, "h264", false)).unwrap();
    let other_media = new_tv_media(&s, &s.get_media(file.media_id).unwrap().unwrap(), "Other");
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: other_media,
            path: other_path.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    // Delete copy physically while original file stays intact -> stays completed & same notice.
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
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(s.get_setting(&notice_key).unwrap(), notice_before);

    // Register original path to another media and verify saved fact does NOT protect it.
    let reassigned = publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: other_media,
            path: file.path.to_string_lossy().into_owned(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(reassigned.media_id, other_media);
    let snap = s
        .subscribe_library_snapshot(
            &s.get_subscribe(id).unwrap().unwrap(),
            domain::MediaKind::Tv,
        )
        .unwrap();
    let eval = store::resolve_subscribe_facts(&snap)
        .unwrap()
        .evaluate_presence(&|_| store::SubscribePathPresence::Present)
        .unwrap();
    assert!(eval.facts.get(Some(1), Some(1)).is_none());
}

#[tokio::test]
async fn review_925_cleanup_target_and_partial_failure() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let s2_ok = file.path.parent().unwrap().join("S02E01.mkv");
    std::fs::write(&s2_ok, probed_video(1080, "h264", false)).unwrap();
    let bad_dir = file.path.parent().unwrap().join("readonly_s02");
    std::fs::create_dir_all(&bad_dir).unwrap();
    let s2_bad = bad_dir.join("S02E02.mkv");
    std::fs::write(&s2_bad, probed_video(1080, "h264", false)).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: file.media_id,
            path: s2_ok.display().to_string(),
            season: Some(2),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: file.media_id,
            path: s2_bad.display().to_string(),
            season: Some(2),
            episode: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    let s2_bad_id = s
        .file_coverage_by_path(&s2_bad.to_string_lossy())
        .unwrap()
        .unwrap()
        .file
        .file_id;
    let s2_ok_id = s
        .file_coverage_by_path(&s2_ok.to_string_lossy())
        .unwrap()
        .unwrap()
        .file
        .file_id;
    // Make bad_dir read-only so observe_deletion succeeds while unlink fails for s2_bad only.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bad_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    }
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
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&bad_dir, std::fs::Permissions::from_mode(0o755));
    }
    assert_eq!(r.status(), 409);
    assert!(!s2_ok.exists() && s2_bad.exists());
    assert!(s.file_coverage_by_id(s2_ok_id).unwrap().is_none());
    assert!(s.file_coverage_by_id(s2_bad_id).unwrap().is_some());
    assert!(
        s.due_subscribe_coverage_reviews(i64::MAX, 10, Some(s2_ok_id))
            .unwrap()
            .is_empty()
    );
    assert_eq!(state_of(&h, id), "completed");

    // Cleaning the actual target season (season 1) reactivates to active.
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
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

struct ColdCacheCatalog {
    inner: Arc<crate::m4a_completed_state::FakeCatalog>,
    warm: AtomicBool,
    live_calls: AtomicUsize,
}

impl api::catalog::Catalog for ColdCacheCatalog {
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
            self.warm.store(true, Ordering::Release);
        }
        self.inner
            .completion_season_episodes(id, season, cached_only)
    }
    fn season_episodes(&self, id: &str, s: u32) -> Result<Vec<media::SeasonEpisode>, String> {
        self.inner.season_episodes(id, s)
    }
}

#[tokio::test]
async fn review_925_open_window_cache_miss_recovery_and_catalog_change() {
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
    catalog.warm.store(false, Ordering::Release);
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
    assert!(s.pending_subscribe_completion(id).unwrap().is_none());
    assert!(s.pending_subscribe_coverage_recheck(id).unwrap().is_some());
    assert_eq!(state_of(&h, id), "completed");

    // Next followup tick warms cache via completion::recover_due and ACKs both queues.
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert!(s.pending_subscribe_completion(id).unwrap().is_none());
    assert!(s.pending_subscribe_coverage_recheck(id).unwrap().is_none());
    assert!(
        s.due_subscribe_coverage_reviews(i64::MAX, 10, Some(extra.file_id))
            .unwrap()
            .is_empty()
    );
    assert_eq!(state_of(&h, id), "completed");

    // Catalog changes to Returning Series while cache misses -> full recheck reactivates.
    inner.set_status(Some("Returning Series"));
    catalog.warm.store(false, Ordering::Release);
    let extra2_path = file.path.parent().unwrap().join("S01E98.mkv");
    std::fs::write(&extra2_path, &video).unwrap();
    let extra2 = publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: file.media_id,
            path: extra2_path.display().to_string(),
            season: Some(1),
            episode: Some(98),
            ..Default::default()
        },
    )
    .unwrap();
    let r = h
        .app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/api/v1/ledger/{}?delete_file=true", extra2.file_id),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    tick_followups_at(&h, api::job_loop::unix_now() + 120).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[tokio::test]
async fn review_925_open_window_non_one_episode_from() {
    use crate::m4a_completed_state::{E02, FakeCatalog, Harness, date_in, tv_subscribe};
    let yesterday = date_in(-1);
    let catalog = FakeCatalog::with_episodes(&[
        (1, 1, Some(yesterday.clone())),
        (1, 2, Some(yesterday.clone())),
        (1, 3, Some(yesterday)),
    ]);
    *catalog.series_counts.lock() = (Some(1), Some(3));
    *catalog.season_counts.lock() = vec![(1, Some(3))];
    catalog.set_status(Some("Ended"));
    let h = Harness::with_catalog(catalog);
    h.create_site().await;
    let window = json!({ "kind": "tv", "season": 1, "episode_from": 2, "episode_to": null });
    let id = tv_subscribe(&h, window, json!({ "follow_future": false })).await;
    let video = probed_video(1080, "h264", false);
    h.set_search_rows(&[(E02, 2), ("The.Long.Watch.S01E03.1080p.WEB-DL", 3)]);
    h.scheduled_search(id).await.unwrap();
    h.qb.complete(0, E02, &[(&format!("{E02}.mkv"), &video)]);
    h.qb.complete(
        1,
        "The.Long.Watch.S01E03.1080p.WEB-DL",
        &[("The.Long.Watch.S01E03.1080p.WEB-DL.mkv", &video)],
    );
    h.transfer(id).await.unwrap();
    assert_eq!(state_of(&h, id), "completed");

    let s = h.state.store();
    let e02 = s
        .list_file_coverage()
        .unwrap()
        .into_iter()
        .find(|c| c.units.iter().any(|u| u.season == 1 && u.episode == 2))
        .unwrap()
        .file;
    // Below episode_from (S01E01) deleted -> stays completed.
    let e01_path = e02.path.parent().unwrap().join("S01E01.mkv");
    std::fs::write(&e01_path, &video).unwrap();
    let e01 = publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: e02.media_id,
            path: e01_path.display().to_string(),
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
            &format!("/api/v1/ledger/{}?delete_file=true", e01.file_id),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(state_of(&h, id), "completed");

    // In-window S01E02 deleted -> reactivates.
    let r = h
        .app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/api/v1/ledger/{}?delete_file=true", e02.file_id),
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
}

#[path = "review_a285_sub.rs"]
mod review_a285_sub;
