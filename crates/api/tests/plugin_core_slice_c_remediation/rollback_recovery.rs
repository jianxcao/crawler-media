use super::*;

#[path = "rollback_recovery/recreate_tag.rs"]
mod recreate_tag;
#[path = "rollback_recovery/round11_intent.rs"]
mod round11_intent;
#[path = "rollback_recovery/round8.rs"]
mod round8;

#[derive(Clone, Copy)]
pub(super) enum DeleteMode {
    Normal,
    FailKeepingTask,
    TimeoutAfterDelete,
}

pub(super) struct MutatingManualDownloader {
    pub(super) inner: MemoryDownloader,
    pub(super) mutate_sub: Mutex<Option<(Arc<Store>, SubscribeId)>>,
    pub(super) delete_mode: Mutex<DeleteMode>,
    pub(super) fail_query: std::sync::atomic::AtomicBool,
    pub(super) force_broken: std::sync::atomic::AtomicBool,
    pub(super) endpoint_id: Option<String>,
    pub(super) after_submit: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl MutatingManualDownloader {
    pub(super) fn new(stage: PathBuf) -> Self {
        Self {
            inner: MemoryDownloader::new(stage),
            mutate_sub: Mutex::new(None),
            delete_mode: Mutex::new(DeleteMode::Normal),
            fail_query: std::sync::atomic::AtomicBool::new(false),
            force_broken: std::sync::atomic::AtomicBool::new(false),
            endpoint_id: None,
            after_submit: Mutex::new(None),
        }
    }

    pub(super) fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint_id = Some(endpoint.into());
        self
    }
}

impl Downloader for MutatingManualDownloader {
    fn submit_verified(
        &self,
        payload: &SubmitPayload,
        options: &SubmitOptions,
    ) -> Result<ClientSubmitResult, DownloaderError> {
        let res = self.inner.submit_verified(payload, options)?;
        if let Some((store, sub_id)) = self.mutate_sub.lock().unwrap().take() {
            set_sub_season(&store, sub_id, 3);
        }
        if let Some(hook) = self.after_submit.lock().unwrap().take() {
            hook();
        }
        Ok(res)
    }
    fn query_task_status(
        &self,
        info_hash: &str,
        ownership_tag: &str,
    ) -> Result<downloader::ClientTaskQuery, DownloaderError> {
        if self.fail_query.load(Ordering::SeqCst) {
            return Err(DownloaderError::Message("rpc query timeout".into()));
        }
        let mut q = self.inner.query_task_status(info_hash, ownership_tag)?;
        if self.force_broken.load(Ordering::SeqCst) && q.exists {
            q.broken = true;
        }
        Ok(q)
    }
    fn completed_files(&self, t: &Torrent) -> Result<Vec<PathBuf>, DownloaderError> {
        self.inner.completed_files(t)
    }
    fn endpoint(&self) -> Option<String> {
        self.endpoint_id.clone()
    }
    fn delete_task(&self, info_hash: &str, delete_files: bool) -> Result<(), DownloaderError> {
        match *self.delete_mode.lock().unwrap() {
            DeleteMode::Normal => self.inner.delete_task(info_hash, delete_files),
            DeleteMode::FailKeepingTask => {
                Err(DownloaderError::Message("simulated delete failure".into()))
            }
            DeleteMode::TimeoutAfterDelete => {
                self.inner.delete_task(info_hash, delete_files)?;
                self.fail_query.store(true, Ordering::SeqCst);
                Err(DownloaderError::Message("simulated delete timeout".into()))
            }
        }
    }
    fn remove_owned(&self, _: &Torrent, _: bool) -> Result<(), DownloaderError> {
        Err(DownloaderError::Message("unproven HTTP enclosure".into()))
    }
}

struct SwitchingRouterDownloader {
    current: Mutex<Arc<dyn Downloader>>,
    enable_snapshot: bool,
}

impl SwitchingRouterDownloader {
    fn new(initial: Arc<dyn Downloader>, enable_snapshot: bool) -> Self {
        Self {
            current: Mutex::new(initial),
            enable_snapshot,
        }
    }

