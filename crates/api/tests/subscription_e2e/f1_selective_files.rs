//! F-1: with `subscribe.selective_files` on, a range pack chosen only to fill
//! a gap downloads just the missing episodes (qB filePrio 0 / Transmission
//! files-unwanted); the wanted files completing finishes the pending row.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use domain::{SubscribeId, Torrent};
use downloader::{
    ClientSubmitResult, ClientTaskQuery, Downloader, DownloaderError, MemoryDownloader,
    SubmitOptions, SubmitPayload,
};
use parking_lot::Mutex;
use tokio::sync::oneshot;
use tower::ServiceExt;

use serde_json::json;

use super::fake_catalog::tv_subscribe;
use super::harness::*;
use super::mock_transmission::{MockTransmission, ReplaceTask};

const E01: &str = "The.Long.Watch.S01E01.1080p.WEB-DL.x264-GRP";
const PACK: &str = "The.Long.Watch.S01E01-E03.1080p.WEB-DL.x264-PACK";

fn pack_files() -> Vec<String> {
    (1..=3)
        .map(|e| format!("{PACK}/The.Long.Watch.S01E0{e}.1080p.mkv"))
        .chain([format!("{PACK}/{PACK}.nfo")])
        .collect()
}

fn enable(h: &Harness, on: bool) {
    h.state
        .store()
        .put_setting(
            api::settings_keys::SUBSCRIBE_SELECTIVE_FILES,
            if on { "true" } else { "false" },
        )
        .unwrap();
}

fn window() -> serde_json::Value {
    json!({ "kind": "tv", "season": 1, "episode_from": 1, "episode_to": 3 })
}

fn videos(h: &Harness, needle: &str) -> usize {
    h.library_files()
        .into_iter()
        .filter(|p| super::is_video(p) && p.to_string_lossy().contains(needle))
        .count()
}

async fn qbit_run(on: bool) -> (Harness, Vec<String>) {
    let h = Harness::new();
    enable(&h, on);
    h.create_site().await;
    let id = tv_subscribe(&h, window(), json!({})).await;
    let video = probed_video(1080, "h264", false);
    h.set_search_rows(&[(E01, 1)]);
    h.scheduled_search(id).await.unwrap();
    h.qb.complete(0, E01, &[(&format!("{E01}.mkv"), &video)]);
    h.transfer(id).await.unwrap();

    *h.qb.next_files.lock() = pack_files()
        .into_iter()
        .map(|f| format!("{PACK}/{f}"))
        .collect();
    h.set_search_rows(&[(PACK, 2)]);
    h.scheduled_search(id).await.unwrap();
    assert_eq!(h.qb.add_count(), 2, "pack submitted");
    let prios = h.qb.file_prios.lock().clone();
    // The client only finishes what it was asked for.
    h.qb.complete(
        1,
        PACK,
        &[
            (&format!("{PACK}/The.Long.Watch.S01E02.1080p.mkv"), &video),
            (&format!("{PACK}/The.Long.Watch.S01E03.1080p.mkv"), &video),
        ],
    );
    {
        let mut tasks = h.qb.tasks.lock();
        tasks[1].files.insert(
            0,
            (
                format!("{PACK}/{PACK}/The.Long.Watch.S01E01.1080p.mkv"),
                0.0,
            ),
        );
        if on {
            // qB never reaches 100% overall when a file is skipped.
            tasks[1].progress = 0.7;
        }
    }
    h.transfer(id).await.unwrap();
    assert_eq!(videos(&h, "E01"), 1);
    assert_eq!(videos(&h, "E02"), 1);
    assert_eq!(videos(&h, "E03"), 1);
    assert_eq!(h.pending_state(id, "active"), 0, "pack finished");
    (h, prios)
}

#[tokio::test]
async fn qbit_pack_downloads_only_missing_episodes() {
    let (_h, prios) = qbit_run(true).await;
    assert_eq!(prios.len(), 1, "one filePrio call: {prios:?}");
    assert!(prios[0].contains("priority=0"), "{}", prios[0]);
    assert!(
        prios[0].contains("id=0") && !prios[0].contains("id=0%7C") && !prios[0].contains("id=0|"),
        "only E01 (index 0) skipped: {}",
        prios[0]
    );
}

#[tokio::test]
async fn qbit_selective_off_keeps_whole_pack() {
    let (_h, prios) = qbit_run(false).await;
    assert!(prios.is_empty(), "no filePrio when disabled");
}

