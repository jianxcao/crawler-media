//! Subscribe submissions must be recoverable before the remainder of the
//! selected batch returns, both in a scheduled search and in Run now.

use std::sync::{Arc, mpsc};
use std::time::Duration;

use domain::SubscribeId;
use downloader::{
    ClientSubmitResult, ClientTaskQuery, Downloader, DownloaderError, SubmitOptions, SubmitPayload,
};
use parking_lot::Mutex;
use serde_json::json;
use store::{DownloadOperationRecord, DownloadOperationState, Store};
use tokio::sync::oneshot;

use super::fake_catalog::{FakeCatalog, date_in, tv_subscribe};
use super::harness::{Harness, TOKEN};

const E1: &str = "The.Long.Watch.S01E01.1080p.WEB-DL.x264-GRP";
const E2: &str = "The.Long.Watch.S01E02.1080p.WEB-DL.x264-GRP";

#[derive(Clone, Copy)]
enum FirstReply {
    Accepted,
    Lost { exists: bool },
    Broken,
}

struct BatchDownloader {
    first: FirstReply,
    files: Mutex<Vec<std::path::PathBuf>>,
    tasks: Mutex<Vec<(String, String)>>,
    second: Mutex<Option<oneshot::Sender<mpsc::Sender<()>>>>,
}

impl Downloader for BatchDownloader {
    fn submit_verified(
        &self,
        payload: &SubmitPayload,
        opts: &SubmitOptions,
    ) -> Result<ClientSubmitResult, DownloaderError> {
        let hash = payload.info_hash().to_owned();
        let first = {
            let mut tasks = self.tasks.lock();
            tasks.push((hash.clone(), opts.ownership_tag.clone()));
            tasks.len() == 1
        };
        if first {
            match self.first {
                FirstReply::Lost { .. } => {
                    return Ok(ClientSubmitResult::UnknownOutcome {
                        reason: "response lost".into(),
                        receipt: None,
                    });
                }
                FirstReply::Broken => {
                    return Ok(ClientSubmitResult::ExistingBroken { info_hash: hash });
                }
                FirstReply::Accepted => {}
            }
        } else {
            let gate = self.second.lock().take();
            if let Some(gate) = gate {
                let (resume, wait) = mpsc::channel();
                gate.send(resume).unwrap();
                wait.recv_timeout(Duration::from_secs(10)).unwrap();
            }
        }
        Ok(ClientSubmitResult::Added {
            info_hash: hash,
            already_owned: false,
            receipt: None,
        })
    }

    fn query_task_status(&self, hash: &str, tag: &str) -> Result<ClientTaskQuery, DownloaderError> {
        let tasks = self.tasks.lock();
        let Some((idx, (_, owner))) = tasks.iter().enumerate().rev().find(|(_, (h, _))| h == hash)
        else {
            return Ok(ClientTaskQuery::default());
        };
        if idx == 0 && matches!(self.first, FirstReply::Lost { exists: false }) {
            return Ok(ClientTaskQuery::default());
        }
        Ok(ClientTaskQuery {
            exists: true,
            owned_by_tag: owner == tag,
            info_hash: Some(hash.to_owned()),
            ..Default::default()
        })
    }

    fn completed_files(
        &self,
        torrent: &domain::Torrent,
    ) -> Result<Vec<std::path::PathBuf>, DownloaderError> {
        if torrent.title != E1 {
            return Ok(Vec::new());
        }
        Ok(self.files.lock().clone())
    }
}

pub(super) async fn mock_site(h: &Harness) {
    // TV searches issue two keywords. The shared fixture's 12/min pacing
    // would consume the entire rendezvous timeout before the first submit.
    let mut site = super::common::site_payload();
    site["url"] = json!(format!("{}/", h.qb.url));
    site["rate_limit_per_minute"] = json!(null);
    let req = super::common::request("POST", "/api/v1/sites", Some(TOKEN), site);
    let response = tower::ServiceExt::oneshot(h.app.clone(), req)
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::CREATED);
}

async fn two_episodes(h: &Harness) -> SubscribeId {
    mock_site(h).await;
    h.set_search_rows(&[(E1, 1), (E2, 2)]);
    let window = json!({ "kind": "tv", "season": 1, "episode_from": 1, "episode_to": 2 });
    tv_subscribe(h, window, json!({})).await
}

