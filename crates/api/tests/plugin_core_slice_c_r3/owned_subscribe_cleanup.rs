use super::*;

// --- Defect #1: remove_one_task transitions download_ownership to Deleted ---

#[tokio::test]
async fn delete_subscription_marks_download_ownership_deleted_for_owned_tasks() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let t1 = minimal_torrent_bytes("Del.Show.S01E01.1080p.WEB-DL", 4096);
    let t2 = minimal_torrent_bytes("Del.Plugin.S01E01.1080p.WEB-DL", 4096);
    let (h1, h2) = (
        torrent_info_hash(&t1).unwrap(),
        torrent_info_hash(&t2).unwrap(),
    );
    let (srv1, srv2) = (StubTorrentServer::start(t1), StubTorrentServer::start(t2));
    let dl = CallbackSubmitDownloader::new(dir.path().join("stage"));
    let env = make_custom_env(&dir, dl, &[srv1.addr, srv2.addr]);
    let nil_dl = DownloaderId::from_uuid(Uuid::nil());

    let site1 = seed_site_http(&env, "DelSite1", &srv1.url(""), "demo").await;
    let sub1 = create_tv_sub(&env, "Del Show", 2).await;
    let b1 = manual_submit_json(
        &srv1.url("e01.torrent"),
        "Del.Show.S01E01.1080p.WEB-DL",
        site1,
        sub1,
    );
    let (st_sub, b_sub) = post_json(&env, "/api/v1/downloaders/submit", &[], b1).await;
    assert_ok(st_sub, &b_sub, StatusCode::OK);
    let del1 = format!("/api/v1/subscriptions/{sub1}?delete_torrents=true");
    let (st_d1, b_d1) = req_authed(&env, "DELETE", &del1).await;
    assert_ok(st_d1, &b_d1, StatusCode::OK);
    let r1 = env
        .state
        .store()
        .find_download_ownership_by_hash(nil_dl, &h1)
        .unwrap();
    assert_eq!(r1[0].ownership_state, DownloadOwnershipState::Deleted);

    let site2 = seed_site_http(&env, "DelSite2", &srv2.url(""), "demo").await;
    let sub2 = create_tv_sub(&env, "Del Plugin", 2).await;
    let u2 = srv2.url("p.torrent");
    let (plan2, ctx2) = build_plan_and_ctx(
        (site2, &u2, "Del.Plugin.S01E01.1080p.WEB-DL"),
        SubmissionPurpose::Plugin,
        Some(sub2),
        Some("builtin.boost"),
        "idem-del-plugin",
    );
    let operation_id = ctx2.operation_id.to_string();
    let outcome = ApiDownloadService::new(env.state.clone())
        .submit_sync(plan2.clone(), ctx2)
        .unwrap();
    assert!(matches!(
        outcome,
        DownloadOutcome::Submitted {
            already_owned: false,
            ..
        }
    ));
    let store = env.state.store();
    let operation = store
        .get_download_operation(&operation_id)
        .unwrap()
        .unwrap();
    let p_row = api::store::PendingDownload {
        torrent: plan2.torrent,
        release_override: None,
        downloader_id: operation.downloader_id,
        submitted_at: operation.submitted_at,
    };
    // The HTTP path above records this binding itself. This service-level
    // submission must attach the actual operation, not a hash-only reference.
    let replay = store
        .ensure_replayed_pending_submission(&store::ReplayedPendingInput {
            subscribe_id: sub2,
            score: 80,
            pending: &p_row,
            info_hash: operation.info_hash.as_deref(),
            operation_id: Some(&operation_id),
            is_unknown: false,
            submitted_at: operation.submitted_at.unwrap(),
        })
        .unwrap();
    assert_eq!(replay, store::ReplayedPendingOutcome::Inserted);
    let del2 = format!("/api/v1/subscriptions/{sub2}?delete_torrents=true");
    let (st_d2, b_d2) = req_authed(&env, "DELETE", &del2).await;
    assert_ok(st_d2, &b_d2, StatusCode::OK);
    let r2 = env
        .state
        .store()
        .find_download_ownership_by_hash(nil_dl, &h2)
        .unwrap();
    assert_eq!(r2[0].ownership_state, DownloadOwnershipState::Deleted);
}
