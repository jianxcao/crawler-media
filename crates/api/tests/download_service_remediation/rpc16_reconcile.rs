use std::io::Write;
use std::sync::{Arc, Mutex};

use api::{ApiDownloadService, DownloadOutcome, DownloadSubmitter};
use domain::{DownloaderId, SiteId};
use store::{BoostReservationStage, DownloadOperationState, DownloadOwnershipState};

use super::lifecycle::FakeServer;
use super::support::*;

#[derive(Clone, Debug)]
struct Rpc16Torrent {
    id: i64,
    hash: String,
    labels: Vec<String>,
    status: i64,
}

struct Rpc16StubState {
    session: String,
    next_id: i64,
    torrents: Vec<Rpc16Torrent>,
    fail_set_labels: bool,
    drop_next_get_after_set: bool,
    set_calls: Vec<(Option<String>, Vec<i64>, Vec<String>)>,
}

fn header_value(raw_http: &str, name: &str) -> Option<String> {
    let head = raw_http.split("\r\n\r\n").next()?;
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case(name)
        {
            return Some(v.trim().to_string());
        }
    }
    None
}

fn parse_rpc(raw_http: &str) -> serde_json::Value {
    let body = raw_http.split("\r\n\r\n").nth(1).unwrap_or("{}");
    serde_json::from_str(body).unwrap_or_else(|_| serde_json::json!({}))
}

fn extract_metainfo_hash(rpc: &serde_json::Value) -> Option<String> {
    let b64 = rpc["arguments"]["metainfo"].as_str()?;
    let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64).ok()?;
    downloader::torrent_info_hash(&bytes)
}