async fn batch(
    first: FirstReply,
) -> (
    Harness,
    SubscribeId,
    Arc<BatchDownloader>,
    oneshot::Receiver<mpsc::Sender<()>>,
) {
    let (second, entered) = oneshot::channel();
    let downloader = Arc::new(BatchDownloader {
        first,
        files: Mutex::new(Vec::new()),
        tasks: Mutex::new(Vec::new()),
        second: Mutex::new(Some(second)),
    });
    let h = Harness::with_downloader(downloader.clone());
    let id = two_episodes(&h).await;
    (h, id, downloader, entered)
}

async fn second_in_flight(entered: oneshot::Receiver<mpsc::Sender<()>>) -> mpsc::Sender<()> {
    tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .expect("second candidate did not reach the Downloader")
        .unwrap()
}

fn operation(store: &Store, enclosure: &str) -> DownloadOperationRecord {
    store
        .list_download_operations(&Default::default(), None, None)
        .unwrap()
        .items
        .into_iter()
        .find(|op| op.enclosure == enclosure)
        .unwrap()
}

fn check_confirmed(store: &Store, id: SubscribeId, enc: &str, title: &str, episode: u32) {
    let op = operation(store, enc);
    assert_eq!(op.state, DownloadOperationState::Submitted);
    let (score, pending) = store
        .load_pending(id)
        .unwrap()
        .into_iter()
        .find(|(_, p)| p.torrent.enclosure == enc)
        .expect("the accepted task must be tracked without waiting for the batch");
    assert_eq!(score, 100);
    assert_eq!(pending.torrent.title, title);
    assert_eq!(pending.downloader_id, op.downloader_id);
    assert!(pending.submitted_at.is_some_and(|ts| ts > 0));
    assert_eq!(pending.submitted_at, op.submitted_at);
    let hashes = store.load_pending_info_hashes(id).unwrap();
    assert_eq!(Some(&hashes[enc]), op.info_hash.as_ref());
    let history = store.load_wanted_history(id).unwrap();
    let grab = &history[&(Some(1), Some(episode))];
    assert_eq!(grab.grab_title.as_deref(), Some(title));
    assert_eq!(grab.grabbed_at, pending.submitted_at);
}

#[tokio::test]
async fn scheduled_mid_batch_restart_keeps_first_and_recovers_second() {
    let (h, id, dl, entered) = batch(FirstReply::Accepted).await;
    let snapshot = tempfile::tempdir_in("/tmp").unwrap();
    let (run, ()) = tokio::join!(h.scheduled_search(id), async {
        let resume = second_in_flight(entered).await;
        for path in h.state.store().db_paths() {
            let dest = snapshot.path().join(path.file_name().unwrap());
            rusqlite::Connection::open(path)
                .unwrap()
                .execute("VACUUM INTO ?1", [dest.to_str().unwrap()])
                .unwrap();
        }
        resume.send(()).unwrap();
    });
    run.unwrap();
    let store = Store::open(snapshot.path()).unwrap();
    let first = h.enclosure(1);
    let second = h.enclosure(2);
    check_confirmed(&store, id, &first, E1, 1);
    assert_eq!(
        operation(&store, &second).state,
        DownloadOperationState::Submitting
    );
    assert!(
        store
            .load_pending(id)
            .unwrap()
            .iter()
            .any(|(_, p)| p.torrent.enclosure == second && p.submitted_at.is_none())
    );
    let restarted = api::ApiState::new(
        store,
        TOKEN.into(),
        indexer::RegistrySnapshot::builtin().unwrap(),
        h.search.clone(),
        dl,
    )
    .unwrap();
    api::recover_plugin_startup_for_test(&restarted).unwrap();
    check_confirmed(&restarted.store(), id, &first, E1, 1);
    check_confirmed(&restarted.store(), id, &second, E2, 2);
    // Only the matching operation can release the row.
    let store = restarted.store();
    store
        .delete_pending_for_operation(id, &first, &operation(&store, &first).operation_id)
        .unwrap();
    assert_eq!(store.load_pending(id).unwrap().len(), 1);
}

