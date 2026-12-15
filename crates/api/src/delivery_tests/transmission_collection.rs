use std::path::PathBuf;

use domain::{
    Coverage, FetchMode, Filter, FilterId, Media, MediaId, MediaKind, SiteId, SubscribeId, UserId,
};
use store::{
    AcceptDownloadOperationInput, DownloadOperationState, PendingDownload, ReplayedPendingInput,
    ReplayedPendingOutcome, TransitionDownloadOperationInput,
};

use super::*;

pub(super) const HASH: &str = "e3a2af68d0a2610382a01b0afc111631c934b4b3";

struct Offline;
impl indexer::Fetcher for Offline {
    fn fetch(&self, _: &indexer::FetchRequest) -> Result<String, indexer::IndexerError> {
        unreachable!("this fixture only reads synthetic downloader metadata")
    }
}

struct StopStub(Arc<AtomicBool>);
impl Drop for StopStub {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub(super) struct SourceFixture {
    pub(super) state: ApiState,
    pub(super) subscribe: Subscribe,
    pub(super) pending: PendingDownload,
    pub(super) path: PathBuf,
    _stop: StopStub,
    _dir: tempfile::TempDir,
}

impl SourceFixture {
    fn new() -> Self {
        Self::with_client(|path| {
            let (url, stop) = start_stub_server("transmission", HASH);
            let client = TransmissionDownloader::connect(downloader::TransmissionConfig {
                url,
                username: None,
                password: None,
                path_maps: vec![downloader::PathMap::new("/downloads", path)],
            })
            .unwrap();
            (Arc::new(client), stop)
        })
    }

