use super::*;

use domain::{
    Confidence, Coverage, DownloaderId, FetchMode, LibraryId, Media, MediaId, MediaKind,
    QualitySource, SiteId, Subscribe, SubscribeId,
};
use store::download_operations::{
    AcceptDownloadOperationInput, BoostProtectionState, BoostTaskState, DownloadOwnershipState,
    DownloadProvenanceKind, RecordDownloadOwnershipInput, UpsertBoostTaskFactInput,
};
use store::test_support::{FixtureFile, publish_fixture_file};

async fn scoped_query(
    env: &HttpEnv,
    pkg: &[u8],
    grants: serde_json::Value,
    name: &str,
    input: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let pid = "org.example.scopetest";
    let installed = env.install_pkg(pkg, grants).await;
    env.enable_plugin(pid, installed["revision"].as_i64().unwrap(), "en-scope")
        .await;
    grant_ui_trust(env, pid).await;
    let (st, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/ui/query"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &sha256_hex(pkg)),
                ("x-plugin-generation", "1"),
            ],
            Some(json!({"name": name, "input": input})),
        ))
        .await;
    (st, body)
}

fn create_lib(env: &HttpEnv, name: &str) -> (String, std::path::PathBuf) {
    let dir = env._dir.path().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let lib = env
        .state
        .store()
        .create_library(
            MediaKind::Movie,
            name,
            &[dir.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    (lib.id, dir)
}

fn seed_media_in_dirs(env: &HttpEnv, title: &str, dirs: &[&std::path::Path]) -> MediaId {
    let media = Media {
        id: MediaId::new(),
        kind: MediaKind::Movie,
        title: title.into(),
        year: Some(2024),
        original_title: None,
        aliases: Vec::new(),
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    };
    env.state.store().insert_media(&media).unwrap();
    for (idx, dir) in dirs.iter().enumerate() {
        publish_fixture_file(
            &env.state.store(),
            &FixtureFile {
                file_id: Some(domain::LedgerId::new()),
                media_id: media.id,
                path: dir.join(format!("{title}-{idx}.mkv")).display().to_string(),
                quality_source: QualitySource::Probe,
                confidence: Confidence::High,
                ..Default::default()
            },
        )
        .unwrap();
    }
    media.id
}

fn seed_boost_task(
    env: &HttpEnv,
    pid: &str,
    task_id: &str,
    dl_id: DownloaderId,
    site_id: SiteId,
    state: BoostTaskState,
    plan_handle: Option<&str>,
) {
    let now = 1_900_000_000i64;
    let tag = format!("cm:plugin:{pid}:task:{task_id}");
    let hash = format!(
        "{:0>40x}",
        task_id
            .bytes()
            .fold(1u128, |a, b| a.wrapping_mul(131).wrapping_add(b as u128))
    );
    let op_id = format!("op-{task_id}");
    env.state
        .store()
        .accept_download_operation(&AcceptDownloadOperationInput {
            operation_id: op_id.clone(),
            idempotency_key: format!("ik-{task_id}"),
            source_kind: "boost".into(),
            subscribe_id: None,
            plugin_id: Some(pid.into()),
            subject: pid.into(),
            cause_id: "test".into(),
            site_id: Some(site_id),
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            enclosure: format!("https://pt.example/{task_id}.torrent"),
            ownership_tag: tag.clone(),
            info_hash: Some(hash.clone()),
            bytes_digest: Some(format!("dig-{task_id}")),
            verified_bytes: Some(512),
            request_digest: format!("req-{task_id}"),
            now_utc: now,
        })
        .unwrap();
    env.state
        .store()
        .record_download_ownership(&RecordDownloadOwnershipInput {
            downloader_id: dl_id,
            ownership_tag: tag.clone(),
            info_hash: Some(hash.clone()),
            operation_id: op_id,
            subscribe_id: None,
            plugin_id: Some(pid.into()),
            subject: pid.into(),
            site_id: Some(site_id),
            enclosure: format!("https://pt.example/{task_id}.torrent"),
            ownership_state: DownloadOwnershipState::Owned,
            provenance_kind: DownloadProvenanceKind::CreatedFresh,
            verified_bytes: Some(512),
            bytes_digest: Some(format!("dig-{task_id}")),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            fresh_creation_proof: None,
            now_utc: now,
        })
        .unwrap();
    env.state
        .store()
        .upsert_boost_task_fact(&UpsertBoostTaskFactInput {
            task_fact_id: task_id.into(),
            plugin_id: pid.into(),
            quota_key: format!("{pid}:{dl_id}"),
            downloader_id: dl_id,
            ownership_tag: tag,
            info_hash: hash,
            site_id: Some(site_id),
            state,
            occupied_bytes: if matches!(
                state,
                BoostTaskState::RetainedOnly | BoostTaskState::CleanupPlanned
            ) {
                0
            } else {
                512
            },
            retained_bytes: if matches!(
                state,
                BoostTaskState::RetainedOnly | BoostTaskState::CleanupPlanned
            ) {
                512
            } else {
                0
            },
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
    if let Some(plan) = plan_handle {
        let plan_path = env._dir.path().join(format!("{task_id}.mkv"));
        let plan_json = json!({ "paths": [plan_path.to_str().unwrap()] }).to_string();
        let expires = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            + 600;
        env.state
            .store()
            .with_writer(store::Db::Subscribe, |c| {
                c.execute(
                    "UPDATE boost_task_facts
                     SET state='cleanup_planned', cleanup_plan_handle=?1,
                         cleanup_plan_json=?2, cleanup_plan_expires_at=?3
                     WHERE task_fact_id=?4",
                    rusqlite::params![plan, plan_json, expires, task_id],
                )?;
                Ok(())
            })
            .unwrap();
    }
}

#[tokio::test]
async fn review_d9_ui_only_scope() {
    let env = HttpEnv::new().await;
    let a = env.insert_downloader("A");
    let b = env.insert_downloader("B");
    let pkg = build_ui_pkg(
        "org.example.scopetest",
        "scopeRemote",
        &["read:downloads"],
        Some(&["kv", "read:boost"]),
        None,
    );
    let grants = json!([
        {"capability":"read:downloads","scope":{"Object":{"kind":"downloader","id":a}},"sensitive":false},
        {"capability":"read:boost","scope":"Global","sensitive":false},
        {"capability":"kv","scope":"Global","sensitive":false}
    ]);
    let (status, _) = scoped_query(
        &env,
        &pkg,
        grants,
        "downloads.list",
        json!({"downloader_id": b}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn review_d9_library_scope() {
    let env = HttpEnv::new().await;
    let pid = "org.example.filesel";
    let pkg = build_ui_pkg(pid, "fileSelRemote", &["read:library"], None, None);
    let pkg_hash = sha256_hex(&pkg);
    let (lib_id, file_id, file_rev) = seed_selection_movie_file(&env);
    let (allowed_id, _) = create_lib(&env, "Second");
    let grants = json!([{ "capability": "read:library", "scope": { "Object": { "kind": "library", "id": allowed_id } }, "sensitive": false }]);
    let installed = env.install_pkg(&pkg, grants).await;
    env.enable_plugin(pid, installed["revision"].as_i64().unwrap(), "en-fsel")
        .await;
    grant_ui_trust(&env, pid).await;
    let (st_desc, _, b_desc) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/{pid}/ui"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let gen_str = assert_ok(st_desc, &b_desc, StatusCode::OK)["generation"]
        .as_i64()
        .unwrap()
        .to_string();
    let attr = [
        ("x-plugin-package", pkg_hash.as_str()),
        ("x-plugin-generation", gen_str.as_str()),
    ];

    let (st_ok, _, _b_ok) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/ui/query"),
            Some(TOKEN),
            &attr,
            Some(json!({
                "name": "files.selection",
                "input": {
                    "library_id": lib_id,
                    "file_ids": [file_id.to_string()],
                    "expected_revisions": [file_rev.to_string()]
                }
            })),
        ))
        .await;
    assert_eq!(st_ok, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn review_d9_media_library_scope_redaction() {
    // Catalog-only caller must not receive unauthorized library_id.
    {
        let env = HttpEnv::new().await;
        let (_lib_a, dir_a) = create_lib(&env, "LibA");
        let media_id = seed_media_in_dirs(&env, "CatalogOnly", &[&dir_a]);
        let pkg = build_ui_pkg(
            "org.example.scopetest",
            "scopeRemote",
            &["read:catalog"],
            None,
            None,
        );
        let grants = json!([{"capability": "read:catalog", "scope": "Global", "sensitive": false}]);
        let (st, body) =
            scoped_query(&env, &pkg, grants, "media.get", json!({"id": media_id})).await;
        assert_eq!(st, StatusCode::OK);
        assert!(
            body["data"]["library_id"].is_null(),
            "catalog-only must not disclose library_id: {body}"
        );
    }

    // Library-A-only caller gets library A (never B) for multi-library media, and 403 for B-only media.
    {
        let env = HttpEnv::new().await;
        let (lib_a, dir_a) = create_lib(&env, "LibA");
        let (_lib_b, dir_b) = create_lib(&env, "LibB");
        let shared = seed_media_in_dirs(&env, "Shared", &[&dir_b, &dir_a]);
        let b_only = seed_media_in_dirs(&env, "BOnly", &[&dir_b]);
        let pkg = build_ui_pkg(
            "org.example.scopetest",
            "scopeRemote",
            &["read:library"],
            None,
            None,
        );
        let grants = json!([
            {"capability": "read:library", "scope": {"Object": {"kind": "library", "id": lib_a}}, "sensitive": false}
        ]);
        let installed = env.install_pkg(&pkg, grants).await;
        env.enable_plugin(
            "org.example.scopetest",
            installed["revision"].as_i64().unwrap(),
            "en-ml",
        )
        .await;
        grant_ui_trust(&env, "org.example.scopetest").await;
        let attr = [
            ("x-plugin-package", sha256_hex(&pkg)),
            ("x-plugin-generation", "1".into()),
        ];
        let attr_ref = [
            ("x-plugin-package", attr[0].1.as_str()),
            ("x-plugin-generation", attr[1].1.as_str()),
        ];

        let (st_shared, _, body_shared) = env
            .send(req_json(
                "POST",
                "/api/v1/plugins/org.example.scopetest/ui/query",
                Some(TOKEN),
                &attr_ref,
                Some(json!({"name": "media.get", "input": {"id": shared}})),
            ))
            .await;
        assert_eq!(
            assert_ok(st_shared, &body_shared, StatusCode::OK)["library_id"],
            json!(lib_a)
        );

        let (st_handle_b, _, _) = env
            .send(req_json(
                "POST",
                "/api/v1/plugins/org.example.scopetest/ui/query",
                Some(TOKEN),
                &attr_ref,
                Some(json!({"name": "handles.resolve", "input": {"kind": "media", "id": b_only}})),
            ))
            .await;
        assert_eq!(st_handle_b, StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn review_d9_scoped_downloader_list() {
    let env = HttpEnv::new().await;
    let site = env.insert_site("OnlySite");
    env.insert_downloader("unrelated");
    let pkg = build_ui_pkg(
        "org.example.scopetest",
        "scopeRemote",
        &["read:downloaders"],
        None,
        None,
    );
    let grants = json!([{"capability":"read:downloaders","scope":{"Site":site},"sensitive":false}]);
    let (status, _) = scoped_query(&env, &pkg, grants, "downloaders.list", json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn review_d9_subscribes_list_filters_before_total_and_cursor() {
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
    let (st, body) = scoped_query(&env, &pkg, grants, "subscribes.list", json!({"limit": 1})).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        body["data"]["total"],
        json!(1),
        "total must count only authorized subscribes: {body}"
    );
    assert!(
        body["data"]["next_cursor"].is_null(),
        "next_cursor must be null when only 1 authorized item: {body}"
    );
    assert_eq!(body["data"]["items"][0]["id"], json!(sub_a.to_string()));
}

#[tokio::test]
async fn review_d9_pool_scope_restricted_to_read_boost() {
    let env = HttpEnv::new().await;
    let (lib_id, _file_id, _rev) = seed_selection_movie_file(&env);
    let pid = "org.example.scopetest";
    let pkg = build_ui_pkg(pid, "scopeRemote", &["read:libraries"], None, None);
    let pkg_hash = sha256_hex(&pkg);

    // Install-time validation rejects inapplicable `pool` scope for non-`read:boost` capabilities.
    let up = env.upload_pkg(&pkg, "pool-up").await;
    let (st_p, _, b_p) = env
        .send(req_json(
            "POST",
            "/api/v1/plugin-installations/prepare",
            Some(TOKEN),
            &[("if-match", "\"0\""), ("idempotency-key", "pool-prep")],
            Some(json!({ "upload_id": up["upload_id"] })),
        ))
        .await;
    let prep = assert_ok(st_p, &b_p, StatusCode::ACCEPTED)["result"].clone();
    let bad_grants = json!([
        {"capability": "read:libraries", "scope": {"Object": {"kind": "pool", "id": "default"}}, "sensitive": false}
    ]);
    let (st_bad, _, b_bad) = env
        .send(req_json(
            "POST",
            "/api/v1/plugin-installations",
            Some(TOKEN),
            &[("if-match", "\"0\""), ("idempotency-key", "pool-bad")],
            Some(json!({
                "preparation_id": prep["preparation_id"],
                "consent_token": prep["consent_token"],
                "grants": bad_grants,
            })),
        ))
        .await;
    assert_err(
        st_bad,
        &b_bad,
        StatusCode::BAD_REQUEST,
        "plugin.scope_invalid",
    );

    // Defense-in-depth at read time if an inapplicable `pool` scope already exists in SQLite.
    let valid_grants = json!([
        {"capability": "read:libraries", "scope": {"Object": {"kind": "library", "id": lib_id}}, "sensitive": false}
    ]);
    let (st_ok, _, b_ok) = env
        .send(req_json(
            "POST",
            "/api/v1/plugin-installations",
            Some(TOKEN),
            &[("if-match", "\"0\""), ("idempotency-key", "pool-good")],
            Some(json!({
                "preparation_id": prep["preparation_id"],
                "consent_token": prep["consent_token"],
                "grants": valid_grants,
            })),
        ))
        .await;
    let installed = assert_ok(st_ok, &b_ok, StatusCode::ACCEPTED)["result"].clone();
    env.state
        .store()
        .with_writer(store::Db::App, |c| {
            c.execute(
                "UPDATE plugin_grants SET object_scope=?1 WHERE plugin_id=?2 AND capability='read:libraries'",
                rusqlite::params![json!({"Object": {"kind": "pool", "id": "default"}}).to_string(), pid],
            )?;
            Ok(())
        })
        .unwrap();
    let rev = env.get_plugin_rev(pid).await;
    let _ = installed;
    env.enable_plugin(pid, rev, "en-pool").await;
    grant_ui_trust(&env, pid).await;
    let (st, _, _) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/ui/query"),
            Some(TOKEN),
            &[
                ("x-plugin-package", pkg_hash.as_str()),
                ("x-plugin-generation", "1"),
            ],
            Some(json!({"name": "libraries.list", "input": {}})),
        ))
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn review_d9_prefixed_library() {
    let env = HttpEnv::new().await;
    let (lib, _, _) = seed_selection_movie_file(&env);
    let pkg = build_ui_pkg(
        "org.example.scopetest",
        "scopeRemote",
        &["read:library"],
        None,
        None,
    );
    let grants = json!([{"capability":"read:library","scope":{"Object":{"kind":"library","id":format!("library:{lib}")}},"sensitive":false}]);
    let (status, _) = scoped_query(
        &env,
        &pkg,
        grants,
        "handles.resolve",
        json!({"kind": "library", "id": lib}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn review_d9_cross_prefix_library_rejected() {
    let env = HttpEnv::new().await;
    let (lib, _, _) = seed_selection_movie_file(&env);
    let pid = "org.example.scopetest";
    let pkg = build_ui_pkg(pid, "scopeRemote", &["read:library"], None, None);
    let pkg_hash = sha256_hex(&pkg);

    // Install-time validation rejects cross-type prefix `subscribe:<lib>` for kind `library`.
    let up = env.upload_pkg(&pkg, "xpref-up").await;
    let (st_p, _, b_p) = env
        .send(req_json(
            "POST",
            "/api/v1/plugin-installations/prepare",
            Some(TOKEN),
            &[("if-match", "\"0\""), ("idempotency-key", "xpref-prep")],
            Some(json!({ "upload_id": up["upload_id"] })),
        ))
        .await;
    let prep = assert_ok(st_p, &b_p, StatusCode::ACCEPTED)["result"].clone();
    let bad_grants = json!([{"capability":"read:library","scope":{"Object":{"kind":"library","id":format!("subscribe:{lib}")}},"sensitive":false}]);
    let (st_bad, _, b_bad) = env
        .send(req_json(
            "POST",
            "/api/v1/plugin-installations",
            Some(TOKEN),
            &[("if-match", "\"0\""), ("idempotency-key", "xpref-bad")],
            Some(json!({
                "preparation_id": prep["preparation_id"],
                "consent_token": prep["consent_token"],
                "grants": bad_grants,
            })),
        ))
        .await;
    assert_err(
        st_bad,
        &b_bad,
        StatusCode::BAD_REQUEST,
        "plugin.scope_invalid",
    );

    // Defense-in-depth at read time if a cross-prefixed grant row exists in SQLite.
    let valid_grants = json!([{"capability":"read:library","scope":{"Object":{"kind":"library","id":lib}},"sensitive":false}]);
    let (st_ok, _, b_ok) = env
        .send(req_json(
            "POST",
            "/api/v1/plugin-installations",
            Some(TOKEN),
            &[("if-match", "\"0\""), ("idempotency-key", "xpref-good")],
            Some(json!({
                "preparation_id": prep["preparation_id"],
                "consent_token": prep["consent_token"],
                "grants": valid_grants,
            })),
        ))
        .await;
    assert_ok(st_ok, &b_ok, StatusCode::ACCEPTED);
    env.state
        .store()
        .with_writer(store::Db::App, |c| {
            c.execute(
                "UPDATE plugin_grants SET object_scope=?1 WHERE plugin_id=?2 AND capability='read:library'",
                rusqlite::params![json!({"Object": {"kind": "library", "id": format!("subscribe:{lib}")}}).to_string(), pid],
            )?;
            Ok(())
        })
        .unwrap();
    let rev = env.get_plugin_rev(pid).await;
    env.enable_plugin(pid, rev, "en-xpref").await;
    grant_ui_trust(&env, pid).await;
    let (status, _, _) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/ui/query"),
            Some(TOKEN),
            &[
                ("x-plugin-package", pkg_hash.as_str()),
                ("x-plugin-generation", "1"),
            ],
            Some(json!({"name": "handles.resolve", "input": {"kind": "library", "id": lib}})),
        ))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let _ = LibraryId::new();
}

#[tokio::test]
async fn review_d9_handles_resolve_includes_stable_target_id() {
    let env = HttpEnv::new().await;
    let pid = "org.example.scopetest";
    let dl = env.insert_downloader("DL-Stable");
    let site = env.insert_site("Site-Stable");
    let pkg = build_ui_pkg(pid, "scopeRemote", &["read:downloads"], None, None);
    let grants = json!([{"capability": "read:downloads", "scope": "Global", "sensitive": false}]);
    let installed = env.install_pkg(&pkg, grants).await;
    env.enable_plugin(pid, installed["revision"].as_i64().unwrap(), "en-st")
        .await;
    grant_ui_trust(&env, pid).await;
    seed_boost_task(
        &env,
        pid,
        "tf-stable-1",
        dl,
        site,
        BoostTaskState::Seeding,
        None,
    );
    let attr = [
        ("x-plugin-package", sha256_hex(&pkg)),
        ("x-plugin-generation", "1".into()),
    ];
    let attr_ref = [
        ("x-plugin-package", attr[0].1.as_str()),
        ("x-plugin-generation", attr[1].1.as_str()),
    ];
    let (st, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/ui/query"),
            Some(TOKEN),
            &attr_ref,
            Some(json!({"name": "handles.resolve", "input": {"kind": "owned_download", "id": "tf-stable-1"}})),
        ))
        .await;
    let data = assert_ok(st, &body, StatusCode::OK);
    assert_eq!(data["target_id"], json!("tf-stable-1"));
    assert_eq!(data["target_kind"], json!("task_fact"));
    assert_eq!(data["downloader_id"], json!(dl.to_string()));
}

#[tokio::test]
async fn review_d9_cleanup_preview_enforces_effective_grants_and_target_scope() {
    let env = HttpEnv::new().await;
    let pid = "org.example.previewscope";
    let dl_a = env.insert_downloader("PrevA");
    let dl_b = env.insert_downloader("PrevB");
    let site = env.insert_site("PrevSite");
    let pkg = build_ui_pkg(
        pid,
        "prevScopeRemote",
        &["command:downloader.delete-files"],
        None,
        None,
    );
    let grants = json!([
        {"capability": "command:downloader.delete-files", "scope": {"Object": {"kind": "downloader", "id": dl_a}}, "sensitive": true}
    ]);
    let installed = env.install_pkg(&pkg, grants).await;
    env.enable_plugin(pid, installed["revision"].as_i64().unwrap(), "en-prev")
        .await;
    grant_ui_trust(&env, pid).await;
    seed_boost_task(
        &env,
        pid,
        "tf-prev-a",
        dl_a,
        site,
        BoostTaskState::RetainedOnly,
        Some("plan-prev-a"),
    );
    seed_boost_task(
        &env,
        pid,
        "tf-prev-b",
        dl_b,
        site,
        BoostTaskState::RetainedOnly,
        Some("plan-prev-b"),
    );
    let pkg_hash = sha256_hex(&pkg);
    let attr = [
        ("x-plugin-package", pkg_hash.as_str()),
        ("x-plugin-generation", "1"),
    ];

    // Out-of-scope selection preview must be rejected with 403.
    let (st_sel, _, _) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/{pid}/brush-cleanup-preview?task_ids=tf-prev-b"),
            Some(TOKEN),
            &attr,
            None,
        ))
        .await;
    assert_eq!(st_sel, StatusCode::FORBIDDEN);

    // Out-of-scope plan preview must be rejected with 403.
    let (st_plan, _, _) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/{pid}/brush-cleanup-preview?plan_handle=plan-prev-b"),
            Some(TOKEN),
            &attr,
            None,
        ))
        .await;
    assert_eq!(st_plan, StatusCode::FORBIDDEN);

    // In-scope plan preview passes authorization (fake downloader port 9 cannot be probed live).
    let (st_ok, _, b_ok) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/{pid}/brush-cleanup-preview?plan_handle=plan-prev-a"),
            Some(TOKEN),
            &attr,
            None,
        ))
        .await;
    assert_ne!(st_ok, StatusCode::FORBIDDEN, "{b_ok}");

    // Native admin path without attribution headers bypasses UI grant scope check.
    let (st_native, _, b_native) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/{pid}/brush-cleanup-preview?plan_handle=plan-prev-b"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_ne!(st_native, StatusCode::FORBIDDEN, "{b_native}");
}

#[path = "review_5ee.rs"]
mod review_5ee;
#[path = "review_697_task_scope.rs"]
mod review_697_task_scope;
