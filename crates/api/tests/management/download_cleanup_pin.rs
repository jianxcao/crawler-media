//! Pin regressions: freeze the planned client/hash, and fail closed when a
//! requested reference cannot be proven distinct from a shared task.
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use api::{ApiState, DownloaderEnv, DynamicDownloader, Store, router};
use axum::http::StatusCode;
use domain::{DownloaderId, SubscribeId, Torrent};
use downloader::{Downloader, DownloaderError};
use indexer::RegistrySnapshot;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::common::*;

#[derive(Default)]
struct PartialIdentityDownloads {
    live: Mutex<HashMap<String, Result<String, String>>>,
    deleted: Mutex<Vec<String>>,
}

impl Downloader for PartialIdentityDownloads {
    fn submit_verified(
        &self,
        payload: &downloader::SubmitPayload,
        _options: &downloader::SubmitOptions,
    ) -> Result<downloader::ClientSubmitResult, DownloaderError> {
        Ok(downloader::ClientSubmitResult::Added {
            already_owned: false,
            info_hash: payload.info_hash().to_string(),
            receipt: None,
        })
    }

    fn completed_files(&self, _: &Torrent) -> Result<Vec<std::path::PathBuf>, DownloaderError> {
        Ok(Vec::new())
    }

    fn owned_identity(&self, torrent: &Torrent) -> Result<Option<String>, DownloaderError> {
        match self.live.lock().get(&torrent.enclosure).cloned() {
            Some(Ok(hash)) => Ok(Some(hash)),
            Some(Err(reason)) => Err(DownloaderError::Message(reason)),
            None => Ok(None),
        }
    }

    fn remove_owned(&self, torrent: &Torrent, _: bool) -> Result<(), DownloaderError> {
        self.deleted.lock().push(torrent.enclosure.clone());
        Ok(())
    }

    fn delete_task(&self, info_hash: &str, _: bool) -> Result<(), DownloaderError> {
        self.deleted.lock().push(info_hash.to_string());
        Ok(())
    }
}

fn pending(enclosure: &str) -> api::store::PendingDownload {
    api::store::PendingDownload {
        torrent: Torrent {
            site_id: domain::SiteId::new(),
            title: "The.Matrix.1999.1080p".into(),
            enclosure: enclosure.into(),
            size_bytes: Some(100),
            seeders: None,
            free: false,
            free_2x: false,
            free_until: None,
            hr: Some(false),
            imdb_id: None,
            id: None,
            leechers: None,
            snatched: None,
            upload_time: None,
            detail_url: None,
            category: None,
            poster_url: None,
        },
        release_override: None,
        downloader_id: None,
        submitted_at: Some(1),
    }
}

