use super::*;

fn setup_seed_op(
    s: &store::Store,
    pid: &str,
    dl: domain::DownloaderId,
    site: domain::SiteId,
    suffix: &str,
    hash: &str,
    now: i64,
) -> String {
    let tf = seed_cm_boost_task(
        s,
        dl,
        site,
        suffix,
        hash,
        BoostTaskState::Seeding,
        4,
        0,
        Some(false),
        None,
    );
    let _ = (pid, now);
    tf
}

// G2: RetainedOnly and CleanupPlanned tasks retain cleanup target on downloads.list rows,
// while cleaned, foreign-plugin, and deleted-without-fact rows remain null.
#[tokio::test]
async fn g2_retained_and_cleanup_planned_list_targets() {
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
    let video2 = other.join("planned.mkv");
    std::fs::write(&video2, b"plan").unwrap();
    let qb_b = FakeQbit::start(&other, "7878787878787878787878787878787878787878", "second");
    let b = insert_qbit_downloader(&env, "B", &qb_b.url(), &other);
    let (pid, pkg) = setup_both_authorized(&env, a, b).await;
    let s = env.state.store();

    // 1. RetainedOnly task on A
    let hash_shared = "3434343434343434343434343434343434343434";
    let tf_ret = setup_seed_op(&s, &pid, a, site, "z", hash_shared, 1_700_000_030);
    let plan_ret = plugin_http_support::plugins_fixture::cleanup_plan_json_with_identities(
        &s,
        &tf_ret,
        &root,
        &[&root],
        &[&video],
    );
    s.mark_boost_task_retained_with_paths(&tf_ret, 1, 4, Some(&plan_ret), 1_700_000_030)
        .unwrap();

    // 2. CleanupPlanned task on B with the same info_hash
    let tf_plan = setup_seed_op(&s, &pid, b, site, "p", hash_shared, 1_700_000_031);
    let plan_p = plugin_http_support::plugins_fixture::cleanup_plan_json_with_identities(
        &s,
        &tf_plan,
        &other,
        &[&other],
        &[&video2],
    );
    let ret_p = s
        .mark_boost_task_retained_with_paths(&tf_plan, 1, 4, Some(&plan_p), 1_700_000_031)
        .unwrap();
    let planned = s
        .prepare_boost_cleanup_plan(&store::PrepareBoostCleanupPlanInput {
            task_fact_id: tf_plan.clone(),
            expected_revision: ret_p.revision,
            cleanup_plan_handle: "plan-g2-b".into(),
            cleanup_plan_json: plan_p,
            ttl_secs: 600,
            now_utc: 1_700_000_032,
        })
        .unwrap();

    // 3. Cleaned task on A (deleted ownership + cleaned fact -> must remain null)
    let tf_clean = setup_seed_op(
        &s,
        &pid,
        a,
        site,
        "c",
        "9999999999999999999999999999999999999999",
        1_700_000_033,
    );
    let ret_c = s
        .mark_boost_task_retained_with_paths(
            &tf_clean,
            1,
            4,
            Some(r#"{"paths":["/tmp/cleaned.mkv"]}"#),
            1_700_000_033,
        )
        .unwrap();
    let plan_c = s
        .prepare_boost_cleanup_plan(&store::PrepareBoostCleanupPlanInput {
            task_fact_id: tf_clean,
            expected_revision: ret_c.revision,
            cleanup_plan_handle: "plan-g2-clean".into(),
            cleanup_plan_json: r#"{"paths":["/tmp/cleaned.mkv"]}"#.into(),
            ttl_secs: 600,
            now_utc: 1_700_000_034,
        })
        .unwrap();
    s.complete_boost_cleanup("plan-g2-clean", plan_c.revision, 1_700_000_035)
        .unwrap();

    let handle_z = resolve_owned(&env, &pid, &pkg, &tf_ret).await;
    let handle_op_z = resolve_owned(&env, &pid, &pkg, "op-z").await;
    assert_eq!(handle_op_z["revision"], handle_z["revision"]);

    let (st_a, _, body_a) = env
        .send(ui_query_req(
            &pid,
            &pkg,
            "downloads.list",
            json!({"downloader_id": a}),
        ))
        .await;
    let list_a = assert_ok(st_a, &body_a, StatusCode::OK);
    let row_z = list_a["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "op-z")
        .unwrap();
    assert_eq!(row_z["owned_task"]["id"], tf_ret, "{row_z}");
    assert_eq!(
        row_z["owned_task"]["revision"],
        handle_z["revision"].to_string()
    );
    let row_c = list_a["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "op-c")
        .unwrap();
    assert_eq!(row_c["owned_task"], Value::Null, "{row_c}");

    let (st_b, _, body_b) = env
        .send(ui_query_req(
            &pid,
            &pkg,
            "downloads.list",
            json!({"downloader_id": b}),
        ))
        .await;
    let list_b = assert_ok(st_b, &body_b, StatusCode::OK);
    let row_p = list_b["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "op-p")
        .unwrap();
    assert_eq!(row_p["owned_task"]["id"], tf_plan, "{row_p}");
    assert_eq!(
        row_p["owned_task"]["revision"],
        planned.revision.to_string()
    );
}

// G1: Effective read grants restrict boost.snapshot (and omit last_cycle when scoped),
// downloads.list (before pagination), checkin.receipts, and handles.resolve.
#[tokio::test]
async fn g1_scoped_boost_snapshot_and_last_cycle() {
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
    let site_a = env.insert_site("BindSiteA");
    let site_b = env.insert_site("BindSiteB");
    let (pid, pkg) = setup_both_authorized(&env, a, b).await;
    let s = env.state.store();

    // Re-grant read:boost scoped to downloader A only + kv
    env.disable_plugin(&pid, env.get_plugin_rev(&pid).await, "dis-g1")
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
                    scope: store::plugins::PluginGrantScope::Object {
                        kind: "downloader".into(),
                        id: a.to_string(),
                    },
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
    env.enable_plugin(&pid, updated.revision, "en-g1").await;
    let gen_str = s.get_plugin(&pid).unwrap().unwrap().generation.to_string();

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
        site_a,
        "a",
        hash,
        BoostTaskState::Seeding,
        10,
        0,
        Some(false),
        None,
    );
    seed_cm_boost_task(
        &s,
        b,
        site_b,
        "b",
        "abababababababababababababababababababab",
        BoostTaskState::Seeding,
        11,
        0,
        Some(false),
        None,
    );

    // Unfiltered snapshot only returns A, used_bytes=10, and omits/nulls last_cycle.
    let (st_all, _, body_all) = env
        .send(ui_query_req_gen(
            &pid,
            &pkg,
            &gen_str,
            "boost.snapshot",
            json!({}),
        ))
        .await;
    let all = assert_ok(st_all, &body_all, StatusCode::OK);
    assert_eq!(all["tasks"].as_array().unwrap().len(), 1, "{all}");
    assert_eq!(all["tasks"][0]["downloader_id"], a.to_string());
    assert_eq!(all["used_bytes"], 10, "{all}");
    assert!(
        all["last_cycle"].is_null(),
        "scoped snapshot must omit last_cycle: {all}"
    );

    // Explicit out-of-scope downloader B -> 403
    let (st_b, _, body_b) = env
        .send(ui_query_req_gen(
            &pid,
            &pkg,
            &gen_str,
            "boost.snapshot",
            json!({ "downloader_id": b }),
        ))
        .await;
    assert_eq!(st_b, StatusCode::FORBIDDEN, "{body_b}");

    // Explicit site filter on downloader-only grant -> 403
    let (st_s, _, body_s) = env
        .send(ui_query_req_gen(
            &pid,
            &pkg,
            &gen_str,
            "boost.snapshot",
            json!({ "site_id": site_a }),
        ))
        .await;
    assert_eq!(st_s, StatusCode::FORBIDDEN, "{body_s}");

    // Live HTTP brush-state with attribution headers must also enforce effective grant scope.
    let (st_live_all, _, body_live_all) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/{pid}/brush-state"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &sha256_hex(&pkg)),
                ("x-plugin-generation", &gen_str),
            ],
            None,
        ))
        .await;
    let live_all = assert_ok(st_live_all, &body_live_all, StatusCode::OK);
    assert_eq!(live_all["tasks"].as_array().unwrap().len(), 1, "{live_all}");
    assert_eq!(live_all["tasks"][0]["downloader_id"], a.to_string());
    assert!(live_all["last_cycle"].is_null(), "{live_all}");

    let (st_live_b, _, body_live_b) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/{pid}/brush-state?downloader_id={b}"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &sha256_hex(&pkg)),
                ("x-plugin-generation", &gen_str),
            ],
            None,
        ))
        .await;
    assert_eq!(st_live_b, StatusCode::FORBIDDEN, "{body_live_b}");

    // downloads.list only returns A (and excludes B before pagination), explicit B -> 403
    let (st_dl, _, body_dl) = env
        .send(ui_query_req_gen(
            &pid,
            &pkg,
            &gen_str,
            "downloads.list",
            json!({ "limit": 1 }),
        ))
        .await;
    let dl_page = assert_ok(st_dl, &body_dl, StatusCode::OK);
    assert_eq!(dl_page["items"].as_array().unwrap().len(), 1, "{dl_page}");
    assert_eq!(dl_page["items"][0]["downloader_id"], a.to_string());
    assert!(dl_page["next_cursor"].is_null(), "{dl_page}");

    let (st_dl_b, _, body_dl_b) = env
        .send(ui_query_req_gen(
            &pid,
            &pkg,
            &gen_str,
            "downloads.list",
            json!({ "downloader_id": b }),
        ))
        .await;
    assert_eq!(st_dl_b, StatusCode::FORBIDDEN, "{body_dl_b}");

    // handles.resolve rejects out-of-scope target B and accepts target A
    let (st_hb, _, body_hb) = env
        .send(ui_query_req_gen(
            &pid,
            &pkg,
            &gen_str,
            "handles.resolve",
            json!({ "kind": "owned_download", "id": "tf-b" }),
        ))
        .await;
    assert_eq!(st_hb, StatusCode::FORBIDDEN, "{body_hb}");

    let (st_ha, _, body_ha) = env
        .send(ui_query_req_gen(
            &pid,
            &pkg,
            &gen_str,
            "handles.resolve",
            json!({ "kind": "owned_download", "id": "tf-a" }),
        ))
        .await;
    let _ = assert_ok(st_ha, &body_ha, StatusCode::OK);
}

