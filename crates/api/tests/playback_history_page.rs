//! B5b：播放历史接入 SQL 可见范围分页。
//!
//! characterization：entries/has_more/复合游标/days/scope=all 语义不变，hidden_count 仅首屏统计；
//! 另有一条真实回归：hidden_count 必须覆盖整个 scope，而不是旧的「前 20 万行」窗口。
use store::test_support::{FixtureFile, publish_fixture_file};

#[path = "support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use api::{ApiState, Store, router};
use axum::body::{Body, to_bytes};
use axum::http::Request;
use domain::{Confidence, LedgerId, Media, MediaId, MediaKind, QualitySource, UserRole};
use downloader::MemoryDownloader;
use indexer::{FetchRequest, Fetcher, IndexerError, RegistrySnapshot};
use serde_json::Value;
use tower::ServiceExt;

struct NoFetch;
impl Fetcher for NoFetch {
    fn fetch(&self, _request: &FetchRequest) -> Result<String, IndexerError> {
        Err(IndexerError::Fetch("offline fixture".into()))
    }
}

fn make_state(root: &Path) -> ApiState {
    ApiState::new(
        Store::open(root.join("data")).unwrap(),
        "management-secret".into(),
        RegistrySnapshot::builtin().unwrap(),
        Arc::new(NoFetch),
        Arc::new(MemoryDownloader::new(root.join("stage"))),
    )
    .unwrap()
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

async fn json_data(response: axum::response::Response) -> Value {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["ok"], true, "status={status} body={body}");
    body.get("data").cloned().unwrap_or(Value::Null)
}

async fn history(app: &axum::Router, token: &str, query: &str) -> Value {
    let uri = if query.is_empty() {
        "/api/v1/playback/history".to_string()
    } else {
        format!("/api/v1/playback/history?{query}")
    };
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    json_data(app.clone().oneshot(request).await.unwrap()).await
}

fn seed_member(store: &Store, login: &str) -> (domain::UserId, String) {
    let id = domain::UserId::new();
    store
        .insert_user_with_password(
            &domain::User {
                id,
                login: login.into(),
                enabled: true,
                role: UserRole::Member,
            },
            "member-pass",
        )
        .unwrap();
    let token = format!("{login}-session");
    store.set_user_token(id, &token).unwrap();
    (id, token)
}

