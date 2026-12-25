use super::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

#[path = "round8/round10.rs"]
mod round10;
#[path = "round8/round9.rs"]
mod round9;

struct LabellessDownloader {
    inner: MemoryDownloader,
    endpoint_id: String,
    expose_instance_ids: bool,
    next_id: AtomicU64,
    active_ids: Mutex<HashMap<String, String>>,
    submitted_ids: Mutex<HashMap<String, (String, String)>>,
    deleted_instances: Mutex<Vec<String>>,
    mutate_sub: Mutex<Option<(Arc<Store>, SubscribeId)>>,
    after_submit: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl LabellessDownloader {
    fn new(stage: PathBuf, endpoint: &str, expose_instance_ids: bool) -> Self {
        Self {
            inner: MemoryDownloader::new(stage),
            endpoint_id: endpoint.to_string(),
            expose_instance_ids,
            next_id: AtomicU64::new(1),
            active_ids: Mutex::new(HashMap::new()),
            submitted_ids: Mutex::new(HashMap::new()),
            deleted_instances: Mutex::new(Vec::new()),
            mutate_sub: Mutex::new(None),
            after_submit: Mutex::new(None),
        }
    }

    fn replace_task_with_other_user(&self, bytes: &[u8], hash: &str) {
        let norm = hash.trim().to_ascii_lowercase();
        let _ = self.inner.delete_task(&norm, false);
        seed_other_user_task(&self.inner, bytes, &norm, "other-user");
        let new_id = self.next_id.fetch_add(1, Ordering::SeqCst).to_string();
        self.active_ids.lock().unwrap().insert(norm, new_id);
    }

    fn remove_remote_task(&self, hash: &str) {
        let norm = hash.trim().to_ascii_lowercase();
        let _ = self.inner.delete_task(&norm, false);
        self.active_ids.lock().unwrap().remove(&norm);
    }
}

impl Downloader for LabellessDownloader {
    fn supports_labels(&self) -> bool {
        false
    }

    fn submit_verified(
        &self,
        payload: &SubmitPayload,
        options: &SubmitOptions,
    ) -> Result<ClientSubmitResult, DownloaderError> {
        let res = self.inner.submit_verified(payload, options)?;
        if let ClientSubmitResult::Added { ref info_hash, .. } = res {
            let norm = info_hash.trim().to_ascii_lowercase();
            let id = self.next_id.fetch_add(1, Ordering::SeqCst).to_string();
            self.active_ids
                .lock()
                .unwrap()
                .insert(norm.clone(), id.clone());
            self.submitted_ids
                .lock()
                .unwrap()
                .insert(options.ownership_tag.clone(), (norm, id));
        }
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
        let mut q = self.inner.query_task_status(info_hash, ownership_tag)?;
        q.owned_by_tag = false;
        if q.exists && self.expose_instance_ids {
            let norm = info_hash.trim().to_ascii_lowercase();
            q.task_instance_id = self.active_ids.lock().unwrap().get(&norm).cloned();
        }
        Ok(q)
    }

    fn submitted_task_instance_id(&self, info_hash: &str, ownership_tag: &str) -> Option<String> {
        if !self.expose_instance_ids {
            return None;
        }
        let norm = info_hash.trim().to_ascii_lowercase();
        let map = self.submitted_ids.lock().unwrap();
        let (h, id) = map.get(ownership_tag)?;
        (*h == norm).then(|| id.clone())
    }

    fn delete_task_instance(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        _session_id: Option<&str>,
        delete_files: bool,
    ) -> Result<(), DownloaderError> {
        if !self.expose_instance_ids {
            return Err(DownloaderError::Message(
                "delete_task_instance not supported".into(),
            ));
        }
        let norm = info_hash.trim().to_ascii_lowercase();
        self.deleted_instances
            .lock()
            .unwrap()
            .push(task_instance_id.to_string());
        let matches = self
            .active_ids
            .lock()
            .unwrap()
            .get(&norm)
            .is_some_and(|cur| cur == task_instance_id);
        if matches {
            self.active_ids.lock().unwrap().remove(&norm);
            self.inner.delete_task(&norm, delete_files)?;
        }
        Ok(())
    }

    fn delete_task(&self, info_hash: &str, delete_files: bool) -> Result<(), DownloaderError> {
        let norm = info_hash.trim().to_ascii_lowercase();
        self.active_ids.lock().unwrap().remove(&norm);
        self.inner.delete_task(&norm, delete_files)
    }