    pub(super) fn with_client(
        client: impl FnOnce(&std::path::Path) -> (Arc<dyn Downloader>, Arc<AtomicBool>),
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source/Episode.mkv");
        let (client, stop) = client(path.parent().unwrap());
        let stop = StopStub(stop);
        let state = Self::load_state(&dir, client);
        let media = Media {
            id: MediaId::new(),
            kind: MediaKind::Movie,
            title: "Episode".into(),
            year: None,
            original_title: None,
            aliases: Vec::new(),
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        };
        let filter = Filter {
            id: FilterId::new(),
            name: "Transfer fixture".into(),
            atoms: Vec::new(),
            keep_old_versions: false,
        };
        let subscribe = Subscribe {
            id: SubscribeId::new(),
            user_id: UserId::new(),
            media_id: media.id,
            coverage: Coverage::Movie,
            fetch_mode: FetchMode::Search,
            filter_id: filter.id,
            wash_cut: false,
            keep_old_versions: false,
            wash_cut_filter_id: None,
            full_season_pack: false,
            downloader_id: None,
            library_id: None,
            tracking_state: "active".into(),
            follow_future: false,
            search_interval_secs: 1800,
        };
        state.store.insert_media(&media).unwrap();
        state.store.insert_filter(&filter).unwrap();
        state.store.insert_subscribe(&subscribe).unwrap();
        let pending = PendingDownload {
            torrent: Torrent {
                site_id: SiteId::new(),
                title: "Episode".into(),
                enclosure: format!("magnet:?xt=urn:btih:{HASH}"),
                size_bytes: Some(1000),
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
            downloader_id: Some(DownloaderId::from_uuid(uuid::Uuid::nil())),
            submitted_at: Some(12),
        };
        Self {
            state,
            subscribe,
            pending,
            path,
            _stop: stop,
            _dir: dir,
        }
    }

    fn load_state(dir: &tempfile::TempDir, client: Arc<dyn Downloader>) -> ApiState {
        ApiState::new(
            crate::Store::open(dir.path().join("data")).unwrap(),
            "test-token".into(),
            indexer::RegistrySnapshot::builtin().unwrap(),
            Arc::new(Offline),
            client,
        )
        .unwrap()
    }

    pub(super) fn reopen(&mut self) {
        self.state = Self::load_state(&self._dir, self.state.downloader.clone());
    }

    pub(super) fn confirm_operation(
        &self,
        tag: &str,
        id: Option<&str>,
        session: Option<&str>,
    ) -> String {
        self.confirm_operation_at(tag, id, session, self.state.downloader.endpoint())
    }

    pub(super) fn confirm_operation_at(
        &self,
        tag: &str,
        id: Option<&str>,
        session: Option<&str>,
        endpoint: Option<String>,
    ) -> String {
        let store = &self.state.store;
        let accepted = store
            .accept_download_operation(&AcceptDownloadOperationInput {
                operation_id: "transfer-fixture".into(),
                idempotency_key: "transfer-test".into(),
                source_kind: "subscribe".into(),
                subscribe_id: Some(self.subscribe.id),
                plugin_id: None,
                subject: self.subscribe.id.to_string(),
                cause_id: "fixture".into(),
                site_id: Some(self.pending.torrent.site_id),
                downloader_id: self.pending.downloader_id,
                endpoint_fingerprint: endpoint,
                enclosure: self.pending.torrent.enclosure.clone(),
                ownership_tag: tag.into(),
                info_hash: Some(HASH.into()),
                bytes_digest: None,
                verified_bytes: Some(1000),
                request_digest: "fixture".into(),
                now_utc: 10,
            })
            .unwrap()
            .operation;
        let mut step = TransitionDownloadOperationInput {
            operation_id: accepted.operation_id,
            expected_revision: accepted.revision,
            next_state: DownloadOperationState::Submitting,
            downloader_id: None,
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            submit_tags: None,
            requested_paused: None,
            info_hash: None,
            bytes_digest: None,
            verified_bytes: None,
            outcome_code: None,
            error_message: None,
            submitted_at: None,
            now_utc: 11,
        };
        let submitting = store.transition_download_operation(&step).unwrap();
        step.expected_revision = submitting.revision;
        step.next_state = DownloadOperationState::Submitted;
        step.session_id = session.map(str::to_owned);
        step.task_instance_id = id.map(str::to_owned);
        step.submitted_at = Some(12);
        step.now_utc = 12;
        store
            .transition_download_operation(&step)
            .unwrap()
            .operation_id
    }

    pub(super) fn source_paths(&self, operation_id: Option<&str>) -> (Vec<PathBuf>, bool) {
        assert_eq!(
            self.state
                .store
                .ensure_replayed_pending_submission(&ReplayedPendingInput {
                    subscribe_id: self.subscribe.id,
                    score: 100,
                    pending: &self.pending,
                    info_hash: Some(HASH),
                    operation_id,
                    is_unknown: false,
                    submitted_at: 12,
                })
                .unwrap(),
            ReplayedPendingOutcome::Inserted
        );
        self.observed_source_paths()
    }

    pub(super) fn observed_source_paths(&self) -> (Vec<PathBuf>, bool) {
        let observed: HashMap<_, _> = self
            .state
            .store
            .observe_pending(Some(self.subscribe.id))
            .unwrap()
            .into_iter()
            .map(|(_, row)| (row.pending.torrent.enclosure.clone(), row))
            .collect();
        // Exercise the ordinary Transfer's file-read seam only. No files are
        // created or moved and no transfer or deletion is dispatched.
        RoutedDownloader::with_observed_pending(&self.state, &self.subscribe, &observed)
            .collectable_files(&self.pending.torrent)
            .unwrap()
    }
}

#[test]
fn transmission_transfer_refuses_another_same_hash_source() {
    for (id, session) in [(Some("6"), Some("s1")), (Some("7"), Some("other-session"))] {
        let fixture = SourceFixture::new();
        let operation = fixture.confirm_operation(TRANSFER_OWNER, id, session);
        assert_eq!(fixture.source_paths(Some(&operation)), (Vec::new(), false));
    }
}

#[test]
fn transmission_transfer_cannot_adopt_unproved_sources_by_hash() {
    let anonymous = SourceFixture::new();
    assert_eq!(anonymous.source_paths(None), (Vec::new(), false));
    let unlabelled = SourceFixture::new();
    let operation = unlabelled.confirm_operation("cm-op:unmatched-owner", None, None);
    assert_eq!(
        unlabelled.source_paths(Some(&operation)),
        (Vec::new(), false)
    );
}

#[test]
fn transmission_transfer_continues_for_an_exact_saved_pair_or_live_approved_label() {
    for (tag, id, session) in [
        ("cm-op:labels-unneeded-for-pair", Some("7"), Some("s1")),
        (TRANSFER_OWNER, None, None),
    ] {
        let fixture = SourceFixture::new();
        let operation = fixture.confirm_operation(tag, id, session);
        assert_eq!(
            fixture.source_paths(Some(&operation)),
            (vec![fixture.path.clone()], true)
        );
    }
}
