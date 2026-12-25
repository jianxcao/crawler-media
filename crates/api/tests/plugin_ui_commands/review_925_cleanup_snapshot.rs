use serde_json::Value;

use super::*;

fn ui_query_req_gen(
    pid: &str,
    pkg: &[u8],
    generation: &str,
    name: &str,
    input: Value,
) -> axum::http::Request<axum::body::Body> {
    req_json(
        "POST",
        &format!("/api/v1/plugins/{pid}/ui/query"),
        Some(TOKEN),
        &[
            ("x-plugin-package", &sha256_hex(pkg)),
            ("x-plugin-generation", generation),
        ],
        Some(json!({ "name": name, "input": input })),
    )
}

fn ui_query_req(
    pid: &str,
    pkg: &[u8],
    name: &str,
    input: Value,
) -> axum::http::Request<axum::body::Body> {
    ui_query_req_gen(pid, pkg, "1", name, input)
}

#[tokio::test]
async fn review_925_retry_prepared_cleanup() {
    let env = HttpEnv::new().await;
    let root = env._dir.path().join("retained");
    std::fs::create_dir_all(&root).unwrap();
    let video = root.join("kept.mkv");
    std::fs::write(&video, b"keep").unwrap();
    let server = FakeQbit::start(&root, "5656565656565656565656565656565656565656", "other");
    let a = insert_qbit_downloader(&env, "A", &server.url(), &root);
    let site = env.insert_site("RetrySite");
    let other = env._dir.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let qb_b = FakeQbit::start(&other, "7878787878787878787878787878787878787878", "second");
    let b = insert_qbit_downloader(&env, "B", &qb_b.url(), &other);
    let (pid, pkg) = setup_both_authorized(&env, a, b).await;
    let s = env.state.store();
    let tf = seed_cm_boost_task(
        &s,
        a,
        site,
        "z",
        "3434343434343434343434343434343434343434",
        BoostTaskState::Seeding,
        4,
        0,
        Some(false),
        None,
    );
    let plan = plugin_http_support::plugins_fixture::cleanup_plan_json_with_identities(
        &s,
        &tf,
        &root,
        &[&root],
        &[&video],
    );
    s.mark_boost_task_retained_with_paths(&tf, 1, 4, Some(&plan), 1_700_000_030)
        .unwrap();

    let mut first_res: Option<Value> = None;
    for key in ["first", "retry"] {
        let handle = resolve_owned(&env, &pid, &pkg, &tf).await;
        let (st, _, body) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/plugins/{pid}/commands"),
                Some(TOKEN),
                &[
                    ("x-plugin-package", &sha256_hex(&pkg)),
                    ("x-plugin-generation", "1"),
                    ("idempotency-key", key),
                ],
                Some(json!({
                    "kind": "downloader.prepare-cleanup",
                    "payload": {
                        "owned_task_handles": [handle["handle"]],
                        "expected_revision": handle["revision"],
                    }
                })),
            ))
            .await;
        let accepted = assert_ok(st, &body, StatusCode::ACCEPTED);
        let op_id = Uuid::parse_str(accepted["operation_id"].as_str().unwrap()).unwrap();
        let result = run_op(&env, op_id).await;
        assert!(video.exists());
        assert_eq!(result["state"], "succeeded", "{key}: {result}");
        if let Some(prev) = &first_res {
            assert_eq!(
                result["result"]["plan_handle"], prev["result"]["plan_handle"],
                "retry must reuse the same plan_handle"
            );
            assert_eq!(result["result"]["revision"], prev["result"]["revision"]);
            assert_eq!(
                result["result"]["expires_at"], prev["result"]["expires_at"],
                "retry must not extend expiry"
            );
        } else {
            first_res = Some(result);
        }
    }

    // Started execution (cleanup_progress_json present) must NOT be reused.
    let first_handle = first_res.as_ref().unwrap()["result"]["plan_handle"]
        .as_str()
        .unwrap()
        .to_string();
    let first_rev = first_res.as_ref().unwrap()["result"]["revision"]
        .as_i64()
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    s.record_boost_cleanup_progress(
        &first_handle,
        first_rev,
        r#"{"status":"deleting","deleted_paths":[],"deleted_count":0,"total_targets":1}"#,
        now,
    )
    .unwrap();
    let handle_after_progress = resolve_owned(&env, &pid, &pkg, &tf).await;
    let (st, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &sha256_hex(&pkg)),
                ("x-plugin-generation", "1"),
                ("idempotency-key", "after-progress"),
            ],
            Some(json!({
                "kind": "downloader.prepare-cleanup",
                "payload": {
                    "owned_task_handles": [handle_after_progress["handle"]],
                    "expected_revision": handle_after_progress["revision"],
                }
            })),
        ))
        .await;
    let accepted = assert_ok(st, &body, StatusCode::ACCEPTED);
    let op_id = Uuid::parse_str(accepted["operation_id"].as_str().unwrap()).unwrap();
    let result = run_op(&env, op_id).await;
    assert_eq!(result["state"], "rejected", "{result}");
    assert!(video.exists());
}

