use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::http::StatusCode;
use serde_json::json;
use tower::ServiceExt;

use super::super::common::request;
use super::super::fake_catalog::{FakeCatalog, date_in};
use super::super::harness::{Harness, TOKEN};
use super::super::m4a_completed_state::{search_def_enabled, state_of};
use super::{after_app_failure_fixture, tick_followups_at};

#[derive(Clone)]
struct SwitchableNextSeason {
    mode: Arc<AtomicUsize>,
}

impl media::CatalogGet for SwitchableNextSeason {
    fn get(&self, path: &str) -> Result<String, media::TmdbError> {
        if path.starts_with("/tv/100/season/1") {
            return Ok(r#"{"id":1,"name":"Season 1","season_number":1,"episodes":[{"episode_number":1,"air_date":"2020-01-01"}]}"#.into());
        }
        if path.starts_with("/tv/100/season/2") {
            return match self.mode.load(Ordering::SeqCst) {
                0 => Ok(r#"{"id":2,"name":"Season 2","season_number":2,"episodes":[{"episode_number":1,"air_date":"2020-02-01"}]}"#.into()),
                _ => Err(media::TmdbError::OriginTimeout),
            };
        }
        Err(media::TmdbError::NotFound(path.into()))
    }
}

async fn set_auto_delete(h: &Harness, enabled: bool) {
    let response = h
        .app
        .clone()
        .oneshot(request(
            "PUT",
            "/api/v1/subscriptions/settings",
            Some(TOKEN),
            json!({ "auto_delete_completed": enabled }),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

fn build_expired_next_season_harness() -> (tempfile::TempDir, Arc<AtomicUsize>, Harness) {
    let cache = tempfile::tempdir().unwrap();
    let mode = Arc::new(AtomicUsize::new(0));
    let tmdb = media::Tmdb::new_at(
        SwitchableNextSeason { mode: mode.clone() },
        &cache.path().join("catalog.db"),
        1_000_000,
    )
    .unwrap();
    let warmed = tmdb.completion_season_episodes("100", 2, false).unwrap();
    assert_eq!(warmed.unwrap().len(), 1);

    tmdb.set_now(1_000_000 + media::DEFAULT_TTL_SECS + 1);
    mode.store(1, Ordering::SeqCst);
    assert!(
        tmdb.completion_season_episodes("100", 2, false)
            .unwrap()
            .is_none(),
        "expired entry whose refresh times out must not supply decision evidence"
    );
    let h = Harness::with_catalog(api::catalog::TmdbCatalog::new(tmdb));
    (cache, mode, h)
}

#[tokio::test]
async fn expired_next_season_timeout_keeps_completion_pending() {
    let (_cache, mode, h) = build_expired_next_season_harness();
    let id = after_app_failure_fixture(&h, false).await;
    set_auto_delete(&h, true).await;

    let _ = h.transfer(id).await;
    let store = h.state.store();
    assert!(store.get_subscribe(id).unwrap().is_some());
    assert!(store.pending_subscribe_completion(id).unwrap().is_some());
    assert_eq!(store.list_all_subscribes().unwrap().len(), 1);

    mode.store(0, Ordering::SeqCst);
    let t = api::job_loop::unix_now() + 31;
    tick_followups_at(&h, t).await;
    tick_followups_at(&h, t + 30).await;

    assert!(store.get_subscribe(id).unwrap().is_none());
    assert!(store.pending_subscribe_completion(id).unwrap().is_none());
    let others = store.list_all_subscribes().unwrap();
    assert_eq!(others.len(), 1);
    assert!(matches!(
        others[0].coverage,
        domain::Coverage::Tv { season: 2, .. }
    ));
}

#[tokio::test]
async fn expired_next_season_timeout_with_auto_delete_off_keeps_pending() {
    let (_cache, mode, h) = build_expired_next_season_harness();
    let id = after_app_failure_fixture(&h, false).await;

    let _ = h.transfer(id).await;
    let store = h.state.store();
    assert!(store.get_subscribe(id).unwrap().is_some());
    assert!(store.pending_subscribe_completion(id).unwrap().is_some());
    assert!(
        store
            .get_setting(&format!("subscribe.completed:{id}"))
            .unwrap()
            .is_none()
    );
    assert_eq!(store.list_all_subscribes().unwrap().len(), 1);

    mode.store(0, Ordering::SeqCst);
    let t = api::job_loop::unix_now() + 31;
    tick_followups_at(&h, t).await;
    tick_followups_at(&h, t + 30).await;

    assert!(store.pending_subscribe_completion(id).unwrap().is_none());
    let subs = store.list_all_subscribes().unwrap();
    assert_eq!(subs.len(), 2);
    assert!(subs.iter().any(|s| s.id == id));
    assert!(
        subs.iter()
            .any(|s| matches!(s.coverage, domain::Coverage::Tv { season: 2, .. }))
    );
}

#[tokio::test]
async fn missing_file_during_next_lookup_reactivates_parent() {
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    let h = Harness::with_catalog(catalog.clone());
    let id = after_app_failure_fixture(&h, false).await;
    set_auto_delete(&h, true).await;

    let store = h.state.store();
    let backup = h.tmp.path().join("moved-away.mkv");
    *catalog.on_completion.lock() = Some((
        2,
        Box::new(move |_, _| {
            let rows = store.list_file_coverage().unwrap();
            assert_eq!(rows.len(), 1);
            std::fs::rename(&rows[0].file.path, &backup).unwrap();
        }),
    ));

    h.transfer(id).await.unwrap();
    let store = h.state.store();
    assert_eq!(state_of(&h, id), "active");
    assert_eq!(search_def_enabled(&h, id), Some(true));
    assert!(
        store
            .get_setting(&format!("subscribe.completed:{id}"))
            .unwrap()
            .is_none()
    );
    assert!(store.pending_subscribe_completion(id).unwrap().is_none());
    assert_eq!(store.list_all_subscribes().unwrap().len(), 1);
}

struct FailTargetAfterFlag {
    target: parking_lot::Mutex<Option<std::path::PathBuf>>,
    active: Arc<std::sync::atomic::AtomicBool>,
}

impl api::file_stat_read::FileStatRead for FailTargetAfterFlag {
    fn read_nfo(&self, path: &std::path::Path) -> Option<library::NfoMeta> {
        library::read_nfo(path)
    }

    fn metadata(&self, path: &std::path::Path) -> std::io::Result<std::fs::Metadata> {
        if self.active.load(Ordering::SeqCst) && self.target.lock().as_deref() == Some(path) {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        std::fs::metadata(path)
    }
}

#[tokio::test]
async fn indeterminate_file_during_next_lookup_retries_completion() {
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    let mut h = Harness::with_catalog(catalog.clone());
    let active = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stats = Arc::new(FailTargetAfterFlag {
        target: parking_lot::Mutex::new(None),
        active: active.clone(),
    });
    h.state = h.state.clone().with_file_stat_read(stats.clone());
    h.app = api::router(h.state.clone());

    let id = after_app_failure_fixture(&h, false).await;
    set_auto_delete(&h, true).await;

    let store = h.state.store();
    let flag = active.clone();
    let stats_hook = stats.clone();
    *catalog.on_completion.lock() = Some((
        2,
        Box::new(move |_, _| {
            let path = store.list_file_coverage().unwrap()[0].file.path.clone();
            *stats_hook.target.lock() = Some(path);
            flag.store(true, Ordering::SeqCst);
        }),
    ));

    let _ = h.transfer(id).await;
    let store = h.state.store();
    assert_eq!(state_of(&h, id), "completed");
    assert!(store.pending_subscribe_completion(id).unwrap().is_some());
    assert_eq!(store.list_all_subscribes().unwrap().len(), 1);

    active.store(false, Ordering::SeqCst);
    let t = api::job_loop::unix_now() + 31;
    tick_followups_at(&h, t).await;
    assert!(store.get_subscribe(id).unwrap().is_none());
    assert!(store.pending_subscribe_completion(id).unwrap().is_none());
    assert_eq!(store.list_all_subscribes().unwrap().len(), 1);
}

#[tokio::test]
async fn alternate_valid_copy_still_completes_when_one_file_vanishes() {
    use store::test_support::{FixtureFile, publish_fixture_file};
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    let h = Harness::with_catalog(catalog.clone());
    let id = after_app_failure_fixture(&h, false).await;
    set_auto_delete(&h, true).await;
    let fault = super::block_notice(&h, id);
    assert!(h.transfer(id).await.is_err());
    fault.execute_batch("DROP TRIGGER fail_notice").unwrap();
    drop(fault);

    let media_id = h.state.store().get_subscribe(id).unwrap().unwrap().media_id;
    let tv_root = h
        .state
        .store()
        .default_library(domain::MediaKind::Tv)
        .unwrap()
        .unwrap()
        .root_paths[0]
        .clone();
    let alt = tv_root
        .join("The Long Watch")
        .join("Season 01")
        .join("The Long Watch S01E01 - alt.mkv");
    std::fs::create_dir_all(alt.parent().unwrap()).unwrap();
    std::fs::write(
        &alt,
        super::super::harness::probed_video(1080, "h264", false),
    )
    .unwrap();
    publish_fixture_file(
        &h.state.store(),
        &FixtureFile {
            media_id,
            path: alt.to_string_lossy().into_owned(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(h.state.store().list_file_coverage().unwrap().len(), 2);

    let store = h.state.store();
    let alt_path = alt.clone();
    let backup = h.tmp.path().join("removed-first.mkv");
    *catalog.on_completion.lock() = Some((
        2,
        Box::new(move |_, _| {
            let first = store
                .list_file_coverage()
                .unwrap()
                .into_iter()
                .find(|row| row.file.path != alt_path)
                .unwrap();
            std::fs::rename(&first.file.path, &backup).unwrap();
        }),
    ));

    let t = api::job_loop::unix_now() + 31;
    tick_followups_at(&h, t).await;
    let store = h.state.store();
    assert!(store.get_subscribe(id).unwrap().is_none());
    assert!(store.pending_subscribe_completion(id).unwrap().is_none());
    let subs = store.list_all_subscribes().unwrap();
    assert_eq!(subs.len(), 1);
    assert!(matches!(
        subs[0].coverage,
        domain::Coverage::Tv { season: 2, .. }
    ));
    assert!(alt.exists());
}

struct RenameOnceAfterChildExists {
    store: Arc<api::Store>,
    parent_id: domain::SubscribeId,
    backup: std::path::PathBuf,
    done: std::sync::atomic::AtomicBool,
}

impl api::file_stat_read::FileStatRead for RenameOnceAfterChildExists {
    fn read_nfo(&self, path: &std::path::Path) -> Option<library::NfoMeta> {
        library::read_nfo(path)
    }

    fn metadata(&self, path: &std::path::Path) -> std::io::Result<std::fs::Metadata> {
        let has_child = self
            .store
            .list_all_subscribes()
            .is_ok_and(|rows| rows.iter().any(|s| s.id != self.parent_id));
        if has_child && !self.done.swap(true, Ordering::SeqCst) {
            std::fs::rename(path, &self.backup)?;
        }
        std::fs::metadata(path)
    }
}

#[tokio::test]
async fn missing_file_just_before_auto_delete_reactivates_parent_without_deleting_child() {
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(date_in(-30))), (2, 1, Some(date_in(-1)))]);
    let mut h = Harness::with_catalog(catalog);
    let id = after_app_failure_fixture(&h, false).await;
    set_auto_delete(&h, true).await;
    h.state = h
        .state
        .clone()
        .with_file_stat_read(Arc::new(RenameOnceAfterChildExists {
            store: h.state.store(),
            parent_id: id,
            backup: h.tmp.path().join("vanished-before-delete.mkv"),
            done: std::sync::atomic::AtomicBool::new(false),
        }));
    h.app = api::router(h.state.clone());

    h.transfer(id).await.unwrap();
    let store = h.state.store();
    assert_eq!(state_of(&h, id), "active");
    assert_eq!(search_def_enabled(&h, id), Some(true));
    assert!(store.pending_subscribe_completion(id).unwrap().is_none());
    let subs = store.list_all_subscribes().unwrap();
    assert_eq!(subs.len(), 2, "already-committed S02 child must remain");
    assert!(
        subs.iter()
            .any(|s| matches!(s.coverage, domain::Coverage::Tv { season: 2, .. }))
    );
}
