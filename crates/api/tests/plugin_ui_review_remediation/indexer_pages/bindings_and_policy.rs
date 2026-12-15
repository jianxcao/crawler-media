use super::*;
use domain::SiteId;

impl Fixture {
    async fn site_handle(&self, site: SiteId) -> Value {
        self.query(
            "handles.resolve",
            json!({"kind": "site", "id": site}),
            StatusCode::OK,
        )
        .await["handle"]
            .clone()
    }

    async fn submit_payload(&self, key: &str, payload: Value) -> (StatusCode, Value) {
        let (status, _, body) = self
            .env
            .send(req_json(
                "POST",
                &format!("/api/v1/plugins/{PID}/commands"),
                Some(TOKEN),
                &[
                    ("x-plugin-package", &self.hash),
                    ("x-plugin-generation", "1"),
                    ("idempotency-key", key),
                ],
                Some(json!({"kind": "indexer.search", "payload": payload})),
            ))
            .await;
        (status, body)
    }

    async fn operation(&self, id: &str) -> Value {
        let (status, _, body) = self
            .env
            .send(req_json(
                "GET",
                &format!("/api/v1/plugin-operations/{id}"),
                Some(TOKEN),
                &[
                    ("x-plugin-package", &self.hash),
                    ("x-plugin-generation", "1"),
                ],
                None,
            ))
            .await;
        assert_ok(status, &body, StatusCode::OK)
    }

    async fn assert_stale_query(&self, name: &str, input: Value) {
        let (status, _, body) = self
            .env
            .send(req_json(
                "POST",
                &format!("/api/v1/plugins/{PID}/ui/query"),
                Some(TOKEN),
                &[
                    ("x-plugin-package", &self.hash),
                    ("x-plugin-generation", "1"),
                ],
                Some(json!({"name": name, "input": input})),
            ))
            .await;
        assert_err(status, &body, StatusCode::CONFLICT, "plugin.stale_handle");
    }

    fn add_site(&self) -> SiteId {
        let site = self.env.insert_site("Page fixture second site");
        let store = self.env.state.store();
        let mut row = store.get_site(site).unwrap().unwrap();
        row.profile_id = PROFILE.into();
        store
            .save_site(&row, store::ManualCredentialWrite::Unchanged)
            .unwrap();
        site
    }

    fn move_site(&self, site: SiteId) {
        let store = self.env.state.store();
        let mut row = store.get_site(site).unwrap().unwrap();
        row.url = "https://changed.fixture.invalid/".into();
        store
            .save_site(&row, store::ManualCredentialWrite::Unchanged)
            .unwrap();
    }

    fn replace_credential(&self, site: SiteId) {
        let store = self.env.state.store();
        let mut row = store.get_site(site).unwrap().unwrap();
        row.cookie = Some("test-new-cookie".into());
        store
            .save_site(&row, store::ManualCredentialWrite::Replace)
            .unwrap();
    }

    fn run(&self, id: &str) {
        api::run_plugin_command_for_test(&self.env.state, id.parse().unwrap()).unwrap();
    }
}

#[tokio::test]
async fn site_binding_rejects_pre_move_handle_at_admission() {
    let f = Fixture::new().await;
    let old = f.site_handle(f.site).await;
    f.move_site(f.site);
    let (status, body) = f
        .submit_payload("old-site", json!({"sites": [old], "query": "Dune"}))
        .await;
    assert_err(status, &body, StatusCode::CONFLICT, "plugin.stale_handle");
    let id = f.search(None).await;
    assert_eq!(f.operation(&id).await["state"], "succeeded");
}

#[tokio::test]
async fn site_binding_rejects_queued_search_after_credential_change() {
    let f = Fixture::new().await;
    let op = f.submit(None).await;
    let id = op["operation_id"].as_str().unwrap();
    f.replace_credential(f.site);

    f.run(id);
    let operation = f.operation(id).await;
    assert_eq!(operation["state"], "rejected", "{operation}");
    assert!(operation["result"].is_null());
}

#[tokio::test]
async fn site_binding_rejects_recreated_site_with_same_id_and_revision() {
    let f = Fixture::new().await;
    let old = f.site_handle(f.site).await;
    let store = f.env.state.store();
    let stored = store.observe_site(f.site).unwrap().unwrap();

    store.delete_site(f.site).unwrap();
    store.insert_site(stored.site()).unwrap();
    store
        .save_site(stored.site(), store::ManualCredentialWrite::Unchanged)
        .unwrap();
    assert_eq!(
        store.observe_site(f.site).unwrap().unwrap().revision(),
        stored.revision()
    );

    let (status, body) = f
        .submit_payload("recreated-site", json!({"sites": [old], "query": "Dune"}))
        .await;
    assert_err(status, &body, StatusCode::CONFLICT, "plugin.stale_handle");
}

