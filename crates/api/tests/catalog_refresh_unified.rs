//! Unified `catalog_refresh` tests:
//! 1. `GET/PUT /api/v1/settings/scrape` bounds validation and bidirectional sync
//!    with the global `catalog_refresh` JobDef.
//! 2. Force-refresh bypasses 7-day cache, updates Movie & TV Work/Season/Episode
//!    metadata, overwrites NFOs, unlocked poster/backdrop, and episode stills,
//!    while preserving `poster_locked` posters and `media_metadata_overrides`.
//! 3. Failure abandonment preserves existing cache, DB metadata, NFO, poster,
//!    backdrop, and episode still without ffmpeg downgrade.
//! 4. Candidate filtering across recent items, active ongoing TV, inactive
//!    ongoing TV, ended TV, old movies, and un-ingested active subscribes.
//! 5. Immediate intake refresh when scanning a new episode into an existing TV
//!    folder that already carries `tvshow.nfo`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use api::catalog::TmdbCatalog;
use api::{ApiState, Store, router};
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use domain::{
    Confidence, EntityScope, FieldValue, LedgerId, LibraryId, Media, MediaId, MediaKind,
    MetadataFields, QualitySource, UnitKey,
};
use downloader::MemoryDownloader;
use indexer::{FetchRequest, IndexerError, RegistrySnapshot};
use media::{CatalogGet, Tmdb, TmdbError};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "management-secret";
const DAY_SECS: i64 = 86_400;

struct NoFetch;
impl indexer::Fetcher for NoFetch {
    fn fetch(&self, _: &FetchRequest) -> Result<String, IndexerError> {
        Err(IndexerError::Fetch("unused".into()))
    }
}

#[derive(Clone)]
struct MutablePosterFetch {
    bytes: Arc<Mutex<Result<Vec<u8>, String>>>,
}

impl api::PosterFetch for MutablePosterFetch {
    fn get(&self, _url: &str) -> Result<Vec<u8>, String> {
        self.bytes.lock().clone()
    }
    fn get_fanart(&self, _url: &str) -> Result<Vec<u8>, String> {
        Err("fanart unused".into())
    }
}

#[derive(Clone)]
struct MockTmdb {
    version: Arc<Mutex<u32>>,
    fail: Arc<AtomicBool>,
    calls: Arc<Mutex<Vec<String>>>,
    tv_status: Arc<Mutex<String>>,
}

impl MockTmdb {
    fn new(version: u32, status: &str) -> Self {
        Self {
            version: Arc::new(Mutex::new(version)),
            fail: Arc::new(AtomicBool::new(false)),
            calls: Arc::new(Mutex::new(Vec::new())),
            tv_status: Arc::new(Mutex::new(status.into())),
        }
    }
}

fn utc_date_today() -> String {
    let secs = api::job_loop::unix_now();
    let days = secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

impl CatalogGet for MockTmdb {
    fn get(&self, path: &str) -> Result<String, TmdbError> {
        self.calls.lock().push(path.to_string());
        if self.fail.load(Ordering::SeqCst) {
            return Err(TmdbError::Http("upstream 500".into()));
        }
        let v = *self.version.lock();
        let status = self.tv_status.lock().clone();
        if path.contains("/movie/") && path.contains("/images") {
            let id = extract_id(path, "/movie/");
            return Ok(json!({
                "id": id,
                "posters": [{ "file_path": format!("/poster_{id}_v{v}.jpg"), "width": 1000, "height": 1500, "iso_639_1": "zh" }],
                "backdrops": [{ "file_path": format!("/backdrop_{id}_v{v}.jpg"), "width": 1920, "height": 1080, "iso_639_1": null }]
            }).to_string());
        }
        if path.contains("/tv/") && path.contains("/images") && !path.contains("/episode/") {
            let id = extract_id(path, "/tv/");
            return Ok(json!({
                "id": id,
                "posters": [{ "file_path": format!("/tvposter_{id}_v{v}.jpg"), "width": 1000, "height": 1500, "iso_639_1": "zh" }],
                "backdrops": [{ "file_path": format!("/tvbackdrop_{id}_v{v}.jpg"), "width": 1920, "height": 1080, "iso_639_1": null }]
            }).to_string());
        }
        if path.contains("/tv/") && path.contains("/season/") {
            let id = extract_id(path, "/tv/");
            let today = utc_date_today();
            return Ok(json!({
                "id": 9000 + id,
                "name": format!("Season 1 v{v}"),
                "season_number": 1,
                "overview": format!("Season overview v{v}"),
                "air_date": today,
                "episodes": [
                    {
                        "id": 1,
                        "episode_number": 1,
                        "name": format!("Ep1 v{v}"),
                        "overview": format!("Ep1 overview v{v}"),
                        "air_date": today,
                        "runtime": 45,
                        "vote_average": 8.0 + (v as f64) * 0.1,
                        "vote_count": 100,
                        "still_path": format!("/still_e1_v{v}.jpg")
                    },
                    {
                        "id": 2,
                        "episode_number": 2,
                        "name": format!("Ep2 v{v}"),
                        "overview": format!("Ep2 overview v{v}"),
                        "air_date": today,
                        "runtime": 48,
                        "vote_average": 8.5,
                        "vote_count": 80,
                        "still_path": format!("/still_e2_v{v}.jpg")
                    }
                ]
            })
            .to_string());
        }
        if path.starts_with("/movie/") {
            let id = extract_id(path, "/movie/");
            return Ok(json!({
                "id": id,
                "title": format!("Movie {id} v{v}"),
                "original_title": format!("Orig Movie {id}"),
                "overview": format!("Movie overview v{v}"),
                "release_date": "2025-12-01",
                "poster_path": format!("/poster_{id}_v{v}.jpg"),
                "backdrop_path": format!("/backdrop_{id}_v{v}.jpg"),
                "vote_average": 7.0 + (v as f64) * 0.2,
                "vote_count": 200,
                "runtime": 120,
                "genres": [{ "id": 28, "name": "Action" }]
            })
            .to_string());
        }
        if path.starts_with("/tv/") && !path.contains("/external_ids") {
            let id = extract_id(path, "/tv/");
            let today = utc_date_today();
            return Ok(json!({
                "id": id,
                "name": format!("Show {id} v{v}"),
                "original_name": format!("Orig Show {id}"),
                "overview": format!("Show overview v{v}"),
                "first_air_date": "2025-11-01",
                "last_air_date": today,
                "status": status,
                "poster_path": format!("/tvposter_{id}_v{v}.jpg"),
                "backdrop_path": format!("/tvbackdrop_{id}_v{v}.jpg"),
                "vote_average": 8.0,
                "vote_count": 300,
                "number_of_seasons": 1,
                "number_of_episodes": 2,
                "seasons": [{ "season_number": 1, "name": format!("Season 1 v{v}"), "episode_count": 2, "air_date": today }],
                "genres": [{ "id": 18, "name": "Drama" }]
            }).to_string());
        }
        Err(TmdbError::NotFound(format!("unhandled {path}")))
    }
}

fn extract_id(path: &str, prefix: &str) -> u64 {
    path.strip_prefix(prefix)
        .and_then(|s| s.split(['/', '?']).next())
        .and_then(|s| s.parse().ok())
        .unwrap_or(1)
}

fn req(method: &str, uri: &str, body: Value) -> Request<Body> {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("content-type", "application/json");
    if body.is_null() {
        builder.body(Body::empty()).unwrap()
    } else {
        builder.body(Body::from(body.to_string())).unwrap()
    }
}

async fn json_body(response: axum::response::Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn make_state(
    root: &Path,
    mock: MockTmdb,
    poster_bytes: Arc<Mutex<Result<Vec<u8>, String>>>,
) -> ApiState {
    let data = root.join("data");
    let store = Store::open(&data).unwrap();
    let tmdb = Tmdb::new(mock, &data.join("cache.db")).unwrap();
    let catalog = TmdbCatalog::new(tmdb);
    ApiState::new(
        store,
        TOKEN.into(),
        RegistrySnapshot::builtin().unwrap(),
        Arc::new(NoFetch),
        Arc::new(MemoryDownloader::new(root.join("stage"))),
    )
    .unwrap()
    .with_catalog(catalog)
    .with_poster_fetch(Arc::new(MutablePosterFetch {
        bytes: poster_bytes,
    }))
}

fn make_media(kind: MediaKind, title: &str, tmdb_id: &str) -> Media {
    Media {
        id: MediaId::new(),
        kind,
        title: title.into(),
        year: Some(2025),
        original_title: None,
        aliases: Vec::new(),
        tmdb_id: Some(tmdb_id.into()),
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    }
}

fn publish_file(
    store: &Store,
    _lib_id: &LibraryId,
    media: &Media,
    path: &Path,
    unit: UnitKey,
    mtime_secs: i64,
) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, b"video").unwrap();
    store
        .insert_scanned_files(
            &[store::ScannedLedger {
                file_id: LedgerId::new(),
                media_id: media.id,
                path: path.display().to_string(),
                units: vec![unit],
                resolution: Some("1080p".into()),
                codec: None,
                hdr: None,
                quality_source: QualitySource::Release,
                confidence: Confidence::High,
                filter_score: None,
                source_version: "v-scan".into(),
                source_digest: None,
                size_bytes: Some(5),
                created_ns: Some(mtime_secs * 1_000_000_000),
                modified_ns: Some(mtime_secs * 1_000_000_000),
                artwork: Default::default(),
                observations: Vec::new(),
            }],
            mtime_secs * 1000,
        )
        .unwrap();
}