    fn switch_to(&self, next: Arc<dyn Downloader>) {
        *self.current.lock().unwrap() = next;
    }

    fn active(&self) -> Arc<dyn Downloader> {
        self.current.lock().unwrap().clone()
    }
}

impl Downloader for SwitchingRouterDownloader {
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
    fn supports_labels(&self) -> bool {
        self.active().supports_labels()
    }
    fn submitted_task_instance_id(&self, info_hash: &str, ownership_tag: &str) -> Option<String> {
        self.active()
            .submitted_task_instance_id(info_hash, ownership_tag)
    }
    fn delete_task_instance(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        session_id: Option<&str>,
        delete_files: bool,
    ) -> Result<(), DownloaderError> {
        self.active()
            .delete_task_instance(info_hash, task_instance_id, session_id, delete_files)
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
        if self.enable_snapshot {
            Ok(Some(self.active()))
        } else {
            Ok(None)
        }
    }
}

fn ownership_for_op(
    store: &Store,
    op: &store::DownloadOperationRecord,
) -> store::DownloadOwnershipRecord {
    store
        .get_download_ownership(op.downloader_id.unwrap(), &op.ownership_tag)
        .unwrap()
        .expect("ownership row for operation")
}

fn find_manual_op(store: &Store, idem_key: &str) -> Option<store::DownloadOperationRecord> {
    let page = store
        .list_download_operations(&store::DownloadOperationFilter::default(), None, Some(50))
        .unwrap();
    page.items
        .into_iter()
        .find(|op| op.idempotency_key == idem_key)
}

#[tokio::test]
async fn manual_submit_rollback_delete_failure_preserves_ownership_and_replays_same_operation() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let t_bytes = minimal_torrent_bytes("Manual.FailRb.S01E01.1080p.WEB-DL", 4096);
    let expected_hash = torrent_info_hash(&t_bytes).unwrap();
    let srv = StubTorrentServer::start(t_bytes);
    let dl = Arc::new(MutatingManualDownloader::new(dir.path().join("stage")));
    *dl.delete_mode.lock().unwrap() = DeleteMode::FailKeepingTask;
    dl.fail_query.store(true, Ordering::SeqCst);

    let env = make_custom_env(&dir, "", dl.clone(), Some(srv.addr));
    let site_id = seed_site(&env, "ManualFailRbSite", &srv.url(""), "demo");
    let sub_id = create_sub(&env, "tv", "Manual FailRb").await;
    *dl.mutate_sub.lock().unwrap() = Some((env.state.store(), sub_id));

    let dl_url = srv.url("failrb-s01e01.torrent");
    let body = json!({
        "download_url": dl_url,
        "title": "Manual.FailRb.S01E01.1080p.WEB-DL",
        "site_id": site_id.to_string(),
        "subscribe_id": sub_id.to_string(),
    });
    let hdr = [("idempotency-key", "manual-rb-fail-1")];
    let (st1, b1) = post_json(&env, "/api/v1/downloaders/submit", &hdr, body.clone()).await;
    assert_err(st1, &b1, StatusCode::CONFLICT, "subscription.changed");

    let op1 = find_manual_op(env.state.store().as_ref(), "manual-http:manual-rb-fail-1")
        .expect("initial download operation");
    let own1 = ownership_for_op(env.state.store().as_ref(), &op1);
    assert_ne!(
        own1.ownership_state,
        store::DownloadOwnershipState::Deleted,
        "uncertain delete must never write Deleted"
    );
    assert_eq!(own1.operation_id, op1.operation_id);
    assert_eq!(own1.info_hash.as_deref(), Some(expected_hash.as_str()));
    assert!(env.state.store().load_pending(sub_id).unwrap().is_empty());

    // Restore original subscribe; while downloader query is still unreachable, replay is retryable.
    set_sub_season(env.state.store().as_ref(), sub_id, 1);
    let (st_unavail, b_unavail) =
        post_json(&env, "/api/v1/downloaders/submit", &hdr, body.clone()).await;
    assert_eq!(
        st_unavail,
        StatusCode::SERVICE_UNAVAILABLE,
        "unreachable downloader verification must return retryable 503: {b_unavail}"
    );
    let ops_unavail: Vec<_> = env
        .state
        .store()
        .list_download_operations(&store::DownloadOperationFilter::default(), None, Some(50))
        .unwrap()
        .items
        .into_iter()
        .filter(|op| op.idempotency_key == "manual-http:manual-rb-fail-1")
        .collect();
    assert_eq!(ops_unavail.len(), 1);

    // Downloader becomes queryable again; task is still present and owned -> reuse same op & task.
    dl.fail_query.store(false, Ordering::SeqCst);
    let (st2, b2) = post_json(&env, "/api/v1/downloaders/submit", &hdr, body).await;
    assert_ok(st2, &b2, StatusCode::OK);
    let ops_after: Vec<_> = env
        .state
        .store()
        .list_download_operations(&store::DownloadOperationFilter::default(), None, Some(50))
        .unwrap()
        .items
        .into_iter()
        .filter(|op| op.idempotency_key == "manual-http:manual-rb-fail-1")
        .collect();
    assert_eq!(
        ops_after.len(),
        1,
        "replay must reuse original operation instead of creating a new attempt"
    );
    assert_eq!(ops_after[0].operation_id, op1.operation_id);
    assert_eq!(dl.inner.submitted().len(), 1);
    assert_eq!(dl.inner.task_snapshots().unwrap().len(), 1);
    assert_eq!(env.state.store().load_pending(sub_id).unwrap().len(), 1);
    let own2 = ownership_for_op(env.state.store().as_ref(), &op1);
    assert_eq!(own2.ownership_state, store::DownloadOwnershipState::Owned);
    assert_eq!(own2.operation_id, op1.operation_id);
}

