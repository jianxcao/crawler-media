//! TDD regressions for round-three items 3 & 4:
//! 3. Explicit `theintrodb_only` sync distinguishes upstream 401/429/503 + cooldown from
//!    genuine `no_submissions`, reports HTTP error on upstream failure, and notifies chapter
//!    frames for earlier updated files when a later file in a batch fails.
//! 4. Concurrent manual lock winning before cloud UPSERT commits yields `updated_episodes == 0`
//!    and preserves the locked manual marker.

#[path = "cloud_sync/concurrent_publish.rs"]
mod concurrent_publish;
#[path = "cloud_sync/cooldown.rs"]
mod cooldown;
#[path = "cloud_sync/removal.rs"]
mod removal;

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use domain::UnitKey;
use serde_json::json;
use tower::ServiceExt;

use super::super::{ControllableFingerprint, common, seed_tv_library_and_episodes, test_state};
use super::{
    PanicChapterProbe, ScriptedHttpResponse, StubIntroDbFactory, StubIntroDbServer,
    publish_duration, seed_movie_with_duration,
};

struct StepClock(AtomicI64);
impl StepClock {
    fn new(start_ms: i64) -> Arc<Self> {
        Arc::new(Self(AtomicI64::new(start_ms)))
    }
    fn advance(&self, delta_ms: i64) {
        self.0.fetch_add(delta_ms, Ordering::SeqCst);
    }
}
impl api::playback_events::PlaybackClock for StepClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

fn scripted(status_line: &str, headers: &[(&str, &str)], body: &str) -> ScriptedHttpResponse {
    ScriptedHttpResponse {
        status_line: status_line.to_string(),
        headers: headers
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
        body: body.to_string(),
        gate: None,
    }
}

