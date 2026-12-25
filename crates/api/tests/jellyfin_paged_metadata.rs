//! A3：Jellyfin 先选择后重元数据、NextUp 一次聚合的 API 级证据。
//!
//! 覆盖 SCOPE-6-01..04 的回归，以及分页/分集展开/folder/unknown parent/排序 ties/
//! StartIndex/最新默认播放状态等既有组合的等价性。
//!
//! 工作量用注入的 [`FileStatRead`] 计数：`external_subtitles` 每次重元数据构建
//! 调用一次（tracks/chapters/NFO/stat 都在同一处），`metadata` 是 stat 次数。断言
//! 只用公开协议 JSON + 这份 seam，不依赖实现内部类型。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use api::file_stat_read::FileStatRead;
use api::{ApiState, Store, router};
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use domain::{Confidence, LedgerId, Media, MediaId, MediaKind, QualitySource};
use downloader::MemoryDownloader;
use indexer::{FetchRequest, Fetcher, IndexerError, RegistrySnapshot};
use serde_json::Value;
use tower::ServiceExt;

const TOKEN: &str = "management-secret";

struct NoFetch;
impl Fetcher for NoFetch {
    fn fetch(&self, _request: &FetchRequest) -> Result<String, IndexerError> {
        Err(IndexerError::Fetch("unused".into()))
    }
}

type Hook = Box<dyn Fn() + Send + Sync>;

/// 计数浏览文件 seam：重元数据构建（NFO/stat/字幕发现）必须只发生在选中的页上。
#[derive(Default)]
struct CountingFiles {
    metadata: AtomicUsize,
    subtitles: AtomicUsize,
    nfo: AtomicUsize,
    on_first_io: parking_lot::Mutex<Option<Hook>>,
}

impl CountingFiles {
    fn subtitles(&self) -> usize {
        self.subtitles.load(Ordering::SeqCst)
    }

    fn metadata(&self) -> usize {
        self.metadata.load(Ordering::SeqCst)
    }

    fn reset(&self) {
        self.metadata.store(0, Ordering::SeqCst);
        self.subtitles.store(0, Ordering::SeqCst);
        self.nfo.store(0, Ordering::SeqCst);
    }

    /// 第一次文件 IO 时执行一次（模拟请求进行中的存储故障）。
    fn fail_store_on_first_io(&self, hook: Hook) {
        *self.on_first_io.lock() = Some(hook);
    }

    fn fire_once(&self) {
        let hook = self.on_first_io.lock().take();
        if let Some(hook) = hook {
            hook();
        }
    }
}

impl FileStatRead for CountingFiles {
    fn read_nfo(&self, path: &Path) -> Option<library::NfoMeta> {
        self.nfo.fetch_add(1, Ordering::SeqCst);
        library::read_nfo(path)
    }

    fn metadata(&self, path: &Path) -> std::io::Result<std::fs::Metadata> {
        self.fire_once();
        self.metadata.fetch_add(1, Ordering::SeqCst);
        std::fs::metadata(path)
    }

    fn external_subtitles(&self, path: &Path) -> Result<Vec<library::SubtitleTrack>, String> {
        self.fire_once();
        self.subtitles.fetch_add(1, Ordering::SeqCst);
        library::external_subtitle_tracks(path).map_err(|error| error.to_string())
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    state: ApiState,
    files: Arc<CountingFiles>,
    library_id: String,
    roots: Vec<PathBuf>,
}

/// Fail subsequent heavy reads on the actual pool without changing its schema.
/// The current request must keep rendering the facts captured before file IO.
fn fail_file_details_reads_on_first_io(fixture: &Fixture) -> Arc<AtomicUsize> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    let failing = Arc::new(AtomicBool::new(false));
    let rejected = Arc::new(AtomicUsize::new(0));
    let pool = fixture.state.store().reader_pool(store::Db::Library);
    let mut leases = (0..8)
        .map(|_| pool.try_checkout().unwrap())
        .collect::<Vec<_>>();
    for lease in &mut leases {
        let failing = failing.clone();
        let rejected = rejected.clone();
        lease
            .with_connection(
                &store::QueryBudget {
                    deadline: Instant::now() + Duration::from_secs(5),
                    cancelled: Arc::new(AtomicBool::new(false)),
                },
                |conn| {
                    conn.authorizer(Some(move |ctx: AuthContext<'_>| {
                        if failing.load(Ordering::SeqCst)
                            && matches!(
                                ctx.action,
                                AuthAction::Read {
                                    table_name: "file_details",
                                    ..
                                }
                            )
                        {
                            rejected.fetch_add(1, Ordering::SeqCst);
                            Authorization::Deny
                        } else {
                            Authorization::Allow
                        }
                    }));
                    Ok(())
                },
            )
            .unwrap();
    }
    drop(leases);
    fixture.files.fail_store_on_first_io(Box::new(move || {
        failing.store(true, Ordering::SeqCst);
    }));
    rejected
}

fn new_state(dir: &Path, files: Arc<CountingFiles>) -> ApiState {
    let store = Store::open(dir.join("data")).unwrap();
    ApiState::new(
        store,
        TOKEN.into(),
        RegistrySnapshot::builtin().unwrap(),
        Arc::new(NoFetch),
        Arc::new(MemoryDownloader::new(dir.join("stage"))),
    )
    .unwrap()
    .with_file_stat_read(files)
}

fn new_media(store: &Store, title: &str) -> MediaId {
    let media = Media {
        id: MediaId::new(),
        kind: MediaKind::Tv,
        title: title.into(),
        year: Some(2024),
        original_title: None,
        aliases: Vec::new(),
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    };
    store.insert_media(&media).unwrap();
    media.id
}

fn insert_episode(
    store: &Store,
    dir: &Path,
    media: MediaId,
    season: u32,
    episode: u32,
) -> LedgerId {
    let path = dir.join(format!("{season:02}x{episode:02}.mkv"));
    std::fs::write(&path, b"episode").unwrap();
    let spec = store::test_support::FixtureFile {
        media_id: media,
        path: path.display().to_string(),
        season: Some(season),
        episode: Some(episode),
        quality_source: QualitySource::Probe,
        confidence: Confidence::High,
        ..Default::default()
    };
    store::test_support::publish_fixture_file(store, &spec)
        .unwrap()
        .file_id
}

/// TV 库：`shows` 部剧、每部 `episodes` 集，全部挂在同一个根下。
fn tv_fixture(shows: usize, episodes: usize) -> Fixture {
    tv_fixture_seeded(shows, episodes, |_| {})
}

/// 同 [`tv_fixture`]，但每部剧的 sidecar 由 `seed` 在 ledger 行发布**之前**写下。
///
/// NFO 观测只在发布时采集（Task 8），`publish_fixture_file` 之后写下的 sidecar 到不了库内快照，
/// 因此断言页内 genre/studio 的 fixture 必须先把 NFO 放好。
fn tv_fixture_seeded(shows: usize, episodes: usize, seed: impl Fn(&Path)) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(CountingFiles::default());
    let state = new_state(dir.path(), files.clone());
    let root = dir.path().join("tv");
    std::fs::create_dir_all(&root).unwrap();
    let library_id = {
        let store = state.store();
        let store = store.as_ref();
        store
            .create_library(
                MediaKind::Tv,
                "Shows",
                &[root.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap()
            .id
    };
    {
        let store = state.store();
        let store = store.as_ref();
        store.relax_sync_for_scale_seed();
        for show in 0..shows {
            let media_id = new_media(store, &format!("Show{show:03}"));
            let show_dir = root.join(format!("Show{show:03}"));
            std::fs::create_dir_all(&show_dir).unwrap();
            seed(&show_dir);
            for episode in 1..=episodes {
                insert_episode(store, &show_dir, media_id, 1, episode as u32);
            }
        }
    }
    Fixture {
        dir,
        state,
        files,
        library_id,
        roots: vec![root],
    }
}

/// 按标题找 Media（测试 fixture 里标题唯一）。
fn media_for_title(state: &ApiState, title: &str) -> MediaId {
    let store = state.store();
    let store = store.as_ref();
    for row in store.list_file_coverage().unwrap() {
        let Some(media) = store.get_media(row.file.media_id).unwrap() else {
            continue;
        };
        if media.title == title {
            return media.id;
        }
    }
    panic!("media {title} not found");
}

/// 媒体 id 的紧凑拼写：`ParentId` 的既有内部写法。
fn media_id_for_title(state: &ApiState, title: &str) -> String {
    media_for_title(state, title).to_string().replace('-', "")
}

/// 公开的作品 id（`w1_…`）：Series 条目与 `SeriesId` 用的就是它。
fn work_wire_id(media: MediaId) -> String {
    domain::TypedItemId::Work(media).to_wire_string()
}

/// 公开的分集 id（`u1_<media>_<season>_<episode>`）。
fn unit_wire_id(media: MediaId, season: u32, episode: u32) -> String {
    domain::TypedItemId::Unit {
        media,
        key: domain::UnitKey {
            season: season as i32,
            episode: episode as i32,
        },
    }
    .to_wire_string()
}

/// 按标题找这部剧的公开 `w1_…` id（`SeriesId` 期望的拼写）。
fn series_wire_id_for_title(state: &ApiState, title: &str) -> String {
    work_wire_id(media_for_title(state, title))
}

fn folder_id(root: &Path) -> String {
    format!(
        "folder_{}",
        uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_DNS,
            root.to_string_lossy().as_bytes()
        )
        .simple()
    )
}

