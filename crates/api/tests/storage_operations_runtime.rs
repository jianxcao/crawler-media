//! Task 13: `PATCH /libraries/{id}` hands a root/locale change to a resumable
//! operation (`202` + `operation_id`), the operation is observable over HTTP until it
//! is terminal, and a Library that is `reindexing` refuses conflicting writes with
//! `409 library.reindexing` while reads keep working.
//!
//! Every assertion reads a public seam: HTTP status + JSON, or committed Store state.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use api::{management::ApiState, router};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use domain::{
    Confidence, FilePresence, FilePublication, FileVersion, LedgerId, LibraryFile, Media, MediaId,
    MediaKind, QualitySource, UnitKey,
};
use downloader::MemoryDownloader;
use indexer::{FetchRequest, Fetcher, IndexerError, RegistrySnapshot};
use store::library_write::{FilePublication as StorePublication, WriteScope};
use tower::ServiceExt;

/// The replaced root sits *inside* the new root, mirroring a real "move the Library up
/// one directory" change: every published file keeps a longest-prefix owner in the new
/// set, which is the only way a root can be pruned once nothing references it.
const OLD_ROOT: &str = "media/old-root";
const NEW_ROOT: &str = "media";

struct NoFetch;

impl Fetcher for NoFetch {
    fn fetch(&self, _: &FetchRequest) -> Result<String, IndexerError> {
        Err(IndexerError::Fetch("offline".into()))
    }
}

fn request(method: &str, path: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("Authorization", "Bearer secret")
        .body(Body::empty())
        .unwrap()
}