async fn transmission_run(on: bool) -> Vec<bool> {
    let dir = tempfile::tempdir().unwrap();
    let mt = MockTransmission::start(&dir.path().join("tr"), 17);
    let client: Arc<dyn downloader::Downloader> =
        Arc::new(downloader::TransmissionDownloader::connect(mt.config()).unwrap());
    let h = Harness::with_downloader(client);
    enable(&h, on);
    h.create_site().await;
    let id = tv_subscribe(&h, window(), json!({})).await;
    let video = probed_video(1080, "h264", false);
    h.set_search_rows(&[(E01, 1)]);
    h.scheduled_search(id).await.unwrap();
    mt.complete(0, E01, &[(&format!("{E01}.mkv"), &video)]);
    h.transfer(id).await.unwrap();

    *mt.next_files.lock() = pack_files();
    h.set_search_rows(&[(PACK, 2)]);
    h.scheduled_search(id).await.unwrap();
    assert_eq!(mt.tasks.lock().len(), 2, "pack submitted");
    let wanted = mt.tasks.lock()[1].files.iter().map(|f| f.3).collect();
    mt.complete(
        1,
        PACK,
        &[
            ("The.Long.Watch.S01E02.1080p.mkv", &video),
            ("The.Long.Watch.S01E03.1080p.mkv", &video),
        ],
    );
    mt.tasks.lock()[1].files.push((
        format!("{PACK}/The.Long.Watch.S01E01.1080p.mkv"),
        10,
        0,
        false,
    ));
    h.transfer(id).await.unwrap();
    assert_eq!(videos(&h, "E02"), 1);
    assert_eq!(videos(&h, "E03"), 1);
    assert_eq!(h.pending_state(id, "active"), 0, "pack finished");
    wanted
}

#[tokio::test]
async fn transmission_pack_downloads_only_missing_episodes() {
    assert_eq!(&transmission_run(true).await[..3], &[false, true, true]);
}

#[tokio::test]
async fn transmission_selective_off_keeps_whole_pack() {
    assert_eq!(transmission_run(false).await, [true; 4]);
}

/// F-1 follow-up: a magnet/HTTP task whose file list is not known at submit
/// time is filtered later by the Transfer-time reconcile, exactly once.
#[tokio::test]
async fn qbit_filters_files_once_metadata_arrives() {
    let h = Harness::new();
    enable(&h, true);
    h.create_site().await;
    let id = tv_subscribe(&h, window(), json!({})).await;
    let video = probed_video(1080, "h264", false);
    h.set_search_rows(&[(E01, 1)]);
    h.scheduled_search(id).await.unwrap();
    h.qb.complete(0, E01, &[(&format!("{E01}.mkv"), &video)]);
    h.transfer(id).await.unwrap();

    h.set_search_rows(&[(PACK, 2)]);
    h.scheduled_search(id).await.unwrap(); // no metadata yet
    assert!(h.qb.file_prios.lock().is_empty());
    h.qb.tasks.lock()[1].files = pack_files().into_iter().map(|f| (f, 0.0)).collect();
    h.transfer(id).await.unwrap();
    h.transfer(id).await.unwrap();
    let prios = h.qb.file_prios.lock().clone();
    assert_eq!(prios.len(), 1, "filtered once after metadata: {prios:?}");
    assert!(prios[0].contains("id=0&"), "{}", prios[0]);
}

