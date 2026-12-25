use super::*;

fn ownership_for_op(
    store: &Store,
    op: &store::DownloadOperationRecord,
) -> store::DownloadOwnershipRecord {
    store
        .get_download_ownership(op.downloader_id.unwrap(), &op.ownership_tag)
        .unwrap()
        .expect("ownership row for operation")
}

fn find_admit_ops(store: &Store, idem_key: &str) -> Vec<store::DownloadOperationRecord> {
    let page = store
        .list_download_operations(&store::DownloadOperationFilter::default(), None, Some(50))
        .unwrap();
    let mut ops: Vec<_> = page
        .items
        .into_iter()
        .filter(|op| op.idempotency_key == idem_key)
        .collect();
    ops.sort_by_key(|op| op.attempt);
    ops
}

fn find_admit_op(store: &Store, idem_key: &str) -> Option<store::DownloadOperationRecord> {
    find_admit_ops(store, idem_key).into_iter().last()
}

#[tokio::test]
async fn search_admit_rollback_delete_failure_preserves_ownership_and_replays_same_operation() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let t_bytes = minimal_torrent_bytes("Admit.FailRb.S01E01.1080p.WEB-DL", 4096);
    let expected_hash = torrent_info_hash(&t_bytes).unwrap();
    let srv = StubTorrentServer::start(t_bytes);
    let dl = Arc::new(MutatingAdmitDownloader::new(dir.path().join("stage")));
    *dl.delete_mode.lock().unwrap() = AdmitDeleteMode::FailKeepingTask;
    dl.fail_query.store(true, Ordering::SeqCst);

    let enc = srv.url("admit-failrb-s01e01.torrent");
    let html = nexus_row("Admit.FailRb.S01E01.1080p.WEB-DL", &enc);
    let env = make_custom_env(&dir, &html, dl.clone(), Some(srv.addr));
    seed_site(&env, "AdmitFailRbSite", &srv.url(""));
    let sub_id = create_tv_sub(&env, "Admit FailRb", None, Some(2), true, None).await;
    *dl.mutate_sub.lock().unwrap() = Some((env.state.store(), sub_id));

    let body = json!({ "subscribe_id": sub_id.to_string(), "enclosure": enc });
    let hdr = [("idempotency-key", "admit-rb-fail-1")];
    let (st1, b1) = post_json(&env, "/api/v1/search/admit", &hdr, body.clone()).await;
    assert_err(st1, &b1, StatusCode::CONFLICT, "subscription.changed");

    let op1 = find_admit_op(env.state.store().as_ref(), "admit-http:admit-rb-fail-1")
        .expect("initial admit op");
    let own1 = ownership_for_op(env.state.store().as_ref(), &op1);
    assert_ne!(
        own1.ownership_state,
        store::DownloadOwnershipState::Deleted,
        "uncertain delete must never write Deleted"
    );
    assert_eq!(own1.operation_id, op1.operation_id);
    assert_eq!(own1.info_hash.as_deref(), Some(expected_hash.as_str()));
    assert!(env.state.store().load_pending(sub_id).unwrap().is_empty());

    // Restore original subscribe; while downloader query is unavailable, replay returns retryable 503.
    set_sub_season(env.state.store().as_ref(), sub_id, 1);
    let (st_unavail, b_unavail) = post_json(&env, "/api/v1/search/admit", &hdr, body.clone()).await;
    assert_eq!(
        st_unavail,
        StatusCode::SERVICE_UNAVAILABLE,
        "unreachable downloader verification must return retryable 503: {b_unavail}"
    );
    assert_eq!(
        find_admit_ops(env.state.store().as_ref(), "admit-http:admit-rb-fail-1").len(),
        1
    );

    // Downloader becomes queryable -> reuses op1 and remote task and restores pending.
    dl.fail_query.store(false, Ordering::SeqCst);
    let (st2, b2) = post_json(&env, "/api/v1/search/admit", &hdr, body).await;
    assert_ok(st2, &b2, StatusCode::OK);
    let ops_after = find_admit_ops(env.state.store().as_ref(), "admit-http:admit-rb-fail-1");
    assert_eq!(
        ops_after.len(),
        1,
        "replay must reuse original operation instead of creating a new attempt"
    );
    assert_eq!(ops_after[0].operation_id, op1.operation_id);
    assert_eq!(dl.inner.submitted().len(), 1);
    assert_eq!(dl.inner.task_snapshots().unwrap().len(), 1);
    let pending = env.state.store().load_pending(sub_id).unwrap();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].1.submitted_at.is_some());
    let own2 = ownership_for_op(env.state.store().as_ref(), &op1);
    assert_eq!(own2.ownership_state, store::DownloadOwnershipState::Owned);
    assert_eq!(own2.operation_id, op1.operation_id);
}