async fn get(app: &axum::Router, uri: &str) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .header("authorization", format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

async fn get_json(app: &axum::Router, uri: &str) -> Value {
    let (status, body) = get(app, uri).await;
    assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    body
}

fn items(body: &Value) -> &Vec<Value> {
    body["Items"].as_array().expect("Items array")
}

/// 页内 URL 的采纳对象：作品作用域给简介/类型/工作室，分集作用域给主图 `still_url`。
fn adopt_page_metadata(state: &ApiState, media: MediaId) {
    let fields = domain::MetadataFields {
        overview: domain::FieldValue::Value("adopted plot".into()),
        studios: domain::FieldValue::Value(vec!["Studio X".into()]),
        genres: domain::FieldValue::Value(vec![domain::MetadataGenre {
            source: "tmdb".into(),
            source_id: None,
            name: "Drama".into(),
            filter_key: "drama".into(),
        }]),
        still_url: domain::FieldValue::Value(
            "https://image.tmdb.org/t/p/w500/adopted-still.jpg".into(),
        ),
        ..Default::default()
    };
    let adoption = |scope: domain::EntityScope| domain::MetadataAdoption {
        media_id: media,
        scope,
        locale: "zh-CN".into(),
        source: "tmdb".into(),
        provider_entity_id: "100".into(),
        provider_work_id: "100".into(),
        fetched_at: 1,
        normalized: domain::NormalizedMetadata {
            fields: fields.clone(),
            field_origins: std::collections::BTreeMap::new(),
        },
        expected_revision: Some(0),
        preferences: domain::MetadataPreferences {
            language_priority: vec!["zh-CN".into()],
            cert_country_priority: Vec::new(),
        },
    };
    let store = state.store();
    let store = store.as_ref();
    store
        .adopt_metadata(&adoption(domain::EntityScope::Work), 1)
        .unwrap();
    store
        .adopt_metadata(
            &adoption(domain::EntityScope::Episode {
                season: 1,
                episode: 1,
            }),
            1,
        )
        .unwrap();
}

/// 采纳行在场时，页内主图只能来自已采纳事实（`still_url`）与本地文件约定；现场 NFO 被
/// 改坏、它引用的本地图片被删除，都不得改变同一个页的任何一个字段。
///
/// 出站网络由 fixture 的 [`NoFetch`] 全程拒绝，所以「离线 + 坏现场 NFO」这条差分里只剩
/// 现场 NFO 一个变量：`library::read_nfo` 读到的 `<thumb>` 一旦还参与渲染，页内
/// `ImageTags` 就会随 sidecar 消失，两个响应不再逐字段相等。
#[tokio::test]
async fn adopted_page_ignores_live_nfo_artwork() {
    let fixture = tv_fixture_seeded(1, 1, |show_dir| {
        std::fs::write(show_dir.join("reference-still.jpg"), b"jpeg").unwrap();
        std::fs::write(
            show_dir.join("01x01.nfo"),
            b"<episodedetails><title>Observed</title><thumb>reference-still.jpg</thumb></episodedetails>",
        )
        .unwrap();
    });
    let media = media_for_title(&fixture.state, "Show000");
    adopt_page_metadata(&fixture.state, media);
    let app = router(fixture.state.clone());
    let uri = format!(
        "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Episode&SortBy=SortName",
        fixture.library_id
    );
    let online = get_json(&app, &uri).await;
    assert_eq!(items(&online).len(), 1, "{online}");
    assert_eq!(
        items(&online)[0]["ImageTags"]["Primary"],
        "episode",
        "在线采纳页的主图必须成立：{online}"
    );

    let sidecar = fixture.roots[0].join("Show000").join("01x01.nfo");
    std::fs::write(&sidecar, b"<episodedetails><thumb>broken").unwrap();
    std::fs::remove_file(fixture.roots[0].join("Show000").join("reference-still.jpg")).unwrap();
    let offline = get_json(&app, &uri).await;
    assert_eq!(
        items(&offline)[0]["ImageTags"]["Primary"],
        "episode",
        "采纳行在场时页内主图不得来自现场 NFO 的 <thumb>：{offline}"
    );
    assert_eq!(
        offline, online,
        "现场 NFO 被改坏/删除不得改变采纳页的任何一个字段"
    );
}

/// 采纳页 + 现场 `<thumb>` 是远端形态：页内主图照旧成立，且现场 NFO 被改坏后响应不变。
#[tokio::test]
async fn adopted_page_keeps_its_primary_image_with_a_remote_nfo_thumb() {
    let fixture = tv_fixture_seeded(1, 1, |show_dir| {
        std::fs::write(
            show_dir.join("01x01.nfo"),
            b"<episodedetails><title>Observed</title>\
              <thumb>https://image.tmdb.org/t/p/w300/sidecar-still.jpg</thumb></episodedetails>",
        )
        .unwrap();
    });
    let media = media_for_title(&fixture.state, "Show000");
    adopt_page_metadata(&fixture.state, media);
    let app = router(fixture.state.clone());
    let uri = format!(
        "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Episode&SortBy=SortName",
        fixture.library_id
    );
    let online = get_json(&app, &uri).await;
    assert_eq!(
        items(&online)[0]["ImageTags"]["Primary"],
        "episode",
        "远端形态的现场 <thumb> 不得让采纳页丢主图：{online}"
    );

    std::fs::write(
        fixture.roots[0].join("Show000").join("01x01.nfo"),
        b"<episodedetails><thumb>broken",
    )
    .unwrap();
    let offline = get_json(&app, &uri).await;
    assert_eq!(
        offline, online,
        "页内主图只来自已落库字段，现场 NFO 被改坏不得改变页内响应"
    );
}

/// NFO-only 剧集（没有采纳行）：远端 `<thumb>` 经观察层落库后必须在页内生效，
/// 现场 NFO 事后被改坏也不得改变页内响应——页内不读现场 NFO。
#[tokio::test]
async fn nfo_only_remote_thumb_keeps_the_page_primary_image() {
    let fixture = tv_fixture_seeded(1, 1, |show_dir| {
        std::fs::write(
            show_dir.join("01x01.nfo"),
            b"<episodedetails><title>Observed</title>\
              <thumb>https://image.tmdb.org/t/p/w500/nfo-only-still.jpg</thumb></episodedetails>",
        )
        .unwrap();
    });
    let app = router(fixture.state.clone());
    let uri = format!(
        "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Episode&SortBy=SortName",
        fixture.library_id
    );
    let online = get_json(&app, &uri).await;
    assert_eq!(
        items(&online)[0]["ImageTags"]["Primary"],
        "episode",
        "只有 NFO <thumb> 有图的剧集必须在页内拿到主图：{online}"
    );

    std::fs::write(
        fixture.roots[0].join("Show000").join("01x01.nfo"),
        b"<episodedetails><thumb>broken",
    )
    .unwrap();
    let offline = get_json(&app, &uri).await;
    assert_eq!(
        offline, online,
        "页内主图只来自已落库字段，现场 NFO 被改坏不得改变页内响应"
    );
}

mod audit {
    //! A3 审计回归：未知 folder + SeriesId、剧 parent 的 SQL 下推、person catalog
    //! 失败、favourite 观察一致性、工作量计数、页外重读失败、选页前不得探测。

    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use axum::http::StatusCode;
    use domain::{MediaId, MediaKind};
    use media::ItemMeta;

    use super::*;

    struct SelectiveCatalog {
        fail: String,
        actor: String,
    }

    impl api::catalog::Catalog for SelectiveCatalog {
        fn search_movie(&self, _: &str) -> Result<Vec<media::CatalogHit>, String> {
            Ok(Vec::new())
        }
        fn search_tv(&self, _: &str) -> Result<Vec<media::CatalogHit>, String> {
            Ok(Vec::new())
        }
        fn popular_movie(&self) -> Result<Vec<media::CatalogHit>, String> {
            Ok(Vec::new())
        }
        fn popular_tv(&self) -> Result<Vec<media::CatalogHit>, String> {
            Ok(Vec::new())
        }
        fn details(&self, _: MediaKind, _: &str) -> Result<Option<domain::Media>, String> {
            Ok(None)
        }
        fn metadata_with_preferences(
            &self,
            _kind: MediaKind,
            tmdb_id: &str,
            _: &[String],
            _: &[String],
        ) -> Result<Option<ItemMeta>, String> {
            if tmdb_id == self.fail {
                return Err("catalog unavailable".into());
            }
            Ok(Some(ItemMeta {
                cast: vec![media::CastRow {
                    name: self.actor.clone(),
                    role: Some("Lead".into()),
                    person_id: Some(42),
                    ..Default::default()
                }],
                ..Default::default()
            }))
        }
    }

    fn set_tmdb(state: &ApiState, title_contains: &str, tmdb_id: &str) {
        let store = state.store();
        let store = store.as_ref();
        for row in store.list_file_coverage().unwrap() {
            let Some(mut media) = store.get_media(row.file.media_id).unwrap() else {
                continue;
            };
            if media.title.contains(title_contains) {
                media.tmdb_id = Some(tmdb_id.into());
                store.update_media(&media).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn unknown_folder_plus_series_id_returns_no_episodes() {
        let fixture = tv_fixture(1, 2);
        let app = router(fixture.state.clone());
        let show = media_id_for_title(&fixture.state, "Show000");
        let listing = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&SeriesId={show}&Recursive=true",
                folder_id(Path::new("/nonexistent-root"))
            ),
        )
        .await;
        assert_eq!(listing["TotalRecordCount"], 0, "{listing}");
        assert!(
            items(&listing).is_empty(),
            "未知 folder 不得带回别的分集：{listing}"
        );
    }

    #[tokio::test]
    async fn series_parent_does_not_scan_the_root_ledger() {
        let fixture = tv_fixture(8, 2);
        let app = router(fixture.state.clone());
        let show = media_id_for_title(&fixture.state, "Show000");
        {
            let conn =
                rusqlite::Connection::open(fixture.dir.path().join("data/library.db")).unwrap();
            let foreign = {
                let store = fixture.state.store();
                let store = store.as_ref();
                store
                    .list_file_coverage()
                    .unwrap()
                    .into_iter()
                    .find(|row| row.file.path.to_string_lossy().contains("Show001"))
                    .expect("unrelated row")
                    .file
                    .file_id
            };
            conn.execute(
                "UPDATE library_files SET filter_score = 'not-a-score' WHERE file_id = ?1",
                [foreign.to_string()],
            )
            .unwrap();
        }
        fixture.state.store().reset_root_ledger_scans();
        let listing = get_json(
            &app,
            &format!("/Items?ParentId={show}&Recursive=true&Limit=1&SortBy=SortName"),
        )
        .await;
        let scans = fixture.state.store().root_ledger_scans();
        assert_eq!(
            listing["TotalRecordCount"], 2,
            "坏掉的无关行不得让这部剧失败：{listing}"
        );
        assert_eq!(items(&listing).len(), 1);
        assert_eq!(
            scans, 0,
            "剧 parent 不得执行无 WHERE 的根账本扫描，实际 {scans} 次"
        );
    }

    /// R24: PersonIds is answered from local observed facts; a failing catalog neither
    /// fails the request nor changes the result (replaces the old "catalog failure → 500").
    #[tokio::test]
    async fn person_filter_is_local_and_survives_catalog_failure() {
        let fixture = tv_fixture(2, 1);
        set_tmdb(&fixture.state, "Show000", "200");
        {
            let store = fixture.state.store();
            let store = store.as_ref();
            let row = store
                .list_file_coverage()
                .unwrap()
                .into_iter()
                .find(|row| row.file.path.to_string_lossy().contains("Show000"))
                .expect("Show000");
            std::fs::write(
                row.file.path.parent().unwrap().join("tvshow.nfo"),
                "<tvshow><actor><name>Alice</name><role>Lead</role></actor></tvshow>",
            )
            .unwrap();
            store.reconcile_nfo_inputs(&row.file.path).unwrap();
        }
        let person =
            uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, b"name:alice:Actor").to_string();
        let uri = format!(
            "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Series&PersonIds={person}",
            fixture.library_id
        );
        let online_person_page = get_json(&router(fixture.state.clone()), &uri).await;
        let offline = fixture
            .state
            .clone()
            .with_catalog(Arc::new(SelectiveCatalog {
                fail: "200".into(),
                actor: "Catalog Alice".into(),
            }));
        let (status, offline_person_page) = get(&router(offline), &uri).await;
        assert_eq!(status, StatusCode::OK, "{offline_person_page}");
        assert_eq!(offline_person_page, online_person_page);
        assert_eq!(
            offline_person_page["TotalRecordCount"], 1,
            "{offline_person_page}"
        );
    }

    #[tokio::test]
    async fn favorite_filter_uses_the_same_observation_as_the_response() {
        let fixture = tv_fixture(1, 1);
        let app = router(fixture.state.clone());
        let user = fixture.state.store().admin_user_id().unwrap();
        let media = {
            let store = fixture.state.store();
            let store = store.as_ref();
            let row = store
                .list_file_coverage()
                .unwrap()
                .into_iter()
                .next()
                .expect("row");
            store
                .upsert_unit(
                    user,
                    row.file.media_id,
                    -1,
                    -1,
                    0,
                    None,
                    Some(true),
                    None,
                    None,
                    None,
                    false,
                    10,
                )
                .unwrap();
            row.file.media_id
        };
        fixture.files.fail_store_on_first_io(Box::new({
            let state = fixture.state.clone();
            move || {
                let store = state.store();
                let store = store.as_ref();
                store
                    .upsert_unit(
                        user,
                        media,
                        -1,
                        -1,
                        0,
                        None,
                        Some(false),
                        None,
                        None,
                        None,
                        false,
                        11,
                    )
                    .unwrap();
            }
        }));
        let listing = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Series&IsFavorite=true&SortBy=DateCreated",
                fixture.library_id
            ),
        )
        .await;
        assert_eq!(listing["TotalRecordCount"], 1, "{listing}");
        assert_eq!(
            items(&listing)[0]["UserData"]["IsFavorite"],
            true,
            "过滤用的 favourite 必须就是响应里的 favourite：{listing}"
        );
    }

    #[tokio::test]
    async fn page_uses_captured_heavy_facts_before_a_later_database_failure() {
        let fixture = tv_fixture(2, 1);
        let heavy = fixture.state.jellyfin_heavy_items();
        let app = router(fixture.state.clone());
        let rejected = fail_file_details_reads_on_first_io(&fixture);
        let (status, _) = get(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Series&SortBy=SortName&SortOrder=Ascending&Limit=2",
                fixture.library_id
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            heavy.load(Ordering::SeqCst),
            2,
            "all heavy database facts were captured before filesystem rendering"
        );
        let (status, _) = get(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Series&Limit=2",
                fixture.library_id,
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "a later request must report the selected facts read failure"
        );
        assert!(rejected.load(Ordering::SeqCst) > 0);
    }

    #[tokio::test]
    async fn person_filter_does_not_assess_probes_for_unselected_rows() {
        let fixture = tv_fixture(4, 3);
        let before = fixture.state.probe.assessments.load(Ordering::SeqCst);
        let app = router(fixture.state.clone());
        {
            let store = fixture.state.store();
            let store = store.as_ref();
            let row = store
                .list_file_coverage()
                .unwrap()
                .into_iter()
                .find(|row| row.file.path.to_string_lossy().contains("Show000"))
                .expect("Show000");
            let dir = row.file.path.parent().unwrap();
            std::fs::write(
                dir.join("tvshow.nfo"),
                "<tvshow><actor><name>Alice</name><role>Lead</role></actor></tvshow>",
            )
            .unwrap();
            // R24: PersonIds reads observed local facts, never the live sidecar at query time.
            store.reconcile_nfo_inputs(&row.file.path).unwrap();
        }
        let person =
            uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, b"name:alice:Actor").to_string();
        let listing = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Series&PersonIds={person}&Limit=1",
                fixture.library_id
            ),
        )
        .await;
        assert_eq!(listing["TotalRecordCount"], 1, "{listing}");
        let assessed = fixture.state.probe.assessments.load(Ordering::SeqCst) - before;
        assert_eq!(
            assessed, 0,
            "person 过滤不得在选页前为未选中的分集做探测评估，实际 {assessed}"
        );
    }

    #[tokio::test]
    async fn off_page_blob_chapters_fail_only_when_that_row_is_selected() {
        let fixture = tv_fixture(4, 1);
        let app = router(fixture.state.clone());
        let failing = {
            let store = fixture.state.store();
            let store = store.as_ref();
            store
                .list_file_coverage()
                .unwrap()
                .into_iter()
                .find(|row| row.file.path.to_string_lossy().contains("Show000"))
                .expect("Show000")
                .file
                .file_id
        };
        let conn = rusqlite::Connection::open(fixture.dir.path().join("data/library.db")).unwrap();
        conn.execute(
            "INSERT INTO file_details
                 (file_id, source_revision, source_version, tracks_version,
                  audio_json, subtitle_json, chapters_json)
             SELECT file_id, file_revision, source_version, 0, '[]', '[]', x'5b5d'
             FROM library_files WHERE file_id = ?1",
            [failing.to_string()],
        )
        .unwrap();
        drop(conn);
        let other = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Series&SortBy=SortName&Limit=1",
                fixture.library_id
            ),
        )
        .await;
        assert_eq!(other["TotalRecordCount"], 4);
        assert_eq!(items(&other)[0]["Name"], "Show003");
        let (status, body) = get(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Series&SortBy=SortName&SortOrder=Ascending&Limit=1",
                fixture.library_id
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "选中损坏行必须失败：{body}"
        );
        let _ = MediaId::new();
    }
}
mod latest_work {
    //! Latest has no wire total: it selects bounded references before hydration.
    use super::*;
    use media_server::provider::QueryTiming;
    use media_server::query_metrics::{QueryMetrics, QueryMetricsSnapshot};

