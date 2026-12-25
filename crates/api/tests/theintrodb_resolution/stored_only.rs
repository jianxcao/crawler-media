use std::sync::atomic::Ordering;

use axum::http::StatusCode;
use tower::ServiceExt;

use super::*;

#[tokio::test]
async fn round27_stored_only_chapters_reads_persisted_state_without_republishing_cloud_marker() {
    let server = Server::new(200, RESPONSE, false);
    let mut f = fixture(Some(2_700_000));
    enable_cloud(&mut f, &server);

    // Seed an ordinary physical chapter cache so we verify physical chapters are preserved.
    let physical = vec![marker::ChapterMarker {
        start_ms: 900_000,
        end_ms: 1_500_000,
        title: Some("Act II".into()),
        marker_type: None,
        synthetic: false,
    }];
    f.store
        .put_cached_chapters(&f.row.file.file_id.to_string(), &physical)
        .unwrap();

    // Seed a locked manual marker and delete it via the public HTTP DELETE endpoint.
    let manual = store::StoredFileMarker {
        file_id: f.row.file.file_id,
        version: f.row.file.version.clone(),
        unit: UnitKey::new(1, 2),
        intro_start_ms: Some(10_000),
        intro_end_ms: Some(60_000),
        outro_start_ms: None,
        outro_end_ms: None,
        source: "manual".into(),
        locked: true,
        updated_at: 1_000,
    };
    let obs = store::SourceObservation {
        file_id: f.row.file.file_id,
        expected: f.row.file.version.clone(),
        presence: domain::FilePresence::Present,
    };
    assert!(f.store.put_file_marker_checked(&manual, &[obs]).unwrap());

    let app = api::router(f.state.clone());
    let lib_id = f.row.file.library_id.to_string();
    let media_id = f.media.id;
    let fid = f.row.file.file_id;

    // Fetch opaque file_version from GET /markers and delete the manual marker.
    let diag_resp = app
        .clone()
        .oneshot(common::request(
            "GET",
            &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1"),
            Some("management-secret"),
            serde_json::Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(diag_resp.status(), StatusCode::OK);
    let diag = common::json_data(diag_resp).await;
    let fv = diag["episodes"][0]["file_version"]
        .as_str()
        .unwrap()
        .to_string();
    let del_resp = app
        .clone()
        .oneshot(common::request(
            "DELETE",
            &format!(
                "/api/v1/libraries/{lib_id}/items/{media_id}/markers?file_id={fid}&file_version={fv}&season=1&episode=2"
            ),
            Some("management-secret"),
            serde_json::Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);
    assert!(
        f.store
            .get_file_marker(fid, UnitKey::new(1, 2))
            .unwrap()
            .is_none()
    );

    // 1) stored_only=true GET must preserve physical chapters, omit synthetic intro/outro,
    //    never call TheIntroDB, and leave stored marker as None.
    let stored_resp = app
        .clone()
        .oneshot(common::request(
            "GET",
            &format!(
                "/api/v1/libraries/{lib_id}/items/{media_id}/chapters?file_id={fid}&season=1&episode=2&stored_only=true"
            ),
            Some("management-secret"),
            serde_json::Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(stored_resp.status(), StatusCode::OK);
    let stored_chapters = common::json_data(stored_resp).await;
    let list = stored_chapters.as_array().unwrap();
    assert_eq!(
        list.len(),
        1,
        "expected only physical chapter, got: {list:?}"
    );
    assert_eq!(list[0]["title"], "Act II");
    assert_eq!(
        server.requests.load(Ordering::SeqCst),
        0,
        "stored_only=true must not query TheIntroDB"
    );
    assert!(
        f.store
            .get_file_marker(fid, UnitKey::new(1, 2))
            .unwrap()
            .is_none(),
        "stored_only=true must not republish a cloud marker"
    );

    // 2) Control: ordinary GET (without stored_only) still resolves TheIntroDB and publishes marker.
    let normal_resp = app
        .clone()
        .oneshot(common::request(
            "GET",
            &format!(
                "/api/v1/libraries/{lib_id}/items/{media_id}/chapters?file_id={fid}&season=1&episode=2"
            ),
            Some("management-secret"),
            serde_json::Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(normal_resp.status(), StatusCode::OK);
    let normal_chapters = common::json_data(normal_resp).await;
    let normal_list = normal_chapters.as_array().unwrap();
    assert!(
        normal_list.iter().any(|c| c["title"] == "片头"),
        "ordinary GET should still resolve cloud intro: {normal_list:?}"
    );
    assert!(
        f.store
            .get_file_marker(fid, UnitKey::new(1, 2))
            .unwrap()
            .is_some_and(|m| m.source == "theintrodb")
    );
    assert!(server.requests.load(Ordering::SeqCst) >= 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn episode_with_embedded_chapters_keeps_cached_chapters_unready_while_cloud_lookup_inflight()
{
    use std::sync::atomic::AtomicBool;

    let mut f = fixture(Some(2_700_000));
    let release = Arc::new(AtomicBool::new(false));
    let released = release.clone();
    let server = Server::with_action(200, RESPONSE, false, move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !released.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });
    enable_cloud(&mut f, &server);
    f.store
        .put_cached_chapters(
            &f.row.file.file_id.to_string(),
            &[library::ChapterMarker {
                start_ms: 0,
                end_ms: 600_000,
                title: Some("Part 1".into()),
                marker_type: None,
                synthetic: false,
            }],
        )
        .unwrap();

    let app = api::router(f.state.clone());
    let req = common::request(
        "POST",
        "/api/v1/playback/sessions",
        Some("management-secret"),
        serde_json::json!({ "media_item_id": f.media.id, "file_id": f.row.file.file_id, "season_number": 1, "episode_number": 2 }),
    );
    let session_resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(session_resp.status(), StatusCode::OK);
    let session_json = common::json_data(session_resp).await;
    assert_eq!(session_json["chapters_pending"], true);
    let play_session_id = session_json["play_session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let cache_url =
        format!("/api/v1/playback/chapters?play_session_id={play_session_id}&device_id=web-player");
    let poll_resp = app
        .clone()
        .oneshot(common::request(
            "GET",
            &cache_url,
            Some("management-secret"),
            serde_json::Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(poll_resp.status(), StatusCode::OK);
    assert_eq!(
        common::json_data(poll_resp).await["ready"],
        false,
        "cached-chapters must stay unready while TheIntroDB lookup is in flight"
    );

    release.store(true, Ordering::SeqCst);
    let settled = poll_ready(&app, &session_json).await;
    assert!(
        settled["chapters"]
            .as_array()
            .unwrap()
            .iter()
            .any(|chapter| chapter["title"] == "片头")
    );
}

const MARKER_START_MS: i64 = 10_000;

struct FailingEmbeddedChapters;

impl api::marker_resolver::ChapterProbe for FailingEmbeddedChapters {
    fn probe(&self, _: &std::path::Path) -> Option<Vec<marker::Chapter>> {
        None
    }
}

fn playback_fixture() -> Fixture {
    fixture_with_source(Some(2_700_000), "mkv", Arc::new(FailingEmbeddedChapters))
}

async fn call(
    app: &axum::Router,
    method: &str,
    path: &str,
    body: serde_json::Value,
) -> axum::response::Response {
    app.clone()
        .oneshot(common::request(
            method,
            path,
            Some("management-secret"),
            body,
        ))
        .await
        .unwrap()
}

async fn save_manual_intro(app: &axum::Router, f: &Fixture) {
    let path = format!(
        "/api/v1/libraries/{}/items/{}/markers",
        f.row.file.library_id, f.media.id
    );
    let diagnostic = call(
        app,
        "GET",
        &format!("{path}?season=1"),
        serde_json::Value::Null,
    )
    .await;
    assert_eq!(diagnostic.status(), StatusCode::OK);
    let diagnostic = common::json_data(diagnostic).await;
    let response = call(
        app,
        "PUT",
        &path,
        serde_json::json!({
            "file_id": f.row.file.file_id,
            "file_version": diagnostic["episodes"][0]["file_version"],
            "season": 1,
            "episode": 2,
            "locked": true,
            "intro_start_ms": MARKER_START_MS,
            "intro_end_ms": 60_000,
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK, "{:?}", response);
}

async fn grant_session(app: &axum::Router, f: &Fixture) -> serde_json::Value {
    grant_for_device(app, f, "web-player").await
}

async fn grant_for_device(app: &axum::Router, f: &Fixture, device: &str) -> serde_json::Value {
    let grant = call(
        app,
        "POST",
        "/api/v1/playback/sessions",
        serde_json::json!({
            "media_item_id": f.media.id, "file_id": f.row.file.file_id,
            "season_number": 1, "episode_number": 2, "device_id": device
        }),
    )
    .await;
    assert_eq!(grant.status(), StatusCode::OK);
    common::json_data(grant).await
}

fn poll_path(grant: &serde_json::Value) -> String {
    poll_path_for_device(grant, "web-player")
}

fn poll_path_for_device(grant: &serde_json::Value, device: &str) -> String {
    format!(
        "/api/v1/playback/chapters?play_session_id={}&device_id={device}",
        grant["play_session_id"].as_str().unwrap()
    )
}

async fn poll_session(app: &axum::Router, grant: &serde_json::Value) -> serde_json::Value {
    let response = call(app, "GET", &poll_path(grant), serde_json::Value::Null).await;
    assert_eq!(response.status(), StatusCode::OK);
    common::json_data(response).await
}

async fn poll_ready(app: &axum::Router, grant: &serde_json::Value) -> serde_json::Value {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let poll = poll_session(app, grant).await;
        if poll["ready"] == true {
            return poll;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the settled playback chapters were never ready: {poll}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

fn assert_manual_intro(chapters: &serde_json::Value) {
    assert!(
        chapters.as_array().unwrap().iter().any(|chapter| {
            chapter["title"] == "片头" && chapter["start_ms"] == MARKER_START_MS
        }),
        "expected current manual intro in {chapters}"
    );
}

#[tokio::test]
async fn playback_keeps_manual_marker_without_physical_cache() {
    let f = playback_fixture();
    let app = api::router(f.state.clone());
    save_manual_intro(&app, &f).await;
    let details = call(
        &app,
        "GET",
        &format!(
            "/api/v1/libraries/{}/items/{}/chapters?file_id={}&season=1&episode=2&stored_only=true",
            f.row.file.library_id, f.media.id, f.row.file.file_id
        ),
        serde_json::Value::Null,
    )
    .await;
    assert_eq!(details.status(), StatusCode::OK);
    assert_manual_intro(&common::json_data(details).await);

    let grant = grant_session(&app, &f).await;
    assert_eq!(grant["chapters_pending"], true);
    assert_manual_intro(&grant["chapters"]);
    let poll = poll_ready(&app, &grant).await;
    assert_manual_intro(&poll["chapters"]);
    assert!(
        f.store
            .get_cached_chapters(&f.row.file.file_id.to_string())
            .unwrap()
            .is_none(),
        "failed physical probes must not publish a known-empty cache"
    );
}

#[tokio::test]
async fn playback_gets_manual_marker_saved_during_polling() {
    let f = playback_fixture();
    let app = api::router(f.state.clone());
    let grant = grant_session(&app, &f).await;
    assert_eq!(grant["chapters_pending"], true);
    assert_eq!(grant["chapters"], serde_json::json!([]));
    assert_eq!(poll_session(&app, &grant).await["ready"], false);

    save_manual_intro(&app, &f).await;
    assert_manual_intro(&poll_ready(&app, &grant).await["chapters"]);
}

#[tokio::test]
async fn playback_keeps_ready_semantics_for_known_empty_and_physical_chapter_caches() {
    let source_chapters = [
        marker::ChapterMarker {
            start_ms: 0,
            end_ms: 450_000,
            title: Some("Part 1".into()),
            marker_type: None,
            synthetic: false,
        },
        marker::ChapterMarker {
            start_ms: 450_000,
            end_ms: 900_000,
            title: Some("Part 2".into()),
            marker_type: None,
            synthetic: false,
        },
    ];
    for physical_cache in [&[][..], &source_chapters[..]] {
        let f = playback_fixture();
        f.store
            .put_cached_chapters(&f.row.file.file_id.to_string(), physical_cache)
            .unwrap();
        let app = api::router(f.state.clone());
        save_manual_intro(&app, &f).await;
        let grant = grant_session(&app, &f).await;
        let poll = poll_session(&app, &grant).await;
        assert_eq!(grant["chapters_pending"], false);
        assert_eq!(poll["ready"], true);
        assert_eq!(grant["chapters"], poll["chapters"]);
        assert_manual_intro(&poll["chapters"]);
        for physical in physical_cache {
            assert!(poll["chapters"].as_array().unwrap().iter().any(|chapter| {
                chapter["title"].as_str() == physical.title.as_deref()
                    && chapter["start_ms"] == physical.start_ms
            }));
        }
    }
}

#[tokio::test]
async fn playback_projection_is_not_reused_after_source_replacement() {
    let f = playback_fixture();
    let app = api::router(f.state.clone());
    save_manual_intro(&app, &f).await;
    let grant = grant_session(&app, &f).await;

    let file = &f.row.file;
    let scope = store::library_write::WriteScope {
        library_id: file.library_id,
        config_revision: f
            .store
            .library_config_revision(&file.library_id.to_string())
            .unwrap(),
    };
    let observed = library::SourceObservation {
        source_version: "replacement-source".into(),
        size_bytes: Some(1),
        modified_ns: Some(1),
        created_ns: None,
        content_digest: None,
    };
    f.store
        .replace_file_source(&scope, file.file_id, &file.version, &observed, 5_000)
        .unwrap();

    let old = call(&app, "GET", &poll_path(&grant), serde_json::Value::Null).await;
    assert_eq!(old.status(), StatusCode::NOT_FOUND);
    let fresh = grant_session(&app, &f).await;
    assert_eq!(fresh["chapters"], serde_json::json!([]));
}

#[tokio::test]
async fn playback_projection_stops_on_device_revocation() {
    let f = playback_fixture();
    let app = api::router(f.state.clone());
    save_manual_intro(&app, &f).await;

    // A device needs its own ordinary credential to support revocation. Keep
    // the management token separate so the final request reaches the handler.
    let user = f.store.admin_user_id().unwrap();
    let device = "fixture-tv";
    let device_token = "fixture-device-token";
    f.store.set_user_token(user, device_token).unwrap();
    f.store
        .bind_playback_credential(user, device, device_token)
        .unwrap();
    let grant = grant_for_device(&app, &f, device).await;
    let poll_url = poll_path_for_device(&grant, device);
    let visible = call(&app, "GET", &poll_url, serde_json::Value::Null).await;
    assert_eq!(visible.status(), StatusCode::OK);
    assert_manual_intro(&common::json_data(visible).await["chapters"]);
    let revoke = call(
        &app,
        "DELETE",
        &format!("/api/v1/playback/devices/{device}?user_id={user}"),
        serde_json::Value::Null,
    )
    .await;
    assert_eq!(revoke.status(), StatusCode::OK);
    assert!(f.store.is_device_revoked(user, device).unwrap());
    let closed = call(&app, "GET", &poll_url, serde_json::Value::Null).await;
    assert_eq!(closed.status(), StatusCode::NOT_FOUND);
}

#[derive(Default)]
struct RetryableProbe {
    started: std::sync::atomic::AtomicBool,
    release: std::sync::atomic::AtomicBool,
}

impl api::marker_resolver::ChapterProbe for RetryableProbe {
    fn probe(&self, _: &std::path::Path) -> Option<Vec<marker::Chapter>> {
        if !self.started.swap(true, Ordering::SeqCst) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while !self.release.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            return None;
        }
        Some(vec![
            marker::Chapter {
                start_ms: 0,
                end_ms: 450_000,
                title: Some("Part 1".into()),
            },
            marker::Chapter {
                start_ms: 450_000,
                end_ms: 900_000,
                title: Some("Part 2".into()),
            },
        ])
    }
}

#[tokio::test]
async fn playback_keeps_manual_chapters_while_physical_probe_runs_and_can_retry() {
    let probe = Arc::new(RetryableProbe::default());
    let f = fixture_with_source(Some(2_700_000), "mkv", probe.clone());
    let app = api::router(f.state.clone());
    save_manual_intro(&app, &f).await;
    let grant = grant_session(&app, &f).await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while !probe.started.load(Ordering::SeqCst) {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let poll = poll_session(&app, &grant).await;
    probe.release.store(true, Ordering::SeqCst);
    assert_eq!(poll["ready"], false);
    assert_manual_intro(&poll["chapters"]);
    assert_manual_intro(&poll_ready(&app, &grant).await["chapters"]);

    let retry = grant_session(&app, &f).await;
    let settled = poll_ready(&app, &retry).await;
    assert_manual_intro(&settled["chapters"]);
    assert!(
        settled["chapters"]
            .as_array()
            .unwrap()
            .iter()
            .any(|chapter| { chapter["title"] == "Part 2" && chapter["start_ms"] == 450_000 })
    );
}

#[tokio::test]
async fn playback_does_not_settle_a_poll_snapshot_pinned_before_cloud_publication() {
    use std::sync::{atomic::AtomicBool, mpsc};
    use std::time::{Duration, Instant};

    let mut f = std::thread::spawn(|| fixture(Some(2_700_000)))
        .join()
        .unwrap();
    let release_cloud = Arc::new(AtomicBool::new(false));
    let cloud_gate = release_cloud.clone();
    let server = Server::with_action(200, RESPONSE, false, move || {
        let limit = Instant::now() + Duration::from_secs(3);
        while !cloud_gate.load(Ordering::SeqCst) && Instant::now() < limit {
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    enable_cloud(&mut f, &server);
    f.store
        .put_cached_chapters(&f.row.file.file_id.to_string(), &[])
        .unwrap();
    let app = api::router(f.state.clone());
    let grant = grant_session(&app, &f).await;
    assert_eq!(grant["chapters_pending"], true);
    let cloud_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while server.requests.load(Ordering::SeqCst) == 0 {
        assert!(tokio::time::Instant::now() < cloud_deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // The first App stage authenticates. The second is the in-handler user
    // visibility/revocation read (after Library binding, coverage, and Media
    // already established a WAL snapshot). Park just that in-handler stage.
    let pool = f.state.store().reader_pool(store::Db::App);
    let app_stages = std::sync::atomic::AtomicUsize::new(0);
    let (pinned_tx, pinned_rx) = tokio::sync::oneshot::channel();
    let pinned_tx = Mutex::new(Some(pinned_tx));
    let (resume_tx, resume_rx) = mpsc::channel();
    let resume_rx = Mutex::new(resume_rx);
    pool.set_query_progress_observer(Some(Arc::new(move || {
        if app_stages.fetch_add(1, Ordering::SeqCst) != 1 {
            return;
        }
        let pinned = pinned_tx.lock().take();
        if let Some(pinned) = pinned {
            let _ = pinned.send(());
            let _ = resume_rx.lock().recv_timeout(Duration::from_secs(4));
        }
    })));
    let old_app = app.clone();
    let old_grant = grant.clone();
    let old_poll = tokio::spawn(async move { poll_session(&old_app, &old_grant).await });
    tokio::time::timeout(Duration::from_secs(2), pinned_rx)
        .await
        .unwrap()
        .unwrap();
    pool.set_query_progress_observer(None);
    release_cloud.store(true, Ordering::SeqCst);
    let fresh = poll_ready(&app, &grant).await;
    assert!(
        fresh["chapters"]
            .as_array()
            .unwrap()
            .iter()
            .any(|chapter| chapter["title"] == "片头"),
        "a fresh read proves the worker published and the cloud flight ended"
    );
    resume_tx.send(()).unwrap();
    let old = old_poll.await.unwrap();
    assert_eq!(old["chapters"], serde_json::json!([]));
    assert_eq!(
        old["ready"], false,
        "the old snapshot must not stop the client permanently polling: {old}"
    );
}