fn scripted_gated(
    status_line: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (
    ScriptedHttpResponse,
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::SyncSender<()>,
) {
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let resp = ScriptedHttpResponse {
        status_line: status_line.to_string(),
        headers: headers
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
        body: body.to_string(),
        gate: Some((entered_tx, release_rx)),
    };
    (resp, entered_rx, release_tx)
}

async fn post_cloud_sync(
    app: &axum::Router,
    url: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let resp = app
        .clone()
        .oneshot(common::request(
            "POST",
            url,
            Some("management-secret"),
            body,
        ))
        .await
        .unwrap();
    let status = resp.status();
    (status, common::json_body(resp).await)
}

async fn assert_batch_partial_503_preserves_first_episode(
    state: &api::ApiState,
    app: &axum::Router,
    dir: &std::path::Path,
    server: &StubIntroDbServer,
) {
    let (tv_lib, tv_media, ep_ids, _) =
        seed_tv_library_and_episodes(&state.store(), dir, &[1, 2], false);
    for &fid in &ep_ids {
        publish_duration(&state.store(), fid, 1_500_000);
    }
    server.push_response(scripted(
        "200 OK",
        &[],
        r#"{"type":"tv","season":1,"episode":1,"group_duration_ms":1500000,"intro":[{"start_ms":10000,"end_ms":40000}],"credits":[]}"#,
    ));
    server.push_response(scripted(
        "503 Service Unavailable",
        &[],
        r#"{"error":"down"}"#,
    ));
    let (st, _) = post_cloud_sync(
        app,
        &format!("/api/v1/libraries/{tv_lib}/items/{tv_media}/markers/detect"),
        json!({ "season": 1, "mode": "theintrodb_only" }),
    )
    .await;
    assert!(
        st.is_server_error(),
        "batch 503 on second episode must fail HTTP request: {st}"
    );
    assert_eq!(
        state
            .store()
            .get_file_marker(ep_ids[0], UnitKey::new(1, 1))
            .unwrap()
            .expect("first episode marker must remain persisted")
            .source,
        "theintrodb"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_cloud_sync_reports_upstream_failure() {
    let dir = tempfile::tempdir().unwrap();
    let clock = StepClock::new(1_700_000_000_000);
    let server = StubIntroDbServer::start_scripted(vec![
        scripted("401 Unauthorized", &[], r#"{"error":"invalid_api_key"}"#),
        scripted(
            "429 Too Many Requests",
            &[("Retry-After", "30")],
            r#"{"error":"rate_limited"}"#,
        ),
        scripted("503 Service Unavailable", &[], r#"{"error":"overloaded"}"#),
        scripted("404 Not Found", &[], r#"{"code":"no_submissions"}"#),
    ]);
    let state = test_state(dir.path(), ControllableFingerprint::fast())
        .with_chapter_probe(Arc::new(PanicChapterProbe))
        .with_theintrodb_factory(Arc::new(StubIntroDbFactory(server.url.clone())))
        .with_playback_clock(clock.clone());
    state
        .store()
        .save_raw_scrape_settings(r#"{"theintrodb_enabled":true,"theintrodb_api_key":"bad-key"}"#)
        .unwrap();
    let app = api::router(state.clone());
    let (mv_lib, mv_media, mv_fid) =
        seed_movie_with_duration(&state.store(), dir.path(), 7_200_000);
    let url = format!("/api/v1/libraries/{mv_lib}/items/{mv_media}/markers/detect");
    let body = || json!({ "mode": "theintrodb_only" });

    // 1. Upstream 401 -> error envelope, and cooldown keeps failing.
    let (st_401, body_401) = post_cloud_sync(&app, &url, body()).await;
    assert!(
        st_401.is_server_error() || st_401 == StatusCode::TOO_MANY_REQUESTS,
        "{body_401}"
    );
    assert!(body_401["error"]["code"].is_string(), "{body_401}");
    let (st_cd, _) = post_cloud_sync(&app, &url, body()).await;
    assert!(st_cd.is_server_error() || st_cd == StatusCode::TOO_MANY_REQUESTS);

    // 2. Past 1h auth cooldown -> 429; past 429 cooldown -> 503.
    clock.advance(3_700_000);
    let (st_429, _) = post_cloud_sync(&app, &url, body()).await;
    assert!(st_429 == StatusCode::TOO_MANY_REQUESTS || st_429.is_server_error());
    clock.advance(120_000);
    let (st_503, _) = post_cloud_sync(&app, &url, body()).await;
    assert!(st_503.is_server_error(), "503 must return 5xx: {st_503}");

    // 3. Past 503 cooldown -> genuine no_submissions returns 200 updated_episodes=0, then valid succeeds.
    clock.advance(120_000);
    let (st_none, body_none) = post_cloud_sync(&app, &url, body()).await;
    assert_eq!(st_none, StatusCode::OK, "{body_none}");
    assert_eq!(body_none["data"]["updated_episodes"], 0);
    let (st_ok, body_ok) = post_cloud_sync(&app, &url, body()).await;
    assert_eq!(st_ok, StatusCode::OK, "{body_ok}");
    assert_eq!(body_ok["data"]["updated_episodes"], 1);
    assert_eq!(
        state
            .store()
            .get_file_marker(mv_fid, UnitKey::WHOLE)
            .unwrap()
            .unwrap()
            .source,
        "theintrodb"
    );

    // 4. Batch partial failure preserves first episode and fails HTTP.
    assert_batch_partial_503_preserves_first_episode(&state, &app, dir.path(), &server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cloud_sync_skips_marker_locked_before_commit() {
    let dir = tempfile::tempdir().unwrap();
    let server = StubIntroDbServer::start();
    let state = test_state(dir.path(), ControllableFingerprint::fast())
        .with_chapter_probe(Arc::new(PanicChapterProbe))
        .with_theintrodb_factory(Arc::new(StubIntroDbFactory(server.url.clone())));
    state
        .store()
        .save_raw_scrape_settings(r#"{"theintrodb_enabled":true}"#)
        .unwrap();
    let app = api::router(state.clone());
    let (mv_lib, mv_media, mv_fid) =
        seed_movie_with_duration(&state.store(), dir.path(), 7_200_000);
    let row = state.store().file_coverage_by_id(mv_fid).unwrap().unwrap();
    let url = format!("/api/v1/libraries/{mv_lib}/items/{mv_media}/markers/detect");

    // Hold Db::Library writer briefly while cloud_sync reads unlocked state on the read pool,
    // then commit a locked manual marker on the held writer before releasing so cloud UPSERT
    // affects 0 rows!
    let store_blocker = state.store();
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let version = row.file.version.clone();
    let blocker = std::thread::spawn(move || {
        let _ = store_blocker.with_writer(api::store::Db::Library, |conn| {
            let _ = entered_tx.send(());
            // Give the foreground cloud handler enough time to pass pre-write read check
            // and wait on the Library writer (well below 1s STORE_WRITE_WAIT).
            std::thread::sleep(Duration::from_millis(250));
            conn.execute(
                "INSERT INTO file_markers (file_id,file_revision,source_version,season,episode,
                    intro_start_ms,intro_end_ms,outro_start_ms,outro_end_ms,source,locked,updated_at)
                 VALUES (?1,?2,?3,?4,?5,5000,35000,NULL,NULL,'manual',1,100)",
                rusqlite::params![
                    mv_fid.to_string(),
                    version.revision,
                    version.source_version,
                    UnitKey::WHOLE.season,
                    UnitKey::WHOLE.episode,
                ],
            )?;
            Ok(())
        });
    });
    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    let res = app
        .clone()
        .oneshot(common::request(
            "POST",
            &url,
            Some("management-secret"),
            json!({ "mode": "theintrodb_only" }),
        ))
        .await
        .unwrap();
    blocker.join().unwrap();

    assert_eq!(res.status(), StatusCode::OK);
    let data = common::json_data(res).await;
    assert_eq!(
        data["updated_episodes"], 0,
        "concurrent manual lock making cloud UPSERT affect 0 rows must report updated_episodes=0: {data}"
    );

    let diag_res = app
        .oneshot(common::request(
            "GET",
            &format!("/api/v1/libraries/{mv_lib}/items/{mv_media}/markers"),
            Some("management-secret"),
            serde_json::Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(diag_res.status(), StatusCode::OK);
    let diag = common::json_data(diag_res).await;
    let persisted = &diag["episodes"][0]["marker"];
    assert_eq!(persisted["source"], "manual");
    assert_eq!(persisted["locked"], true);
    assert_eq!(persisted["intro_start_ms"], 5000);
    assert_eq!(persisted["intro_end_ms"], 35000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn theintrodb_only_returns_503_when_library_writer_busy_and_keeps_expected_skips_200() {
    let dir = tempfile::tempdir().unwrap();
    let server = StubIntroDbServer::start();
    let state = test_state(dir.path(), ControllableFingerprint::fast())
        .with_chapter_probe(Arc::new(PanicChapterProbe))
        .with_theintrodb_factory(Arc::new(StubIntroDbFactory(server.url.clone())));
    state
        .store()
        .save_raw_scrape_settings(r#"{"theintrodb_enabled":true}"#)
        .unwrap();
    let app = api::router(state.clone());
    let (mv_lib, mv_media, mv_fid) =
        seed_movie_with_duration(&state.store(), dir.path(), 7_200_000);
    let url = format!("/api/v1/libraries/{mv_lib}/items/{mv_media}/markers/detect");

    let store_for_blocker = state.store();
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let blocker = std::thread::spawn(move || {
        let _ = store_for_blocker.with_writer(api::store::Db::Library, |_| {
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
            Ok(())
        });
    });
    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    let busy_res = app
        .clone()
        .oneshot(common::request(
            "POST",
            &url,
            Some("management-secret"),
            json!({ "mode": "theintrodb_only" }),
        ))
        .await
        .unwrap();
    let busy_status = busy_res.status();
    let has_retry_after = busy_res.headers().contains_key("retry-after");
    let busy_body = common::json_body(busy_res).await;
    let _ = release_tx.send(());
    blocker.join().unwrap();

    assert_eq!(busy_status, StatusCode::SERVICE_UNAVAILABLE, "{busy_body}");
    assert_eq!(busy_body["error"]["code"], "runtime.busy", "{busy_body}");
    assert!(has_retry_after, "503 runtime.busy must include Retry-After");
    assert!(
        state
            .store()
            .get_file_marker(mv_fid, UnitKey::WHOLE)
            .unwrap()
            .is_none()
    );

    let (ok_st, ok_body) = post_cloud_sync(&app, &url, json!({ "mode": "theintrodb_only" })).await;
    assert_eq!(ok_st, StatusCode::OK, "{ok_body}");
    assert_eq!(ok_body["data"]["updated_episodes"], 1);
    assert_eq!(
        state
            .store()
            .get_file_marker(mv_fid, UnitKey::WHOLE)
            .unwrap()
            .unwrap()
            .source,
        "theintrodb"
    );

    let mv_fv = {
        let ver = state
            .store()
            .file_coverage_by_id(mv_fid)
            .unwrap()
            .unwrap()
            .file
            .version;
        format!("{}:{}", ver.revision, ver.source_version)
    };
    let lock_res = app
        .clone()
        .oneshot(common::request(
            "PUT",
            &format!("/api/v1/libraries/{mv_lib}/items/{mv_media}/markers"),
            Some("management-secret"),
            json!({
                "file_id": mv_fid.to_string(),
                "file_version": mv_fv,
                "intro_start_ms": 1000,
                "intro_end_ms": 30000,
                "locked": true
            }),
        ))
        .await
        .unwrap();
    assert_eq!(lock_res.status(), StatusCode::OK);

    let (skip_st, skip_body) =
        post_cloud_sync(&app, &url, json!({ "mode": "theintrodb_only" })).await;
    assert_eq!(skip_st, StatusCode::OK, "{skip_body}");
    assert_eq!(skip_body["data"]["updated_episodes"], 0);
}

fn insert_movie_file(
    store: &api::Store,
    movie_root: &std::path::Path,
    media_id: domain::MediaId,
    filename: &str,
    duration_ms: i64,
) -> domain::LedgerId {
    let path = movie_root.join(filename);
    std::fs::write(&path, filename.as_bytes()).unwrap();
    let fid = domain::LedgerId::new();
    let sv = api::fingerprint_job::current_source_version(&path);
    store
        .insert_scanned_files(
            &[store::ScannedLedger {
                file_id: fid,
                media_id,
                path: path.to_string_lossy().into_owned(),
                units: vec![UnitKey::WHOLE],
                resolution: Some("1080p".into()),
                codec: None,
                hdr: None,
                quality_source: domain::QualitySource::Release,
                confidence: domain::Confidence::High,
                filter_score: None,
                source_version: sv,
                source_digest: None,
                size_bytes: None,
                created_ns: None,
                modified_ns: None,
                artwork: Default::default(),
                observations: Vec::new(),
            }],
            1,
        )
        .unwrap();
    publish_duration(store, fid, duration_ms);
    fid
}

fn seed_two_movies_for_reassign(
    store: &api::Store,
    root: &std::path::Path,
) -> (
    String,
    domain::MediaId,
    domain::MediaId,
    domain::LedgerId,
    domain::LedgerId,
) {
    let movie_root = root.join("movies-reassign");
    std::fs::create_dir_all(&movie_root).unwrap();
    let lib = store
        .create_library(
            domain::MediaKind::Movie,
            "Movies Reassign",
            &[movie_root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let media_a = domain::MediaId::new();
    let media_b = domain::MediaId::new();
    for (id, title, tmdb) in [(media_a, "Movie A", "11111"), (media_b, "Movie B", "22222")] {
        store
            .insert_media(&domain::Media {
                id,
                kind: domain::MediaKind::Movie,
                title: title.into(),
                year: Some(2024),
                original_title: None,
                aliases: Vec::new(),
                tmdb_id: Some(tmdb.into()),
                douban_id: None,
                tvdb_id: None,
                bangumi_id: None,
                anilist_id: None,
            })
            .unwrap();
    }
    let file_a1 = insert_movie_file(store, &movie_root, media_a, "MovieA.1.mkv", 7_200_000);
    let file_a2 = insert_movie_file(store, &movie_root, media_a, "MovieA.2.mkv", 7_200_000);
    (lib.id, media_a, media_b, file_a1, file_a2)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cloud_sync_rejects_reidentified_file() {
    let dir = tempfile::tempdir().unwrap();
    let (gated_resp, entered_rx, release_tx) = scripted_gated(
        "200 OK",
        &[],
        r#"{"type":"movie","season":null,"episode":null,"group_duration_ms":7200000,"intro":[{"start_ms":1000,"end_ms":90000}],"credits":[]}"#,
    );
    let server = StubIntroDbServer::start_scripted(vec![gated_resp]);
    let state = test_state(dir.path(), ControllableFingerprint::fast())
        .with_chapter_probe(Arc::new(PanicChapterProbe))
        .with_theintrodb_factory(Arc::new(StubIntroDbFactory(server.url.clone())));
    state
        .store()
        .save_raw_scrape_settings(r#"{"theintrodb_enabled":true}"#)
        .unwrap();
    let app = api::router(state.clone());
    let (lib_id, media_a, media_b, file_a1, file_a2) =
        seed_two_movies_for_reassign(&state.store(), dir.path());

    // Start explicit cloud sync for file_a1 under Movie A, pausing while TheIntroDB responds.
    let app_req = app.clone();
    let url_a = format!("/api/v1/libraries/{lib_id}/items/{media_a}/markers/detect");
    let sync_task = tokio::spawn(async move {
        post_cloud_sync(
            &app_req,
            &url_a,
            json!({ "file_id": file_a1.to_string(), "mode": "theintrodb_only" }),
        )
        .await
    });
    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("cloud sync must reach StubIntroDbServer");

    // Reassign file_a1 from Movie A -> Movie B while A still keeps file_a2, and seed B's marker.
    let cov_a1 = state.store().file_coverage_by_id(file_a1).unwrap().unwrap();
    let rev_a = state.store().media_revision(media_a).unwrap().unwrap();
    let moved = state
        .store()
        .reassign_files(
            &store::library_write::ReassignFiles {
                files: vec![(file_a1, cov_a1.file.version.clone())],
                from: media_a,
                to: media_b,
                expected_media_revision: rev_a,
            },
            1_700_000_000_000,
        )
        .unwrap();
    assert_eq!(moved, 1);
    let b_marker = store::StoredFileMarker {
        file_id: file_a1,
        version: cov_a1.file.version.clone(),
        unit: UnitKey::WHOLE,
        intro_start_ms: Some(20_000),
        intro_end_ms: Some(50_000),
        outro_start_ms: None,
        outro_end_ms: None,
        source: "theintrodb".into(),
        locked: false,
        updated_at: 0,
    };
    let obs_b = store::SourceObservation {
        file_id: file_a1,
        expected: cov_a1.file.version.clone(),
        presence: domain::FilePresence::Present,
    };
    assert!(
        state
            .store()
            .put_file_marker_checked(&b_marker, &[obs_b])
            .unwrap()
    );

    // Release Movie A's TheIntroDB response -> must return 409 chapters.source_changed!
    release_tx.send(()).unwrap();
    let (sync_status, sync_body) = sync_task.await.unwrap();
    assert_eq!(sync_status, StatusCode::CONFLICT, "{sync_body}");
    assert_eq!(
        sync_body["error"]["code"], "chapters.source_changed",
        "{sync_body}"
    );

    // Movie B's GET /markers and DB must retain B's original marker, NOT Movie A's (1000..90000).
    let diag_b_res = app
        .clone()
        .oneshot(common::request(
            "GET",
            &format!("/api/v1/libraries/{lib_id}/items/{media_b}/markers"),
            Some("management-secret"),
            serde_json::Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(diag_b_res.status(), StatusCode::OK);
    let diag_b = common::json_data(diag_b_res).await;
    assert_eq!(diag_b["episodes"][0]["marker"]["intro_start_ms"], 20_000);
    assert_eq!(diag_b["episodes"][0]["marker"]["intro_end_ms"], 50_000);

    // Control: stable unlocked file_a2 still owned by Movie A updates 1 episode cleanly.
    let (ctrl_status, ctrl_body) = post_cloud_sync(
        &app,
        &format!("/api/v1/libraries/{lib_id}/items/{media_a}/markers/detect"),
        json!({ "file_id": file_a2.to_string(), "mode": "theintrodb_only" }),
    )
    .await;
    assert_eq!(ctrl_status, StatusCode::OK, "{ctrl_body}");
    assert_eq!(ctrl_body["data"]["updated_episodes"], 1);
    assert_eq!(
        state
            .store()
            .get_file_marker(file_a2, UnitKey::WHOLE)
            .unwrap()
            .unwrap()
            .source,
        "theintrodb"
    );
}

async fn post_cloud_sync_raw(
    app: &axum::Router,
    url: &str,
    body: serde_json::Value,
) -> (StatusCode, Option<String>, serde_json::Value) {
    let resp = app
        .clone()
        .oneshot(common::request(
            "POST",
            url,
            Some("management-secret"),
            body,
        ))
        .await
        .unwrap();
    let status = resp.status();
    let retry_after = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    (status, retry_after, common::json_body(resp).await)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_sync_honors_specific_media_retry_after() {
    let dir = tempfile::tempdir().unwrap();
    let clock = StepClock::new(1_700_000_000_000);
    let ok_movie = r#"{"type":"movie","season":null,"episode":null,"group_duration_ms":7200000,"intro":[{"start_ms":10000,"end_ms":50000}],"credits":[]}"#;
    let server = StubIntroDbServer::start_scripted(vec![
        scripted(
            "429 Too Many Requests",
            &[
                ("x-usagelimit-specificmedia-remaining", "0"),
                ("Retry-After", "120"),
            ],
            r#"{"code":"specific_media_usage_limit_exceeded"}"#,
        ),
        scripted("200 OK", &[], ok_movie),
        scripted("200 OK", &[], ok_movie),
        scripted("404 Not Found", &[], r#"{"code":"no_submissions"}"#),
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

    let movie_root = dir.path().join("movies-rl");
    std::fs::create_dir_all(&movie_root).unwrap();
    let lib = state
        .store()
        .create_library(
            domain::MediaKind::Movie,
            "Movies RL",
            &[movie_root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let mut medias = Vec::new();
    for (idx, tmdb) in ["55501", "55502", "55503"].into_iter().enumerate() {
        let mid = domain::MediaId::new();
        state
            .store()
            .insert_media(&domain::Media {
                id: mid,
                kind: domain::MediaKind::Movie,
                title: format!("Movie RL {idx}"),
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
        let fid = insert_movie_file(
            &state.store(),
            &movie_root,
            mid,
            &format!("MovieRL.{idx}.mkv"),
            7_200_000,
        );
        medias.push((mid, fid));
    }
    let url =
        |mid: domain::MediaId| format!("/api/v1/libraries/{}/items/{mid}/markers/detect", lib.id);
    let body = || json!({ "mode": "theintrodb_only" });

    // t = 0s: Movie A hits SpecificMedia 429 with Retry-After: 120.
    let (st1, ra1, b1) = post_cloud_sync_raw(&app, &url(medias[0].0), body()).await;
    assert_eq!(st1, StatusCode::TOO_MANY_REQUESTS, "{b1}");
    assert_eq!(b1["error"]["code"], "markers.theintrodb_rate_limited");
    assert_eq!(ra1.as_deref(), Some("120"));

    // t = 10s: repeating Movie A must still return 429 with remaining 110s without hitting upstream.
    clock.advance(10_000);
    let (st2, ra2, b2) = post_cloud_sync_raw(&app, &url(medias[0].0), body()).await;
    assert_eq!(st2, StatusCode::TOO_MANY_REQUESTS, "{b2}");
    assert_eq!(b2["error"]["code"], "markers.theintrodb_rate_limited");
    assert_eq!(ra2.as_deref(), Some("110"));

    // t = 10s: independent Movie B is NOT blocked by Movie A's specific-media limit.
    let (st_b, _, body_b) = post_cloud_sync_raw(&app, &url(medias[1].0), body()).await;
    assert_eq!(st_b, StatusCode::OK, "{body_b}");
    assert_eq!(body_b["data"]["updated_episodes"], 1);

    // t = 120s: Movie A's cooldown expires and consumes the next success response.
    clock.advance(110_000);
    let (st3, _, b3) = post_cloud_sync_raw(&app, &url(medias[0].0), body()).await;
    assert_eq!(st3, StatusCode::OK, "{b3}");
    assert_eq!(b3["data"]["updated_episodes"], 1);

    // Control: no_submissions does NOT block immediate explicit refresh on Movie C.
    let (st_c1, _, body_c1) = post_cloud_sync_raw(&app, &url(medias[2].0), body()).await;
    assert_eq!(st_c1, StatusCode::OK, "{body_c1}");
    assert_eq!(body_c1["data"]["updated_episodes"], 0);
    let (st_c2, _, body_c2) = post_cloud_sync_raw(&app, &url(medias[2].0), body()).await;
    assert_eq!(st_c2, StatusCode::OK, "{body_c2}");
    assert_eq!(body_c2["data"]["updated_episodes"], 1);
}