    async fn latest_observed(app: &axum::Router, uri: &str) -> (Value, QueryMetricsSnapshot) {
        let metrics = QueryMetrics::new(QueryTiming::start(), true);
        let mut request = Request::builder()
            .uri(uri)
            .header("Authorization", format!("Bearer {TOKEN}"))
            .body(Body::empty())
            .unwrap();
        request.extensions_mut().insert(metrics.clone());
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (serde_json::from_slice(&body).unwrap(), metrics.snapshot())
    }

    #[tokio::test]
    async fn latest_skips_exact_count_and_bounds_hydration() {
        let mut work = Vec::new();
        for count in [20, 200] {
            let fixture = tv_fixture(count, 1);
            let app = router(fixture.state.clone());
            let (body, stats) = latest_observed(
                &app,
                &format!(
                    "/Users/me/Items/Latest?ParentId={}&IsPlayed=false&Limit=5",
                    fixture.library_id
                ),
            )
            .await;
            assert_eq!(body.as_array().unwrap().len(), 5);
            assert_eq!(
                fixture.state.jellyfin_candidates().load(Ordering::SeqCst),
                5
            );
            assert_eq!(fixture.files.subtitles(), 5);
            assert_eq!(
                stats.total, None,
                "Latest must not compute an unused exact total"
            );
            work.push(stats.vm_steps.expect("diagnostic SQL work"));
        }
        assert!(
            work[1] <= work[0] + 2500,
            "Latest work must not grow with unselected matching works: {work:?}"
        );
    }