#[test]
fn qbit_missing_selection_task_remains_deferred() {
    let server = crate::lifecycle::FakeServer::start(|request, stream| {
        let (status, body, extra) = if request.raw.starts_with("POST /api/v2/auth/login") {
            ("200 OK", "Ok.", "Set-Cookie: SID=test-sid; HttpOnly\r\n")
        } else if request.raw.starts_with("GET /api/v2/torrents/info?hashes=") {
            ("200 OK", "[]", "")
        } else {
            ("404 Not Found", "task not found", "")
        };
        crate::lifecycle::respond(stream, status, extra, body.as_bytes());
    });
    let client = downloader::QbitDownloader::connect(downloader::QbitConfig {
        url: server.url().to_string(),
        username: "admin".into(),
        password: "pass".into(),
        api_key: None,
        category: None,
        path_maps: Vec::new(),
    })
    .unwrap();
    assert_eq!(
        client
            .select_files(
                &downloader::SelectionTarget {
                    hash: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    session_id: None,
                    task_instance_id: None,
                    ownership_tag: None,
                },
                &|_| false,
                &|| true
            )
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn deferred_pack_does_not_follow_reconfigured_downloader() {
    let mut h = Harness::new();
    enable(&h, true);
    super::subscribe_pending::mock_site(&h).await;
    let id = tv_subscribe(&h, window(), json!({})).await;
    h.set_search_rows(&[(E01, 1)]);
    h.scheduled_search(id).await.unwrap();
    h.set_search_rows(&[(PACK, 2)]);
    h.scheduled_search(id).await.unwrap();
    let enc = h.enclosure(2);
    assert!(
        h.state
            .store()
            .load_pending_selective(id)
            .unwrap()
            .contains_key(&enc)
    );
    let mut pack_task = h.qb.tasks.lock()[1].clone();
    pack_task.files = pack_files().into_iter().map(|f| (f, 0.0)).collect();
    let replacement = super::mock_qbit::MockQbit::start(&h.tmp.path().join("new-daemon"));
    replacement.inject(pack_task);
    h.restart(Arc::new(
        downloader::QbitDownloader::connect(replacement.config()).unwrap(),
    ));

    h.transfer(id).await.unwrap();
    assert!(
        replacement.skipped.lock().is_empty(),
        "the same hash on another endpoint is a different task"
    );
    assert!(
        h.state
            .store()
            .load_pending_selective(id)
            .unwrap()
            .contains_key(&enc)
    );
}

struct GatedSelection {
    inner: MemoryDownloader,
    waiting: Mutex<Option<oneshot::Sender<mpsc::Sender<()>>>>,
    skipped_files: Mutex<Vec<String>>,
    defer_first: AtomicBool,
    metadata_ready_on_resume: bool,
}

impl Downloader for GatedSelection {
    fn submit_verified(
        &self,
        payload: &SubmitPayload,
        options: &SubmitOptions,
    ) -> Result<ClientSubmitResult, DownloaderError> {
        self.inner.submit_verified(payload, options)
    }

    fn query_task_status(
        &self,
        hash: &str,
        owner: &str,
    ) -> Result<ClientTaskQuery, DownloaderError> {
        self.inner.query_task_status(hash, owner)
    }

    fn completed_files(&self, _: &Torrent) -> Result<Vec<PathBuf>, DownloaderError> {
        Ok(Vec::new())
    }

    fn select_files(
        &self,
        _: &downloader::SelectionTarget<'_>,
        keep: &dyn Fn(&str) -> bool,
        still_current: &dyn Fn() -> bool,
    ) -> Result<Option<usize>, DownloaderError> {
        if self.defer_first.swap(false, Ordering::SeqCst) {
            return Ok(None);
        }
        let waiting = self.waiting.lock().take();
        if let Some(waiting) = waiting {
            let (resume, wait) = mpsc::channel();
            waiting.send(resume).unwrap();
            wait.recv_timeout(Duration::from_secs(10)).unwrap();
            if !self.metadata_ready_on_resume {
                return Ok(None);
            }
        }
        let skipped: Vec<_> = pack_files()
            .into_iter()
            .filter(|file| !keep(file))
            .collect();
        if !still_current() {
            return Ok(None);
        }
        let count = skipped.len();
        self.skipped_files.lock().extend(skipped);
        Ok(Some(count))
    }
}

fn owner_at(h: &Harness, id: SubscribeId, enc: &str) -> String {
    h.state
        .store()
        .pending_operation_owners(id, "active")
        .unwrap()[enc]
        .clone()
}

async fn force_replacement(h: &Harness, id: SubscribeId, enc: &str) {
    let response = h
        .app
        .clone()
        .oneshot(super::common::request(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            json!({
                "title": PACK,
                "download_url": enc,
                "subscribe_id": id.to_string(),
                "force": true
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        axum::http::StatusCode::OK,
        "{:?}",
        super::common::json_body(response).await,
    );
}

#[tokio::test]
async fn delayed_pack_selection_does_not_follow_a_forced_replacement() {
    check_late_selection(false).await;
}

#[tokio::test]
async fn late_metadata_on_retry_does_not_change_replacement_priorities() {
    check_late_selection(true).await;
}

async fn check_late_selection(retrying: bool) {
    let stage = tempfile::tempdir().unwrap();
    let (waiting, entered) = oneshot::channel();
    let dl = Arc::new(GatedSelection {
        inner: MemoryDownloader::new(stage.path()),
        waiting: Mutex::new(Some(waiting)),
        skipped_files: Mutex::new(Vec::new()),
        defer_first: AtomicBool::new(retrying),
        metadata_ready_on_resume: retrying,
    });
    let h = Harness::with_downloader(dl.clone());
    enable(&h, true);
    super::subscribe_pending::mock_site(&h).await;
    let id = tv_subscribe(&h, window(), json!({})).await;
    h.set_search_rows(&[(E01, 1)]);
    h.scheduled_search(id).await.unwrap();
    // The pack fills E02/03 while E01 is in flight. Its metadata lookup
    // finishes after a manual whole-pack delivery owns the same enclosure.
    h.set_search_rows(&[(PACK, 2)]);
    let enc = h.enclosure(2);
    if retrying {
        h.scheduled_search(id).await.unwrap();
        assert!(
            h.state
                .store()
                .load_pending_selective(id)
                .unwrap()
                .contains_key(&enc)
        );
    }
    let blocked_round = async {
        if retrying {
            h.transfer(id).await
        } else {
            h.scheduled_search(id).await
        }
    };
    let (round, ()) = tokio::join!(blocked_round, async {
        let resume = tokio::time::timeout(Duration::from_secs(5), entered)
            .await
            .expect("pack selection never reached the Downloader")
            .unwrap();
        let old_owner = owner_at(&h, id, &enc);
        let old_hash = h.state.store().load_pending_info_hashes(id).unwrap()[&enc].clone();
        force_replacement(&h, id, &enc).await;
        assert_ne!(owner_at(&h, id, &enc), old_owner);
        assert_eq!(
            h.state.store().load_pending_info_hashes(id).unwrap()[&enc],
            old_hash
        );
        resume.send(()).unwrap();
    });
    round.unwrap();
    let deferred = h.state.store().load_pending_selective(id).unwrap();
    h.transfer(id).await.unwrap(); // The Downloader now has a file list.
    assert!(
        dl.skipped_files.lock().is_empty(),
        "a stale selection must not change the replacement's file priorities"
    );
    assert!(!deferred.contains_key(&enc));
}

async fn transmission_replaced_instance(replace: ReplaceTask, deferred: bool) {
    let dir = tempfile::tempdir().unwrap();
    let mt = MockTransmission::start(&dir.path().join("tr"), 17);
    let client = Arc::new(downloader::TransmissionDownloader::connect(mt.config()).unwrap());
    let h = Harness::with_downloader(client);
    enable(&h, true);
    super::subscribe_pending::mock_site(&h).await;
    let id = tv_subscribe(&h, window(), json!({})).await;
    let video = probed_video(1080, "h264", false);
    h.set_search_rows(&[(E01, 1)]);
    h.scheduled_search(id).await.unwrap();
    mt.complete(0, E01, &[(&format!("{E01}.mkv"), &video)]);
    h.transfer(id).await.unwrap();

    if !deferred {
        *mt.next_files.lock() = pack_files();
        *mt.replace_after_selection_get.lock() = Some(replace);
    }
    h.set_search_rows(&[(PACK, 2)]);
    h.scheduled_search(id).await.unwrap();
    if deferred {
        mt.tasks.lock()[1].files = pack_files()
            .into_iter()
            .map(|name| (name, 1, 0, true))
            .collect();
        *mt.replace_after_selection_get.lock() = Some(replace);
        h.transfer(id).await.unwrap();
    }
    assert!(
        mt.replace_after_selection_get.lock().is_none(),
        "fixture must replace at the metadata boundary"
    );
    assert!(
        mt.tasks.lock()[1].files.iter().all(|f| f.3),
        "the replacement task must keep all files wanted"
    );
    h.transfer(id).await.unwrap();
    assert!(
        mt.tasks.lock()[1].files.iter().all(|f| f.3),
        "retry must not adopt the same-hash replacement"
    );
}

#[tokio::test]
async fn round29_transmission_instance_same_hash_different_id() {
    transmission_replaced_instance(ReplaceTask::NewId, false).await;
}

#[tokio::test]
async fn round29_transmission_instance_reused_id_in_different_session() {
    transmission_replaced_instance(ReplaceTask::RestartSameId, true).await;
}
