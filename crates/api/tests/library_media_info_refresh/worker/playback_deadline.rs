use super::*;
use std::path::Path;
use std::time::Duration;

#[test]
fn playback_wait_exits_when_library_readers_are_exhausted() {
    let fixture = Fixture::new();
    let file = fixture.file(1);
    let ledger_id = file.file_id.to_string();

    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert!(fixture.state.probe.try_start_workers());
        let pool = fixture.state.store().reader_pool(store::Db::Library);
        let held: Vec<_> = std::iter::from_fn(|| pool.try_checkout().ok()).collect();
        assert!(!held.is_empty());
        assert_eq!(pool.available(), 0);

        let wait = fixture.state.probe.wait_for_playback_metadata(
            &ledger_id,
            &file.path,
            Duration::from_millis(100),
        );
        let outcome = tokio::time::timeout(Duration::from_millis(750), wait).await;
        drop(held);
        fixture.state.probe.shutdown_workers().await.unwrap();

        assert!(!outcome.expect("the metadata read exceeded the playback wait budget"));
    });
}

struct HoldReadersAfterSnapshot {
    pool: Arc<store::ReaderPool>,
    held: Mutex<Option<Vec<store::ReaderLease>>>,
}

impl api::file_stat_read::FileStatRead for HoldReadersAfterSnapshot {
    fn read_nfo(&self, path: &Path) -> Option<library::NfoMeta> {
        library::read_nfo(path)
    }

    fn metadata(&self, path: &Path) -> std::io::Result<std::fs::Metadata> {
        std::fs::metadata(path)
    }

    fn external_subtitles(&self, _: &Path) -> Result<Vec<library::SubtitleTrack>, String> {
        let mut held = self.held.lock();
        if held.is_none() {
            let readers: Vec<_> = std::iter::from_fn(|| self.pool.try_checkout().ok()).collect();
            assert!(!readers.is_empty());
            assert_eq!(self.pool.available(), 0);
            *held = Some(readers);
        }
        Ok(Vec::new())
    }
}

#[test]
fn playback_info_falls_back_when_metadata_admission_exceeds_deadline() {
    let mut fixture = Fixture::new();
    fixture.file(1);
    bind_test_device(&fixture);
    fixture.state = fixture
        .state
        .with_probe_engines(
            Arc::new(marker::ChromaprintEngine),
            Arc::new(NoCapture),
            Arc::new(Tracks(AtomicBool::new(false))),
        )
        .unwrap();
    fixture.state.probe.pause_background();
    let file_stat = Arc::new(HoldReadersAfterSnapshot {
        pool: fixture.state.store().reader_pool(store::Db::Library),
        held: Mutex::new(None),
    });
    let app = router(fixture.state.clone().with_file_stat_read(file_stat.clone()));

    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert!(fixture.state.probe.try_start_workers());
        let mut request = jellyfin_playback(&fixture, 1, false);
        *request.method_mut() = axum::http::Method::GET;
        *request.uri_mut() = format!("/emby{}", request.uri()).parse().unwrap();

        let outcome =
            tokio::time::timeout(Duration::from_millis(4750), app.clone().oneshot(request)).await;
        let held = file_stat.held.lock().replace(Vec::new());
        assert!(
            held.is_some(),
            "first snapshot should have exhausted the read pool"
        );
        drop(held);
        let response = outcome
            .expect("PlaybackInfo waited too long for probe admission")
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        assert!(body["PlaySessionId"].is_string());
        assert_eq!(body["MediaSources"][0]["MediaStreams"], json!([]));

        let response = app
            .oneshot(jellyfin_playback(&fixture, 1, false))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        assert_eq!(body["MediaSources"][0]["MediaStreams"][0]["Codec"], "hevc");
        fixture.state.probe.shutdown_workers().await.unwrap();
    });
}

#[test]
fn head_playback_info_has_no_side_effects() {
    for prefix in ["", "/emby"] {
        for cached in [false, true] {
            assert_head_playback_info_case(prefix, cached);
        }
    }
}

fn assert_head_playback_info_case(prefix: &str, cached: bool) {
    let session_count = |root: &Path| -> i64 {
        rusqlite::Connection::open_with_flags(
            root.join("data/library.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap()
        .query_row("SELECT COUNT(*) FROM playback_session_ids", [], |r| {
            r.get(0)
        })
        .unwrap()
    };
    let playback_req = |fixture: &Fixture, method: axum::http::Method| {
        let mut req = jellyfin_playback(fixture, 1, false);
        *req.method_mut() = method;
        req.headers_mut().remove("Range");
        *req.uri_mut() = format!("{prefix}{}", req.uri()).parse().unwrap();
        req
    };
    let fixture = Fixture::new();
    let file = fixture.file(1);
    if cached {
        fixture.cache(&file, Some(2_400_000));
    }
    bind_test_device(&fixture);
    let store = fixture.state.store();
    let ledger = file.file_id.to_string();
    fixture.state.probe.pause_background();
    for ob in store.scan_probe_obligations(10).unwrap() {
        assert!(store.ack_scan_probe_obligation_if_current(&ob).unwrap());
    }
    let no_side_effects = |root: &Path| {
        assert_eq!(session_count(root), 0);
        assert!(
            store
                .latest_probe_job_for_ledger(&ledger)
                .unwrap()
                .is_none()
        );
    };
    no_side_effects(fixture._tmp.path());
    let app = router(fixture.state.clone());
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        for bad_token in [None, Some("wrong-token")] {
            let mut req = playback_req(&fixture, axum::http::Method::HEAD);
            match bad_token {
                None => drop(req.headers_mut().remove("X-Emby-Token")),
                Some(tok) => drop(
                    req.headers_mut()
                        .insert("X-Emby-Token", axum::http::HeaderValue::from_static(tok)),
                ),
            }
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
            no_side_effects(fixture._tmp.path());
        }
        for method in [
            axum::http::Method::HEAD,
            axum::http::Method::HEAD,
            axum::http::Method::DELETE,
        ] {
            let resp = app
                .clone()
                .oneshot(playback_req(&fixture, method))
                .await
                .unwrap();
            no_side_effects(fixture._tmp.path());
            assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
            assert_eq!(resp.headers()[axum::http::header::ALLOW], "GET, POST");
            let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
            assert!(body.is_empty());
        }
        for (i, method) in [axum::http::Method::GET, axum::http::Method::POST]
            .into_iter()
            .enumerate()
        {
            let resp = app
                .clone()
                .oneshot(playback_req(&fixture, method))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            assert!(json_body(resp).await["PlaySessionId"].is_string());
            assert_eq!(session_count(fixture._tmp.path()), (i + 1) as i64);
        }
        assert_eq!(
            store
                .latest_probe_job_for_ledger(&ledger)
                .unwrap()
                .is_some(),
            !cached
        );
    });
}