#[tokio::test]
async fn manual_submit_rollback_delete_timeout_when_remotely_deleted_resubmits_on_replay() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let t_bytes = minimal_torrent_bytes("Manual.TimeoutDel.S01E01.1080p.WEB-DL", 4096);
    let srv = StubTorrentServer::start(t_bytes);
    let dl = Arc::new(MutatingManualDownloader::new(dir.path().join("stage")));
    *dl.delete_mode.lock().unwrap() = DeleteMode::TimeoutAfterDelete;

    let env = make_custom_env(&dir, "", dl.clone(), Some(srv.addr));
    let site_id = seed_site(&env, "ManualTimeoutSite", &srv.url(""), "demo");
    let sub_id = create_sub(&env, "tv", "Manual TimeoutDel").await;
    *dl.mutate_sub.lock().unwrap() = Some((env.state.store(), sub_id));

    let dl_url = srv.url("timeout-s01e01.torrent");
    let body = json!({
        "download_url": dl_url,
        "title": "Manual.TimeoutDel.S01E01.1080p.WEB-DL",
        "site_id": site_id.to_string(),
        "subscribe_id": sub_id.to_string(),
    });
    let hdr = [("idempotency-key", "manual-rb-timeout-1")];
    let (st1, b1) = post_json(&env, "/api/v1/downloaders/submit", &hdr, body.clone()).await;
    assert_err(st1, &b1, StatusCode::CONFLICT, "subscription.changed");

    let op1 = find_manual_op(
        env.state.store().as_ref(),
        "manual-http:manual-rb-timeout-1",
    )
    .expect("initial op");
    assert_ne!(
        ownership_for_op(env.state.store().as_ref(), &op1).ownership_state,
        store::DownloadOwnershipState::Deleted
    );
    assert!(dl.inner.task_snapshots().unwrap().is_empty());

    // Downloader recovers; replay confirms remote task is gone -> marks op1 Deleted and resubmits.
    set_sub_season(env.state.store().as_ref(), sub_id, 1);
    dl.fail_query.store(false, Ordering::SeqCst);
    let (st2, b2) = post_json(&env, "/api/v1/downloaders/submit", &hdr, body).await;
    assert_ok(st2, &b2, StatusCode::OK);
    assert_eq!(
        ownership_for_op(env.state.store().as_ref(), &op1).ownership_state,
        store::DownloadOwnershipState::Deleted
    );
    let mut ops_timeout: Vec<_> = env
        .state
        .store()
        .list_download_operations(&store::DownloadOperationFilter::default(), None, Some(50))
        .unwrap()
        .items
        .into_iter()
        .filter(|op| op.idempotency_key == "manual-http:manual-rb-timeout-1")
        .collect();
    ops_timeout.sort_by_key(|op| op.attempt);
    assert_eq!(
        ops_timeout.len(),
        2,
        "re-submission must allocate attempt 1"
    );
    assert_eq!(ops_timeout[0].operation_id, op1.operation_id);
    assert_eq!(ops_timeout[0].attempt, 0);
    let op2 = &ops_timeout[1];
    assert_eq!(op2.attempt, 1);
    assert_ne!(op2.operation_id, op1.operation_id);
    assert_eq!(
        ownership_for_op(env.state.store().as_ref(), op2).ownership_state,
        store::DownloadOwnershipState::Owned
    );
    assert_eq!(dl.inner.submitted().len(), 2);
    assert_eq!(dl.inner.task_snapshots().unwrap().len(), 1);
    assert_eq!(env.state.store().load_pending(sub_id).unwrap().len(), 1);
}