    fn completed_files(&self, t: &Torrent) -> Result<Vec<PathBuf>, DownloaderError> {
        self.inner.completed_files(t)
    }

    fn endpoint(&self) -> Option<String> {
        Some(self.endpoint_id.clone())
    }
}

#[tokio::test]
async fn labelless_rollback_preserves_replaced_task_without_instance_id_and_recovers_when_absent() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let t_bytes = minimal_torrent_bytes("Labelless.NoId.S01E01.1080p.WEB-DL", 4096);
    let hash = torrent_info_hash(&t_bytes).unwrap();
    let srv = StubTorrentServer::start(t_bytes.clone());

    let dl = Arc::new(LabellessDownloader::new(
        dir.path().join("stage"),
        "transmission|http://old-tr:9091",
        false,
    ));
    let dl_hook = dl.clone();
    let bytes_hook = t_bytes.clone();
    let hash_hook = hash.clone();
    *dl.after_submit.lock().unwrap() = Some(Box::new(move || {
        dl_hook.replace_task_with_other_user(&bytes_hook, &hash_hook);
    }));

    let env = make_custom_env(&dir, "", dl.clone(), Some(srv.addr));
    let site_id = seed_site(&env, "LabellessNoIdSite", &srv.url(""), "demo");
    let sub_id = create_sub(&env, "tv", "Labelless NoId").await;
    *dl.mutate_sub.lock().unwrap() = Some((env.state.store(), sub_id));

    let body = json!({
        "download_url": srv.url("labelless-noid.torrent"),
        "title": "Labelless.NoId.S01E01.1080p.WEB-DL",
        "site_id": site_id.to_string(),
        "subscribe_id": sub_id.to_string(),
    });
    let hdr = [("idempotency-key", "labelless-rb-noid-1")];
    let (status, resp) = post_json(&env, "/api/v1/downloaders/submit", &hdr, body.clone()).await;
    assert_err(status, &resp, StatusCode::CONFLICT, "subscription.changed");

    let op = find_manual_op(
        env.state.store().as_ref(),
        "manual-http:labelless-rb-noid-1",
    )
    .expect("initial op");
    assert!(
        dl.query_task_status(&hash, &op.ownership_tag)
            .unwrap()
            .exists,
        "replacement task must not be deleted"
    );
    assert_eq!(
        ownership_for_op(env.state.store().as_ref(), &op).ownership_state,
        store::DownloadOwnershipState::Unproven
    );
    assert!(env.state.store().load_pending(sub_id).unwrap().is_empty());

    // Replay while replacement task exists on same endpoint: must stay retryable and never claim.
    set_sub_season(env.state.store().as_ref(), sub_id, 1);
    let (st_retry, _) = post_json(&env, "/api/v1/downloaders/submit", &hdr, body.clone()).await;
    assert_eq!(st_retry, StatusCode::SERVICE_UNAVAILABLE);
    assert!(env.state.store().load_pending(sub_id).unwrap().is_empty());
    assert_eq!(
        ownership_for_op(env.state.store().as_ref(), &op).ownership_state,
        store::DownloadOwnershipState::Unproven
    );

    // Once remote task is truly gone, replay confirms Deleted and resubmits cleanly.
    dl.remove_remote_task(&hash);
    let (st_ok, b_ok) = post_json(&env, "/api/v1/downloaders/submit", &hdr, body).await;
    assert_ok(st_ok, &b_ok, StatusCode::OK);
    assert_eq!(
        ownership_for_op(env.state.store().as_ref(), &op).ownership_state,
        store::DownloadOwnershipState::Deleted
    );
    assert_eq!(env.state.store().load_pending(sub_id).unwrap().len(), 1);
}

