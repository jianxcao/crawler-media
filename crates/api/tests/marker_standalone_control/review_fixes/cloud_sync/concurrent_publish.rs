use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use domain::UnitKey;
use serde_json::json;

use super::super::super::{ControllableFingerprint, test_state};
use super::super::{
    PanicChapterProbe, StubIntroDbFactory, StubIntroDbServer, seed_movie_with_duration,
};
use super::{StepClock, post_cloud_sync, scripted, scripted_gated};

fn put_concurrent_marker(
    store: &api::Store,
    fid: domain::LedgerId,
    source: &str,
    intro: (i64, i64),
    outro: Option<(i64, i64)>,
    locked: bool,
) {
    let row = store.file_coverage_by_id(fid).unwrap().unwrap();
    let obs = store::SourceObservation {
        file_id: fid,
        expected: row.file.version.clone(),
        presence: domain::FilePresence::Present,
    };
    let applied = store
        .put_file_marker_checked(
            &store::StoredFileMarker {
                file_id: fid,
                version: row.file.version,
                unit: UnitKey::WHOLE,
                intro_start_ms: Some(intro.0),
                intro_end_ms: Some(intro.1),
                outro_start_ms: outro.map(|v| v.0),
                outro_end_ms: outro.map(|v| v.1),
                source: source.into(),
                locked,
                updated_at: 0,
            },
            &[obs],
        )
        .unwrap();
    assert!(applied, "concurrent marker write ({source}) must succeed");
}

