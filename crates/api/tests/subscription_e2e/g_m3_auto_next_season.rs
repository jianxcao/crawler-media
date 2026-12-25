//! G-M3: with `auto_next_season`, a completed single-season subscription
//! creates exactly one follow-up subscription for the next catalog season.

use serde_json::json;

use super::fake_catalog::{FakeCatalog, date_in, tv_subscribe};
use super::harness::*;

pub(super) const E01: &str = "The.Long.Watch.S01E01.1080p.WEB-DL.x264-GRP";

#[path = "g_m3_auto_next_season/next_season_tests.rs"]
mod next_season_tests;
#[path = "g_m3_auto_next_season/reactivation_tests.rs"]
mod reactivation_tests;
#[path = "g_m3_auto_next_season/recovery_tests.rs"]
mod recovery_tests;
#[path = "g_m3_auto_next_season/successor_tests.rs"]
mod successor_tests;

async fn run(auto: bool) -> Vec<domain::Subscribe> {
    let rows = vec![(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))];
    let h = Harness::with_catalog(FakeCatalog::with_episodes(&rows));
    h.create_site().await;
    let window = json!({ "kind": "tv", "season": 1, "episode_from": 1, "episode_to": 1 });
    let id = tv_subscribe(&h, window, json!({ "auto_next_season": auto })).await;
    h.set_search_rows(&[(E01, 1)]);
    h.scheduled_search(id).await.unwrap();
    let video = probed_video(1080, "h264", false);
    h.qb.complete(0, E01, &[(&format!("{E01}.mkv"), &video)]);
    h.transfer(id).await.unwrap();
    h.transfer(id).await.unwrap(); // idempotent
    h.state
        .store()
        .list_all_subscribes()
        .unwrap()
        .into_iter()
        .filter(|s| s.id != id)
        .collect()
}

#[tokio::test]
async fn completed_season_creates_next_season_once() {
    let others = run(true).await;
    assert_eq!(others.len(), 1, "exactly one follow-up");
    assert!(matches!(
        others[0].coverage,
        domain::Coverage::Tv {
            season: 2,
            episode_from: 1,
            episode_to: None
        }
    ));
}

#[tokio::test]
async fn auto_next_season_off_by_default() {
    assert!(run(false).await.is_empty());
}

#[tokio::test]
async fn completed_retries_followup_after_app_failure() {
    let rows = vec![(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))];
    let h = Harness::with_catalog(FakeCatalog::with_episodes(&rows));
    h.create_site().await;
    let window = json!({ "kind": "tv", "season": 1, "episode_from": 1, "episode_to": 1 });
    let id = tv_subscribe(&h, window, json!({ "auto_next_season": true })).await;
    h.set_search_rows(&[(E01, 1)]);
    h.scheduled_search(id).await.unwrap();
    let video = probed_video(1080, "h264", false);
    h.qb.complete(0, E01, &[(&format!("{E01}.mkv"), &video)]);
    let conn = rusqlite::Connection::open(h.tmp.path().join("data/app.db")).unwrap();
    conn.execute_batch(&format!(
        "CREATE TRIGGER fail_notice BEFORE INSERT ON settings WHEN NEW.key='subscribe.completed:{id}'
         BEGIN SELECT RAISE(ABORT,'synthetic App failure'); END"
    )).unwrap();
    assert!(h.transfer(id).await.is_err());
    assert_eq!(super::m4a_completed_state::state_of(&h, id), "completed");
    conn.execute_batch("DROP TRIGGER fail_notice").unwrap();
    h.scheduled_search(id).await.unwrap();
    h.transfer(id).await.unwrap();
    h.transfer(id).await.unwrap();
    let others: Vec<_> = h
        .state
        .store()
        .list_all_subscribes()
        .unwrap()
        .into_iter()
        .filter(|sub| sub.id != id)
        .collect();
    assert_eq!(others.len(), 1, "exactly one follow-up on recovery");
    assert!(matches!(
        others[0].coverage,
        domain::Coverage::Tv { season: 2, .. }
    ));
}