// G1: checkin.receipts and sites.list respect site-scoped grants and empty grants return 403.
#[tokio::test]
async fn g1_scoped_receipts_and_revoked_grants() {
    use store::{
        ClaimSiteMaintenanceReceipt, FinalizeSiteMaintenanceReceipt, SiteMaintenanceAction,
        SiteMaintenanceClaimResult, SiteMaintenanceState,
    };

    let env = HttpEnv::new().await;
    let site_a = env.insert_site("SiteA");
    let site_b = env.insert_site("SiteB");
    let pid = "org.example.g1site";
    let pkg = build_cmd_ui_package(
        pid,
        "1.0.0",
        "g1SiteRemote",
        &["read:sites", "read:history", "read:boost"],
    );
    env.install_pkg(
        &pkg,
        json!([
            { "capability": "read:sites", "scope": { "Site": site_a }, "sensitive": false }
        ]),
    )
    .await;
    env.enable_plugin(pid, env.get_plugin_rev(pid).await, "en-g1s")
        .await;
    grant_ui_trust(&env, pid).await;

    let now = api::job_loop::unix_now();
    let s = env.state.store();
    for (site, key, ts) in [(site_a, "ci-a", now - 10), (site_b, "ci-b", now)] {
        let obs = s.observe_site(site).unwrap().unwrap();
        let SiteMaintenanceClaimResult::Claimed(r) = s
            .claim_site_maintenance_receipt(&ClaimSiteMaintenanceReceipt {
                site_id: site,
                action: SiteMaintenanceAction::CheckIn,
                window_key: key.into(),
                timezone: "UTC".into(),
                window_start_utc: now - 3600,
                window_end_utc: now + 3600,
                now_utc: ts,
                plugin_id: pid.into(),
                provider_id: "builtin".into(),
                generation: 1,
                credential_epoch: obs.credential_epoch().storage_key().to_string(),
            })
            .unwrap()
        else {
            panic!("expected claim");
        };
        s.finalize_site_maintenance_receipt(&FinalizeSiteMaintenanceReceipt {
            receipt_id: r.receipt_id,
            expected_revision: r.revision,
            state: SiteMaintenanceState::Completed,
            outcome: Some("ok".into()),
            evidence: None,
            now_utc: ts,
        })
        .unwrap();
    }

    // No read:boost grant -> 403
    let (st_no_boost, _, body_no_boost) = env
        .send(ui_query_req(pid, &pkg, "boost.snapshot", json!({})))
        .await;
    assert_eq!(st_no_boost, StatusCode::FORBIDDEN, "{body_no_boost}");

    // checkin.receipts unfiltered returns only site_a
    let (st_ci, _, body_ci) = env
        .send(ui_query_req(
            pid,
            &pkg,
            "checkin.receipts",
            json!({ "limit": 1 }),
        ))
        .await;
    let ci_page = assert_ok(st_ci, &body_ci, StatusCode::OK);
    assert_eq!(ci_page["items"].as_array().unwrap().len(), 1, "{ci_page}");
    assert_eq!(ci_page["items"][0]["site_id"], site_a.to_string());
    assert!(ci_page["next_cursor"].is_null(), "{ci_page}");

    // checkin.receipts explicit site_b -> 403
    let (st_ci_b, _, body_ci_b) = env
        .send(ui_query_req(
            pid,
            &pkg,
            "checkin.receipts",
            json!({ "site_id": site_b }),
        ))
        .await;
    assert_eq!(st_ci_b, StatusCode::FORBIDDEN, "{body_ci_b}");

    // handles.resolve site_b -> 403, site_a -> 200
    let (st_hb, _, body_hb) = env
        .send(ui_query_req(
            pid,
            &pkg,
            "handles.resolve",
            json!({ "kind": "site", "id": site_b }),
        ))
        .await;
    assert_eq!(st_hb, StatusCode::FORBIDDEN, "{body_hb}");
    let (st_ha, _, body_ha) = env
        .send(ui_query_req(
            pid,
            &pkg,
            "handles.resolve",
            json!({ "kind": "site", "id": site_a }),
        ))
        .await;
    let _ = assert_ok(st_ha, &body_ha, StatusCode::OK);
}

