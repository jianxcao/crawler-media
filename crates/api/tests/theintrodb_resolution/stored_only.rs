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
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while f
        .store
        .get_file_marker(f.row.file.file_id, UnitKey::new(1, 2))
        .unwrap()
        .is_none()
    {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let settled_resp = app
        .oneshot(common::request(
            "GET",
            &cache_url,
            Some("management-secret"),
            serde_json::Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(common::json_data(settled_resp).await["ready"], true);
}
