#[path = "../support/lifecycle.rs"]
mod lifecycle;

use super::super::*;
use lifecycle::{FakeServer, respond};
use store::download_operations::{
    AcceptDownloadOperationInput, BoostProtectionState, BoostTaskState, DownloadOwnershipState,
    DownloadProvenanceKind, RecordDownloadOwnershipInput, UpsertBoostTaskFactInput,
};

#[tokio::test]
async fn review_284_cleanup_restart() {
    cleanup_recovery(false, false).await;
}

#[tokio::test]
async fn review_5ee_interrupted_cleanup() {
    cleanup_recovery(true, false).await;
}

#[tokio::test]
async fn review_0d_before_enter() {
    cleanup_recovery(true, true).await;
}

async fn cleanup_recovery(check_interruption: bool, replace: bool) {
    let env = HttpEnv::new().await;
    let dl_root = env._dir.path().join("dl-root");
    std::fs::create_dir_all(&dl_root).unwrap();
    let target_file = dl_root.join("movie.mkv");
    std::fs::write(&target_file, b"video-bytes").unwrap();
    let canon_root = std::fs::canonicalize(&dl_root).unwrap();
    let canon_file = std::fs::canonicalize(&target_file).unwrap();

    let qb = FakeServer::start(|req, stream| {
        if req.raw.starts_with("POST /api/v2/auth/login") {
            respond(stream, "200 OK", "Set-Cookie: SID=fake; Path=/\r\n", b"Ok.");
        } else if req.raw.starts_with("GET /api/v2/torrents/info") {
            respond(stream, "200 OK", "", b"[]");
        } else {
            respond(stream, "404 Not Found", "", b"not found");
        }
    });
    let dl = domain::DownloaderId::new();
    env.state
        .store()
        .insert_downloader(&store::DownloaderRow {
            id: dl,
            name: "U6-DL".into(),
            kind: "qbittorrent".into(),
            url: qb.url(),
            username: Some("admin".into()),
            password: Some("admin".into()),
            api_key: None,
            category: None,
            path_maps: vec![downloader::PathMap::new(
                canon_root.to_string_lossy().as_ref(),
                canon_root.clone(),
            )],
            is_default: false,
            enabled: true,
        })
        .unwrap();
    let site = env.insert_site("U6-Site");
    let pid = "org.example.u6cleanup";
    let pkg = build_ui_pkg(
        pid,
        "u6CleanupRemote",
        &["read:boost", "command:downloader.delete-files"],
        Some(&["command:downloader.delete-files"]),
        None,
    );
    let pkg_hash = sha256_hex(&pkg);
    let grants = json!([
        { "capability": "read:boost", "scope": "Global", "sensitive": false },
        { "capability": "command:downloader.delete-files", "scope": { "Object": { "kind": "downloader", "id": dl.to_string() } }, "sensitive": true },
    ]);
    let installed = env.install_pkg(&pkg, grants).await;
    env.enable_plugin(pid, installed["revision"].as_i64().unwrap(), "en-u6")
        .await;
    grant_ui_trust(&env, pid).await;

    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let store = env.state.store();
    let tag = format!("cm:plugin:{pid}:task:tf-u6");
    let hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    store
        .accept_download_operation(&AcceptDownloadOperationInput {
            operation_id: "op-u6".into(),
            idempotency_key: "ik-u6".into(),
            source_kind: "boost".into(),
            subscribe_id: None,
            plugin_id: Some(pid.into()),
            subject: pid.into(),
            cause_id: "seed".into(),
            site_id: Some(site),
            downloader_id: Some(dl),
            endpoint_fingerprint: None,
            enclosure: "https://pt.example/u6.torrent".into(),
            ownership_tag: tag.clone(),
            info_hash: Some(hash.into()),
            bytes_digest: Some("dig-u6".into()),
            verified_bytes: Some(11),
            request_digest: "req-u6".into(),
            now_utc: now,
        })
        .unwrap();
    store
        .record_download_ownership(&RecordDownloadOwnershipInput {
            downloader_id: dl,
            ownership_tag: tag.clone(),
            info_hash: Some(hash.into()),
            operation_id: "op-u6".into(),
            subscribe_id: None,
            plugin_id: Some(pid.into()),
            subject: pid.into(),
            site_id: Some(site),
            enclosure: "https://pt.example/u6.torrent".into(),
            ownership_state: DownloadOwnershipState::Deleted,
            provenance_kind: DownloadProvenanceKind::CreatedFresh,
            verified_bytes: Some(11),
            bytes_digest: Some("dig-u6".into()),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            fresh_creation_proof: None,
            now_utc: now,
        })
        .unwrap();
    store
        .upsert_boost_task_fact(&UpsertBoostTaskFactInput {
            task_fact_id: "tf-u6".into(),
            plugin_id: pid.into(),
            quota_key: format!("{pid}:{dl}"),
            downloader_id: dl,
            ownership_tag: tag,
            info_hash: hash.into(),
            site_id: Some(site),
            state: BoostTaskState::RetainedOnly,
            occupied_bytes: 0,
            retained_bytes: 11,
            hr_active: Some(false),
            hr_until: None,
            hold_until: None,
            free_until: None,
            protection_state: BoostProtectionState::Eligible,
            protection_reason: None,
            observed_at: now,
            expected_revision: None,
            now_utc: now,
        })
        .unwrap();
    let plan_json =
        super::super::plugin_http_support::plugins_fixture::cleanup_plan_json_with_identities(
            &store,
            "tf-u6",
            &canon_root,
            &[&canon_root],
            &[&canon_file],
        );
    store
        .prepare_boost_cleanup_plan(&store::PrepareBoostCleanupPlanInput {
            task_fact_id: "tf-u6".into(),
            expected_revision: 1,
            cleanup_plan_handle: "plan-u6".into(),
            cleanup_plan_json: plan_json,
            ttl_secs: 600,
            now_utc: now,
        })
        .unwrap();

    let attr = [
        ("x-plugin-package", pkg_hash.as_str()),
        ("x-plugin-generation", "1"),
    ];
    async fn fetch_preview(env: &HttpEnv, pid: &str, attr: &[(&str, &str)]) -> serde_json::Value {
        let (st, _, b) = env
            .send(req_json(
                "GET",
                &format!("/api/v1/plugins/{pid}/brush-cleanup-preview?plan_handle=plan-u6"),
                Some(TOKEN),
                attr,
                None,
            ))
            .await;
        assert_ok(st, &b, StatusCode::OK)
    }

    // 1. Preview -> confirm -> submit -> idempotent replay -> token reuse rejected -> restart rejects.
    let prev1 = fetch_preview(&env, pid, &attr).await;
    let tok1 = prev1["confirmation_token"].as_str().unwrap().to_string();
    let plan_rev = prev1["revision"].as_i64().unwrap();
    let (st1, _, b1) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[attr[0], attr[1], ("idempotency-key", "u6-del-1")],
            Some(json!({
                "kind": "downloader.delete-files",
                "payload": {
                    "host_file_plan_handle": "plan-u6",
                    "revision": plan_rev,
                    "confirmation_token": tok1,
                }
            })),
        ))
        .await;
    let op1 = assert_ok(st1, &b1, StatusCode::ACCEPTED);
    let op1_id = Uuid::parse_str(op1["operation_id"].as_str().unwrap()).unwrap();

    let (st_rep, _, b_rep) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[attr[0], attr[1], ("idempotency-key", "u6-del-1")],
            Some(json!({
                "kind": "downloader.delete-files",
                "payload": {
                    "host_file_plan_handle": "plan-u6",
                    "revision": plan_rev,
                    "confirmation_token": tok1,
                }
            })),
        ))
        .await;
    assert_eq!(
        assert_ok(st_rep, &b_rep, StatusCode::ACCEPTED)["operation_id"],
        op1["operation_id"]
    );

    let (st_reuse, _, b_reuse) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[attr[0], attr[1], ("idempotency-key", "u6-del-reuse")],
            Some(json!({
                "kind": "downloader.delete-files",
                "payload": {
                    "host_file_plan_handle": "plan-u6",
                    "revision": plan_rev,
                    "confirmation_token": tok1,
                }
            })),
        ))
        .await;
    assert_err(
        st_reuse,
        &b_reuse,
        StatusCode::FORBIDDEN,
        "plugin.cleanup_token_invalid",
    );

    // Simulate process restart with a fresh ApiState (empty in-memory CleanupTokenStore).
    let restarted = api::ApiState::new_arc(
        store.clone(),
        TOKEN.into(),
        env.state.indexer().snapshot(),
        std::sync::Arc::new(api::HttpFetcher::new()),
        std::sync::Arc::new(downloader::MemoryDownloader::new(dl_root.clone())),
    )
    .unwrap();
    api::run_plugin_command_for_test(&restarted, domain::PluginOperationId::from_uuid(op1_id))
        .unwrap();
    let op1_after = store.get_plugin_operation_admin(op1_id).unwrap().unwrap();
    assert_eq!(op1_after.operation.state, PluginOperationState::Rejected);
    assert_eq!(op1_after.operation.phase, "confirmation-reconfirm-required");
    assert!(
        target_file.exists(),
        "file must remain untouched after restart without re-confirmation"
    );

    // 2. Durable command payload MUST NOT contain raw confirmation_token.
    let prev2 = fetch_preview(&env, pid, &attr).await;
    let tok2 = prev2["confirmation_token"].as_str().unwrap().to_string();
    let (st2, _, b2) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[attr[0], attr[1], ("idempotency-key", "u6-del-2")],
            Some(json!({
                "kind": "downloader.delete-files",
                "payload": {
                    "host_file_plan_handle": "plan-u6",
                    "revision": plan_rev,
                    "confirmation_token": tok2,
                }
            })),
        ))
        .await;
    let op2 = assert_ok(st2, &b2, StatusCode::ACCEPTED);
    let op2_id = Uuid::parse_str(op2["operation_id"].as_str().unwrap()).unwrap();
    let op2_rev = op2["revision"].as_i64().unwrap();
    let claim2 = store
        .claim_plugin_command(op2_id, op2_rev, Some(1), 0, now)
        .unwrap();
    let raw_payload = store.plugin_command_payload(&claim2).unwrap().unwrap();
    let payload_str = String::from_utf8_lossy(raw_payload.as_bytes());
    assert!(
        !payload_str.contains(&tok2) && !payload_str.contains("confirmation_token"),
        "durable command payload leaked confirmation_token: {payload_str}"
    );
    if check_interruption {
        if replace {
            let tmp = target_file.with_extension("new");
            std::fs::write(&tmp, b"new content").unwrap();
            std::fs::rename(tmp, &target_file).unwrap();
        }
        api::recover_plugin_startup_for_test(&restarted).unwrap();
        api::reconcile_plugin_pending_for_test(&restarted).unwrap();
        let _ = api::run_plugin_reconcile_for_test(
            &restarted,
            domain::PluginOperationId::from_uuid(op2_id),
        );
        let op = store
            .get_plugin_operation_admin(op2_id)
            .unwrap()
            .unwrap()
            .operation;
        assert!(target_file.exists());
        if replace {
            assert_eq!(std::fs::read(&target_file).unwrap(), b"new content");
            assert_eq!(op.state, PluginOperationState::Cancelled);
        }
        assert!(
            op.state.is_terminal() && op.state != PluginOperationState::Succeeded,
            "state={:?} phase={}",
            op.state,
            op.phase
        );
    }
}

