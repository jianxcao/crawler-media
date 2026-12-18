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
    assert_eq!(
        h.state.store().get_setting(&marker).unwrap().as_deref(),
        Some("1")
    );

    *catalog.observe_episodes.lock() =
        Some(Arc::new(|_| Err("catalog temporarily offline".into())));
    h.scheduled_search(id).await.unwrap();
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(
        h.state.store().get_setting(&marker).unwrap().as_deref(),
        Some("1")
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
        Some("1")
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
