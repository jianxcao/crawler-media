use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::json;
use tower::ServiceExt;

use super::super::common::request;
use super::super::fake_catalog::{FakeCatalog, date_in, tv_subscribe};
use super::super::harness::{Harness, TOKEN};
use super::{after_app_failure_fixture, tick_followups_at};

fn block_next_season_link(h: &Harness, id: domain::SubscribeId) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open(h.tmp.path().join("data/app.db")).unwrap();
    conn.execute_batch(&format!(
        "CREATE TRIGGER fail_link BEFORE INSERT ON settings
         WHEN NEW.key='subscribe.next_season_created:{id}'
         BEGIN SELECT RAISE(ABORT,'fail_link'); END"
    ))
    .unwrap();
    conn
}

fn restart_with_catalog(h: &mut Harness, catalog: Arc<FakeCatalog>) {
    h.restart(Arc::new(
        downloader::QbitDownloader::connect(h.qb.config()).unwrap(),
    ));
    h.state = h.state.clone().with_catalog(catalog);
    h.app = api::router(h.state.clone());
}

fn child_of(h: &Harness, parent: domain::SubscribeId) -> domain::Subscribe {
    let others: Vec<_> = h
        .state
        .store()
        .list_all_subscribes()
        .unwrap()
        .into_iter()
        .filter(|s| s.id != parent)
        .collect();
    assert_eq!(others.len(), 1, "expected exactly one S02 successor");
    others.into_iter().next().unwrap()
}

#[tokio::test]
async fn recovery_respects_deleted_successor() {
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    let mut h = Harness::with_catalog(catalog.clone());
    let id = after_app_failure_fixture(&h, false).await;
    let fault = block_next_season_link(&h, id);

    assert!(h.transfer(id).await.is_err());
    let child = child_of(&h, id);
    fault.execute_batch("DROP TRIGGER fail_link").unwrap();
    drop(fault);

    let delete = h
        .app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/api/v1/subscriptions/{}", child.id),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(delete.status(), StatusCode::OK);
    assert!(h.state.store().get_subscribe(child.id).unwrap().is_none());

    restart_with_catalog(&mut h, catalog);
    let t = api::job_loop::unix_now() + 31;
    tick_followups_at(&h, t).await;
    tick_followups_at(&h, t + 30).await;

    let store = h.state.store();
    assert!(store.get_subscribe(child.id).unwrap().is_none());
    assert_eq!(store.list_all_subscribes().unwrap().len(), 1);
    assert!(store.pending_subscribe_completion(id).unwrap().is_none());
    assert!(
        h.state
            .jobs
            .acquire()
            .unwrap()
            .def_for_identity(jobs::JobIdentity::subscribe_search(child.id))
            .unwrap()
            .is_none(),
        "deleted successor must not keep a search job"
    );
}

#[tokio::test]
async fn recovery_preserves_successor_opt_out() {
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    let mut h = Harness::with_catalog(catalog.clone());
    let id = after_app_failure_fixture(&h, false).await;
    let fault = block_next_season_link(&h, id);

    assert!(h.transfer(id).await.is_err());
    let child = child_of(&h, id);
    fault.execute_batch("DROP TRIGGER fail_link").unwrap();
    drop(fault);

    let patch = h
        .app
        .clone()
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/subscriptions/{}", child.id),
            Some(TOKEN),
            json!({ "auto_next_season": false }),
        ))
        .await
        .unwrap();
    assert_eq!(patch.status(), StatusCode::OK);
    let key = format!("subscribe.auto_next_season:{}", child.id);
    assert!(h.state.store().get_setting(&key).unwrap().is_none());

    restart_with_catalog(&mut h, catalog);
    let t = api::job_loop::unix_now() + 31;
    tick_followups_at(&h, t).await;
    tick_followups_at(&h, t + 30).await;

    let store = h.state.store();
    assert!(store.get_setting(&key).unwrap().is_none());
    assert_eq!(store.list_all_subscribes().unwrap().len(), 2);
    assert!(store.pending_subscribe_completion(id).unwrap().is_none());
}