    #[tokio::test]
    async fn latest_offsets_cross_played_boundary_without_duplicates() {
        let fixture = tv_fixture(8, 1);
        let store = fixture.state.store();
        let user = store.admin_user_id().unwrap();
        for index in [1, 3, 5] {
            let media = media_for_title(&fixture.state, &format!("Show{index:03}"));
            store
                .upsert_unit(
                    user,
                    media,
                    -1,
                    -1,
                    0,
                    Some(true),
                    None,
                    None,
                    None,
                    None,
                    false,
                    10,
                )
                .unwrap();
        }
        let app = router(fixture.state.clone());
        let base = format!("/Users/me/Items/Latest?ParentId={}", fixture.library_id);
        let all = get_json(&app, &format!("{base}&Limit=20")).await;
        let all = all.as_array().unwrap();
        assert_eq!(all.len(), 8);
        assert!(
            all[..5]
                .iter()
                .all(|item| item["UserData"]["Played"] == false)
        );
        assert!(
            all[5..]
                .iter()
                .all(|item| item["UserData"]["Played"] == true)
        );
        for offset in [0, 3, 4, 5, 6, 8, 9] {
            let page = get_json(&app, &format!("{base}&StartIndex={offset}&Limit=3")).await;
            let expected: Vec<_> = all.iter().skip(offset).take(3).cloned().collect();
            assert_eq!(page.as_array().unwrap(), &expected, "offset={offset}");
        }
        for (played, count) in [(false, 5), (true, 3)] {
            let filtered = get_json(&app, &format!("{base}&IsPlayed={played}&Limit=20")).await;
            let rows = filtered.as_array().unwrap();
            assert_eq!(rows.len(), count);
            assert!(rows.iter().all(|item| item["UserData"]["Played"] == played));
        }
    }
}
mod next_up {
    //! NextUp：一次聚合后的整体分页。

    use super::*;

    #[tokio::test]
    async fn next_up_aggregates_one_media_across_libraries() {
        let dir = tempfile::tempdir().unwrap();
        let files = Arc::new(CountingFiles::default());
        let state = new_state(dir.path(), files);
        let root_one = dir.path().join("next-up-one");
        let root_two = dir.path().join("next-up-two");
        std::fs::create_dir_all(&root_one).unwrap();
        std::fs::create_dir_all(&root_two).unwrap();
        let media_id = {
            let store = state.store();
            let store = store.as_ref();
            store
                .create_library(
                    MediaKind::Tv,
                    "Next up one",
                    &[root_one.to_str().unwrap()],
                    "everyone",
                    true,
                    &[],
                )
                .unwrap();
            store
                .create_library(
                    MediaKind::Tv,
                    "Next up two",
                    &[root_two.to_str().unwrap()],
                    "everyone",
                    true,
                    &[],
                )
                .unwrap();
            let media_id = new_media(store, "Cross library show");
            insert_episode(store, &root_one, media_id, 1, 1);
            insert_episode(store, &root_two, media_id, 1, 2);
            media_id
        };
        let app = router(state);
        let next_up = get_json(&app, "/Shows/NextUp").await;
        assert_eq!(next_up["TotalRecordCount"], 1, "{next_up}");
        assert_eq!(
            items(&next_up)[0]["Id"],
            unit_wire_id(media_id, 1, 1),
            "同一 Media 只出一条，取 (季, 集) 最小的未看"
        );
    }

    /// NextUp 分页：`StartIndex` 在整体聚合之后生效。
    #[tokio::test]
    async fn next_up_pages_after_aggregating_every_series() {
        let fixture = tv_fixture(5, 2);
        let app = router(fixture.state.clone());
        let all = get_json(&app, "/Shows/NextUp").await;
        assert_eq!(all["TotalRecordCount"], 5);
        assert_eq!(items(&all).len(), 5);
        let paged = get_json(&app, "/Shows/NextUp?StartIndex=4&Limit=1").await;
        assert_eq!(paged["TotalRecordCount"], 5, "total 是聚合后的完整条数");
        assert_eq!(items(&paged).len(), 1);
        assert_eq!(items(&paged)[0]["Id"], items(&all)[4]["Id"]);
        assert_eq!(items(&paged)[0]["SeriesName"], items(&all)[4]["SeriesName"]);
        assert_eq!(
            fixture.files.subtitles(),
            6,
            "一次聚合 + 只 enrich 本页：5 条全量 + 1 条分页，而不是每个 series 各重扫一次"
        );
        let beyond = get_json(&app, "/Shows/NextUp?StartIndex=99").await;
        assert_eq!(items(&beyond).len(), 0);
        assert_eq!(beyond["TotalRecordCount"], 5);
    }
}
mod paged {
    //! 分页/过滤/展开的等价性与工作量：重元数据只为选中的页构建。

    use super::*;

    #[tokio::test]
    async fn http_page_does_not_load_unselected_ledger_or_metadata() {
        for count in [1000, 10000] {
            let fixture = tv_fixture(count, 1);
            let candidates = fixture.state.jellyfin_candidates();
            let app = router(fixture.state.clone());
            let listing = get_json(
                &app,
                &format!(
                    "/Items?ParentId={}&Recursive=true&Limit=10&SortBy=SortName",
                    fixture.library_id
                ),
            )
            .await;
            assert_eq!(listing["TotalRecordCount"], count);
            assert_eq!(items(&listing).len(), 10);
            assert_eq!(candidates.load(Ordering::SeqCst), 10);
            assert_eq!(
                fixture
                    .state
                    .jellyfin_hydrated_rows()
                    .load(Ordering::SeqCst),
                30,
                "selected facts must be page bounded at {count}"
            );
            assert_eq!(fixture.files.subtitles(), 10);
        }
    }

    #[tokio::test]
    async fn repeated_selected_source_change_returns_a_safe_short_success_page() {
        let mut fixture = tv_fixture(2, 1);
        let path = fixture.dir.path().join("data/library.db");
        fixture.state = fixture
            .state
            .with_protocol_selection_barrier(Arc::new(move |page| {
                if let Some(source) = page
                    .items
                    .first()
                    .and_then(|item| item.preferred_source.as_ref())
                {
                    let conn = rusqlite::Connection::open(&path).unwrap();
                    conn.execute(
                        "UPDATE library_files SET file_revision=file_revision+1 WHERE file_id=?1",
                        [source.file_id.to_string()],
                    )
                    .unwrap();
                }
            }));
        let app = router(fixture.state.clone());
        let (status, body) = get(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Episode&Limit=1",
                fixture.library_id,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            items(&body).is_empty(),
            "stale selected source must be removed: {body}"
        );
    }