#[tokio::test]
async fn retarget_after_completion_cancels_old_side_effects() {
    use axum::http::StatusCode;
    use tower::ServiceExt;
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    catalog.set_status(Some("Returning Series"));
    *catalog.series_counts.lock() = (Some(2), Some(2));
    *catalog.season_counts.lock() = vec![(1, Some(1)), (2, Some(1))];
    let h = Harness::with_catalog(catalog.clone());
    let id = after_app_failure_fixture(&h, true).await;
    let enable = h
        .app
        .clone()
        .oneshot(super::common::request(
            "PUT",
            "/api/v1/subscriptions/settings",
            Some(TOKEN),
            json!({"auto_delete_completed":true}),
        ))
        .await
        .unwrap();
    assert_eq!(enable.status(), StatusCode::OK);
    catalog.set_status(Some("Ended"));
    *catalog.completion_missing_id.lock() = Some("200".into());
    let store = h.state.store();
    *catalog.on_completion.lock() = Some((
        2,
        Box::new(move |target, season| {
            assert_eq!((target, season), ("100", 2));
            let sub = store.get_subscribe(id).unwrap().unwrap();
            assert_eq!(
                sub.tracking_state, "completed",
                "preceding decision is already published"
            );
            super::fake_catalog::retarget_tv_catalog(&store, sub.media_id, "200");
        }),
    ));
    h.transfer(id).await.unwrap();
    let store = h.state.store();
    assert_eq!(super::m4a_completed_state::state_of(&h, id), "active");
    assert_eq!(
        super::m4a_completed_state::search_def_enabled(&h, id),
        Some(true)
    );
    assert!(
        store
            .get_setting(&format!("subscribe.completed:{id}"))
            .unwrap()
            .is_none()
    );
    assert_eq!(store.list_all_subscribes().unwrap().len(), 1);
    assert!(store.pending_subscribe_completion(id).unwrap().is_none());
    assert_eq!(h.library_files().len(), 1);
}

pub(super) async fn after_app_failure_fixture(h: &Harness, open: bool) -> domain::SubscribeId {
    h.create_site().await;
    let end = if open {
        serde_json::Value::Null
    } else {
        json!(1)
    };
    let id = tv_subscribe(
        h,
        json!({"kind":"tv","season":1,"episode_from":1,"episode_to":end}),
        json!({"auto_next_season":true}),
    )
    .await;
    h.set_search_rows(&[(E01, 1)]);
    h.scheduled_search(id).await.unwrap();
    let video = probed_video(1080, "h264", false);
    h.qb.complete(0, E01, &[(&format!("{E01}.mkv"), &video)]);
    id
}

pub(super) fn block_notice(h: &Harness, id: domain::SubscribeId) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open(h.tmp.path().join("data/app.db")).unwrap();
    conn.execute_batch(&format!(
        "CREATE TRIGGER fail_notice BEFORE INSERT ON settings WHEN NEW.key='subscribe.completed:{id}'
         BEGIN SELECT RAISE(ABORT,'synthetic App failure'); END"
    )).unwrap();
    conn
}

pub(super) async fn tick_followups(h: &Harness) {
    tick_followups_at(h, api::job_loop::unix_now() + 31).await;
}