/// 成员可见的媒体库（access_mode=everyone）。
fn seed_visible_library(store: &Store, root: &Path) -> PathBuf {
    let library_root = root.join("visible-library");
    std::fs::create_dir_all(&library_root).unwrap();
    store
        .create_library(
            MediaKind::Movie,
            "Visible",
            &[library_root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    library_root
}

fn seed_media_with_ledger(store: &Store, library_root: &Path, title: &str) -> (MediaId, LedgerId) {
    let media = Media {
        id: MediaId::new(),
        kind: MediaKind::Movie,
        title: title.into(),
        year: None,
        original_title: None,
        aliases: Vec::new(),
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    };
    store.insert_media(&media).unwrap();
    let path = library_root.join(format!("{title}.mkv"));
    std::fs::write(&path, b"x").unwrap();
    let file_id = LedgerId::new();
    publish_fixture_file(
        store,
        &FixtureFile {
            file_id: Some(file_id),
            media_id: media.id,
            path: path.display().to_string(),
            season: None,
            episode: None,
            resolution: None,
            codec: None,
            hdr: None,
            quality_source: QualitySource::Probe,
            confidence: Confidence::High,
            filter_score: None,
            ..Default::default()
        },
    )
    .unwrap();
    (media.id, file_id)
}

/// 没有 ledger 行的媒体不会出现在成员可见集合里（= hidden）。
fn seed_hidden_media(store: &Store, title: &str) -> MediaId {
    let media = Media {
        id: MediaId::new(),
        kind: MediaKind::Movie,
        title: title.into(),
        year: None,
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

/// 先授权成员创建历史，再由调用方隐藏该 Library。
fn seed_hidden_playable_media(
    store: &Store,
    root: &Path,
    title: &str,
    member: domain::UserId,
) -> (MediaId, LedgerId, String) {
    let library_root = root.join("hidden-library");
    std::fs::create_dir_all(&library_root).unwrap();
    let library = store
        .create_library(
            MediaKind::Movie,
            "Hidden",
            &[library_root.to_str().unwrap()],
            "selected",
            true,
            &[member],
        )
        .unwrap();
    let (media, file) = seed_media_with_ledger(store, &library_root, title);
    (media, file, library.id)
}

fn log_play(
    store: &Store,
    user_id: domain::UserId,
    media_id: MediaId,
    file_id: LedgerId,
    started_at: i64,
    device: &str,
) {
    let play_session_id =
        support::session::issue_session(store, user_id, device, file_id, started_at);
    store
        .upsert_session(&api::store::SessionRow {
            device_id: device.into(),
            user_id,
            media_id,
            season: Some(-1),
            episode: Some(-1),
            client: Some("test".into()),
            device_name: Some("test".into()),
            client_version: None,
            play_method: "local".into(),
            position_ms: 10,
            start_position_ms: 0,
            duration_ms: Some(100),
            paused: false,
            watched_ms: 10,
            rate_bps: 0,
            bytes_sent: 0,
            connections: 1,
            admin_ended: false,
            started_at,
            last_report_at: started_at,
            last_report_at_ms: started_at * 1000,
            ledger_id: Some(file_id.to_string()),
            play_session_id: Some(play_session_id),
            last_event_sequence: None,
        })
        .unwrap();
    store
        .close_session(user_id, device, started_at + 1)
        .unwrap();
}

#[tokio::test]
async fn entries_skip_hidden_rows_and_hidden_count_covers_scope() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let state = make_state(tmp.path());
    let app = router(state.clone());
    let store = state.store();
    let library_root = seed_visible_library(store.as_ref(), tmp.path());
    let (member, token) = seed_member(store.as_ref(), "alice");
    let (visible, visible_file, hidden, hidden_file, hidden_library) = {
        let guard = store.as_ref();
        let (visible, visible_file) = seed_media_with_ledger(guard, &library_root, "Visible");
        let (hidden, hidden_file, library) =
            seed_hidden_playable_media(guard, tmp.path(), "Hidden", member);
        (visible, visible_file, hidden, hidden_file, library)
    };
    {
        let guard = store.as_ref();
        log_play(guard, member, visible, visible_file, 3000, "dev-visible");
        log_play(guard, member, hidden, hidden_file, 2000, "dev-hidden");
        log_play(guard, member, visible, visible_file, 1000, "dev-visible-2");
        guard
            .update_library(&hidden_library, None, None, Some(("selected", true, &[])))
            .unwrap();
    }

    let data = history(&app, &token, "").await;
    let entries = data["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "hidden rows must not appear: {data}");
    assert_eq!(data["hidden_count"], 1, "scope hidden rows: {data}");
    assert_eq!(data["has_more"], false);
    assert_eq!(data["next_cursor"], Value::Null);
    assert_eq!(data["next_cursor_id"], Value::Null);
}

#[tokio::test]
async fn hidden_total_is_only_returned_once_and_continuations_recheck_access() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let state = make_state(tmp.path());
    let app = router(state.clone());
    let store = state.store();
    let library_root = seed_visible_library(&store, tmp.path());
    let (member, token) = seed_member(&store, "paging");
    let (media, file) = seed_media_with_ledger(&store, &library_root, "Visible");
    let (hidden, hidden_file, library_id) =
        seed_hidden_playable_media(&store, tmp.path(), "Private", member);
    log_play(&store, member, hidden, hidden_file, 1000, "first-hidden");
    log_play(&store, member, media, file, 2000, "middle");
    log_play(&store, member, media, file, 3000, "latest");
    store.update_library(&library_id, None, None, Some(("selected", true, &[]))).unwrap();

    let first = history(&app, &token, "limit=1").await;
    assert_eq!(first["hidden_count"], 1);
    let query = format!("scope=all&before={}&before_id={}",
        first["next_cursor"].as_str().unwrap(), first["next_cursor_id"].as_str().unwrap());
    let next = history(&app, &token, &query).await;
    assert_eq!(next["entries"].as_array().unwrap().len(), 1);
    assert_eq!(next["entries"][0]["media"]["title"], "Visible");
    assert_eq!(next.get("hidden_count"), Some(&Value::Null), "{next}");
    let time_only = history(&app, &token, "before=2000000").await;
    assert_eq!(time_only["entries"], serde_json::json!([]));
    assert_eq!(time_only.get("hidden_count"), Some(&Value::Null));

    store.update_library(&library_id, None, None, Some(("selected", true, &[member]))).unwrap();
    let changed = history(&app, &token, &query).await;
    assert_eq!(changed["entries"].as_array().unwrap().len(), 2);
    assert_eq!(history(&app, &token, "limit=1").await["hidden_count"], 0);
}

#[tokio::test]
async fn same_second_rows_page_without_gaps_or_duplicates() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let state = make_state(tmp.path());
    let app = router(state.clone());
    let store = state.store();
    let library_root = seed_visible_library(store.as_ref(), tmp.path());
    let (member, token) = seed_member(store.as_ref(), "bob");
    let (visible, visible_file) = {
        let guard = store.as_ref();
        seed_media_with_ledger(guard, &library_root, "SameSecond")
    };
    let same_second = 5_000_000;
    {
        let guard = store.as_ref();
        for device in ["dev-a", "dev-b", "dev-c"] {
            log_play(guard, member, visible, visible_file, same_second, device);
        }
    }

    let mut seen: Vec<String> = Vec::new();
    let mut cursor: Option<(String, String)> = None;
    for page in 0..3 {
        let query = match &cursor {
            Some((before, before_id)) => format!("limit=1&before={before}&before_id={before_id}"),
            None => "limit=1".to_string(),
        };
        let data = history(&app, &token, &query).await;
        let entries = data["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1, "page {page}: {data}");
        seen.push(entries[0]["id"].as_str().unwrap().to_string());
        if page < 2 {
            assert_eq!(data["has_more"], true, "page {page}: {data}");
            cursor = Some((
                data["next_cursor"].as_str().unwrap().to_string(),
                data["next_cursor_id"].as_str().unwrap().to_string(),
            ));
        } else {
            assert_eq!(data["has_more"], false, "page {page}: {data}");
            assert_eq!(data["next_cursor"], Value::Null);
        }
    }
    seen.sort();
    seen.dedup();
    assert_eq!(
        seen.len(),
        3,
        "same-second pagination must not repeat or drop rows"
    );
}

#[tokio::test]
async fn days_filter_applies_to_page_and_hidden_count() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let state = make_state(tmp.path());
    let app = router(state.clone());
    let store = state.store();
    let library_root = seed_visible_library(store.as_ref(), tmp.path());
    let (member, token) = seed_member(store.as_ref(), "carol");
    let (visible, visible_file, hidden, hidden_file, hidden_library) = {
        let guard = store.as_ref();
        let (visible, visible_file) = seed_media_with_ledger(guard, &library_root, "Recent");
        let (hidden, hidden_file, library) =
            seed_hidden_playable_media(guard, tmp.path(), "HiddenRecent", member);
        (visible, visible_file, hidden, hidden_file, library)
    };
    let now = now_secs();
    {
        let guard = store.as_ref();
        log_play(
            guard,
            member,
            visible,
            visible_file,
            now - 3600,
            "dev-recent",
        );
        log_play(
            guard,
            member,
            hidden,
            hidden_file,
            now - 7200,
            "dev-hidden-recent",
        );
        log_play(
            guard,
            member,
            visible,
            visible_file,
            now - 10 * 86_400,
            "dev-old",
        );
        log_play(
            guard,
            member,
            hidden,
            hidden_file,
            now - 11 * 86_400,
            "dev-hidden-old",
        );
        guard
            .update_library(&hidden_library, None, None, Some(("selected", true, &[])))
            .unwrap();
    }

    let data = history(&app, &token, "days=5").await;
    let entries = data["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "days must filter the page: {data}");
    assert_eq!(
        data["hidden_count"], 1,
        "days must filter hidden_count: {data}"
    );
    assert_eq!(data["has_more"], false);
}

#[tokio::test]
async fn admin_scope_all_ignores_visibility() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let state = make_state(tmp.path());
    let app = router(state.clone());
    let store = state.store();
    let library_root = seed_visible_library(store.as_ref(), tmp.path());
    let (member, _token) = seed_member(store.as_ref(), "dave");
    let (visible, visible_file, hidden, hidden_file, hidden_library) = {
        let guard = store.as_ref();
        let (visible, visible_file) = seed_media_with_ledger(guard, &library_root, "AdminVisible");
        let (hidden, hidden_file, library) =
            seed_hidden_playable_media(guard, tmp.path(), "AdminHidden", member);
        (visible, visible_file, hidden, hidden_file, library)
    };
    {
        let guard = store.as_ref();
        log_play(guard, member, visible, visible_file, 2000, "dev-visible");
        log_play(guard, member, hidden, hidden_file, 1000, "dev-hidden");
        guard
            .update_library(&hidden_library, None, None, Some(("selected", true, &[])))
            .unwrap();
    }

    let data = history(&app, "management-secret", "scope=all").await;
    let entries = data["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "admin scope=all sees every row: {data}");
    assert_eq!(data["hidden_count"], 0);
}

#[tokio::test]
async fn member_without_visible_library_gets_empty_page() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let state = make_state(tmp.path());
    let app = router(state.clone());
    let store = state.store();
    let (member, token) = seed_member(store.as_ref(), "erin");
    let (hidden, hidden_file, hidden_library) =
        seed_hidden_playable_media(store.as_ref(), tmp.path(), "NoLibrary", member);
    log_play(
        store.as_ref(),
        member,
        hidden,
        hidden_file,
        1000,
        "dev-hidden",
    );
    store
        .update_library(&hidden_library, None, None, Some(("selected", true, &[])))
        .unwrap();

    let data = history(&app, &token, "").await;
    assert_eq!(data["entries"].as_array().unwrap().len(), 0, "{data}");
    assert_eq!(data["has_more"], false);
    assert_eq!(
        data["hidden_count"], 1,
        "scope hidden rows are still counted"
    );
}

/// 真实回归：hidden_count 必须覆盖整个 scope，而不是旧的「前 20 万行」窗口。
///
/// fixture 用 raw SQL 批量写入 200_001 行（20 万 visible + 1 条最旧的 hidden），
/// 旧实现的 `list_logs(200_000, …)` 会漏掉排在窗口之外的那条 hidden。
#[tokio::test]
async fn hidden_count_counts_rows_beyond_the_legacy_cap() {
    const VISIBLE_ROWS: i64 = 200_000;

    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let state = make_state(tmp.path());
    let app = router(state.clone());
    let store = state.store();
    let library_root = seed_visible_library(store.as_ref(), tmp.path());
    let (member, token) = seed_member(store.as_ref(), "frank");
    let (visible, hidden) = {
        let guard = store.as_ref();
        (
            seed_media_with_ledger(guard, &library_root, "CapVisible").0,
            seed_hidden_media(guard, "CapHidden"),
        )
    };

    let base = now_secs();
    let connection = rusqlite::Connection::open(tmp.path().join("data/library.db")).unwrap();
    let transaction = connection.unchecked_transaction().unwrap();
    {
        let mut insert = transaction
            .prepare(
                "INSERT INTO playback_logs
                    (id, user_id, media_id, device_id, play_session_id, generation,
                     file_id, file_revision, source_version, timeline_mode,
                     play_method, started_at, ended_at,
                     watched_ms, start_position_ms, end_position_ms, completed)
                 VALUES (?1, ?2, ?3, 'cap-device', ?4, 1,
                         'cap-file', 1, 'v1', 'full_file',
                         'local', ?5, ?6, 0, 0, 0, 1)",
            )
            .unwrap();
        for index in 0..VISIBLE_ROWS {
            insert
                .execute(rusqlite::params![
                    format!("{index:032x}"),
                    member.to_string(),
                    visible.to_string(),
                    format!("cap-session-{index}"),
                    base - index,
                    base - index + 1
                ])
                .unwrap();
        }
        // 最旧的一行：超出旧实现 200_000 行窗口，且 media 对成员不可见。
        insert
            .execute(rusqlite::params![
                format!("{:032x}", 1_000_000u64),
                member.to_string(),
                hidden.to_string(),
                "cap-session-hidden",
                base - 20_000_000,
                base - 20_000_000 + 1
            ])
            .unwrap();
    }
    transaction.commit().unwrap();

    let data = history(&app, &token, "").await;
    assert_eq!(
        data["entries"].as_array().unwrap().len(),
        30,
        "page stays limit-sized: {data}"
    );
    assert_eq!(data["has_more"], true);
    assert_eq!(
        data["hidden_count"], 1,
        "hidden rows outside the legacy 200k window must still be counted: {data}"
    );
}
