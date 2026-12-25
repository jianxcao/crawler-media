use std::path::Path;

use super::transmission_collection::{HASH, SourceFixture};
use super::*;
use downloader::SubmissionPurpose;

const OTHER_OWNER: &str = "cm-op:fixture-unassociated";

fn qbit_source(
    first_tags: &'static str,
    later_tags: &'static str,
    later_path: &'static str,
) -> SourceFixture {
    qbit_source_with(move |read| {
        if read == 0 {
            (first_tags.to_owned(), "/downloads")
        } else {
            (later_tags.to_owned(), later_path)
        }
    })
}

fn qbit_source_with(
    metadata: impl Fn(usize) -> (String, &'static str) + Send + 'static,
) -> SourceFixture {
    SourceFixture::with_client(|mapped| {
        let (url, stop) = start_qbit_metadata_stub(metadata);
        let client = QbitDownloader::connect(downloader::QbitConfig {
            url,
            username: "fixture".into(),
            password: "fixture".into(),
            api_key: None,
            category: None,
            path_maps: vec![downloader::PathMap::new("/downloads", mapped)],
        })
        .unwrap();
        (Arc::new(client), stop)
    })
}

fn start_qbit_metadata_stub(
    metadata: impl Fn(usize) -> (String, &'static str) + Send + 'static,
) -> (String, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = Arc::clone(&stop);
    std::thread::spawn(move || {
        let mut info_reads = 0;
        while !stop_c.load(Ordering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(std::time::Duration::from_millis(2));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let Some((path, _)) = read_stub_request(&mut stream) else {
                continue;
            };
            let (content_type, response, headers) = match path.split('?').next().unwrap_or("") {
                "/api/v2/auth/login" => ("text/plain", "Ok.".to_owned(), "Set-Cookie: SID=t\r\n"),
                "/api/v2/torrents/info" => {
                    let (tags, save_path) = metadata(info_reads);
                    info_reads += 1;
                    (
                        "application/json",
                        serde_json::json!([{
                            "hash": HASH, "name": "Episode", "progress": 1.0,
                            "state": "uploading", "save_path": save_path, "tags": tags,
                            "content_path": Path::new(save_path).join("Episode.mkv"),
                        }])
                        .to_string(),
                        "",
                    )
                }
                "/api/v2/app/preferences" => (
                    "application/json",
                    r#"{"save_path":"/downloads","temp_path_enabled":false,"auto_tmm_enabled":false,"use_category_paths_in_manual_mode":false}"#.to_owned(),
                    "",
                ),
                "/api/v2/sync/maindata" => (
                    "application/json",
                    r#"{"server_state":{"free_space_on_disk":1000000000000}}"#.to_owned(),
                    "",
                ),
                "/api/v2/torrents/files" => (
                    "application/json",
                    serde_json::json!([{
                        "name": "Episode.mkv", "size": 1000, "progress": 1.0, "priority": 1,
                    }])
                    .to_string(),
                    "",
                ),
                _ => {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    continue;
                }
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{response}",
                response.len()
            );
        }
    });
    (format!("http://{addr}"), stop)
}

#[test]
fn qbit_transfer_does_not_select_unassociated_metadata() {
    let fixture = qbit_source(OTHER_OWNER, OTHER_OWNER, "/downloads");
    let operation = fixture.confirm_operation(TRANSFER_OWNER, None, None);
    assert_eq!(fixture.source_paths(Some(&operation)), (Vec::new(), false));
}

#[test]
fn qbit_transfer_keeps_pending_when_the_observed_task_changes_during_read() {
    for (tags, save_path) in [
        (OTHER_OWNER, "/downloads"),
        (TRANSFER_OWNER, "/different-directory"),
    ] {
        let fixture = qbit_source(TRANSFER_OWNER, tags, save_path);
        let operation = fixture.confirm_operation(TRANSFER_OWNER, None, None);
        assert_eq!(fixture.source_paths(Some(&operation)), (Vec::new(), false));
    }
}

#[test]
fn qbit_transfer_keeps_pending_without_an_operation_binding() {
    let fixture = qbit_source(TRANSFER_OWNER, TRANSFER_OWNER, "/downloads");
    assert_eq!(fixture.source_paths(None), (Vec::new(), false));
}

#[test]
fn qbit_transfer_collects_metadata_from_confirmed_owner() {
    let fixture = qbit_source(TRANSFER_OWNER, TRANSFER_OWNER, "/downloads");
    let operation = fixture.confirm_operation(TRANSFER_OWNER, None, None);
    // Never create the file or dispatch a transfer; only verify which source was selected.
    assert_eq!(
        fixture.source_paths(Some(&operation)),
        (vec![fixture.path.clone()], true)
    );
}

fn qbit_historical_task(previous_endpoint: Option<String>) -> (SourceFixture, String) {
    qbit_historical_task_with_plugin(previous_endpoint, None)
}

fn qbit_historical_task_with_plugin(
    previous_endpoint: Option<String>,
    plugin_id: Option<&str>,
) -> (SourceFixture, String) {
    use store::{DownloadOwnershipState, DownloadProvenanceKind, RecordDownloadOwnershipInput};

    let tags = Arc::new(Mutex::new(String::new()));
    let fixture = qbit_source_with({
        let tags = tags.clone();
        move |_| (tags.lock().clone(), "/downloads")
    });
    let site = fixture.pending.torrent.site_id;
    let enclosure = fixture.pending.torrent.enclosure.clone();
    *tags.lock() = format!(
        "{},{TRANSFER_OWNER},{},cm-sub:{}",
        downloader::TASK_TAG,
        downloader::ownership_tag(&enclosure),
        fixture.subscribe.id,
    );
    let endpoint = previous_endpoint.or_else(|| fixture.state.downloader.endpoint());
    let prior = fixture.confirm_operation_at(TRANSFER_OWNER, None, None, endpoint.clone());
    let downloader_id = fixture.pending.downloader_id.unwrap();
    fixture
        .state
        .store
        .record_download_ownership(&RecordDownloadOwnershipInput {
            downloader_id,
            ownership_tag: TRANSFER_OWNER.into(),
            info_hash: Some(HASH.into()),
            operation_id: prior.clone(),
            subscribe_id: None,
            plugin_id: plugin_id.map(str::to_string),
            subject: "fixture".into(),
            site_id: Some(site),
            enclosure: enclosure.clone(),
            ownership_state: DownloadOwnershipState::Owned,
            provenance_kind: DownloadProvenanceKind::CreatedFresh,
            verified_bytes: Some(1000),
            bytes_digest: None,
            endpoint_fingerprint: endpoint,
            session_id: None,
            task_instance_id: None,
            fresh_creation_proof: None,
            now_utc: 12,
        })
        .unwrap();
    (fixture, prior)
}

struct FixtureTorrent;

impl crate::download_service::fetcher::TorrentPayloadFetcher for FixtureTorrent {
    fn prepare(
        &self,
        _: &downloader::TorrentSource,
        _: SubmissionPurpose,
        _: &net_guard::TargetPolicy,
    ) -> Result<downloader::PreparedTorrent, downloader::TorrentFetchError> {
        const METAINFO: &[u8] = b"d4:infod6:lengthi1000e4:name11:Episode.mkv12:piece lengthi16384e6:pieces20:aaaaaaaaaaaaaaaaaaaaee";
        let verified = downloader::parse_verified_torrent(METAINFO).unwrap();
        assert_eq!(verified.info_hash, HASH);
        Ok(downloader::PreparedTorrent::TorrentFile(verified))
    }
}

fn submit_qbit_reuse(
    fixture: &SourceFixture,
    purpose: SubmissionPurpose,
) -> (
    domain::PluginOperationId,
    crate::download_service::SubmitSyncReceipt,
) {
    use downloader::{DownloadOpContext, FrozenDownloadPlan};

    let downloader_id = fixture.pending.downloader_id.unwrap();
    let enclosure = fixture.pending.torrent.enclosure.clone();
    let op = DownloadOpContext {
        operation_id: domain::PluginOperationId::new(),
        cause_id: "fixture-reuse".into(),
        subject: "fixture".into(),
        idempotency_key: "fixture-reuse".into(),
        plugin_id: (purpose == SubmissionPurpose::Boost).then(|| "cm.boost".into()),
        generation: None,
        config_revision: None,
        dry_run: false,
    };
    let op_id = op.operation_id;
    let mut state = fixture.state.clone();
    if purpose == SubmissionPurpose::Boost {
        state = state.with_torrent_payload_fetcher(Arc::new(FixtureTorrent));
    }
    let result = crate::download_service::ApiDownloadService::new(state)
        .submit_sync_with_receipt(
            FrozenDownloadPlan {
                torrent: fixture.pending.torrent.clone(),
                source: downloader::TorrentSource::from_url(&enclosure).unwrap(),
                purpose,
                downloader_id: Some(downloader_id),
                frozen_endpoint: fixture.state.downloader.endpoint(),
                subscribe_id: (purpose != SubmissionPurpose::Boost).then_some(fixture.subscribe.id),
                subscribe_generation: None,
                policy_revision: None,
                media_id: Some(fixture.subscribe.media_id),
                score: Some(100),
                release_override: None,
                force: false,
                save_path: None,
                category: None,
                tags: Vec::new(),
                paused: false,
                upload_limit: None,
                download_limit: None,
                sequential: false,
                first_last_piece: false,
                budget_key: None,
                plan_digest: None,
            },
            op,
        )
        .unwrap();
    (op_id, result)
}

#[test]
fn qbit_transfer_preserves_confirmed_reuse_across_reopen_without_new_ownership() {
    use downloader::DownloadOutcome;

    let (mut fixture, prior) = qbit_historical_task(None);
    let downloader_id = fixture.pending.downloader_id.unwrap();
    let enclosure = fixture.pending.torrent.enclosure.clone();
    let (op_id, result) = submit_qbit_reuse(&fixture, SubmissionPurpose::Manual);
    assert!(matches!(
        result.outcome,
        DownloadOutcome::Submitted {
            already_owned: true,
            ..
        }
    ));
    assert!(result.rollback_context.is_none());
    drop(result);
    fixture.reopen();
    let settled = fixture
        .state
        .store
        .get_download_operation(&op_id.to_string())
        .unwrap()
        .unwrap();
    let receipt: serde_json::Value =
        serde_json::from_str(settled.admit_receipt_json.as_deref().unwrap()).unwrap();
    assert_eq!(receipt["score"], 100);
    assert_eq!(receipt["enclosure"], enclosure);
    assert_eq!(receipt["qbit_reused_owner_v1"], TRANSFER_OWNER);
    let rows = fixture
        .state
        .store
        .find_download_ownership_by_hash(downloader_id, HASH)
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].operation_id, prior);
    assert_eq!(
        fixture.observed_source_paths(),
        (vec![fixture.path.clone()], true)
    );
}

