use super::*;

fn set_grants_live(
    env: &HttpEnv,
    pid: &str,
    pkg_hash: &str,
    grants: &[store::plugins::PluginGrant],
) {
    let pid_s = pid.to_string();
    let hash_s = pkg_hash.to_string();
    let rows: Vec<_> = grants
        .iter()
        .map(|g| {
            (
                g.capability.clone(),
                serde_json::to_string(&g.scope).unwrap(),
                i64::from(g.sensitive),
            )
        })
        .collect();
    env.state
        .store()
        .with_writer(store::Db::App, |c| {
            c.execute(
                "DELETE FROM plugin_grants WHERE plugin_id=?1 AND package_hash=?2",
                rusqlite::params![pid_s, hash_s],
            )?;
            for (cap, scope, sensitive) in rows {
                c.execute(
                    "INSERT INTO plugin_grants (plugin_id, package_hash, capability, object_scope, sensitive, status) VALUES (?1, ?2, ?3, ?4, ?5, 'granted')",
                    rusqlite::params![pid_s, hash_s, cap, scope, sensitive],
                )?;
            }
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn review_5ee_task_scope() {
    let env = HttpEnv::new().await;
    let site_a = env.insert_site("TaskScopeA");
    let site_b = env.insert_site("TaskScopeB");
    let pid = "org.example.taskscope";
    let pkg = super::super::plugin_http_support::plugins_fixture::cm_checkin_pkg_for_id(
        pid,
        true,
        false,
        &[],
    );
    let pkg_hash = sha256_hex(&pkg);
    let grants = json!([
        { "capability": "task:run:check-in", "scope": { "Site": site_a }, "sensitive": false },
        { "capability": "read:sites", "scope": { "Site": site_a }, "sensitive": false },
        { "capability": "command:site.check-in", "scope": { "Site": site_a }, "sensitive": false },
    ]);
    let installed = env.install_pkg(&pkg, grants).await;
    env.enable_plugin(pid, installed["revision"].as_i64().unwrap(), "en-ts")
        .await;
    grant_ui_trust(&env, pid).await;

    let attr = [
        ("x-plugin-package", pkg_hash.as_str()),
        ("x-plugin-generation", "1"),
    ];
    let receipts_of = |env: &HttpEnv| {
        env.state
            .store()
            .list_plugin_task_receipts(pid, "check-in", None, Some(50))
            .unwrap()
            .items
    };

    let initial_binding = env
        .state
        .store()
        .get_plugin_task_binding(pid, "check-in")
        .unwrap();
    let initial_rev = initial_binding
        .as_ref()
        .map_or(0, |b| b.definition_revision);
    let initial_if_match = format!("\"{initial_rev}\"");

    // Out-of-scope update must be 403 and leave revision & receipts unchanged.
    let (st_oob, _, b_oob) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/tasks/check-in/update"),
            Some(TOKEN),
            &[
                attr[0],
                attr[1],
                ("if-match", &initial_if_match),
                ("idempotency-key", "ts-oob-upd"),
            ],
            Some(json!({
                "enabled": true,
                "schedule": { "interval_secs": 300 },
                "config": { "site_id": site_b.to_string() }
            })),
        ))
        .await;
    assert_err(
        st_oob,
        &b_oob,
        StatusCode::FORBIDDEN,
        "plugin.capability_denied",
    );
    assert_eq!(
        env.state
            .store()
            .get_plugin_task_binding(pid, "check-in")
            .unwrap()
            .as_ref()
            .map(|b| (b.definition_revision, &b.definition)),
        initial_binding
            .as_ref()
            .map(|b| (b.definition_revision, &b.definition)),
    );
    assert!(receipts_of(&env).is_empty());

    // In-scope update succeeds.
    let (st_ok, _, b_ok) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/tasks/check-in/update"),
            Some(TOKEN),
            &[
                attr[0],
                attr[1],
                ("if-match", &initial_if_match),
                ("idempotency-key", "ts-ok-upd"),
            ],
            Some(json!({
                "enabled": true,
                "schedule": { "interval_secs": 300 },
                "config": { "site_id": site_a.to_string() }
            })),
        ))
        .await;
    assert_ok(st_ok, &b_ok, StatusCode::ACCEPTED);
    let before = env
        .state
        .store()
        .get_plugin_task_binding(pid, "check-in")
        .unwrap()
        .unwrap();
    let receipts_before = receipts_of(&env);

    // Run input overriding default config to site_b must be 403.
    let if_match = format!("\"{}\"", before.definition_revision);
    let (st_ovr, _, b_ovr) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/tasks/check-in/run"),
            Some(TOKEN),
            &[
                attr[0],
                attr[1],
                ("if-match", &if_match),
                ("idempotency-key", "ts-ovr-run"),
            ],
            Some(json!({ "input": { "site_id": site_b.to_string() } })),
        ))
        .await;
    assert_err(
        st_ovr,
        &b_ovr,
        StatusCode::FORBIDDEN,
        "plugin.capability_denied",
    );
    let after = env
        .state
        .store()
        .get_plugin_task_binding(pid, "check-in")
        .unwrap()
        .unwrap();
    assert_eq!(after.definition_revision, before.definition_revision);
    assert_eq!(receipts_of(&env), receipts_before);

    // In-scope run with empty input (uses site_a default config) succeeds.
    let (st_run_ok, _, b_run_ok) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/tasks/check-in/run"),
            Some(TOKEN),
            &[
                attr[0],
                attr[1],
                ("if-match", &if_match),
                ("idempotency-key", "ts-ok-run"),
            ],
            Some(json!({ "input": {} })),
        ))
        .await;
    assert_ok(st_run_ok, &b_run_ok, StatusCode::ACCEPTED);

    // Scoped task:run grant must NOT expose unscoped (empty target_scopes) management receipts.
    let (st_rc, _, b_rc) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/{pid}/tasks/check-in/receipts"),
            Some(TOKEN),
            &attr,
            None,
        ))
        .await;
    let rc_body = assert_ok(st_rc, &b_rc, StatusCode::OK);
    assert!(
        rc_body
            .as_array()
            .unwrap()
            .iter()
            .all(|item| !item["scope"].as_array().unwrap().is_empty()),
        "limited task:run grant leaked unscoped management receipts: {rc_body}"
    );

    // Revoking grant blocks subsequent run.
    set_grants_live(&env, pid, &pkg_hash, &[]);
    let (st_rev, _, b_rev) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/tasks/check-in/run"),
            Some(TOKEN),
            &[
                attr[0],
                attr[1],
                ("if-match", &if_match),
                ("idempotency-key", "ts-rev-run"),
            ],
            Some(json!({ "input": {} })),
        ))
        .await;
    assert_err(
        st_rev,
        &b_rev,
        StatusCode::FORBIDDEN,
        "plugin.capability_denied",
    );
}