#[tokio::test]
async fn scheduled_late_batch_cannot_downgrade_a_reconciled_unknown() {
    let (h, id, _, entered) = batch(FirstReply::Lost { exists: true }).await;
    let (run, ()) = tokio::join!(h.scheduled_search(id), async {
        let resume = second_in_flight(entered).await;
        assert_eq!(
            operation(&h.state.store(), &h.enclosure(1)).state,
            DownloadOperationState::Unknown
        );
        api::reconcile_plugin_pending_for_test(&h.state).unwrap();
        resume.send(()).unwrap();
    });
    run.unwrap();
    check_confirmed(&h.state.store(), id, &h.enclosure(1), E1, 1);
    check_confirmed(&h.state.store(), id, &h.enclosure(2), E2, 2);
}

#[tokio::test]
async fn run_now_late_batch_cannot_resurrect_an_absent_unknown() {
    let (h, id, _, entered) = batch(FirstReply::Lost { exists: false }).await;
    tokio::join!(h.run_subscribe(id), async {
        let resume = second_in_flight(entered).await;
        api::reconcile_plugin_pending_for_test(&h.state).unwrap();
        assert_eq!(
            operation(&h.state.store(), &h.enclosure(1)).state,
            DownloadOperationState::Failed
        );
        resume.send(()).unwrap();
    });
    assert_eq!(
        h.pending(id).len(),
        1,
        "failed first delivery must be retryable"
    );
    check_confirmed(&h.state.store(), id, &h.enclosure(2), E2, 2);
}

#[tokio::test]
async fn run_now_late_rejection_cannot_displace_a_newer_manual_delivery() {
    manual_during_batch(FirstReply::Broken).await;
}

#[tokio::test]
async fn run_now_stale_completed_candidate_cannot_import_a_replacement() {
    manual_during_batch(FirstReply::Accepted).await;
}

async fn manual_during_batch(reply: FirstReply) {
    let (h, id, dl, entered) = batch(reply).await;
    let enc = h.enclosure(1);
    let manual = "The.Long.Watch.S01E01.1080p.WEB-DL.x264-MANUAL";
    tokio::join!(h.run_subscribe(id), async {
        let resume = second_in_flight(entered).await;
        let old = operation(&h.state.store(), &enc);
        if matches!(reply, FirstReply::Accepted) {
            assert_eq!(old.state, DownloadOperationState::Submitted);
            let video = h.tmp.path().join(format!("{E1}.mkv"));
            std::fs::write(&video, super::harness::probed_video(1080, "h264", false)).unwrap();
            dl.files.lock().push(video);
        } else {
            assert_eq!(old.state, DownloadOperationState::Rejected);
        }
        let request = super::common::request(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            json!({ "title": manual, "download_url": enc, "subscribe_id": id.to_string(), "force": true }),
        );
        let response = tower::ServiceExt::oneshot(h.app.clone(), request)
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::OK,
            "{:?}",
            super::common::json_body(response).await
        );
        assert!(h.pending(id).iter().any(|(_, p)| p.torrent.title == manual));
        resume.send(()).unwrap();
    });
    let (_, pending) = h
        .pending(id)
        .into_iter()
        .find(|(_, p)| p.torrent.enclosure == enc)
        .expect("a failed source cannot reject the replacement task");
    assert_eq!(pending.torrent.title, manual);
    assert!(pending.submitted_at.is_some());
}

#[tokio::test]
async fn missing_unknown_cannot_delete_an_unbound_replacement_intent() {
    check_replacement_intent(false).await;
}

#[tokio::test]
async fn found_unknown_cannot_confirm_an_unbound_replacement_intent() {
    check_replacement_intent(true).await;
}

async fn check_replacement_intent(exists: bool) {
    let (h, id, _, entered) = batch(FirstReply::Lost { exists }).await;
    let enc = h.enclosure(1);
    let (run, ()) = tokio::join!(h.scheduled_search(id), async {
        let resume = second_in_flight(entered).await;
        let store = h.state.store();
        let (_, previous) = h
            .pending(id)
            .into_iter()
            .find(|(_, p)| p.torrent.enclosure == enc)
            .expect("unknown must own an unconfirmed slot before reconciliation");
        assert!(previous.submitted_at.is_none());
        store.delete_pending(id, &enc).unwrap();
        store
            .insert_unconfirmed_pending_if_absent(id, 212, &previous)
            .unwrap();
        api::reconcile_plugin_pending_for_test(&h.state).unwrap();
        assert_eq!(
            operation(&store, &enc).state,
            if exists {
                DownloadOperationState::Submitted
            } else {
                DownloadOperationState::Failed
            }
        );
        resume.send(()).unwrap();
    });
    run.unwrap();
    assert!(
        h.pending(id).iter().any(|(score, p)| *score == 212
            && p.torrent.enclosure == enc
            && p.submitted_at.is_none())
    );
}

