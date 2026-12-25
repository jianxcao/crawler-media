//! Completion and replacement require confirmed coverage of the original Subscribe.

use axum::http::StatusCode;
use serde_json::json;
use tower::ServiceExt;

use super::common::request;
use super::fake_catalog::{FakeCatalog, date_in, tv_subscribe};
use super::harness::*;
use super::m4a_completed_state::{E01, E02, search_def_enabled, state_of};

async fn round35_import_first_two(h: &Harness, id: domain::SubscribeId) {
    let video = probed_video(1080, "h264", false);
    h.set_search_rows(&[(E01, 1), (E02, 2)]);
    h.scheduled_search(id).await.unwrap();
    h.qb.complete(0, E01, &[(&format!("{E01}.mkv"), &video)]);
    h.qb.complete(1, E02, &[(&format!("{E02}.mkv"), &video)]);
    h.transfer(id).await.unwrap();
}

async fn round35_completed_pair(h: &Harness) -> domain::SubscribeId {
    h.create_site().await;
    let id = tv_subscribe(
        h,
        json!({ "kind": "tv", "season": 1, "episode_from": 1, "episode_to": 2 }),
        json!({}),
    )
    .await;
    round35_import_first_two(h, id).await;
    assert_eq!(state_of(h, id), "completed");
    assert_eq!(search_def_enabled(h, id), Some(false));
    id
}

fn round35_second_path(h: &Harness) -> std::path::PathBuf {
    h.library_files()
        .into_iter()
        .find(|path| super::is_video(path) && path.to_string_lossy().contains("E02"))
        .expect("fixture imported E02")
}

#[tokio::test]
async fn round35_catalog_contradiction_does_not_delete_a_subscription() {
    let yesterday = date_in(-1);
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(yesterday.clone())), (1, 2, Some(yesterday))]);
    *catalog.series_counts.lock() = (Some(1), Some(3));
    catalog.set_status(Some("Returning Series"));
    let h = Harness::with_catalog(catalog.clone());
    h.create_site().await;
    let id = tv_subscribe(
        &h,
        json!({ "kind": "tv", "season": 1, "episode_from": 1, "episode_to": null }),
        json!({ "follow_future": false }),
    )
    .await;
    round35_import_first_two(&h, id).await;
    assert_eq!(state_of(&h, id), "active");

    let toggle = h
        .app
        .clone()
        .oneshot(request(
            "PUT",
            "/api/v1/subscriptions/settings",
            Some(TOKEN),
            json!({ "auto_delete_completed": true }),
        ))
        .await
        .unwrap();
    assert_eq!(toggle.status(), StatusCode::OK);

    catalog.set_status(Some("Ended"));
    h.scheduled_search(id).await.unwrap();
    assert!(
        h.state.store().get_subscribe(id).unwrap().is_some(),
        "a catalog that says three episodes but lists only two must not delete the subscription"
    );
    assert_eq!(state_of(&h, id), "active");
    assert_eq!(search_def_enabled(&h, id), Some(true));
    assert_eq!(h.library_files().len(), 2);

    // Both positive season counts are available but disagree with the series total.
    *catalog.series_counts.lock() = (Some(2), Some(5));
    *catalog.season_counts.lock() = vec![(1, Some(2)), (2, Some(2))];
    h.scheduled_search(id).await.unwrap();
    assert_eq!(state_of(&h, id), "active");
    *catalog.series_counts.lock() = (Some(1), Some(3));
    catalog.season_counts.lock().clear();

    // Duplicate episodes cannot hide a gap, even when the raw list has three rows.
    let yesterday = date_in(-1);
    *catalog.episodes.lock() = vec![
        (1, 1, Some(yesterday.clone())),
        (1, 1, Some(yesterday.clone())),
        (1, 3, Some(yesterday.clone())),
    ];
    h.scheduled_search(id).await.unwrap();
    assert_eq!(state_of(&h, id), "active");
    *catalog.episodes.lock() = vec![
        (1, 1, Some(yesterday.clone())),
        (1, 2, Some(yesterday.clone())),
        (1, 3, Some(date_in(3))),
    ];
    h.scheduled_search(id).await.unwrap();
    assert_eq!(state_of(&h, id), "active");

    // Complete catalog evidence is necessary but not sufficient until E03 lands.
    *catalog.episodes.lock() = vec![
        (1, 1, Some(yesterday.clone())),
        (1, 2, Some(yesterday.clone())),
        (1, 3, Some(yesterday)),
    ];
    h.qb.remove_all();
    const E03: &str = "The.Long.Watch.S01E03.1080p.WEB-DL.x264-GRP";
    h.set_search_rows(&[(E03, 3)]);
    h.scheduled_search(id).await.unwrap();
    assert_eq!(state_of(&h, id), "active");
    h.qb.complete(
        0,
        E03,
        &[(&format!("{E03}.mkv"), &probed_video(1080, "h264", false))],
    );
    h.transfer(id).await.unwrap();
    assert!(h.state.store().get_subscribe(id).unwrap().is_none());
    assert_eq!(h.library_files().len(), 3);
}