#[tokio::test]
async fn labelless_rollback_with_instance_id_protects_replaced_task_and_deletes_matching_instance()
{
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let t_bytes = minimal_torrent_bytes("Labelless.Inst.S01E01.1080p.WEB-DL", 4096);
    let hash = torrent_info_hash(&t_bytes).unwrap();
    let srv = StubTorrentServer::start(t_bytes.clone());

    // Case 1: task replaced by another instance ID -> must NOT delete replacement, must NOT write Deleted.
    let dl = Arc::new(LabellessDownloader::new(
        dir.path().join("stage-1"),
        "transmission|http://old-tr:9091",
        true,
    ));
    let dl_hook = dl.clone();
    let bytes_hook = t_bytes.clone();
    let hash_hook = hash.clone();
    *dl.after_submit.lock().unwrap() = Some(Box::new(move || {
        dl_hook.replace_task_with_other_user(&bytes_hook, &hash_hook);
    }));

    let env = make_custom_env(&dir, "", dl.clone(), Some(srv.addr));
    let site_id = seed_site(&env, "LabellessInstSite", &srv.url(""), "demo");
    let sub_id = create_sub(&env, "tv", "Labelless Inst").await;
    *dl.mutate_sub.lock().unwrap() = Some((env.state.store(), sub_id));

    let body = json!({
        "download_url": srv.url("labelless-inst.torrent"),
        "title": "Labelless.Inst.S01E01.1080p.WEB-DL",
        "site_id": site_id.to_string(),
        "subscribe_id": sub_id.to_string(),
    });
    let hdr = [("idempotency-key", "labelless-rb-inst-replaced")];
    let (status, resp) = post_json(&env, "/api/v1/downloaders/submit", &hdr, body.clone()).await;
    assert_err(status, &resp, StatusCode::CONFLICT, "subscription.changed");

    let op = find_manual_op(
        env.state.store().as_ref(),
        "manual-http:labelless-rb-inst-replaced",
    )
    .expect("initial op");
    let q = dl.query_task_status(&hash, &op.ownership_tag).unwrap();
    assert!(q.exists, "replacement task must survive rollback");
    assert_eq!(q.task_instance_id.as_deref(), Some("2"));
    assert_eq!(
        ownership_for_op(env.state.store().as_ref(), &op).ownership_state,
        store::DownloadOwnershipState::Foreign
    );
    assert!(dl.deleted_instances.lock().unwrap().is_empty());

    // Replay must reject Foreign and keep pending empty.
    set_sub_season(env.state.store().as_ref(), sub_id, 1);
    let (st_rep, _) = post_json(&env, "/api/v1/downloaders/submit", &hdr, body).await;
    assert_eq!(st_rep, StatusCode::BAD_REQUEST);
    assert!(env.state.store().load_pending(sub_id).unwrap().is_empty());

    // Case 2: same instance ID still live -> rollback deletes bound instance and marks Deleted.
    let dir2 = tempfile::tempdir_in("/tmp").unwrap();
    let dl2 = Arc::new(LabellessDownloader::new(
        dir2.path().join("stage-2"),
        "transmission|http://old-tr:9091",
        true,
    ));
    let env2 = make_custom_env(&dir2, "", dl2.clone(), Some(srv.addr));
    let site_id2 = seed_site(&env2, "LabellessInstSite2", &srv.url(""), "demo");
    let sub_id2 = create_sub(&env2, "tv", "Labelless Inst").await;
    *dl2.mutate_sub.lock().unwrap() = Some((env2.state.store(), sub_id2));

    let body2 = json!({
        "download_url": srv.url("labelless-inst-ok.torrent"),
        "title": "Labelless.Inst.S01E01.1080p.WEB-DL",
        "site_id": site_id2.to_string(),
        "subscribe_id": sub_id2.to_string(),
    });
    let hdr2 = [("idempotency-key", "labelless-rb-inst-ok")];
    let (st2, b2) = post_json(&env2, "/api/v1/downloaders/submit", &hdr2, body2).await;
    assert_err(st2, &b2, StatusCode::CONFLICT, "subscription.changed");
    let op2 = find_manual_op(
        env2.state.store().as_ref(),
        "manual-http:labelless-rb-inst-ok",
    )
    .expect("op2");
    assert!(
        !dl2.query_task_status(&hash, &op2.ownership_tag)
            .unwrap()
            .exists
    );
    assert_eq!(dl2.deleted_instances.lock().unwrap().as_slice(), &["1"]);
    assert_eq!(
        ownership_for_op(env2.state.store().as_ref(), &op2).ownership_state,
        store::DownloadOwnershipState::Deleted
    );
}

struct UnknownAfterAddDownloader {
    inner: MemoryDownloader,
    endpoint_id: String,
    return_unknown: std::sync::atomic::AtomicBool,
    fail_query: std::sync::atomic::AtomicBool,
}