#[tokio::test]
async fn two_enclosures_in_one_batch_keep_one_pending_per_info_hash() {
    let h = Harness::new();
    let id = two_episodes(&h).await;
    *h.qb.torrent_file.lock() = Some(
        "d4:infod6:lengthi1e4:name4:same12:piece lengthi16384e6:pieces20:aaaaaaaaaaaaaaaaaaaaee"
            .into(),
    );
    h.scheduled_search(id).await.unwrap();
    assert_eq!(h.pending(id).len(), 1);
    assert_eq!(h.qb.task_count(), 1);
    assert!(
        h.state
            .store()
            .list_unresolved_download_operations(None, None)
            .unwrap()
            .items
            .is_empty()
    );
    check_confirmed(&h.state.store(), id, &h.enclosure(1), E1, 1);
    let history = h.state.store().load_wanted_history(id).unwrap();
    assert!(
        history
            .get(&(Some(1), Some(2)))
            .is_none_or(|row| row.grabbed_at.is_none())
    );
}

#[tokio::test]
async fn mapped_release_blocks_a_second_source_for_the_same_episode() {
    let mut rows: Vec<_> = (1..=12).map(|e| (1, e, Some(date_in(-60)))).collect();
    rows.push((2, 1, Some(date_in(-1))));
    let h = Harness::with_catalog(FakeCatalog::with_episodes(&rows));
    mock_site(&h).await;
    let window = json!({ "kind": "tv", "season": 2, "episode_from": 1, "episode_to": 1 });
    let id = tv_subscribe(&h, window, json!({})).await;
    h.set_search_rows(&[("The Long Watch Episode 13 1080p WEB-DL x264-GRP", 1)]);
    h.scheduled_search(id).await.unwrap();
    h.set_search_rows(&[("The.Long.Watch.S02E01.1080p.WEB-DL.x264-OTHER", 2)]);
    h.run_subscribe(id).await;
    let pending = h.pending(id);
    assert_eq!(pending.len(), 1, "absolute E13 still covers S02E01");
    assert_eq!(pending[0].1.torrent.enclosure, h.enclosure(1));
}

#[tokio::test]
async fn redelivery_after_orphaning_keeps_its_own_operation() {
    let h = Harness::new();
    let id = two_episodes(&h).await;
    h.set_search_rows(&[(E1, 1)]);
    h.scheduled_search(id).await.unwrap();
    let store = h.state.store();
    let enc = h.enclosure(1);
    let previous = operation(&store, &enc);
    assert_eq!(
        store
            .mark_pending_orphaned(previous.downloader_id.unwrap())
            .unwrap(),
        1
    );
    h.qb.remove_all();
    h.scheduled_search(id).await.unwrap();
    assert_eq!(h.pending(id).len(), 1, "orphan may be submitted again");
    store
        .delete_pending_for_operation(id, &enc, &previous.operation_id)
        .unwrap();
    assert_eq!(
        h.pending(id).len(),
        1,
        "late cleanup must not release a newer delivery"
    );
    let current = store
        .list_download_operations(&Default::default(), None, None)
        .unwrap()
        .items
        .into_iter()
        .find(|op| op.enclosure == enc && op.operation_id != previous.operation_id)
        .unwrap();
    store
        .delete_pending_for_operation(id, &enc, &current.operation_id)
        .unwrap();
    assert!(
        h.pending(id).is_empty(),
        "new operation owns the replacement"
    );
}