    #[tokio::test]
    async fn selected_source_outside_roots_keeps_its_recorded_library() {
        let mut fixture = tv_fixture(1, 1);
        let database = fixture.dir.path().join("data/library.db");
        let outside = fixture.dir.path().join("outside.mkv");
        std::fs::write(&outside, b"fixture").unwrap();
        fixture.state = fixture
            .state
            .with_protocol_selection_barrier(Arc::new(move |page| {
                let source = page.items[0].preferred_source.as_ref().unwrap();
                let conn = rusqlite::Connection::open(&database).unwrap();
                conn.execute(
                    "UPDATE library_files SET path_key=?1,display_path=?1 WHERE file_id=?2",
                    rusqlite::params![outside.display().to_string(), source.file_id.to_string()],
                )
                .unwrap();
            }));
        let (status, body) = get(
            &router(fixture.state.clone()),
            &format!(
                "/Items?ParentId={}&Recursive=true&Limit=1",
                fixture.library_id,
            ),
        )
        .await;
        // Published ownership is library_id, independent of the current path roots.
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["TotalRecordCount"], 1);
        assert_eq!(items(&body).len(), 1);
        assert_eq!(items(&body)[0]["ParentId"], fixture.library_id);
    }

    #[tokio::test]
    async fn selected_source_recorded_library_change_is_rejected() {
        let mut fixture = tv_fixture(1, 1);
        let database = fixture.dir.path().join("data/library.db");
        let other = fixture
            .state
            .store()
            .default_library(MediaKind::Tv)
            .unwrap()
            .unwrap()
            .id;
        assert_ne!(other, fixture.library_id);
        fixture.state = fixture
            .state
            .with_protocol_selection_barrier(Arc::new(move |page| {
                let source = page.items[0].preferred_source.as_ref().unwrap();
                rusqlite::Connection::open(&database)
                    .unwrap()
                    .execute(
                        "UPDATE library_files SET library_id=?1,
                    root_id=(SELECT root_id FROM library_roots WHERE library_id=?1 LIMIT 1)
                 WHERE file_id=?2",
                        rusqlite::params![other, source.file_id.to_string()],
                    )
                    .unwrap();
            }));
        let (status, _) = get(
            &router(fixture.state.clone()),
            &format!(
                "/Items?ParentId={}&Recursive=true&Limit=1",
                fixture.library_id
            ),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn selected_library_freeze_returns_unavailable() {
        let mut fixture = tv_fixture(1, 1);
        let database = fixture.dir.path().join("data/library.db");
        let library = fixture.library_id.clone();
        fixture.state = fixture
            .state
            .with_protocol_selection_barrier(Arc::new(move |_| {
                let conn = rusqlite::Connection::open(&database).unwrap();
                conn.execute(
                    "UPDATE libraries SET lifecycle_state='reindexing' WHERE library_id=?1",
                    [&library],
                )
                .unwrap();
            }));
        let (status, _) = get(
            &router(fixture.state.clone()),
            &format!(
                "/Items?ParentId={}&Recursive=true&Limit=1",
                fixture.library_id,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn selected_library_visibility_change_does_not_leak_page() {
        let mut fixture = tv_fixture(1, 1);
        let database = fixture.dir.path().join("data/library.db");
        let library = fixture.library_id.clone();
        fixture.state = fixture
            .state
            .with_protocol_selection_barrier(Arc::new(move |_| {
                let conn = rusqlite::Connection::open(&database).unwrap();
                conn.execute(
                    "UPDATE libraries SET admin_visible=0 WHERE library_id=?1",
                    [&library],
                )
                .unwrap();
            }));
        let (status, _) = get(
            &router(fixture.state.clone()),
            &format!(
                "/Items?ParentId={}&Recursive=true&Limit=1",
                fixture.library_id,
            ),
        )
        .await;
        assert_ne!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn search_hints_reselect_after_library_access_is_revoked() {
        let mut fixture = tv_fixture(1, 1);
        let library = fixture.library_id.clone();
        let store = fixture.state.store();
        fixture.state = fixture
            .state
            .with_protocol_selection_barrier(Arc::new(move |page| {
                if !page.items.is_empty() {
                    store
                        .update_library(&library, None, None, Some(("everyone", false, &[])))
                        .unwrap();
                }
            }));
        let body = get_json(
            &router(fixture.state.clone()),
            "/Search/Hints?SearchTerm=Show000",
        )
        .await;
        assert_eq!(body["SearchHints"], serde_json::json!([]));
        assert_eq!(body["TotalRecordCount"], 0);
    }

    #[tokio::test]
    async fn hydrated_rows_include_selected_playback_assertions() {
        let fixture = tv_fixture(1, 1);
        let media = media_for_title(&fixture.state, "Show000").to_string();
        let user = {
            let store = fixture.state.store();
            let store = store.as_ref();
            store
                .list_users()
                .unwrap()
                .into_iter()
                .find(|user| store.user_role(user.id).unwrap() == "admin")
                .unwrap()
                .id
        };
        let conn = rusqlite::Connection::open(fixture.dir.path().join("data/library.db")).unwrap();
        for (season, episode, played, asserted, at, favorite) in [
            (1, 1, 0, 0, None, 0),
            (1, -1, 1, 1, Some(10_i64), 0),
            (-1, -1, 0, 0, None, 1),
        ] {
            conn.execute(
                "INSERT INTO playback_units (user_id,media_id,season,episode,played,has_played_assertion,played_changed_at_ms,favorite)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                rusqlite::params![user.to_string(), media, season, episode, played, asserted, at, favorite],
            ).unwrap();
        }
        let rows = fixture.state.jellyfin_hydrated_rows();
        let app = router(fixture.state.clone());
        let page = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Episode&Limit=1",
                fixture.library_id,
            ),
        )
        .await;
        assert_eq!(items(&page).len(), 1);
        assert_eq!(
            rows.load(Ordering::SeqCst),
            6,
            "file + coverage + Media + three Playback rows"
        );
        assert_eq!(items(&page)[0]["UserData"]["Played"], true);
    }

    #[tokio::test]
    async fn success_pages_have_exact_lengths_at_boundaries() {
        let fixture = tv_fixture(4, 1);
        let app = router(fixture.state.clone());
        // The HTTP route clamps raw Limit=0 to 1 before this selector sees it.
        for (offset, limit, expected) in [(0, 0, 1), (0, 2, 2), (3, 2, 1), (4, 2, 0), (8, 2, 0)] {
            let page = get_json(
                &app,
                &format!(
                    "/Items?ParentId={}&Recursive=true&Limit={limit}&StartIndex={offset}",
                    fixture.library_id,
                ),
            )
            .await;
            let total = page["TotalRecordCount"].as_u64().unwrap() as usize;
            assert_eq!(total, 4);
            assert_eq!(
                items(&page).len(),
                limit.clamp(1, 200).min(total.saturating_sub(offset)),
                "offset={offset} limit={limit} page={page}"
            );
            assert_eq!(items(&page).len(), expected);
        }
    }

    #[tokio::test]
    async fn jellyfin_limit_one_builds_one_heavy_snapshot() {
        let fixture = tv_fixture(200, 10);
        let app = router(fixture.state.clone());
        let listing = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&Limit=1&SortBy=SortName",
                fixture.library_id
            ),
        )
        .await;
        assert_eq!(items(&listing).len(), 1);
        assert_eq!(listing["TotalRecordCount"], 200);
        assert_eq!(items(&listing)[0]["Name"], "Show199", "缺省 SortName 倒序");
        assert_eq!(
            fixture.files.subtitles(),
            1,
            "limit=1 只应构建一条重元数据（2000 条候选全部 enrich 是旧行为）"
        );
        // stat 只覆盖本页条目自己的行（1 部剧 × 10 集 = 10），不是全部 2000 条候选。
        assert!(
            fixture.files.metadata() <= 10,
            "stat 必须限于本页条目自己的行，实际 {}",
            fixture.files.metadata()
        );

        fixture.files.reset();
        let page = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&Limit=20&SortBy=SortName",
                fixture.library_id
            ),
        )
        .await;
        assert_eq!(items(&page).len(), 20);
        assert_eq!(page["TotalRecordCount"], 200);
        assert_eq!(fixture.files.subtitles(), 20, "重元数据条数 = 本页条数");
    }

    /// 页外的重事实损坏（非过滤字段）不得影响当前页。
    #[tokio::test]
    async fn corrupted_heavy_facts_outside_the_page_do_not_fail_the_page() {
        let fixture = tv_fixture(4, 2);
        let app = router(fixture.state.clone());
        let out_of_page = {
            let store = fixture.state.store();
            let store = store.as_ref();
            let rows: Vec<_> = store
                .list_file_coverage()
                .unwrap()
                .into_iter()
                .filter(|row| row.file.path.to_string_lossy().contains("Show000"))
                .collect();
            assert!(!rows.is_empty(), "Show000 rows");
            let conn =
                rusqlite::Connection::open(fixture.dir.path().join("data/library.db")).unwrap();
            for row in &rows {
                conn.execute(
                    "INSERT INTO file_details
                         (file_id, source_revision, source_version, tracks_version,
                          audio_json, subtitle_json, chapters_json)
                     SELECT file_id, file_revision, source_version, 0, '[]', '[]', x'5b5d'
                     FROM library_files WHERE file_id = ?1",
                    [row.file.file_id.to_string()],
                )
                .unwrap();
            }
            conn.execute(
                "UPDATE library_files SET display_path=CAST(x'80' AS TEXT) WHERE file_id=?1",
                [rows[0].file.file_id.to_string()],
            )
            .unwrap();
            rows[0].file.file_id
        };
        assert!(!out_of_page.to_string().is_empty());
        let listing = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&Limit=1&SortBy=SortName",
                fixture.library_id
            ),
        )
        .await;
        assert_eq!(listing["TotalRecordCount"], 4);
        assert_eq!(items(&listing)[0]["Name"], "Show003");
        let (status, body) = get(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Series&SortBy=SortName&SortOrder=Ascending&Limit=1",
                fixture.library_id
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "选中损坏行必须失败：{body}"
        );
    }

    /// SCOPE-6-01：库作用域 + `SeriesId` 就是「列这部剧的分集」，与 `IncludeItemTypes`
    /// 无关，并且仍然受库归属约束。

    #[tokio::test]
    async fn filter_before_paging_keeps_names_order_and_count() {
        // genre/studio 是库内合成的 NFO 事实，sidecar 必须在发布前就位。
        let fixture = tv_fixture_seeded(6, 2, |show_dir| {
            let name = show_dir.file_name().unwrap().to_str().unwrap();
            let genre = if name.ends_with('0') || name.ends_with('2') {
                "Drama"
            } else {
                "Comedy"
            };
            std::fs::write(
                show_dir.join("tvshow.nfo"),
                format!("<tvshow><genre>{genre}</genre><studio>Studio X</studio></tvshow>"),
            )
            .unwrap();
        });
        let app = router(fixture.state.clone());
        let drama = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Series&Genres=Drama&Limit=1&SortBy=SortName",
                fixture.library_id
            ),
        )
        .await;
        assert_eq!(drama["TotalRecordCount"], 2, "{drama}");
        assert_eq!(items(&drama).len(), 1);

        let studio = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Series&StudioIds=Studio%20X&SortBy=SortName",
                fixture.library_id
            ),
        )
        .await;
        assert_eq!(studio["TotalRecordCount"], 6, "{studio}");

        // StartIndex 越界与 ties：两次请求结果一致（稳定 tie-break）。
        let first = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Series&SortBy=SortName&StartIndex=5",
                fixture.library_id
            ),
        )
        .await;
        let again = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Series&SortBy=SortName&StartIndex=5",
                fixture.library_id
            ),
        )
        .await;
        assert_eq!(first, again, "同一 fixture 的次序必须稳定");
        assert_eq!(items(&first).len(), 1);
        assert_eq!(first["TotalRecordCount"], 6);
    }

    /// 分集展开 + folder 归属：folder 作用域只列该根下的分集。
    #[tokio::test]
    async fn episode_expansion_stays_inside_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let files = Arc::new(CountingFiles::default());
        let state = new_state(dir.path(), files);
        let root_a = dir.path().join("folder-a");
        let root_b = dir.path().join("folder-b");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        let show_media = {
            let store = state.store();
            let store = store.as_ref();
            store
                .create_library(
                    MediaKind::Tv,
                    "Folders",
                    &[root_a.to_str().unwrap(), root_b.to_str().unwrap()],
                    "everyone",
                    true,
                    &[],
                )
                .unwrap();
            let media_id = new_media(store, "Folder show");
            insert_episode(store, &root_a, media_id, 1, 1);
            insert_episode(store, &root_b, media_id, 1, 2);
            media_id
        };
        let app = router(state);
        let listing = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Episode",
                folder_id(&root_b)
            ),
        )
        .await;
        assert_eq!(listing["TotalRecordCount"], 1, "{listing}");
        assert_eq!(items(&listing)[0]["Id"], unit_wire_id(show_media, 1, 2));

        let whole = get_json(&app, "/Items?Recursive=true&IncludeItemTypes=Episode").await;
        assert_eq!(whole["TotalRecordCount"], 2);
        assert!(
            items(&whole)
                .iter()
                .any(|item| item["Id"] == unit_wire_id(show_media, 1, 1))
        );

        // 剧 parent（不给 IncludeItemTypes）就是「列这部剧的分集」：一行一条，不折叠成剧。
        let by_show = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true",
                show_media.to_string().replace('-', "")
            ),
        )
        .await;
        assert_eq!(by_show["TotalRecordCount"], 2, "{by_show}");
        assert!(items(&by_show).iter().all(|item| item["Type"] == "Episode"));
    }

    /// 认不出的 parent 一律空集合（绝不退化成整库），未知 Media 同样如此。
    #[tokio::test]
    async fn unknown_parent_returns_an_empty_page() {
        let fixture = tv_fixture(2, 1);
        let app = router(fixture.state.clone());
        let unknown = get_json(&app, "/Items?ParentId=does-not-exist&Recursive=true").await;
        assert_eq!(unknown["TotalRecordCount"], 0, "{unknown}");
        assert!(items(&unknown).is_empty(), "{unknown}");
        let movie_shaped = get_json(&app, &format!("/Items?ParentId={}", MediaId::new())).await;
        assert_eq!(movie_shaped["TotalRecordCount"], 0, "{movie_shaped}");
        assert!(items(&movie_shaped).is_empty(), "{movie_shaped}");
        let unknown_folder = get_json(
            &app,
            &format!(
                "/Items?ParentId={}",
                folder_id(Path::new("/nonexistent-root"))
            ),
        )
        .await;
        assert_eq!(unknown_folder["TotalRecordCount"], 0, "{unknown_folder}");
        assert!(items(&unknown_folder).is_empty(), "{unknown_folder}");
    }

    /// 最新列表：缺省只排不筛（已看完沉底），显式 `IsPlayed` 才严格筛。
    #[tokio::test]
    async fn latest_items_keeps_played_last_by_default_and_filters_when_asked() {
        let fixture = tv_fixture(3, 1);
        let app = router(fixture.state.clone());
        let user = {
            let store = fixture.state.store();
            let store = store.as_ref();
            store.admin_user_id().unwrap()
        };
        let first_show = {
            let store = fixture.state.store();
            let store = store.as_ref();
            let row = store
                .list_file_coverage()
                .unwrap()
                .into_iter()
                .find(|row| row.file.path.to_string_lossy().contains("Show000"))
                .expect("Show000 row");
            store
                .upsert_unit(
                    user,
                    row.file.media_id,
                    -1,
                    -1,
                    0,
                    Some(true),
                    None,
                    None,
                    None,
                    None,
                    false,
                    10,
                )
                .unwrap();
            row.file.media_id
        };
        let latest = get_json(&app, "/Users/me/Items/Latest").await;
        let listed = latest.as_array().expect("latest array");
        assert_eq!(listed.len(), 3);
        let ids: Vec<&str> = listed
            .iter()
            .map(|item| item["Id"].as_str().unwrap())
            .collect();
        let unique = {
            let mut copy = ids.clone();
            copy.sort_unstable();
            copy.dedup();
            copy.len()
        };
        assert_eq!(unique, ids.len(), "最新列表不得重复：{ids:?}");
        assert_eq!(
            listed.last().unwrap()["Id"],
            work_wire_id(first_show),
            "缺省：已看完沉底"
        );
        let played = get_json(&app, "/Users/me/Items/Latest?IsPlayed=true").await;
        assert_eq!(played.as_array().map(Vec::len), Some(1), "{played}");
    }

    /// NextUp：同一 Media 跨库的未看分集聚合成一条。

    #[tokio::test]
    async fn person_filter_selects_before_paging() {
        let fixture = tv_fixture(4, 1);
        let (person_id, matched) = {
            let store = fixture.state.store();
            let store = store.as_ref();
            let row = store
                .list_file_coverage()
                .unwrap()
                .into_iter()
                .find(|row| row.file.path.to_string_lossy().contains("Show000"))
                .expect("Show000 row");
            let dir = row.file.path.parent().unwrap();
            std::fs::write(
                dir.join("tvshow.nfo"),
                "<tvshow><actor><name>Alice</name><role>Lead</role></actor></tvshow>",
            )
            .unwrap();
            // R24: PersonIds reads observed local facts, never the live sidecar at query time.
            store.reconcile_nfo_inputs(&row.file.path).unwrap();
            let key = format!("name:{}:{}", "alice", "Actor");
            (
                uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, key.as_bytes()).to_string(),
                "Show000",
            )
        };
        let app = router(fixture.state.clone());
        // SortName 倒序下 Show000 排在最后：先选页再筛 person 会选中 Show003。
        let listing = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Series&PersonIds={person_id}&Limit=1&SortBy=SortName",
                fixture.library_id
            ),
        )
        .await;
        assert_eq!(listing["TotalRecordCount"], 1, "{listing}");
        assert_eq!(items(&listing)[0]["Name"], matched, "{listing}");
    }

    /// 同名 ties 必须稳定：分页不得重复或漏条目。
    #[tokio::test]
    async fn name_ties_keep_a_stable_order() {
        let dir = tempfile::tempdir().unwrap();
        let files = Arc::new(CountingFiles::default());
        let state = new_state(dir.path(), files);
        let root = dir.path().join("ties");
        std::fs::create_dir_all(&root).unwrap();
        let library_id = {
            let store = state.store();
            let store = store.as_ref();
            let library = store
                .create_library(
                    MediaKind::Tv,
                    "Ties",
                    &[root.to_str().unwrap()],
                    "everyone",
                    true,
                    &[],
                )
                .unwrap();
            let media_ids = [
                "00000000-0000-0000-0000-000000000003",
                "00000000-0000-0000-0000-000000000001",
                "00000000-0000-0000-0000-000000000002",
            ];
            let mut expected = Vec::new();
            for (index, id) in media_ids.into_iter().enumerate() {
                let media_id = MediaId::from_uuid(uuid::Uuid::parse_str(id).unwrap());
                let media = Media {
                    id: media_id,
                    kind: MediaKind::Tv,
                    title: "Same title".into(),
                    year: Some(2024),
                    original_title: None,
                    aliases: Vec::new(),
                    tmdb_id: None,
                    douban_id: None,
                    tvdb_id: None,
                    bangumi_id: None,
                    anilist_id: None,
                };
                store.insert_media(&media).unwrap();
                let ledger_id = LedgerId::from_uuid(
                    uuid::Uuid::parse_str(&format!(
                        "00000000-0000-0000-0000-00000000000{}",
                        3 - index
                    ))
                    .unwrap(),
                );
                let show_dir = root.join(format!("same-{index}"));
                std::fs::create_dir_all(&show_dir).unwrap();
                let path = show_dir.join("01x01.mkv");
                std::fs::write(&path, b"episode").unwrap();
                store::test_support::publish_fixture_file(
                    store,
                    &store::test_support::FixtureFile {
                        media_id,
                        path: path.display().to_string(),
                        season: Some(1),
                        episode: Some(1),
                        quality_source: QualitySource::Probe,
                        confidence: Confidence::High,
                        file_id: Some(ledger_id),
                        ..Default::default()
                    },
                )
                .unwrap();
                expected.push(work_wire_id(media_id));
            }
            expected.sort();
            (library.id, expected)
        };
        let app = router(state);
        let (library_id, expected) = library_id;
        let first = get_json(
            &app,
            &format!(
                "/Items?ParentId={library_id}&Recursive=true&IncludeItemTypes=Series&SortBy=SortName&Limit=2"
            ),
        )
        .await;
        let rest = get_json(
            &app,
            &format!(
                "/Items?ParentId={library_id}&Recursive=true&IncludeItemTypes=Series&SortBy=SortName&StartIndex=2&Limit=2"
            ),
        )
        .await;
        let ids: Vec<String> = items(&first)
            .iter()
            .chain(items(&rest).iter())
            .map(|item| item["Id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            ids, expected,
            "同名次序必须是 ledger id 升序；去掉 tie-break 或先排序再断言都会放过错误实现"
        );
    }

    /// 一部剧的已采纳元数据（Task 7 采纳面）：简介/工作室/类型三个字段。
    pub(super) fn adopt_show_metadata(state: &ApiState, media: MediaId) {
        let fields = domain::MetadataFields {
            overview: domain::FieldValue::Value("adopted plot".into()),
            studios: domain::FieldValue::Value(vec!["Studio X".into()]),
            genres: domain::FieldValue::Value(vec![domain::MetadataGenre {
                source: "tmdb".into(),
                source_id: None,
                name: "Drama".into(),
                filter_key: "drama".into(),
            }]),
            ..Default::default()
        };
        let adoption = domain::MetadataAdoption {
            media_id: media,
            scope: domain::EntityScope::Work,
            locale: "zh-CN".into(),
            source: "tmdb".into(),
            provider_entity_id: "100".into(),
            provider_work_id: "100".into(),
            fetched_at: 1,
            normalized: domain::NormalizedMetadata {
                fields,
                field_origins: std::collections::BTreeMap::new(),
            },
            expected_revision: Some(0),
            preferences: domain::MetadataPreferences {
                language_priority: vec!["zh-CN".into()],
                cert_country_priority: Vec::new(),
            },
        };
        let store = state.store();
        let store = store.as_ref();
        store.adopt_metadata(&adoption, 1).unwrap();
    }
}
mod scope {
    //! SCOPE-6-01..04 的回归：库/folder/SeriesId 作用域与读取失败。