#[tokio::test]
async fn search_admit_rollback_delete_timeout_when_remotely_deleted_resubmits_on_replay() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let t_bytes = minimal_torrent_bytes("Admit.TimeoutDel.S01E01.1080p.WEB-DL", 4096);
    let srv = StubTorrentServer::start(t_bytes);
    let dl = Arc::new(MutatingAdmitDownloader::new(dir.path().join("stage")));
    *dl.delete_mode.lock().unwrap() = AdmitDeleteMode::TimeoutAfterDelete;

    let enc = srv.url("admit-timeout-s01e01.torrent");
    let html = nexus_row("Admit.TimeoutDel.S01E01.1080p.WEB-DL", &enc);
    let env = make_custom_env(&dir, &html, dl.clone(), Some(srv.addr));
    seed_site(&env, "AdmitTimeoutSite", &srv.url(""));
    let sub_id = create_tv_sub(&env, "Admit TimeoutDel", None, Some(2), true, None).await;
    *dl.mutate_sub.lock().unwrap() = Some((env.state.store(), sub_id));

    let body = json!({ "subscribe_id": sub_id.to_string(), "enclosure": enc });
    let hdr = [("idempotency-key", "admit-rb-timeout-1")];
    let (st1, b1) = post_json(&env, "/api/v1/search/admit", &hdr, body.clone()).await;
    assert_err(st1, &b1, StatusCode::CONFLICT, "subscription.changed");

    let op1 = find_admit_op(env.state.store().as_ref(), "admit-http:admit-rb-timeout-1")
        .expect("initial admit op");
    assert_ne!(
        ownership_for_op(env.state.store().as_ref(), &op1).ownership_state,
        store::DownloadOwnershipState::Deleted
    );
    assert!(dl.inner.task_snapshots().unwrap().is_empty());

    // Downloader recovers -> replay verifies absent, marks op1 Deleted, creates #rb:1 and resubmits.
    set_sub_season(env.state.store().as_ref(), sub_id, 1);
    dl.fail_query.store(false, Ordering::SeqCst);
    let (st2, b2) = post_json(&env, "/api/v1/search/admit", &hdr, body).await;
    assert_ok(st2, &b2, StatusCode::OK);
    assert_eq!(
        ownership_for_op(env.state.store().as_ref(), &op1).ownership_state,
        store::DownloadOwnershipState::Deleted
    );
    let ops = find_admit_ops(env.state.store().as_ref(), "admit-http:admit-rb-timeout-1");
    assert_eq!(ops.len(), 2, "resubmission must allocate attempt 1");
    assert_eq!(ops[0].operation_id, op1.operation_id);
    assert_eq!(ops[0].attempt, 0);
    let op2 = &ops[1];
    assert_eq!(op2.attempt, 1);
    assert_ne!(op2.operation_id, op1.operation_id);
    assert_eq!(
        ownership_for_op(env.state.store().as_ref(), op2).ownership_state,
        store::DownloadOwnershipState::Owned
    );
    assert_eq!(dl.inner.submitted().len(), 2);
    assert_eq!(dl.inner.task_snapshots().unwrap().len(), 1);
    let pending = env.state.store().load_pending(sub_id).unwrap();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].1.submitted_at.is_some());
}

struct AdmitSwitchingRouter {
    current: Mutex<Arc<dyn Downloader>>,
}

impl AdmitSwitchingRouter {
    fn new(initial: Arc<dyn Downloader>) -> Self {
        Self {
            current: Mutex::new(initial),
        }
    }

    fn switch_to(&self, next: Arc<dyn Downloader>) {
        *self.current.lock().unwrap() = next;
    }

    fn active(&self) -> Arc<dyn Downloader> {
        self.current.lock().unwrap().clone()
    }
}

impl Downloader for AdmitSwitchingRouter {
    fn submit_verified(
        &self,
        payload: &SubmitPayload,
        options: &SubmitOptions,
    ) -> Result<ClientSubmitResult, DownloaderError> {
        self.active().submit_verified(payload, options)
    }
    fn query_task_status(
        &self,
        info_hash: &str,
        ownership_tag: &str,
    ) -> Result<downloader::ClientTaskQuery, DownloaderError> {
        self.active().query_task_status(info_hash, ownership_tag)
    }
    fn completed_files(&self, t: &Torrent) -> Result<Vec<PathBuf>, DownloaderError> {
        self.active().completed_files(t)
    }
    fn delete_task(&self, info_hash: &str, delete_files: bool) -> Result<(), DownloaderError> {
        self.active().delete_task(info_hash, delete_files)
    }
    fn remove_owned(&self, t: &Torrent, delete_files: bool) -> Result<(), DownloaderError> {
        self.active().remove_owned(t, delete_files)
    }
    fn endpoint(&self) -> Option<String> {
        self.active().endpoint()
    }
    fn snapshot_client(&self) -> Result<Option<Arc<dyn Downloader>>, DownloaderError> {
        Ok(Some(self.active()))
    }
}