#[tokio::test]
async fn review_5ee_catalog_subscription_boundary() {
    let env = HttpEnv::new().await;
    let (_, dir) = create_lib(&env, "CatSubLib");
    let media_a = seed_media_in_dirs(&env, "CatSubA", &[&dir]);
    let media_b = seed_media_in_dirs(&env, "CatSubB", &[&dir]);
    let filter_id = env.state.store().list_filters().unwrap()[0].id;
    let admin = env.state.store().user_by_token(TOKEN).unwrap().unwrap();
    let sub_a = SubscribeId::new();
    let sub_b = SubscribeId::new();
    for (sid, mid) in [(sub_a, media_a), (sub_b, media_b)] {
        env.state
            .store()
            .insert_subscribe(&Subscribe {
                id: sid,
                user_id: admin.id,
                media_id: mid,
                coverage: Coverage::Movie,
                fetch_mode: FetchMode::Search,
                filter_id,
                wash_cut: false,
                wash_cut_filter_id: None,
                full_season_pack: false,
                downloader_id: None,
                library_id: None,
                tracking_state: "active".into(),
                follow_future: false,
                search_interval_secs: 1800,
                keep_old_versions: false,
            })
            .unwrap();
    }
    let pid = "org.example.scopetest";
    let pkg = build_ui_pkg(
        pid,
        "scopeRemote",
        &["read:catalog", "read:subscribes"],
        None,
        None,
    );
    let grants = json!([
        {"capability": "read:catalog", "scope": "Global", "sensitive": false},
        {"capability": "read:subscribes", "scope": {"Object": {"kind": "subscribe", "id": format!("subscribe:{sub_a}")}}, "sensitive": false}
    ]);
    let (st, body) = scoped_query(&env, &pkg, grants, "subscribes.list", json!({})).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], json!(1), "{body}");
    assert_eq!(body["data"]["items"][0]["id"], json!(sub_a.to_string()));
    assert!(body["data"]["next_cursor"].is_null(), "{body}");

    let attr = [
        ("x-plugin-package", sha256_hex(&pkg)),
        ("x-plugin-generation", "1".into()),
    ];
    let attr_ref = [
        (attr[0].0, attr[0].1.as_str()),
        (attr[1].0, attr[1].1.as_str()),
    ];
    // Subscribe handle for out-of-scope sub_b must be 403 even with global read:catalog.
    let (st_b, _, b_b) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/ui/query"),
            Some(TOKEN),
            &attr_ref,
            Some(json!({"name": "handles.resolve", "input": {"kind": "subscribe", "id": sub_b.to_string()}})),
        ))
        .await;
    assert_err(
        st_b,
        &b_b,
        StatusCode::FORBIDDEN,
        "plugin.capability_denied",
    );

    // Global read:catalog still works for media.get.
    let (st_m, _, b_m) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/ui/query"),
            Some(TOKEN),
            &attr_ref,
            Some(json!({"name": "media.get", "input": {"id": media_b.to_string()}})),
        ))
        .await;
    assert_eq!(st_m, StatusCode::OK, "{b_m}");
}