#[tokio::test]
async fn site_binding_fences_native_admin_raw_ids_and_rejects_supplied_bindings() {
    let f = Fixture::new().await;
    let (status, body) = f
        .submit_payload(
            "reserved-binding",
            json!({
                "sites": [f.site_handle(f.site).await], "query": "Dune", "site_bindings": [],
            }),
        )
        .await;
    assert_err(
        status,
        &body,
        StatusCode::BAD_REQUEST,
        "plugin.invalid_input",
    );

    let (status, _, body) = f
        .env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{PID}/commands"),
            Some(TOKEN),
            &[("idempotency-key", "non-object-search-payload")],
            Some(json!({"kind": "indexer.search", "payload": []})),
        ))
        .await;
    assert_err(
        status,
        &body,
        StatusCode::BAD_REQUEST,
        "plugin.invalid_input",
    );

    let (status, _, body) = f
        .env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{PID}/commands"),
            Some(TOKEN),
            &[("idempotency-key", "native-site-binding")],
            Some(
                json!({"kind": "indexer.search", "payload": {"site_id": f.site, "query": "Dune"}}),
            ),
        ))
        .await;
    let accepted = assert_ok(status, &body, StatusCode::ACCEPTED);
    let id = accepted["operation_id"].as_str().unwrap();
    f.replace_credential(f.site);
    f.run(id);
    assert_eq!(f.operation(id).await["state"], "rejected");
}

#[tokio::test]
async fn site_binding_invalidates_multisite_cursor_and_previously_minted_handles() {
    let f = Fixture::new().await;
    let second = f.add_site();
    let payload = json!({
        "sites": [f.site_handle(f.site).await, f.site_handle(second).await],
        "query": "Dune",
    });
    let (status, body) = f.submit_payload("cursor-snapshot", payload.clone()).await;
    let op = assert_ok(status, &body, StatusCode::ACCEPTED);
    let id = op["operation_id"].as_str().unwrap();
    f.run(id);
    let first = f
        .query(
            "indexer.cached",
            json!({"search_operation_id": id, "limit": 2}),
            StatusCode::OK,
        )
        .await;
    let cursor = &first["next_cursor"];
    let candidate = &first["items"][0]["handle"];
    let fresh_page = f
        .query(
            "indexer.cached",
            json!({"search_operation_id": id, "cursor": cursor, "limit": 1}),
            StatusCode::OK,
        )
        .await;
    assert!(fresh_page["items"][0]["handle"].is_string());

    f.move_site(second);
    f.assert_stale_query(
        "indexer.cached",
        json!({"search_operation_id": id, "cursor": cursor}),
    )
    .await;
    f.assert_stale_query("files.selection", json!({"torrent_handle": candidate}))
        .await;
    assert!(f.operation(id).await["result"].is_null());
    let (status, body) = f.submit_payload("cursor-snapshot", payload).await;
    assert!(
        (status == StatusCode::ACCEPTED && body["data"]["result"].is_null())
            || (status == StatusCode::CONFLICT && body["error"]["code"] == "plugin.stale_handle"),
        "{status} {body}"
    );
}

impl Fixture {
    async fn policy(&self, plugin_id: &str, hooks: &[&str]) {
        use super::super::plugin_http_support::pkg;

        const WASM: &[u8] = include_bytes!("../../../../plugin-host/tests/fixtures/policy.wasm");
        let grants: Vec<_> = hooks
            .iter()
            .map(|h| {
                json!({"capability": format!("hooks:{h}"), "scope": "Global", "sensitive": false})
            })
            .collect();
        let permissions: Vec<_> = grants.iter().map(|g| &g["capability"]).collect();
        let hooks_toml = hooks
            .iter()
            .map(|h| format!("\n[[components.hooks]]\nid = \"{h}\"\npriority = 10\n"))
            .collect::<String>();
        let manifest = format!(
            r#"manifest_version = 1
id = "{plugin_id}"
name = "Local policy fixture"
version = "1.0.0"
api = "1.0.0"
license = "MIT"
authors = ["test"]
description = "Local hook fixture"
config_schema = "config.schema.json"
state_schema = 1

[[components]]
id = "policy"
entry = "policy.wasm"
world = "{world}"
permissions = {permissions}
{hooks_toml}
"#,
            world = plugin_api::HOOK_WORLD,
            permissions = json!(permissions),
        );
        let schema = pkg::sample_schema(false, None);
        let package = pkg::build_stored_zip(&[
            ("plugin.toml", manifest.as_bytes()),
            ("config.schema.json", schema.as_bytes()),
            ("policy.wasm", WASM),
        ]);
        self.env.enable_dev_mode().await;
        let installed = self.env.install_pkg(&package, None, json!(grants)).await;
        self.env
            .enable_plugin(
                plugin_id,
                installed["revision"].as_i64().unwrap(),
                &format!("enable-{plugin_id}"),
            )
            .await;
        publish_page_provider(&self.env);
    }