#[tokio::test]
async fn review_925_ledger_snapshot() {
    let env = HttpEnv::new().await;
    let hash = "3434343434343434343434343434343434343434";
    let root_a = env._dir.path().join("dl-a");
    let root_b = env._dir.path().join("dl-b");
    std::fs::create_dir_all(&root_a).unwrap();
    std::fs::create_dir_all(&root_b).unwrap();
    let qb_a = FakeQbit::start(&root_a, hash, "z");
    let qb_b = FakeQbit::start(&root_b, hash, "a");
    let a = insert_qbit_downloader(&env, "A", &qb_a.url(), &root_a);
    let b = insert_qbit_downloader(&env, "B", &qb_b.url(), &root_b);
    let site = env.insert_site("BindSite");
    let (pid, pkg) = setup_both_authorized(&env, a, b).await;
    let s = env.state.store();

    // Empty snapshot first.
    let (st_empty, _, body_empty) = env
        .send(ui_query_req(&pid, &pkg, "boost.snapshot", json!({})))
        .await;
    let empty_snap = assert_ok(st_empty, &body_empty, StatusCode::OK);
    assert!(empty_snap["tasks"].as_array().unwrap().is_empty());
    assert_eq!(empty_snap["disk"]["status"], "unknown");

    // Grant kv capability so we can persist and read back last_cycle from the same local DB snapshot.
    env.disable_plugin(&pid, env.get_plugin_rev(&pid).await, "dis-kv")
        .await;
    let p_cur = s.get_plugin(&pid).unwrap().unwrap();
    let updated = s
        .replace_plugin_grants(
            &pid,
            &p_cur.package_hash,
            p_cur.revision,
            &[
                store::plugins::PluginGrant {
                    capability: "read:boost".into(),
                    scope: store::plugins::PluginGrantScope::Global,
                    sensitive: false,
                },
                store::plugins::PluginGrant {
                    capability: "kv".into(),
                    scope: store::plugins::PluginGrantScope::Global,
                    sensitive: false,
                },
            ],
        )
        .unwrap();
    env.enable_plugin(&pid, updated.revision, "en-kv").await;
    let gen_str = s.get_plugin(&pid).unwrap().unwrap().generation.to_string();

    // Seed last_cycle in plugin KV state and a task on A.
    let plugin = s.get_plugin(&pid).unwrap().unwrap();
    let auth = s.issue_plugin_state_authority(&plugin, None).unwrap();
    s.plugin_state_put(
        &auth,
        store::plugins::PluginStateKind::Kv,
        "last_cycle",
        br#"{"cycle":42,"ok":true}"#,
        0,
    )
    .unwrap();
    seed_cm_boost_task(
        &s,
        a,
        site,
        "z",
        hash,
        BoostTaskState::Seeding,
        10,
        0,
        Some(false),
        None,
    );

    let (st, _, body) = env
        .send(ui_query_req_gen(
            &pid,
            &pkg,
            &gen_str,
            "boost.snapshot",
            json!({ "downloader_id": a }),
        ))
        .await;
    let snap = assert_ok(st, &body, StatusCode::OK);
    assert_eq!(snap["tasks"].as_array().unwrap().len(), 1);
    assert_ne!(
        snap["tasks"][0]["title"], "Task-z",
        "unexpected live task title"
    );
    assert_eq!(snap["disk"]["status"], "unknown", "{snap}");
    assert_eq!(snap["last_cycle"]["cycle"], 42, "{snap}");

    // Filtering by B returns empty tasks from the same ledger snapshot.
    let (st_b, _, body_b) = env
        .send(ui_query_req_gen(
            &pid,
            &pkg,
            &gen_str,
            "boost.snapshot",
            json!({ "downloader_id": b }),
        ))
        .await;
    let snap_b = assert_ok(st_b, &body_b, StatusCode::OK);
    assert!(snap_b["tasks"].as_array().unwrap().is_empty());
    assert_eq!(snap_b["disk"]["status"], "unknown");

    // Live HTTP brush-state endpoint still probes downloader and sees live Task-z.
    let (st_live, _, body_live) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/{pid}/brush-state?downloader_id={a}"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let live = assert_ok(st_live, &body_live, StatusCode::OK);
    assert_eq!(live["tasks"][0]["title"], "Task-z", "{live}");
}

