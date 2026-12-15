#[path = "indexer_pages/bindings_and_policy.rs"]
mod bindings_and_policy;

use std::sync::Arc;

use domain::{Site, Torrent};
use indexer::{
    IndexerError, IndexerProvider, ProviderCallContext, ProviderDescriptor, RegistryCandidate,
    ResolvedDownload, SearchQuery,
};
use serde_json::Value;

use super::{
    HttpEnv, StatusCode, TOKEN, assert_err, assert_ok, json, req_json, setup_indexer_plugin,
};
use store::plugins::{PluginCommandOutcome, PluginEffectObservation, PluginOperationState};

const PID: &str = "org.example.indexer.pages";
const PROFILE: &str = "page_fixture";

struct PageProvider {
    descriptor: ProviderDescriptor,
}

impl IndexerProvider for PageProvider {
    fn descriptor(&self) -> &ProviderDescriptor {
        &self.descriptor
    }

    fn search(
        &self,
        _: &ProviderCallContext<'_>,
        site: &Site,
        query: &SearchQuery<'_>,
    ) -> Result<Vec<Torrent>, IndexerError> {
        Ok((0..51)
            .map(|i| Torrent {
                site_id: site.id,
                title: match query.keyword {
                    "policy-fixture" if i < 50 => "A".into(),
                    "policy-fixture" => format!("B page {}", query.page),
                    _ => format!("{} page {} item {i}", query.keyword, query.page),
                },
                id: Some(i.to_string()),
                enclosure: format!("https://fixture.invalid/{i}"),
                free_until: None,
                free_2x: false,
                size_bytes: None,
                seeders: None,
                leechers: None,
                snatched: None,
                upload_time: None,
                poster_url: None,
                free: true,
                hr: None,
                imdb_id: None,
                detail_url: None,
                category: None,
            })
            .collect())
    }

    fn rss(
        &self,
        _: &ProviderCallContext<'_>,
        _: &Site,
        _: Option<&str>,
    ) -> Result<Vec<Torrent>, IndexerError> {
        unreachable!()
    }

    fn resolve_download(
        &self,
        _: &ProviderCallContext<'_>,
        _: &Site,
        _: &Torrent,
    ) -> Result<Option<ResolvedDownload>, IndexerError> {
        unreachable!()
    }
}

fn publish_page_provider(env: &HttpEnv) {
    let provider = PageProvider {
        descriptor: ProviderDescriptor {
            id: PROFILE.into(),
            name: "Page fixture".into(),
            kind: "builtin".into(),
            source: indexer::ProviderSource::Builtin,
            auth_types: vec![indexer::AuthType::Cookie],
            capabilities: vec![indexer::ProviderCapability::Search],
            availability: indexer::ProviderAvailability::Enabled,
            hidden_from_catalog: false,
        },
    };
    let reg = RegistryCandidate::from_builtin()
        .unwrap()
        .add_indexer_provider(Arc::new(provider))
        .unwrap();
    env.state.indexer().publish(reg).unwrap();
}

struct Fixture {
    env: HttpEnv,
    hash: String,
    site: domain::SiteId,
}

impl Fixture {
    async fn new() -> Self {
        let env = HttpEnv::new().await;
        let hash = setup_indexer_plugin(&env, 754, PID).await;
        publish_page_provider(&env);
        let site = env.insert_site("Page test");
        let store = env.state.store();
        let mut row = store.get_site(site).unwrap().unwrap();
        row.profile_id = PROFILE.into();
        store
            .save_site(&row, store::ManualCredentialWrite::Unchanged)
            .unwrap();
        Self { env, hash, site }
    }