async fn run_global_catalog_refresh_job(app: &axum::Router) {
    let (_, jobs_body) = json_body(
        app.clone()
            .oneshot(req("GET", "/api/v1/jobs?scope=system", Value::Null))
            .await
            .unwrap(),
    )
    .await;
    let def_id = jobs_body["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["kind"] == "catalog_refresh" && row["scope_key"] == "global")
        .expect("global catalog_refresh def must appear in scope=system")["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (run_status, _) = json_body(
        app.clone()
            .oneshot(req(
                "POST",
                &format!("/api/v1/jobs/{def_id}/run"),
                Value::Null,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(run_status, StatusCode::OK);

    let base_now = api::job_loop::unix_now();
    let mut saw = false;
    for step in 1..=8 {
        let now = base_now + step * 30;
        let (tick_status, tick_body) = json_body(
            app.clone()
                .oneshot(req(
                    "POST",
                    &format!("/api/v1/jobs/tick?now={now}"),
                    Value::Null,
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(tick_status, StatusCode::OK);
        if tick_body["data"]["kinds"]
            .as_array()
            .unwrap()
            .iter()
            .any(|k| k == "catalog_refresh")
        {
            saw = true;
            break;
        }
    }
    assert!(saw, "expected global catalog_refresh to run");
}

#[tokio::test]
async fn scrape_settings_validate_and_sync_global_catalog_refresh_job() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let mock = MockTmdb::new(1, "Returning Series");
    let poster = Arc::new(Mutex::new(Ok(b"img-v1".to_vec())));
    let state = make_state(tmp.path(), mock, poster);
    let app = router(state.clone());

    let (status, initial) = json_body(
        app.clone()
            .oneshot(req("GET", "/api/v1/settings/scrape", Value::Null))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let eff = &initial["data"]["effective"];
    assert_eq!(eff["recent_refresh_enabled"], true);
    assert_eq!(eff["recent_refresh_interval_hours"], 24);
    assert_eq!(eff["recent_refresh_days"], 14);
    assert_eq!(eff["recent_refresh_ongoing_tv"], true);

    // Out-of-bounds validation.
    for bad in [
        json!({ "recent_refresh_interval_hours": 0 }),
        json!({ "recent_refresh_interval_hours": 169 }),
        json!({ "recent_refresh_days": 366 }),
    ] {
        let (st, _) = json_body(
            app.clone()
                .oneshot(req(
                    "PUT",
                    "/api/v1/settings/scrape",
                    json!({ "setting": bad }),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{bad}");
    }

    // Valid update syncs global catalog_refresh JobDef.
    let (st, saved) = json_body(
        app.clone()
            .oneshot(req(
                "PUT",
                "/api/v1/settings/scrape",
                json!({
                    "setting": {
                        "recent_refresh_enabled": false,
                        "recent_refresh_interval_hours": 6,
                        "recent_refresh_days": 7,
                        "recent_refresh_ongoing_tv": false
                    }
                }),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        saved["data"]["effective"]["recent_refresh_interval_hours"],
        6
    );

    let (_, jobs_body) = json_body(
        app.clone()
            .oneshot(req("GET", "/api/v1/jobs?scope=system", Value::Null))
            .await
            .unwrap(),
    )
    .await;
    let def = jobs_body["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["kind"] == "catalog_refresh" && row["scope_key"] == "global")
        .expect("global catalog_refresh def");
    assert_eq!(def["enabled"], false);
    assert_eq!(def["schedule"]["interval_secs"], 21600);

    // Re-enabling from Task Center syncs back to scrape settings.
    let def_id = def["id"].as_str().unwrap();
    let (st, _) = json_body(
        app.clone()
            .oneshot(req(
                "PATCH",
                &format!("/api/v1/jobs/{def_id}"),
                json!({ "enabled": true }),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (_, reloaded) = json_body(
        app.clone()
            .oneshot(req("GET", "/api/v1/settings/scrape", Value::Null))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        reloaded["data"]["effective"]["recent_refresh_enabled"],
        true
    );
}

#[tokio::test]
async fn global_refresh_overwrites_metadata_and_unlocked_art_and_abandons_on_failure() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let mock = MockTmdb::new(1, "Returning Series");
    let poster = Arc::new(Mutex::new(Ok(b"img-v1".to_vec())));
    let state = make_state(tmp.path(), mock.clone(), poster.clone());
    let app = router(state.clone());

    let now = api::job_loop::unix_now();
    let movies_dir = tmp.path().join("movies");
    let tv_dir = tmp.path().join("tv");
    std::fs::create_dir_all(&movies_dir).unwrap();
    std::fs::create_dir_all(&tv_dir).unwrap();

    let unlocked_movie = make_media(MediaKind::Movie, "Movie 100 v1", "100");
    let locked_movie = make_media(MediaKind::Movie, "Movie 101 v1", "101");
    let tv_show = make_media(MediaKind::Tv, "Show 200 v1", "200");

    let unlocked_path = movies_dir.join("Unlocked/Unlocked.mkv");
    let locked_path = movies_dir.join("Locked/Locked.mkv");
    let ep1_path = tv_dir.join("Show/Season 1/Show - S01E01.mkv");

    {
        let store = state.store();
        let store = store.as_ref();
        let movie_lib: LibraryId = store
            .create_library(
                MediaKind::Movie,
                "Movies",
                &[movies_dir.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap()
            .id
            .parse()
            .unwrap();
        let tv_lib: LibraryId = store
            .create_library(
                MediaKind::Tv,
                "TV",
                &[tv_dir.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap()
            .id
            .parse()
            .unwrap();
        for (m, p, lib, unit) in [
            (&unlocked_movie, &unlocked_path, &movie_lib, UnitKey::WHOLE),
            (&locked_movie, &locked_path, &movie_lib, UnitKey::WHOLE),
            (&tv_show, &ep1_path, &tv_lib, UnitKey::new(1, 1)),
        ] {
            store.insert_media(m).unwrap();
            publish_file(store, lib, m, p, unit, now - DAY_SECS);
        }
        // Manual override on unlocked_movie title must survive refresh.
        let overrides = MetadataFields {
            title: FieldValue::Value("Custom Override Title".into()),
            ..Default::default()
        };
        store
            .set_metadata_overrides(unlocked_movie.id, EntityScope::Work, "zh-CN", &overrides, 0)
            .unwrap();
        // Poster lock on locked_movie must survive refresh.
        store
            .put_setting(
                &format!("artwork.{}", locked_movie.id),
                &json!({"poster_locked": true, "source": "user"}).to_string(),
            )
            .unwrap();
        std::fs::write(
            locked_path.parent().unwrap().join("poster.jpg"),
            b"locked-poster",
        )
        .unwrap();
    }

    // First run populates v1 cache + metadata + NFOs + artwork.
    run_global_catalog_refresh_job(&app).await;
    assert_eq!(
        std::fs::read(unlocked_path.parent().unwrap().join("poster.jpg")).unwrap(),
        b"img-v1"
    );
    assert_eq!(
        std::fs::read(locked_path.parent().unwrap().join("poster.jpg")).unwrap(),
        b"locked-poster"
    );
    let ep1_still = ep1_path.parent().unwrap().join("Show - S01E01-thumb.jpg");
    assert_eq!(std::fs::read(&ep1_still).unwrap(), b"img-v1");
    let show_nfo = tv_dir.join("Show/tvshow.nfo");
    assert!(
        std::fs::read_to_string(&show_nfo)
            .unwrap()
            .contains("Show 200 v1")
    );

    // Bump upstream to v2 while 7-day cache is still fresh -> must force-refresh & overwrite!
    *mock.version.lock() = 2;
    *poster.lock() = Ok(b"img-v2".to_vec());
    run_global_catalog_refresh_job(&app).await;

    assert_eq!(
        std::fs::read(unlocked_path.parent().unwrap().join("poster.jpg")).unwrap(),
        b"img-v2"
    );
    assert_eq!(
        std::fs::read(unlocked_path.parent().unwrap().join("fanart.jpg")).unwrap(),
        b"img-v2"
    );
    assert_eq!(
        std::fs::read(locked_path.parent().unwrap().join("poster.jpg")).unwrap(),
        b"locked-poster",
        "poster_locked must protect manual poster"
    );
    assert_eq!(std::fs::read(&ep1_still).unwrap(), b"img-v2");
    assert!(
        std::fs::read_to_string(&show_nfo)
            .unwrap()
            .contains("Show 200 v2")
    );
    assert!(
        std::fs::read_to_string(ep1_path.with_extension("nfo"))
            .unwrap()
            .contains("Ep1 v2")
    );
    {
        let store = state.store();
        let eff = store
            .as_ref()
            .get_effective_metadata(unlocked_movie.id, "zh-CN")
            .unwrap()
            .unwrap();
        assert_eq!(eff.title, "Custom Override Title");
        assert_eq!(eff.overview.as_deref(), Some("Movie overview v2"));
        let eps = store
            .as_ref()
            .adopted_episode_metadata(tv_show.id, 1, None, "zh-CN")
            .unwrap();
        let ep1 = eps.iter().find(|e| e.episode == 1).unwrap();
        assert_eq!(ep1.title.as_deref(), Some("Ep1 v2"));
    }

    // Failure abandonment: upstream 500 + image download error must preserve all v2 data.
    mock.fail.store(true, Ordering::SeqCst);
    *poster.lock() = Err("image 503".into());
    run_global_catalog_refresh_job(&app).await;

    assert_eq!(
        std::fs::read(unlocked_path.parent().unwrap().join("poster.jpg")).unwrap(),
        b"img-v2"
    );
    assert_eq!(std::fs::read(&ep1_still).unwrap(), b"img-v2");
    assert!(
        std::fs::read_to_string(&show_nfo)
            .unwrap()
            .contains("Show 200 v2")
    );
    {
        let store = state.store();
        let eff = store
            .as_ref()
            .get_effective_metadata(unlocked_movie.id, "zh-CN")
            .unwrap()
            .unwrap();
        assert_eq!(eff.overview.as_deref(), Some("Movie overview v2"));
    }
}

#[tokio::test]
async fn scan_into_existing_tv_folder_immediately_refreshes_new_episode() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let mock = MockTmdb::new(1, "Returning Series");
    let poster = Arc::new(Mutex::new(Ok(b"ep-still".to_vec())));
    let state = make_state(tmp.path(), mock, poster);

    let tv_dir = tmp.path().join("tv");
    let show_dir = tv_dir.join("Show");
    let season_dir = show_dir.join("Season 1");
    std::fs::create_dir_all(&season_dir).unwrap();
    // Existing tvshow.nfo with TMDB ID so `has_local_scan_metadata` returns true.
    std::fs::write(
        show_dir.join("tvshow.nfo"),
        "<tvshow><title>Show 200 v1</title><tmdbid>200</tmdbid></tvshow>",
    )
    .unwrap();
    let ep1 = season_dir.join("Show - S01E01.mkv");
    let ep2 = season_dir.join("Show - S01E02.mkv");
    std::fs::write(&ep2, b"video").unwrap();

    let lib_id = {
        let store = state.store();
        let store = store.as_ref();
        let lib_id = store
            .create_library(
                MediaKind::Tv,
                "TV",
                &[tv_dir.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap()
            .id;
        let lib_uuid: LibraryId = lib_id.parse().unwrap();
        let show = make_media(MediaKind::Tv, "Show 200 v1", "200");
        store.insert_media(&show).unwrap();
        publish_file(
            store,
            &lib_uuid,
            &show,
            &ep1,
            UnitKey::new(1, 1),
            api::job_loop::unix_now() - DAY_SECS,
        );
        lib_id
    };

    let app = router(state.clone());
    let (scan_status, scan_body) = json_body(
        app.clone()
            .oneshot(req(
                "POST",
                &format!("/api/v1/libraries/{lib_id}/scan"),
                Value::Null,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(scan_status, StatusCode::ACCEPTED, "{scan_body}");
    let op_id = scan_body["data"]["operation_id"].as_str().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let (st, body) = json_body(
            app.clone()
                .oneshot(req(
                    "GET",
                    &format!("/api/v1/libraries/{lib_id}/scan-operations/{op_id}"),
                    Value::Null,
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        match body["data"]["status"].as_str() {
            Some("completed") | Some("succeeded") => break,
            Some("failed") | Some("cancelled") => panic!("scan operation failed: {body}"),
            _ if std::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            _ => panic!("scan operation timed out: {body}"),
        }
    }

    let ep2_nfo = ep2.with_extension("nfo");
    assert!(
        ep2_nfo.is_file(),
        "expected immediate episode NFO for S01E02"
    );
    assert!(
        std::fs::read_to_string(&ep2_nfo)
            .unwrap()
            .contains("Ep2 v1")
    );
    let ep2_still = season_dir.join("Show - S01E02-thumb.jpg");
    assert!(
        ep2_still.is_file(),
        "expected immediate episode still for S01E02"
    );
}

#[tokio::test]
async fn global_refresh_skips_old_ended_and_stale_ongoing_items() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let mock = MockTmdb::new(1, "Returning Series");
    let poster = Arc::new(Mutex::new(Ok(b"img".to_vec())));
    let state = make_state(tmp.path(), mock.clone(), poster);
    let app = router(state.clone());

    let now = api::job_loop::unix_now();
    let movies_dir = tmp.path().join("movies");
    let tv_dir = tmp.path().join("tv");
    std::fs::create_dir_all(&movies_dir).unwrap();
    std::fs::create_dir_all(&tv_dir).unwrap();

    let old_movie = make_media(MediaKind::Movie, "Old Movie", "701");
    let ended_tv = make_media(MediaKind::Tv, "Ended TV", "702");
    let recent_movie = make_media(MediaKind::Movie, "Recent Movie", "703");
    let sub_only = make_media(MediaKind::Movie, "Sub Only", "704");

    {
        let store = state.store();
        let store = store.as_ref();
        let movie_lib: LibraryId = store
            .create_library(
                MediaKind::Movie,
                "Movies",
                &[movies_dir.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap()
            .id
            .parse()
            .unwrap();
        let tv_lib: LibraryId = store
            .create_library(
                MediaKind::Tv,
                "TV",
                &[tv_dir.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap()
            .id
            .parse()
            .unwrap();
        store.insert_media(&old_movie).unwrap();
        publish_file(
            store,
            &movie_lib,
            &old_movie,
            &movies_dir.join("Old/Old.mkv"),
            UnitKey::WHOLE,
            now - 30 * DAY_SECS,
        );
        store.insert_media(&ended_tv).unwrap();
        publish_file(
            store,
            &tv_lib,
            &ended_tv,
            &tv_dir.join("Ended/Season 1/Ended - S01E01.mkv"),
            UnitKey::new(1, 1),
            now - 30 * DAY_SECS,
        );
        // Adopt Ended status for ended_tv
        let fields = MetadataFields {
            title: FieldValue::Value("Ended TV".into()),
            status: FieldValue::Value("Ended".into()),
            ..Default::default()
        };
        let rev = store.media_revision(ended_tv.id).unwrap().unwrap_or(0);
        store
            .adopt_metadata(
                &domain::MetadataAdoption {
                    media_id: ended_tv.id,
                    scope: EntityScope::Work,
                    locale: "zh-CN".into(),
                    source: "tmdb".into(),
                    provider_entity_id: "702".into(),
                    provider_work_id: "702".into(),
                    fetched_at: now * 1000,
                    normalized: domain::NormalizedMetadata {
                        fields,
                        field_origins: HashMap::new().into_iter().collect(),
                    },
                    expected_revision: Some(rev),
                    preferences: domain::MetadataPreferences {
                        language_priority: vec!["zh-CN".into()],
                        cert_country_priority: Vec::new(),
                    },
                },
                now * 1000,
            )
            .unwrap();

        store.insert_media(&recent_movie).unwrap();
        publish_file(
            store,
            &movie_lib,
            &recent_movie,
            &movies_dir.join("Recent/Recent.mkv"),
            UnitKey::WHOLE,
            now - 2 * DAY_SECS,
        );
        store.insert_media(&sub_only).unwrap();
        let filter = domain::Filter {
            id: domain::FilterId::new(),
            name: "f".into(),
            atoms: vec![],
            keep_old_versions: false,
        };
        store.insert_filter(&filter).unwrap();
        let user_id = store.list_users().unwrap()[0].id;
        store
            .insert_subscribe(&domain::Subscribe {
                id: domain::SubscribeId::new(),
                user_id,
                media_id: sub_only.id,
                coverage: domain::Coverage::Movie,
                fetch_mode: domain::FetchMode::Search,
                filter_id: filter.id,
                wash_cut: false,
                wash_cut_filter_id: None,
                keep_old_versions: false,
                full_season_pack: false,
                downloader_id: None,
                library_id: None,
                follow_future: false,
                search_interval_secs: 1800,
                tracking_state: "active".into(),
            })
            .unwrap();
    }

    // Disable other global defs (e.g. `scrape`) so only `catalog_refresh` issues TMDB calls.
    let (_, all_defs) = json_body(
        app.clone()
            .oneshot(req("GET", "/api/v1/jobs?scope=system", Value::Null))
            .await
            .unwrap(),
    )
    .await;
    for def in all_defs["data"].as_array().unwrap() {
        if def["kind"] != "catalog_refresh" && def["enabled"] == true {
            let id = def["id"].as_str().unwrap();
            let _ = app
                .clone()
                .oneshot(req(
                    "PATCH",
                    &format!("/api/v1/jobs/{id}"),
                    json!({ "enabled": false }),
                ))
                .await
                .unwrap();
        }
    }
    mock.calls.lock().clear();
    run_global_catalog_refresh_job(&app).await;
    let calls = mock.calls.lock().clone();
    assert!(
        calls.iter().any(|c| c.contains("/703")),
        "recent movie must refresh: {calls:?}"
    );
    assert!(
        calls.iter().any(|c| c.contains("/704")),
        "active subscribe must refresh: {calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c.contains("/701")),
        "old movie must be skipped: {calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c.contains("/702")),
        "old ended TV must be skipped: {calls:?}"
    );
}

#[derive(Default)]
struct CompletedFilesDownloader(Mutex<HashMap<String, Vec<std::path::PathBuf>>>);

impl downloader::Downloader for CompletedFilesDownloader {
    fn submit_verified(
        &self,
        payload: &downloader::SubmitPayload,
        _options: &downloader::SubmitOptions,
    ) -> Result<downloader::ClientSubmitResult, downloader::DownloaderError> {
        Ok(downloader::ClientSubmitResult::Added {
            already_owned: false,
            info_hash: payload.info_hash().to_string(),
            receipt: None,
        })
    }
    fn remove(&self, _: &domain::Torrent, _: bool) -> Result<(), downloader::DownloaderError> {
        Ok(())
    }
    fn completed_files(
        &self,
        torrent: &domain::Torrent,
    ) -> Result<Vec<std::path::PathBuf>, downloader::DownloaderError> {
        Ok(self
            .0
            .lock()
            .get(&torrent.enclosure)
            .cloned()
            .unwrap_or_default())
    }
}

#[tokio::test]
async fn transfer_refreshes_intake_metadata_even_with_default_transfer_scrape_false() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let tv_dir = tmp.path().join("tv");
    let stage = tmp.path().join("stage");
    std::fs::create_dir_all(&tv_dir).unwrap();
    std::fs::create_dir_all(&stage).unwrap();

    let mock = MockTmdb::new(1, "Returning Series");
    let poster_bytes = Arc::new(Mutex::new(Ok(b"\xff\xd8\xff\xe0POSTER_V1".to_vec())));
    let dl = Arc::new(CompletedFilesDownloader::default());
    let store = Store::open(&data).unwrap();
    let tmdb = Tmdb::new(mock.clone(), &data.join("cache.db")).unwrap();
    let catalog = TmdbCatalog::new(tmdb);
    let state = ApiState::new(
        store,
        TOKEN.into(),
        RegistrySnapshot::builtin().unwrap(),
        Arc::new(NoFetch),
        dl.clone(),
    )
    .unwrap()
    .with_catalog(catalog)
    .with_poster_fetch(Arc::new(MutablePosterFetch {
        bytes: poster_bytes,
    }));

    let media = make_media(MediaKind::Tv, "Show 501", "501");
    let (sub_id, source_file) = {
        let store = state.store();
        let store = store.as_ref();
        // Default transfer_settings.scrape must remain false (matches real instances).
        assert!(
            !store.transfer_settings().unwrap().scrape,
            "default transfer_settings.scrape should be false"
        );
        let tv_lib: LibraryId = store
            .create_library(
                MediaKind::Tv,
                "TV",
                &[tv_dir.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap()
            .id
            .parse()
            .unwrap();
        let filter = domain::Filter {
            id: domain::FilterId::new(),
            name: "f".into(),
            atoms: vec![],
            keep_old_versions: false,
        };
        store.insert_filter(&filter).unwrap();
        store.insert_media(&media).unwrap();
        let user_id = store.list_users().unwrap()[0].id;
        let sub_id = domain::SubscribeId::new();
        store
            .insert_subscribe(&domain::Subscribe {
                id: sub_id,
                user_id,
                media_id: media.id,
                coverage: domain::Coverage::Tv {
                    season: 1,
                    episode_from: 1,
                    episode_to: Some(2),
                },
                fetch_mode: domain::FetchMode::Search,
                filter_id: filter.id,
                wash_cut: false,
                wash_cut_filter_id: None,
                keep_old_versions: false,
                full_season_pack: false,
                downloader_id: None,
                library_id: Some(tv_lib),
                follow_future: false,
                search_interval_secs: 1800,
                tracking_state: "active".into(),
            })
            .unwrap();

        let source_file = stage.join("Show.501.2025.S01E01.1080p.WEB-DL.mkv");
        std::fs::write(&source_file, b"fake-mkv-bytes").unwrap();
        let torrent = domain::Torrent {
            site_id: domain::SiteId::new(),
            id: Some("1".into()),
            title: "Show.501.2025.S01E01.1080p.WEB-DL".into(),
            enclosure: "https://example.test/show501-e01.torrent".into(),
            detail_url: None,
            size_bytes: Some(14),
            seeders: Some(10),
            leechers: Some(0),
            snatched: Some(5),
            upload_time: None,
            category: None,
            free: false,
            free_2x: false,
            free_until: None,
            hr: Some(false),
            imdb_id: None,
            poster_url: None,
        };
        dl.0.lock()
            .insert(torrent.enclosure.clone(), vec![source_file.clone()]);
        store
            .record_pending_submission(
                sub_id,
                100,
                &api::store::PendingDownload {
                    submitted_at: Some(1000),
                    torrent,
                    release_override: None,
                    downloader_id: None,
                },
            )
            .unwrap();
        (sub_id, source_file)
    };
    assert!(source_file.is_file());

    let transfer_state = state.clone();
    tokio::task::spawn_blocking(move || api::worker::transfer_one(&transfer_state, sub_id))
        .await
        .unwrap()
        .expect("transfer_one should succeed");

    let coverages = state.store().file_coverage_for_media(media.id).unwrap();
    assert_eq!(coverages.len(), 1, "expected 1 transferred file");
    let ep_path = &coverages[0].file.path;
    assert!(ep_path.is_file(), "transferred video must exist");
    let season_dir = ep_path.parent().unwrap();
    let show_dir = season_dir.parent().unwrap();
    let tvshow_nfo = show_dir.join("tvshow.nfo");
    let ep_nfo = ep_path.with_extension("nfo");
    let poster = season_dir.join("poster.jpg");
    let backdrop = show_dir.join("fanart.jpg");
    let still = ep_path.with_file_name(format!(
        "{}-thumb.jpg",
        ep_path.file_stem().unwrap().to_string_lossy()
    ));

    assert!(
        tvshow_nfo.is_file(),
        "tvshow.nfo must be created on transfer"
    );
    assert!(ep_nfo.is_file(), "episode .nfo must be created on transfer");
    assert!(poster.is_file(), "poster.jpg must be created on transfer");
    assert!(backdrop.is_file(), "fanart.jpg must be created on transfer");
    assert!(still.is_file(), "episode still must be created on transfer");

    let tvshow_xml = std::fs::read_to_string(&tvshow_nfo).unwrap();
    let ep_xml = std::fs::read_to_string(&ep_nfo).unwrap();
    assert!(
        tvshow_xml.contains("<plot>Show overview v1</plot>"),
        "tvshow.nfo: {tvshow_xml}"
    );
    assert!(ep_xml.contains("Ep1 v1"), "episode.nfo: {ep_xml}");
}

#[tokio::test]
async fn review_efae_tv_keep_season_art() {
    check_tv_refresh(true).await;
}

#[tokio::test]
async fn review_efae_tv_adopt_without_nfo() {
    check_tv_refresh(false).await;
}

async fn check_tv_refresh(mirror_nfo: bool) {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let mock = MockTmdb::new(1, "Returning Series");
    let poster = Arc::new(Mutex::new(Ok(b"img-v1".to_vec())));
    let state = make_state(tmp.path(), mock.clone(), poster.clone());
    let app = router(state.clone());
    let tv_dir = tmp.path().join("tv");
    std::fs::create_dir_all(&tv_dir).unwrap();
    let tv_show = make_media(MediaKind::Tv, "Show 200 v1", "200");
    let ep1_path = tv_dir.join("Show/Season 1/Show - S01E01.mkv");
    let store = state.store();
    let lib: LibraryId = store
        .create_library(
            MediaKind::Tv,
            "TV",
            &[tv_dir.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap()
        .id
        .parse()
        .unwrap();
    store.insert_media(&tv_show).unwrap();
    publish_file(
        &store,
        &lib,
        &tv_show,
        &ep1_path,
        UnitKey::new(1, 1),
        api::job_loop::unix_now() - DAY_SECS,
    );
    let (status, _) = json_body(
        app.clone()
            .oneshot(req(
                "PUT",
                "/api/v1/settings/scrape",
                json!({"setting": {"mirror_nfo": mirror_nfo, "mirror_images": true}}),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    run_global_catalog_refresh_job(&app).await;
    let season = ep1_path.parent().unwrap().join("poster.jpg");
    std::fs::write(&season, b"season-art").unwrap();
    *mock.version.lock() = 2;
    *poster.lock() = Ok(b"img-v2".to_vec());
    run_global_catalog_refresh_job(&app).await;
    if mirror_nfo {
        assert_eq!(std::fs::read(&season).unwrap(), b"season-art");
        assert_eq!(
            std::fs::read(tv_dir.join("Show/poster.jpg")).unwrap(),
            b"img-v2"
        );
    } else {
        assert!(!ep1_path.with_extension("nfo").exists());
        let eps = store
            .adopted_episode_metadata(tv_show.id, 1, None, "zh-CN")
            .unwrap();
        assert_eq!(
            eps.iter()
                .find(|e| e.episode == 1)
                .and_then(|e| e.title.as_deref()),
            Some("Ep1 v2")
        );
    }
}

#[tokio::test]
async fn review_efae_tv_locked_show_poster_and_fetch_failure_preserve_file() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let mock = MockTmdb::new(1, "Returning Series");
    let poster = Arc::new(Mutex::new(Ok(b"img-v1".to_vec())));
    let state = make_state(tmp.path(), mock.clone(), poster.clone());
    let app = router(state.clone());
    let tv_dir = tmp.path().join("tv");
    std::fs::create_dir_all(&tv_dir).unwrap();
    let tv_show = make_media(MediaKind::Tv, "Show 201 v1", "201");
    let ep1_path = tv_dir.join("Show201/Season 1/Show201 - S01E01.mkv");
    let show_poster = tv_dir.join("Show201/poster.jpg");
    let store = state.store();
    let lib: LibraryId = store
        .create_library(
            MediaKind::Tv,
            "TV",
            &[tv_dir.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap()
        .id
        .parse()
        .unwrap();
    store.insert_media(&tv_show).unwrap();
    publish_file(
        &store,
        &lib,
        &tv_show,
        &ep1_path,
        UnitKey::new(1, 1),
        api::job_loop::unix_now() - DAY_SECS,
    );
    let _ = json_body(
        app.clone()
            .oneshot(req(
                "PUT",
                "/api/v1/settings/scrape",
                json!({"setting": {"mirror_nfo": true, "mirror_images": true}}),
            ))
            .await
            .unwrap(),
    )
    .await;
    run_global_catalog_refresh_job(&app).await;
    assert_eq!(std::fs::read(&show_poster).unwrap(), b"img-v1");

    // Lock poster: refresh must preserve existing show-root poster.
    store
        .put_setting(
            &format!("artwork.{}", tv_show.id),
            &json!({"poster_locked": true}).to_string(),
        )
        .unwrap();
    *mock.version.lock() = 2;
    *poster.lock() = Ok(b"img-v2".to_vec());
    run_global_catalog_refresh_job(&app).await;
    assert_eq!(std::fs::read(&show_poster).unwrap(), b"img-v1");

    // Unlock and fail fetch: existing show-root poster must remain intact.
    store
        .put_setting(
            &format!("artwork.{}", tv_show.id),
            &json!({"poster_locked": false}).to_string(),
        )
        .unwrap();
    *mock.version.lock() = 3;
    *poster.lock() = Err("boom".into());
    run_global_catalog_refresh_job(&app).await;
    assert_eq!(std::fs::read(&show_poster).unwrap(), b"img-v1");
}

#[tokio::test]
async fn review048a_poster_outside() {
    review048a_tv(true, false).await;
}
#[tokio::test]
async fn review048a_poster_outside_nfo_on() {
    review048a_tv(true, true).await;
}
#[tokio::test]
async fn review048a_stored_poster() {
    review048a_tv(false, true).await;
}
async fn review048a_tv(boundary: bool, mirror_nfo: bool) {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let mock = MockTmdb::new(1, "Returning Series");
    let poster = Arc::new(Mutex::new(Ok(b"img-v1".to_vec())));
    let state = make_state(tmp.path(), mock.clone(), poster.clone());
    let app = router(state.clone());
    let tv_dir = tmp.path().join("tv");
    std::fs::create_dir_all(&tv_dir).unwrap();
    let tv_show = make_media(MediaKind::Tv, "Show 200 v1", "200");
    let ep1_path = tv_dir.join("Show/Season 1/Show - S01E01.mkv");
    let root = if boundary {
        ep1_path.parent().unwrap()
    } else {
        &tv_dir
    };
    std::fs::create_dir_all(root).unwrap();
    let store = state.store();
    let lib: LibraryId = store
        .create_library(
            MediaKind::Tv,
            "TV",
            &[root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap()
        .id
        .parse()
        .unwrap();
    store.insert_media(&tv_show).unwrap();
    publish_file(
        &store,
        &lib,
        &tv_show,
        &ep1_path,
        UnitKey::new(1, 1),
        api::job_loop::unix_now() - DAY_SECS,
    );
    let (status, _) = json_body(
        app.clone()
            .oneshot(req(
                "PUT",
                "/api/v1/settings/scrape",
                json!({"setting": {"mirror_nfo": mirror_nfo, "mirror_images": true}}),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let season = ep1_path.parent().unwrap().join("poster.jpg");
    let show = tv_dir.join("Show/poster.jpg");
    let nfo = tv_dir.join("Show/tvshow.nfo");
    let backdrop = tv_dir.join("Show/fanart.jpg");
    std::fs::write(&backdrop, b"original-backdrop").unwrap();
    std::fs::write(&season, b"season-art").unwrap();
    std::fs::write(&show, b"keep-me").unwrap();

    *mock.version.lock() = 2;
    *poster.lock() = Ok(b"img-v2".to_vec());
    run_global_catalog_refresh_job(&app).await;
    let file = store
        .file_coverage_by_path(ep1_path.to_str().unwrap())
        .unwrap()
        .unwrap()
        .file;
    let resp = app
        .clone()
        .oneshot(
            Request::get(format!("/api/v1/posters/{}", file.file_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = to_bytes(resp.into_body(), 8192).await.unwrap();
    let info = std::fs::read(&nfo).unwrap_or_default();

    eprintln!(
        "db={:?}, served={:?}, show={:?}, nfo.len={}",
        file.poster_path,
        bytes,
        String::from_utf8_lossy(&std::fs::read(&show).unwrap()),
        info.len()
    );
    assert_eq!(std::fs::read(&season).unwrap(), b"season-art");
    if boundary {
        eprintln!("backdrop={:?}", std::fs::read(&backdrop).unwrap());
        if mirror_nfo {
            assert!(!nfo.exists());
        }
        assert_eq!(std::fs::read(&show).unwrap(), b"keep-me");
        assert_eq!(std::fs::read(&backdrop).unwrap(), b"original-backdrop");
    } else {
        assert_eq!(std::fs::read(&show).unwrap(), b"img-v2");
        assert_eq!(file.poster_path.as_deref(), Some(show.as_path()));
        assert_eq!(bytes.as_ref(), b"img-v2");
    }
}

#[tokio::test]
async fn review048a_backdrop() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let mock = MockTmdb::new(1, "Returning Series");
    let poster = Arc::new(Mutex::new(Ok(b"img-v1".to_vec())));
    let state = make_state(tmp.path(), mock.clone(), poster.clone());
    let app = router(state.clone());
    let movie_dir = tmp.path().join("tv");
    std::fs::create_dir_all(&movie_dir).unwrap();
    let movie = make_media(MediaKind::Movie, "Movie 100 v1", "100");
    let video = movie_dir.join("Movie/Movie.mkv");
    let root = &movie_dir;
    std::fs::create_dir_all(root).unwrap();
    let store = state.store();
    let lib: LibraryId = store
        .create_library(
            MediaKind::Movie,
            "Movies",
            &[root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap()
        .id
        .parse()
        .unwrap();
    store.insert_media(&movie).unwrap();
    publish_file(
        &store,
        &lib,
        &movie,
        &video,
        UnitKey::WHOLE,
        api::job_loop::unix_now() - DAY_SECS,
    );
    let (status, _) = json_body(
        app.clone()
            .oneshot(req(
                "PUT",
                "/api/v1/settings/scrape",
                json!({"setting": {"mirror_nfo": false, "mirror_images": true}}),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let target = video.parent().unwrap().join("fanart.jpg");
    let url = format!("/api/v1/libraries/{lib}/items/{}/artwork/upload", movie.id);
    let (code, body) = json_body(
        app.clone()
            .oneshot(req(
                "POST",
                &url,
                json!({"kind":"backdrop","data_url":"data:image/jpeg;base64,/9j/bWFudWFs"}),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["locked"], true);
    let original = std::fs::read(&target).unwrap();
    assert!(original.ends_with(b"manual"));
    *mock.version.lock() = 2;
    *poster.lock() = Ok(b"img-v2".to_vec());
    run_global_catalog_refresh_job(&app).await;
    assert_eq!(std::fs::read(&target).unwrap(), original);
}

struct HideOnStat {
    store: Arc<Store>,
    library_id: String,
    once: AtomicBool,
}
impl api::file_stat_read::FileStatRead for HideOnStat {
    fn read_nfo(&self, _: &Path) -> Option<library::NfoMeta> {
        None
    }
    fn metadata(&self, p: &Path) -> std::io::Result<std::fs::Metadata> {
        let meta = std::fs::metadata(p)?;
        if !self.once.swap(true, Ordering::SeqCst) {
            self.store.begin_library_removal(&self.library_id).unwrap();
        }
        Ok(meta)
    }
}
#[tokio::test]
async fn review048a_control_hidden_early() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let mock = MockTmdb::new(1, "Returning Series");
    let poster = Arc::new(Mutex::new(Ok(b"img-v1".to_vec())));
    let state = make_state(tmp.path(), mock.clone(), poster.clone());

    let tv_dir = tmp.path().join("tv");
    std::fs::create_dir_all(&tv_dir).unwrap();
    let tv_show = make_media(MediaKind::Tv, "Show 200 v1", "200");
    let ep1_path = tv_dir.join("Show/Season 1/Show - S01E01.mkv");
    let root = &tv_dir;
    std::fs::create_dir_all(root).unwrap();
    let store = state.store();
    let lib: LibraryId = store
        .create_library(
            MediaKind::Tv,
            "TV",
            &[root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap()
        .id
        .parse()
        .unwrap();
    store.insert_media(&tv_show).unwrap();
    publish_file(
        &store,
        &lib,
        &tv_show,
        &ep1_path,
        UnitKey::new(1, 1),
        api::job_loop::unix_now() - DAY_SECS,
    );
    let app = router(state.with_file_stat_read(Arc::new(HideOnStat {
        store: store.clone(),
        library_id: lib.to_string(),
        once: AtomicBool::new(false),
    })));
    let (status, _) = json_body(
        app.clone()
            .oneshot(req(
                "PUT",
                "/api/v1/settings/scrape",
                json!({"setting": {"mirror_nfo": true, "mirror_images": true}}),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let nfo = ep1_path.with_extension("nfo");
    assert!(!nfo.exists());
    run_global_catalog_refresh_job(&app).await;
    assert!(!store.library_accepts_work(&lib.to_string()).unwrap());
    assert!(!nfo.exists(), "created episode NFO after removing library");
}

#[tokio::test]
async fn review048a_ctrl_symlink_sidecar_skipped() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let mock = MockTmdb::new(1, "Returning Series");
    let poster = Arc::new(Mutex::new(Ok(b"img-v1".to_vec())));
    let state = make_state(tmp.path(), mock.clone(), poster.clone());

    let outside = tmp.path().join("outside-target.jpg");
    std::fs::write(&outside, b"do-not-touch").unwrap();
    let tv_dir = tmp.path().join("tv");
    let show_dir = tv_dir.join("Show");
    let ep1_path = show_dir.join("Season 1/Show - S01E01.mkv");
    std::fs::create_dir_all(ep1_path.parent().unwrap()).unwrap();
    std::fs::write(&ep1_path, b"video").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, show_dir.join("poster.jpg")).unwrap();

    let store = state.store();
    let lib: LibraryId = store
        .create_library(
            MediaKind::Tv,
            "TV",
            &[tv_dir.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap()
        .id
        .parse()
        .unwrap();
    let tv_show = make_media(MediaKind::Tv, "Show 200 v1", "200");
    store.insert_media(&tv_show).unwrap();
    publish_file(
        &store,
        &lib,
        &tv_show,
        &ep1_path,
        UnitKey::new(1, 1),
        api::job_loop::unix_now() - DAY_SECS,
    );
    let app = router(state);
    let (status, _) = json_body(
        app.clone()
            .oneshot(req(
                "PUT",
                "/api/v1/settings/scrape",
                json!({"setting": {"mirror_nfo": false, "mirror_images": true}}),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    *mock.version.lock() = 2;
    *poster.lock() = Ok(b"img-v2".to_vec());
    run_global_catalog_refresh_job(&app).await;
    assert_eq!(std::fs::read(&outside).unwrap(), b"do-not-touch");
}

#[tokio::test]
async fn review048a_ctrl_bidirectional_artwork_locks() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let mock = MockTmdb::new(1, "Returning Series");
    let poster = Arc::new(Mutex::new(Ok(b"img-v1".to_vec())));
    let state = make_state(tmp.path(), mock.clone(), poster.clone());

    let tv_dir = tmp.path().join("tv");
    let show_dir = tv_dir.join("Show");
    let ep1_path = show_dir.join("Season 1/Show - S01E01.mkv");
    std::fs::create_dir_all(ep1_path.parent().unwrap()).unwrap();
    std::fs::write(&ep1_path, b"video").unwrap();
    let store = state.store();
    let lib: LibraryId = store
        .create_library(
            MediaKind::Tv,
            "TV",
            &[tv_dir.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap()
        .id
        .parse()
        .unwrap();
    let tv_show = make_media(MediaKind::Tv, "Show 200 v1", "200");
    store.insert_media(&tv_show).unwrap();
    publish_file(
        &store,
        &lib,
        &tv_show,
        &ep1_path,
        UnitKey::new(1, 1),
        api::job_loop::unix_now() - DAY_SECS,
    );
    let app = router(state);
    // Lock poster via upload (JPEG magic header).
    use base64::Engine;
    let jpg_b64 =
        base64::engine::general_purpose::STANDARD.encode(b"\xff\xd8\xff\xe0poster-manual");
    let (s, _) = json_body(
        app.clone()
            .oneshot(req(
                "POST",
                &format!(
                    "/api/v1/libraries/{lib}/items/{}/artwork/upload",
                    tv_show.id
                ),
                json!({"kind": "poster", "data_url": format!("data:image/jpeg;base64,{jpg_b64}")}),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (_, view) = json_body(
        app.clone()
            .oneshot(req(
                "GET",
                &format!(
                    "/api/v1/libraries/{lib}/items/{}/artwork/candidates",
                    tv_show.id
                ),
                json!({}),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(view["data"]["poster_locked"], true);
    assert_eq!(view["data"]["backdrop_locked"], false);

    // Lock backdrop independently.
    let bg_b64 = base64::engine::general_purpose::STANDARD.encode(b"\xff\xd8\xff\xe0bg-manual");
    let (s, _) = json_body(
        app.clone()
            .oneshot(req(
                "POST",
                &format!(
                    "/api/v1/libraries/{lib}/items/{}/artwork/upload",
                    tv_show.id
                ),
                json!({"kind": "backdrop", "data_url": format!("data:image/jpeg;base64,{bg_b64}")}),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    // Unlock backdrop; poster MUST stay locked.
    let (s, _) = json_body(
        app.clone()
            .oneshot(req(
                "POST",
                &format!(
                    "/api/v1/libraries/{lib}/items/{}/artwork/select",
                    tv_show.id
                ),
                json!({"kind": "backdrop"}),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (_, view) = json_body(
        app.clone()
            .oneshot(req(
                "GET",
                &format!(
                    "/api/v1/libraries/{lib}/items/{}/artwork/candidates",
                    tv_show.id
                ),
                json!({}),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(view["data"]["poster_locked"], true);
    assert_eq!(view["data"]["backdrop_locked"], false);
}