    async fn run_policy_query(&self, sites: &[SiteId], keyword: &str, page: u32) -> String {
        let mut handles = Vec::new();
        for site in sites {
            handles.push(self.site_handle(*site).await);
        }
        let (status, body) = self
            .submit_payload(
                &uuid::Uuid::new_v4().to_string(),
                json!({"sites": handles, "query": keyword, "page": page}),
            )
            .await;
        let op = assert_ok(status, &body, StatusCode::ACCEPTED);
        let id = op["operation_id"].as_str().unwrap();
        self.run(id);
        id.into()
    }
}

#[tokio::test]
async fn search_policy_runs_rejection_before_provider() {
    let f = Fixture::new().await;
    f.policy("org.example.search-before-reject", &["search.before"])
        .await;

    let id = f.run_policy_query(&[f.site], "reject-me", 1).await;
    let op = f.operation(&id).await;
    assert_eq!(op["state"], "rejected", "{op}");
    assert_eq!(op["phase"], "search-policy-rejected");
    f.assert_unavailable(&id, "plugin.operation_unsuccessful")
        .await;
}

#[tokio::test]
async fn search_policy_drops_rejected_candidates_before_the_cache_limit() {
    for hook in ["search.site.after", "search.after"] {
        let f = Fixture::new().await;
        f.policy("org.example.search-policy", &[hook]).await;
        let id = f.run_policy_query(&[f.site], "policy-fixture", 2).await;
        let cached = f
            .query(
                "indexer.cached",
                json!({"search_operation_id": id}),
                StatusCode::OK,
            )
            .await;
        assert_eq!(cached["items"].as_array().unwrap().len(), 1, "{hook}");
        assert_eq!(cached["items"][0]["title"], "B page 2");
        assert!(cached["next_cursor"].is_null());
    }
}

#[tokio::test]
async fn search_policy_pages_follow_post_filter_order() {
    let f = Fixture::new().await;
    f.policy("org.example.search-policy", &["filter.after"])
        .await;
    let id = f.run_policy_query(&[f.site], "RescoreSecond", 1).await;
    let first = f
        .query(
            "indexer.cached",
            json!({"search_operation_id": id, "limit": 1}),
            StatusCode::OK,
        )
        .await;
    assert_eq!(first["items"][0]["title"], "RescoreSecond page 1 item 1");
    let second = f
        .query(
            "indexer.cached",
            json!({"search_operation_id": id, "limit": 1, "cursor": first["next_cursor"]}),
            StatusCode::OK,
        )
        .await;
    assert_eq!(second["items"][0]["title"], "RescoreSecond page 1 item 0");
}

#[tokio::test]
async fn site_change_before_settlement_discards_late_search_result() {
    let f = Fixture::new().await;
    let op = f.submit(None).await;
    let id = op["operation_id"].as_str().unwrap();
    let store = f.env.state.store();
    let claim = store
        .claim_plugin_command(
            id.parse().unwrap(),
            op["revision"].as_i64().unwrap(),
            Some(1),
            0,
            1_700_000_000,
        )
        .unwrap();
    let prepared = serde_json::to_vec(&json!({"items": [{"title": "old site item"}]})).unwrap();
    f.replace_credential(f.site);
    let settled = store
        .record_plugin_command_outcome(
            &claim,
            &PluginCommandOutcome {
                state: PluginOperationState::Succeeded,
                phase: "completed".into(),
                next_run_at: None,
                result: Some(prepared),
                effect: PluginEffectObservation::Confirmed,
            },
        )
        .unwrap();
    assert_eq!(settled.state, PluginOperationState::Failed);
    assert_eq!(settled.effect, PluginEffectObservation::NoEffect);
    assert_eq!(settled.phase, "stale-site-binding");
    assert!(settled.next_run_at.is_none());
    assert!(
        store
            .unresolved_plugin_commands(None, None)
            .unwrap()
            .iter()
            .all(|pending| pending.operation.operation_id != settled.operation_id),
        "a discarded read-only search must not block plugin drain"
    );
    assert!(
        store
            .get_plugin_operation_admin(id.parse().unwrap())
            .unwrap()
            .unwrap()
            .result_json
            .is_none()
    );
    f.assert_unavailable(id, "plugin.operation_unsuccessful")
        .await;
}