pub(super) async fn tick_followups_at(h: &Harness, now: i64) {
    use tower::ServiceExt;
    let response = h
        .app
        .clone()
        .oneshot(super::common::request(
            "POST",
            &format!("/api/v1/jobs/tick?now={now}"),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
}

#[tokio::test]
async fn completed_recovers_after_restart_before_automatic_cleanup() {
    use std::sync::Arc;
    use tower::ServiceExt;
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    let mut h = Harness::with_catalog(catalog.clone());
    let id = after_app_failure_fixture(&h, false).await;
    let enable = h
        .app
        .clone()
        .oneshot(super::common::request(
            "PUT",
            "/api/v1/subscriptions/settings",
            Some(TOKEN),
            json!({"auto_delete_completed":true}),
        ))
        .await
        .unwrap();
    assert_eq!(enable.status(), axum::http::StatusCode::OK);

    let fault = block_notice(&h, id);
    assert!(h.transfer(id).await.is_err());
    let pending = h
        .state
        .store()
        .pending_subscribe_completion(id)
        .unwrap()
        .unwrap();
    assert_eq!(
        super::m4a_completed_state::search_def_enabled(&h, id),
        Some(false)
    );
    assert_eq!(h.state.store().list_all_subscribes().unwrap().len(), 1);
    fault.execute_batch("DROP TRIGGER fail_notice").unwrap();
    drop(fault);
    h.restart(Arc::new(
        downloader::QbitDownloader::connect(h.qb.config()).unwrap(),
    ));
    h.state = h.state.clone().with_catalog(catalog);
    h.app = api::router(h.state.clone());
    assert_eq!(
        h.state
            .store()
            .pending_subscribe_completion(id)
            .unwrap()
            .unwrap()
            .event_id,
        pending.event_id,
    );
    let t = api::job_loop::unix_now() + 31;
    tick_followups_at(&h, t).await;
    if let Some(after_first) = h.state.store().pending_subscribe_completion(id).unwrap() {
        assert_eq!(after_first.event_id, pending.event_id);
        assert!(
            h.state
                .store()
                .due_subscribe_completions((t + 29) * 1000, 32)
                .unwrap()
                .iter()
                .all(|ev| ev.event_id != pending.event_id),
            "backed-off completion must not be due at t + 29"
        );
        assert!(
            h.state
                .store()
                .due_subscribe_completions((t + 30) * 1000, 32)
                .unwrap()
                .iter()
                .any(|ev| ev.event_id == pending.event_id),
            "backed-off completion must be due at t + 30"
        );
    }
    tick_followups_at(&h, t + 30).await;
    let store = h.state.store();
    assert!(
        store.get_subscribe(id).unwrap().is_none(),
        "completed cleanup did not settle, Subscribe {:?}, pending {:?}, latest rows {:?}, notice {:?}",
        store.get_subscribe(id).unwrap(),
        store.pending_subscribe_completion(id).unwrap(),
        store.list_all_subscribes().unwrap(),
        store
            .get_setting(&format!("subscribe.completed:{id}"))
            .unwrap(),
    );
    assert!(store.pending_subscribe_completion(id).unwrap().is_none());
    let others = store.list_all_subscribes().unwrap();
    assert_eq!(others.len(), 1);
    assert!(matches!(
        others[0].coverage,
        domain::Coverage::Tv { season: 2, .. }
    ));
    assert_eq!(
        h.library_files().len(),
        1,
        "auto-cleanup only removes the Subscribe"
    );
}

#[tokio::test]
async fn completed_pending_followup_is_invalidated_by_user_pause() {
    use tower::ServiceExt;
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    let h = Harness::with_catalog(catalog);
    let id = after_app_failure_fixture(&h, false).await;
    let fault = block_notice(&h, id);
    assert!(h.transfer(id).await.is_err());
    let stale = h
        .state
        .store()
        .pending_subscribe_completion(id)
        .unwrap()
        .unwrap();
    let pause = h
        .app
        .clone()
        .oneshot(super::common::request(
            "PATCH",
            &format!("/api/v1/subscriptions/{id}"),
            Some(TOKEN),
            json!({"tracking_state":"paused"}),
        ))
        .await
        .unwrap();
    assert_eq!(pause.status(), axum::http::StatusCode::OK);
    assert!(
        !h.state
            .store()
            .delete_subscribe_for_completion(&stale, || Ok(()))
            .unwrap()
    );
    assert!(
        h.state.store().subscribe_auto_next_season(id).unwrap(),
        "rejected cleanup must not erase a live Subscribe's settings"
    );
    fault.execute_batch("DROP TRIGGER fail_notice").unwrap();
    tick_followups(&h).await;
    let store = h.state.store();
    assert!(store.pending_subscribe_completion(id).unwrap().is_none());
    assert_eq!(super::m4a_completed_state::state_of(&h, id), "paused");
    assert_eq!(store.list_all_subscribes().unwrap().len(), 1);
}

#[derive(Clone, Copy)]
struct SeasonNotFound;

impl media::CatalogGet for SeasonNotFound {
    fn get(&self, path: &str) -> Result<String, media::TmdbError> {
        if path.starts_with("/tv/100/season/1") {
            return Ok(r#"{"id":1,"name":"one","season_number":1,"episodes":[{"episode_number":1,"air_date":"2020-01-01"}]}"#.into());
        }
        Err(media::TmdbError::NotFound(path.into()))
    }
}

#[tokio::test]
async fn known_absent_next_season_does_not_block_completed_cleanup() {
    use tower::ServiceExt;
    let cache = tempfile::tempdir().unwrap();
    let catalog = api::catalog::TmdbCatalog::new(
        media::Tmdb::new_at(
            SeasonNotFound,
            &cache.path().join("catalog.db"),
            api::job_loop::unix_now(),
        )
        .unwrap(),
    );
    let h = Harness::with_catalog(catalog);
    let id = after_app_failure_fixture(&h, false).await;
    let enable = h
        .app
        .clone()
        .oneshot(super::common::request(
            "PUT",
            "/api/v1/subscriptions/settings",
            Some(TOKEN),
            json!({"auto_delete_completed":true}),
        ))
        .await
        .unwrap();
    assert_eq!(enable.status(), axum::http::StatusCode::OK);
    h.transfer(id).await.unwrap();
    assert!(h.state.store().list_all_subscribes().unwrap().is_empty());
    assert_eq!(h.library_files().len(), 1);
}

#[tokio::test]
async fn completed_pending_followup_survives_compatible_settings_change() {
    use tower::ServiceExt;
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    let h = Harness::with_catalog(catalog);
    let id = after_app_failure_fixture(&h, false).await;
    let fault = block_notice(&h, id);
    assert!(h.transfer(id).await.is_err());
    let store = h.state.store();
    let before = store.pending_subscribe_completion(id).unwrap().unwrap();
    let update = h
        .app
        .clone()
        .oneshot(super::common::request(
            "PATCH",
            &format!("/api/v1/subscriptions/{id}"),
            Some(TOKEN),
            json!({"auto_next_season":false}),
        ))
        .await
        .unwrap();
    assert_eq!(update.status(), axum::http::StatusCode::OK);
    assert_eq!(super::m4a_completed_state::state_of(&h, id), "completed");
    assert!(
        store.pending_subscribe_completion(id).unwrap().is_some(),
        "same coverage still owes the completion event"
    );
    assert!(
        !store
            .delete_subscribe_for_completion(&before, || Ok(()))
            .unwrap(),
        "old policy cannot delete the current Subscribe"
    );
    fault.execute_batch("DROP TRIGGER fail_notice").unwrap();
    tick_followups(&h).await;
    assert_eq!(
        store
            .get_setting(&format!("subscribe.completed:{id}"))
            .unwrap()
            .as_deref(),
        Some(before.event_id.to_string().as_str())
    );
    assert_eq!(
        store.list_all_subscribes().unwrap().len(),
        1,
        "the latest settings disabled creation"
    );
    assert!(store.pending_subscribe_completion(id).unwrap().is_none());
}

#[tokio::test]
async fn overlapping_completion_recovery_ticks_do_not_repeat_a_catalog_lookup() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    let h = Arc::new(Harness::with_catalog(catalog.clone()));
    let id = after_app_failure_fixture(&h, false).await;
    let fault = block_notice(&h, id);
    assert!(h.transfer(id).await.is_err());
    fault.execute_batch("DROP TRIGGER fail_notice").unwrap();
    let (started, started_rx) = tokio::sync::oneshot::channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    let first_lookup = parking_lot::Mutex::new(Some((started, release_rx)));
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    *catalog.observe_episodes.lock() = Some(Arc::new(move |_| {
        observed.fetch_add(1, Ordering::SeqCst);
        let first = first_lookup.lock().take();
        if let Some((started, release_rx)) = first {
            let _ = started.send(());
            release_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
        }
        Ok(())
    }));
    let primary = h.clone();
    let first = tokio::spawn(async move { tick_followups(&primary).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), started_rx)
        .await
        .unwrap()
        .unwrap();
    let second = tokio::time::timeout(std::time::Duration::from_secs(5), tick_followups(&h)).await;
    let before_release = calls.load(Ordering::SeqCst);
    release.send(()).unwrap();
    first.await.unwrap();
    assert!(second.is_ok(), "unrelated Jobs tick must remain available");
    assert_eq!(
        before_release, 1,
        "only the original recovery may read this catalog"
    );
    let store = h.state.store();
    // Ordinary Jobs can legitimately change facts while the first recovery's
    // catalog call is blocked. That pass must defer a stale decision, rather
    // than claim a duplicate lookup or publish with its old evidence.
    for delta in [62, 124, 186] {
        if store.pending_subscribe_completion(id).unwrap().is_none() {
            break;
        }
        tick_followups_at(&h, api::job_loop::unix_now() + delta).await;
    }
    assert!(
        store.pending_subscribe_completion(id).unwrap().is_none(),
        "pending: {:?}, subscriptions: {:?}",
        store.pending_subscribe_completion(id).unwrap(),
        store.list_all_subscribes().unwrap()
    );
    assert_eq!(store.list_all_subscribes().unwrap().len(), 2);
}

#[tokio::test]
async fn completion_does_not_publish_followup_after_instance_loses_writes() {
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    let h = Harness::with_catalog(catalog.clone());
    let id = after_app_failure_fixture(&h, false).await;
    let state = h.state.clone();
    *catalog.on_completion.lock() = Some((
        2,
        Box::new(move |_, _| {
            let store = state.store();
            assert_eq!(
                store.get_subscribe(id).unwrap().unwrap().tracking_state,
                "completed"
            );
            let _ = state.with_instance_writable(false);
        }),
    ));
    let _ = h.transfer(id).await;
    let store = h.state.store();
    assert!(!h.state.instance_writable());
    assert_eq!(
        store.list_all_subscribes().unwrap().len(),
        1,
        "old owner must not create a successor"
    );
    assert!(
        store
            .get_setting(&format!("subscribe.completed:{id}"))
            .unwrap()
            .is_none()
    );
    assert!(store.pending_subscribe_completion(id).unwrap().is_some());
    let _ = h.state.clone().with_instance_writable(true);
    tick_followups(&h).await;
    assert_eq!(store.list_all_subscribes().unwrap().len(), 2);
    assert!(store.pending_subscribe_completion(id).unwrap().is_none());
}