async fn delete_response(app: &axum::Router, id: SubscribeId) -> axum::response::Response {
    app.clone()
        .oneshot(request(
            "DELETE",
            &format!("/api/v1/subscriptions/{id}?delete_torrents=true"),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap()
}

fn subscribe_id(value: &Value) -> SubscribeId {
    value["id"].as_str().unwrap().parse().unwrap()
}

fn qbit_row(
    id: DownloaderId,
    name: &str,
    url: String,
    is_default: bool,
) -> api::store::DownloaderRow {
    api::store::DownloaderRow {
        id,
        name: name.into(),
        kind: "qbittorrent".into(),
        url,
        username: Some("u".into()),
        password: Some("p".into()),
        api_key: None,
        category: None,
        path_maps: Vec::new(),
        is_default,
        enabled: true,
    }
}

fn qbit_info(hash: &str, tags: &[&str]) -> String {
    json!([{
        "hash": hash,
        "name": "The.Matrix.1999.1080p",
        "size": 100,
        "progress": 1,
        "save_path": "/downloads",
        "tags": tags.join(","),
    }])
    .to_string()
}

fn qbit_fixture(
    info_body: String,
    on_info: impl Fn() + Send + 'static,
) -> (
    String,
    Arc<Mutex<Vec<String>>>,
    crate::lifecycle::FakeServer,
) {
    let deletes = Arc::new(Mutex::new(Vec::new()));
    let recorded = deletes.clone();
    let on_info = Mutex::new(on_info);
    let server = crate::lifecycle::FakeServer::start(move |request, stream| {
        let request = &request.raw;
        if request.contains("torrents/info") {
            (on_info.lock())();
        }
        if request.contains("torrents/delete") {
            recorded.lock().push(request.clone());
        }
        let login = request.contains("auth/login");
        let body = if !login && request.contains("torrents/info") {
            info_body.clone()
        } else {
            "Ok.".into()
        };
        let extra = if login {
            "Set-Cookie: SID=fixture\r\n"
        } else {
            ""
        };
        crate::lifecycle::respond(stream, "200 OK", extra, body.as_bytes());
    });
    (server.url(), deletes, server)
}

#[tokio::test]
async fn failed_requested_reference_must_not_exclude_surviving_identity() {
    let tmp = tempfile::tempdir().unwrap();
    let downloads = Arc::new(PartialIdentityDownloads::default());
    downloads.live.lock().insert(
        "https://pt.example/failed".into(),
        Err("identity lookup failed".into()),
    );
    downloads
        .live
        .lock()
        .insert("https://pt.example/proven".into(), Ok("shared-task".into()));
    let app = router(state(
        tmp.path(),
        Arc::new(Fixtures {
            requests: Mutex::new(Vec::new()),
            bodies: HashMap::new(),
        }),
        downloads.clone(),
    ));
    let store = Store::open(tmp.path().join("data")).unwrap();
    let subscribe = subscribe_id(&create_subscribe(&app, "search").await);
    store
        .record_pending_submission(subscribe, 80, &pending("https://pt.example/failed"))
        .unwrap();
    store
        .record_pending_submission(subscribe, 80, &pending("https://pt.example/proven"))
        .unwrap();
    let response = delete_response(&app, subscribe).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(
        downloads.deleted.lock().is_empty(),
        "a failed requested reference must fail closed and protect the shared task"
    );
    assert_eq!(store.load_pending(subscribe).unwrap().len(), 2);
}

#[tokio::test]
async fn unknown_requested_http_reference_must_still_protect() {
    let tmp = tempfile::tempdir().unwrap();
    let downloads = Arc::new(PartialIdentityDownloads::default());
    downloads
        .live
        .lock()
        .insert("https://pt.example/proven".into(), Ok("shared-task".into()));
    let app = router(state(
        tmp.path(),
        Arc::new(Fixtures {
            requests: Mutex::new(Vec::new()),
            bodies: HashMap::new(),
        }),
        downloads.clone(),
    ));
    let store = Store::open(tmp.path().join("data")).unwrap();
    let subscribe = subscribe_id(&create_subscribe(&app, "search").await);
    for enclosure in ["https://pt.example/unknown", "https://pt.example/proven"] {
        store
            .record_pending_submission(subscribe, 80, &pending(enclosure))
            .unwrap();
    }
    let response = delete_response(&app, subscribe).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(
        downloads.deleted.lock().is_empty(),
        "an unknown HTTP reference must fail closed and protect the shared task"
    );
    assert_eq!(store.load_pending(subscribe).unwrap().len(), 2);
}

struct SwitchFixture {
    store: Arc<Store>,
    app: axum::Router,
    deletes_a: Arc<Mutex<Vec<String>>>,
    deletes_b: Arc<Mutex<Vec<String>>>,
    hash_a: &'static str,
    _servers: [crate::lifecycle::FakeServer; 2],
}

fn switch_fixture(tmp: &tempfile::TempDir) -> SwitchFixture {
    let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
    let id_a = DownloaderId::new();
    let id_b = DownloaderId::new();
    let hash_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let info_hits = Arc::new(AtomicUsize::new(0));
    let switch_store = store.clone();
    let (url_a, deletes_a, server_a) = qbit_fixture(
        qbit_info(
            hash_a,
            &[
                downloader::TASK_TAG,
                &downloader::ownership_tag("https://pt.example/a"),
                &downloader::ownership_tag("https://pt.example/b"),
            ],
        ),
        {
            let info_hits = info_hits.clone();
            move || {
                if info_hits.fetch_add(1, Ordering::SeqCst) == 1 {
                    switch_store.as_ref().set_default_downloader(id_b).unwrap();
                }
            }
        },
    );
    let (url_b, deletes_b, server_b) = qbit_fixture(
        qbit_info(
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            &[
                downloader::TASK_TAG,
                &downloader::ownership_tag("https://pt.example/a"),
            ],
        ),
        || {},
    );
    store
        .as_ref()
        .insert_downloader(&qbit_row(id_a, "a", url_a, true))
        .unwrap();
    store
        .as_ref()
        .insert_downloader(&qbit_row(id_b, "b", url_b, false))
        .unwrap();
    let app = router(
        ApiState::new_arc(
            store.clone(),
            "management-secret".into(),
            RegistrySnapshot::builtin().unwrap(),
            Arc::new(Fixtures {
                requests: Mutex::new(Vec::new()),
                bodies: HashMap::new(),
            }),
            Arc::new(DynamicDownloader::new(
                store.clone(),
                DownloaderEnv::default(),
                tmp.path(),
            )),
        )
        .unwrap(),
    );
    SwitchFixture {
        store,
        app,
        deletes_a,
        deletes_b,
        hash_a,
        _servers: [server_a, server_b],
    }
}

#[tokio::test]
async fn cleanup_keeps_planned_client_after_default_downloader_switch() {
    let tmp = tempfile::tempdir().unwrap();
    let fixture = switch_fixture(&tmp);
    let subscribe = subscribe_id(&create_subscribe(&fixture.app, "search").await);
    for enclosure in ["https://pt.example/a", "https://pt.example/b"] {
        fixture
            .store
            .as_ref()
            .record_pending_submission(subscribe, 80, &pending(enclosure))
            .unwrap();
    }
    let response = delete_response(&fixture.app, subscribe).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        fixture.deletes_b.lock().len(),
        0,
        "cleanup must not delete on the downloader selected after planning"
    );
    assert_eq!(
        fixture.deletes_a.lock().len(),
        1,
        "planned client must receive the delete"
    );
    let first_delete = fixture.deletes_a.lock()[0].clone();
    assert!(
        first_delete.contains(fixture.hash_a),
        "delete must use the hash proven at plan time: {first_delete}"
    );
    assert!(
        fixture
            .store
            .as_ref()
            .load_pending(subscribe)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn switched_default_must_not_skip_surviving_explicit_old_route() {
    let tmp = tempfile::tempdir().unwrap();
    let fixture = switch_fixture(&tmp);
    let subscribe = subscribe_id(&create_subscribe(&fixture.app, "search").await);
    let mut survivor = fixture
        .store
        .as_ref()
        .get_subscribe(subscribe)
        .unwrap()
        .unwrap();
    survivor.id = SubscribeId::new();
    fixture.store.as_ref().insert_subscribe(&survivor).unwrap();
    let old_id = fixture
        .store
        .as_ref()
        .default_downloader()
        .unwrap()
        .unwrap()
        .id;
    for enclosure in ["https://pt.example/a", "https://pt.example/b"] {
        fixture
            .store
            .as_ref()
            .record_pending_submission(subscribe, 80, &pending(enclosure))
            .unwrap();
    }
    let mut shared = pending("https://pt.example/a");
    shared.downloader_id = Some(old_id);
    fixture
        .store
        .as_ref()
        .record_pending_submission(survivor.id, 80, &shared)
        .unwrap();
    let response = delete_response(&fixture.app, subscribe).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        fixture.deletes_a.lock().is_empty(),
        "task on frozen old route still has a surviving reference"
    );
    assert!(fixture.deletes_b.lock().is_empty());
    assert_eq!(
        fixture
            .store
            .as_ref()
            .load_pending(survivor.id)
            .unwrap()
            .len(),
        1
    );
}