#[tokio::test]
async fn site_binding_wasm_invocation_does_not_rebind_after_snapshot() {
    use super::super::plugin_http_support::pkg;

    const INDEXER: &str = "org.example.round31-indexer";
    const WASM: &[u8] =
        include_bytes!("../../../../plugin-host/tests/fixtures/indexer_fixture.wasm");

    let f = Fixture::new().await;
    let store = f.env.state.store();
    let mut site = store.get_site(f.site).unwrap().unwrap();
    site.profile_id = format!("plugin:{INDEXER}/fixture");
    site.rate_limit_per_minute = None;
    store
        .save_site(&site, store::ManualCredentialWrite::Unchanged)
        .unwrap();
    let manifest = format!(
        r#"manifest_version = 1
id = "{INDEXER}"
name = "Round 31 local indexer fixture"
version = "1.0.0"
api = "1.0.0"
license = "MIT"
authors = ["test"]
description = "Local indexer site fence"
config_schema = "config.schema.json"
state_schema = 1
credential_binding = "invocation-site"

[[components]]
id = "fixture"
entry = "indexer.wasm"
world = "{world}"
permissions = ["indexer:provide"]

[[components.indexers]]
id = "fixture"
name = "Fixture"
kind = "pt"
capabilities = ["search", "rss", "detail", "resolve-download", "user-stats", "categories"]
site_schema = "site.schema.json"
"#,
        world = plugin_host::INDEXER_WORLD
    );
    let schema = pkg::sample_schema(false, None);
    let package = pkg::build_stored_zip(&[
        ("plugin.toml", manifest.as_bytes()),
        ("config.schema.json", schema.as_bytes()),
        ("site.schema.json", schema.as_bytes()),
        ("indexer.wasm", WASM),
    ]);
    let key = pkg::TestSigningKey::generate(29041);
    f.env.pin_trust_key(&key, "round31-wasm-affinity").await;
    let installed = f.env.install_pkg(
        &package,
        Some(&key.sign_package(&package)),
        json!([{"capability": "indexer:provide", "scope": {"Site": f.site}, "sensitive": true}]),
    ).await;
    f.env
        .enable_plugin(
            INDEXER,
            installed["revision"].as_i64().unwrap(),
            "round31-wasm-enable",
        )
        .await;

    let search = |obs: &store::SiteObservation| {
        f.env
            .state
            .indexer()
            .search_page_categories_at_sites_with_snapshot(
                &f.env.state.indexer().snapshot(),
                std::slice::from_ref(obs.site()),
                "local-round31-fixture",
                1,
                &[],
                &[(
                    f.site,
                    indexer::ProviderSiteVersion {
                        revision: obs.revision(),
                        credential_epoch: obs.credential_epoch().storage_key(),
                    },
                )]
                .into_iter()
                .collect(),
            )
    };
    let captured = store.observe_site(f.site).unwrap().unwrap();
    assert_eq!(search(&captured).torrents.len(), 1);

    // The provider sees this same site ID after capture, first with a new
    // revision, then with an entirely new credential epoch.
    site.name.push_str(" renamed");
    store
        .save_site(&site, store::ManualCredentialWrite::Unchanged)
        .unwrap();
    let stale_rev = search(&captured);
    assert!(stale_rev.torrents.is_empty(), "{stale_rev:?}");
    assert_eq!(stale_rev.failures.len(), 1);

    f.replace_credential(f.site);
    let stale_epoch = search(&captured);
    assert!(stale_epoch.torrents.is_empty(), "{stale_epoch:?}");
    assert_eq!(stale_epoch.failures.len(), 1);
    let fresh = store.observe_site(f.site).unwrap().unwrap();
    assert_eq!(search(&fresh).torrents.len(), 1);
}