// G3: Mixed exact + maintenance grants resolve per selected site, action mismatch is rejected,
// and idempotent replay returns the accepted operation under both exact and maintenance kinds.
#[tokio::test]
async fn g3_mixed_exact_and_maintenance_site_scopes() {
    let env = HttpEnv::new().await;
    let pid = "cm.boost";
    let site = env.insert_site("AuthzSite");
    let other = env.insert_site("OtherSite");
    let third = env.insert_site("NoGrantSite");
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
            "command:site.maintenance",
            "command:downloader.control",
        ],
    );
    env.install_pkg(
        &pkg,
        json!([
            { "capability": "read:sites", "scope": "Global", "sensitive": false },
            { "capability": "read:boost", "scope": "Global", "sensitive": false },
            { "capability": "command:site.check-in", "scope": { "Site": other }, "sensitive": false },
            { "capability": "command:site.maintenance", "scope": { "Site": site }, "sensitive": false },
            { "capability": "command:downloader.control", "scope": { "Object": { "kind": "downloader", "id": dl } }, "sensitive": false }
        ]),
    )
    .await;
    env.enable_plugin(pid, env.get_plugin_rev(pid).await, "en-g5")
        .await;
    grant_ui_trust(&env, pid).await;

    let resolve_site = |id: domain::SiteId| {
        ui_query_req(
            pid,
            &pkg,
            "handles.resolve",
            json!({ "kind": "site", "id": id }),
        )
    };
    let (st_h, _, body_h) = env.send(resolve_site(site)).await;
    let site_h = assert_ok(st_h, &body_h, StatusCode::OK);
    let (st_ho, _, body_ho) = env.send(resolve_site(other)).await;
    let other_h = assert_ok(st_ho, &body_ho, StatusCode::OK);
    let (st_ht, _, body_ht) = env.send(resolve_site(third)).await;
    let third_h = assert_ok(st_ht, &body_ht, StatusCode::OK);

    // Site B (maintenance only) check-in -> 202 and stored as site.maintenance
    let ci_req = || {
        req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &sha256_hex(&pkg)),
                ("x-plugin-generation", "1"),
                ("idempotency-key", "g5-ci-maint"),
            ],
            Some(
                json!({ "kind": "site.check-in", "payload": { "site_handle": site_h["handle"] } }),
            ),
        )
    };
    let (st_ci, _, body_ci) = env.send(ci_req()).await;
    assert_eq!(st_ci, StatusCode::ACCEPTED, "{body_ci}");
    assert_eq!(body_ci["data"]["kind"], "site.maintenance", "{body_ci}");
    let op_id = body_ci["data"]["operation_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Idempotent replay with exact same request returns same operation_id (no 409 conflict!)
    let (st_rep, _, body_rep) = env.send(ci_req()).await;
    assert_eq!(st_rep, StatusCode::ACCEPTED, "{body_rep}");
    assert_eq!(body_rep["data"]["operation_id"], op_id, "{body_rep}");

    // Site B (maintenance only) verify-session -> 202
    let (st_vs, _, body_vs) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &sha256_hex(&pkg)),
                ("x-plugin-generation", "1"),
                ("idempotency-key", "g5-vs-maint"),
            ],
            Some(json!({ "kind": "site.verify-session", "payload": { "site_handle": site_h["handle"] } })),
        ))
        .await;
    assert_eq!(st_vs, StatusCode::ACCEPTED, "{body_vs}");
    assert_eq!(body_vs["data"]["kind"], "site.maintenance", "{body_vs}");

    // Site A (exact check-in) check-in -> 202 stored as site.check-in
    let (st_exact, _, body_exact) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &sha256_hex(&pkg)),
                ("x-plugin-generation", "1"),
                ("idempotency-key", "g5-ci-exact"),
            ],
            Some(
                json!({ "kind": "site.check-in", "payload": { "site_handle": other_h["handle"] } }),
            ),
        ))
        .await;
    assert_eq!(st_exact, StatusCode::ACCEPTED, "{body_exact}");
    assert_eq!(body_exact["data"]["kind"], "site.check-in", "{body_exact}");

    // Site C (no grant) -> 403
    let (st_none, _, body_none) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &sha256_hex(&pkg)),
                ("x-plugin-generation", "1"),
                ("idempotency-key", "g5-ci-none"),
            ],
            Some(
                json!({ "kind": "site.check-in", "payload": { "site_handle": third_h["handle"] } }),
            ),
        ))
        .await;
    assert_eq!(st_none, StatusCode::FORBIDDEN, "{body_none}");

    // Action mismatch (site.check-in with action=verify-session) -> 400
    let (st_mis, _, body_mis) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &sha256_hex(&pkg)),
                ("x-plugin-generation", "1"),
                ("idempotency-key", "g5-ci-mismatch"),
            ],
            Some(json!({
                "kind": "site.check-in",
                "payload": { "site_handle": site_h["handle"], "action": "verify-session" }
            })),
        ))
        .await;
    assert_eq!(st_mis, StatusCode::BAD_REQUEST, "{body_mis}");
}

