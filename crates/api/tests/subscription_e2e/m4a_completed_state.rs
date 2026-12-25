//! M4a: a bounded, non-wash subscription whose every unit is in the library
//! becomes `completed` and stops hitting indexers; losing a file revives it.

use axum::http::StatusCode;
use serde_json::json;
use tower::ServiceExt;

use super::common::{json_data, request};
use super::fake_catalog::{FakeCatalog, date_in, tv_subscribe};
use super::harness::*;

pub(super) const E01: &str = "The.Long.Watch.S01E01.1080p.WEB-DL.x264-GRP";
pub(super) const E02: &str = "The.Long.Watch.S01E02.1080p.WEB-DL.x264-GRP";

#[path = "m4a_completed_state/coverage_recovery.rs"]
mod coverage_recovery;
#[path = "m4a_completed_state/coverage_replay.rs"]
mod coverage_replay;

pub(super) fn state_of(h: &Harness, id: domain::SubscribeId) -> String {
    h.state
        .store()
        .get_subscribe(id)
        .unwrap()
        .unwrap()
        .tracking_state
}

pub(super) fn search_def_enabled(h: &Harness, id: domain::SubscribeId) -> Option<bool> {
    h.state
        .jobs
        .acquire()
        .unwrap()
        .def_for_identity(jobs::JobIdentity::subscribe_search(id))
        .unwrap()
        .map(|def| def.enabled)
}

#[tokio::test]
async fn completed_subscription_stops_searching_and_revives_on_loss() {
    let h = Harness::new();
    h.create_site().await;
    let window = json!({ "kind": "tv", "season": 1, "episode_from": 1, "episode_to": 2 });
    let id = tv_subscribe(&h, window, json!({})).await;
    let video = probed_video(1080, "h264", false);
    h.set_search_rows(&[(E01, 1), (E02, 2)]);
    h.scheduled_search(id).await.unwrap();
    h.qb.complete(0, E01, &[(&format!("{E01}.mkv"), &video)]);
    h.qb.complete(1, E02, &[(&format!("{E02}.mkv"), &video)]);
    h.transfer(id).await.unwrap();
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(
        search_def_enabled(&h, id),
        Some(false),
        "completed subscription must disable its scheduled SubscribeSearch JobDef"
    );

    let before = h.search_requests();
    for _ in 0..3 {
        h.scheduled_search(id).await.unwrap();
    }
    assert_eq!(
        h.search_requests(),
        before,
        "no indexer requests once completed"
    );

    let e02 = h
        .library_files()
        .into_iter()
        .find(|p| super::is_video(p) && p.to_string_lossy().contains("E02"))
        .unwrap();
    std::fs::remove_file(&e02).unwrap();
    h.qb.remove_all();
    h.scheduled_search(id).await.unwrap();
    assert_eq!(state_of(&h, id), "active", "revived after losing E02");
    assert_eq!(
        search_def_enabled(&h, id),
        Some(true),
        "revived subscription must re-enable its SubscribeSearch JobDef"
    );
    assert!(h.search_requests() > before, "searches again");
}