impl UnknownAfterAddDownloader {
    fn new(stage: PathBuf, endpoint: &str) -> Self {
        Self {
            inner: MemoryDownloader::new(stage),
            endpoint_id: endpoint.to_string(),
            return_unknown: std::sync::atomic::AtomicBool::new(true),
            fail_query: std::sync::atomic::AtomicBool::new(true),
        }
    }
}

impl Downloader for UnknownAfterAddDownloader {
    fn submit_verified(
        &self,
        payload: &SubmitPayload,
        options: &SubmitOptions,
    ) -> Result<ClientSubmitResult, DownloaderError> {
        let res = self.inner.submit_verified(payload, options)?;
        if self.return_unknown.load(Ordering::SeqCst) {
            return Ok(ClientSubmitResult::UnknownOutcome {
                reason: "simulated post-send disconnect".into(),
                receipt: None,
            });
        }
        Ok(res)
    }
    fn query_task_status(
        &self,
        info_hash: &str,
        ownership_tag: &str,
    ) -> Result<downloader::ClientTaskQuery, DownloaderError> {
        if self.fail_query.load(Ordering::SeqCst) {
            return Err(DownloaderError::Message(
                "simulated transient query error".into(),
            ));
        }
        self.inner.query_task_status(info_hash, ownership_tag)
    }
    fn completed_files(&self, t: &Torrent) -> Result<Vec<PathBuf>, DownloaderError> {
        self.inner.completed_files(t)
    }
    fn delete_task(&self, info_hash: &str, delete_files: bool) -> Result<(), DownloaderError> {
        self.inner.delete_task(info_hash, delete_files)
    }
    fn endpoint(&self) -> Option<String> {
        Some(self.endpoint_id.clone())
    }
}

fn seed_submitting_boost_op(
    store: &Store,
    site_id: domain::SiteId,
    dl_id: Option<domain::DownloaderId>,
    now: i64,
) -> String {
    let sub_op_id = domain::PluginOperationId::new().to_string();
    let sub_hash = "1111111111111111111111111111111111111111";
    store
        .accept_download_operation(&store::AcceptDownloadOperationInput {
            operation_id: sub_op_id.clone(),
            idempotency_key: "submitting-ep-1".into(),
            source_kind: "boost".into(),
            subscribe_id: None,
            plugin_id: Some("builtin.boost".into()),
            subject: "system".into(),
            cause_id: "c1".into(),
            site_id: Some(site_id),
            downloader_id: dl_id,
            endpoint_fingerprint: Some("memory|dl-a".into()),
            enclosure: "https://example.invalid/boost.torrent".into(),
            ownership_tag: format!("cm-op:{sub_op_id}"),
            info_hash: Some(sub_hash.into()),
            bytes_digest: Some("bd-1".into()),
            verified_bytes: Some(1024),
            request_digest: "d1".into(),
            now_utc: now,
        })
        .unwrap();
    let prov = store
        .reserve_boost_provisional(&store::ReserveBoostProvisionalInput {
            reservation_id: "res-ep-1".into(),
            operation_id: sub_op_id.clone(),
            quota_key: "q1".into(),
            plugin_id: "builtin.boost".into(),
            site_id: Some(site_id),
            downloader_id: dl_id.unwrap(),
            info_hash: Some(sub_hash.into()),
            estimated_bytes: 1024,
            expires_at: Some(now + 3600),
            now_utc: now,
        })
        .unwrap();
    store
        .commit_boost_final_reservation(&store::CommitBoostFinalInput {
            operation_id: sub_op_id.clone(),
            expected_reservation_revision: prov.revision,
            info_hash: sub_hash.into(),
            bytes_digest: "bd-1".into(),
            verified_bytes: 1024,
            disk_headroom_bytes: u64::MAX,
            disk_observation: store.observe_boost_disk(dl_id.unwrap()).unwrap(),
            budget_bytes: 10_000,
            max_add_per_hour: None,
            max_active: None,
            endpoint_fingerprint: None,
            submit_tags: None,
            requested_paused: None,
            mark_operation_submitting: true,
            now_utc: now,
        })
        .unwrap();
    sub_op_id
}