#[tokio::test]
async fn review_925_site_and_control_authz() {
    let env = HttpEnv::new().await;
    let pid = "cm.boost";
    let site = env.insert_site("AuthzSite");
    let dl = env.insert_downloader("AuthzDl");
    let pkg = build_cmd_ui_package(
        pid,
        "1.0.0",
        "g5Authz",
        &[
            "read:sites",
            "read:boost",
            "command:site.check-in",
            "command:site.verify-session",
            "command:downloader.control",
        ],
    );
    env.install_pkg(
        &pkg,
        json!([
            { "capability": "read:sites", "scope": "Global", "sensitive": false },
            { "capability": "read:boost", "scope": "Global", "sensitive": false },
            { "capability": "command:site.check-in", "scope": { "Site": site }, "sensitive": false },
            { "capability": "command:downloader.control", "scope": { "Object": { "kind": "downloader", "id": dl } }, "sensitive": false }
        ]),
    )
    .await;
    env.enable_plugin(pid, env.get_plugin_rev(pid).await, "en-g5")
        .await;
    grant_ui_trust(&env, pid).await;

    let (st_h, _, body_h) = env
        .send(ui_query_req(
            pid,
            &pkg,
            "handles.resolve",
            json!({ "kind": "site", "id": site }),
        ))
        .await;
    let site_h = assert_ok(st_h, &body_h, StatusCode::OK);

    // Exact site.check-in succeeds (202); ungranted site.verify-session is 403.
    let (st_ci, _, body_ci) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &sha256_hex(&pkg)),
                ("x-plugin-generation", "1"),
                ("idempotency-key", "g5-ci"),
            ],
            Some(
                json!({ "kind": "site.check-in", "payload": { "site_handle": site_h["handle"] } }),
            ),
        ))
        .await;
    assert_eq!(st_ci, StatusCode::ACCEPTED, "{body_ci}");
    let ci_op = Uuid::parse_str(body_ci["data"]["operation_id"].as_str().unwrap()).unwrap();
    let _ = run_op(&env, ci_op).await;

    let (st_vs, _, body_vs) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &sha256_hex(&pkg)),
                ("x-plugin-generation", "1"),
                ("idempotency-key", "g5-vs"),
            ],
            Some(json!({ "kind": "site.verify-session", "payload": { "site_handle": site_h["handle"] } })),
        ))
        .await;
    assert_eq!(st_vs, StatusCode::FORBIDDEN, "{body_vs}");

    // Seed owned task and verify downloader.control accepts handle+revision and rejects raw info_hash.
    let s = env.state.store();
    let hash = "8888888888888888888888888888888888888888";
    seed_cm_boost_task(
        &s,
        dl,
        site,
        "g5-task",
        hash,
        BoostTaskState::Seeding,
        10,
        0,
        Some(false),
        None,
    );
    let task_h = resolve_owned(&env, pid, &pkg, "tf-g5-task").await;
    let (st_ctl, _, body_ctl) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &sha256_hex(&pkg)),
                ("x-plugin-generation", "1"),
                ("idempotency-key", "g5-ctl-ok"),
            ],
            Some(json!({
                "kind": "downloader.control",
                "payload": {
                    "owned_task_handle": task_h["handle"],
                    "action": "pause",
                    "revision": task_h["revision"].to_string(),
                }
            })),
        ))
        .await;
    assert_eq!(st_ctl, StatusCode::ACCEPTED, "{body_ctl}");
    let ctl_op = Uuid::parse_str(body_ctl["data"]["operation_id"].as_str().unwrap()).unwrap();
    let _ = run_op(&env, ctl_op).await;

    let (st_raw, _, body_raw) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &sha256_hex(&pkg)),
                ("x-plugin-generation", "1"),
                ("idempotency-key", "g5-ctl-raw"),
            ],
            Some(json!({
                "kind": "downloader.control",
                "payload": {
                    "owned_task_handle": task_h["handle"],
                    "info_hash": hash,
                    "action": "pause",
                    "revision": task_h["revision"].to_string(),
                }
            })),
        ))
        .await;
    assert_eq!(st_raw, StatusCode::BAD_REQUEST, "{body_raw}");

    // Drain, switch to exact site.verify-session grant, verify it passes while site.check-in is revoked.
    env.disable_plugin(pid, env.get_plugin_rev(pid).await, "dis-g5-1")
        .await;
    let plugin = s.get_plugin(pid).unwrap().unwrap();
    let updated = s
        .replace_plugin_grants(
            pid,
            &plugin.package_hash,
            plugin.revision,
            &[
                store::plugins::PluginGrant {
                    capability: "read:sites".into(),
                    scope: store::plugins::PluginGrantScope::Global,
                    sensitive: false,
                },
                store::plugins::PluginGrant {
                    capability: "command:site.verify-session".into(),
                    scope: store::plugins::PluginGrantScope::Site(site),
                    sensitive: false,
                },
            ],
        )
        .unwrap();
    env.enable_plugin(pid, updated.revision, "en-g5-2").await;
    let gen2 = s.get_plugin(pid).unwrap().unwrap().generation.to_string();
    let (st_h2, _, body_h2) = env
        .send(ui_query_req_gen(
            pid,
            &pkg,
            &gen2,
            "handles.resolve",
            json!({ "kind": "site", "id": site }),
        ))
        .await;
    let site_h2 = assert_ok(st_h2, &body_h2, StatusCode::OK);
    let (st_vs_ok, _, body_vs_ok) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &sha256_hex(&pkg)),
                ("x-plugin-generation", &gen2),
                ("idempotency-key", "g5-vs-ok"),
            ],
            Some(json!({ "kind": "site.verify-session", "payload": { "site_handle": site_h2["handle"] } })),
        ))
        .await;
    assert_eq!(st_vs_ok, StatusCode::ACCEPTED, "{body_vs_ok}");
    let vs_op = Uuid::parse_str(body_vs_ok["data"]["operation_id"].as_str().unwrap()).unwrap();
    let _ = run_op(&env, vs_op).await;

    let (st_revoked, _, body_revoked) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &sha256_hex(&pkg)),
                ("x-plugin-generation", &gen2),
                ("idempotency-key", "g5-ci-revoked"),
            ],
            Some(
                json!({ "kind": "site.check-in", "payload": { "site_handle": site_h2["handle"] } }),
            ),
        ))
        .await;
    assert_eq!(st_revoked, StatusCode::FORBIDDEN, "{body_revoked}");
}

#[path = "review_a285_ui.rs"]
mod review_a285_ui;