#[tokio::test]
async fn round35_missing_search_replaces_a_confirmed_lost_episode() {
    let h = Harness::new();
    let id = round35_completed_pair(&h).await;
    std::fs::remove_file(round35_second_path(&h)).unwrap();
    h.qb.remove_all();
    const REPLACEMENT: &str = "The.Long.Watch.S01E02.1080p.WEB-DL.x264-REPACK";
    h.set_search_rows(&[(E01, 11), (REPLACEMENT, 12)]);

    let response = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/subscriptions/{id}/missing-resource-searches"),
            Some(TOKEN),
            json!({}),
        ))
        .await
        .unwrap();
    let status = response.status();
    let result = super::common::json_body(response).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(state_of(&h, id), "active");
    assert_eq!(search_def_enabled(&h, id), Some(true));

    h.scheduled_search(id).await.unwrap();
    let wanted: Vec<_> = h
        .pending(id)
        .into_iter()
        .map(|(_, row)| row.torrent.title)
        .collect();
    assert_eq!(wanted, [REPLACEMENT], "only the confirmed missing episode");
    let repeated = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/subscriptions/{id}/missing-resource-searches"),
            Some(TOKEN),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(
        repeated.status(),
        StatusCode::CONFLICT,
        "E02 is already in flight"
    );
}

struct Round35Inaccessible(std::path::PathBuf);