#[tokio::test]
async fn manual_submit_rollback_preserves_previously_owned_task() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let t_bytes = minimal_torrent_bytes("Manual.AlreadyOwned.S01E01.1080p.WEB-DL", 4096);
    let expected_hash = torrent_info_hash(&t_bytes).unwrap();
    let srv = StubTorrentServer::start(t_bytes);
    let dl = Arc::new(MutatingManualDownloader::new(dir.path().join("stage")));

    let env = make_custom_env(&dir, "", dl.clone(), Some(srv.addr));
    let site_id = seed_site(&env, "ManualOwnedSite", &srv.url(""), "demo");
    let sub1 = create_sub(&env, "tv", "Manual AlreadyOwned").await;
    let sub2 = create_sub(&env, "tv", "Manual AlreadyOwned").await;
    let dl_url = srv.url("already-owned.torrent");

    // First submit succeeds and owns the task.
    let body1 = json!({
        "download_url": dl_url,
        "title": "Manual.AlreadyOwned.S01E01.1080p.WEB-DL",
        "site_id": site_id.to_string(),
        "subscribe_id": sub1.to_string(),
    });
    let (st_seed, b_seed) = post_json(
        &env,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", "manual-seed-owned-1")],
        body1,
    )
    .await;
    assert_ok(st_seed, &b_seed, StatusCode::OK);
    let seed_op = find_manual_op(
        env.state.store().as_ref(),
        "manual-http:manual-seed-owned-1",
    )
    .expect("seed op");

    // Second submit on sub2 reuses the owned task (already_owned=true), then hits 409 race.
    *dl.mutate_sub.lock().unwrap() = Some((env.state.store(), sub2));
    let body2 = json!({
        "download_url": dl_url,
        "title": "Manual.AlreadyOwned.S01E01.1080p.WEB-DL",
        "site_id": site_id.to_string(),
        "subscribe_id": sub2.to_string(),
    });
    let (st_race, b_race) = post_json(
        &env,
        "/api/v1/downloaders/submit",
        &[("idempotency-key", "manual-race-owned-2")],
        body2,
    )
    .await;
    assert_err(
        st_race,
        &b_race,
        StatusCode::CONFLICT,
        "subscription.changed",
    );
    assert!(dl.inner.deleted_tasks().is_empty());
    assert_eq!(dl.inner.task_snapshots().unwrap().len(), 1);
    let own = ownership_for_op(env.state.store().as_ref(), &seed_op);
    assert_eq!(own.ownership_state, store::DownloadOwnershipState::Owned);
    assert_eq!(own.info_hash.as_deref(), Some(expected_hash.as_str()));
}