#[tokio::test]
async fn unknown_on_changed_endpoint_waits_for_original_endpoint_and_preserves_submitting_state() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let t_bytes = minimal_torrent_bytes("Reconcile.Endpoint.S01E01.1080p.WEB-DL", 4096);
    let hash = torrent_info_hash(&t_bytes).unwrap();
    let srv = StubTorrentServer::start(t_bytes.clone());

    let a = Arc::new(UnknownAfterAddDownloader::new(
        dir.path().join("stage-a"),
        "memory|dl-a",
    ));
    let b = Arc::new(
        MutatingManualDownloader::new(dir.path().join("stage-b")).with_endpoint("memory|dl-b"),
    );
    let router = Arc::new(SwitchingRouterDownloader::new(a.clone(), true));

    let env = make_custom_env(&dir, "", router.clone(), Some(srv.addr));
    let site_id = seed_site(&env, "ReconcileEpSite", &srv.url(""), "demo");
    let sub_id = create_sub(&env, "tv", "Reconcile Endpoint").await;

    let body = json!({
        "download_url": srv.url("reconcile-ep.torrent"),
        "title": "Reconcile.Endpoint.S01E01.1080p.WEB-DL",
        "site_id": site_id.to_string(),
        "subscribe_id": sub_id.to_string(),
    });
    let hdr = [("idempotency-key", "reconcile-unknown-ep-1")];
    let (st, resp) = post_json(&env, "/api/v1/downloaders/submit", &hdr, body).await;
    assert!(
        st == StatusCode::OK || st == StatusCode::ACCEPTED,
        "unexpected status {st}: {resp}"
    );

    let op = find_manual_op(
        env.state.store().as_ref(),
        "manual-http:reconcile-unknown-ep-1",
    )
    .expect("unknown op");
    assert_eq!(op.state, store::DownloadOperationState::Unknown);
    assert_eq!(op.endpoint_fingerprint.as_deref(), Some("memory|dl-a"));

    // Seed a Submitting operation + boost reservation bound to A for startup recovery check.
    let now = store::unix_now();
    let sub_op_id =
        seed_submitting_boost_op(env.state.store().as_ref(), site_id, op.downloader_id, now);

    let own_before = ownership_for_op(env.state.store().as_ref(), &op);
    assert_eq!(
        own_before.ownership_state,
        store::DownloadOwnershipState::Unproven
    );

    // Switch default route to empty B: reconcile must leave both Unknown and Submitting unresolved.
    router.switch_to(b.clone());
    api::plugins::reconcile_pending(&env.state, now + 10).unwrap();
    let op_after_b_empty = env
        .state
        .store()
        .get_download_operation(&op.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        op_after_b_empty.state,
        store::DownloadOperationState::Unknown
    );
    assert_eq!(
        ownership_for_op(env.state.store().as_ref(), &op).revision,
        own_before.revision,
        "reconcile against B must not mutate A's ownership record"
    );
    let sub_after_b_empty = env
        .state
        .store()
        .get_download_operation(&sub_op_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        sub_after_b_empty.state,
        store::DownloadOperationState::Submitting
    );
    let res_after_b = env
        .state
        .store()
        .get_boost_reservation_by_operation(&sub_op_id)
        .unwrap()
        .unwrap();
    assert_eq!(res_after_b.stage, store::BoostReservationStage::Final);

    // Seed foreign task on B with same hash: reconcile must STILL refuse to touch A's operations.
    seed_other_user_task(&b.inner, &t_bytes, &hash, "other-user");
    api::plugins::reconcile_pending(&env.state, now + 20).unwrap();
    let op_after_b_foreign = env
        .state
        .store()
        .get_download_operation(&op.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        op_after_b_foreign.state,
        store::DownloadOperationState::Unknown
    );
    assert_eq!(
        ownership_for_op(env.state.store().as_ref(), &op).revision,
        own_before.revision
    );

    // Switch back to A: Unknown reconciles to Submitted (task exists on A), Submitting reconciles to Failed (absent on A).
    a.fail_query.store(false, Ordering::SeqCst);
    router.switch_to(a.clone());
    api::plugins::reconcile_pending(&env.state, now + 30).unwrap();
    let op_final = env
        .state
        .store()
        .get_download_operation(&op.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(op_final.state, store::DownloadOperationState::Submitted);
    assert_eq!(
        ownership_for_op(env.state.store().as_ref(), &op_final).ownership_state,
        store::DownloadOwnershipState::Owned
    );
    let sub_final = env
        .state
        .store()
        .get_download_operation(&sub_op_id)
        .unwrap()
        .unwrap();
    assert_eq!(sub_final.state, store::DownloadOperationState::Failed);
    assert_eq!(
        sub_final.outcome_code.as_deref(),
        Some("reconciled_not_found")
    );
}