#[tokio::test]
async fn review_5ee_subscribe_revision() {
    let env = HttpEnv::new().await;
    let (_, dir) = create_lib(&env, "SubLib");
    let media_a = seed_media_in_dirs(&env, "SubA", &[&dir]);
    let media_b = seed_media_in_dirs(&env, "SubB", &[&dir]);
    let filter_id = env.state.store().list_filters().unwrap()[0].id;
    let admin = env.state.store().user_by_token(TOKEN).unwrap().unwrap();
    let sub_a = SubscribeId::new();
    let sub_b = SubscribeId::new();
    for (sid, mid) in [(sub_a, media_a), (sub_b, media_b)] {
        env.state
            .store()
            .insert_subscribe(&Subscribe {
                id: sid,
                user_id: admin.id,
                media_id: mid,
                coverage: Coverage::Movie,
                fetch_mode: FetchMode::Search,
                filter_id,
                wash_cut: false,
                wash_cut_filter_id: None,
                full_season_pack: false,
                downloader_id: None,
                library_id: None,
                tracking_state: "active".into(),
                follow_future: false,
                search_interval_secs: 1800,
                keep_old_versions: false,
            })
            .unwrap();
    }
    let pkg = build_ui_pkg(
        "org.example.scopetest",
        "scopeRemote",
        &["read:subscribes"],
        None,
        None,
    );
    let grants = json!([
        {"capability": "read:subscribes", "scope": {"Object": {"kind": "subscribe", "id": format!("subscribe:{sub_a}")}}, "sensitive": false}
    ]);
    let (st, body) = scoped_query(&env, &pkg, grants, "subscribes.list", json!({})).await;
    assert_eq!(st, StatusCode::OK);
    let key = sub_a.to_string();
    let item = body["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == json!(key))
        .unwrap();
    let revision = item["revision"].clone();
    let pkg_hash = sha256_hex(&pkg);
    let attr = [
        ("x-plugin-package", pkg_hash.as_str()),
        ("x-plugin-generation", "1"),
    ];

    let s = env.state.store();
    let mut sub = s.get_subscribe(sub_a).unwrap().unwrap();
    sub.search_interval_secs = 3600;
    s.update_subscribe(&sub).unwrap();

    // Old revision must conflict.
    let (st_old, _, _) = env
        .send(req_json(
            "POST",
            "/api/v1/plugins/org.example.scopetest/ui/query",
            Some(TOKEN),
            &attr,
            Some(json!({"name":"handles.resolve","input":{"kind":"subscribe","id":key,"expected_revision":revision}})),
        ))
        .await;
    assert_eq!(st_old, StatusCode::CONFLICT);

    // Refreshed list returns updated revision which succeeds.
    let (st_list2, _, list2) = env
        .send(req_json(
            "POST",
            "/api/v1/plugins/org.example.scopetest/ui/query",
            Some(TOKEN),
            &attr,
            Some(json!({"name":"subscribes.list","input":{}})),
        ))
        .await;
    assert_eq!(st_list2, StatusCode::OK);
    let new_rev = list2["data"]["items"][0]["revision"].clone();
    assert_ne!(new_rev, revision);
    let (st_new, _, _) = env
        .send(req_json(
            "POST",
            "/api/v1/plugins/org.example.scopetest/ui/query",
            Some(TOKEN),
            &attr,
            Some(json!({"name":"handles.resolve","input":{"kind":"subscribe","id":key,"expected_revision":new_rev}})),
        ))
        .await;
    assert_eq!(st_new, StatusCode::OK);

    // Deleted subscribe cannot be resolved.
    s.delete_subscribe(sub_a).unwrap();
    let (st_del, _, _) = env
        .send(req_json(
            "POST",
            "/api/v1/plugins/org.example.scopetest/ui/query",
            Some(TOKEN),
            &attr,
            Some(json!({"name":"handles.resolve","input":{"kind":"subscribe","id":key,"expected_revision":new_rev}})),
        ))
        .await;
    assert_eq!(st_del, StatusCode::NOT_FOUND);
}