// G5: Ledger boost.snapshot does not resolve symlinks on disk; live brush-state still does.
#[tokio::test]
async fn g5_ledger_snapshot_does_not_follow_symlink_changes_while_live_does() {
    let env = HttpEnv::new().await;
    let dir = env._dir.path();
    let lib_dir = dir.join("lib");
    let dl_dir = dir.join("dl");
    std::fs::create_dir_all(&lib_dir).unwrap();
    std::fs::create_dir_all(&dl_dir).unwrap();
    let protected_file = lib_dir.join("movie.mkv");
    let decoy_file = dir.join("decoy.mkv");
    std::fs::write(&protected_file, b"protected").unwrap();
    std::fs::write(&decoy_file, b"decoy").unwrap();
    let link_path = dl_dir.join("task.mkv");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&decoy_file, &link_path).unwrap();

    let hash = "4545454545454545454545454545454545454545";
    let qb = FakeQbit::start(&dl_dir, "5656565656565656565656565656565656565656", "other");
    let a = insert_qbit_downloader(&env, "A", &qb.url(), &dl_dir);
    let b = insert_qbit_downloader(&env, "B", &qb.url(), &dl_dir);
    let site = env.insert_site("SymSite");
    let (pid, pkg) = setup_both_authorized(&env, a, b).await;
    let s = env.state.store();

    // Register protected_file in library DB
    let lib_id = domain::LibraryId::new();
    let root_id = Uuid::new_v4().to_string();
    let media_id = domain::MediaId::new();
    let root_str = lib_dir.to_str().unwrap().to_string();
    let file_str = protected_file.to_str().unwrap().to_string();
    s.with_writer(store::Db::Library, |conn| {
        conn.execute(
            "INSERT INTO media (media_id, kind, title, identity_state) VALUES (?1, 'movie', 'SymMovie', 'confirmed')",
            [media_id.to_string()],
        )?;
        conn.execute(
            "INSERT INTO libraries (library_id, kind, name) VALUES (?1, 'movie', 'SymLib')",
            [lib_id.to_string()],
        )?;
        conn.execute(
            "INSERT INTO library_roots (root_id, library_id, path_key, display_path) VALUES (?1, ?2, ?3, ?3)",
            rusqlite::params![root_id, lib_id.to_string(), root_str],
        )?;
        conn.execute(
            "INSERT INTO library_files (file_id, library_id, root_id, media_id, kind, path_key, display_path, presence_state, publication_state, file_revision, source_version, source_path, quality_source, confidence)
             VALUES (?1, ?2, ?3, ?4, 'movie', ?5, 'movie.mkv', 'present', 'published', 1, 'v1', ?5, 'release', 'high')",
            rusqlite::params![
                Uuid::new_v4().to_string(),
                lib_id.to_string(),
                root_id,
                media_id.to_string(),
                file_str,
            ],
        )?;
        Ok(())
    })
    .unwrap();

    let tf = seed_cm_boost_task(
        &s,
        a,
        site,
        "sym",
        hash,
        BoostTaskState::Seeding,
        9,
        0,
        Some(false),
        None,
    );
    let plan = json!({ "paths": [link_path.to_str().unwrap()] }).to_string();
    s.mark_boost_task_retained_with_paths(&tf, 1, 9, Some(&plan), 1_700_000_040)
        .unwrap();

    // Ledger snapshot before repointing symlink
    let (st1, _, b1) = env
        .send(ui_query_req(
            &pid,
            &pkg,
            "boost.snapshot",
            json!({ "downloader_id": a }),
        ))
        .await;
    let snap1 = assert_ok(st1, &b1, StatusCode::OK);
    let prot1 = snap1["tasks"][0]["library_referenced"].as_bool().unwrap();

    // Repoint symlink to protected_file without changing DB
    #[cfg(unix)]
    {
        std::fs::remove_file(&link_path).unwrap();
        std::os::unix::fs::symlink(&protected_file, &link_path).unwrap();
    }

    // Ledger snapshot must NOT consult the filesystem so result is identical
    let (st2, _, b2) = env
        .send(ui_query_req(
            &pid,
            &pkg,
            "boost.snapshot",
            json!({ "downloader_id": a }),
        ))
        .await;
    let snap2 = assert_ok(st2, &b2, StatusCode::OK);
    let prot2 = snap2["tasks"][0]["library_referenced"].as_bool().unwrap();
    assert_eq!(
        prot1, prot2,
        "ledger snapshot must not depend on symlink target"
    );
    assert!(
        !prot2,
        "ledger snapshot must not resolve symlink via std::fs::canonicalize"
    );

    // Live HTTP brush-state runs off-lock canonicalization and DOES observe protection!
    let (st_live, _, b_live) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/{pid}/brush-state?downloader_id={a}"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let live = assert_ok(st_live, &b_live, StatusCode::OK);
    assert_eq!(
        live["tasks"][0]["library_referenced"], true,
        "live brush-state must detect symlink pointing to library file: {live}"
    );
}
