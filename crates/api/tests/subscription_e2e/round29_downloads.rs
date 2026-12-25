#[path = "round29_downloads/pending_followup.rs"]
mod pending_followup;

use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use axum::http::StatusCode;
use domain::{DownloaderId, SubscribeId, Torrent};
use downloader::{
    ClientSubmitResult, ClientTaskQuery, Downloader, DownloaderError, SubmitOptions, SubmitPayload,
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tower::ServiceExt;

use super::harness::*;

type Gate = oneshot::Sender<mpsc::Sender<()>>;

fn hold(gate: &Mutex<Option<Gate>>) {
    let gate = gate.lock().take();
    if let Some(entered) = gate {
        let (resume, wait) = mpsc::channel();
        entered.send(resume).unwrap();
        let _ = wait.recv_timeout(Duration::from_secs(10));
    }
}

async fn entered(rx: oneshot::Receiver<mpsc::Sender<()>>) -> mpsc::Sender<()> {
    tokio::time::timeout(Duration::from_secs(5), rx)
        .await
        .expect("operation did not reach its Downloader barrier")
        .unwrap()
}

#[derive(Debug, Clone, Copy, Default)]
enum Reply {
    #[default]
    Confirmed,
    Failed,
    Unknown,
}

#[derive(Default)]
struct FirstDownloader {
    submit_gate: Mutex<Option<Gate>>,
    collect_gate: Mutex<Option<Gate>>,
    remove_gate: Mutex<Option<Gate>>,
    remove_fails: Mutex<bool>,
    reply: Mutex<Reply>,
    live: Mutex<Option<(String, String)>>,
    files: Mutex<Vec<PathBuf>>,
}

impl Downloader for FirstDownloader {
    fn submit_verified(
        &self,
        payload: &SubmitPayload,
        opts: &SubmitOptions,
    ) -> Result<ClientSubmitResult, DownloaderError> {
        hold(&self.submit_gate);
        let hash = payload.info_hash().to_owned();
        match *self.reply.lock() {
            Reply::Failed => Err(DownloaderError::Message(
                "definitive fixture failure".into(),
            )),
            Reply::Unknown => Ok(ClientSubmitResult::UnknownOutcome {
                reason: "fixture response lost".into(),
                receipt: None,
            }),
            Reply::Confirmed => {
                *self.live.lock() = Some((hash.clone(), opts.ownership_tag.clone()));
                Ok(ClientSubmitResult::Added {
                    info_hash: hash,
                    already_owned: false,
                    receipt: None,
                })
            }
        }
    }

    fn query_task_status(
        &self,
        hash: &str,
        owner: &str,
    ) -> Result<ClientTaskQuery, DownloaderError> {
        let live = self.live.lock();
        let task = live.as_ref().filter(|(actual, _)| actual == hash);
        Ok(ClientTaskQuery {
            exists: task.is_some(),
            owned_by_tag: task.is_some_and(|(_, tag)| tag == owner),
            info_hash: task.map(|(h, _)| h.clone()),
            ..Default::default()
        })
    }

    fn owned_identity(&self, _: &Torrent) -> Result<Option<String>, DownloaderError> {
        Ok(self.live.lock().as_ref().map(|(hash, _)| hash.clone()))
    }

    fn completed_files(&self, _: &Torrent) -> Result<Vec<PathBuf>, DownloaderError> {
        hold(&self.collect_gate);
        Ok(self.files.lock().clone())
    }

    fn remove_owned(&self, _: &Torrent, _: bool) -> Result<(), DownloaderError> {
        self.remove_live()
    }

    fn delete_task(&self, _: &str, _: bool) -> Result<(), DownloaderError> {
        self.remove_live()
    }
}

impl FirstDownloader {
    fn remove_live(&self) -> Result<(), DownloaderError> {
        hold(&self.remove_gate);
        if *self.remove_fails.lock() {
            return Err(DownloaderError::Message("fixture delete failed".into()));
        }
        self.live.lock().take();
        Ok(())
    }
}

struct Fixture {
    h: Harness,
    first: Arc<FirstDownloader>,
    second: DownloaderId,
    id: SubscribeId,
    enc: String,
}

impl Fixture {
    async fn new(upgrade: bool) -> Self {
        let first = Arc::new(FirstDownloader::default());
        let h = Harness::with_downloader(first.clone());
        super::subscribe_pending::mock_site(&h).await;
        let second = DownloaderId::new();
        let cfg = h.qb.config();
        h.state
            .store()
            .insert_downloader(&store::DownloaderRow {
                id: second,
                name: "Round29 second Downloader".into(),
                kind: "qbittorrent".into(),
                url: cfg.url,
                username: Some(cfg.username),
                password: Some(cfg.password),
                api_key: None,
                is_default: false,
                enabled: true,
                category: cfg.category,
                path_maps: vec![],
            })
            .unwrap();
        let id = h
            .create_movie_subscribe(json!({ "wash_cut": upgrade }))
            .await;
        if upgrade {
            h.seed_owned_movie(id, 1080, "h264", 1);
        }
        let enc = h.enclosure(1);
        Self {
            h,
            first,
            second,
            id,
            enc,
        }
    }

    async fn request(&self, endpoint: &str, body: Value) -> (StatusCode, Value) {
        let r = self
            .h
            .app
            .clone()
            .oneshot(super::common::request(
                "POST",
                &format!("/api/v1/{endpoint}"),
                Some(TOKEN),
                body,
            ))
            .await
            .unwrap();
        (r.status(), super::common::json_body(r).await)
    }

    async fn force(&self, dl: Option<DownloaderId>) -> (StatusCode, Value) {
        self.request("downloaders/submit", json!({
            "title": MATRIX_TITLE, "download_url": self.enc, "subscribe_id": self.id.to_string(),
            "downloader_id": dl, "force": true,
        })).await
    }

    async fn remove(&self) -> (StatusCode, Value) {
        self.request(
            "downloaders/tasks/remove",
            json!({
                "task_id": format!("pending:{}:{}", self.id, self.active().unwrap()), "delete_files": false,
            }),
        )
        .await
    }

    fn active(&self) -> Option<String> {
        self.h
            .state
            .store()
            .pending_operation_owners(self.id, "active")
            .unwrap()
            .remove(&self.enc)
    }

    fn completed_file(&self, bytes: &[u8]) {
        let path = self.h.tmp.path().join(format!("{MATRIX_TITLE}.mkv"));
        std::fs::write(&path, bytes).unwrap();
        self.first.files.lock().push(path);
    }
}

async fn unconfirmed_owner(reply: Reply) {
    let f = Fixture::new(false).await;
    *f.first.reply.lock() = reply;
    let (tx, rx) = oneshot::channel();
    *f.first.submit_gate.lock() = Some(tx);
    let (result, (blocked, empty, a)) = tokio::join!(f.h.scheduled_search(f.id), async {
        let resume = entered(rx).await;
        let a = f.active().unwrap();
        let blocked = f.force(Some(f.second)).await;
        let empty = f.h.qb.task_count() == 0;
        resume.send(()).unwrap();
        (blocked, empty, a)
    });
    if matches!(reply, Reply::Failed) {
        assert!(result.unwrap_err().contains("definitive fixture failure"));
    } else {
        result.unwrap();
    }
    assert_eq!(blocked.0, StatusCode::CONFLICT, "{}", blocked.1);
    assert!(empty, "the losing Downloader received a task");
    let (status, body) = f.force(Some(f.second)).await;
    match reply {
        Reply::Unknown => {
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(f.active(), Some(a));
            assert_eq!(f.h.qb.task_count(), 0);
        }
        Reply::Failed | Reply::Confirmed => {
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_ne!(f.active().as_deref(), Some(a.as_str()));
            assert_eq!(f.h.qb.task_count(), 1);
        }
    }
}

#[tokio::test]
async fn round29_unconfirmed_owner_blocks_force_then_releases_failure() {
    unconfirmed_owner(Reply::Failed).await;
}

#[tokio::test]
async fn round29_unconfirmed_owner_blocks_force_while_unknown() {
    unconfirmed_owner(Reply::Unknown).await;
}

#[tokio::test]
async fn round29_unconfirmed_owner_allows_replacing_after_confirmation() {
    unconfirmed_owner(Reply::Confirmed).await;
}

#[tokio::test]
async fn round29_only_one_force_replacement_can_send() {
    let f = Fixture::new(false).await;
    f.h.scheduled_search(f.id).await.unwrap();
    let a = f.active().unwrap();
    let (tx, rx) = oneshot::channel();
    *f.first.submit_gate.lock() = Some(tx);
    let (first, (second, empty)) = tokio::join!(f.force(None), async {
        let resume = entered(rx).await;
        let second = f.force(Some(f.second)).await;
        let empty = f.h.qb.task_count() == 0;
        resume.send(()).unwrap();
        (second, empty)
    });
    assert_eq!(first.0, StatusCode::OK, "{}", first.1);
    assert_eq!(second.0, StatusCode::CONFLICT, "{}", second.1);
    assert!(empty);
    assert_ne!(f.active().unwrap(), a);
}

async fn transfer_preserves_replacement(upgrade: bool, video: Vec<u8>) {
    let f = Fixture::new(upgrade).await;
    f.h.state
        .store()
        .put_setting("subscribe.probe_wait_max_attempts", "1")
        .unwrap();
    f.h.scheduled_search(f.id).await.unwrap();
    let a = f.active().unwrap();
    let before = f.h.library_files();
    f.completed_file(&video);
    let (tx, rx) = oneshot::channel();
    *f.first.collect_gate.lock() = Some(tx);
    let (result, b) = tokio::join!(f.h.transfer(f.id), async {
        let resume = entered(rx).await;
        let (st, body) = f.force(Some(f.second)).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        let b = f.active().unwrap();
        assert_ne!(a, b);
        resume.send(()).unwrap();
        b
    });
    result.unwrap();
    assert_eq!(f.active(), Some(b));
    assert_eq!(f.h.library_files(), before, "stale source must not publish");
    assert_eq!(f.h.pending_state(f.id, "rejected"), 0);

    let fresh = probed_video(2160, "hevc", false);
    f.h.qb
        .complete(0, MATRIX_TITLE, &[(&format!("{MATRIX_TITLE}.mkv"), &fresh)]);
    f.h.transfer(f.id).await.unwrap();
    assert_eq!(f.h.pending_state(f.id, "imported"), 1);
    assert_eq!(f.h.library_files().len(), 1);
    assert_eq!(std::fs::read(&f.h.library_files()[0]).unwrap(), fresh);
}

#[tokio::test]
async fn round29_transfer_preserves_replacement_after_old_completion() {
    transfer_preserves_replacement(false, probed_video(2160, "hevc", false)).await;
}

#[tokio::test]
async fn round29_transfer_preserves_replacement_after_old_downgrade() {
    transfer_preserves_replacement(true, probed_video(720, "h264", false)).await;
}

#[tokio::test]
async fn round29_transfer_preserves_replacement_after_old_probe_wait() {
    transfer_preserves_replacement(true, unprobeable_video()).await;
}

#[tokio::test]
async fn round29_remove_preserves_replacement() {
    let f = Fixture::new(false).await;
    f.h.scheduled_search(f.id).await.unwrap();
    let a = f.active().unwrap();
    let (tx, rx) = oneshot::channel();
    *f.first.remove_gate.lock() = Some(tx);
    let (removed, b) = tokio::join!(f.remove(), async {
        let resume = entered(rx).await;
        let (st, body) = f.force(Some(f.second)).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        let b = f.active().unwrap();
        assert_ne!(a, b);
        resume.send(()).unwrap();
        b
    });
    assert_eq!(removed.0, StatusCode::OK, "{}", removed.1);
    assert!(f.first.live.lock().is_none(), "A must be removed");
    assert_eq!(f.h.qb.task_count(), 1, "B must remain on its Downloader");
    assert_eq!(f.active(), Some(b), "B must stay collectable");
}

#[tokio::test]
async fn round29_remove_failure_keeps_owner_and_success_clears_it() {
    let f = Fixture::new(false).await;
    f.h.scheduled_search(f.id).await.unwrap();
    let a = f.active().unwrap();
    *f.first.remove_fails.lock() = true;
    assert_ne!(f.remove().await.0, StatusCode::OK);
    assert_eq!(f.active(), Some(a));
    assert!(f.first.live.lock().is_some());
    *f.first.remove_fails.lock() = false;
    let removed = f.remove().await;
    assert_eq!(removed.0, StatusCode::OK, "{}", removed.1);
    assert!(f.first.live.lock().is_none());
    assert_eq!(f.active(), None);
}

#[tokio::test]
async fn round29_granted_replacement_survives_predecessor_removal() {
    let f = Fixture::new(false).await;
    f.h.scheduled_search(f.id).await.unwrap();
    let a = f.active().unwrap();
    let (tx, rx) = oneshot::channel();
    *f.first.submit_gate.lock() = Some(tx);
    let (replacement, removed) = tokio::join!(f.force(None), async {
        let resume = entered(rx).await;
        let removed = f.remove().await;
        assert_eq!(f.active(), None);
        resume.send(()).unwrap();
        removed
    });
    assert_eq!(removed.0, StatusCode::OK, "{}", removed.1);
    assert_eq!(replacement.0, StatusCode::OK, "{}", replacement.1);
    assert_ne!(f.active().unwrap(), a);
    assert!(f.first.live.lock().is_some());
}

#[tokio::test]
async fn round29_admit_cannot_release_an_incumbent_claim() {
    let f = Fixture::new(false).await;
    let (tx, rx) = oneshot::channel();
    *f.first.submit_gate.lock() = Some(tx);
    let (result, attempted) = tokio::join!(f.h.scheduled_search(f.id), async {
        let resume = entered(rx).await;
        let a = f.active().unwrap();
        let attempted = f
            .request(
                "search/admit",
                json!({
                    "subscribe_id": f.id.to_string(), "enclosure": f.enc
                }),
            )
            .await;
        let owner_after = f.active();
        resume.send(()).unwrap();
        assert_eq!(
            owner_after,
            Some(a),
            "rejected Admit must not remove the incumbent"
        );
        attempted
    });
    result.unwrap();
    assert_eq!(attempted.0, StatusCode::CONFLICT, "{}", attempted.1);
    assert!(f.h.pending(f.id)[0].1.submitted_at.is_some());
}

const SAME_PAYLOAD: &str =
    "d4:infod6:lengthi1e4:name4:same12:piece lengthi16384e6:pieces20:aaaaaaaaaaaaaaaaaaaaee";

async fn post(app: axum::Router, endpoint: &str, value: Value) -> (StatusCode, Value) {
    let response = app
        .oneshot(super::common::request(
            "POST",
            &format!("/api/v1/{endpoint}"),
            Some(TOKEN),
            value,
        ))
        .await
        .unwrap();
    (response.status(), super::common::json_body(response).await)
}

#[tokio::test]
async fn round29_remove_cannot_adopt_another_subscribes_same_hash_recreation() {
    let h = Harness::new();
    super::subscribe_pending::mock_site(&h).await;
    *h.qb.torrent_file.lock() = Some(SAME_PAYLOAD.into());
    let a = h.create_movie_subscribe(json!({})).await;
    let b = super::fake_catalog::tv_subscribe(
        &h,
        json!({"kind": "tv", "season": 1, "episode_from": 1, "episode_to": 1}),
        json!({}),
    )
    .await;
    let enc_a = h.enclosure(1);
    let enc_b = h.enclosure(2);
    for subscribe in [None, Some(a)] {
        let (st, body) = post(
            h.app.clone(),
            "downloaders/submit",
            json!({
                "title": MATRIX_TITLE, "download_url": enc_a, "subscribe_id": subscribe,
                "force": true,
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
    }
    assert_eq!(h.qb.task_count(), 1, "A reused the original remote task");
    let old_hash = h.qb.tasks.lock()[0].hash.clone();

    // The original task is gone; another Subscribe creates identical content
    // later on the same endpoint. Its unique tag is not proof for A.
    h.qb.remove_all();
    let (st, body) = post(
        h.app.clone(),
        "downloaders/submit",
        json!({
            "title": "The.Long.Watch.S01E01.1080p.WEB-DL.x264-GRP", "download_url": enc_b,
            "subscribe_id": b, "force": true,
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(h.qb.tasks.lock()[0].hash, old_hash);
    let a_owner = h
        .state
        .store()
        .pending_operation_owners(a, "active")
        .unwrap()[&enc_a]
        .clone();
    let removed = post(
        h.app.clone(),
        "downloaders/tasks/remove",
        json!({
            "task_id": format!("pending:{a}:{a_owner}"),
        }),
    )
    .await;
    assert_ne!(
        removed.0,
        StatusCode::OK,
        "stale A cannot remove B: {}",
        removed.1
    );
    assert_eq!(h.qb.task_count(), 1);
    assert_eq!(h.pending_state(b, "active"), 1);
}

struct GatedEndpoint {
    client: downloader::QbitDownloader,
    endpoint_read: Mutex<Option<Gate>>,
}

impl Downloader for GatedEndpoint {
    fn endpoint(&self) -> Option<String> {
        hold(&self.endpoint_read);
        self.client.endpoint()
    }

    fn submit_verified(
        &self,
        payload: &SubmitPayload,
        opts: &SubmitOptions,
    ) -> Result<ClientSubmitResult, DownloaderError> {
        self.client.submit_verified(payload, opts)
    }

    fn completed_files(&self, torrent: &Torrent) -> Result<Vec<PathBuf>, DownloaderError> {
        self.client.completed_files(torrent)
    }

    fn query_task_status(&self, hash: &str, tag: &str) -> Result<ClientTaskQuery, DownloaderError> {
        self.client.query_task_status(hash, tag)
    }

    fn delete_task(&self, hash: &str, delete_files: bool) -> Result<(), DownloaderError> {
        self.client.delete_task(hash, delete_files)
    }
}

#[tokio::test]
async fn round29_remove_keeps_same_hash_owned_on_reconfigured_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let old = super::mock_qbit::MockQbit::start(dir.path());
    let a_client = Arc::new(GatedEndpoint {
        client: downloader::QbitDownloader::connect(old.config()).unwrap(),
        endpoint_read: Mutex::default(),
    });
    let mut h = Harness::with_downloader(a_client.clone());
    super::subscribe_pending::mock_site(&h).await;
    *h.qb.torrent_file.lock() = Some(SAME_PAYLOAD.into());
    let dl_id = DownloaderId::new();
    let mut route = store::DownloaderRow {
        id: dl_id,
        name: "Round29 stable Downloader id".into(),
        kind: "qbittorrent".into(),
        url: old.url.clone(),
        username: Some("admin".into()),
        password: Some("pass".into()),
        api_key: None,
        is_default: true,
        enabled: true,
        category: None,
        path_maps: vec![],
    };
    h.state.store().insert_downloader(&route).unwrap();
    assert!(h.state.store().set_default_downloader(dl_id).unwrap());
    let a = h.create_movie_subscribe(json!({})).await;
    h.scheduled_search(a).await.unwrap();
    let a_hash = old.tasks.lock()[0].hash.clone();
    let a_link = h.enclosure(1);
    let b_link = h.enclosure(2);
    let a_owner = h
        .state
        .store()
        .pending_operation_owners(a, "active")
        .unwrap()[&a_link]
        .clone();
    let (tx, rx) = oneshot::channel();
    *a_client.endpoint_read.lock() = Some(tx);
    let old_app = h.app.clone();

    let (removed, (b_tag, b_client, fact)) = tokio::join!(
        post(
            old_app,
            "downloaders/tasks/remove",
            json!({"task_id": format!("pending:{a}:{a_owner}")})
        ),
        async {
            let resume = entered(rx).await;
            route.url = h.qb.url.clone();
            h.state.store().save_downloader(&route).unwrap();
            let new_client = Arc::new(downloader::QbitDownloader::connect(h.qb.config()).unwrap());
            h.restart(new_client);
            let (status, body) = post(
                h.app.clone(),
                "downloaders/submit",
                json!({
                    "title": MATRIX_TITLE, "download_url": b_link, "downloader_id": dl_id,
                }),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let b_tag = h.qb.tasks.lock()[0]
                .tags
                .iter()
                .find(|tag| tag.starts_with("cm-op:"))
                .unwrap()
                .clone();
            let now = api::job_loop::unix_now();
            let fact = h
                .state
                .store()
                .upsert_boost_task_fact(&store::UpsertBoostTaskFactInput {
                    task_fact_id: "round29-same-hash-replacement".into(),
                    plugin_id: "builtin.boost".into(),
                    quota_key: format!("builtin.boost:{dl_id}"),
                    downloader_id: dl_id,
                    ownership_tag: b_tag.clone(),
                    info_hash: a_hash.clone(),
                    site_id: None,
                    state: store::BoostTaskState::Seeding,
                    occupied_bytes: 1,
                    retained_bytes: 0,
                    hr_active: Some(false),
                    hr_until: None,
                    hold_until: None,
                    free_until: None,
                    protection_state: store::BoostProtectionState::Eligible,
                    protection_reason: None,
                    observed_at: now,
                    expected_revision: None,
                    now_utc: now,
                })
                .unwrap();
            resume.send(()).unwrap();
            (b_tag, h.qb.clone(), fact)
        },
    );
    assert_eq!(removed.0, StatusCode::OK, "{}", removed.1);
    assert_eq!(old.task_count(), 0);
    assert_eq!(b_client.tasks.lock()[0].hash, a_hash);
    assert_eq!(
        h.state
            .store()
            .get_download_ownership(dl_id, &b_tag)
            .unwrap()
            .unwrap()
            .ownership_state,
        store::DownloadOwnershipState::Owned
    );
    let saved = h
        .state
        .store()
        .get_boost_task_fact(&fact.task_fact_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        saved.revision, fact.revision,
        "no staging or settlement for B's Boost fact"
    );
    assert_eq!(saved.state, store::BoostTaskState::Seeding);
}

#[tokio::test]
async fn round29_transfer_rechecks_owner_after_source_probe() {
    let f = Fixture::new(true).await;
    f.h.scheduled_search(f.id).await.unwrap();
    let a = f.active().unwrap();
    let before = f.h.library_files();
    f.completed_file(&probed_video(2160, "hevc", false));
    let source = f.first.files.lock()[0].clone();
    let gate = |kind| PathBuf::from(format!("{}.cm-probe-{kind}", source.display()));
    std::fs::write(gate("gate"), b"").unwrap();
    let (transfer, b) = tokio::join!(f.h.transfer(f.id), async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !gate("entered").is_file() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("after completed-files and before the Library reservation");
        let (st, body) = f.force(Some(f.second)).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        let b = f.active().unwrap();
        assert_ne!(a, b);
        std::fs::write(gate("resume"), b"").unwrap();
        b
    });
    transfer.unwrap();
    assert_eq!(f.active(), Some(b));
    assert_eq!(
        f.h.library_files(),
        before,
        "stale probe may not authorize an upgrade"
    );
    assert_eq!(
        f.h.ledger_paths(),
        [before[0].to_string_lossy().into_owned()]
    );
}