fn seed_other_user_task(dl: &MemoryDownloader, bytes: &[u8], hash: &str, tag: &str) {
    let payload = SubmitPayload::TorrentBytes {
        bytes: bytes.to_vec(),
        bytes_digest: "other-digest".into(),
        info_hash: hash.to_string(),
    };
    let opts = SubmitOptions {
        ownership_tag: tag.to_string(),
        ..SubmitOptions::default()
    };
    let res = dl.submit_verified(&payload, &opts).unwrap();
    assert!(matches!(res, ClientSubmitResult::Added { .. }));
}

#[tokio::test]
async fn manual_submit_rollback_targets_original_client_when_default_route_switches() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let t_bytes = minimal_torrent_bytes("Manual.DualRoute.S01E01.1080p.WEB-DL", 4096);
    let hash = torrent_info_hash(&t_bytes).unwrap();
    let srv = StubTorrentServer::start(t_bytes.clone());

    let a = Arc::new(
        MutatingManualDownloader::new(dir.path().join("stage-a")).with_endpoint("memory|dl-a"),
    );
    let b = Arc::new(
        MutatingManualDownloader::new(dir.path().join("stage-b")).with_endpoint("memory|dl-b"),
    );
    seed_other_user_task(&b.inner, &t_bytes, &hash, "other-user");

    let router = Arc::new(SwitchingRouterDownloader::new(a.clone(), true));
    let router_hook = router.clone();
    let b_hook = b.clone();
    *a.after_submit.lock().unwrap() = Some(Box::new(move || {
        router_hook.switch_to(b_hook);
    }));

    let env = make_custom_env(&dir, "", router.clone(), Some(srv.addr));
    let site_id = seed_site(&env, "ManualDualSite", &srv.url(""), "demo");
    let sub_id = create_sub(&env, "tv", "Manual DualRoute").await;
    *a.mutate_sub.lock().unwrap() = Some((env.state.store(), sub_id));

    let body = json!({
        "download_url": srv.url("dual-route.torrent"),
        "title": "Manual.DualRoute.S01E01.1080p.WEB-DL",
        "site_id": site_id.to_string(),
        "subscribe_id": sub_id.to_string(),
    });
    let hdr = [("idempotency-key", "manual-rb-dual-1")];
    let (status, resp) = post_json(&env, "/api/v1/downloaders/submit", &hdr, body).await;
    assert_err(status, &resp, StatusCode::CONFLICT, "subscription.changed");

    let op = find_manual_op(env.state.store().as_ref(), "manual-http:manual-rb-dual-1")
        .expect("initial op");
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
async fn manual_submit_rollback_refuses_delete_when_endpoint_changed_without_original_connection() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let t_bytes = minimal_torrent_bytes("Manual.NoSnapSwitch.S01E01.1080p.WEB-DL", 4096);
    let hash = torrent_info_hash(&t_bytes).unwrap();
    let srv = StubTorrentServer::start(t_bytes.clone());

    let a = Arc::new(
        MutatingManualDownloader::new(dir.path().join("stage-a")).with_endpoint("memory|dl-a"),
    );
    let b = Arc::new(
        MutatingManualDownloader::new(dir.path().join("stage-b")).with_endpoint("memory|dl-b"),
    );
    seed_other_user_task(&b.inner, &t_bytes, &hash, "other-user");

    let router = Arc::new(SwitchingRouterDownloader::new(a.clone(), false));
    let router_hook = router.clone();
    let b_hook = b.clone();
    *a.after_submit.lock().unwrap() = Some(Box::new(move || {
        router_hook.switch_to(b_hook);
    }));

    let env = make_custom_env(&dir, "", router.clone(), Some(srv.addr));
    let site_id = seed_site(&env, "ManualNoSnapSite", &srv.url(""), "demo");
    let sub_id = create_sub(&env, "tv", "Manual NoSnap").await;
    *a.mutate_sub.lock().unwrap() = Some((env.state.store(), sub_id));

    let body = json!({
        "download_url": srv.url("nosnap.torrent"),
        "title": "Manual.NoSnapSwitch.S01E01.1080p.WEB-DL",
        "site_id": site_id.to_string(),
        "subscribe_id": sub_id.to_string(),
    });
    let hdr = [("idempotency-key", "manual-rb-nosnap-1")];
    let (status, resp) = post_json(&env, "/api/v1/downloaders/submit", &hdr, body.clone()).await;
    assert_err(status, &resp, StatusCode::CONFLICT, "subscription.changed");

    let op = find_manual_op(env.state.store().as_ref(), "manual-http:manual-rb-nosnap-1")
        .expect("initial op");
    assert!(
        b.query_task_status(&hash, "other-user")
            .unwrap()
            .owned_by_tag
    );
    assert!(
        a.inner
            .query_task_status(&hash, &op.ownership_tag)
            .unwrap()
            .owned_by_tag
    );
    assert_eq!(
        ownership_for_op(env.state.store().as_ref(), &op).ownership_state,
        store::DownloadOwnershipState::Unproven
    );

    // While default route still points at B, replay must not query B or mark Deleted.
    set_sub_season(env.state.store().as_ref(), sub_id, 1);
    let (st_b, _) = post_json(&env, "/api/v1/downloaders/submit", &hdr, body.clone()).await;
    assert_eq!(st_b, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        b.query_task_status(&hash, "other-user")
            .unwrap()
            .owned_by_tag
    );
    assert_eq!(
        ownership_for_op(env.state.store().as_ref(), &op).ownership_state,
        store::DownloadOwnershipState::Unproven
    );

    // Once route returns to A, replay verifies A's task and succeeds cleanly.
    router.switch_to(a.clone());
    let (st_ok, b_ok) = post_json(&env, "/api/v1/downloaders/submit", &hdr, body).await;
    assert_ok(st_ok, &b_ok, StatusCode::OK);
    assert_eq!(env.state.store().load_pending(sub_id).unwrap().len(), 1);
    assert_eq!(
        ownership_for_op(env.state.store().as_ref(), &op).ownership_state,
        store::DownloadOwnershipState::Owned
    );
}