#[tokio::test]
async fn recovery_after_child_commit_initializes_once_and_preserves_coverage_edit() {
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    let mut h = Harness::with_catalog(catalog.clone());
    let id = after_app_failure_fixture(&h, false).await;
    let fault = block_next_season_link(&h, id);

    assert!(h.transfer(id).await.is_err());
    let child = child_of(&h, id);
    let patch = h
        .app
        .clone()
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/subscriptions/{}", child.id),
            Some(TOKEN),
            json!({ "coverage": { "kind": "tv", "season": 2, "episode_from": 1, "episode_to": 3 } }),
        ))
        .await
        .unwrap();
    assert_eq!(patch.status(), StatusCode::OK);
    fault.execute_batch("DROP TRIGGER fail_link").unwrap();
    drop(fault);

    restart_with_catalog(&mut h, catalog);
    let t = api::job_loop::unix_now() + 31;
    tick_followups_at(&h, t).await;
    tick_followups_at(&h, t + 30).await;

    let store = h.state.store();
    assert!(store.pending_subscribe_completion(id).unwrap().is_none());
    let saved = store.get_subscribe(child.id).unwrap().unwrap();
    assert_eq!(
        saved.coverage,
        domain::Coverage::Tv {
            season: 2,
            episode_from: 1,
            episode_to: Some(3),
        }
    );
    assert_eq!(
        store
            .get_setting(&format!("subscribe.auto_next_season:{}", child.id))
            .unwrap()
            .as_deref(),
        Some("1")
    );
    assert_eq!(store.list_all_subscribes().unwrap().len(), 2);
}

#[tokio::test]
async fn recovery_reuses_overlapping_successor_without_changing_its_settings() {
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    let h = Harness::with_catalog(catalog);
    let id = after_app_failure_fixture(&h, false).await;
    let existing = tv_subscribe(
        &h,
        json!({ "kind": "tv", "season": 2, "episode_from": 1, "episode_to": null }),
        json!({ "auto_next_season": false }),
    )
    .await;

    h.transfer(id).await.unwrap();
    let store = h.state.store();
    assert!(store.pending_subscribe_completion(id).unwrap().is_none());
    assert_eq!(store.list_all_subscribes().unwrap().len(), 2);
    assert!(
        store
            .get_setting(&format!("subscribe.auto_next_season:{existing}"))
            .unwrap()
            .is_none(),
        "reused overlapping subscription must keep auto_next_season off"
    );
    assert_eq!(
        store
            .get_setting(&format!("subscribe.next_season_created:{id}"))
            .unwrap()
            .as_deref(),
        Some(existing.to_string().as_str())
    );
}

#[tokio::test]
async fn set_auto_next_season_error_propagates_to_http_caller() {
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    let h = Harness::with_catalog(catalog);
    let id = after_app_failure_fixture(&h, false).await;

    let conn = rusqlite::Connection::open(h.tmp.path().join("data/app.db")).unwrap();
    conn.execute_batch(&format!(
        "CREATE TRIGGER fail_init BEFORE INSERT ON settings
         WHEN NEW.key='subscribe.auto_next_season_init:{id}'
         BEGIN SELECT RAISE(ABORT,'fail_init'); END"
    ))
    .unwrap();

    let patch = h
        .app
        .clone()
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/subscriptions/{id}"),
            Some(TOKEN),
            json!({ "auto_next_season": false }),
        ))
        .await
        .unwrap();
    assert_eq!(patch.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let store = h.state.store();
    assert_eq!(
        store
            .get_setting(&format!("subscribe.auto_next_season:{id}"))
            .unwrap()
            .as_deref(),
        Some("1"),
        "failed opt-out must roll back atomically"
    );
    assert_eq!(
        store
            .get_setting(&format!("subscribe.auto_next_season_init:{id}"))
            .unwrap()
            .as_deref(),
        Some("1")
    );
}