    async fn query(&self, name: &str, input: Value, expected: StatusCode) -> Value {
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
                Some(json!({ "name": name, "input": input })),
            ))
            .await;
        if expected.is_success() {
            assert_ok(status, &body, expected)
        } else {
            assert_err(status, &body, expected, "plugin.invalid_input")
        }
    }

    async fn submit(&self, page: Option<u32>) -> Value {
        let resolved = self
            .query(
                "handles.resolve",
                json!({ "kind": "site", "id": self.site }),
                StatusCode::OK,
            )
            .await;
        let mut payload = json!({ "sites": [resolved["handle"]], "query": "Dune" });
        if let Some(page) = page {
            payload["page"] = json!(page);
        }
        let (status, _, body) = self
            .env
            .send(req_json(
                "POST",
                &format!("/api/v1/plugins/{PID}/commands"),
                Some(TOKEN),
                &[
                    ("x-plugin-package", &self.hash),
                    ("x-plugin-generation", "1"),
                    ("idempotency-key", &uuid::Uuid::new_v4().to_string()),
                ],
                Some(json!({ "kind": "indexer.search", "payload": payload })),
            ))
            .await;
        assert_ok(status, &body, StatusCode::ACCEPTED)
    }

    async fn search(&self, page: Option<u32>) -> String {
        let op = self.submit(page).await;
        let id = op["operation_id"].as_str().unwrap();
        api::run_plugin_command_for_test(&self.env.state, id.parse().unwrap()).unwrap();
        id.to_owned()
    }

    async fn assert_unavailable(&self, id: &str, code: &str) {
        let generation = self
            .env
            .state
            .store()
            .get_plugin(PID)
            .unwrap()
            .unwrap()
            .generation;
        let (status, _, body) = self
            .env
            .send(req_json(
                "POST",
                &format!("/api/v1/plugins/{PID}/ui/query"),
                Some(TOKEN),
                &[
                    ("x-plugin-package", &self.hash),
                    ("x-plugin-generation", &generation.to_string()),
                ],
                Some(json!({"name": "indexer.cached", "input": {"search_operation_id": id}})),
            ))
            .await;
        assert_err(status, &body, StatusCode::CONFLICT, code);
    }
}

#[tokio::test]
async fn cached_does_not_mint_new_handles_for_an_old_generation() {
    let f = Fixture::new().await;
    let id = f.search(None).await;
    f.env
        .disable_plugin(PID, f.env.get_plugin_rev(PID).await, "pages-disable")
        .await;
    f.env
        .enable_plugin(PID, f.env.get_plugin_rev(PID).await, "pages-enable")
        .await;
    f.assert_unavailable(&id, "plugin.stale_generation").await;
}

#[tokio::test]
async fn cached_rejects_nonterminal_and_unsuccessful_searches() {
    let f = Fixture::new().await;
    let store = f.env.state.store();
    for (state, effect, next_run_at, code) in [
        (
            PluginOperationState::Deferred,
            PluginEffectObservation::NoEffect,
            Some(1_900_000_000),
            "plugin.operation_not_ready",
        ),
        (
            PluginOperationState::Unknown,
            PluginEffectObservation::Unknown,
            None,
            "plugin.operation_not_ready",
        ),
        (
            PluginOperationState::Rejected,
            PluginEffectObservation::NoEffect,
            None,
            "plugin.operation_unsuccessful",
        ),
    ] {
        let op = f.submit(None).await;
        let id = op["operation_id"].as_str().unwrap();
        let claim = store
            .claim_plugin_command(
                id.parse().unwrap(),
                op["revision"].as_i64().unwrap(),
                Some(1),
                0,
                1_700_000_000,
            )
            .unwrap();
        store
            .record_plugin_command_outcome(
                &claim,
                &PluginCommandOutcome {
                    state,
                    phase: "not-ready".into(),
                    next_run_at,
                    result: None,
                    effect,
                },
            )
            .unwrap();
        f.assert_unavailable(id, code).await;
    }
}

#[tokio::test]
async fn command_uses_the_requested_bounded_provider_page() {
    let f = Fixture::new().await;
    for (page, expected) in [(Some(3), 3), (None, 1), (Some(0), 1), (Some(101), 100)] {
        let id = f.search(page).await;
        let cached = f
            .query(
                "indexer.cached",
                json!({"search_operation_id": id}),
                StatusCode::OK,
            )
            .await;
        assert_eq!(
            cached["items"][0]["title"],
            format!("Dune page {expected} item 0")
        );
        assert_eq!(cached["items"].as_array().unwrap().len(), 50);
        assert!(cached["next_cursor"].is_null());
    }
}