#[tokio::test]
async fn labelless_submitting_without_receipt_stays_unresolved_when_external_hash_exists() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let t_bytes = minimal_torrent_bytes("Labelless.Submitting.S01E01.1080p.WEB-DL", 4096);
    let hash = torrent_info_hash(&t_bytes).unwrap();
    let dl = Arc::new(LabellessDownloader::new(
        dir.path().join("stage"),
        "memory|dl-a",
        true,
    ));
    // Pre-seed an external task with the same hash on the same endpoint before the op sends anything.
    seed_other_user_task(&dl.inner, &t_bytes, &hash, "external-user");
    dl.active_ids
        .lock()
        .unwrap()
        .insert(hash.clone(), "9".into());

    let env = make_custom_env(&dir, "", dl.clone(), None);
    let site_id = seed_site(&env, "LabellessSubSite", "http://127.0.0.1:1", "demo");
    let dl_id = domain::DownloaderId::from_uuid(uuid::Uuid::nil());
    let now = store::unix_now();

    let store = env.state.store();
    let sub_op_id = domain::PluginOperationId::new().to_string();
    store
        .accept_download_operation(&store::AcceptDownloadOperationInput {
            operation_id: sub_op_id.clone(),
            idempotency_key: "labelless-submitting-pre-send-1".into(),
            source_kind: "boost".into(),
            subscribe_id: None,
            plugin_id: Some("builtin.boost".into()),
            subject: "system".into(),
            cause_id: "c-r9-2".into(),
            site_id: Some(site_id),
            downloader_id: Some(dl_id),
            endpoint_fingerprint: Some("memory|dl-a".into()),
            enclosure: "https://example.invalid/labelless-sub.torrent".into(),
            ownership_tag: format!("cm-op:{sub_op_id}"),
            info_hash: Some(hash.clone()),
            bytes_digest: Some("bd-r9-2".into()),
            verified_bytes: Some(4096),
            request_digest: "d-r9-2".into(),
            now_utc: now,
        })
        .unwrap();
    let prov = store
        .reserve_boost_provisional(&store::ReserveBoostProvisionalInput {
            reservation_id: "res-r9-2".into(),
            operation_id: sub_op_id.clone(),
            quota_key: "q-r9-2".into(),
            plugin_id: "builtin.boost".into(),
            site_id: Some(site_id),
            downloader_id: dl_id,
            info_hash: Some(hash.clone()),
            estimated_bytes: 4096,
            expires_at: Some(now + 3600),
            now_utc: now,
        })
        .unwrap();
    store
        .commit_boost_final_reservation(&store::CommitBoostFinalInput {
            operation_id: sub_op_id.clone(),
            expected_reservation_revision: prov.revision,
            info_hash: hash.clone(),
            bytes_digest: "bd-r9-2".into(),
            verified_bytes: 4096,
            disk_headroom_bytes: u64::MAX,
            disk_observation: store.observe_boost_disk(dl_id).unwrap(),
            budget_bytes: 100_000,
            max_add_per_hour: None,
            max_active: None,
            endpoint_fingerprint: None,
            submit_tags: None,
            requested_paused: None,
            mark_operation_submitting: true,
            now_utc: now,
        })
        .unwrap();

    // Run startup recovery twice; both must keep the operation unresolved with 0 Owned, 0 task facts, 0 outbox.
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    api::recover_plugin_startup_for_test(&env.state).unwrap();

    let op = store.get_download_operation(&sub_op_id).unwrap().unwrap();
    assert_eq!(
        op.state,
        store::DownloadOperationState::Submitting,
        "labelless Submitting op without receipt must stay unresolved when external hash exists"
    );
    let owned = store
        .list_download_ownership(
            None,
            Some(dl_id),
            Some(store::DownloadOwnershipState::Owned),
            None,
            Some(10),
        )
        .unwrap();
    assert_eq!(owned.items.len(), 0, "must not create any Owned record");
    let facts = store.list_active_boost_task_facts().unwrap();
    assert_eq!(facts.len(), 0, "must not create any Boost task fact");
    let res = store
        .get_boost_reservation_by_operation(&sub_op_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        res.stage,
        store::BoostReservationStage::Final,
        "boost reservation must stay Final while operation is unresolved"
    );
}
