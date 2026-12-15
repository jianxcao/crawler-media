#[path = "rpc15_identity/reconcile_start.rs"]
mod reconcile_start;

use std::io::Write;
use std::sync::{Arc, Mutex};

use api::{ApiDownloadService, DownloadOutcome, DownloadSubmitter};
use domain::{DownloaderId, SiteId};
use store::{DownloadOperationState, DownloadOwnershipState};

use super::super::lifecycle::FakeServer;
use super::super::support::*;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Rpc15Torrent {
    id: i64,
    hash: String,
    status: i64,
    error: i64,
}

struct Rpc15StubState {
    session: String,
    next_id: i64,
    torrents: Vec<Rpc15Torrent>,
    fail_start: bool,
    start_calls: Vec<(Option<String>, Vec<i64>)>,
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

fn parse_rpc_body(raw_http: &str) -> Option<serde_json::Value> {
    let body = raw_http.split("\r\n\r\n").nth(1)?;
    serde_json::from_str(body).ok()
}

fn start_rpc15_stub(initial_session: &str) -> (FakeServer, Arc<Mutex<Rpc15StubState>>) {
    let state = Arc::new(Mutex::new(Rpc15StubState {
        session: initial_session.to_string(),
        next_id: 1,
        torrents: Vec::new(),
        fail_start: false,
        start_calls: Vec::new(),
    }));
    let st = Arc::clone(&state);
    let srv = FakeServer::start(move |req, stream| {
        let mut guard = st.lock().unwrap();
        let session = guard.session.clone();
        let req_session = header_value(&req.raw, "X-Transmission-Session-Id");
        let parsed = parse_rpc_body(&req.raw);
        let method = parsed
            .as_ref()
            .and_then(|v| v["method"].as_str())
            .unwrap_or("");
        if method == "torrent-start" && req_session.as_deref() != Some(session.as_str()) {
            let resp = format!(
                "HTTP/1.1 409 Conflict\r\nX-Transmission-Session-Id: {session}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(resp.as_bytes());
            return;
        }
        let body = if method == "session-get" {
            r#"{"result":"success","arguments":{"rpc-version":15}}"#.to_string()
        } else if method == "torrent-add" {
            let hash = extract_metainfo_hash(&req.raw).unwrap_or_default();
            let paused = parsed
                .as_ref()
                .and_then(|v| v["arguments"]["paused"].as_bool())
                .unwrap_or(false);
            if let Some(existing) = guard
                .torrents
                .iter()
                .find(|t| t.hash.eq_ignore_ascii_case(&hash))
                .cloned()
            {
                format!(
                    r#"{{"result":"success","arguments":{{"torrent-duplicate":{{"id":{},"hashString":"{}"}}}}}}"#,
                    existing.id, existing.hash
                )
            } else {
                let id = guard.next_id;
                guard.next_id += 1;
                guard.torrents.push(Rpc15Torrent {
                    id,
                    hash: hash.clone(),
                    status: if paused { 0 } else { 4 },
                    error: 0,
                });
                format!(
                    r#"{{"result":"success","arguments":{{"torrent-added":{{"id":{id},"hashString":"{hash}"}}}}}}"#
                )
            }
        } else if method == "torrent-start" {
            let ids: Vec<i64> = parsed
                .as_ref()
                .and_then(|v| v["arguments"]["ids"].as_array())
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_i64())
                .collect();
            guard.start_calls.push((req_session, ids.clone()));
            if guard.fail_start {
                r#"{"result":"simulated start failure","arguments":{}}"#.to_string()
            } else {
                for t in &mut guard.torrents {
                    if ids.contains(&t.id) {
                        t.status = 4;
                    }
                }
                r#"{"result":"success","arguments":{}}"#.to_string()
            }
        } else if method == "torrent-get" {
            let ids = &parsed.as_ref().unwrap()["arguments"]["ids"];
            let rows: Vec<String> = guard
                .torrents
                .iter()
                .filter(|t| fake_transmission_matches(ids, t.id, &t.hash))
                .map(|t| {
                    format!(
                        r#"{{"id":{},"hashString":"{}","error":{},"status":{}}}"#,
                        t.id, t.hash, t.error, t.status
                    )
                })
                .collect();
            format!(
                r#"{{"result":"success","arguments":{{"torrents":[{}]}}}}"#,
                rows.join(",")
            )
        } else {
            r#"{"result":"success","arguments":{}}"#.to_string()
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: {session}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    });
    (srv, state)
}

fn id_hashes(st: &Arc<Mutex<Rpc15StubState>>) -> Vec<(i64, String)> {
    st.lock()
        .unwrap()
        .torrents
        .iter()
        .map(|t| (t.id, t.hash.clone()))
        .collect()
}

fn extract_metainfo_hash(raw_http: &str) -> Option<String> {
    let body = raw_http.split("\r\n\r\n").nth(1)?;
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let b64 = v["arguments"]["metainfo"].as_str()?;
    let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64).ok()?;
    downloader::torrent_info_hash(&bytes)
}

fn update_tx_downloader_url(store: &store::Store, id: DownloaderId, url: &str) {
    store
        .mutate_downloader(id, false, |cfg| {
            cfg.url = url.to_string();
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn rpc15_repeat_submit_verifies_remote_instance_and_endpoint() {
    let (bytes, hash) = minimal_torrent_bytes("Rpc15.Verify", 4096);
    let srv_t = StubHttpServer::start(bytes);
    let (tx_a, st_a) = start_rpc15_stub("sess-a");
    let (tx_b, st_b) = start_rpc15_stub("sess-a");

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
        &format!("{}/transmission/rpc", tx_a.url()),
        false,
    );
    let svc = ApiDownloadService::new(env.state.clone());
    let mut plan = default_plan(
        test_torrent(SiteId::new(), None, "Rpc15.Verify", &srv_t.url("v.torrent")),
        api::SubmissionPurpose::Manual,
    );
    plan.downloader_id = Some(dl_id);

    // 1. Fresh add creates ID 1 on endpoint A in sess-a.
    let ctx1 = op_ctx("rpc15-fresh-1");
    let out1 = svc.submit(plan.clone(), ctx1.clone()).await.unwrap();
    assert!(matches!(
        out1,
        DownloadOutcome::Submitted {
            already_owned: false,
            ..
        }
    ));
    assert_eq!(id_hashes(&st_a), vec![(1, hash.clone())]);

    // 2. Positive control: same unreplaced instance (ID 1, sess-a, endpoint A) reuses ownership.
    let same_context = op_ctx("rpc15-same-instance");
    let out_same = svc
        .submit(plan.clone(), same_context.clone())
        .await
        .unwrap();
    assert!(
        matches!(
            out_same,
            DownloadOutcome::Submitted {
                already_owned: true,
                ..
            }
        ),
        "same unreplaced RPC 15 instance must reuse ownership: {out_same:?}"
    );
    let reuse = env
        .state
        .store()
        .get_download_operation(&same_context.operation_id.to_string())
        .unwrap()
        .unwrap();
    assert_eq!(reuse.outcome_code.as_deref(), Some("existing_owned"));
    let endpoint = format!("transmission|{}/transmission/rpc", tx_a.url());
    assert_eq!(
        reuse.endpoint_fingerprint.as_deref(),
        Some(endpoint.as_str())
    );
    assert_eq!(reuse.session_id.as_deref(), Some("sess-a"));
    assert_eq!(reuse.task_instance_id.as_deref(), Some("1"));
    assert_eq!(
        env.state
            .store()
            .list_download_ownership(
                None,
                Some(dl_id),
                Some(DownloadOwnershipState::Owned),
                None,
                Some(10),
            )
            .unwrap()
            .items
            .len(),
        1
    );

    // 3. Negative control: delete ID 1, add external same-hash task with ID 2 in same session.
    {
        let mut g = st_a.lock().unwrap();
        g.torrents.clear();
        g.next_id = 3;
        g.torrents.push(Rpc15Torrent {
            id: 2,
            hash: hash.clone(),
            status: 4,
            error: 0,
        });
    }
    let ctx_rep = op_ctx("rpc15-replaced-id2");
    let out_rep = svc.submit(plan.clone(), ctx_rep.clone()).await.unwrap();
    assert!(
        matches!(out_rep, DownloadOutcome::Rejected { ref reason, .. } if reason == "existing_foreign"),
        "replaced instance ID 1->2 must stay ForeignDuplicate, got: {out_rep:?}"
    );
    assert_eq!(
        id_hashes(&st_a),
        vec![(2, hash.clone())],
        "external task ID 2 must remain intact"
    );
    let rep_own = env
        .state
        .store()
        .get_download_ownership(dl_id, &format!("cm-op:{}", ctx_rep.operation_id))
        .unwrap()
        .unwrap();
    assert_eq!(rep_own.ownership_state, DownloadOwnershipState::Foreign);

    // 4. Negative control: same downloader_id retargeted to different endpoint B (also holding H at ID 1).
    st_b.lock().unwrap().torrents.push(Rpc15Torrent {
        id: 1,
        hash: hash.clone(),
        status: 4,
        error: 0,
    });
    update_tx_downloader_url(
        env.state.store().as_ref(),
        dl_id,
        &format!("{}/transmission/rpc", tx_b.url()),
    );
    let ctx_ep = op_ctx("rpc15-other-endpoint");
    let out_ep = svc.submit(plan.clone(), ctx_ep.clone()).await.unwrap();
    assert!(
        matches!(out_ep, DownloadOutcome::Rejected { ref reason, .. } if reason == "existing_foreign"),
        "retargeted endpoint B must not reuse endpoint A ownership, got: {out_ep:?}"
    );
    assert_eq!(id_hashes(&st_b), vec![(1, hash.clone())]);

    // 5. Missing/unverifiable evidence control: switch back to endpoint A with rotated session sess-b
    //    and ID 1 -> cannot prove match or foreign, must remain unproven (Unknown).
    update_tx_downloader_url(
        env.state.store().as_ref(),
        dl_id,
        &format!("{}/transmission/rpc", tx_a.url()),
    );
    {
        let mut g = st_a.lock().unwrap();
        g.session = "sess-b".into();
        g.torrents = vec![Rpc15Torrent {
            id: 1,
            hash: hash.clone(),
            status: 4,
            error: 0,
        }];
    }
    let ctx_unv = op_ctx("rpc15-rotated-session");
    let out_unv = svc.submit(plan, ctx_unv.clone()).await.unwrap();
    assert!(
        matches!(out_unv, DownloadOutcome::Unknown { .. }),
        "session-rotated RPC 15 instance without verifiable session match must stay Unknown/Unproven, got: {out_unv:?}"
    );
    let unv_op = env
        .state
        .store()
        .get_download_operation(&ctx_unv.operation_id.to_string())
        .unwrap()
        .unwrap();
    assert_eq!(unv_op.state, DownloadOperationState::Unknown);
    assert!(
        env.state
            .store()
            .get_download_ownership(dl_id, &format!("cm-op:{}", ctx_unv.operation_id))
            .unwrap()
            .is_none(),
        "unverified session-rotated submit must not create a new ownership row alongside historical Owned"
    );
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    let unv_op_after = env
        .state
        .store()
        .get_download_operation(&ctx_unv.operation_id.to_string())
        .unwrap()
        .unwrap();
    assert_eq!(unv_op_after.state, DownloadOperationState::Unknown);
}

#[tokio::test]
async fn fresh_recreate_after_foreign_or_broken_history_commits_owned_row() {
    let (bytes_f, hash_f) = minimal_torrent_bytes("Recreate.After.Foreign", 4096);
    let (bytes_b, hash_b) = minimal_torrent_bytes("Recreate.After.Broken", 4096);
    let srv_f = StubHttpServer::start(bytes_f);
    let srv_b = StubHttpServer::start(bytes_b);
    let (tx, st) = start_rpc15_stub("sess-recreate");

    let env = make_env(
        Arc::new(RecordingDownloader::new(
            tempfile::tempdir().unwrap().keep(),
        )),
        Some(
            net_guard::TargetPolicy::production()
                .with_test_loopback_socket(srv_f.addr)
                .with_test_loopback_socket(srv_b.addr),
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

    // Case 1: Pre-existing external task H -> existing_foreign -> remove H -> fresh submit commits Owned.
    st.lock().unwrap().torrents.push(Rpc15Torrent {
        id: 99,
        hash: hash_f.clone(),
        status: 4,
        error: 0,
    });
    let mut plan_f = default_plan(
        test_torrent(
            SiteId::new(),
            None,
            "Recreate.After.Foreign",
            &srv_f.url("f.torrent"),
        ),
        api::SubmissionPurpose::Manual,
    );
    plan_f.downloader_id = Some(dl_id);

    let ctx_foreign = op_ctx("recreate-foreign-1");
    let out_foreign = svc
        .submit(plan_f.clone(), ctx_foreign.clone())
        .await
        .unwrap();
    assert!(matches!(
        out_foreign,
        DownloadOutcome::Rejected { ref reason, .. } if reason == "existing_foreign"
    ));
    let old_foreign_tag = format!("cm-op:{}", ctx_foreign.operation_id);

    // External task removed; new operation creates fresh instance ID 1.
    st.lock().unwrap().torrents.clear();
    let ctx_fresh = op_ctx("recreate-fresh-after-foreign");
    let out_fresh = svc
        .submit(plan_f, ctx_fresh.clone())
        .await
        .expect("fresh creation after removing external task must commit without Conflict");
    assert!(matches!(
        out_fresh,
        DownloadOutcome::Submitted {
            already_owned: false,
            ..
        }
    ));
    let old_own = env
        .state
        .store()
        .get_download_ownership(dl_id, &old_foreign_tag)
        .unwrap()
        .unwrap();
    assert_eq!(old_own.ownership_state, DownloadOwnershipState::Foreign);
    let new_tag = format!("cm-op:{}", ctx_fresh.operation_id);
    let new_own = env
        .state
        .store()
        .get_download_ownership(dl_id, &new_tag)
        .unwrap()
        .unwrap();
    assert_eq!(new_own.ownership_state, DownloadOwnershipState::Owned);
    assert_eq!(new_own.session_id.as_deref(), Some("sess-recreate"));
    assert_eq!(new_own.task_instance_id.as_deref(), Some("1"));
    assert!(new_own.endpoint_fingerprint.is_some());
    let new_op = env
        .state
        .store()
        .get_download_operation(&ctx_fresh.operation_id.to_string())
        .unwrap()
        .unwrap();
    assert_eq!(new_op.state, DownloadOperationState::Submitted);

    // Case 2: Historical Broken row on same hash -> remove broken task -> fresh submit commits Owned.
    let mut plan_b = default_plan(
        test_torrent(
            SiteId::new(),
            None,
            "Recreate.After.Broken",
            &srv_b.url("b.torrent"),
        ),
        api::SubmissionPurpose::Manual,
    );
    plan_b.downloader_id = Some(dl_id);
    let ctx_b1 = op_ctx("recreate-broken-seed");
    svc.submit(plan_b.clone(), ctx_b1).await.unwrap();
    st.lock()
        .unwrap()
        .torrents
        .iter_mut()
        .find(|t| t.hash == hash_b)
        .unwrap()
        .error = 3;
    let ctx_b2 = op_ctx("recreate-broken-hit");
    let out_b2 = svc.submit(plan_b.clone(), ctx_b2.clone()).await.unwrap();
    assert!(matches!(
        out_b2,
        DownloadOutcome::Rejected { ref reason, .. } if reason == "existing_broken"
    ));
    let broken_tag = format!("cm-op:{}", ctx_b2.operation_id);
    assert_eq!(
        env.state
            .store()
            .get_download_ownership(dl_id, &broken_tag)
            .unwrap()
            .unwrap()
            .ownership_state,
        DownloadOwnershipState::Broken
    );

    st.lock().unwrap().torrents.retain(|t| t.hash != hash_b);
    let ctx_b_fresh = op_ctx("recreate-fresh-after-broken");
    let out_b_fresh = svc
        .submit(plan_b, ctx_b_fresh.clone())
        .await
        .expect("fresh creation after removing broken task must commit without Conflict");
    assert!(matches!(
        out_b_fresh,
        DownloadOutcome::Submitted {
            already_owned: false,
            ..
        }
    ));
    let b_fresh_own = env
        .state
        .store()
        .get_download_ownership(dl_id, &format!("cm-op:{}", ctx_b_fresh.operation_id))
        .unwrap()
        .unwrap();
    assert_eq!(b_fresh_own.ownership_state, DownloadOwnershipState::Owned);
    assert_eq!(
        env.state
            .store()
            .get_download_ownership(dl_id, &broken_tag)
            .unwrap()
            .unwrap()
            .ownership_state,
        DownloadOwnershipState::Broken
    );
}

#[tokio::test]
async fn rpc15_reuse_paused_owned_task_resumes_verified_instance() {
    let (bytes, hash) = minimal_torrent_bytes("Rpc15.Resume.Paused", 4096);
    let srv_t = StubHttpServer::start(bytes);
    let (tx, st) = start_rpc15_stub("sess-resume");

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
            "Rpc15.Resume.Paused",
            &srv_t.url("r.torrent"),
        ),
        api::SubmissionPurpose::Manual,
    );
    plan.downloader_id = Some(dl_id);
    plan.paused = false;

    // 1. Fresh add creates ID 1 running (status=4).
    let out1 = svc
        .submit(plan.clone(), op_ctx("rpc15-res-1"))
        .await
        .unwrap();
    assert!(matches!(
        out1,
        DownloadOutcome::Submitted {
            already_owned: false,
            ..
        }
    ));

    // 2. Manually pause ID 1 on remote.
    st.lock().unwrap().torrents[0].status = 0;

    // 3. Repeat submit with paused=true keeps task paused.
    let mut paused_plan = plan.clone();
    paused_plan.paused = true;
    let out_keep_paused = svc
        .submit(paused_plan, op_ctx("rpc15-res-keep-paused"))
        .await
        .unwrap();
    assert!(matches!(
        out_keep_paused,
        DownloadOutcome::Submitted {
            already_owned: true,
            ..
        }
    ));
    assert_eq!(st.lock().unwrap().torrents[0].status, 0);
    assert!(st.lock().unwrap().start_calls.is_empty());

    // 4. Repeat submit with paused=false resumes verified ID 1 in pinned session.
    let out_resume = svc
        .submit(plan.clone(), op_ctx("rpc15-res-unpause"))
        .await
        .unwrap();
    assert!(matches!(
        out_resume,
        DownloadOutcome::Submitted {
            already_owned: true,
            ..
        }
    ));
    let client = downloader::TransmissionDownloader::connect(downloader::TransmissionConfig {
        url: format!("{}/transmission/rpc", tx.url()),
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();
    let q = downloader::Downloader::query_task_status(&client, &hash, "").unwrap();
    assert!(q.exists);
    assert!(!q.paused, "verified paused instance must be resumed");
    assert_eq!(st.lock().unwrap().torrents.len(), 1);
    assert_eq!(
        st.lock().unwrap().start_calls,
        vec![(Some("sess-resume".to_string()), vec![1])]
    );

    // 5. If resume RPC fails, keep Unknown (reconcilable) rather than reporting Submitted.
    {
        let mut g = st.lock().unwrap();
        g.torrents[0].status = 0;
        g.fail_start = true;
    }
    let out_fail_start = svc
        .submit(plan.clone(), op_ctx("rpc15-res-fail"))
        .await
        .unwrap();
    assert!(
        matches!(out_fail_start, DownloadOutcome::Unknown { .. }),
        "failed resume RPC must stay Unknown/reconcilable, got: {out_fail_start:?}"
    );
    assert_eq!(st.lock().unwrap().torrents[0].status, 0);

    // 6. Replaced instance (ID 2, paused) must be rejected and NOT resumed.
    {
        let mut g = st.lock().unwrap();
        g.fail_start = false;
        g.start_calls.clear();
        g.torrents = vec![Rpc15Torrent {
            id: 2,
            hash: hash.clone(),
            status: 0,
            error: 0,
        }];
    }
    let out_replaced = svc
        .submit(plan, op_ctx("rpc15-res-replaced"))
        .await
        .unwrap();
    assert!(matches!(
        out_replaced,
        DownloadOutcome::Rejected { ref reason, .. } if reason == "existing_foreign"
    ));
    assert_eq!(st.lock().unwrap().torrents[0].status, 0);
    assert!(st.lock().unwrap().start_calls.is_empty());
}