impl api::file_stat_read::FileStatRead for Round35Inaccessible {
    fn read_nfo(&self, path: &std::path::Path) -> Option<library::NfoMeta> {
        library::read_nfo(path)
    }
    fn metadata(&self, path: &std::path::Path) -> std::io::Result<std::fs::Metadata> {
        if path == self.0 {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        std::fs::metadata(path)
    }
}

#[tokio::test]
async fn round35_missing_search_does_not_treat_an_unreadable_file_as_lost() {
    let h = Harness::new();
    let id = round35_completed_pair(&h).await;
    h.qb.remove_all();
    let blocked_app = api::router(h.state.clone().with_file_stat_read(std::sync::Arc::new(
        Round35Inaccessible(round35_second_path(&h)),
    )));
    let response = blocked_app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/subscriptions/{id}/missing-resource-searches"),
            Some(TOKEN),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(search_def_enabled(&h, id), Some(false));

    let manually_submitted = blocked_app
        .oneshot(request(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            json!({
                "title": "The.Long.Watch.S01E02.1080p.WEB-DL.x264-ALT",
                "download_url": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
                "subscribe_id": id.to_string()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        manually_submitted.status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(
        super::common::json_body(manually_submitted).await["error"]["code"],
        "subscribe.observation_failed",
        "unknown coverage must fail before preparing a non-forced submission",
    );
    assert_eq!(h.qb.add_count(), 2);
}

#[tokio::test]
async fn round35_extras_revives_the_original_subscription() {
    let h = Harness::new();
    let id = round35_completed_pair(&h).await;
    let path = round35_second_path(&h);
    let file = h
        .state
        .store()
        .file_coverage_by_path(&path.to_string_lossy())
        .unwrap()
        .expect("E02 is recorded as main media")
        .file;

    let response = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/reidentify/extras",
            Some(TOKEN),
            json!({ "file_ids": [file.file_id.to_string()] }),
        ))
        .await
        .unwrap();
    let status = response.status();
    let result = super::common::json_body(response).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert!(path.is_file(), "reclassification must not delete the file");
    assert_eq!(h.ledger_paths().len(), 1);
    assert_eq!(state_of(&h, id), "active");
    assert_eq!(search_def_enabled(&h, id), Some(true));
}

#[tokio::test]
async fn round35_reclassification_recovery_survives_restart_without_the_http_followup() {
    recover_committed_reclassification(false).await;
    recover_committed_reclassification(true).await;
}

async fn recover_committed_reclassification(reassign: bool) {
    use store::library_write::{ReassignFiles, WriteScope, demote::FileDemotion};
    let mut h = Harness::new();
    let id = round35_completed_pair(&h).await;
    let path = round35_second_path(&h);
    let file = h
        .state
        .store()
        .file_coverage_by_path(&path.to_string_lossy())
        .unwrap()
        .unwrap()
        .file;
    // Simulate the process stopping after the real Library transaction commits,
    // before the API can process its durable Subscribe follow-up.
    let store = h.state.store();
    if reassign {
        let mut target = store.get_media(file.media_id).unwrap().unwrap();
        target.id = domain::MediaId::new();
        target.title = "Independent TV fixture".to_owned();
        target.aliases.clear();
        target.tmdb_id = None;
        store.insert_media(&target).unwrap();
        assert_eq!(
            store
                .reassign_files(
                    &ReassignFiles {
                        files: vec![(file.file_id, file.version.clone())],
                        from: file.media_id,
                        to: target.id,
                        expected_media_revision: store
                            .media_revision(file.media_id)
                            .unwrap()
                            .unwrap(),
                    },
                    1000
                )
                .unwrap(),
            1
        );
    } else {
        let revision = store
            .library_config_revision(&file.library_id.to_string())
            .unwrap();
        assert_eq!(
            store
                .demote_files_to_unidentified(&[FileDemotion {
                    scope: WriteScope {
                        library_id: file.library_id,
                        config_revision: revision
                    },
                    file,
                }])
                .unwrap(),
            1
        );
    }
    assert_eq!(state_of(&h, id), "completed");
    assert!(path.is_file());
    drop(store);

    let client = std::sync::Arc::new(downloader::QbitDownloader::connect(h.qb.config()).unwrap());
    h.restart(client);
    let review_ids = |now_ms| {
        h.state
            .store()
            .due_subscribe_coverage_reviews(now_ms, 16, None)
            .unwrap()
            .into_iter()
            .map(|review| review.id)
            .collect::<Vec<_>>()
    };
    let original = review_ids(1000);
    assert_eq!(
        original.len(),
        1,
        "reassign={reassign}: review survived restart"
    );

    // Model a temporary conflicting deletion reservation on the fresh state.
    // No deletion runs; the first recovery tick must durably defer this review.
    if reassign {
        let guard = h.state.subscribe_guard(id);
        let _lock = guard.lock();
        h.state.mark_subscribe_deleting(id);
    }
    let mut now = 1;
    tick_coverage_recovery(&h, now, reassign).await;
    if reassign {
        let guard = h.state.subscribe_guard(id);
        let _lock = guard.lock();
        h.state.clear_subscribe_deleting(id);
        assert_eq!(
            state_of(&h, id),
            "completed",
            "the temporary deletion reservation must defer reactivation"
        );
    }

    // A tick can defer work; use its logical clock rather than sleeping.
    // A completed subscription must retain this exact deferred review. An
    // active one may still owe the ACK or the independent Jobs synchronization.
    for _ in 0..5 {
        let status = state_of(&h, id);
        let remaining = review_ids(i64::MAX);
        if status == "active" && remaining.is_empty() && search_def_enabled(&h, id) == Some(true) {
            break;
        }
        assert!(
            matches!(status.as_str(), "completed" | "active"),
            "reassign={reassign} now={now}: unexpected state {status}"
        );
        if status == "completed" || !remaining.is_empty() {
            assert_eq!(
                remaining, original,
                "reassign={reassign} now={now}: deferred review must remain durable"
            );
            assert!(
                review_ids(now * 1000).is_empty(),
                "reassign={reassign} now={now}: retained review did not defer"
            );
        }
        now += 30;
        tick_coverage_recovery(&h, now, reassign).await;
    }
    for pass in ["recovered", "idempotent"] {
        assert_eq!(
            state_of(&h, id),
            "active",
            "reassign={reassign} now={now} {pass}: review must reactivate the subscription"
        );
        assert_eq!(search_def_enabled(&h, id), Some(true));
        assert!(
            review_ids(i64::MAX).is_empty(),
            "reassign={reassign} now={now} {pass}: original review must be acknowledged"
        );
        if pass == "recovered" {
            tick_coverage_recovery(&h, now, reassign).await;
        }
    }
}

async fn tick_coverage_recovery(h: &Harness, now: i64, reassign: bool) {
    let response = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/jobs/tick?now={now}"),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "reassign={reassign} now={now}: recovery tick failed"
    );
}

#[tokio::test]
async fn round35_extras_keeps_completion_when_another_owned_copy_exists() {
    use store::test_support::{FixtureFile, publish_fixture_file};
    let h = Harness::new();
    let id = round35_completed_pair(&h).await;
    let path = round35_second_path(&h);
    let store = h.state.store();
    let file = store
        .file_coverage_by_path(&path.to_string_lossy())
        .unwrap()
        .unwrap()
        .file;
    let other = path.with_file_name("The Long Watch S01E02 - second version.mkv");
    std::fs::copy(&path, &other).unwrap();
    publish_fixture_file(
        &store,
        &FixtureFile {
            media_id: file.media_id,
            path: other.to_string_lossy().into_owned(),
            season: Some(1),
            episode: Some(2),
            ..Default::default()
        },
    )
    .unwrap();

    let response = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/reidentify/extras",
            Some(TOKEN),
            json!({ "file_ids": [file.file_id.to_string()] }),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(search_def_enabled(&h, id), Some(false));
    assert!(other.is_file());
}

#[tokio::test]
async fn round35_open_coverage_does_not_duplicate_an_inflight_season_pack() {
    let h = Harness::new();
    h.create_site().await;
    let id = tv_subscribe(
        &h,
        json!({"kind":"tv","season":1,"episode_from":1,"episode_to":null}),
        json!({"follow_future":true}),
    )
    .await;
    round35_import_first_two(&h, id).await;
    std::fs::remove_file(round35_second_path(&h)).unwrap();
    const PACK: &str = "The.Long.Watch.S01.COMPLETE.1080p.WEB-DL.x264-GRP";
    let release = release::parse(PACK);
    assert_eq!(release.season, Some(1));
    assert!(release.covered_episodes().is_empty());
    h.state
        .store()
        .merge_pending(
            id,
            &[(
                1,
                store::PendingDownload {
                    torrent: domain::Torrent {
                        site_id: domain::SiteId::new(),
                        title: PACK.into(),
                        enclosure: h.enclosure(95),
                        size_bytes: None,
                        seeders: None,
                        free: false,
                        free_2x: false,
                        free_until: None,
                        hr: None,
                        imdb_id: None,
                        id: None,
                        leechers: None,
                        snatched: None,
                        upload_time: None,
                        detail_url: None,
                        category: None,
                        poster_url: None,
                    },
                    release_override: Some(release),
                    downloader_id: None,
                    submitted_at: Some(api::job_loop::unix_now()),
                },
            )],
        )
        .unwrap();
    let response = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/subscriptions/{id}/missing-resource-searches"),
            Some(TOKEN),
            json!({}),
        ))
        .await
        .unwrap();
    let status = response.status();
    let body = super::common::json_body(response).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "subscription.no_missing_resources");

    h.set_search_rows(&[("The.Long.Watch.S01E02.1080p.WEB-DL.x264-ALT", 12)]);
    h.scheduled_search(id).await.unwrap();
    assert_eq!(
        h.qb.add_count(),
        2,
        "no duplicate while the pack is in flight"
    );
}