#[test]
fn qbit_owner_at_a_previous_endpoint_does_not_admit_duplicate_on_current_endpoint() {
    let (fixture, previous) = qbit_historical_task(Some("qbittorrent|http://127.0.0.1:2".into()));
    let (_op, result) = submit_qbit_reuse(&fixture, SubmissionPurpose::Manual);
    assert!(matches!(
        result.outcome,
        downloader::DownloadOutcome::Rejected { ref reason, .. } if reason == "existing_foreign"
    ));
    assert!(result.rollback_context.is_none());
    assert_eq!(fixture.observed_source_paths(), (Vec::new(), false));
    let rows = fixture
        .state
        .store
        .find_download_ownership_by_hash(fixture.pending.downloader_id.unwrap(), HASH)
        .unwrap();
    let owned = rows
        .iter()
        .filter(|row| row.ownership_state == store::DownloadOwnershipState::Owned)
        .map(|row| row.operation_id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(owned, [previous.as_str()]);
}

#[test]
fn qbit_same_endpoint_boost_reuse_works_without_a_subscribe() {
    let (fixture, _) = qbit_historical_task_with_plugin(None, Some("cm.boost"));
    let (op, result) = submit_qbit_reuse(&fixture, SubmissionPurpose::Boost);
    assert!(matches!(
        result.outcome,
        downloader::DownloadOutcome::Submitted {
            already_owned: true,
            ..
        }
    ));
    assert!(result.rollback_context.is_none());
    let store = &fixture.state.store;
    assert_eq!(
        store
            .get_download_operation(&op.to_string())
            .unwrap()
            .unwrap()
            .admit_receipt_json,
        None
    );
    let snapshot = store
        .get_boost_snapshot_for_plugin("cm.boost", &[], &[fixture.pending.downloader_id.unwrap()])
        .unwrap();
    assert_eq!(snapshot.tasks.len(), 1);
    assert_eq!(snapshot.tasks[0].ownership_tag, TRANSFER_OWNER);
}

#[test]
fn qbit_boost_does_not_reuse_non_plugin_or_other_plugin_owner() {
    for prior_plugin in [None, Some("other.plugin")] {
        let (fixture, _) = qbit_historical_task_with_plugin(None, prior_plugin);
        let (_op, result) = submit_qbit_reuse(&fixture, SubmissionPurpose::Boost);
        assert!(
            matches!(result.outcome, downloader::DownloadOutcome::Rejected { .. }),
            "prior_plugin={prior_plugin:?} must not be reused by cm.boost, got {:?}",
            result.outcome
        );
        let snapshot = fixture
            .state
            .store
            .get_boost_snapshot_for_plugin(
                "cm.boost",
                &[],
                &[fixture.pending.downloader_id.unwrap()],
            )
            .unwrap();
        assert!(
            snapshot.tasks.is_empty(),
            "cross-owner boost submission must not create zombie boost_task_facts"
        );
    }
}
