use serde_json::Value;

use super::*;

fn ui_query_req(
    pid: &str,
    pkg: &[u8],
    name: &str,
    input: Value,
) -> axum::http::Request<axum::body::Body> {
    req_json(
        "POST",
        &format!("/api/v1/plugins/{pid}/ui/query"),
        Some(TOKEN),
        &[
            ("x-plugin-package", &sha256_hex(pkg)),
            ("x-plugin-generation", "1"),
        ],
        Some(json!({ "name": name, "input": input })),
    )
}

#[allow(clippy::too_many_arguments)]
fn seed_ownership_only(
    s: &store::Store,
    pid: &str,
    dl: domain::DownloaderId,
    site: domain::SiteId,
    op_id: &str,
    tag: &str,
    hash: &str,
    now: i64,
) {
    s.accept_download_operation(&AcceptDownloadOperationInput {
        operation_id: op_id.into(),
        idempotency_key: format!("ik-{op_id}"),
        source_kind: "boost".into(),
        subscribe_id: None,
        plugin_id: Some(pid.into()),
        subject: pid.into(),
        cause_id: "seed".into(),
        site_id: Some(site),
        downloader_id: Some(dl),
        endpoint_fingerprint: None,
        enclosure: format!("https://pt.example/{tag}.torrent"),
        ownership_tag: tag.into(),
        info_hash: Some(hash.into()),
        bytes_digest: Some(format!("dig-{tag}")),
        verified_bytes: Some(10),
        request_digest: format!("req-{tag}"),
        now_utc: now,
    })
    .unwrap();
    s.record_download_ownership(&RecordDownloadOwnershipInput {
        downloader_id: dl,
        ownership_tag: tag.into(),
        info_hash: Some(hash.into()),
        operation_id: op_id.into(),
        subscribe_id: None,
        plugin_id: Some(pid.into()),
        subject: pid.into(),
        site_id: Some(site),
        enclosure: format!("https://pt.example/{tag}.torrent"),
        ownership_state: DownloadOwnershipState::Owned,
        provenance_kind: DownloadProvenanceKind::CreatedFresh,
        verified_bytes: Some(10),
        bytes_digest: Some(format!("dig-{tag}")),
        endpoint_fingerprint: None,
        session_id: None,
        task_instance_id: None,
        fresh_creation_proof: None,
        now_utc: now,
    })
    .unwrap();
}

#[tokio::test]
async fn review_925_ambiguous_hash() {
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

    let chosen = resolve_owned(&env, &pid, &pkg, "tf-z").await;
    seed_cm_boost_task(
        &s,
        b,
        site,
        "a",
        hash,
        BoostTaskState::Seeding,
        10,
        0,
        Some(false),
        None,
    );

    let (st, _, body) = env
        .send(ui_query_req(
            &pid,
            &pkg,
            "handles.resolve",
            json!({
                "kind": "owned_download",
                "id": hash.to_ascii_uppercase(),
                "expected_revision": chosen["revision"],
            }),
        ))
        .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "plugin.stale_handle", "{body}");
    assert!(qb_a.deleted().is_empty(), "A must stay untouched");
    assert!(qb_b.deleted().is_empty(), "B must stay untouched");

    // Exact PK lookup wins even when another row uses that string as its ownership_tag.
    let collide_hash = "9191919191919191919191919191919191919191";
    seed_cm_boost_task(
        &s,
        a,
        site,
        "tf-z",
        collide_hash,
        BoostTaskState::Seeding,
        10,
        0,
        Some(false),
        None,
    );
    let exact = resolve_owned(&env, &pid, &pkg, "tf-z").await;
    assert_eq!(exact["revision"], chosen["revision"]);

    // One ownership-only row and one task fact sharing the same hash must also be ambiguous (409).
    let shared_hash = "abababababababababababababababababababab";
    seed_cm_boost_task(
        &s,
        a,
        site,
        "fact-own",
        shared_hash,
        BoostTaskState::Seeding,
        10,
        0,
        Some(false),
        None,
    );
    seed_ownership_only(
        &s,
        &pid,
        b,
        site,
        "op-own-collide",
        "tag-own-collide",
        shared_hash,
        1_700_000_010,
    );
    let (st_mix, _, body_mix) = env
        .send(ui_query_req(
            &pid,
            &pkg,
            "handles.resolve",
            json!({ "kind": "owned_download", "id": shared_hash }),
        ))
        .await;
    assert_eq!(st_mix, StatusCode::CONFLICT, "{body_mix}");
    assert_eq!(
        body_mix["error"]["code"], "plugin.stale_handle",
        "{body_mix}"
    );

    // Exact selection of A deletes only on A, leaving B untouched.
    let exact_a = resolve_owned(&env, &pid, &pkg, "tf-z").await;
    let (st_del, body_del) = submit_delete_ui(
        &env,
        &pid,
        &pkg,
        "exact-a-only",
        json!({"owned_task_handle": exact_a["handle"], "revision": exact_a["revision"]}),
    )
    .await;
    let accepted = assert_ok(st_del, &body_del, StatusCode::ACCEPTED);
    let op_id = Uuid::parse_str(accepted["operation_id"].as_str().unwrap()).unwrap();
    let op = run_op(&env, op_id).await;
    assert_eq!(op["state"], "succeeded", "{op}");
    assert_eq!(qb_a.deleted().len(), 1, "only A should receive delete");
    assert!(qb_b.deleted().is_empty(), "B must stay untouched");
}