#[tokio::test]
async fn round35_reclassification_keeps_review_when_a_subscribe_delete_aborts() {
    let h = Harness::new();
    let id = round35_completed_pair(&h).await;
    let path = round35_second_path(&h);
    let file = h
        .state
        .store()
        .file_coverage_by_path(&path.to_string_lossy())
        .unwrap()
        .unwrap()
        .file;
    {
        let guard = h.state.subscribe_guard(id);
        let _lock = guard.lock();
        h.state.mark_subscribe_deleting(id);
    }
    let res = h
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
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        state_of(&h, id),
        "completed",
        "do not restore while deleting"
    );
    assert_eq!(
        h.state
            .store()
            .due_subscribe_coverage_reviews(i64::MAX, 16, None)
            .unwrap()
            .len(),
        1
    );
    {
        let guard = h.state.subscribe_guard(id);
        let _lock = guard.lock();
        h.state.clear_subscribe_deleting(id);
    }
    let now = api::job_loop::unix_now() + 31;
    let tick = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/jobs/tick?now={now}"),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(tick.status(), StatusCode::OK);
    assert_eq!(
        state_of(&h, id),
        "active",
        "deletion aborted; the durable review must still run"
    );
    assert_eq!(search_def_enabled(&h, id), Some(true));
}

#[tokio::test]
async fn round38_reclassification_progresses_past_a_deleting_sibling() {
    let h = Harness::new();
    let id = round35_completed_pair(&h).await;
    let store = h.state.store();
    let mut sibling = store.get_subscribe(id).unwrap().unwrap();
    sibling.id = domain::SubscribeId::new();
    sibling.user_id = domain::UserId::new();
    store.insert_subscribe(&sibling).unwrap();

    // Hold the first candidate so that the old early-return path never reaches the second.
    let candidates = store.list_subscribes_for_media(sibling.media_id).unwrap();
    assert_eq!(candidates.len(), 2);
    let mut unrelated = sibling.clone();
    unrelated.id = domain::SubscribeId::new();
    unrelated.coverage = domain::Coverage::Tv {
        season: 1,
        episode_from: 1,
        episode_to: Some(1),
    };
    store.insert_subscribe(&unrelated).unwrap();

    let blocked = candidates[0].id;
    let ready = candidates[1].id;
    {
        let guard = h.state.subscribe_guard(blocked);
        let _lock = guard.lock();
        h.state.mark_subscribe_deleting(blocked);
    }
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
    assert_eq!(state_of(&h, blocked), "completed");
    assert_eq!(state_of(&h, ready), "active");
    assert_eq!(search_def_enabled(&h, ready), Some(true));
    let deferred = store
        .due_subscribe_coverage_reviews(i64::MAX, 16, None)
        .unwrap();
    assert_eq!(
        deferred.len(),
        1,
        "review must remain durable while the first candidate is blocked"
    );
    assert_eq!(deferred[0].unit, (Some(1), Some(2)));
    assert_eq!(deferred[0].path, path.to_string_lossy());
    assert_eq!(state_of(&h, unrelated.id), "completed");

    {
        let guard = h.state.subscribe_guard(blocked);
        let _lock = guard.lock();
        h.state.clear_subscribe_deleting(blocked);
    }
    let now = api::job_loop::unix_now() + 31;
    tick_coverage_recovery(&h, now, false).await;
    assert_eq!(state_of(&h, blocked), "active");
    assert_eq!(search_def_enabled(&h, blocked), Some(true));
    assert_eq!(state_of(&h, ready), "active");
    assert!(
        store
            .due_subscribe_coverage_reviews(i64::MAX, 16, None)
            .unwrap()
            .is_empty(),
        "review is acknowledged only after the blocked candidate recovers"
    );
    tick_coverage_recovery(&h, now + 1, false).await;
    assert_eq!(state_of(&h, unrelated.id), "completed");
}

#[path = "round38_merge_coverage.rs"]
mod merge_coverage;

#[path = "round39_completion.rs"]
mod round39_completion;