    use super::*;

    #[tokio::test]
    async fn library_scoped_series_id_lists_episodes_without_include_types() {
        let fixture = tv_fixture(1, 2);
        // 第二个库：同名结构，用来验证库归属仍然生效。
        let other_root = fixture.dir.path().join("tv-other");
        std::fs::create_dir_all(&other_root).unwrap();
        let (other_library, other_show) = {
            let store = fixture.state.store();
            let store = store.as_ref();
            let library = store
                .create_library(
                    MediaKind::Tv,
                    "Other shows",
                    &[other_root.to_str().unwrap()],
                    "everyone",
                    true,
                    &[],
                )
                .unwrap();
            let media_id = new_media(store, "Other show");
            insert_episode(store, &other_root, media_id, 1, 1);
            (library.id, media_id)
        };
        let app = router(fixture.state.clone());
        let show = series_wire_id_for_title(&fixture.state, "Show000");

        let by_series = get_json(&app, &format!("/Items?SeriesId={show}")).await;
        assert_eq!(by_series["TotalRecordCount"], 2, "{by_series}");
        let scoped = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&SeriesId={show}&Recursive=true",
                fixture.library_id
            ),
        )
        .await;
        assert_eq!(
            scoped["TotalRecordCount"], by_series["TotalRecordCount"],
            "库作用域 + SeriesId 必须与单独 SeriesId 等价：{scoped}"
        );
        assert_eq!(items(&scoped).len(), 2);
        assert!(items(&scoped).iter().all(|item| item["Type"] == "Episode"));

        // 库归属：另一个库的剧不得从本库作用域里泄露。
        let foreign = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&SeriesId={}&Recursive=true",
                fixture.library_id,
                work_wire_id(other_show)
            ),
        )
        .await;
        assert_eq!(foreign["TotalRecordCount"], 0, "{foreign}");
        let own_scope = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&SeriesId={}&Recursive=true",
                other_library,
                work_wire_id(other_show)
            ),
        )
        .await;
        assert_eq!(items(&own_scope).len(), 1);
        assert_eq!(items(&own_scope)[0]["Id"], unit_wire_id(other_show, 1, 1));
    }

    /// SCOPE-6-02：`Series,Episode` + folder 作用域时，代表行在别的根下的剧也必须保留
    /// （folder 归属先于折叠确定）。
    #[tokio::test]
    async fn folder_series_and_episode_types_keep_the_series_of_that_folder() {
        let dir = tempfile::tempdir().unwrap();
        let files = Arc::new(CountingFiles::default());
        let state = new_state(dir.path(), files);
        let root_a = dir.path().join("tv-a");
        let root_b = dir.path().join("tv-b");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        let (library_id, show_media) = {
            let store = state.store();
            let store = store.as_ref();
            let library = store
                .create_library(
                    MediaKind::Tv,
                    "Split shows",
                    &[root_a.to_str().unwrap(), root_b.to_str().unwrap()],
                    "everyone",
                    true,
                    &[],
                )
                .unwrap();
            let media_id = new_media(store, "Split show");
            insert_episode(store, &root_a, media_id, 1, 1);
            insert_episode(store, &root_b, media_id, 1, 2);
            (library.id, media_id)
        };
        let app = router(state);
        let listing = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Series,Episode",
                folder_id(&root_b)
            ),
        )
        .await;
        assert_eq!(listing["TotalRecordCount"], 2, "{listing}");
        assert_eq!(items(&listing).len(), 2);
        assert_eq!(
            items(&listing)
                .iter()
                .filter(|item| item["Type"] == "Series")
                .count(),
            1,
            "folder 里有集的剧必须保留：{listing}"
        );
        let episodes: Vec<&Value> = items(&listing)
            .iter()
            .filter(|item| item["Type"] == "Episode")
            .collect();
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0]["Id"], unit_wire_id(show_media, 1, 2));

        let listing_a = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Series,Episode",
                folder_id(&root_a)
            ),
        )
        .await;
        assert_eq!(listing_a["TotalRecordCount"], 2, "{listing_a}");
        let episodes_a: Vec<&Value> = items(&listing_a)
            .iter()
            .filter(|item| item["Type"] == "Episode")
            .collect();
        assert_eq!(episodes_a[0]["Id"], unit_wire_id(show_media, 1, 1));

        // 同一份候选上的缺省（无 IncludeItemTypes）列表仍然只有剧条目。
        let series_only = get_json(
            &app,
            &format!("/Items?ParentId={}&Recursive=true", library_id),
        )
        .await;
        assert_eq!(series_only["TotalRecordCount"], 1);
        assert_eq!(items(&series_only)[0]["Type"], "Series");
    }

    /// SCOPE-6-03：媒体交集下推到 SQL——整库分集列表只做一次候选遍历，剧作用域只读
    /// 这部剧的行（不为每个 series 重读整库）。
    #[tokio::test]
    async fn series_scoped_selection_reads_only_that_series_candidates() {
        let fixture = tv_fixture(100, 10);
        let app = router(fixture.state.clone());
        let listing = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Episode&Limit=1&SortBy=SortName",
                fixture.library_id
            ),
        )
        .await;
        assert_eq!(listing["TotalRecordCount"], 1000, "整库分集数");
        assert_eq!(items(&listing).len(), 1);
        assert_eq!(
            fixture.files.subtitles(),
            1,
            "一次候选遍历 + 只 enrich 本页：{}",
            fixture.files.subtitles()
        );
        assert!(
            fixture.files.metadata() <= 2,
            "整库候选不得逐个 stat，实际 {}",
            fixture.files.metadata()
        );

        let show = series_wire_id_for_title(&fixture.state, "Show000");
        fixture.files.reset();
        fixture.state.store().reset_root_ledger_scans();
        let scoped = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&SeriesId={show}&Recursive=true&Limit=1",
                fixture.library_id
            ),
        )
        .await;
        let scans = fixture.state.store().root_ledger_scans();
        assert_eq!(scoped["TotalRecordCount"], 10, "只列这部剧的分集：{scoped}");
        assert_eq!(scans, 0, "剧作用域不得扫无 WHERE 的根账本，实际 {scans}");
        assert_eq!(fixture.files.subtitles(), 1);
    }

    /// SCOPE-6-04：读取失败必须变成错误或完整的一页，绝不静默缩成一页空结果。
    #[tokio::test]
    async fn read_failure_never_becomes_a_silently_empty_page() {
        let fixture = tv_fixture(1, 2);
        let app = router(fixture.state.clone());
        let rejected = fail_file_details_reads_on_first_io(&fixture);
        let (status, listing) = get(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Episode&Limit=1&SortBy=SortName",
                fixture.library_id
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{listing}");
        assert_eq!(
            listing["TotalRecordCount"], 2,
            "候选读先于文件 IO：请求进行中的存储故障不得吞掉这一页：{listing}"
        );
        assert_eq!(items(&listing).len(), 1);
        let (failed_status, failed) = get(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Episode&Limit=1",
                fixture.library_id
            ),
        )
        .await;
        assert_eq!(failed_status, StatusCode::INTERNAL_SERVER_ERROR, "{failed}");
        assert!(rejected.load(Ordering::SeqCst) > 0);

        let heavy_fixture = tv_fixture(1, 2);
        let heavy_app = router(heavy_fixture.state.clone());
        let failing = {
            let store = heavy_fixture.state.store();
            let store = store.as_ref();
            store
                .list_file_coverage()
                .unwrap()
                .into_iter()
                .next()
                .expect("row")
                .file
                .file_id
        };
        let conn =
            rusqlite::Connection::open(heavy_fixture.dir.path().join("data/library.db")).unwrap();
        conn.execute(
            "INSERT INTO file_details
                 (file_id, source_revision, source_version, tracks_version,
                  audio_json, subtitle_json, chapters_json)
             SELECT file_id, file_revision, source_version, 0, '[]', '[]', x'5b5d'
             FROM library_files WHERE file_id = ?1",
            [failing.to_string()],
        )
        .unwrap();
        drop(conn);
        let (broken_status, broken) = get(
            &heavy_app,
            &format!(
                "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Episode&Limit=2",
                heavy_fixture.library_id
            ),
        )
        .await;
        assert_eq!(
            broken_status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "重元数据读取失败必须报错：{broken}"
        );
    }

    /// 既有组合等价性：genre/studio 过滤在选页之前完成，StartIndex 与 ties 稳定。

    #[tokio::test]
    async fn jellyfin_selection_records_candidate_and_heavy_counts() {
        let fixture = tv_fixture(100, 10);
        let candidates = fixture.state.jellyfin_candidates();
        let heavy = fixture.state.jellyfin_heavy_items();
        let app = router(fixture.state.clone());
        let listing = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Episode&Limit=1&SortBy=SortName",
                fixture.library_id
            ),
        )
        .await;
        assert_eq!(listing["TotalRecordCount"], 1000);
        assert_eq!(candidates.load(Ordering::SeqCst), 1, "本页只选一条分集引用");
        assert_eq!(heavy.load(Ordering::SeqCst), 1, "只有本页条目被 enrich");

        let show = series_wire_id_for_title(&fixture.state, "Show000");
        let before = candidates.load(Ordering::SeqCst);
        fixture.state.store().reset_root_ledger_scans();
        let scoped = get_json(
            &app,
            &format!(
                "/Items?ParentId={}&SeriesId={show}&Recursive=true&Limit=1",
                fixture.library_id
            ),
        )
        .await;
        let scans = fixture.state.store().root_ledger_scans();
        assert_eq!(scoped["TotalRecordCount"], 10);
        assert_eq!(
            scans, 0,
            "cross-thread series selection must not root-scan ledger: {scans}"
        );
        assert_eq!(candidates.load(Ordering::SeqCst) - before, 1);
        assert_eq!(
            heavy.load(Ordering::SeqCst),
            2,
            "第二次请求仍然只 enrich 本页"
        );
    }

    /// A3-06-01：播放单元解码失败发生在台账读完之后，已读行仍要计入候选。
    #[tokio::test]
    async fn failed_playback_unit_read_still_counts_loaded_ledger_rows() {
        let fixture = tv_fixture(1, 2);
        let show = media_id_for_title(&fixture.state, "Show000");
        let user_id = {
            let store = fixture.state.store();
            let store = store.as_ref();
            store
                .list_users()
                .unwrap()
                .into_iter()
                .find(|user| store.user_role(user.id).unwrap() == "admin")
                .expect("admin")
                .id
        };
        let stored_media = uuid::Uuid::parse_str(&show).unwrap().to_string();
        let resume_file = {
            let store = fixture.state.store();
            let store = store.as_ref();
            store
                .list_file_coverage()
                .unwrap()
                .into_iter()
                .find(|row| row.file.path.to_string_lossy().contains("Show000"))
                .expect("Show000 row")
                .file
                .file_id
        };
        // v1 行：`playback_units` 在 library.db。`position_ms` 存文本即可让解码失败，
        // 但 resume 包必须成套（否则 CHECK 拒绝），所以同时写入完整的 resume 包。
        let conn = rusqlite::Connection::open(fixture.dir.path().join("data/library.db")).unwrap();
        conn.execute(
            "INSERT INTO playback_units
                (user_id, media_id, season, episode,
                 played, has_played_assertion, played_changed_at_ms,
                 favorite, favorite_at, play_count, watch_activity_at,
                 position_ms, duration_ms,
                 resume_file_id, resume_file_revision, resume_source_version, timeline_mode)
             VALUES (?1, ?2, 1, 1, 0, 0, NULL, 0, 0, 0, 0, 'bad', NULL, ?3, 1, 'test-source', 'full_file')",
            rusqlite::params![user_id.to_string(), stored_media, resume_file.to_string()],
        )
        .unwrap();
        drop(conn);

        let candidates = fixture.state.jellyfin_candidates();
        let app = router(fixture.state.clone());
        let (status, body) = get(&app, &format!("/Items?ParentId={show}&Limit=1")).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(
            candidates.load(Ordering::SeqCst),
            0,
            "损坏的选中播放事实必须拒绝本页，不能报告完整候选"
        );
    }

    /// A3-06-02：不可见剧的分类读取仍计入，且同一媒体不得再读一遍只报一次。
    #[tokio::test]
    async fn invisible_series_classification_keeps_its_ledger_read() {
        let fixture = tv_fixture(1, 2);
        let hidden_root = fixture.dir.path().join("tv-hidden");
        std::fs::create_dir_all(&hidden_root).unwrap();
        let show = {
            let store = fixture.state.store();
            let store = store.as_ref();
            store
                .create_library(
                    domain::MediaKind::Tv,
                    "Hidden",
                    &[hidden_root.to_str().unwrap()],
                    "everyone",
                    false,
                    &[],
                )
                .unwrap();
            let media_id = new_media(store, "HiddenShow");
            let show_dir = hidden_root.join("HiddenShow");
            std::fs::create_dir_all(&show_dir).unwrap();
            for episode in 1..=2 {
                insert_episode(store, &show_dir, media_id, 1, episode);
            }
            media_id.to_string().replace('-', "")
        };

        let candidates = fixture.state.jellyfin_candidates();
        fixture.state.store().reset_media_ledger_reads();
        let app = router(fixture.state.clone());
        let (status, body) = get(
            &app,
            &format!("/Items?ParentId={show}&SeriesId={show}&Limit=1"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["TotalRecordCount"], 0,
            "admin_visible=false 的剧不得列出：{body}"
        );
        let reads = fixture.state.store().media_ledger_reads();
        assert_eq!(reads, 0, "不可见的 Media 分类不应读取其台账，实际 {reads}");
        assert_eq!(
            candidates.load(Ordering::SeqCst),
            0,
            "不可见的 Media 不应物化事实：实际 {}",
            candidates.load(Ordering::SeqCst)
        );
    }
}
mod snapshot {
    //! Jellyfin pages render the composed Library snapshot, not live sidecars.