fn json_request(method: &str, path: &str, body: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("Authorization", "Bearer secret")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn body_json(response: axum::response::Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
}

fn stage(temp: &tempfile::TempDir) -> ApiState {
    ApiState::new(
        store::Store::open(temp.path().join("data")).unwrap(),
        "secret".into(),
        RegistrySnapshot::builtin().unwrap(),
        Arc::new(NoFetch),
        Arc::new(MemoryDownloader::new(temp.path().join("stage"))),
    )
    .unwrap()
}

fn media(store: &store::Store, id: &str) -> Media {
    let media = Media {
        id: id.parse().unwrap(),
        kind: MediaKind::Movie,
        title: "Show".into(),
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
    media
}

fn root_id_of(store: &store::Store, library_id: &str, path: &Path) -> String {
    store
        .list_library_roots()
        .unwrap()
        .into_iter()
        .find(|root| root.library_id.as_str() == library_id && root.path == path)
        .unwrap_or_else(|| panic!("root {path:?} must exist"))
        .id
}

fn publish_one(
    store: &store::Store,
    library_id: domain::LibraryId,
    media: &Media,
    root_id: &str,
    path: &str,
) -> LedgerId {
    let file = LibraryFile {
        file_id: LedgerId::new(),
        library_id,
        root_id: root_id.to_string(),
        media_id: media.id,
        kind: MediaKind::Movie,
        path: PathBuf::from(path),
        version: FileVersion {
            revision: 1,
            source_version: "v1".into(),
        },
        presence: FilePresence::Present,
        publication: FilePublication::Published,
        size_bytes: Some(2048),
        stat_known: true,
        created_ns: None,
        modified_ns: None,
        source_digest: None,
        source_path: None,
        transfer_mode: None,
        resolution: Some("1080p".into()),
        codec: None,
        hdr: None,
        quality_source: QualitySource::Release,
        confidence: Confidence::High,
        filter_score: None,
        release_quality: None,
        duration_ms: None,
        tracks_version: 0,
        poster_path: None,
        backdrop_path: None,
        still_path: None,
    };
    let scope = WriteScope {
        library_id,
        config_revision: 0,
    };
    let observations = store.nfo_input_observer().observe(
        &file.path,
        file.kind,
        &[UnitKey::WHOLE],
        "zh-CN",
        &file.version,
        scope.config_revision,
    );
    store
        .publish_files(
            &scope,
            &[StorePublication {
                file: &file,
                units: &[UnitKey::WHOLE],
                expected_version: None,
                nfo_observation: Some(&observations),
                probe_required: false,
            }],
            1_000,
        )
        .unwrap();
    file.file_id
}

struct Seeded {
    library_id: String,
    media_id: MediaId,
    file_id: LedgerId,
    old_root: PathBuf,
}

fn seed_library(state: &ApiState, temp: &tempfile::TempDir) -> Seeded {
    let old_root = temp.path().join(OLD_ROOT);
    std::fs::create_dir_all(&old_root).unwrap();
    let handle = state.store();
    let store = handle.as_ref();
    let library = store
        .create_library(
            MediaKind::Movie,
            "Extra",
            &[old_root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let root_id = root_id_of(store, &library.id, &old_root);
    let media = media(store, "00000000-0000-0000-0000-0000000000c1");
    let file_path = old_root.join("movie.mkv");
    std::fs::write(&file_path, b"video").unwrap();
    std::fs::write(
        file_path.with_extension("nfo"),
        "<movie><title>Show</title></movie>",
    )
    .unwrap();
    let file_id = publish_one(
        store,
        library.id.parse().unwrap(),
        &media,
        &root_id,
        file_path.to_str().unwrap(),
    );
    Seeded {
        library_id: library.id,
        media_id: media.id,
        file_id,
        old_root,
    }
}

fn new_root(temp: &tempfile::TempDir) -> PathBuf {
    let path = temp.path().join(NEW_ROOT);
    std::fs::create_dir_all(&path).unwrap();
    path
}

async fn poll_operation(
    app: &axum::Router,
    library_id: &str,
    operation_id: &str,
) -> serde_json::Value {
    let path = format!("/api/v1/libraries/{library_id}/operations/{operation_id}");
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let response = app.clone().oneshot(request("GET", &path)).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = body_json(response).await;
            let state = body["data"]["state"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            if state == "succeeded" {
                break body;
            }
            assert_ne!(state, "failed", "operation failed: {body}");
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("operation must reach a terminal state")
}

#[tokio::test]
async fn patch_without_roots_stays_synchronous() {
    let temp = tempfile::tempdir().unwrap();
    let state = stage(&temp);
    let seeded = seed_library(&state, &temp);
    let app = router(state.clone());

    let response = app
        .oneshot(json_request(
            "PATCH",
            &format!("/api/v1/libraries/{}", seeded.library_id),
            serde_json::json!({ "name": "Renamed" }),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["data"]["name"], "Renamed");
    assert_eq!(
        body["data"]["root_paths"].as_array().unwrap().len(),
        1,
        "a rename must not touch the roots: {body}"
    );
    assert!(
        body["data"].get("operation_id").is_none(),
        "a rename is not an operation: {body}"
    );
    assert_eq!(
        state
            .store()
            .library_lifecycle_state(&seeded.library_id)
            .unwrap(),
        "ready"
    );
}

#[tokio::test]
async fn patch_with_roots_is_accepted_and_migrates_files() {
    let temp = tempfile::tempdir().unwrap();
    let state = stage(&temp);
    let seeded = seed_library(&state, &temp);
    let target = new_root(&temp);
    let app = router(state.clone());

    let response = app
        .clone()
        .oneshot(json_request(
            "PATCH",
            &format!("/api/v1/libraries/{}", seeded.library_id),
            serde_json::json!({ "root_paths": [target.to_str().unwrap()] }),
        ))
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::ACCEPTED,
        "a root replacement is a resumable operation"
    );
    let accepted = body_json(response).await;
    let operation_id = accepted["data"]["operation_id"]
        .as_str()
        .unwrap_or_else(|| panic!("202 must carry an operation id: {accepted}"))
        .to_string();
    assert_eq!(accepted["data"]["library_id"], seeded.library_id);
    assert_eq!(accepted["data"]["kind"], "roots");

    let status = poll_operation(&app, &seeded.library_id, &operation_id).await;
    assert_eq!(status["data"]["state"], "succeeded");
    assert_eq!(status["data"]["library_id"], seeded.library_id);

    let handle = state.store();
    let store = handle.as_ref();
    let library = store.get_library(&seeded.library_id).unwrap().unwrap();
    assert_eq!(library.root_paths, vec![target.clone()]);
    assert_eq!(
        store.library_lifecycle_state(&seeded.library_id).unwrap(),
        "ready",
        "the operation must release the freeze"
    );
    let page = store
        .library_file_page(
            seeded.library_id.parse().unwrap(),
            seeded.media_id,
            None,
            10,
        )
        .unwrap();
    assert_eq!(page.files.len(), 1);
    assert_eq!(page.files[0].file_id, seeded.file_id);
    assert_eq!(
        page.files[0].root_id,
        root_id_of(store, &seeded.library_id, &target)
    );
    let nfo: (String, String) = {
        let conn = rusqlite::Connection::open(temp.path().join("data").join("library.db")).unwrap();
        conn.query_row(
            "SELECT library_id, root_id FROM library_metadata_inputs WHERE media_id = ?1",
            [seeded.media_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    };
    assert_eq!(
        nfo.0,
        page.files[0].library_id.to_string(),
        "the NFO observation must stay in the Library that owns its file"
    );
    assert_eq!(
        nfo.1, page.files[0].root_id,
        "the NFO observation must move to the new root together with its file"
    );
}

#[tokio::test]
async fn conflicting_write_is_refused_while_reindexing() {
    let temp = tempfile::tempdir().unwrap();
    let state = stage(&temp);
    let seeded = seed_library(&state, &temp);
    let target = new_root(&temp);
    {
        let handle = state.store();
        let store = handle.as_ref();
        let revision = store.library_config_revision(&seeded.library_id).unwrap();
        store
            .begin_library_reconfiguration(
                &store::library_operations::LibraryReconfiguration {
                    operation_id: "op-race".into(),
                    library_id: seeded.library_id.parse().unwrap(),
                    expected_revision: revision,
                    root_paths: Some(vec![target.clone()]),
                    display_locale: None,
                },
                1_000,
            )
            .unwrap();
    }
    let app = router(state.clone());

    let response = app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/libraries/{}/scan", seeded.library_id),
        ))
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::CONFLICT,
        "a scan cannot start while the Library is reindexing"
    );
    let body = body_json(response).await;
    assert_eq!(body["error"]["code"], "library.reindexing");
    assert_eq!(body["error"]["operation_id"], "op-race");

    let response = app
        .oneshot(request(
            "GET",
            &format!("/api/v1/libraries/{}/operations/op-race", seeded.library_id),
        ))
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "polling the frozen Library stays available"
    );
    let body = body_json(response).await;
    assert_eq!(body["data"]["operation_id"], "op-race");
}

#[tokio::test]
async fn unknown_or_foreign_operation_is_not_found() {
    let temp = tempfile::tempdir().unwrap();
    let state = stage(&temp);
    let seeded = seed_library(&state, &temp);
    let target = new_root(&temp);
    {
        let handle = state.store();
        let store = handle.as_ref();
        let revision = store.library_config_revision(&seeded.library_id).unwrap();
        store
            .begin_library_reconfiguration(
                &store::library_operations::LibraryReconfiguration {
                    operation_id: "op-owned".into(),
                    library_id: seeded.library_id.parse().unwrap(),
                    expected_revision: revision,
                    root_paths: Some(vec![target.clone()]),
                    display_locale: None,
                },
                1_000,
            )
            .unwrap();
        let other_root = temp.path().join("other-root");
        std::fs::create_dir_all(&other_root).unwrap();
        store
            .create_library(
                MediaKind::Movie,
                "Other",
                &[other_root.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
    }
    let other = state
        .store()
        .list_libraries()
        .unwrap()
        .into_iter()
        .find(|library| library.name == "Other")
        .unwrap();
    let app = router(state.clone());

    for (library_id, operation_id) in [
        (seeded.library_id.clone(), "op-missing".to_string()),
        (other.id.clone(), "op-owned".to_string()),
    ] {
        let response = app
            .clone()
            .oneshot(request(
                "GET",
                &format!("/api/v1/libraries/{library_id}/operations/{operation_id}"),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = body_json(response).await;
        assert_eq!(body["error"]["code"], "library.operation_not_found");
    }

    let response = app
        .oneshot(request(
            "GET",
            &format!(
                "/api/v1/libraries/{}/operations/op-owned",
                seeded.library_id
            ),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["data"]["operation_id"], "op-owned");
    assert_eq!(body["data"]["kind"], "roots");
}

#[tokio::test]
async fn reindexing_refuses_library_writes_without_half_applying_them() {
    let temp = tempfile::tempdir().unwrap();
    let state = stage(&temp);
    let seeded = seed_library(&state, &temp);
    let target = new_root(&temp);
    {
        let handle = state.store();
        let store = handle.as_ref();
        let revision = store.library_config_revision(&seeded.library_id).unwrap();
        store
            .begin_library_reconfiguration(
                &store::library_operations::LibraryReconfiguration {
                    operation_id: "op-race".into(),
                    library_id: seeded.library_id.parse().unwrap(),
                    expected_revision: revision,
                    root_paths: Some(vec![target.clone()]),
                    display_locale: None,
                },
                1_000,
            )
            .unwrap();
    }
    let app = router(state.clone());

    let response = app
        .oneshot(json_request(
            "PATCH",
            &format!("/api/v1/libraries/{}", seeded.library_id),
            serde_json::json!({ "name": "Renamed", "root_paths": [target.to_str().unwrap()] }),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = body_json(response).await;
    assert_eq!(body["error"]["code"], "library.reindexing");
    assert_eq!(body["error"]["operation_id"], "op-race");

    let library = state
        .store()
        .get_library(&seeded.library_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        library.name, "Extra",
        "the refused request must not half-apply its rename"
    );
    assert_eq!(library.root_paths, vec![seeded.old_root.clone()]);
}

#[tokio::test]
async fn startup_recovery_advances_unfinished_operation_once() {
    let temp = tempfile::tempdir().unwrap();
    let state = stage(&temp);
    let seeded = seed_library(&state, &temp);
    let target = new_root(&temp);
    // A previous process froze the Library and died before applying the new roots; no
    // driver is running for it in this process.
    {
        let handle = state.store();
        let store = handle.as_ref();
        let revision = store.library_config_revision(&seeded.library_id).unwrap();
        store
            .begin_library_reconfiguration(
                &store::library_operations::LibraryReconfiguration {
                    operation_id: "op-crash".into(),
                    library_id: seeded.library_id.parse().unwrap(),
                    expected_revision: revision,
                    root_paths: Some(vec![target.clone()]),
                    display_locale: None,
                },
                1_000,
            )
            .unwrap();
        assert_eq!(
            store.library_lifecycle_state(&seeded.library_id).unwrap(),
            "reindexing"
        );
    }
    let app = router(state.clone());
    let job_loop = api::job_loop::spawn_job_loop_with(
        state.clone(),
        std::time::Duration::from_secs(3_600),
        api::job_loop::unix_now,
    );

    let status = poll_operation(&app, &seeded.library_id, "op-crash").await;
    assert_eq!(status["data"]["state"], "succeeded");
    job_loop.abort();

    let settled = {
        let handle = state.store();
        let store = handle.as_ref();
        assert_eq!(
            store.library_lifecycle_state(&seeded.library_id).unwrap(),
            "ready",
            "recovery must release the freeze"
        );
        let page = store
            .library_file_page(
                seeded.library_id.parse().unwrap(),
                seeded.media_id,
                None,
                10,
            )
            .unwrap();
        assert_eq!(
            page.files[0].root_id,
            root_id_of(store, &seeded.library_id, &target),
            "recovery must finish the migration the previous process started"
        );
        store
            .library_operation_view("op-crash")
            .unwrap()
            .expect("the operation row must stay observable after recovery")
    };
    assert_eq!(settled.state, "succeeded");

    // A terminal operation is never replayed: a second recovery changes no committed fact.
    api::storage_operations::resume_library_reconfigurations(&state).unwrap();
    let again = state
        .store()
        .library_operation_view("op-crash")
        .unwrap()
        .unwrap();
    assert_eq!(again.state, settled.state);
    assert_eq!(
        again.updated_at_ms, settled.updated_at_ms,
        "a completed operation must not be re-executed"
    );
    assert_eq!(again.cursor, settled.cursor);
}

mod media_merge {
    //! Media-merge runtime assertions, split out of `storage_operations_runtime.rs`
    //! to keep the suite under the 800-line file limit.

    use super::*;

    /// 合并请求的两条断言共用一对同类型 Media（`media()` 不带外部 id，因此没有
    /// 需要人工裁决的 refresh target）。
    fn sample_media_ids() -> (&'static str, &'static str) {
        (
            "00000000-0000-0000-0000-0000000000a1",
            "00000000-0000-0000-0000-0000000000a2",
        )
    }

    const MERGE_REQUEST_ID: &str = "00000000-0000-0000-0000-00000000a101";

    fn merge_body(request_id: &str, survivor: &str, loser: &str) -> serde_json::Value {
        serde_json::json!({
            "request_id": request_id,
            "survivor": survivor,
            "loser": loser,
            "survivor_revision": 0,
            "loser_revision": 0,
        })
    }

    async fn post_merge(
        app: &axum::Router,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let response = app
            .clone()
            .oneshot(json_request("POST", "/api/v1/media/merges", body))
            .await
            .unwrap();
        let status = response.status();
        (status, body_json(response).await)
    }

    /// 身份状态没有公开读接口（只有 HTTP 状态与已提交行有意义），直接读已提交的
    /// `media` 行，与 store 侧测试的读法一致。
    fn identity_state(data_dir: &Path, media_id: &str) -> (String, Option<String>) {
        let db = rusqlite::Connection::open_with_flags(
            data_dir.join("library.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        db.query_row(
            "SELECT identity_state, survivor_id FROM media WHERE media_id = ?1",
            rusqlite::params![media_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn media_merge_is_idempotent_and_rejects_a_different_plan() {
        let temp = tempfile::tempdir().unwrap();
        let state = stage(&temp);
        let (survivor, loser) = sample_media_ids();
        {
            let handle = state.store();
            let store = handle.as_ref();
            media(store, survivor);
            media(store, loser);
        }
        let app = router(state.clone());
        let body = merge_body(MERGE_REQUEST_ID, survivor, loser);

        let (status, accepted) = post_merge(&app, body.clone()).await;
        assert_eq!(
            status,
            StatusCode::ACCEPTED,
            "a merge is accepted, not executed inline: {accepted}"
        );
        assert_eq!(
            accepted["data"]["operation_id"], MERGE_REQUEST_ID,
            "the request id is the operation id, so a replay addresses the same row"
        );

        let (replay_status, replayed) = post_merge(&app, body).await;
        assert_eq!(replay_status, StatusCode::ACCEPTED);
        assert_eq!(replayed["data"]["operation_id"], MERGE_REQUEST_ID);

        let mut different_plan = merge_body(MERGE_REQUEST_ID, survivor, loser);
        different_plan["survivor_revision"] = serde_json::json!(1);
        let (conflict_status, conflict) = post_merge(&app, different_plan).await;
        assert_eq!(
            conflict_status,
            StatusCode::CONFLICT,
            "one operation id cannot carry two plans: {conflict}"
        );
        assert_eq!(conflict["error"]["code"], "media.merge_conflict");

        let missing = app
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/media/operations/00000000-0000-0000-0000-00000000dead",
            ))
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            body_json(missing).await["error"]["code"],
            "media.operation_missing"
        );

        let (invalid_status, invalid) =
            post_merge(&app, merge_body("not-a-uuid", survivor, loser)).await;
        assert_eq!(
            invalid_status,
            StatusCode::BAD_REQUEST,
            "a non-UUID request id cannot address a persisted operation: {invalid}"
        );
        assert_eq!(invalid["error"]["code"], "media.merge_invalid");
    }

    #[tokio::test]
    async fn media_merge_driver_retires_the_loser() {
        let temp = tempfile::tempdir().unwrap();
        let state = stage(&temp);
        let (survivor, loser) = sample_media_ids();
        {
            let handle = state.store();
            let store = handle.as_ref();
            media(store, survivor);
            media(store, loser);
        }
        let app = router(state.clone());
        let data_dir = temp.path().join("data");
        // 这两个 Media 没有外部 id，插入时是 `provisional`；合并冻结它们再放行时，存活方
        // 必须回到冻结前的身份，而不是被合并「顺手确认」成别的状态。
        let survivor_before = identity_state(&data_dir, survivor);
        let (status, accepted) =
            post_merge(&app, merge_body(MERGE_REQUEST_ID, survivor, loser)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");

        let job_loop = api::job_loop::spawn_job_loop_with(
            state.clone(),
            std::time::Duration::from_millis(1),
            api::job_loop::unix_now,
        );
        let path = format!("/api/v1/media/operations/{MERGE_REQUEST_ID}");
        let settled = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let response = app.clone().oneshot(request("GET", &path)).await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let body = body_json(response).await;
                let state = body["data"]["state"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                if state == "succeeded" {
                    break body;
                }
                assert_ne!(state, "failed", "merge failed: {body}");
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the background driver must advance the merge to a terminal state");
        assert_eq!(settled["data"]["operation_id"], MERGE_REQUEST_ID);
        job_loop.abort();

        assert_eq!(
            identity_state(&data_dir, loser),
            ("retired".to_string(), Some(survivor.to_string())),
            "the loser must be retired into the survivor"
        );
        assert_eq!(
            identity_state(&data_dir, survivor),
            survivor_before,
            "the survivor must be released back to the identity it was frozen with"
        );
        assert_eq!(
            state.store().unfinished_media_merges().unwrap(),
            Vec::<String>::new(),
            "a succeeded merge must not stay in the recovery set"
        );
    }

    /// 建一条 `catalog_refresh` 定时定义：payload 形状与 `subscribe_create::seed_jobs`
    /// 写入的一致，但 `enabled = false` —— 本测试只关心它的 payload 被收敛，不要它真的跑。
    fn seed_catalog_refresh_def(state: &ApiState, media_id: &str) -> domain::JobDefId {
        let payload = serde_json::json!({ "media_id": media_id }).to_string();
        let def = state
            .jobs()
            .acquire()
            .unwrap()
            .create_def(jobs::NewDef {
                kind: jobs::JobKind::CatalogRefresh,
                scope: jobs::JobScope::Media(media_id.parse().unwrap()),
                name: format!("catalog {media_id}"),
                enabled: false,
                schedule: None,
                payload,
                timeout_secs: Some(120),
                concurrency_key: Some(format!("catalog:{media_id}")),
            })
            .unwrap();
        def.id
    }

    fn payload_media_id(state: &ApiState, def_id: domain::JobDefId) -> String {
        let def = state
            .jobs()
            .acquire()
            .unwrap()
            .def(def_id)
            .unwrap()
            .expect("the seeded definition must still exist");
        let payload: serde_json::Value = serde_json::from_str(&def.payload).unwrap();
        payload["media_id"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn media_merge_converges_queued_job_references_once() {
        let temp = tempfile::tempdir().unwrap();
        let state = stage(&temp);
        let (survivor, loser) = sample_media_ids();
        {
            let handle = state.store();
            let store = handle.as_ref();
            media(store, survivor);
            media(store, loser);
        }
        let def_id = seed_catalog_refresh_def(&state, loser);
        assert_eq!(
            payload_media_id(&state, def_id),
            loser,
            "the fixture must start out pointing at the loser"
        );

        let app = router(state.clone());
        let (status, accepted) =
            post_merge(&app, merge_body(MERGE_REQUEST_ID, survivor, loser)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");

        let job_loop = api::job_loop::spawn_job_loop_with(
            state.clone(),
            std::time::Duration::from_millis(1),
            api::job_loop::unix_now,
        );
        let path = format!("/api/v1/media/operations/{MERGE_REQUEST_ID}");
        let settle = async {
            loop {
                let response = app.clone().oneshot(request("GET", &path)).await.unwrap();
                let body = body_json(response).await;
                let phase = body["data"]["state"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                if phase == "succeeded" {
                    return;
                }
                assert_ne!(phase, "failed", "merge failed: {body}");
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), settle)
            .await
            .expect("the driver must advance the merge to a terminal state");

        let converge = async {
            while payload_media_id(&state, def_id) != survivor {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), converge)
            .await
            .expect("a queued catalog refresh must be rewritten onto the survivor");
        job_loop.abort();

        assert_eq!(
            api::storage_operations::converge_retired_media_refs(&state),
            0,
            "references already point at the survivor, so a second round rewrites nothing"
        );
        assert_eq!(
            payload_media_id(&state, def_id),
            survivor,
            "convergence must stay idempotent"
        );
    }

    fn advance_merge_to_succeeded(store: &store::Store, request_id: &str, now_ms: i64) {
        for _ in 0..1_000 {
            let status = store.advance_media_merge(request_id, now_ms).unwrap();
            if status.state == "succeeded" {
                return;
            }
            assert_ne!(status.state, "failed");
        }
        panic!("media merge {request_id} did not converge within 1000 steps");
    }

    #[tokio::test]
    async fn media_merge_busy_convergence_retries_without_another_merge_or_restart() {
        let temp = tempfile::tempdir().unwrap();
        let state = stage(&temp);
        let (survivor, loser) = sample_media_ids();
        media(state.store().as_ref(), survivor);
        media(state.store().as_ref(), loser);
        let def_id = seed_catalog_refresh_def(&state, loser);
        let (status, _) = post_merge(
            &router(state.clone()),
            merge_body(MERGE_REQUEST_ID, survivor, loser),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        advance_merge_to_succeeded(state.store().as_ref(), MERGE_REQUEST_ID, 10);
        let jobs = state.jobs();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _held = jobs.acquire().unwrap();
            ready_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        ready_rx.recv().unwrap();
        assert_eq!(
            api::storage_operations::converge_retired_media_refs(&state),
            0
        );
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            loop {
                api::storage_operations::advance_media_merges(&state, 11);
                if payload_media_id(&state, def_id) == survivor {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("scheduled convergence retry must run after backoff");
    }

    #[tokio::test]
    async fn overlapping_convergence_success_cannot_clear_newer_failed_retry() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let state = stage(&temp);
        let (survivor, loser) = sample_media_ids();
        let second_survivor = "00000000-0000-0000-0000-0000000000b1";
        let second_loser = "00000000-0000-0000-0000-0000000000b2";
        for id in [survivor, loser, second_survivor, second_loser] {
            media(state.store().as_ref(), id);
        }
        seed_catalog_refresh_def(&state, loser);
        let second_def = seed_catalog_refresh_def(&state, second_loser);
        let second_request = "00000000-0000-0000-0000-00000000b101";
        let app = router(state.clone());
        assert_eq!(
            post_merge(&app, merge_body(MERGE_REQUEST_ID, survivor, loser))
                .await
                .0,
            StatusCode::ACCEPTED
        );
        advance_merge_to_succeeded(state.store().as_ref(), MERGE_REQUEST_ID, 10);
        let db = rusqlite::Connection::open(temp.path().join("data/jobs.db")).unwrap();
        db.execute_batch("BEGIN IMMEDIATE").unwrap();
        let first_state = state.clone();
        let first = std::thread::spawn(move || {
            api::storage_operations::converge_retired_media_refs(&first_state)
        });
        let started = std::time::Instant::now();
        loop {
            if state
                .jobs()
                .try_lock_for(std::time::Duration::ZERO)
                .is_err()
            {
                break;
            }
            assert!(started.elapsed() < std::time::Duration::from_secs(2));
            std::thread::yield_now();
        }
        assert_eq!(
            post_merge(
                &app,
                merge_body(second_request, second_survivor, second_loser)
            )
            .await
            .0,
            StatusCode::ACCEPTED
        );
        advance_merge_to_succeeded(state.store().as_ref(), second_request, 11);
        assert_eq!(
            api::storage_operations::converge_retired_media_refs(&state),
            0
        );
        db.execute_batch("COMMIT").unwrap();
        assert!(first.join().unwrap() > 0);
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            loop {
                api::storage_operations::advance_media_merges(&state, 12);
                if payload_media_id(&state, second_def) == second_survivor {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("older successful snapshot must preserve newer failed retry");
    }

    #[test]
    fn chained_retired_media_converges_directly_to_final_survivor_and_reopens() {
        let temp = tempfile::tempdir().unwrap();
        let state = stage(&temp);
        let a = "00000000-0000-0000-0000-000000000002";
        let b = "00000000-0000-0000-0000-000000000001";
        let c = "00000000-0000-0000-0000-000000000000";
        // Insert B before A: retired-map iteration must not become an ordering dependency.
        for id in [b, a, c] {
            media(state.store().as_ref(), id);
        }
        let def = seed_catalog_refresh_def(&state, a);
        let db = rusqlite::Connection::open(temp.path().join("data/library.db")).unwrap();
        for (from, to) in [(b, c), (a, b)] {
            db.execute(
                "UPDATE media SET identity_state='retired',survivor_id=?2 WHERE media_id=?1",
                rusqlite::params![from, to],
            )
            .unwrap();
        }
        drop(db);
        assert!(api::storage_operations::converge_retired_media_refs(&state) > 0);
        assert_eq!(payload_media_id(&state, def), c);
        drop(state);
        for _ in 0..2 {
            let state = stage(&temp);
            assert_eq!(
                api::storage_operations::converge_retired_media_refs(&state),
                0
            );
            assert_eq!(payload_media_id(&state, def), c);
        }
    }

    #[tokio::test]
    async fn running_catalog_collision_retries_automatically_after_receipt_and_reopens() {
        let temp = tempfile::tempdir().unwrap();
        let state = stage(&temp);
        let (survivor, loser) = sample_media_ids();
        for id in [survivor, loser] {
            media(state.store().as_ref(), id);
        }
        let source = seed_catalog_refresh_def(&state, loser);
        let target = seed_catalog_refresh_def(&state, survivor);
        let claimed = {
            let queue = state.jobs();
            let q = queue.acquire().unwrap();
            q.set_def_enabled_by_id(source, true).unwrap();
            q.ensure_scheduled_for(0, source).unwrap();
            let claimed = q
                .claim(0, 10)
                .unwrap()
                .into_iter()
                .find(|j| j.def_id == Some(source))
                .unwrap();
            q.set_job_progress(claimed.id, "receipt").unwrap();
            q.ensure_scheduled_for(0, source).unwrap();
            claimed
        };
        let db = rusqlite::Connection::open(temp.path().join("data/library.db")).unwrap();
        db.execute(
            "UPDATE media SET identity_state='retired',survivor_id=?2 WHERE media_id=?1",
            rusqlite::params![loser, survivor],
        )
        .unwrap();
        drop(db);
        assert_eq!(
            api::storage_operations::converge_retired_media_refs(&state),
            0
        );
        state
            .jobs()
            .acquire()
            .unwrap()
            .succeed_claimed(&claimed, 1)
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            loop {
                api::storage_operations::advance_media_merges(&state, 2);
                if state
                    .jobs()
                    .acquire()
                    .unwrap()
                    .def(source)
                    .unwrap()
                    .is_none()
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("running collision must automatically converge after completion");
        let receipt = state
            .jobs()
            .acquire()
            .unwrap()
            .get(claimed.id)
            .unwrap()
            .unwrap();
        assert_eq!(receipt.status, jobs::JobStatus::Succeeded);
        assert_eq!(receipt.progress.as_deref(), Some("receipt"));
        assert!(
            !state
                .jobs()
                .acquire()
                .unwrap()
                .def(target)
                .unwrap()
                .unwrap()
                .enabled
        );
        assert!(
            state
                .jobs()
                .acquire()
                .unwrap()
                .get_live_child(target)
                .unwrap()
                .is_some()
        );
        drop(state);
        for _ in 0..2 {
            let state = stage(&temp);
            assert_eq!(
                api::storage_operations::converge_retired_media_refs(&state),
                0
            );
            assert!(
                state
                    .jobs()
                    .acquire()
                    .unwrap()
                    .get_live_child(target)
                    .unwrap()
                    .is_some()
            );
            assert_eq!(
                state
                    .jobs()
                    .acquire()
                    .unwrap()
                    .get(claimed.id)
                    .unwrap()
                    .unwrap()
                    .progress
                    .as_deref(),
                Some("receipt")
            );
        }
    }
}

mod restart_barrier {
    //! Task 13 restart evidence: the reconfiguration freeze is committed Store state, not
    //! process memory, so a restarted process still refuses the old config-worker publish with
    //! `409 library.reindexing` until startup recovery drives the operation to `succeeded`.

    use super::*;

    /// First process: seed a Library, begin a root reconfiguration and report the freeze.
    ///
    /// `state` — and with it the Store connection and the in-memory work registry — goes away
    /// when this returns, so everything asserted afterwards has to come from committed state.
    fn freeze_a_library_then_exit(temp: &tempfile::TempDir) -> Seeded {
        let state = stage(temp);
        let seeded = seed_library(&state, temp);
        let target = new_root(temp);
        let handle = state.store();
        let store = handle.as_ref();
        let revision = store.library_config_revision(&seeded.library_id).unwrap();
        let status = store
            .begin_library_reconfiguration(
                &store::library_operations::LibraryReconfiguration {
                    operation_id: "op-restart".into(),
                    library_id: seeded.library_id.parse().unwrap(),
                    expected_revision: revision,
                    root_paths: Some(vec![target]),
                    display_locale: None,
                },
                1_000,
            )
            .unwrap();
        assert_eq!(status.state, "frozen");
        seeded
    }

    /// Second process: the freeze must be visible with nothing held in memory.
    fn restarted_frozen_facts(
        state: &ApiState,
        library_id: &str,
    ) -> store::library_operations::LibraryOperationView {
        assert!(
            !state.library_work().has_active_work(),
            "nothing is frozen in memory, only in the Store"
        );
        let handle = state.store();
        let store = handle.as_ref();
        assert_eq!(
            store.library_lifecycle_state(library_id).unwrap(),
            "reindexing",
            "the committed freeze still bars writes"
        );
        assert_eq!(
            store.unfinished_library_operations().unwrap(),
            vec!["op-restart".to_string()],
            "the operation stays visible for startup recovery"
        );
        store
            .library_operation_view("op-restart")
            .unwrap()
            .expect("the operation row outlives the process that created it")
    }

    /// The persisted barrier alone must refuse the old config-worker publish with 409.
    async fn assert_persisted_barrier_refuses_config_write(app: &axum::Router, library_id: &str) {
        let response = app
            .clone()
            .oneshot(request(
                "GET",
                &format!("/api/v1/libraries/{library_id}/operations/op-restart"),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_json(response).await["data"]["state"], "frozen");

        let response = app
            .clone()
            .oneshot(json_request(
                "PATCH",
                &format!("/api/v1/libraries/{library_id}"),
                serde_json::json!({ "name": "Renamed" }),
            ))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::CONFLICT,
            "the old config-worker publish is refused by persisted state alone"
        );
        let body = body_json(response).await;
        assert_eq!(body["error"]["code"], "library.reindexing");
        assert_eq!(body["error"]["operation_id"], "op-restart");
    }

    /// A resumed success releases the freeze and finishes the migration it had started.
    fn assert_resumed_success_releases_the_freeze(
        state: &ApiState,
        temp: &tempfile::TempDir,
        seeded: &Seeded,
    ) {
        let handle = state.store();
        let store = handle.as_ref();
        assert_eq!(
            store.library_lifecycle_state(&seeded.library_id).unwrap(),
            "ready",
            "a succeeded reconfiguration must release the freeze"
        );
        let target = new_root(temp);
        let page = store
            .library_file_page(
                seeded.library_id.parse().unwrap(),
                seeded.media_id,
                None,
                10,
            )
            .unwrap();
        assert_eq!(
            page.files[0].root_id,
            root_id_of(store, &seeded.library_id, &target),
            "resumed recovery must finish the migration"
        );
    }

    /// The freeze is committed state, not process memory: a restarted process (new Store
    /// connection, empty in-memory work registry) still reports the operation as `frozen`,
    /// still refuses the old config-worker publish with `409 library.reindexing`, and startup
    /// recovery can still drive it to `succeeded`, after which writes are accepted again.
    #[tokio::test]
    async fn freeze_barrier_survives_a_process_restart() {
        let temp = tempfile::tempdir().unwrap();
        let seeded = freeze_a_library_then_exit(&temp);

        let restarted = stage(&temp);
        let frozen = restarted_frozen_facts(&restarted, &seeded.library_id);
        assert_eq!(frozen.state, "frozen");
        assert_eq!(frozen.kind, "roots");

        let app = router(restarted.clone());
        assert_persisted_barrier_refuses_config_write(&app, &seeded.library_id).await;

        api::storage_operations::resume_library_reconfigurations(&restarted).unwrap();
        let status = poll_operation(&app, &seeded.library_id, "op-restart").await;
        assert_eq!(status["data"]["state"], "succeeded");
        assert_resumed_success_releases_the_freeze(&restarted, &temp, &seeded);

        let response = app
            .oneshot(json_request(
                "PATCH",
                &format!("/api/v1/libraries/{}", seeded.library_id),
                serde_json::json!({ "name": "Renamed" }),
            ))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "after success the Library accepts config writes again"
        );
        assert_eq!(body_json(response).await["data"]["name"], "Renamed");
    }
}

mod drain {
    //! Task 13 Step 3, second item: the `lease` drain.
    //!
    //! `begin` freezes the Library in the Store, but a worker that already holds a lease
    //! must not be swept into the reconfiguration window: `block` cancels it and the driver
    //! waits for the registry to go idle before the first batch.

    use std::time::Duration;

    use super::*;

    async fn operation_state(app: &axum::Router, library_id: &str, operation_id: &str) -> String {
        let path = format!("/api/v1/libraries/{library_id}/operations/{operation_id}");
        let response = app.clone().oneshot(request("GET", &path)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        body_json(response).await["data"]["state"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    /// A fresh process has no work at all, and the flag tracks a real lease both ways.
    #[tokio::test]
    async fn has_active_work_is_false_until_a_lease_is_taken() {
        let temp = tempfile::tempdir().unwrap();
        let state = stage(&temp);
        let seeded = seed_library(&state, &temp);

        assert!(
            !state.library_work().has_active_work(),
            "a fresh state must have no active Library work"
        );
        let lease = state.acquire_library_work(&seeded.library_id).unwrap();
        assert!(
            state.library_work().has_active_work(),
            "a held lease is active work"
        );
        drop(lease);
        assert!(
            !state.library_work().has_active_work(),
            "releasing the lease must drain the entry"
        );
    }

    /// The in-process case: a lease held when the `202` arrives is cancelled, and the
    /// batches wait for it, so no worker stays inside the reconfiguration window.
    #[tokio::test]
    async fn an_in_flight_lease_is_cancelled_and_drained_before_the_first_batch() {
        let temp = tempfile::tempdir().unwrap();
        let state = stage(&temp);
        let seeded = seed_library(&state, &temp);
        let target = new_root(&temp);
        let app = router(state.clone());

        let lease = state.acquire_library_work(&seeded.library_id).unwrap();
        assert!(!lease.control().is_cancelled(), "the lease starts healthy");
        let response = app
            .clone()
            .oneshot(json_request(
                "PATCH",
                &format!("/api/v1/libraries/{}", seeded.library_id),
                serde_json::json!({ "root_paths": [target.to_str().unwrap()] }),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let operation_id = body_json(response).await["data"]["operation_id"]
            .as_str()
            .unwrap()
            .to_string();

        assert!(
            lease.control().is_cancelled(),
            "an in-flight lease must be cancelled, never swept into the window"
        );
        assert!(
            lease.publish(|| Ok(())).is_err(),
            "a cancelled lease must refuse to publish into the frozen Library"
        );

        // The drain has teeth: while the lease is held the driver cannot finish a batch, so
        // the operation stays in its persisted `frozen` phase instead of racing the worker.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            operation_state(&app, &seeded.library_id, &operation_id).await,
            "frozen",
            "no batch may be applied before the Library work is drained"
        );
        let old_root_id = root_id_of(&state.store(), &seeded.library_id, &seeded.old_root);
        let conn = rusqlite::Connection::open(temp.path().join("data").join("library.db")).unwrap();
        let owner: String = conn
            .query_row(
                "SELECT root_id FROM library_files WHERE file_id=?1",
                rusqlite::params![seeded.file_id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            owner, old_root_id,
            "the file must not move while the lease still holds the Library"
        );

        drop(lease);
        let done = tokio::time::timeout(Duration::from_secs(10), async {
            let done = poll_operation(&app, &seeded.library_id, &operation_id).await;
            // The durable success is visible before the async driver releases its
            // registry entry. Observe that release within the same deadline.
            while state.library_work().has_active_work() {
                tokio::task::yield_now().await;
            }
            done
        })
        .await
        .expect("operation success and registry release must complete");
        assert_eq!(done["data"]["state"], "succeeded");
        assert!(
            !state.library_work().has_active_work(),
            "the drained Library is idle again"
        );
    }

    #[tokio::test]
    async fn driver_releases_claims_when_fs_work_closes() {
        let temp = tempfile::tempdir().unwrap();
        let state = stage(&temp);
        let seeded = seed_library(&state, &temp);
        let target = new_root(&temp);

        let lease = state.acquire_library_work(&seeded.library_id).unwrap();
        let started = api::storage_operations::begin_library_reconfiguration(
            &state,
            &seeded.library_id,
            api::storage_operations::ReconfigurationRequest {
                root_paths: Some(vec![target.to_string_lossy().into_owned()]),
                display_locale: None,
            },
        )
        .unwrap();
        let operation_id = started["operation_id"].as_str().unwrap().to_string();
        drop(lease);

        let app = router(state.clone());
        let done = poll_operation(&app, &seeded.library_id, &operation_id).await;
        assert_eq!(done["data"]["state"], "succeeded");
        state.fs_work.close();

        tokio::time::timeout(Duration::from_secs(2), async {
            while state.library_work().has_active_work() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("driver must exit and release library_work even if fs_work is closed");
        assert!(!state.library_work().has_active_work());
    }
}

mod removal_barrier {
    //! Task 13 Step 3, first item: `begin` must not freeze a Library a removal already owns.
    //!
    //! The HTTP surface refuses such a PATCH before any operation exists, so the user-visible
    //! consequence is a `400 library.protected` and an unchanged revision — no second owner.

    use super::*;

    #[tokio::test]
    async fn patch_is_refused_while_a_removal_owns_the_library() {
        let temp = tempfile::tempdir().unwrap();
        let state = stage(&temp);
        let seeded = seed_library(&state, &temp);
        let revision_before = {
            let store = state.store();
            let store = store.as_ref();
            // A removal needs a second Library of the same kind to exist first.
            store
                .create_library(MediaKind::Movie, "Second", &["/s/t"], "everyone", true, &[])
                .unwrap();
            let removal = store.begin_library_removal(&seeded.library_id).unwrap();
            assert_eq!(removal.state, "frozen");
            assert_eq!(
                store.library_lifecycle_state(&seeded.library_id).unwrap(),
                "ready",
                "a removal freezes its own ledger, not the Library lifecycle"
            );
            store.library_config_revision(&seeded.library_id).unwrap()
        };

        let app = router(state.clone());
        let target = new_root(&temp);
        let response = app
            .oneshot(json_request(
                "PATCH",
                &format!("/api/v1/libraries/{}", seeded.library_id),
                serde_json::json!({ "root_paths": [target.to_str().unwrap()] }),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = body_json(response).await;
        assert_eq!(body["error"]["code"], "library.protected", "{body}");

        let store = state.store();
        let store = store.as_ref();
        assert!(
            store.unfinished_library_operations().unwrap().is_empty(),
            "the refusal must not leave a resumable reconfiguration behind"
        );
        assert_eq!(
            store.library_config_revision(&seeded.library_id).unwrap(),
            revision_before,
            "the refusal must not consume a revision"
        );
        assert_eq!(
            store.library_lifecycle_state(&seeded.library_id).unwrap(),
            "ready"
        );
    }
}