async fn run_concurrent_publish_case(
    source: &str,
    intro: (i64, i64),
    outro: Option<(i64, i64)>,
    locked: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let clock = StepClock::new(1_700_000_000_000);
    let cloud_body = r#"{"type":"movie","season":null,"episode":null,"group_duration_ms":7200000,"intro":[{"start_ms":1000,"end_ms":90000}],"credits":[{"start_ms":7000000,"end_ms":7190000}]}"#;
    let (gated, entered_rx, release_tx) = scripted_gated("200 OK", &[], cloud_body);
    let server = StubIntroDbServer::start_scripted(vec![gated]);
    let state = test_state(dir.path(), ControllableFingerprint::fast())
        .with_chapter_probe(Arc::new(PanicChapterProbe))
        .with_theintrodb_factory(Arc::new(StubIntroDbFactory(server.url.clone())))
        .with_playback_clock(clock);
    state
        .store()
        .save_raw_scrape_settings(r#"{"theintrodb_enabled":true}"#)
        .unwrap();
    let app = api::router(state.clone());
    let (lib_id, media_id, fid) = seed_movie_with_duration(&state.store(), dir.path(), 7_200_000);
    let url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect");
    let app_c = app.clone();
    let url_c = url.clone();
    let handle = tokio::spawn(async move {
        post_cloud_sync(&app_c, &url_c, json!({ "mode": "theintrodb_only" })).await
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("cloud lookup should reach stub server");

    put_concurrent_marker(&state.store(), fid, source, intro, outro, locked);

    release_tx.send(()).unwrap();
    let (status, body) = handle.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["updated_episodes"], 0,
        "cloud sync must skip when concurrent {source} marker was published during lookup: {body}"
    );
    let stored = state
        .store()
        .get_file_marker(fid, UnitKey::WHOLE)
        .unwrap()
        .expect("concurrently published marker must remain persisted");
    assert_eq!(stored.source, source);
    assert_eq!(stored.locked, locked);
    assert_eq!(stored.intro_start_ms, Some(intro.0));
    assert_eq!(stored.intro_end_ms, Some(intro.1));
    assert_eq!(stored.outro_start_ms, outro.map(|v| v.0));
    assert_eq!(stored.outro_end_ms, outro.map(|v| v.1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cloud_sync_preserves_marker_published_during_lookup() {
    // 1. Concurrent unlocked chapter and fingerprint markers published during lookup are preserved.
    run_concurrent_publish_case(
        "chapter",
        (20_000, 50_000),
        Some((7_050_000, 7_180_000)),
        false,
    )
    .await;
    run_concurrent_publish_case(
        "fingerprint",
        (25_000, 85_000),
        Some((7_010_000, 7_160_000)),
        false,
    )
    .await;
    // 2. Concurrent manual lock published during lookup is preserved.
    run_concurrent_publish_case("manual", (12_000, 42_000), None, true).await;

    // 3. Controls: no marker throughout -> writes cloud; pre-existing cloud marker -> refreshes;
    //    source file replaced during lookup -> 409 chapters.source_changed.
    let dir = tempfile::tempdir().unwrap();
    let clock = StepClock::new(1_700_000_000_000);
    let body_v1 = r#"{"type":"movie","season":null,"episode":null,"group_duration_ms":7200000,"intro":[{"start_ms":5000,"end_ms":45000}],"credits":[]}"#;
    let body_v2 = r#"{"type":"movie","season":null,"episode":null,"group_duration_ms":7200000,"intro":[{"start_ms":8000,"end_ms":55000}],"credits":[]}"#;
    let (gated_replace, entered_rx, release_tx) = scripted_gated("200 OK", &[], body_v2);
    let server = StubIntroDbServer::start_scripted(vec![
        scripted("200 OK", &[], body_v1),
        scripted("200 OK", &[], body_v2),
        gated_replace,
    ]);
    let state = test_state(dir.path(), ControllableFingerprint::fast())
        .with_chapter_probe(Arc::new(PanicChapterProbe))
        .with_theintrodb_factory(Arc::new(StubIntroDbFactory(server.url.clone())))
        .with_playback_clock(clock);
    state
        .store()
        .save_raw_scrape_settings(r#"{"theintrodb_enabled":true}"#)
        .unwrap();
    let app = api::router(state.clone());
    let (lib_id, media_id, fid) = seed_movie_with_duration(&state.store(), dir.path(), 7_200_000);
    let url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect");

    // Control A: no marker throughout -> writes cloud.
    let (st1, b1) = post_cloud_sync(&app, &url, json!({ "mode": "theintrodb_only" })).await;
    assert_eq!(st1, StatusCode::OK, "{b1}");
    assert_eq!(b1["data"]["updated_episodes"], 1);
    let m1 = state
        .store()
        .get_file_marker(fid, UnitKey::WHOLE)
        .unwrap()
        .unwrap();
    assert_eq!(m1.source, "theintrodb");
    assert_eq!(m1.intro_start_ms, Some(5_000));

    // Control B: pre-existing cloud marker unchanged during lookup -> updates to new cloud values.
    let (st2, b2) = post_cloud_sync(&app, &url, json!({ "mode": "theintrodb_only" })).await;
    assert_eq!(st2, StatusCode::OK, "{b2}");
    assert_eq!(b2["data"]["updated_episodes"], 1);
    let m2 = state
        .store()
        .get_file_marker(fid, UnitKey::WHOLE)
        .unwrap()
        .unwrap();
    assert_eq!(m2.source, "theintrodb");
    assert_eq!(m2.intro_start_ms, Some(8_000));

    // Control C: source file replaced during lookup -> 409 chapters.source_changed.
    let app_c = app.clone();
    let url_c = url.clone();
    let handle = tokio::spawn(async move {
        post_cloud_sync(&app_c, &url_c, json!({ "mode": "theintrodb_only" })).await
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let row = state.store().file_coverage_by_id(fid).unwrap().unwrap();
    std::fs::write(&row.file.path, b"replaced-source-content-v2").unwrap();
    release_tx.send(()).unwrap();
    let (st3, b3) = handle.await.unwrap();
    assert_eq!(st3, StatusCode::CONFLICT, "{b3}");
    assert_eq!(b3["error"]["code"], "chapters.source_changed");
}

async fn run_preexisting_local_marker_case(source: &str) {
    let dir = tempfile::tempdir().unwrap();
    let clock = StepClock::new(1_700_000_000_000);
    let cloud_body = r#"{"type":"movie","season":null,"episode":null,"group_duration_ms":7200000,"intro":[{"start_ms":1000,"end_ms":90000}],"credits":[]}"#;
    let server = StubIntroDbServer::start_scripted(vec![scripted("200 OK", &[], cloud_body)]);
    let state = test_state(dir.path(), ControllableFingerprint::fast())
        .with_chapter_probe(Arc::new(PanicChapterProbe))
        .with_theintrodb_factory(Arc::new(StubIntroDbFactory(server.url.clone())))
        .with_playback_clock(clock);
    state
        .store()
        .save_raw_scrape_settings(r#"{"theintrodb_enabled":true}"#)
        .unwrap();
    let app = api::router(state.clone());
    let (lib_id, media_id, fid) = seed_movie_with_duration(&state.store(), dir.path(), 7_200_000);
    put_concurrent_marker(
        &state.store(),
        fid,
        source,
        (20_000, 50_000),
        Some((7_050_000, 7_180_000)),
        false,
    );
    let before = state
        .store()
        .get_file_marker(fid, UnitKey::WHOLE)
        .unwrap()
        .expect("preexisting local marker must exist");
    let url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect");
    let (status, body) = post_cloud_sync(&app, &url, json!({ "mode": "theintrodb_only" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["updated_episodes"], 0,
        "cloud sync must preserve preexisting unlocked {source} marker: {body}"
    );
    let after = state
        .store()
        .get_file_marker(fid, UnitKey::WHOLE)
        .unwrap()
        .expect("preexisting local marker must remain persisted");
    assert_eq!(after.source, source);
    assert!(!after.locked);
    assert_eq!(after.intro_start_ms, Some(20_000));
    assert_eq!(after.intro_end_ms, Some(50_000));
    assert_eq!(after.outro_start_ms, Some(7_050_000));
    assert_eq!(after.outro_end_ms, Some(7_180_000));
    assert_eq!(after.updated_at, before.updated_at);
    assert_eq!(
        server.remaining_responses(),
        1,
        "protected preexisting {source} marker must be skipped before upstream lookup"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round26_cloud_preserves_preexisting_local_marker() {
    run_preexisting_local_marker_case("fingerprint").await;
    run_preexisting_local_marker_case("chapter").await;
}
