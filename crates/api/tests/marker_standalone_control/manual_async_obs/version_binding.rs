use axum::http::StatusCode;
use domain::UnitKey;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::{
    ControllableFingerprint, common, put_manual_marker_resp, seed_strm_episode, test_state,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_put_and_delete_reject_stale_file_version_after_source_replace() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let app = api::router(state.clone());
    let (lib_id, media_id, fid, strm_path) = seed_strm_episode(&state.store(), dir.path());

    // 1. GET old version A from the public diagnostics endpoint.
    let get_old = app
        .clone()
        .oneshot(common::request(
            "GET",
            &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1"),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(get_old.status(), StatusCode::OK);
    let old_data = common::json_data(get_old).await;
    let old_fv = old_data["episodes"][0]["file_version"]
        .as_str()
        .expect("GET /markers must expose opaque file_version for each row")
        .to_string();

    // 2. Replace file source to version B via public Store::replace_file_source.
    let new_url = b"https://fixture.invalid/episode-1-v2.mkv\n";
    std::fs::write(&strm_path, new_url).unwrap();
    let old_cov = state.store().file_coverage_by_id(fid).unwrap().unwrap();
    let new_sv = api::fingerprint_job::current_source_version(&strm_path);
    let scope = store::library_write::WriteScope {
        library_id: lib_id.parse().unwrap(),
        config_revision: 0,
    };
    let new_ver = state
        .store()
        .replace_file_source(
            &scope,
            fid,
            &old_cov.file.version,
            &library::SourceObservation {
                source_version: new_sv,
                content_digest: None,
                size_bytes: Some(new_url.len() as u64),
                created_ns: None,
                modified_ns: None,
            },
            1_700_000_000_000,
        )
        .unwrap();
    assert_ne!(new_ver, old_cov.file.version);

    // 3. Stale PUT using version A's file_version MUST return 409 chapters.source_changed!
    let (st_put, b_put) = put_manual_marker_resp(
        &app,
        &lib_id,
        media_id,
        json!({
            "file_id": fid.to_string(),
            "file_version": old_fv,
            "season": 1,
            "episode": 1,
            "intro_start_ms": 1_000,
            "intro_end_ms": 5_000,
            "locked": true
        }),
    )
    .await;
    assert_eq!(st_put, StatusCode::CONFLICT, "stale PUT must 409: {b_put}");
    assert_eq!(b_put["error"]["code"], "chapters.source_changed", "{b_put}");
    assert!(
        state
            .store()
            .get_file_marker(fid, UnitKey::new(1, 1))
            .unwrap()
            .is_none(),
        "stale PUT must NOT write old range onto version B"
    );

    // 4. GET version B -> PUT new marker with version B's file_version succeeds.
    let get_new = app
        .clone()
        .oneshot(common::request(
            "GET",
            &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1"),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    let new_fv = common::json_data(get_new).await["episodes"][0]["file_version"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(new_fv, old_fv);
    let (st_v2, b_v2) = put_manual_marker_resp(
        &app,
        &lib_id,
        media_id,
        json!({
            "file_id": fid.to_string(),
            "file_version": new_fv,
            "season": 1,
            "episode": 1,
            "intro_start_ms": 12_000,
            "intro_end_ms": 42_000,
            "locked": true
        }),
    )
    .await;
    assert_eq!(st_v2, StatusCode::OK, "{b_v2}");

    // 5. Stale DELETE using version A's file_version MUST return 409 and keep version B's marker!
    let enc_old_fv = url::form_urlencoded::byte_serialize(old_fv.as_bytes()).collect::<String>();
    let del_old = app
        .clone()
        .oneshot(common::request(
            "DELETE",
            &format!(
                "/api/v1/libraries/{lib_id}/items/{media_id}/markers?file_id={fid}&season=1&episode=1&file_version={enc_old_fv}"
            ),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(del_old.status(), StatusCode::CONFLICT);
    let b_del_old = common::json_body(del_old).await;
    assert_eq!(
        b_del_old["error"]["code"], "chapters.source_changed",
        "{b_del_old}"
    );
    let kept = state
        .store()
        .get_file_marker(fid, UnitKey::new(1, 1))
        .unwrap()
        .unwrap();
    assert_eq!(
        (kept.intro_start_ms, kept.intro_end_ms),
        (Some(12_000), Some(42_000))
    );

    // 6. Same-version unlock + delete with version B's file_version succeed cleanly.
    let (st_unlock, _) = put_manual_marker_resp(
        &app,
        &lib_id,
        media_id,
        json!({
            "file_id": fid.to_string(),
            "file_version": new_fv,
            "season": 1,
            "episode": 1,
            "intro_start_ms": 12_000,
            "intro_end_ms": 42_000,
            "locked": false
        }),
    )
    .await;
    assert_eq!(st_unlock, StatusCode::OK);
    let enc_new_fv = url::form_urlencoded::byte_serialize(new_fv.as_bytes()).collect::<String>();
    let del_new = app
        .clone()
        .oneshot(common::request(
            "DELETE",
            &format!(
                "/api/v1/libraries/{lib_id}/items/{media_id}/markers?file_id={fid}&season=1&episode=1&file_version={enc_new_fv}"
            ),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(del_new.status(), StatusCode::OK);
    assert!(
        state
            .store()
            .get_file_marker(fid, UnitKey::new(1, 1))
            .unwrap()
            .is_none()
    );
    state.probe.shutdown_workers().await.unwrap();
}

async fn get_markers_data(app: &axum::Router, url: &str) -> Value {
    let resp = app
        .clone()
        .oneshot(common::request(
            "GET",
            url,
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    common::json_data(resp).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn contract_example_tv_and_movie_manual_marker_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let app = api::router(state.clone());

    // 1. TV single-episode roundtrip matching docs/api-contracts/self.md example verbatim.
    let (tv_lib, tv_media, _tv_fid, _) = seed_strm_episode(&state.store(), dir.path());
    let tv_base = format!("/api/v1/libraries/{tv_lib}/items/{tv_media}/markers");
    let tv_get_url = format!("{tv_base}?season=1");
    let row = get_markers_data(&app, &tv_get_url).await["episodes"][0].clone();
    let file_id = row["file_id"].as_str().unwrap().to_string();
    let file_version = row["file_version"].as_str().unwrap().to_string();
    let season = row["season"].as_u64().unwrap();
    let episode = row["episode"].as_u64().unwrap();
    assert!(
        file_version.contains(':'),
        "opaque file_version should exercise URL-reserved encoding: {file_version}"
    );

    // Missing file_version returns 400 on both PUT and DELETE.
    let (st_missing_put, _) = put_manual_marker_resp(
        &app,
        &tv_lib,
        tv_media,
        json!({
            "file_id": file_id,
            "season": season,
            "episode": episode,
            "intro_start_ms": 1_000,
            "intro_end_ms": 5_000,
            "locked": true,
        }),
    )
    .await;
    assert_eq!(st_missing_put, StatusCode::BAD_REQUEST);
    let del_missing = app
        .clone()
        .oneshot(common::request(
            "DELETE",
            &format!("{tv_base}?file_id={file_id}&season={season}&episode={episode}"),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(del_missing.status(), StatusCode::BAD_REQUEST);

    // PUT -> GET confirms interval and lock.
    let (st_put, b_put) = put_manual_marker_resp(
        &app,
        &tv_lib,
        tv_media,
        json!({
            "file_id": file_id,
            "file_version": file_version,
            "season": season,
            "episode": episode,
            "intro_start_ms": 1_000,
            "intro_end_ms": 5_000,
            "locked": true,
        }),
    )
    .await;
    assert_eq!(st_put, StatusCode::OK, "{b_put}");
    let after_put = get_markers_data(&app, &tv_get_url).await;
    assert_eq!(after_put["episodes"][0]["marker"]["intro_start_ms"], 1_000);
    assert_eq!(after_put["episodes"][0]["marker"]["intro_end_ms"], 5_000);
    assert_eq!(after_put["episodes"][0]["marker"]["locked"], true);

    // DELETE using URLSearchParams-equivalent query encoding -> GET confirms null marker.
    let tv_query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("file_id", &file_id)
        .append_pair("file_version", &file_version)
        .append_pair("season", &season.to_string())
        .append_pair("episode", &episode.to_string())
        .finish();
    let del_tv = app
        .clone()
        .oneshot(common::request(
            "DELETE",
            &format!("{tv_base}?{tv_query}"),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(del_tv.status(), StatusCode::OK);
    let after_del = get_markers_data(&app, &tv_get_url).await;
    assert!(after_del["episodes"][0]["marker"].is_null());

    // 2. Movie roundtrip omitting season and episode.
    assert_movie_contract_roundtrip(&state, &app, dir.path()).await;
    state.probe.shutdown_workers().await.unwrap();
}

async fn assert_movie_contract_roundtrip(
    state: &api::ApiState,
    app: &axum::Router,
    dir: &std::path::Path,
) {
    let (mv_lib, mv_media, _mv_fid) =
        super::super::review_fixes::seed_movie_with_duration(&state.store(), dir, 7_200_000);
    let mv_base = format!("/api/v1/libraries/{mv_lib}/items/{mv_media}/markers");
    let mv_row = get_markers_data(app, &mv_base).await["episodes"][0].clone();
    let mv_fid = mv_row["file_id"].as_str().unwrap().to_string();
    let mv_fv = mv_row["file_version"].as_str().unwrap().to_string();
    assert!(mv_row["season"].is_null());
    assert!(mv_row["episode"].is_null());
    assert!(mv_fv.contains(':'));

    let (st_mv_put, b_mv_put) = put_manual_marker_resp(
        app,
        &mv_lib,
        mv_media,
        json!({
            "file_id": mv_fid,
            "file_version": mv_fv,
            "intro_start_ms": 1_000,
            "intro_end_ms": 5_000,
            "locked": true,
        }),
    )
    .await;
    assert_eq!(st_mv_put, StatusCode::OK, "{b_mv_put}");
    let mv_after_put = get_markers_data(app, &mv_base).await;
    assert_eq!(
        mv_after_put["episodes"][0]["marker"]["intro_start_ms"],
        1_000
    );
    assert_eq!(mv_after_put["episodes"][0]["marker"]["intro_end_ms"], 5_000);
    assert_eq!(mv_after_put["episodes"][0]["marker"]["locked"], true);

    let mv_query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("file_id", &mv_fid)
        .append_pair("file_version", &mv_fv)
        .finish();
    let del_mv = app
        .clone()
        .oneshot(common::request(
            "DELETE",
            &format!("{mv_base}?{mv_query}"),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(del_mv.status(), StatusCode::OK);
    let mv_after_del = get_markers_data(app, &mv_base).await;
    assert!(mv_after_del["episodes"][0]["marker"].is_null());
}