#[tokio::test]
async fn manual_submit_rollback_does_not_delete_replaced_foreign_task_on_same_endpoint() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let t_bytes = minimal_torrent_bytes("Manual.Replaced.S01E01.1080p.WEB-DL", 4096);
    let hash = torrent_info_hash(&t_bytes).unwrap();
    let srv = StubTorrentServer::start(t_bytes.clone());

    let dl = Arc::new(
        MutatingManualDownloader::new(dir.path().join("stage")).with_endpoint("memory|dl-a"),
    );
    let dl_hook = dl.clone();
    let bytes_hook = t_bytes.clone();
    let hash_hook = hash.clone();
    *dl.after_submit.lock().unwrap() = Some(Box::new(move || {
        dl_hook.inner.delete_task(&hash_hook, false).unwrap();
        seed_other_user_task(&dl_hook.inner, &bytes_hook, &hash_hook, "other-user");
    }));

    let env = make_custom_env(&dir, "", dl.clone(), Some(srv.addr));
    let site_id = seed_site(&env, "ManualReplacedSite", &srv.url(""), "demo");
    let sub_id = create_sub(&env, "tv", "Manual Replaced").await;
    *dl.mutate_sub.lock().unwrap() = Some((env.state.store(), sub_id));

    let body = json!({
        "download_url": srv.url("replaced.torrent"),
        "title": "Manual.Replaced.S01E01.1080p.WEB-DL",
        "site_id": site_id.to_string(),
        "subscribe_id": sub_id.to_string(),
    });
    let hdr = [("idempotency-key", "manual-rb-replaced-1")];
    let (status, resp) = post_json(&env, "/api/v1/downloaders/submit", &hdr, body.clone()).await;
    assert_err(status, &resp, StatusCode::CONFLICT, "subscription.changed");

    let op = find_manual_op(
        env.state.store().as_ref(),
        "manual-http:manual-rb-replaced-1",
    )
    .expect("initial op");
    assert!(
        dl.inner
            .query_task_status(&hash, "other-user")
            .unwrap()
            .owned_by_tag
    );
    assert_eq!(
        ownership_for_op(env.state.store().as_ref(), &op).ownership_state,
        store::DownloadOwnershipState::Foreign
    );

    // Immediate Foreign classification must keep rejecting on subsequent replays.
    set_sub_season(env.state.store().as_ref(), sub_id, 1);
    let (first_st, first_b) =
        post_json(&env, "/api/v1/downloaders/submit", &hdr, body.clone()).await;
    let (second_st, second_b) = post_json(&env, "/api/v1/downloaders/submit", &hdr, body).await;
    assert_eq!(first_st, StatusCode::BAD_REQUEST);
    assert_eq!(second_st, first_st);
    assert_eq!(second_b["error"]["code"], first_b["error"]["code"]);
    assert!(env.state.store().load_pending(sub_id).unwrap().is_empty());
}

