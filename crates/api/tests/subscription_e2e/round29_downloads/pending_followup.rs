use super::*;
use api::download_service::fetcher::TorrentPayloadFetcher;
use downloader::{PreparedTorrent, SubmissionPurpose, TorrentFetchError, TorrentSource};
use store::{DownloadOperationState, PendingDownload};

struct PauseManualFetch(Mutex<Option<Gate>>);

impl TorrentPayloadFetcher for PauseManualFetch {
    fn prepare(
        &self,
        source: &TorrentSource,
        purpose: SubmissionPurpose,
        policy: &net_guard::TargetPolicy,
    ) -> Result<PreparedTorrent, TorrentFetchError> {
        if purpose == SubmissionPurpose::Manual {
            hold(&self.0);
        }
        StubPayloadFetcher.prepare(source, purpose, policy)
    }
}

async fn assert_force_does_not_adopt_new_incumbent(has_incumbent: bool) {
    let mut f = Fixture::new(false).await;
    if has_incumbent {
        f.h.scheduled_search(f.id).await.unwrap();
    }
    let before = f.active();
    assert_eq!(before.is_some(), has_incumbent);
    let (tx, rx) = oneshot::channel();
    f.h.state =
        f.h.state
            .clone()
            .with_torrent_payload_fetcher(Arc::new(PauseManualFetch(Mutex::new(Some(tx)))));
    f.h.app = api::router(f.h.state.clone());
    let ((status, body), (other, other_body, new_owner)) =
        tokio::join!(f.force(Some(f.second)), async {
            let resume = entered(rx).await;
            let (other, body) = f.force(None).await;
            let new_owner = f.active();
            resume.send(()).unwrap();
            (other, body, new_owner)
        });
    assert_eq!(other, StatusCode::OK, "{other_body}");
    assert!(new_owner.is_some());
    assert_ne!(new_owner, before);
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(f.active(), new_owner, "the observed slot has changed");
    assert_eq!(
        f.h.qb.task_count(),
        0,
        "must conflict before Downloader submission"
    );
}

#[tokio::test]
async fn force_fetch_started_with_incumbent_cannot_replace_later_owner() {
    assert_force_does_not_adopt_new_incumbent(true).await;
}

#[tokio::test]
async fn force_fetch_started_without_incumbent_cannot_replace_later_owner() {
    assert_force_does_not_adopt_new_incumbent(false).await;
}

fn write_pre_submit_admit_placeholder(f: &Fixture) {
    let store = f.h.state.store();
    let site_id = store.list_sites().unwrap()[0].id;
    store
        .insert_unconfirmed_pending_if_absent(
            f.id,
            30,
            &PendingDownload {
                torrent: Torrent {
                    site_id,
                    title: MATRIX_TITLE.to_owned(),
                    enclosure: f.enc.clone(),
                    size_bytes: None,
                    seeders: None,
                    free: false,
                    free_2x: false,
                    free_until: None,
                    hr: None,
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
                downloader_id: Some(f.second),
                submitted_at: Some(0),
            },
        )
        .unwrap();
}

#[tokio::test]
async fn restart_releases_abandoned_pre_submit_admit_placeholder() {
    let mut f = Fixture::new(false).await;
    write_pre_submit_admit_placeholder(&f);
    assert_eq!(f.h.pending(f.id).len(), 1);
    assert!(f.active().is_none());
    f.h.restart(f.first.clone());
    assert!(
        f.first.live.lock().is_none() && f.h.qb.task_count() == 0,
        "startup recovery must not submit to any Downloader"
    );
    let (status, body) = f
        .request(
            "search/admit",
            json!({ "subscribe_id": f.id.to_string(), "enclosure": f.enc }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(f.h.pending(f.id)[0].1.submitted_at.is_some());
    assert!(f.active().is_some());
}

#[tokio::test]
async fn restart_preserves_ownerless_placeholder_if_a_same_key_effect_is_possible() {
    let mut f = Fixture::new(false).await;
    *f.first.reply.lock() = Reply::Unknown;
    f.h.scheduled_search(f.id).await.unwrap();
    let op_id = f.active().unwrap();
    // Emulate a historical ownerless projection with an unbound operation
    // that may already have reached the Downloader.
    let store = f.h.state.store();
    store
        .delete_pending_for_operation(f.id, &f.enc, &op_id)
        .unwrap();
    write_pre_submit_admit_placeholder(&f);
    f.h.restart(f.first.clone());
    assert_eq!(
        store.get_download_operation(&op_id).unwrap().unwrap().state,
        DownloadOperationState::Unknown
    );
    assert_eq!(f.h.pending(f.id).len(), 1);
    assert!(f.active().is_none());
    let (status, body) = f.force(Some(f.second)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(f.h.qb.task_count(), 0);
}
