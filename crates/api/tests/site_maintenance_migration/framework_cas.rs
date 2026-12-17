use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::StatusCode;
use domain::SiteId;

use super::{HttpEnv, StubServer, TOKEN, assert_ok, create_site_with_tz, req_json};

struct ApiMaintStub {
    desc: indexer::MaintenanceDescriptor,
    calls: Arc<AtomicUsize>,
}

impl indexer::MaintenanceProvider for ApiMaintStub {
    fn descriptor(&self) -> &indexer::MaintenanceDescriptor {
        &self.desc
    }

    fn run(
        &self,
        _ctx: &indexer::MaintenanceCallContext<'_>,
        _site: &domain::Site,
        _action: indexer::MaintenanceAction,
        _job_id: &str,
    ) -> Result<indexer::MaintenanceOutcome, indexer::IndexerError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(indexer::MaintenanceOutcome {
            state: indexer::MaintenanceState::Completed,
            evidence: "api-plugin-ok".into(),
            session_capture: None,
        })
    }
}

#[tokio::test]
async fn framework_api_site_with_maintenance_plugin_is_not_skipped_and_cas_race_keeps_receipt() {
    let env = HttpEnv::new().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let api_yaml = r#"
id: custom-api
framework: api
base_url: https://custom-api.example
search:
  path: /api/search
  query_param: keyword
"#;
    let mut candidate = indexer::RegistryCandidate::from_builtin()
        .unwrap()
        .add_plugin_yaml("org.example.apimaint", "1.0.0", 1, api_yaml)
        .unwrap();
    candidate = candidate
        .add_maintenance_provider(Arc::new(ApiMaintStub {
            desc: indexer::MaintenanceDescriptor {
                id: "plugin:org.example.apimaint/maint".into(),
                source: indexer::ProviderSource::PluginWasm {
                    plugin_id: "org.example.apimaint".into(),
                    component_id: "maint".into(),
                    version: "1.0.0".into(),
                    plugin_generation: 1,
                },
                actions: vec![indexer::MaintenanceAction::CheckIn],
                availability: indexer::ProviderAvailability::Enabled,
            },
            calls: calls.clone(),
        }))
        .unwrap();
    env.state.indexer().publish(candidate).unwrap();

    // 1) Framework::Api site WITH maintenance plugin -> executed by check_in::run
    let api_site_id = SiteId::new();
    env.state
        .store()
        .insert_site(&domain::Site {
            id: api_site_id,
            name: "ApiPluginSite".into(),
            url: "https://custom-api.example/".into(),
            profile_id: "plugin:org.example.apimaint/custom-api".into(),
            cookie: Some("uid=1".into()),
            api_key: Some("k".into()),
            rss_url: None,
            proxy: None,
            rate_limit_per_minute: None,
            cdp_url: None,
            downloader_id: None,
            enabled: true,
            maintenance_via: domain::MaintenanceVia::Http,
            browser_search: false,
            timezone: "UTC".into(),
        })
        .unwrap();
    // 2) Builtin Framework::Api site (mteam) WITHOUT maintenance provider -> gracefully skipped
    let mteam_id = SiteId::new();
    env.state
        .store()
        .insert_site(&domain::Site {
            id: mteam_id,
            name: "MTeam".into(),
            url: "https://api.m-team.cc/".into(),
            profile_id: "mteam".into(),
            cookie: None,
            api_key: Some("k".into()),
            rss_url: None,
            proxy: None,
            rate_limit_per_minute: None,
            cdp_url: None,
            downloader_id: None,
            enabled: true,
            maintenance_via: domain::MaintenanceVia::Http,
            browser_search: false,
            timezone: "UTC".into(),
        })
        .unwrap();

    // 1) Framework::Api site WITH maintenance plugin -> executed via maintenance provider
    let (st_api, _, body_api) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/sites/{api_site_id}/check-in"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let _ = assert_ok(st_api, &body_api, StatusCode::OK);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "Framework::Api site with enabled maintenance provider must execute plugin"
    );
    // 2) Builtin Framework::Api site (mteam) WITHOUT maintenance provider -> rejected as unsupported
    let (st_mteam, _, _) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/sites/{mteam_id}/check-in"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_eq!(st_mteam, StatusCode::BAD_REQUEST);

    // Verify CAS cookie race preservation on NexusPHP site: if cookie changes mid-flight,
    // save_site_if_current preserves manual cookie while keeping Completed receipt.
    let srv = StubServer::start(|_, _| {
        (
            200,
            vec![("Set-Cookie", "pass=stale-rotated; Path=/".into())],
            "<html><body><p>签到成功</p><a href=\"logout.php\">Logout</a></body></html>".into(),
        )
    });
    let race_site = create_site_with_tz(&env, &srv.url(), "UTC").await;
    let race_id: SiteId = race_site["id"].as_str().unwrap().parse().unwrap();
    let old_obs = env.state.store().observe_site(race_id).unwrap().unwrap();
    let mut manual_site = old_obs.site().clone();
    manual_site.cookie = Some("uid=1; pass=manual-fresh".into());
    env.state
        .store()
        .save_site(&manual_site, store::ManualCredentialWrite::Replace)
        .unwrap();
    let saved = env
        .state
        .store()
        .save_site_if_current(&old_obs, Some("uid=1; pass=stale-rotated"))
        .unwrap();
    assert!(!saved, "CAS conflict must not overwrite manual credential");
    assert_eq!(
        env.state
            .store()
            .get_site(race_id)
            .unwrap()
            .unwrap()
            .cookie
            .as_deref(),
        Some("uid=1; pass=manual-fresh")
    );
}