#[tokio::test]
async fn review_925_list_to_handle() {
    let env = HttpEnv::new().await;
    let a = env.insert_downloader("A");
    let b = env.insert_downloader("B");
    let site = env.insert_site("ListSite");
    let (pid, pkg) = setup_both_authorized(&env, a, b).await;
    let s = env.state.store();
    let hash = "3434343434343434343434343434343434343434";
    let tf = seed_cm_boost_task(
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
    let updated = s
        .upsert_boost_task_fact(&UpsertBoostTaskFactInput {
            task_fact_id: tf.clone(),
            plugin_id: pid.clone(),
            quota_key: format!("{pid}:{a}"),
            downloader_id: a,
            site_id: Some(site),
            ownership_tag: "z".into(),
            info_hash: hash.into(),
            state: BoostTaskState::Paused,
            occupied_bytes: 10,
            retained_bytes: 0,
            hr_active: Some(false),
            hr_until: None,
            hold_until: None,
            free_until: None,
            protection_state: BoostProtectionState::Eligible,
            protection_reason: None,
            observed_at: 1_800_000_000,
            expected_revision: Some(1),
            now_utc: 1_800_000_000,
        })
        .unwrap();
    assert_eq!(updated.revision, 2);

    let (st, _, body) = env
        .send(ui_query_req(
            &pid,
            &pkg,
            "downloads.list",
            json!({ "downloader_id": a }),
        ))
        .await;
    let list = assert_ok(st, &body, StatusCode::OK);
    let item = &list["items"][0];
    assert_eq!(item["id"], "op-z");
    assert_eq!(item["revision"], "1");
    let owned_task = &item["owned_task"];
    assert_eq!(owned_task["id"], "tf-z", "{item}");
    assert_eq!(owned_task["revision"], "2", "{item}");

    let (st_res, _, body_res) = env
        .send(ui_query_req(
            &pid,
            &pkg,
            "handles.resolve",
            json!({
                "kind": "owned_download",
                "id": owned_task["id"],
                "expected_revision": owned_task["revision"],
            }),
        ))
        .await;
    let resolved = assert_ok(st_res, &body_res, StatusCode::OK);
    assert_eq!(resolved["revision"], updated.revision);

    // Updating the task again must make the old revision conflict (409).
    s.upsert_boost_task_fact(&UpsertBoostTaskFactInput {
        task_fact_id: tf,
        plugin_id: pid.clone(),
        quota_key: format!("{pid}:{a}"),
        downloader_id: a,
        site_id: Some(site),
        ownership_tag: "z".into(),
        info_hash: hash.into(),
        state: BoostTaskState::Seeding,
        occupied_bytes: 10,
        retained_bytes: 0,
        hr_active: Some(false),
        hr_until: None,
        hold_until: None,
        free_until: None,
        protection_state: BoostProtectionState::Eligible,
        protection_reason: None,
        observed_at: 1_800_000_010,
        expected_revision: Some(2),
        now_utc: 1_800_000_010,
    })
    .unwrap();
    let (st_stale, _, body_stale) = env
        .send(ui_query_req(
            &pid,
            &pkg,
            "handles.resolve",
            json!({
                "kind": "owned_download",
                "id": owned_task["id"],
                "expected_revision": owned_task["revision"],
            }),
        ))
        .await;
    assert_eq!(st_stale, StatusCode::CONFLICT, "{body_stale}");
}

#[tokio::test]
async fn review_925_list_edge_cases() {
    let env = HttpEnv::new().await;
    let a = env.insert_downloader("A");
    let b = env.insert_downloader("B");
    let site = env.insert_site("EdgeSite");
    let (pid, pkg) = setup_both_authorized(&env, a, b).await;
    let s = env.state.store();
    let now = 1_700_000_000i64;
    let same_hash = "5555555555555555555555555555555555555555";

    // 1. Operation with no ownership and no task fact -> owned_task: null
    s.accept_download_operation(&AcceptDownloadOperationInput {
        operation_id: "op-bare".into(),
        idempotency_key: "ik-bare".into(),
        source_kind: "boost".into(),
        subscribe_id: None,
        plugin_id: Some(pid.clone()),
        subject: pid.clone(),
        cause_id: "seed".into(),
        site_id: Some(site),
        downloader_id: Some(a),
        endpoint_fingerprint: None,
        enclosure: "https://pt.example/bare.torrent".into(),
        ownership_tag: "bare".into(),
        info_hash: Some("1111111111111111111111111111111111111111".into()),
        bytes_digest: None,
        verified_bytes: None,
        request_digest: "req-bare".into(),
        now_utc: now,
    })
    .unwrap();

    // 2. Ownership-only with rev 2 while op rev is 1 -> owned_task uses ownership rev 2
    seed_ownership_only(
        &s,
        &pid,
        a,
        site,
        "op-own",
        "own-tag",
        "2222222222222222222222222222222222222222",
        now + 1,
    );
    s.record_download_ownership(&RecordDownloadOwnershipInput {
        downloader_id: a,
        ownership_tag: "own-tag".into(),
        info_hash: Some("2222222222222222222222222222222222222222".into()),
        operation_id: "op-own".into(),
        subscribe_id: None,
        plugin_id: Some(pid.clone()),
        subject: pid.clone(),
        site_id: Some(site),
        enclosure: "https://pt.example/own-tag.torrent".into(),
        ownership_state: DownloadOwnershipState::Owned,
        provenance_kind: DownloadProvenanceKind::CreatedFresh,
        verified_bytes: Some(10),
        bytes_digest: Some("dig-own-tag".into()),
        endpoint_fingerprint: None,
        session_id: None,
        task_instance_id: None,
        fresh_creation_proof: None,
        now_utc: now + 2,
    })
    .unwrap();

    // 3. Cleaned task -> owned_task: null
    let tf_clean = seed_cm_boost_task(
        &s,
        a,
        site,
        "clean-me",
        "6666666666666666666666666666666666666666",
        BoostTaskState::RetainedOnly,
        0,
        10,
        Some(false),
        None,
    );
    let plan = s
        .prepare_boost_cleanup_plan(&store::PrepareBoostCleanupPlanInput {
            task_fact_id: tf_clean,
            expected_revision: 1,
            cleanup_plan_handle: "plan-clean".into(),
            cleanup_plan_json: r#"{"paths":["/tmp/x"]}"#.into(),
            ttl_secs: 600,
            now_utc: now + 5,
        })
        .unwrap();
    s.complete_boost_cleanup("plan-clean", plan.revision, now + 6)
        .unwrap();

    // 4. Cross-downloader same hash: each op still resolves to its own task fact.
    seed_cm_boost_task(
        &s,
        a,
        site,
        "dup-a",
        same_hash,
        BoostTaskState::Seeding,
        10,
        0,
        Some(false),
        None,
    );
    seed_cm_boost_task(
        &s,
        b,
        site,
        "dup-b",
        same_hash,
        BoostTaskState::Seeding,
        10,
        0,
        Some(false),
        None,
    );

    // Fetch across 2 pages (limit=2) to verify multi-page behavior.
    let mut items = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut input = json!({ "limit": 2 });
        if let Some(c) = &cursor {
            input["cursor"] = json!(c);
        }
        let (st, _, body) = env
            .send(ui_query_req(&pid, &pkg, "downloads.list", input))
            .await;
        let page = assert_ok(st, &body, StatusCode::OK);
        items.extend(page["items"].as_array().unwrap().iter().cloned());
        match page["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_string()),
            None => break,
        }
    }
    let by_id = |id: &str| items.iter().find(|i| i["id"] == id).unwrap().clone();
    assert_eq!(by_id("op-bare")["owned_task"], Value::Null);
    assert_eq!(by_id("op-clean-me")["owned_task"], Value::Null);
    assert_eq!(
        by_id("op-own")["owned_task"],
        json!({ "id": "op-own", "revision": "2" })
    );
    assert_eq!(
        by_id("op-dup-a")["owned_task"],
        json!({ "id": "tf-dup-a", "revision": "1" })
    );
    assert_eq!(
        by_id("op-dup-b")["owned_task"],
        json!({ "id": "tf-dup-b", "revision": "1" })
    );
}