#[tokio::test]
async fn unconfirmed_client_files_are_not_imported_until_reconciled() {
    let (h, id, dl, _) = batch(FirstReply::Lost { exists: true }).await;
    h.set_search_rows(&[(E1, 1)]);
    h.scheduled_search(id).await.unwrap();
    assert!(h.pending(id)[0].1.submitted_at.is_none());
    let video = h.tmp.path().join(format!("{E1}.mkv"));
    std::fs::write(&video, super::harness::probed_video(1080, "h264", false)).unwrap();
    dl.files.lock().push(video);
    h.transfer(id).await.unwrap();
    assert!(
        h.library_files().is_empty(),
        "Unknown is not proof of a task we own"
    );
    api::reconcile_plugin_pending_for_test(&h.state).unwrap();
    check_confirmed(&h.state.store(), id, &h.enclosure(1), E1, 1);
    h.transfer(id).await.unwrap();
    assert_eq!(h.library_files().len(), 1);
}

#[tokio::test]
async fn definitively_invalid_orphan_source_is_not_retried() {
    let h = Harness::new();
    let id = two_episodes(&h).await;
    h.set_search_rows(&[(E1, 1)]);
    h.scheduled_search(id).await.unwrap();
    let store = h.state.store();
    let previous = operation(&store, &h.enclosure(1));
    store
        .mark_pending_orphaned(previous.downloader_id.unwrap())
        .unwrap();
    h.qb.remove_all();
    *h.qb.torrent_file.lock() = Some("<html>not a torrent</html>".into());
    h.run_subscribe(id).await;
    assert_eq!(h.pending_state(id, "rejected"), 1);
    *h.qb.torrent_file.lock() = None;
    h.scheduled_search(id).await.unwrap();
    assert!(h.pending(id).is_empty());
}

#[derive(Default)]
struct ReceiptOnlyQbitCollection {
    observed: Mutex<Option<(String, String)>>,
}

impl Downloader for ReceiptOnlyQbitCollection {
    fn endpoint(&self) -> Option<String> {
        Some("qbittorrent|fixture-run-now".into())
    }

    fn submit_verified(
        &self,
        payload: &SubmitPayload,
        options: &SubmitOptions,
    ) -> Result<ClientSubmitResult, DownloaderError> {
        let hash = payload.info_hash().to_owned();
        *self.observed.lock() = Some((hash.clone(), options.ownership_tag.clone()));
        Ok(ClientSubmitResult::Added {
            info_hash: hash,
            already_owned: false,
            receipt: None,
        })
    }

    fn completed_files(
        &self,
        _: &domain::Torrent,
    ) -> Result<Vec<std::path::PathBuf>, DownloaderError> {
        // The read-only fake refuses to invent file paths without a receipt.
        Err(DownloaderError::Message(
            "collection requires a confirmed qBittorrent delivery".into(),
        ))
    }

    fn collectable_files_for_confirmed_task(
        &self,
        _: &domain::Torrent,
        target: &downloader::SelectionTarget<'_>,
    ) -> Result<(Vec<std::path::PathBuf>, bool), DownloaderError> {
        if self.observed.lock().as_ref().is_some_and(|(hash, owner)| {
            target.hash == hash.as_str() && target.ownership_tag == Some(owner.as_str())
        }) {
            // There are no collectable files on this verified task yet.
            Ok((Vec::new(), false))
        } else {
            Err(DownloaderError::Message(
                "collection was bound to a different qBittorrent delivery".into(),
            ))
        }
    }
}

#[tokio::test]
async fn run_now_reads_qbit_metadata_only_with_its_confirmed_delivery() {
    let h = Harness::with_downloader(Arc::new(ReceiptOnlyQbitCollection::default()));
    mock_site(&h).await;
    let id = h.create_movie_subscribe(json!({})).await;
    h.set_search_rows(&[(super::harness::MATRIX_TITLE, 1)]);

    let (status, body) = h.run_subscribe_raw(id).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(body["data"]["ledger_rows"], 0);
    assert_eq!(h.pending_state(id, "active"), 1);
    let confirmed = operation(&h.state.store(), &h.enclosure(1));
    assert_eq!(confirmed.state, DownloadOperationState::Submitted);
    assert_eq!(
        h.state
            .store()
            .pending_operation_owners(id, "active")
            .unwrap()[&h.enclosure(1)],
        confirmed.operation_id,
    );
    assert!(h.library_files().is_empty());
}
