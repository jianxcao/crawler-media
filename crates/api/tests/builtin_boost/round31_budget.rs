use super::*;
use downloader::{Downloader, PreparedTorrent, TorrentFetchError, TorrentSource};

#[tokio::test]
async fn round31_budgeted_plugin_requires_verified_metainfo_but_unmetered_plugin_allows_magnet() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let dl = Arc::new(BoostTestDownloader::new(dir.path().join("stage")));
    let (state, _, dl_id) = setup_state(dir.path(), dl.clone(), None);
    let pid = "org.example.dlbudget";
    let rev = install_dev_dl_add_plugin(&state, pid, dl_id);
    let env = HttpEnv {
        _dir: dir,
        state: state.clone(),
        app: router(state.clone()),
        member_token: String::new(),
    };
    let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
    for (key, budget, expected) in [
        ("r31-budgeted-plugin", Some(20_000), "rejected"),
        ("r31-plain-plugin", None, "succeeded"),
    ] {
        let (status, _, body) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/plugins/{pid}/commands"),
                Some(TOKEN),
                &[
                    ("if-match", &format!("\"{rev}\"")),
                    ("idempotency-key", key),
                ],
                Some(json!({
                    "kind":"downloader.add",
                    "targets":[{"kind":"downloader","id":dl_id}],
                    "payload":{"download_ref":magnet,"downloader_id":dl_id,"budget_bytes":budget},
                })),
            ))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let op = poll_op(&env, body["data"]["operation_id"].as_str().unwrap()).await;
        assert_eq!(op["state"], expected, "{op}");
        if budget.is_some() {
            let snap = state
                .store()
                .get_boost_snapshot_for_plugin(pid, &[], &[dl_id])
                .unwrap();
            assert!(snap.reservations.is_empty());
            assert!(snap.tasks.is_empty());
            assert!(dl.task_snapshots().unwrap().is_empty());
        }
    }
    assert_eq!(dl.task_snapshots().unwrap().len(), 1);
}

struct MissingDigest;
impl api::download_service::fetcher::TorrentPayloadFetcher for MissingDigest {
    fn prepare(
        &self,
        _: &TorrentSource,
        _: SubmissionPurpose,
        _: &net_guard::TargetPolicy,
    ) -> Result<PreparedTorrent, TorrentFetchError> {
        let mut fixture =
            downloader::parse_verified_torrent(&minimal_torrent_bytes("fixture", 4096)).unwrap();
        fixture.bytes_digest.clear();
        Ok(PreparedTorrent::TorrentFile(fixture))
    }
}

#[test]
fn round31_budget_refuses_size_without_digest_before_reserving() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let dl = Arc::new(BoostTestDownloader::new(dir.path().join("stage")));
    let (state, site_id, dl_id) = setup_state(dir.path(), dl.clone(), None);
    let state = state.with_torrent_payload_fetcher(Arc::new(MissingDigest));
    save_boost_config(&state, json!({ "budget_bytes": 20_000 }));
    let plan = boost_plan(site_id, dl_id, "http://127.0.0.1:9/fixture", "Digest");
    let ctx = boost_ctx("r31-missing-digest");
    let op_id = ctx.operation_id.to_string();
    let result = ApiDownloadService::new(state.clone())
        .submit_sync(plan, ctx)
        .unwrap();
    assert!(
        matches!(result, DownloadOutcome::Rejected { .. }),
        "{result:?}"
    );
    assert!(dl.task_snapshots().unwrap().is_empty());
    assert!(
        state
            .store()
            .get_boost_reservation_by_operation(&op_id)
            .unwrap()
            .is_none()
    );
}
