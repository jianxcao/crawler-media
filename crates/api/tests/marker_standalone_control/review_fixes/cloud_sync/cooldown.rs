//! TDD regression for round-five item 6:
//! TheIntroDB 429 cooldown must start from response arrival time (via injectable PlaybackClock),
//! not from the pre-HTTP timestamp, for both burst (global) and SpecificMedia (per-item) limits.

use super::*;

fn seed_arrival_movies(
    store: &api::Store,
    root: &std::path::Path,
) -> (String, Vec<domain::MediaId>) {
    let movie_root = root.join("movies-429-arrival");
    std::fs::create_dir_all(&movie_root).unwrap();
    let lib = store
        .create_library(
            domain::MediaKind::Movie,
            "Movies 429 Arrival",
            &[movie_root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let mut mids = Vec::new();
    for (idx, tmdb) in ["77701", "77702", "77703"].into_iter().enumerate() {
        let mid = domain::MediaId::new();
        store
            .insert_media(&domain::Media {
                id: mid,
                kind: domain::MediaKind::Movie,
                title: format!("Arrival Movie {idx}"),
                year: Some(2025),
                original_title: None,
                aliases: Vec::new(),
                tmdb_id: Some(tmdb.into()),
                douban_id: None,
                tvdb_id: None,
                bangumi_id: None,
                anilist_id: None,
            })
            .unwrap();
        insert_movie_file(
            store,
            &movie_root,
            mid,
            &format!("Arrival.{idx}.mkv"),
            7_200_000,
        );
        mids.push(mid);
    }
    (lib.id, mids)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_sync_starts_429_cooldown_when_response_arrives() {
    let dir = tempfile::tempdir().unwrap();
    let clock = StepClock::new(1_700_000_000_000);
    let ok_movie = r#"{"type":"movie","season":null,"episode":null,"group_duration_ms":7200000,"intro":[{"start_ms":10000,"end_ms":50000}],"credits":[]}"#;

    let (slow_burst, burst_entered, burst_release) = scripted_gated(
        "429 Too Many Requests",
        &[("Retry-After", "1")],
        r#"{"error":"rate_limited"}"#,
    );
    let (slow_specific, spec_entered, spec_release) = scripted_gated(
        "429 Too Many Requests",
        &[
            ("x-usagelimit-specificmedia-remaining", "0"),
            ("Retry-After", "120"),
        ],
        r#"{"code":"specific_media_usage_limit_exceeded"}"#,
    );
    let server = StubIntroDbServer::start_scripted(vec![
        slow_burst,
        scripted("200 OK", &[], ok_movie),
        slow_specific,
        scripted("200 OK", &[], ok_movie),
        scripted("200 OK", &[], ok_movie),
    ]);
    let state = test_state(dir.path(), ControllableFingerprint::fast())
        .with_chapter_probe(Arc::new(PanicChapterProbe))
        .with_theintrodb_factory(Arc::new(StubIntroDbFactory(server.url.clone())))
        .with_playback_clock(clock.clone());
    state
        .store()
        .save_raw_scrape_settings(r#"{"theintrodb_enabled":true}"#)
        .unwrap();
    let app = api::router(state.clone());
    let (lib_id, mids) = seed_arrival_movies(&state.store(), dir.path());

    let url =
        |mid: domain::MediaId| format!("/api/v1/libraries/{lib_id}/items/{mid}/markers/detect");
    let payload = || json!({ "mode": "theintrodb_only" });

    let app1 = app.clone();
    let url0 = url(mids[0]);
    let req1 = tokio::spawn(async move { post_cloud_sync_raw(&app1, &url0, payload()).await });
    tokio::task::spawn_blocking(move || burst_entered.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("burst 429 request must reach stub");
    clock.advance(2_000);
    burst_release.send(()).unwrap();
    let (st1, ra1, b1) = req1.await.unwrap();
    assert_eq!(
        (st1, ra1.as_deref()),
        (StatusCode::TOO_MANY_REQUESTS, Some("1")),
        "{b1}"
    );

    // Immediately retrying at t=+2000ms must STILL be rate-limited for 1s!
    let (retry_status, retry_header, retry_body) =
        post_cloud_sync_raw(&app, &url(mids[0]), payload()).await;
    assert_eq!(
        (retry_status, retry_header.as_deref()),
        (StatusCode::TOO_MANY_REQUESTS, Some("1")),
        "{retry_body}"
    );
    assert_eq!(
        retry_body["error"]["code"],
        "markers.theintrodb_rate_limited"
    );

    // Advancing 1000ms expires the burst cooldown and consumes the valid marker.
    clock.advance(1_000);
    let (status, _, body) = post_cloud_sync_raw(&app, &url(mids[0]), payload()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["updated_episodes"], 1);

    // 2. SpecificMedia 429 with Retry-After: 120 after a 2000ms slow response starts from arrival.
    let app2 = app.clone();
    let url1 = url(mids[1]);
    let req2 = tokio::spawn(async move { post_cloud_sync_raw(&app2, &url1, payload()).await });
    tokio::task::spawn_blocking(move || spec_entered.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("specific media 429 request must reach stub");
    clock.advance(2_000);
    spec_release.send(()).unwrap();
    let (st_s1, ra_s1, _) = req2.await.unwrap();
    assert_eq!(
        (st_s1, ra_s1.as_deref()),
        (StatusCode::TOO_MANY_REQUESTS, Some("120"))
    );

    // Immediate retry must report full 120s remaining (not 118s), while independent mids[2] succeeds.
    let (st_s2, ra_s2, b_s2) = post_cloud_sync_raw(&app, &url(mids[1]), payload()).await;
    assert_eq!(
        (st_s2, ra_s2.as_deref()),
        (StatusCode::TOO_MANY_REQUESTS, Some("120")),
        "{b_s2}"
    );
    let (st_other, _, b_other) = post_cloud_sync_raw(&app, &url(mids[2]), payload()).await;
    assert_eq!(st_other, StatusCode::OK, "{b_other}");
    assert_eq!(b_other["data"]["updated_episodes"], 1);

    // After 120s, mids[1] succeeds too.
    clock.advance(120_000);
    let (st_s3, _, b_s3) = post_cloud_sync_raw(&app, &url(mids[1]), payload()).await;
    assert_eq!(st_s3, StatusCode::OK, "{b_s3}");
    assert_eq!(b_s3["data"]["updated_episodes"], 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_sync_preserves_upstream_401_and_403_status_during_cooldown() {
    let dir = tempfile::tempdir().unwrap();
    let clock = StepClock::new(1_700_000_000_000);
    let ok_movie = r#"{"type":"movie","season":null,"episode":null,"group_duration_ms":7200000,"intro":[{"start_ms":10000,"end_ms":50000}],"credits":[]}"#;

    let server = StubIntroDbServer::start_scripted(vec![
        scripted("403 Forbidden", &[], r#"{"error":"forbidden"}"#),
        scripted("401 Unauthorized", &[], r#"{"error":"unauthorized"}"#),
        scripted("200 OK", &[], ok_movie),
    ]);
    let state = test_state(dir.path(), ControllableFingerprint::fast())
        .with_chapter_probe(Arc::new(PanicChapterProbe))
        .with_theintrodb_factory(Arc::new(StubIntroDbFactory(server.url.clone())))
        .with_playback_clock(clock.clone());
    state
        .store()
        .save_raw_scrape_settings(r#"{"theintrodb_enabled":true,"theintrodb_api_key":"key-a"}"#)
        .unwrap();
    let app = api::router(state.clone());
    let (lib_id, mids) = seed_arrival_movies(&state.store(), dir.path());
    let url = format!(
        "/api/v1/libraries/{lib_id}/items/{}/markers/detect",
        mids[0]
    );
    let payload = || json!({ "mode": "theintrodb_only" });

    // 1. Upstream 403 -> both immediate and cooldown-cached replies report 403; upstream hit once.
    let (st1, ra1, b1) = post_cloud_sync_raw(&app, &url, payload()).await;
    assert_eq!(st1, StatusCode::BAD_GATEWAY, "{b1}");
    assert_eq!(b1["error"]["code"], "markers.theintrodb_auth_failed");
    assert!(
        b1["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("403"),
        "{b1}"
    );
    assert_eq!(ra1.as_deref(), Some("3600"));
    assert_eq!(server.queue.lock().len(), 2);

    clock.advance(600_000);
    let (st2, ra2, b2) = post_cloud_sync_raw(&app, &url, payload()).await;
    assert_eq!(st2, StatusCode::BAD_GATEWAY, "{b2}");
    assert_eq!(b2["error"]["code"], "markers.theintrodb_auth_failed");
    assert!(
        b2["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("403"),
        "{b2}"
    );
    assert_eq!(ra2.as_deref(), Some("3000"));
    assert_eq!(
        server.queue.lock().len(),
        2,
        "cached 403 must not hit upstream"
    );

    // 2. Expire 403 cooldown -> next hit returns 401 and caches 401 accurately.
    clock.advance(3_000_000);
    let (st3, ra3, b3) = post_cloud_sync_raw(&app, &url, payload()).await;
    assert_eq!(st3, StatusCode::BAD_GATEWAY, "{b3}");
    assert!(
        b3["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("401"),
        "{b3}"
    );
    assert_eq!(ra3.as_deref(), Some("3600"));
    assert_eq!(server.queue.lock().len(), 1);

    clock.advance(1_200_000);
    let (st4, ra4, b4) = post_cloud_sync_raw(&app, &url, payload()).await;
    assert_eq!(st4, StatusCode::BAD_GATEWAY, "{b4}");
    assert!(
        b4["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("401"),
        "{b4}"
    );
    assert_eq!(ra4.as_deref(), Some("2400"));
    assert_eq!(
        server.queue.lock().len(),
        1,
        "cached 401 must not hit upstream"
    );

    // 3. Expire 401 cooldown -> upstream succeeds.
    clock.advance(2_400_000);
    let (st5, _, b5) = post_cloud_sync_raw(&app, &url, payload()).await;
    assert_eq!(st5, StatusCode::OK, "{b5}");
    assert_eq!(b5["data"]["updated_episodes"], 1);
    assert_eq!(server.queue.lock().len(), 0);
}