#[tokio::test]
async fn cached_cursor_resumes_the_same_search_with_absolute_torrent_handles() {
    let f = Fixture::new().await;
    let id = f.search(None).await;
    let first = f
        .query(
            "indexer.cached",
            json!({"search_operation_id": id, "limit": 48}),
            StatusCode::OK,
        )
        .await;
    assert_eq!(first["items"].as_array().unwrap().len(), 48);
    let cursor = first["next_cursor"]
        .as_str()
        .expect("two cached rows remain");
    let last = f
        .query(
            "indexer.cached",
            json!({"search_operation_id": id, "cursor": cursor, "limit": 3}),
            StatusCode::OK,
        )
        .await;
    assert_eq!(last["items"].as_array().unwrap().len(), 2);
    assert_eq!(last["items"][0]["title"], "Dune page 1 item 48");
    assert_eq!(last["items"][1]["title"], "Dune page 1 item 49");
    assert!(last["next_cursor"].is_null());
    let resolved = f
        .query(
            "files.selection",
            json!({"torrent_handle": last["items"][0]["handle"]}),
            StatusCode::OK,
        )
        .await;
    assert_eq!(resolved["entity_id"], format!("{id}:48"));

    let other = f.search(Some(2)).await;
    for (operation, malformed) in [
        (&other, cursor.to_owned()),
        (&id, "invalid".to_owned()),
        (&id, format!("{id}:0")),
        (&id, format!("{id}:50")),
        (&id, format!("{id}:+1")),
        (&id, format!("{id}:01")),
    ] {
        f.query(
            "indexer.cached",
            json!({"search_operation_id": operation, "cursor": malformed}),
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
}

#[tokio::test]
async fn guest_search_without_a_typed_payload_is_not_accepted_or_queued() {
    use std::time::Duration;

    use plugin_api::{CommandAction, CommandRequest, ErrorCode, GuestRole};
    use plugin_host::Invocation;
    use store::plugins::PluginSubject;

    use super::{TestSigningKey, build_ui_pkg};

    let env = HttpEnv::new().await;
    let pid = "org.example.guest.search";
    let key = TestSigningKey::generate(755);
    env.pin_trust_key(&key, "k-755").await;
    let pkg = build_ui_pkg(
        pid,
        "guestSearchRemote",
        &["read:sites"],
        Some(&["kv", "command:indexer.search"]),
        None,
    );
    let grants = json!([
        { "capability": "kv", "scope": "Global", "sensitive": false },
        { "capability": "command:indexer.search", "scope": "Global", "sensitive": false }
    ]);
    env.install_pkg(&pkg, Some(&key.sign_package(&pkg)), grants)
        .await;
    env.enable_plugin(pid, env.get_plugin_rev(pid).await, "guest-search")
        .await;

    let ports = env.state.plugins().host_ports();
    let mut inv = Invocation::new(pid, Duration::from_secs(5));
    inv.role = GuestRole::Task;
    inv.provider_id = Some("worker".into());
    let _guard = ports.begin_invocation(&inv).unwrap();
    assert!(ports.authorized(&inv, "command:indexer.search"));
    let request = CommandRequest {
        action: CommandAction::Other {
            kind: "indexer.search".into(),
            summary: "IndexerSearch".into(),
        },
        idempotency_key: "guest-search-submit".into(),
        expected_revision: None,
    };
    let err = ports.commands_submit(&inv, request).unwrap_err();
    assert_eq!(err.code, ErrorCode::Unsupported);
    let subject = PluginSubject::Task {
        plugin_id: pid.into(),
        task_id: "Task".into(),
    };
    assert!(
        env.state
            .store()
            .list_plugin_operations(&subject, None, None)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn catalog_read_does_not_include_the_site_search_cache() {
    use super::{TestSigningKey, build_ui_pkg, grant_ui_trust};

    let env = HttpEnv::new().await;
    let key = TestSigningKey::generate(756);
    env.pin_trust_key(&key, "k-756").await;
    let pkg = build_ui_pkg(PID, "catalogOnlyRemote", &["read:catalog"], None, None);
    env.install_pkg(&pkg, Some(&key.sign_package(&pkg)), json!([]))
        .await;
    env.enable_plugin(PID, env.get_plugin_rev(PID).await, "catalog-only")
        .await;
    grant_ui_trust(&env, PID).await;
    let (status, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{PID}/ui/query"),
            Some(TOKEN),
            &[],
            Some(json!({"name": "indexer.cached", "input": {"search_operation_id": uuid::Uuid::new_v4()}})),
        ))
        .await;
    assert_err(
        status,
        &body,
        StatusCode::FORBIDDEN,
        "plugin.capability_denied",
    );
}