#[tokio::test]
async fn review_5ee_confirmation_reservation() {
    confirmation_reservation(false).await;
}

#[tokio::test]
async fn review_697_two_previews() {
    confirmation_reservation(true).await;
}

async fn confirmation_reservation(two_previews: bool) {
    let env = HttpEnv::new().await;
    let dl_root = env._dir.path().join("dl-root-res");
    std::fs::create_dir_all(&dl_root).unwrap();
    let target_file = dl_root.join("movie.mkv");
    std::fs::write(&target_file, b"video-bytes").unwrap();
    let canon_root = std::fs::canonicalize(&dl_root).unwrap();
    let canon_file = std::fs::canonicalize(&target_file).unwrap();

    let qb = FakeServer::start(|req, stream| {
        if req.raw.starts_with("POST /api/v2/auth/login") {
            respond(stream, "200 OK", "Set-Cookie: SID=fake; Path=/\r\n", b"Ok.");
        } else if req.raw.starts_with("GET /api/v2/torrents/info") {
            respond(stream, "200 OK", "", b"[]");
        } else {
            respond(stream, "404 Not Found", "", b"not found");
        }
    });
    let dl = domain::DownloaderId::new();
    env.state
        .store()
        .insert_downloader(&store::DownloaderRow {
            id: dl,
            name: "U5-DL".into(),
            kind: "qbittorrent".into(),
            url: qb.url(),
            username: Some("admin".into()),
            password: Some("admin".into()),
            api_key: None,
            category: None,
            path_maps: vec![downloader::PathMap::new(
                canon_root.to_string_lossy().as_ref(),
                canon_root.clone(),
            )],
            is_default: false,
            enabled: true,
        })
        .unwrap();
    let site = env.insert_site("U5-Site");
    let pid = "org.example.u5cleanup";
    let pkg = build_ui_pkg(
        pid,
        "u5CleanupRemote",
        &["read:boost", "command:downloader.delete-files"],
        Some(&["command:downloader.delete-files"]),
        None,
    );
    let pkg_hash = sha256_hex(&pkg);
    let grants = json!([
        { "capability": "read:boost", "scope": "Global", "sensitive": false },
        { "capability": "command:downloader.delete-files", "scope": { "Object": { "kind": "downloader", "id": dl.to_string() } }, "sensitive": true },
    ]);
    let installed = env.install_pkg(&pkg, grants).await;
    env.enable_plugin(pid, installed["revision"].as_i64().unwrap(), "en-u5")
        .await;
    grant_ui_trust(&env, pid).await;

    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let store = env.state.store();
    let tag = format!("cm:plugin:{pid}:task:tf-u5");
    let hash = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    store
        .accept_download_operation(&AcceptDownloadOperationInput {
            operation_id: "op-u5".into(),
            idempotency_key: "ik-u5".into(),
            source_kind: "boost".into(),
            subscribe_id: None,
            plugin_id: Some(pid.into()),
            subject: pid.into(),
            cause_id: "seed".into(),
            site_id: Some(site),
            downloader_id: Some(dl),
            endpoint_fingerprint: None,
            enclosure: "https://pt.example/u5.torrent".into(),
            ownership_tag: tag.clone(),
            info_hash: Some(hash.into()),
            bytes_digest: Some("dig-u5".into()),
            verified_bytes: Some(11),
            request_digest: "req-u5".into(),
            now_utc: now,
        })
        .unwrap();
    store
        .record_download_ownership(&RecordDownloadOwnershipInput {
            downloader_id: dl,
            ownership_tag: tag.clone(),
            info_hash: Some(hash.into()),
            operation_id: "op-u5".into(),
            subscribe_id: None,
            plugin_id: Some(pid.into()),
            subject: pid.into(),
            site_id: Some(site),
            enclosure: "https://pt.example/u5.torrent".into(),
            ownership_state: DownloadOwnershipState::Deleted,
            provenance_kind: DownloadProvenanceKind::CreatedFresh,
            verified_bytes: Some(11),
            bytes_digest: Some("dig-u5".into()),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            fresh_creation_proof: None,
            now_utc: now,
        })
        .unwrap();
    store
        .upsert_boost_task_fact(&UpsertBoostTaskFactInput {
            task_fact_id: "tf-u5".into(),
            plugin_id: pid.into(),
            quota_key: format!("{pid}:{dl}"),
            downloader_id: dl,
            ownership_tag: tag,
            info_hash: hash.into(),
            site_id: Some(site),
            state: BoostTaskState::RetainedOnly,
            occupied_bytes: 0,
            retained_bytes: 11,
            hr_active: Some(false),
            hr_until: None,
            hold_until: None,
            free_until: None,
            protection_state: BoostProtectionState::Eligible,
            protection_reason: None,
            observed_at: now,
            expected_revision: None,
            now_utc: now,
        })
        .unwrap();
    let plan_json =
        super::super::plugin_http_support::plugins_fixture::cleanup_plan_json_with_identities(
            &store,
            "tf-u5",
            &canon_root,
            &[&canon_root],
            &[&canon_file],
        );
    store
        .prepare_boost_cleanup_plan(&store::PrepareBoostCleanupPlanInput {
            task_fact_id: "tf-u5".into(),
            expected_revision: 1,
            cleanup_plan_handle: "plan-u5".into(),
            cleanup_plan_json: plan_json,
            ttl_secs: 600,
            now_utc: now,
        })
        .unwrap();

    let (st_p, _, b_p) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/{pid}/brush-cleanup-preview?plan_handle=plan-u5"),
            Some(TOKEN),
            &[
                ("x-plugin-package", pkg_hash.as_str()),
                ("x-plugin-generation", "1"),
            ],
            None,
        ))
        .await;
    let prev = assert_ok(st_p, &b_p, StatusCode::OK);
    let tok = prev["confirmation_token"].as_str().unwrap().to_string();
    let plan_rev = prev["revision"].as_i64().unwrap();
    let tok2 = if two_previews {
        let (st_p2, _, b_p2) = env
            .send(req_json(
                "GET",
                &format!("/api/v1/plugins/{pid}/brush-cleanup-preview?plan_handle=plan-u5"),
                Some(TOKEN),
                &[
                    ("x-plugin-package", pkg_hash.as_str()),
                    ("x-plugin-generation", "1"),
                ],
                None,
            ))
            .await;
        let prev2 = assert_ok(st_p2, &b_p2, StatusCode::OK);
        assert_eq!(plan_rev, prev2["revision"].as_i64().unwrap());
        prev2["confirmation_token"].as_str().unwrap().to_string()
    } else {
        tok.clone()
    };

    // Concurrent confirmations with DIFFERENT idempotency keys accept at most one command.
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let submit =
        |idem: &'static str, tok: String, barrier: std::sync::Arc<tokio::sync::Barrier>| {
            let app = env.app.clone();
            let pkg_hash = pkg_hash.clone();
            async move {
                barrier.wait().await;
                let req = req_json(
                    "POST",
                    &format!("/api/v1/plugins/{pid}/commands"),
                    Some(TOKEN),
                    &[
                        ("x-plugin-package", &pkg_hash),
                        ("x-plugin-generation", "1"),
                        ("idempotency-key", idem),
                    ],
                    Some(json!({
                        "kind": "downloader.delete-files",
                        "payload": {
                            "host_file_plan_handle": "plan-u5",
                            "revision": plan_rev,
                            "confirmation_token": tok,
                        }
                    })),
                );
                let resp = tower::ServiceExt::oneshot(app, req).await.unwrap();
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
                (status, body)
            }
        };
    let (r1, r2) = tokio::join!(
        submit("u5-k1", tok.clone(), barrier.clone()),
        submit("u5-k2", tok2.clone(), barrier),
    );
    let accepted: Vec<_> = [r1, r2]
        .into_iter()
        .filter(|(st, _)| *st == StatusCode::ACCEPTED)
        .collect();
    assert_eq!(accepted.len(), 1, "expected exactly 1 accepted command");
    let accepted_op_id = accepted[0].1["data"]["operation_id"]
        .as_str()
        .unwrap()
        .to_string();
    if two_previews {
        // Replaying the winning idempotency key returns the original operation.
        let win_key = store
            .with_read(store::Db::App, |c| {
                Ok(c.query_row(
                    "SELECT idempotency_key FROM plugin_operations WHERE operation_id=?1",
                    [&accepted_op_id],
                    |r| r.get::<_, String>(0),
                )?)
            })
            .unwrap();
        let win_tok = if win_key == "u5-k1" { &tok } else { &tok2 };
        let (st_rep, _, b_rep) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/plugins/{pid}/commands"),
                Some(TOKEN),
                &[
                    ("x-plugin-package", pkg_hash.as_str()),
                    ("x-plugin-generation", "1"),
                    ("idempotency-key", &win_key),
                ],
                Some(json!({
                    "kind": "downloader.delete-files",
                    "payload": {
                        "host_file_plan_handle": "plan-u5",
                        "revision": plan_rev,
                        "confirmation_token": win_tok,
                    }
                })),
            ))
            .await;
        let replayed = assert_ok(st_rep, &b_rep, StatusCode::ACCEPTED);
        assert_eq!(replayed["operation_id"], json!(accepted_op_id));
        return;
    }

    // Same idempotency key replays the exact same operation_id.
    let idem_win = if store
        .with_read(store::Db::App, |c| {
            Ok(c.query_row(
                "SELECT idempotency_key FROM plugin_operations WHERE operation_id=?1",
                [&accepted_op_id],
                |r| r.get::<_, String>(0),
            )?)
        })
        .unwrap()
        == "u5-k1"
    {
        "u5-k1"
    } else {
        "u5-k2"
    };
    let (st_rep, _, b_rep) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("x-plugin-package", pkg_hash.as_str()),
                ("x-plugin-generation", "1"),
                ("idempotency-key", idem_win),
            ],
            Some(json!({
                "kind": "downloader.delete-files",
                "payload": {
                    "host_file_plan_handle": "plan-u5",
                    "revision": plan_rev,
                    "confirmation_token": tok,
                }
            })),
        ))
        .await;
    let replayed = assert_ok(st_rep, &b_rep, StatusCode::ACCEPTED);
    assert_eq!(replayed["operation_id"], json!(accepted_op_id));
}
