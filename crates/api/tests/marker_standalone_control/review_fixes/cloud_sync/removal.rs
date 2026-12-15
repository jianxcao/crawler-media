use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round29_cloud_removal_stops_after_no_match() {
    check_removal(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round29_cloud_removal_stops_after_match() {
    check_removal(true).await;
}

async fn check_removal(returns_marker: bool) {
    let dir = tempfile::tempdir().unwrap();
    let (first, entered, release) = if returns_marker {
        scripted_gated(
            "200 OK",
            &[],
            r#"{"type":"tv","season":1,"episode":1,"group_duration_ms":1500000,"intro":[{"start_ms":10000,"end_ms":40000}],"credits":[]}"#,
        )
    } else {
        scripted_gated("404 Not Found", &[], r#"{"code":"no_submissions"}"#)
    };
    let server = StubIntroDbServer::start_scripted(vec![
        first,
        scripted(
            "503 Service Unavailable",
            &[],
            r#"{"error":"must not query second episode"}"#,
        ),
    ]);
    let state = test_state(dir.path(), ControllableFingerprint::fast())
        .with_chapter_probe(Arc::new(PanicChapterProbe))
        .with_theintrodb_factory(Arc::new(StubIntroDbFactory(server.url.clone())));
    let store = state.store();
    store
        .save_raw_scrape_settings(r#"{"theintrodb_enabled":true}"#)
        .unwrap();
    let app = api::router(state);
    let (library, media, ids, _) = seed_tv_library_and_episodes(&store, dir.path(), &[1, 2], false);
    for &file in &ids {
        publish_duration(&store, file, 1_500_000);
    }
    let spare = dir.path().join("spare-tv");
    std::fs::create_dir_all(&spare).unwrap();
    store
        .create_library(
            domain::MediaKind::Tv,
            "Other Library",
            &[spare.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();

    let sync = tokio::spawn({
        let app = app.clone();
        let url = format!("/api/v1/libraries/{library}/items/{media}/markers/detect");
        async move { post_cloud_sync(&app, &url, json!({"season":1,"mode":"theintrodb_only"})).await }
    });
    tokio::task::spawn_blocking(move || entered.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("first lookup did not reach the stub");
    let response = app
        .oneshot(common::request(
            "DELETE",
            &format!("/api/v1/libraries/{library}"),
            Some("management-secret"),
            serde_json::Value::Null,
        ))
        .await
        .unwrap();
    let delete_status = response.status();
    let receipt = common::json_body(response).await;
    release.send(()).unwrap();
    assert_eq!(delete_status, StatusCode::ACCEPTED, "{receipt}");
    let (status, body) = tokio::time::timeout(Duration::from_secs(5), sync)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "library.protected");
    assert_eq!(
        server.remaining_responses(),
        1,
        "deleted library initiated the next lookup"
    );
    let operation = receipt["data"]["operation_id"].as_str().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if store
                .library_removal_status(operation)
                .unwrap()
                .unwrap()
                .state
                == "succeeded"
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("removal did not finish after the lookup drained");
}