#[tokio::test]
async fn open_window_tv_auto_completes_when_tmdb_ended_and_disables_search_job() {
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

    // Editing a completed subscription to widen coverage reactivates it and re-enables search.
    let patch_resp = h
        .app
        .clone()
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/subscriptions/{id}"),
            Some(TOKEN),
            json!({
                "coverage": { "kind": "tv", "season": 1, "episode_from": 1, "episode_to": 3 }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(patch_resp.status(), StatusCode::OK);
    assert_eq!(state_of(&h, id), "active");
    assert_eq!(search_def_enabled(&h, id), Some(true));
}

#[tokio::test]
async fn auto_delete_completed_setting_removes_only_subscription_records() {
    let h = Harness::new();
    h.create_site().await;

    let get_resp = h
        .app
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/subscriptions/settings",
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(get_resp.status(), StatusCode::OK);
    assert_eq!(json_data(get_resp).await["auto_delete_completed"], false);

    let put_resp = h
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
    assert_eq!(put_resp.status(), StatusCode::OK);
    assert_eq!(json_data(put_resp).await["auto_delete_completed"], true);

    let window = json!({ "kind": "tv", "season": 1, "episode_from": 1, "episode_to": 2 });
    let id = tv_subscribe(&h, window, json!({})).await;
    let video = probed_video(1080, "h264", false);
    h.set_search_rows(&[(E01, 1), (E02, 2)]);
    h.scheduled_search(id).await.unwrap();
    h.qb.complete(0, E01, &[(&format!("{E01}.mkv"), &video)]);
    h.qb.complete(1, E02, &[(&format!("{E02}.mkv"), &video)]);
    h.transfer(id).await.unwrap();

    assert!(
        h.state.store().get_subscribe(id).unwrap().is_none(),
        "completed subscription must be auto-deleted when setting is enabled"
    );
    assert_eq!(
        search_def_enabled(&h, id),
        None,
        "auto-deleted subscription must clean up its SubscribeSearch JobDef"
    );
    let videos: Vec<_> = h
        .library_files()
        .into_iter()
        .filter(|p| super::is_video(p))
        .collect();
    assert_eq!(videos.len(), 2, "library video files must remain untouched");
}

#[tokio::test]
async fn cleanup_completed_endpoint_deletes_only_completed_subscriptions_and_keeps_files() {
    let h = Harness::new();
    h.create_site().await;
    let completed_id = tv_subscribe(
        &h,
        json!({ "kind": "tv", "season": 1, "episode_from": 1, "episode_to": 2 }),
        json!({}),
    )
    .await;
    let active_id = tv_subscribe(
        &h,
        json!({ "kind": "tv", "season": 2, "episode_from": 1, "episode_to": 2 }),
        json!({}),
    )
    .await;
    let video = probed_video(1080, "h264", false);
    h.set_search_rows(&[(E01, 1), (E02, 2)]);
    h.scheduled_search(completed_id).await.unwrap();
    h.qb.complete(0, E01, &[(&format!("{E01}.mkv"), &video)]);
    h.qb.complete(1, E02, &[(&format!("{E02}.mkv"), &video)]);
    h.transfer(completed_id).await.unwrap();
    assert_eq!(state_of(&h, completed_id), "completed");
    assert_eq!(state_of(&h, active_id), "active");

    let resp = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/subscriptions/cleanup-completed",
            Some(TOKEN),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let data = json_data(resp).await;
    assert_eq!(data["deleted"], 1);
    assert!(
        h.state
            .store()
            .get_subscribe(completed_id)
            .unwrap()
            .is_none()
    );
    assert!(h.state.store().get_subscribe(active_id).unwrap().is_some());
    assert_eq!(search_def_enabled(&h, completed_id), None);
    let videos: Vec<_> = h
        .library_files()
        .into_iter()
        .filter(|p| super::is_video(p))
        .collect();
    assert_eq!(videos.len(), 2, "cleanup must never touch library files");
}

#[tokio::test]
async fn round34_completion_publishes_notice_from_the_accepted_catalog_observation() {
    use std::sync::Arc;
    let yesterday = date_in(-1);
    let catalog = FakeCatalog::with_episodes(&[
        (1, 1, Some(yesterday.clone())),
        (1, 2, Some(yesterday.clone())),
    ]);
    *catalog.series_counts.lock() = (Some(2), Some(5));
    *catalog.season_counts.lock() = vec![(1, Some(2)), (2, Some(3))];
    catalog.set_status(Some("Returning Series"));
    let h = Harness::with_catalog(catalog.clone());
    h.create_site().await;
    let id = tv_subscribe(
        &h,
        json!({"kind":"tv","season":1,"episode_from":1,"episode_to":null}),
        json!({"follow_future":false}),
    )
    .await;
    let video = probed_video(1080, "h264", false);
    h.set_search_rows(&[(E01, 1), (E02, 2)]);
    h.scheduled_search(id).await.unwrap();
    h.qb.complete(0, E01, &[(&format!("{E01}.mkv"), &video)]);
    h.qb.complete(1, E02, &[(&format!("{E02}.mkv"), &video)]);
    h.transfer(id).await.unwrap();
    assert_eq!(state_of(&h, id), "active");

    catalog.set_status(Some("Ended"));
    let store = h.state.store();
    let store = Arc::downgrade(&store);
    *catalog.observe_episodes.lock() = Some(Arc::new(move |episodes| {
        if store
            .upgrade()
            .unwrap()
            .get_subscribe(id)
            .unwrap()
            .unwrap()
            .tracking_state
            == "completed"
        {
            episodes.push(media::SeasonEpisode {
                episode_number: 3,
                air_date: Some(yesterday.clone()),
            });
        }
        Ok(())
    }));
    h.scheduled_search(id).await.unwrap();
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(search_def_enabled(&h, id), Some(false));
    let marker = format!("subscribe.completed:{id}");
    let token = h
        .state
        .store()
        .get_setting(&marker)
        .unwrap()
        .expect("completion notice token");
    assert!(!token.is_empty());

    *catalog.observe_episodes.lock() =
        Some(Arc::new(|_| Err("catalog temporarily offline".into())));
    h.scheduled_search(id).await.unwrap();
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(
        h.state.store().get_setting(&marker).unwrap().as_deref(),
        Some(token.as_str())
    );

    *catalog.observe_episodes.lock() = None;
    catalog.episodes.lock().push((1, 3, Some(date_in(-1))));
    h.scheduled_search(id).await.unwrap();
    assert_eq!(
        state_of(&h, id),
        "completed",
        "catalog now contradicts its counts"
    );
    assert_eq!(
        h.state.store().get_setting(&marker).unwrap().as_deref(),
        Some(token.as_str())
    );
    *catalog.series_counts.lock() = (Some(2), Some(6));
    *catalog.season_counts.lock() = vec![(1, Some(3)), (2, Some(3))];
    h.scheduled_search(id).await.unwrap();
    assert_eq!(state_of(&h, id), "active");
    assert_eq!(search_def_enabled(&h, id), Some(true));
    assert_eq!(h.state.store().get_setting(&marker).unwrap(), None);
}

#[tokio::test]
async fn manual_search_rejects_completion_proof_stale_between_http_workers() {
    use std::sync::Arc;
    use std::time::Duration;

    let episodes = [(1, 1, Some(date_in(-1))), (1, 2, Some(date_in(-1)))];
    let catalog = FakeCatalog::with_episodes(&episodes);
    *catalog.series_counts.lock() = (Some(1), Some(2));
    *catalog.season_counts.lock() = vec![(1, Some(2))];
    catalog.set_status(Some("Returning Series"));
    let h = Harness::with_catalog(catalog.clone());
    h.create_site().await;
    let id = tv_subscribe(
        &h,
        json!({"kind":"tv","season":1,"episode_from":1,"episode_to":null}),
        json!({"follow_future":false}),
    )
    .await;
    let video = probed_video(1080, "h264", false);
    h.set_search_rows(&[(E01, 1), (E02, 2)]);
    h.scheduled_search(id).await.unwrap();
    h.qb.complete(0, E01, &[(&format!("{E01}.mkv"), &video)]);
    h.qb.complete(1, E02, &[(&format!("{E02}.mkv"), &video)]);
    h.transfer(id).await.unwrap();
    catalog.set_status(Some("Ended"));
    h.scheduled_search(id).await.unwrap();
    assert_eq!(state_of(&h, id), "completed");

    // The old catalog now says episode 3 is wanted but not owned.
    *catalog.series_counts.lock() = (Some(1), Some(3));
    *catalog.season_counts.lock() = vec![(1, Some(3))];
    catalog.episodes.lock().push((1, 3, Some(date_in(-1))));
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let checkpoint = parking_lot::Mutex::new(Some((entered_tx, release_rx)));
    *catalog.observe_episodes.lock() = Some(Arc::new(move |_| {
        if let Some((entered, release)) = checkpoint.lock().take() {
            let _ = entered.send(());
            release
                .recv_timeout(Duration::from_secs(5))
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }));
    let budget = Arc::new(api::blocking_budget::BlockingBudget::new(1));
    let app = api::router(h.state.clone().with_http_work(budget.clone()));
    let path = format!("/api/v1/subscriptions/{id}/search");
    let call = || request("POST", &path, Some(TOKEN), json!(null));
    let inflight = app.clone().oneshot(call());
    tokio::pin!(inflight);
    tokio::select! {
        entered = tokio::time::timeout(Duration::from_secs(5), entered_rx) => {
            entered.expect("manual search must observe the catalog").unwrap();
        }
        response = &mut inflight => panic!("manual search finished before catalog inspection: {:?}", response.unwrap().status()),
    }
    release_tx.send(()).unwrap();
    // Wait for the single worker permit to be returned without polling the
    // HTTP future, so the precheck has completed but the write has not started.
    let permit = budget.reserve(Duration::from_secs(5)).await.unwrap();
    let store = h.state.store();
    let mid = store.get_subscribe(id).unwrap().unwrap().media_id;
    super::fake_catalog::retarget_tv_catalog(&store, mid, "200");
    *catalog.observe_episodes.lock() = None;
    *catalog.series_counts.lock() = (Some(1), Some(2));
    *catalog.season_counts.lock() = vec![(1, Some(2))];
    *catalog.episodes.lock() = episodes.to_vec();
    drop(permit);

    let response = inflight.await.unwrap();
    assert_eq!(
        state_of(&h, id),
        "completed",
        "old TMDB evidence must not reopen search"
    );
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        super::common::json_error(response).await["code"],
        "subscription.changed"
    );
    assert_eq!(search_def_enabled(&h, id), Some(false));
    let current = app.oneshot(call()).await.unwrap();
    assert_eq!(current.status(), StatusCode::CONFLICT);
    assert_eq!(
        super::common::json_error(current).await["code"],
        "subscription.completed"
    );
}

async fn completed_default_fixture() -> (Harness, domain::SubscribeId) {
    let h = Harness::new();
    h.create_site().await;
    let id = tv_subscribe(
        &h,
        json!({"kind":"tv","season":1,"episode_from":1,"episode_to":1}),
        json!({}),
    )
    .await;
    let resp = h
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
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        h.state
            .store()
            .get_subscribe(id)
            .unwrap()
            .unwrap()
            .library_id,
        None
    );
    h.set_search_rows(&[(E01, 1)]);
    h.scheduled_search(id).await.unwrap();
    let video = probed_video(1080, "h264", false);
    h.qb.complete(0, E01, &[(&format!("{E01}.mkv"), &video)]);
    h.transfer(id).await.unwrap();
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(search_def_enabled(&h, id), Some(false));
    assert!(
        h.state
            .store()
            .pending_subscribe_completion(id)
            .unwrap()
            .is_none()
    );
    (h, id)
}

async fn set_default_via_http(h: &Harness, library_id: &str) {
    let resp = h
        .app
        .clone()
        .oneshot(request(
            "PUT",
            &format!("/api/v1/libraries/{library_id}/default"),
            Some(TOKEN),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn default_switch_rechecks_completed() {
    let (h, id) = completed_default_fixture().await;
    let root = tempfile::tempdir().unwrap();
    let store = h.state.store();
    let other = store
        .create_library(
            domain::MediaKind::Tv,
            "empty",
            &[root.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    set_default_via_http(&h, &other.id).await;
    assert_eq!(
        store
            .default_library(domain::MediaKind::Tv)
            .unwrap()
            .unwrap()
            .id,
        other.id
    );
    super::g_m3_auto_next_season::tick_followups_at(&h, api::job_loop::unix_now() + 86400).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

fn seed_completed_sub(
    store: &store::Store,
    template: &domain::Subscribe,
    library_id: Option<domain::LibraryId>,
    season: u32,
    episode: u32,
) -> domain::SubscribeId {
    let mut sub = template.clone();
    sub.id = domain::SubscribeId::new();
    sub.library_id = library_id;
    sub.coverage = domain::Coverage::Tv {
        season,
        episode_from: episode,
        episode_to: Some(episode),
    };
    sub.tracking_state = "completed".into();
    let op = store.begin_subscribe_creation(&sub).unwrap();
    store.retain_subscribe_creation(&op).unwrap();
    store
        .commit_subscribe_creation(&op, &sub, false, false)
        .unwrap();
    store.finalize_subscribe_creation(&op).unwrap();
    sub.id
}

#[tokio::test]
async fn default_switch_restart_and_retarget() {
    use store::test_support::{FixtureFile, publish_fixture_file};
    let (mut h, id) = completed_default_fixture().await;
    let store = h.state.store();
    let template = store.get_subscribe(id).unwrap().unwrap();
    let lib_a = store
        .default_library(domain::MediaKind::Tv)
        .unwrap()
        .unwrap();
    let media_id = template.media_id;
    let video = probed_video(1080, "h264", false);
    let write_copy = |root: &std::path::Path, name: &str, season: u32, ep: u32| {
        let p = root.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, &video).unwrap();
        publish_fixture_file(
            &store,
            &FixtureFile {
                media_id,
                path: p.display().to_string(),
                season: Some(season),
                episode: Some(ep),
                ..Default::default()
            },
        )
        .unwrap();
    };
    // Explicit binding to A.
    let explicit_id = seed_completed_sub(&store, &template, Some(lib_a.id.parse().unwrap()), 2, 1);
    write_copy(&lib_a.root_paths[0], "The Long Watch S02E01.mkv", 2, 1);
    // Completed movie subscription.
    let movie_id = h.create_movie_subscribe(json!({"library_id":null})).await;
    h.seed_owned_movie(movie_id, 1080, "h264", 10);
    let mut mv = store.get_subscribe(movie_id).unwrap().unwrap();
    mv.tracking_state = "completed".into();
    store.update_subscribe(&mv).unwrap();
    // TV library B with a copy for `covered_id`.
    let root_b = tempfile::tempdir().unwrap();
    let lib_b = store
        .create_library(
            domain::MediaKind::Tv,
            "second",
            &[root_b.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let covered_id = seed_completed_sub(&store, &template, None, 3, 1);
    write_copy(&lib_b.root_paths[0], "The Long Watch S03E01.mkv", 3, 1);
    // >64 completed default TV subscriptions to exercise batching.
    let paged_ids: Vec<_> = (10..80)
        .map(|ep| seed_completed_sub(&store, &template, None, 1, ep))
        .collect();
    // Reconcile initial job defs (completed -> disabled; 73 rows exceed the 64-row sync batch).
    let t0 = api::job_loop::unix_now();
    super::g_m3_auto_next_season::tick_followups_at(&h, t0).await;
    super::g_m3_auto_next_season::tick_followups_at(&h, t0 + 1).await;
    assert_eq!(search_def_enabled(&h, explicit_id), Some(false));
    assert_eq!(search_def_enabled(&h, movie_id), Some(false));
    assert_eq!(search_def_enabled(&h, covered_id), Some(false));

    // Switch A -> B -> restart -> tick across 2 batches.
    set_default_via_http(&h, &lib_b.id).await;
    h.restart(std::sync::Arc::new(
        downloader::QbitDownloader::connect(h.qb.config()).unwrap(),
    ));
    super::g_m3_auto_next_season::tick_followups_at(&h, api::job_loop::unix_now() + 10).await;
    super::g_m3_auto_next_season::tick_followups_at(&h, api::job_loop::unix_now() + 20).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
    for pid in &paged_ids {
        assert_eq!(state_of(&h, *pid), "active", "paged {pid}");
    }
    for stay_id in [explicit_id, movie_id, covered_id] {
        assert_eq!(
            (state_of(&h, stay_id), search_def_enabled(&h, stay_id)),
            ("completed".into(), Some(false))
        );
    }
    // Switch B -> A: `covered_id` (only in B) must reactivate; explicit & movie stay completed.
    set_default_via_http(&h, &lib_a.id).await;
    super::g_m3_auto_next_season::tick_followups_at(&h, api::job_loop::unix_now() + 30).await;
    super::g_m3_auto_next_season::tick_followups_at(&h, api::job_loop::unix_now() + 40).await;
    assert_eq!(
        (state_of(&h, covered_id), search_def_enabled(&h, covered_id)),
        ("active".into(), Some(true))
    );
    for stay_id in [explicit_id, movie_id] {
        assert_eq!(
            (state_of(&h, stay_id), search_def_enabled(&h, stay_id)),
            ("completed".into(), Some(false))
        );
    }
}

#[tokio::test]
async fn failed_delete_recovers_completed() {
    let (mut h, id) = completed_default_fixture().await;
    let db = rusqlite::Connection::open(h.tmp.path().join("data/subscribe.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_delete BEFORE DELETE ON subscribes
         BEGIN SELECT RAISE(ABORT,'failure deleting'); END",
    )
    .unwrap();
    let resp = h
        .app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/api/v1/subscriptions/{id}?delete_library_files=true"),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(h.library_files().is_empty(), "{:?}", h.library_files());
    db.execute_batch("DROP TRIGGER fail_delete").unwrap();
    drop(db);
    h.restart(std::sync::Arc::new(
        downloader::QbitDownloader::connect(h.qb.config()).unwrap(),
    ));
    super::g_m3_auto_next_season::tick_followups_at(&h, api::job_loop::unix_now() + 86400).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[tokio::test]
async fn delete_with_files_success_and_alternate_copy_cases() {
    use store::test_support::{FixtureFile, publish_fixture_file};
    // 1. Successful delete with files: subscription gone, repeated tick never resurrects.
    let (h, id) = completed_default_fixture().await;
    let resp = h
        .app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/api/v1/subscriptions/{id}?delete_library_files=true"),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(h.library_files().is_empty());
    super::g_m3_auto_next_season::tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    super::g_m3_auto_next_season::tick_followups_at(&h, api::job_loop::unix_now() + 120).await;
    assert!(h.state.store().get_subscribe(id).unwrap().is_none());

    // 2. Alternate copy still present in same library: failed delete stays completed.
    let (h, id) = completed_default_fixture().await;
    let store = h.state.store();
    let media_id = store.get_subscribe(id).unwrap().unwrap().media_id;
    let lib = store
        .default_library(domain::MediaKind::Tv)
        .unwrap()
        .unwrap();
    let alt = lib.root_paths[0].join("The Long Watch S01E01 - alt.mkv");
    std::fs::create_dir_all(alt.parent().unwrap()).unwrap();
    std::fs::write(&alt, probed_video(1080, "h264", false)).unwrap();
    publish_fixture_file(
        &store,
        &FixtureFile {
            media_id,
            path: alt.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    // Delete only the first file via pending_file_deletions transaction, leaving alt copy.
    let first_file = h.library_files().into_iter().find(|p| p != &alt).unwrap();
    let first_path = first_file.display().to_string();
    store
        .enqueue_file_deletion_observed(&first_path, "test", None)
        .unwrap();
    let entry = store
        .due_file_deletion(&first_path, api::job_loop::unix_now() + 60)
        .unwrap()
        .unwrap();
    std::fs::remove_file(&first_file).unwrap();
    store.complete_file_deletion(&entry).unwrap();
    super::g_m3_auto_next_season::tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
}