#[tokio::test]
async fn search_admit_rollback_targets_original_client_when_default_route_switches() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let t_bytes = minimal_torrent_bytes("Admit.DualRoute.S01E01.1080p.WEB-DL", 4096);
    let hash = torrent_info_hash(&t_bytes).unwrap();
    let srv = StubTorrentServer::start(t_bytes.clone());

    let a = Arc::new(
        MutatingAdmitDownloader::new(dir.path().join("stage-a")).with_endpoint("memory|dl-a"),
    );
    let b = Arc::new(
        MutatingAdmitDownloader::new(dir.path().join("stage-b")).with_endpoint("memory|dl-b"),
    );
    b.inner
        .submit_verified(
            &SubmitPayload::TorrentBytes {
                bytes: t_bytes,
                bytes_digest: "other-digest".into(),
                info_hash: hash.clone(),
            },
            &SubmitOptions {
                ownership_tag: "other-user".into(),
                ..SubmitOptions::default()
            },
        )
        .unwrap();

    let router = Arc::new(AdmitSwitchingRouter::new(a.clone()));
    let router_hook = router.clone();
    let b_hook = b.clone();
    *a.after_submit.lock().unwrap() = Some(Box::new(move || {
        router_hook.switch_to(b_hook);
    }));

    let enc = srv.url("admit-dual-s01e01.torrent");
    let html = nexus_row("Admit.DualRoute.S01E01.1080p.WEB-DL", &enc);
    let env = make_custom_env(&dir, &html, router.clone(), Some(srv.addr));
    seed_site(&env, "AdmitDualSite", &srv.url(""));
    let sub_id = create_tv_sub(&env, "Admit DualRoute", None, Some(2), true, None).await;
    *a.mutate_sub.lock().unwrap() = Some((env.state.store(), sub_id));

    let body = json!({ "subscribe_id": sub_id.to_string(), "enclosure": enc });
    let hdr = [("idempotency-key", "admit-rb-dual-1")];
    let (st1, b1) = post_json(&env, "/api/v1/search/admit", &hdr, body).await;
    assert_err(st1, &b1, StatusCode::CONFLICT, "subscription.changed");

    let op = find_admit_op(env.state.store().as_ref(), "admit-http:admit-rb-dual-1")
        .expect("initial admit op");
    assert!(
        b.query_task_status(&hash, "other-user")
            .unwrap()
            .owned_by_tag
    );
    assert!(
        !a.inner
            .query_task_status(&hash, &op.ownership_tag)
            .unwrap()
            .exists
    );
    assert_eq!(
        ownership_for_op(env.state.store().as_ref(), &op).ownership_state,
        store::DownloadOwnershipState::Deleted
    );
}

#[tokio::test]
async fn search_admit_replay_keeps_rejecting_persisted_foreign_and_broken_ownership() {
    for is_broken in [false, true] {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let name = if is_broken {
            "BrokenReplay"
        } else {
            "ForeignReplay"
        };
        let t_bytes = minimal_torrent_bytes(&format!("Admit.{name}.S01E01.1080p.WEB-DL"), 4096);
        let hash = torrent_info_hash(&t_bytes).unwrap();
        let srv = StubTorrentServer::start(t_bytes);
        let dl = Arc::new(MutatingAdmitDownloader::new(dir.path().join("stage")));
        *dl.delete_mode.lock().unwrap() = AdmitDeleteMode::FailKeepingTask;
        dl.fail_query.store(true, Ordering::SeqCst);

        let enc = srv.url(&format!("admit-{name}.torrent"));
        let html = nexus_row(&format!("Admit.{name}.S01E01.1080p.WEB-DL"), &enc);
        let env = make_custom_env(&dir, &html, dl.clone(), Some(srv.addr));
        seed_site(&env, &format!("AdmitSite{name}"), &srv.url(""));
        let sub_id = create_tv_sub(&env, &format!("Admit {name}"), None, Some(2), true, None).await;
        *dl.mutate_sub.lock().unwrap() = Some((env.state.store(), sub_id));

        let body = json!({ "subscribe_id": sub_id.to_string(), "enclosure": enc });
        let idem = format!("admit-rb-reject-{name}");
        let hdr = [("idempotency-key", idem.as_str())];
        let (st0, b0) = post_json(&env, "/api/v1/search/admit", &hdr, body.clone()).await;
        assert_err(st0, &b0, StatusCode::CONFLICT, "subscription.changed");

        set_sub_season(env.state.store().as_ref(), sub_id, 1);
        if is_broken {
            dl.force_broken.store(true, Ordering::SeqCst);
        } else {
            dl.inner.inject_foreign_hash(&hash);
        }
        dl.fail_query.store(false, Ordering::SeqCst);

        let (first_status, first_body) =
            post_json(&env, "/api/v1/search/admit", &hdr, body.clone()).await;
        let (second_status, second_body) =
            post_json(&env, "/api/v1/search/admit", &hdr, body).await;
        assert_eq!(first_status, StatusCode::BAD_REQUEST, "first={first_body}");
        assert_eq!(second_status, first_status, "second={second_body}");
        assert_eq!(second_body["error"]["code"], first_body["error"]["code"]);
        assert!(env.state.store().load_pending(sub_id).unwrap().is_empty());
    }
}