#[tokio::test]
async fn manual_submit_replay_keeps_rejecting_persisted_foreign_and_broken_ownership() {
    for (is_broken, classify_on_rollback) in [(false, false), (true, false), (true, true)] {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let name = match (is_broken, classify_on_rollback) {
            (false, _) => "ForeignReplay",
            (true, false) => "BrokenReplay",
            (true, true) => "BrokenImmediate",
        };
        let t_bytes = minimal_torrent_bytes(&format!("Manual.{name}.S01E01.1080p.WEB-DL"), 4096);
        let hash = torrent_info_hash(&t_bytes).unwrap();
        let srv = StubTorrentServer::start(t_bytes);
        let dl = Arc::new(MutatingManualDownloader::new(dir.path().join("stage")));
        *dl.delete_mode.lock().unwrap() = DeleteMode::FailKeepingTask;
        if classify_on_rollback {
            dl.force_broken.store(true, Ordering::SeqCst);
        } else {
            dl.fail_query.store(true, Ordering::SeqCst);
        }

        let env = make_custom_env(&dir, "", dl.clone(), Some(srv.addr));
        let site_id = seed_site(&env, &format!("Site{name}"), &srv.url(""), "demo");
        let sub_id = create_sub(&env, "tv", &format!("Manual {name}")).await;
        *dl.mutate_sub.lock().unwrap() = Some((env.state.store(), sub_id));

        let body = json!({
            "download_url": srv.url(&format!("{name}.torrent")),
            "title": format!("Manual.{name}.S01E01.1080p.WEB-DL"),
            "site_id": site_id.to_string(),
            "subscribe_id": sub_id.to_string(),
        });
        let idem = format!("manual-rb-reject-{name}");
        let hdr = [("idempotency-key", idem.as_str())];
        let (st0, b0) = post_json(&env, "/api/v1/downloaders/submit", &hdr, body.clone()).await;
        assert_err(st0, &b0, StatusCode::CONFLICT, "subscription.changed");

        set_sub_season(env.state.store().as_ref(), sub_id, 1);
        if !classify_on_rollback {
            if is_broken {
                dl.force_broken.store(true, Ordering::SeqCst);
            } else {
                dl.inner.inject_foreign_hash(&hash);
            }
            dl.fail_query.store(false, Ordering::SeqCst);
        }

        let (first_status, first_body) =
            post_json(&env, "/api/v1/downloaders/submit", &hdr, body.clone()).await;
        let (second_status, second_body) =
            post_json(&env, "/api/v1/downloaders/submit", &hdr, body).await;
        assert_eq!(first_status, StatusCode::BAD_REQUEST, "first={first_body}");
        assert_eq!(second_status, first_status, "second={second_body}");
        assert_eq!(second_body["error"]["code"], first_body["error"]["code"]);
        assert!(env.state.store().load_pending(sub_id).unwrap().is_empty());
    }
}