#[tokio::test]
async fn review_284_boost_list_ownership() {
    let env = HttpEnv::new().await;
    let dl_a = env.insert_downloader("U2-A");
    let dl_b = env.insert_downloader("U2-B");
    let site = env.insert_site("U2-Site");
    let pid = "org.example.u2boost";
    let pkg = build_cmd_ui_package(
        pid,
        "1.0.0",
        "u2BoostRemote",
        &["read:boost", "read:downloads", "read:downloaders"],
    );
    let pkg_hash = sha256_hex(&pkg);
    let now = 1_700_001_000i64;
    let s = env.state.store();

    // Seed: own boost on A, own boost on B, other plugin boost on A, subscribe download on A & B
    let seed =
        |op_id: &str, source_kind: &str, owner: Option<&str>, dl: domain::DownloaderId, ts: i64| {
            s.accept_download_operation(&AcceptDownloadOperationInput {
                operation_id: op_id.into(),
                idempotency_key: format!("ik-{op_id}"),
                source_kind: source_kind.into(),
                subscribe_id: if source_kind == "subscribe" {
                    Some(domain::SubscribeId::new())
                } else {
                    None
                },
                plugin_id: owner.map(str::to_string),
                subject: owner.unwrap_or("sub-user").into(),
                cause_id: "seed".into(),
                site_id: Some(site),
                downloader_id: Some(dl),
                endpoint_fingerprint: None,
                enclosure: format!("https://pt.example/{op_id}.torrent"),
                ownership_tag: format!("tag-{op_id}"),
                info_hash: Some(format!("{:0>40x}", ts)),
                bytes_digest: None,
                verified_bytes: None,
                request_digest: format!("req-{op_id}"),
                now_utc: ts,
            })
            .unwrap();
        };
    seed("op-own-a", "boost", Some(pid), dl_a, now + 5);
    seed("op-own-b", "boost", Some(pid), dl_b, now + 4);
    seed(
        "op-other-a",
        "boost",
        Some("org.example.other"),
        dl_a,
        now + 3,
    );
    seed("op-sub-a", "subscribe", None, dl_a, now + 2);
    seed("op-sub-b", "subscribe", None, dl_b, now + 1);

    // 1. Only read:boost (Global) -> only own boost rows (op-own-a, op-own-b)
    let grants = json!([{ "capability": "read:boost", "scope": "Global", "sensitive": false }]);
    let installed = env.install_pkg(&pkg, grants).await;
    env.enable_plugin(pid, installed["revision"].as_i64().unwrap(), "en-u2")
        .await;
    grant_ui_trust(&env, pid).await;

    let mut ids = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut input = json!({ "limit": 1 });
        if let Some(c) = &cursor {
            input["cursor"] = json!(c);
        }
        let (st, _, body) = env
            .send(ui_query_req(pid, &pkg, "downloads.list", input))
            .await;
        let page = assert_ok(st, &body, StatusCode::OK);
        for item in page["items"].as_array().unwrap() {
            ids.push(item["id"].as_str().unwrap().to_string());
        }
        match page["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_string()),
            None => break,
        }
    }
    assert_eq!(ids, vec!["op-own-a", "op-own-b"]);

    // 2. Pool-scoped read:boost + downloader-A-scoped read:downloads:
    //    must NOT return op-sub-b or op-other-a!
    s.with_writer(store::Db::App, |c| {
        c.execute(
            "DELETE FROM plugin_grants WHERE plugin_id=?1 AND package_hash=?2",
            rusqlite::params![pid, pkg_hash],
        )?;
        for (cap, scope) in [
            (
                "read:boost",
                json!({ "Object": { "kind": "pool", "id": "default" } }).to_string(),
            ),
            (
                "read:downloads",
                json!({ "Object": { "kind": "downloader", "id": dl_a.to_string() } }).to_string(),
            ),
        ] {
            c.execute(
                "INSERT INTO plugin_grants (plugin_id, package_hash, capability, object_scope, sensitive, status) VALUES (?1, ?2, ?3, ?4, 0, 'granted')",
                rusqlite::params![pid, pkg_hash, cap, scope],
            )?;
        }
        Ok(())
    })
    .unwrap();
    let (st_mix, _, body_mix) = env
        .send(ui_query_req(
            pid,
            &pkg,
            "downloads.list",
            json!({ "limit": 10 }),
        ))
        .await;
    let mix = assert_ok(st_mix, &body_mix, StatusCode::OK);
    let mix_ids: Vec<&str> = mix["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        mix_ids,
        vec!["op-own-a", "op-own-b", "op-other-a", "op-sub-a"]
    );
}