fn start_rpc16_stub(initial_session: &str) -> (FakeServer, Arc<Mutex<Rpc16StubState>>) {
    let state = Arc::new(Mutex::new(Rpc16StubState {
        session: initial_session.to_string(),
        next_id: 1,
        torrents: Vec::new(),
        fail_set_labels: false,
        drop_next_get_after_set: false,
        set_calls: Vec::new(),
    }));
    let st = Arc::clone(&state);
    let srv = FakeServer::start(move |req, stream| {
        let mut guard = st.lock().unwrap();
        let session = guard.session.clone();
        let req_sess = header_value(&req.raw, "X-Transmission-Session-Id");
        let rpc = parse_rpc(&req.raw);
        let method = rpc["method"].as_str().unwrap_or("");
        let args = &rpc["arguments"];
        if method == "torrent-set" && req_sess.as_deref() != Some(session.as_str()) {
            let resp = format!(
                "HTTP/1.1 409 Conflict\r\nX-Transmission-Session-Id: {session}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(resp.as_bytes());
            return;
        }
        let body = match method {
            "session-get" => serde_json::json!({
                "result": "success",
                "arguments": { "rpc-version": 16, "download-dir": "/downloads", "incomplete-dir-enabled": false }
            })
            .to_string(),
            "free-space" => serde_json::json!({
                "result": "success",
                "arguments": { "size-bytes": 1_000_000 }
            })
            .to_string(),
            "torrent-add" => {
                // Per RPC 16 spec, torrent-add ignores `labels`.
                let hash = extract_metainfo_hash(&rpc).unwrap_or_default();
                if let Some(existing) = guard
                    .torrents
                    .iter()
                    .find(|t| t.hash.eq_ignore_ascii_case(&hash))
                    .cloned()
                {
                    serde_json::json!({
                        "result": "success",
                        "arguments": {
                            "torrent-duplicate": { "id": existing.id, "hashString": existing.hash }
                        }
                    })
                    .to_string()
                } else {
                    let id = guard.next_id;
                    guard.next_id += 1;
                    guard.torrents.push(Rpc16Torrent {
                        id,
                        hash: hash.clone(),
                        labels: Vec::new(),
                        status: 4,
                    });
                    serde_json::json!({
                        "result": "success",
                        "arguments": {
                            "torrent-added": { "id": id, "hashString": hash }
                        }
                    })
                    .to_string()
                }
            }
            "torrent-set" => {
                let ids: Vec<i64> = args["ids"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_i64())
                    .collect();
                let labels: Vec<String> = args["labels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                guard
                    .set_calls
                    .push((req_sess, ids.clone(), labels.clone()));
                if guard.fail_set_labels {
                    serde_json::json!({ "result": "simulated torrent-set failure", "arguments": {} })
                        .to_string()
                } else {
                    for t in &mut guard.torrents {
                        if ids.contains(&t.id) {
                            t.labels = labels.clone();
                        }
                    }
                    serde_json::json!({ "result": "success", "arguments": {} }).to_string()
                }
            }
            "torrent-get" => {
                if !guard.set_calls.is_empty() && guard.drop_next_get_after_set {
                    guard.drop_next_get_after_set = false;
                    return;
                }
                let rows: Vec<serde_json::Value> = guard
                    .torrents
                    .iter()
                    .filter(|t| fake_transmission_matches(&args["ids"], t.id, &t.hash))
                    .map(|t| {
                        serde_json::json!({
                            "id": t.id,
                            "hashString": t.hash,
                            "error": 0,
                            "status": t.status,
                            "labels": t.labels,
                        })
                    })
                    .collect();
                serde_json::json!({
                    "result": "success",
                    "arguments": { "torrents": rows }
                })
                .to_string()
            }
            _ => serde_json::json!({ "result": "success", "arguments": {} }).to_string(),
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: {session}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    });
    (srv, state)
}

#[tokio::test]
async fn rpc16_reconcile_backfills_missing_labels_before_finalizing_and_guards_mismatch() {
    let (bytes, hash) = minimal_torrent_bytes("Rpc16.Label.Repair", 4096);
    let srv_t = StubHttpServer::start(bytes);
    let (tx, st) = start_rpc16_stub("sess-rpc16");

    let env = make_env(
        Arc::new(RecordingDownloader::new(
            tempfile::tempdir().unwrap().keep(),
        )),
        Some(net_guard::TargetPolicy::production().with_test_loopback_socket(srv_t.addr)),
    );
    let dl_id = DownloaderId::new();
    insert_tx_downloader(
        env.state.store().as_ref(),
        dl_id,
        &format!("{}/transmission/rpc", tx.url()),
        false,
    );
    let svc = ApiDownloadService::new(env.state.clone());
    let mut plan = default_plan(
        test_torrent(
            SiteId::new(),
            None,
            "Rpc16.Label.Repair",
            &srv_t.url("r16.torrent"),
        ),
        api::SubmissionPurpose::Boost,
    );
    plan.downloader_id = Some(dl_id);
    plan.budget_key = Some(format!("builtin.boost:{dl_id}"));
    plan.tags = vec!["boost-custom".into()];

    // 1. torrent-add succeeds (ID 1) while initial torrent-set fails -> Unknown with saved receipt.
    st.lock().unwrap().fail_set_labels = true;
    let mut ctx1 = op_ctx("rpc16-repair-1");
    ctx1.plugin_id = Some("builtin.boost".into());
    let out1 = svc.submit(plan.clone(), ctx1.clone()).await.unwrap();
    assert!(matches!(out1, DownloadOutcome::Unknown { .. }));
    let op1_id = ctx1.operation_id.to_string();
    let op1 = env
        .state
        .store()
        .get_download_operation(&op1_id)
        .unwrap()
        .unwrap();
    assert_eq!(op1.state, DownloadOperationState::Unknown);
    assert_eq!(op1.session_id.as_deref(), Some("sess-rpc16"));
    assert_eq!(op1.task_instance_id.as_deref(), Some("1"));
    assert_eq!(
        env.state
            .store()
            .get_boost_reservation_by_operation(&op1_id)
            .unwrap()
            .unwrap()
            .stage,
        BoostReservationStage::UnknownHeld
    );

    // Simulate user adding a manual label on remote while labels are still missing ours.
    st.lock().unwrap().torrents[0]
        .labels
        .push("user-keep".into());

    // 2. While torrent-set continues failing, recovery MUST keep Unknown and reservation UnknownHeld.
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    assert_eq!(
        env.state
            .store()
            .get_download_operation(&op1_id)
            .unwrap()
            .unwrap()
            .state,
        DownloadOperationState::Unknown
    );
    assert_eq!(
        env.state
            .store()
            .get_boost_reservation_by_operation(&op1_id)
            .unwrap()
            .unwrap()
            .stage,
        BoostReservationStage::UnknownHeld
    );

    // 3. Restore torrent-set -> recovery backfills labels (preserving user-keep) & finalizes once.
    st.lock().unwrap().fail_set_labels = false;
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    api::recover_plugin_startup_for_test(&env.state).unwrap();

    let op1_done = env
        .state
        .store()
        .get_download_operation(&op1_id)
        .unwrap()
        .unwrap();
    assert_eq!(op1_done.state, DownloadOperationState::Submitted);
    assert_eq!(
        env.state
            .store()
            .get_boost_reservation_by_operation(&op1_id)
            .unwrap()
            .unwrap()
            .stage,
        BoostReservationStage::Committed
    );

    // Verify remote labels include operation tag, TASK_TAG, custom tag, and preserved user label.
    let remote_labels = st.lock().unwrap().torrents[0].labels.clone();
    assert!(
        remote_labels.contains(&op1.ownership_tag),
        "reconciled RPC 16 task must have ownership tag, got: {remote_labels:?}"
    );
    assert!(remote_labels.contains(&downloader::TASK_TAG.to_string()));
    assert!(remote_labels.contains(&"boost-custom".to_string()));
    assert!(remote_labels.contains(&"user-keep".to_string()));

    // Verify via real adapter query_task_status that owned_by_tag is true.
    let client = downloader::TransmissionDownloader::connect(downloader::TransmissionConfig {
        url: format!("{}/transmission/rpc", tx.url()),
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();
    let q = downloader::Downloader::query_task_status(&client, &hash, &op1.ownership_tag).unwrap();
    assert!(q.exists && q.owned_by_tag);

    // Exactly one Submitted terminal outbox event despite running recovery twice.
    let events = env
        .state
        .store()
        .list_outbox_events(
            store::OutboxDb::Subscribe,
            &store::OutboxEventFilter::default(),
            None,
            Some(50),
        )
        .unwrap()
        .items;
    let submitted_events = events
        .iter()
        .filter(|e| {
            e.event_kind == "download.after"
                && e.payload_json.contains(&op1_id)
                && e.payload_json.contains("\"submitted\"")
        })
        .count();
    assert_eq!(
        submitted_events, 1,
        "repeated recovery must emit only one submitted terminal event"
    );

    // 4. Repeat submit with a new Manual operation now sees owned_by_tag and returns already_owned=true!
    let mut repeat_plan = plan.clone();
    repeat_plan.purpose = api::SubmissionPurpose::Manual;
    repeat_plan.budget_key = None;
    let ctx2 = op_ctx("rpc16-repair-repeat");
    let out2 = svc.submit(repeat_plan, ctx2).await.unwrap();
    assert!(
        matches!(
            out2,
            DownloadOutcome::Submitted {
                already_owned: true,
                ..
            }
        ),
        "repeat submit after RPC 16 label repair must reuse ownership, got: {out2:?}"
    );

    // 5. Negative controls: session rotated or ID replaced before recovery -> MUST NOT backfill.
    let (bytes_rot, hash_rot) = minimal_torrent_bytes("Rpc16.Rotated.NoBackfill", 4096);
    let (bytes_rep, hash_rep) = minimal_torrent_bytes("Rpc16.Replaced.NoBackfill", 4096);
    let srv_rot = StubHttpServer::start(bytes_rot);
    let srv_rep = StubHttpServer::start(bytes_rep);
    let (tx_neg, st_neg) = start_rpc16_stub("sess-neg-1");
    let env_neg = make_env(
        Arc::new(RecordingDownloader::new(
            tempfile::tempdir().unwrap().keep(),
        )),
        Some(
            net_guard::TargetPolicy::production()
                .with_test_loopback_socket(srv_rot.addr)
                .with_test_loopback_socket(srv_rep.addr),
        ),
    );
    let dl_neg = DownloaderId::new();
    insert_tx_downloader(
        env_neg.state.store().as_ref(),
        dl_neg,
        &format!("{}/transmission/rpc", tx_neg.url()),
        false,
    );
    let svc_neg = ApiDownloadService::new(env_neg.state.clone());

    st_neg.lock().unwrap().fail_set_labels = true;
    let mut plan_rep = default_plan(
        test_torrent(
            SiteId::new(),
            None,
            "Rpc16.Replaced.NoBackfill",
            &srv_rep.url("rep.torrent"),
        ),
        api::SubmissionPurpose::Manual,
    );
    plan_rep.downloader_id = Some(dl_neg);
    let ctx_rep = op_ctx("rpc16-neg-rep");
    assert!(matches!(
        svc_neg.submit(plan_rep, ctx_rep.clone()).await.unwrap(),
        DownloadOutcome::Unknown { .. }
    ));
    let mut plan_rot = default_plan(
        test_torrent(
            SiteId::new(),
            None,
            "Rpc16.Rotated.NoBackfill",
            &srv_rot.url("rot.torrent"),
        ),
        api::SubmissionPurpose::Manual,
    );
    plan_rot.downloader_id = Some(dl_neg);
    let ctx_rot = op_ctx("rpc16-neg-rot");
    assert!(matches!(
        svc_neg.submit(plan_rot, ctx_rot.clone()).await.unwrap(),
        DownloadOutcome::Unknown { .. }
    ));

    // Replace hash_rep ID 1 with external ID 99 in SAME session, keep hash_rot at ID 2.
    {
        let mut g = st_neg.lock().unwrap();
        g.fail_set_labels = false;
        g.set_calls.clear();
        g.torrents.retain(|t| t.hash != hash_rep);
        g.torrents.push(Rpc16Torrent {
            id: 99,
            hash: hash_rep.clone(),
            labels: vec!["foreign-only".into()],
            status: 4,
        });
    }
    // First rotate session for hash_rot check by testing replacement in same session first:
    // Temporarily remove hash_rot so only hash_rep is checked in sess-neg-1.
    let saved_rot = {
        let mut g = st_neg.lock().unwrap();
        let idx = g.torrents.iter().position(|t| t.hash == hash_rot).unwrap();
        g.torrents.remove(idx)
    };
    api::recover_plugin_startup_for_test(&env_neg.state).unwrap();
    assert!(
        st_neg.lock().unwrap().set_calls.is_empty(),
        "replaced ID 99 must not receive torrent-set backfill"
    );
    assert_eq!(
        st_neg
            .lock()
            .unwrap()
            .torrents
            .iter()
            .find(|t| t.id == 99)
            .unwrap()
            .labels,
        vec!["foreign-only".to_string()]
    );
    assert_eq!(
        env_neg
            .state
            .store()
            .get_download_ownership(dl_neg, &format!("cm-op:{}", ctx_rep.operation_id))
            .unwrap()
            .unwrap()
            .ownership_state,
        DownloadOwnershipState::Foreign
    );

    // Now test session rotation on a fresh op.
    let ctx_rot2 = op_ctx("rpc16-neg-rot-2");
    {
        let mut g = st_neg.lock().unwrap();
        g.fail_set_labels = true;
        g.torrents.clear();
        g.session = "sess-neg-2".into();
        g.next_id = 10;
    }
    let mut plan_rot2 = default_plan(
        test_torrent(
            SiteId::new(),
            None,
            "Rpc16.Rotated.NoBackfill",
            &srv_rot.url("rot2.torrent"),
        ),
        api::SubmissionPurpose::Manual,
    );
    plan_rot2.downloader_id = Some(dl_neg);
    assert!(matches!(
        svc_neg.submit(plan_rot2, ctx_rot2.clone()).await.unwrap(),
        DownloadOutcome::Unknown { .. }
    ));
    {
        let mut g = st_neg.lock().unwrap();
        g.fail_set_labels = false;
        g.set_calls.clear();
        g.session = "sess-neg-3".into();
        let _ = saved_rot;
    }
    api::recover_plugin_startup_for_test(&env_neg.state).unwrap();
    assert!(
        st_neg.lock().unwrap().set_calls.is_empty(),
        "rotated session must not receive torrent-set backfill"
    );
    assert_eq!(
        env_neg
            .state
            .store()
            .get_download_operation(&ctx_rot2.operation_id.to_string())
            .unwrap()
            .unwrap()
            .state,
        DownloadOperationState::Unknown
    );
}

#[tokio::test]
async fn rpc16_reconcile_accepts_prelabeled_verified_creation_after_prior_foreign() {
    let (bytes, hash) = minimal_torrent_bytes("Rpc16.Prelabeled.Proof", 4096);
    let (bytes_m, hash_m) = minimal_torrent_bytes("Rpc16.Mismatch.Control", 4096);
    let srv_t = StubHttpServer::start(bytes);
    let srv_m = StubHttpServer::start(bytes_m);
    let (tx, st) = start_rpc16_stub("sess-prelabel");

    let env = make_env(
        Arc::new(RecordingDownloader::new(
            tempfile::tempdir().unwrap().keep(),
        )),
        Some(
            net_guard::TargetPolicy::production()
                .with_test_loopback_socket(srv_t.addr)
                .with_test_loopback_socket(srv_m.addr),
        ),
    );
    let dl_id = DownloaderId::new();
    insert_tx_downloader(
        env.state.store().as_ref(),
        dl_id,
        &format!("{}/transmission/rpc", tx.url()),
        false,
    );
    let svc = ApiDownloadService::new(env.state.clone());
    let mut plan = default_plan(
        test_torrent(
            SiteId::new(),
            None,
            "Rpc16.Prelabeled.Proof",
            &srv_t.url("prelabel.torrent"),
        ),
        api::SubmissionPurpose::Manual,
    );
    plan.downloader_id = Some(dl_id);

    // 1. Seed a prior Foreign row on the same hash from an earlier operation.
    st.lock().unwrap().torrents.push(Rpc16Torrent {
        id: 1,
        hash: hash.clone(),
        labels: vec!["external-user".into()],
        status: 4,
    });
    let ctx_foreign = op_ctx("rpc16-prior-foreign");
    let out_foreign = svc.submit(plan.clone(), ctx_foreign.clone()).await.unwrap();
    assert!(matches!(
        out_foreign,
        DownloadOutcome::Rejected { ref reason, .. } if reason == "existing_foreign"
    ));
    let foreign_tag = format!("cm-op:{}", ctx_foreign.operation_id);
    assert_eq!(
        env.state
            .store()
            .get_download_ownership(dl_id, &foreign_tag)
            .unwrap()
            .unwrap()
            .ownership_state,
        DownloadOwnershipState::Foreign
    );

    // 2. External task disappears; new op runs torrent-add + torrent-set OK, then read-back drops -> Unknown.
    {
        let mut g = st.lock().unwrap();
        g.torrents.clear();
        g.next_id = 10;
        g.set_calls.clear();
        g.drop_next_get_after_set = true;
    }
    let ctx_fresh = op_ctx("rpc16-prelabeled-fresh");
    let fresh_op_id = ctx_fresh.operation_id.to_string();
    let fresh_tag = format!("cm-op:{fresh_op_id}");
    let out_fresh = svc.submit(plan.clone(), ctx_fresh.clone()).await.unwrap();
    assert!(
        matches!(out_fresh, DownloadOutcome::Unknown { .. }),
        "dropped post-set readback must yield Unknown: {out_fresh:?}"
    );
    assert!(
        st.lock().unwrap().torrents[0].labels.contains(&fresh_tag),
        "remote task already carries our unique label before recovery"
    );

    // 3. Run recovery TWICE: op resolves Submitted on first pass and stays idempotent with 1 success event.
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    api::recover_plugin_startup_for_test(&env.state).unwrap();

    let op_after = env
        .state
        .store()
        .get_download_operation(&fresh_op_id)
        .unwrap()
        .unwrap();
    assert_eq!(op_after.state, DownloadOperationState::Submitted);
    let own_fresh = env
        .state
        .store()
        .get_download_ownership(dl_id, &fresh_tag)
        .unwrap()
        .unwrap();
    assert_eq!(own_fresh.ownership_state, DownloadOwnershipState::Owned);
    assert_eq!(own_fresh.operation_id, fresh_op_id);

    // Prior Foreign row keeps its original state & operation_id.
    let old_foreign = env
        .state
        .store()
        .get_download_ownership(dl_id, &foreign_tag)
        .unwrap()
        .unwrap();
    assert_eq!(old_foreign.ownership_state, DownloadOwnershipState::Foreign);
    assert_eq!(
        old_foreign.operation_id,
        ctx_foreign.operation_id.to_string()
    );

    // Exactly one download.after Submitted outbox event for this operation.
    let events = env
        .state
        .store()
        .list_outbox_events(
            store::OutboxDb::Subscribe,
            &store::OutboxEventFilter::default(),
            None,
            Some(50),
        )
        .unwrap()
        .items;
    let fresh_events: Vec<_> = events
        .iter()
        .filter(|e| {
            e.payload_json.contains(&fresh_op_id)
                && e.payload_json.contains("\"outcome\":\"submitted\"")
        })
        .collect();
    assert_eq!(
        fresh_events.len(),
        1,
        "expected exactly one success event for {fresh_op_id}, got: {fresh_events:?}"
    );

    // 4. Negative controls:
    // 4a. Old task label (existing owned row) -> reuse original ownership, no new fresh ownership row.
    let ctx_reuse = op_ctx("rpc16-reuse-existing");
    let out_reuse = svc.submit(plan.clone(), ctx_reuse.clone()).await.unwrap();
    assert!(matches!(
        out_reuse,
        DownloadOutcome::Submitted {
            already_owned: true,
            ..
        }
    ));
    assert!(
        env.state
            .store()
            .get_download_ownership(dl_id, &format!("cm-op:{}", ctx_reuse.operation_id))
            .unwrap()
            .is_none()
    );

    // 4b. Mismatched ID even with prior label/hash -> must NOT falsely claim.
    let mut plan_m = default_plan(
        test_torrent(
            SiteId::new(),
            None,
            "Rpc16.Mismatch.Control",
            &srv_m.url("m.torrent"),
        ),
        api::SubmissionPurpose::Manual,
    );
    plan_m.downloader_id = Some(dl_id);
    {
        let mut g = st.lock().unwrap();
        g.set_calls.clear();
        g.drop_next_get_after_set = true;
    }
    let ctx_m = op_ctx("rpc16-mismatch-id");
    let m_op_id = ctx_m.operation_id.to_string();
    assert!(matches!(
        svc.submit(plan_m, ctx_m.clone()).await.unwrap(),
        DownloadOutcome::Unknown { .. }
    ));
    {
        let mut g = st.lock().unwrap();
        let entry = g.torrents.iter_mut().find(|t| t.hash == hash_m).unwrap();
        entry.id = 999; // replaced instance ID despite carrying tag
    }
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    let op_m = env
        .state
        .store()
        .get_download_operation(&m_op_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        op_m.state,
        DownloadOperationState::Rejected,
        "mismatched instance ID must be rejected, not claimed: {op_m:?}"
    );
    assert_eq!(
        env.state
            .store()
            .get_download_ownership(dl_id, &format!("cm-op:{m_op_id}"))
            .unwrap()
            .unwrap()
            .ownership_state,
        DownloadOwnershipState::Foreign
    );
}