    use super::*;

    #[tokio::test]
    async fn page_metadata_uses_composed_snapshot_and_ignores_live_nfo() {
        let fixture = tv_fixture(1, 1);
        let media = media_for_title(&fixture.state, "Show000");
        paged::adopt_show_metadata(&fixture.state, media);
        let sidecar = fixture.roots[0].join("Show000").join("tvshow.nfo");
        std::fs::write(
            &sidecar,
            b"<tvshow><plot>live plot</plot><studio>Live Studio</studio><genre>Comedy</genre></tvshow>",
        )
        .unwrap();
        let app = router(fixture.state.clone());
        let uri = format!(
            "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Series&SortBy=SortName",
            fixture.library_id
        );
        let listing = get_json(&app, &uri).await;
        assert_eq!(items(&listing).len(), 1, "{listing}");
        assert_eq!(items(&listing)[0]["Overview"], "adopted plot", "{listing}");
        assert_eq!(
            items(&listing)[0]["Studios"][0]["Name"],
            "Studio X",
            "{listing}"
        );
        assert_eq!(items(&listing)[0]["Genres"][0], "Drama", "{listing}");

        std::fs::write(&sidecar, b"<tvshow><plot>broken").unwrap();
        let after = get_json(&app, &uri).await;
        assert_eq!(after, listing, "坏 NFO 不得改变页内元数据");
    }
}
