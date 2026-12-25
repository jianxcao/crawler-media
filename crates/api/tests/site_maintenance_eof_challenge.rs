mod command_outcomes {
    use std::net::TcpListener;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use super::plugin_http_support::{HttpEnv, TOKEN, assert_ok, etag, req_json};
    use axum::http::StatusCode;
    use domain::{MaintenanceVia, PluginOperationId, Site, SiteId};
    use jobs::{JobIdentity, JobKind, JobScope};
    use plugin_api::{CommandAction, CommandRequest, GuestRole, MaintenanceAction};
    use plugin_host::Invocation;
    use serde_json::json;
    use store::SiteMaintenanceState;
    use store::plugins::{
        PluginGrant, PluginGrantScope, PluginLifecycleObservation, PluginOperationState,
        PluginRecord, PluginVersionMetadata,
    };

    use super::{
        ENDPOINT_WASM, StubBehavior, insert_nexus_site, latest_checkin_receipt, spawn_raw_stub,
    };

    fn enable_guest_maint_plugin_for_sites(env: &HttpEnv, site_ids: &[SiteId]) -> PluginRecord {
        let rel = "plugins/pkg/org.example.ep-maint-cmd/v1/ep.wasm";
        let path = env.state.store().data_dir().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, ENDPOINT_WASM).unwrap();
        let meta = PluginVersionMetadata {
            plugin_id: "org.example.ep-maint-cmd".into(),
            package_hash: "ep-maint-cmd-h1".into(),
            version: "1.0.0".into(),
            manifest_json: "{}".into(),
            config_schema_json: "{}".into(),
            state_schema: "1".into(),
            artifact_path: rel.into(),
            package_source: "development".into(),
            ui_metadata_ref: None,
            credential_bound: true,
        };
        let p = env.state.store().register_plugin_version(&meta, 0).unwrap();
        let grants: Vec<_> = site_ids
            .iter()
            .flat_map(|&site_id| {
                ["command:site.check-in", "command:site.verify-session"]
                    .into_iter()
                    .map(move |cap| PluginGrant {
                        capability: cap.into(),
                        scope: PluginGrantScope::Site(site_id),
                        sensitive: false,
                    })
            })
            .collect();
        let p = env
            .state
            .store()
            .replace_plugin_grants(&p.plugin_id, &p.package_hash, p.revision, &grants)
            .unwrap();
        let snap = env
            .state
            .store()
            .begin_plugin_lifecycle(&p.plugin_id, p.revision, uuid::Uuid::new_v4(), true)
            .unwrap();
        env.state
            .store()
            .finalize_plugin_lifecycle(&PluginLifecycleObservation {
                plugin_id: snap.plugin_id,
                revision: snap.revision,
                generation: snap.generation,
                operation_id: snap.active_operation_id.unwrap(),
                workers_exited: true,
                unknown_effects_reconciled: true,
                validation_succeeded: true,
            })
            .unwrap()
    }

    fn submit_guest_site_maintenance(
        env: &HttpEnv,
        plugin: &PluginRecord,
        site_id: SiteId,
        action: MaintenanceAction,
        idem_key: &str,
    ) -> uuid::Uuid {
        let ports = env.state.plugins().host_ports();
        let mut inv = Invocation::new(plugin.plugin_id.clone(), Duration::from_secs(5));
        inv.generation = u64::try_from(plugin.generation).unwrap();
        inv.role = GuestRole::Endpoint;
        inv.site_id = Some(format!("site:{site_id}"));
        let _guard = ports.begin_invocation(&inv).unwrap();
        let op_id = ports
            .commands_submit(
                &inv,
                CommandRequest {
                    action: CommandAction::SiteMaintenance {
                        site_handle: format!("site:{site_id}"),
                        action,
                    },
                    idempotency_key: idem_key.into(),
                    expected_revision: None,
                },
            )
            .unwrap();
        op_id.parse().unwrap()
    }

    async fn tick_jobs(env: &HttpEnv, now: i64) {
        let (st, _, body) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/jobs/tick?now={now}"),
                Some(TOKEN),
                &[],
                Some(json!({})),
            ))
            .await;
        assert_ok(st, &body, StatusCode::OK);
    }

    #[tokio::test]
    async fn plugin_actions_checkin_eof_reaches_unknown_and_schedules_reconcile_without_duplicate_post()
     {
        let env = HttpEnv::new().await;
        let (addr, hits, _srv) = spawn_raw_stub(vec![StubBehavior::DropImmediately]);
        let site_id = insert_nexus_site(&env, &format!("http://{addr}/")).await;

        let (st_status, hdrs_status, body_status) = env
            .send(req_json(
                "GET",
                &format!("/api/v1/sites/{site_id}/plugin-status"),
                Some(TOKEN),
                &[],
                None,
            ))
            .await;
        assert_ok(st_status, &body_status, StatusCode::OK);
        let site_etag = etag(&hdrs_status);

        let (st1, _, body1) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/sites/{site_id}/plugin-actions"),
                Some(TOKEN),
                &[("if-match", &site_etag), ("idempotency-key", "pa-eof-1")],
                Some(json!({ "action": "checkin" })),
            ))
            .await;
        let op1 = assert_ok(st1, &body1, StatusCode::ACCEPTED);
        let op1_id: uuid::Uuid = op1["operation_id"].as_str().unwrap().parse().unwrap();

        tick_jobs(&env, 1_795_276_800).await;

        let (st_op1, _, body_op1) = env
            .send(req_json(
                "GET",
                &format!("/api/v1/plugin-operations/{op1_id}"),
                Some(TOKEN),
                &[],
                None,
            ))
            .await;
        let view1 = assert_ok(st_op1, &body_op1, StatusCode::OK);
        assert_eq!(view1["state"], "unknown");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            latest_checkin_receipt(&env, site_id).state,
            SiteMaintenanceState::Unknown
        );

        let reconcile_jobs = env
            .state
            .jobs()
            .acquire()
            .unwrap()
            .jobs_for_identity(
                JobIdentity {
                    kind: JobKind::PluginReconcile,
                    scope: JobScope::PluginOperation(PluginOperationId::from_uuid(op1_id)),
                },
                10,
            )
            .unwrap();
        assert!(
            !reconcile_jobs.is_empty(),
            "unknown plugin-actions operation must schedule PluginReconcile job"
        );

        let (st2, _, body2) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/sites/{site_id}/plugin-actions"),
                Some(TOKEN),
                &[("if-match", &site_etag), ("idempotency-key", "pa-eof-2")],
                Some(json!({ "action": "checkin" })),
            ))
            .await;
        let op2 = assert_ok(st2, &body2, StatusCode::ACCEPTED);
        let op2_id: uuid::Uuid = op2["operation_id"].as_str().unwrap().parse().unwrap();
        tick_jobs(&env, 1_795_276_801).await;

        let (st_op2, _, body_op2) = env
            .send(req_json(
                "GET",
                &format!("/api/v1/plugin-operations/{op2_id}"),
                Some(TOKEN),
                &[],
                None,
            ))
            .await;
        let view2 = assert_ok(st_op2, &body_op2, StatusCode::OK);
        assert_eq!(view2["state"], "rejected");
        assert_eq!(view2["phase"], "blocked-unknown");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn guest_site_maintenance_checkin_eof_transitions_to_unknown() {
        let env = HttpEnv::new().await;
        let (addr, hits, _srv) = spawn_raw_stub(vec![StubBehavior::DropImmediately]);
        let site_id = insert_nexus_site(&env, &format!("http://{addr}/")).await;
        let plugin = enable_guest_maint_plugin_for_sites(&env, &[site_id]);

        let op_id = submit_guest_site_maintenance(
            &env,
            &plugin,
            site_id,
            MaintenanceAction::CheckIn,
            "guest-checkin-eof-1",
        );
        tick_jobs(&env, 1_795_276_802).await;

        let pending = env
            .state
            .store()
            .plugin_command_status(op_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            pending.operation.state,
            PluginOperationState::Unknown,
            "guest SiteMaintenance CheckIn EOF must transition to Unknown, got {:?} ({})",
            pending.operation.state,
            pending.operation.phase
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            latest_checkin_receipt(&env, site_id).state,
            SiteMaintenanceState::Unknown
        );
    }

    #[tokio::test]
    async fn guest_site_maintenance_non_success_failures_transition_to_failed_or_rejected() {
        let env = HttpEnv::new().await;
        let (addr, hits, srv) = spawn_raw_stub(vec![StubBehavior::ChallengeHtml]);
        let challenge_site = insert_nexus_site(&env, &format!("http://{addr}/")).await;

        let dead = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_addr = dead.local_addr().unwrap();
        drop(dead);
        let refused_site = insert_nexus_site(&env, &format!("http://{dead_addr}/")).await;

        let bad_tz_site = SiteId::new();
        env.state
            .store()
            .insert_site(&Site {
                id: bad_tz_site,
                name: "BadTzGuest".into(),
                url: "http://127.0.0.1:9/".into(),
                profile_id: "pterclub".into(),
                cookie: Some("uid=1".into()),
                api_key: None,
                rss_url: None,
                proxy: None,
                rate_limit_per_minute: None,
                cdp_url: None,
                downloader_id: None,
                enabled: true,
                maintenance_via: MaintenanceVia::Http,
                browser_search: false,
                timezone: "Mars/Olympus_Mons".into(),
            })
            .unwrap();

        let plugin =
            enable_guest_maint_plugin_for_sites(&env, &[challenge_site, refused_site, bad_tz_site]);

        // 1. Challenge -> Failed
        let op_challenge = submit_guest_site_maintenance(
            &env,
            &plugin,
            challenge_site,
            MaintenanceAction::CheckIn,
            "guest-challenge-1",
        );
        tick_jobs(&env, 1_795_276_803).await;
        let op_c = env
            .state
            .store()
            .plugin_command_status(op_challenge)
            .unwrap()
            .unwrap()
            .operation;
        assert_eq!(op_c.state, PluginOperationState::Failed);
        assert_eq!(op_c.phase, "maintenance-failed");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let r_c = latest_checkin_receipt(&env, challenge_site);
        assert_eq!(r_c.state, SiteMaintenanceState::Failed);
        assert_eq!(r_c.outcome.as_deref(), Some("challenge"));
        srv.join().unwrap();

        // 2. ConnectRefused -> Failed
        let op_refused = submit_guest_site_maintenance(
            &env,
            &plugin,
            refused_site,
            MaintenanceAction::CheckIn,
            "guest-refused-1",
        );
        tick_jobs(&env, 1_795_276_804).await;
        let op_r = env
            .state
            .store()
            .plugin_command_status(op_refused)
            .unwrap()
            .unwrap()
            .operation;
        assert_eq!(op_r.state, PluginOperationState::Failed);
        assert_eq!(op_r.phase, "maintenance-failed");
        assert_eq!(
            latest_checkin_receipt(&env, refused_site).state,
            SiteMaintenanceState::Failed
        );

        // 3. InvalidTimezone -> Rejected
        let op_tz = submit_guest_site_maintenance(
            &env,
            &plugin,
            bad_tz_site,
            MaintenanceAction::CheckIn,
            "guest-badtz-1",
        );
        tick_jobs(&env, 1_795_276_805).await;
        let op_tz_res = env
            .state
            .store()
            .plugin_command_status(op_tz)
            .unwrap()
            .unwrap()
            .operation;
        assert_eq!(op_tz_res.state, PluginOperationState::Rejected);
        assert_eq!(op_tz_res.phase, "invalid-timezone");
    }

    #[test]
    fn wasm_maintenance_post_302_same_origin_connection_refused_freezes_receipt_unknown() {
        use std::io::{Read as _, Write as _};
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let post_hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&post_hits);
        let srv = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            hits_srv.fetch_add(1, Ordering::SeqCst);
            // Drop listener before sending 302 so same-origin GET /done gets ConnectionRefused.
            drop(listener);
            let _ = stream.write_all(
                b"HTTP/1.1 302 Found\r\nLocation: /done\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            let _ = stream.flush();
            drop(stream);
        });

        let store = Arc::new(api::Store::open(dir.path().join("data")).unwrap());
        let dl = Arc::new(downloader::MemoryDownloader::new(dir.path().join("dl")));
        let fetcher = Arc::new(super::OfflineFetcherForTest);
        let policy = net_guard::TargetPolicy::production().with_test_loopback_socket(addr);
        let state = api::ApiState::new_arc(
            store,
            TOKEN.into(),
            indexer::RegistrySnapshot::builtin().unwrap(),
            fetcher,
            dl,
        )
        .unwrap()
        .with_plugin_http_policy_override(policy);

        let site_id = SiteId::new();
        state
            .store()
            .insert_site(&Site {
                id: site_id,
                name: "WasmMaint302Refused".into(),
                url: format!("http://{addr}"),
                profile_id: "demo".into(),
                cookie: Some("uid=1".into()),
                api_key: None,
                rss_url: None,
                proxy: None,
                rate_limit_per_minute: None,
                cdp_url: None,
                downloader_id: None,
                enabled: true,
                maintenance_via: MaintenanceVia::Http,
                browser_search: false,
                timezone: "UTC".into(),
            })
            .unwrap();
        super::install_maint_plugin(&state, "org.example.maint-302", site_id);
        api::plugins::sync_registry_snapshot(&state, true).unwrap();

        let obs = state.store().observe_site(site_id).unwrap().unwrap();
        let provider_id = "plugin:org.example.maint-302/maint";
        let err1 = api::site_maintenance::execute_receipt_maintenance(
            &state,
            &obs,
            indexer::MaintenanceAction::CheckIn,
            Some(provider_id),
            1_795_276_800,
            "http-checkin",
        )
        .err()
        .expect("POST -> 302 -> ConnectionRefused must not succeed");
        srv.join().unwrap();
        assert!(
            matches!(err1, api::site_maintenance::MaintenanceError::Unknown(_)),
            "expected MaintenanceError::Unknown on POST -> 302 -> ConnectionRefused, got {err1:?}"
        );
        assert_eq!(post_hits.load(Ordering::SeqCst), 1);
        let receipt = super::latest_checkin_receipt_from_state(&state, site_id);
        assert_eq!(receipt.state, SiteMaintenanceState::Unknown);

        let err2 = api::site_maintenance::execute_receipt_maintenance(
            &state,
            &obs,
            indexer::MaintenanceAction::CheckIn,
            Some(provider_id),
            1_795_276_805,
            "http-checkin",
        )
        .err()
        .expect("retry in same window must be blocked");
        assert!(
            matches!(
                err2,
                api::site_maintenance::MaintenanceError::BlockedUnknown(_)
            ),
            "expected BlockedUnknown on retry, got {err2:?}"
        );
        assert_eq!(post_hits.load(Ordering::SeqCst), 1);
    }

    fn spawn_302_post_server(
        location: String,
    ) -> (
        std::net::SocketAddr,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = std::sync::Arc::clone(&hits);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_srv = std::sync::Arc::clone(&stop);
        listener.set_nonblocking(true).unwrap();
        let handle = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::Acquire) {
                if let Ok((mut s, _)) = listener.accept() {
                    let mut buf = [0u8; 4096];
                    let _ = std::io::Read::read(&mut s, &mut buf);
                    hits_srv.fetch_add(1, Ordering::SeqCst);
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = std::io::Write::write_all(&mut s, resp.as_bytes());
                    let _ = std::io::Write::flush(&mut s);
                } else {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        });
        (addr, hits, stop, handle)
    }

    #[test]
    fn wasm_maintenance_post_302_blocked_self_listen_freezes_unknown_without_duplicate_post() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let self_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let self_addr = self_listener.local_addr().unwrap();
        let self_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let self_hits_srv = std::sync::Arc::clone(&self_hits);
        let stop_self = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_self_srv = std::sync::Arc::clone(&stop_self);
        self_listener.set_nonblocking(true).unwrap();
        let self_srv = std::thread::spawn(move || {
            while !stop_self_srv.load(Ordering::Acquire) {
                if let Ok((mut s, _)) = self_listener.accept() {
                    self_hits_srv.fetch_add(1, Ordering::SeqCst);
                    let _ = std::io::Write::write_all(
                        &mut s,
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok",
                    );
                } else {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        });

        let (site_addr, post_hits, stop_site, site_srv) =
            spawn_302_post_server(format!("http://{self_addr}/admin"));
        let store = std::sync::Arc::new(api::Store::open(dir.path().join("data")).unwrap());
        let dl = std::sync::Arc::new(downloader::MemoryDownloader::new(dir.path().join("dl")));
        let fetcher = std::sync::Arc::new(super::OfflineFetcherForTest);
        let policy = net_guard::TargetPolicy::production().with_test_loopback_socket(site_addr);
        let state = api::ApiState::new_arc(
            store,
            TOKEN.into(),
            indexer::RegistrySnapshot::builtin().unwrap(),
            fetcher,
            dl,
        )
        .unwrap()
        .with_self_listen(self_addr)
        .with_plugin_http_policy_override(policy);

        let site_id = SiteId::new();
        state
            .store()
            .insert_site(&Site {
                id: site_id,
                name: "WasmMaint302Self".into(),
                url: format!("http://{site_addr}"),
                profile_id: "demo".into(),
                cookie: Some("uid=1".into()),
                api_key: None,
                rss_url: None,
                proxy: None,
                rate_limit_per_minute: None,
                cdp_url: None,
                downloader_id: None,
                enabled: true,
                maintenance_via: MaintenanceVia::Http,
                browser_search: false,
                timezone: "UTC".into(),
            })
            .unwrap();
        super::install_maint_plugin(&state, "org.example.maint-302-self", site_id);
        api::plugins::sync_registry_snapshot(&state, true).unwrap();

        let obs = state.store().observe_site(site_id).unwrap().unwrap();
        let provider_id = "plugin:org.example.maint-302-self/maint";
        let err1 = api::site_maintenance::execute_receipt_maintenance(
            &state,
            &obs,
            indexer::MaintenanceAction::CheckIn,
            Some(provider_id),
            1_795_276_800,
            "http-checkin",
        )
        .err()
        .expect("POST -> 302 -> self_listen must not succeed");
        assert!(
            matches!(err1, api::site_maintenance::MaintenanceError::Unknown(_)),
            "expected MaintenanceError::Unknown on POST -> 302 -> self_listen, got {err1:?}"
        );
        assert_eq!(self_hits.load(Ordering::SeqCst), 0);
        assert_eq!(post_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            super::latest_checkin_receipt_from_state(&state, site_id).state,
            SiteMaintenanceState::Unknown
        );

        let err2 = api::site_maintenance::execute_receipt_maintenance(
            &state,
            &obs,
            indexer::MaintenanceAction::CheckIn,
            Some(provider_id),
            1_795_276_805,
            "http-checkin",
        )
        .err()
        .expect("retry in same window must be blocked");
        assert!(
            matches!(
                err2,
                api::site_maintenance::MaintenanceError::BlockedUnknown(_)
            ),
            "expected BlockedUnknown on retry, got {err2:?}"
        );
        assert_eq!(post_hits.load(Ordering::SeqCst), 1);

        stop_site.store(true, Ordering::Release);
        stop_self.store(true, Ordering::Release);
        site_srv.join().unwrap();
        self_srv.join().unwrap();
    }

    #[tokio::test]
    async fn plugin_status_reports_credential_epoch_and_indexer_availability() {
        let env = HttpEnv::new().await;
        env.enable_dev_mode().await;
        let pid = "org.example.statyaml";
        let yaml = "id: statdemo\nframework: nexusphp\nrender: false\nsearch:\n  path: /torrents.php\n  query_param: search\nlist:\n  item: tr.torrent\nfields:\n  title:\n    selector: a.name\n  enclosure:\n    selector: a.download\n    attr: href\n  detail:\n    selector: a.name\n    attr: href\n  size:\n    selector: td.size\n  seeders:\n    selector: td.seeders\n  leechers:\n    selector: td.leechers\n  snatched:\n    selector: td.snatched\n  upload_time:\n    selector: td.time\n  category:\n    selector: td.cat\n  free:\n    selector: img.free\n  hr:\n    selector: img.hr\n";
        let manifest = format!(
            "manifest_version = 1\nid = \"{pid}\"\nname = \"Status YAML\"\nversion = \"1.0.0\"\napi = \"1.0.0\"\nlicense = \"MIT\"\nauthors = [\"Test\"]\ndescription = \"YAML\"\nconfig_schema = \"config.schema.json\"\nstate_schema = 1\nsites = [\"sites/statdemo.yaml\"]\n"
        );
        let schema = r#"{"type":"object","additionalProperties":false,"properties":{}}"#;
        let pkg = super::plugin_http_support::pkg::build_stored_zip(&[
            ("plugin.toml", manifest.as_bytes()),
            ("config.schema.json", schema.as_bytes()),
            ("sites/statdemo.yaml", yaml.as_bytes()),
        ]);
        let installed = env.install_pkg(&pkg, json!([])).await;
        env.enable_plugin(pid, installed["revision"].as_i64().unwrap(), "en-stat")
            .await;

        let (st_c, _, b_c) = env
            .send(req_json(
                "POST",
                "/api/v1/sites",
                Some(TOKEN),
                &[],
                Some(json!({
                    "name": "StatusSite",
                    "url": "https://status.example/",
                    "profile_id": format!("plugin:{pid}/statdemo"),
                    "cookie": "uid=1; pass=v1",
                    "enabled": true,
                })),
            ))
            .await;
        let site_id = assert_ok(st_c, &b_c, StatusCode::CREATED)["id"]
            .as_str()
            .unwrap()
            .to_string();

        let (st1, _, b1) = env
            .send(req_json(
                "GET",
                &format!("/api/v1/sites/{site_id}/plugin-status"),
                Some(TOKEN),
                &[],
                None,
            ))
            .await;
        let s1 = assert_ok(st1, &b1, StatusCode::OK);
        let epoch1 = s1["credential_epoch"]
            .as_str()
            .expect("credential_epoch must be present")
            .to_string();
        assert_eq!(s1["available"], true);
        assert_eq!(s1["indexer_provider"]["availability"], "enabled");

        let (st_p, _, _) = env
            .send(req_json(
                "PATCH",
                &format!("/api/v1/sites/{site_id}"),
                Some(TOKEN),
                &[],
                Some(json!({ "cookie": "uid=1; pass=v2" })),
            ))
            .await;
        assert_eq!(st_p, StatusCode::OK);

        let (_, _, b_g) = env
            .send(req_json(
                "GET",
                &format!("/api/v1/plugins/{pid}"),
                Some(TOKEN),
                &[],
                None,
            ))
            .await;
        let prev = b_g["data"]["revision"].as_i64().unwrap();
        env.disable_plugin(pid, prev, "dis-stat").await;

        let (st2, _, b2) = env
            .send(req_json(
                "GET",
                &format!("/api/v1/sites/{site_id}/plugin-status"),
                Some(TOKEN),
                &[],
                None,
            ))
            .await;
        let s2 = assert_ok(st2, &b2, StatusCode::OK);
        let epoch2 = s2["credential_epoch"].as_str().unwrap();
        assert_ne!(epoch1, epoch2);
        assert_eq!(s2["available"], false);
        assert_eq!(s2["indexer_provider"]["availability"], "disabled");
    }

    #[tokio::test]
    async fn reconcile_matches_exact_action_waits_for_unknown_receipt_and_converges_on_drain() {
        let env = HttpEnv::new().await;
        let (addr, _hits, _srv) = spawn_raw_stub(vec![StubBehavior::DropImmediately]);
        let site_id = insert_nexus_site(&env, &format!("http://{addr}/")).await;
        let plugin = enable_guest_maint_plugin_for_sites(&env, &[site_id]);
        let now = api::job_loop::unix_now();

        // Seed an earlier Completed `verify-session` receipt in the same UTC day window.
        let day_start = now - now.rem_euclid(86_400);
        let obs = env.state.store().observe_site(site_id).unwrap().unwrap();
        let claim = env
            .state
            .store()
            .claim_site_maintenance_receipt(&store::ClaimSiteMaintenanceReceipt {
                site_id,
                action: store::SiteMaintenanceAction::VerifySession,
                window_key: format!("verify-{day_start}"),
                timezone: "UTC".into(),
                window_start_utc: day_start,
                window_end_utc: day_start + 86_400,
                now_utc: now,
                plugin_id: plugin.plugin_id.clone(),
                provider_id: "builtin".into(),
                generation: plugin.generation,
                credential_epoch: obs.credential_epoch().storage_key().to_string(),
            })
            .unwrap();
        let store::SiteMaintenanceClaimResult::Claimed(verify_receipt) = claim else {
            panic!("expected claimed verify-session receipt");
        };
        env.state
            .store()
            .finalize_site_maintenance_receipt(&store::FinalizeSiteMaintenanceReceipt {
                receipt_id: verify_receipt.receipt_id,
                expected_revision: verify_receipt.revision,
                state: SiteMaintenanceState::Completed,
                outcome: Some("ok".into()),
                evidence: None,
                now_utc: now,
            })
            .unwrap();

        // Submit a CheckIn command that hits EOF -> Unknown op + Unknown check-in receipt.
        let op_id = submit_guest_site_maintenance(
            &env,
            &plugin,
            site_id,
            MaintenanceAction::CheckIn,
            "reconcile-exact-action-1",
        );
        tick_jobs(&env, now).await;
        let store = env.state.store();
        let op_state = || {
            store
                .plugin_command_status(op_id)
                .unwrap()
                .unwrap()
                .operation
                .state
        };
        assert_eq!(op_state(), PluginOperationState::Unknown);
        assert_eq!(
            latest_checkin_receipt(&env, site_id).state,
            SiteMaintenanceState::Unknown
        );

        // (a) & (b): verify-session Completed receipt must NOT falsely reconcile CheckIn to Succeeded,
        // and non-draining Unknown check-in receipt must keep op Unknown awaiting admin resolution.
        let rec =
            api::plugins::reconcile_operation(&env.state, PluginOperationId::from_uuid(op_id))
                .unwrap();
        assert!(
            rec.is_none(),
            "non-draining Unknown check-in receipt must remain pending reconcile: {rec:?}"
        );
        assert_eq!(op_state(), PluginOperationState::Unknown);

        // (c): while draining, reconcile converges the Unknown op to Failed so drain completes.
        let cur = store.get_plugin(&plugin.plugin_id).unwrap().unwrap();
        store
            .begin_plugin_lifecycle(&cur.plugin_id, cur.revision, uuid::Uuid::new_v4(), false)
            .unwrap();
        api::plugins::reconcile_pending(&env.state, now).unwrap();
        assert_eq!(op_state(), PluginOperationState::Failed);
        let drained = store.get_plugin(&plugin.plugin_id).unwrap().unwrap();
        assert_eq!(drained.lifecycle, store::plugins::PluginLifecycle::Disabled);
    }
}
#[path = "plugin_http_support/mod.rs"]
mod plugin_http_support;
mod status_redirects {
    use std::io::{Read as _, Write as _};
    use std::net::{SocketAddr, TcpListener};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use axum::http::StatusCode;
    use domain::SiteId;
    use plugin_api::{ErrorCode, ErrorDetail, GuestRole, HttpRequest, HttpTarget, SiteTarget};
    use plugin_host::Invocation;
    use serde_json::json;
    use store::SiteMaintenanceState;
    use store::plugins::{
        PluginGrant, PluginGrantScope, PluginLifecycleObservation, PluginRecord,
        PluginVersionMetadata,
    };

    use super::plugin_http_support::{HttpEnv, TOKEN, assert_ok, req_json};
    use super::{insert_nexus_site, latest_checkin_receipt};

    fn spawn_sequence_server(
        responses: Vec<(u16, &'static str, &'static str)>,
    ) -> (SocketAddr, Arc<AtomicUsize>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let handle = std::thread::spawn(move || {
            for (status, reason, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        (addr, hits, handle)
    }

    #[tokio::test]
    async fn check_in_hop0_post_500_freezes_receipt_unknown_and_blocks_duplicate_post() {
        let env = HttpEnv::new().await;
        let (addr, hits, _srv) =
            spawn_sequence_server(vec![(500, "Internal Server Error", "oops")]);
        let site_id = insert_nexus_site(&env, &format!("http://{addr}/")).await;

        let (st1, _, _) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/sites/{site_id}/check-in"),
                Some(TOKEN),
                &[],
                Some(json!({})),
            ))
            .await;
        assert_eq!(st1, StatusCode::BAD_REQUEST);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            latest_checkin_receipt(&env, site_id).state,
            SiteMaintenanceState::Unknown
        );

        let (st2, _, _) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/sites/{site_id}/check-in"),
                Some(TOKEN),
                &[],
                Some(json!({})),
            ))
            .await;
        assert_eq!(st2, StatusCode::BAD_REQUEST);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn check_in_hop0_post_403_cf_challenge_records_challenge_and_allows_retry_while_plain_503_freezes_unknown()
     {
        let env = HttpEnv::new().await;
        let (addr, hits, srv) = spawn_sequence_server(vec![
            (
                403,
                "Forbidden",
                r#"<div id="cf-challenge-running">Checking your browser</div>"#,
            ),
            (
                200,
                "OK",
                r#"<html><body><p>签到成功</p><a href="logout.php">Logout</a></body></html>"#,
            ),
        ]);
        let site_id = insert_nexus_site(&env, &format!("http://{addr}/")).await;

        let (st1, _, _) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/sites/{site_id}/check-in"),
                Some(TOKEN),
                &[],
                Some(json!({})),
            ))
            .await;
        assert_eq!(st1, StatusCode::BAD_REQUEST);
        let r1 = latest_checkin_receipt(&env, site_id);
        assert_eq!(r1.state, SiteMaintenanceState::Failed);
        assert_eq!(r1.outcome.as_deref(), Some("challenge"));

        let (st2, _, body2) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/sites/{site_id}/check-in"),
                Some(TOKEN),
                &[],
                Some(json!({})),
            ))
            .await;
        assert_ok(st2, &body2, StatusCode::OK);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(
            latest_checkin_receipt(&env, site_id).state,
            SiteMaintenanceState::Completed
        );
        srv.join().unwrap();

        let (addr_503, hits_503, _srv_503) = spawn_sequence_server(vec![(
            503,
            "Service Unavailable",
            "Maintenance in progress",
        )]);
        let site_503 = insert_nexus_site(&env, &format!("http://{addr_503}/")).await;
        let (st3, _, _) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/sites/{site_503}/check-in"),
                Some(TOKEN),
                &[],
                Some(json!({})),
            ))
            .await;
        assert_eq!(st3, StatusCode::BAD_REQUEST);
        assert_eq!(
            latest_checkin_receipt(&env, site_503).state,
            SiteMaintenanceState::Unknown
        );
        let (st4, _, _) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/sites/{site_503}/check-in"),
                Some(TOKEN),
                &[],
                Some(json!({})),
            ))
            .await;
        assert_eq!(st4, StatusCode::BAD_REQUEST);
        assert_eq!(hits_503.load(Ordering::SeqCst), 1);
    }

    fn spawn_stop_server(
        handler: impl Fn(&mut std::net::TcpStream) + Send + 'static,
    ) -> (SocketAddr, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        listener.set_nonblocking(true).unwrap();
        let handle = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::Acquire) {
                if let Ok((mut s, _)) = listener.accept() {
                    handler(&mut s);
                } else {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        });
        (addr, stop, handle)
    }

    fn enable_global_http_maint_plugin(state: &api::ApiState, id: &str) -> PluginRecord {
        let rel = format!("plugins/pkg/{id}/v1/maint.wasm");
        let path = state.store().data_dir().join(&rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, super::MAINTENANCE_WASM).unwrap();
        let meta = PluginVersionMetadata {
            plugin_id: id.into(),
            package_hash: format!("{id}-h1"),
            version: "1.0.0".into(),
            manifest_json: "{}".into(),
            config_schema_json: "{}".into(),
            state_schema: "1".into(),
            artifact_path: rel,
            package_source: "development".into(),
            ui_metadata_ref: None,
            credential_bound: true,
        };
        let p = state.store().register_plugin_version(&meta, 0).unwrap();
        let grants: Vec<_> = [
            "http",
            "http:site-auth",
            "read:sites",
            "maintenance:provide",
        ]
        .into_iter()
        .map(|cap| PluginGrant {
            capability: cap.into(),
            scope: PluginGrantScope::Global,
            sensitive: cap == "http:site-auth",
        })
        .collect();
        let p = state
            .store()
            .replace_plugin_grants(&p.plugin_id, &p.package_hash, p.revision, &grants)
            .unwrap();
        let snap = state
            .store()
            .begin_plugin_lifecycle(&p.plugin_id, p.revision, uuid::Uuid::new_v4(), true)
            .unwrap();
        state
            .store()
            .finalize_plugin_lifecycle(&PluginLifecycleObservation {
                plugin_id: snap.plugin_id,
                revision: snap.revision,
                generation: snap.generation,
                operation_id: snap.active_operation_id.unwrap(),
                workers_exited: true,
                unknown_effects_reconciled: true,
                validation_succeeded: true,
            })
            .unwrap()
    }

    fn insert_http_test_site(state: &api::ApiState, id: SiteId, url: String) {
        state
            .store()
            .insert_site(&domain::Site {
                id,
                name: format!("Site-{id}"),
                url,
                profile_id: "demo".into(),
                cookie: Some("uid=1".into()),
                api_key: None,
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
    }

    #[test]
    fn store_host_ports_post_302_self_listen_returns_unknown_outcome_while_hop0_returns_permission_denied()
     {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let self_hits = Arc::new(AtomicUsize::new(0));
        let self_hits_srv = Arc::clone(&self_hits);
        let (self_addr, stop_self, self_srv) = spawn_stop_server(move |s| {
            self_hits_srv.fetch_add(1, Ordering::SeqCst);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        });
        let (site_addr, stop_site, site_srv) = spawn_stop_server(move |s| {
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{self_addr}/admin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = s.write_all(resp.as_bytes());
            let _ = s.flush();
        });

        let store = Arc::new(api::Store::open(dir.path().join("data")).unwrap());
        let dl = Arc::new(downloader::MemoryDownloader::new(dir.path().join("dl")));
        let fetcher = Arc::new(super::OfflineFetcherForTest);
        let policy = net_guard::TargetPolicy::production().with_test_loopback_socket(site_addr);
        let state = api::ApiState::new_arc(
            store,
            TOKEN.into(),
            indexer::RegistrySnapshot::builtin().unwrap(),
            fetcher,
            dl,
        )
        .unwrap()
        .with_self_listen(self_addr)
        .with_plugin_http_policy_override(policy);

        let (site_ok, site_self) = (SiteId::new(), SiteId::new());
        insert_http_test_site(&state, site_ok, format!("http://{site_addr}"));
        insert_http_test_site(&state, site_self, format!("http://{self_addr}"));
        let enabled = enable_global_http_maint_plugin(&state, "org.example.http-ports-302");

        let ports = state.plugins().host_ports();
        let mut inv_302 = Invocation::new(enabled.plugin_id.clone(), Duration::from_secs(5));
        inv_302.generation = u64::try_from(enabled.generation).unwrap();
        inv_302.role = GuestRole::Maintenance;
        inv_302.site_id = Some(site_ok.to_string());
        let _g1 = ports.begin_invocation(&inv_302).unwrap();
        let req_302 = HttpRequest {
            method: "POST".into(),
            target: HttpTarget::SiteRelative(SiteTarget {
                path: "/attendance.php".into(),
                query: vec![],
                auth_slot: None,
            }),
            headers: vec![],
            body: Some(b"ok=1".to_vec()),
            max_bytes: 4096,
        };
        let err_302 = ports.http_fetch(&inv_302, req_302.clone()).unwrap_err();
        assert_eq!(err_302.code, ErrorCode::UnknownOutcome);
        assert_eq!(err_302.detail, Some(ErrorDetail::BlockedAddress));

        let err_many = ports
            .http_fetch_many(&inv_302, vec![req_302])
            .into_iter()
            .next()
            .unwrap()
            .unwrap_err();
        assert_eq!(err_many.code, ErrorCode::UnknownOutcome);
        assert_eq!(err_many.detail, Some(ErrorDetail::BlockedAddress));

        let mut inv_hop0 = Invocation::new(enabled.plugin_id, Duration::from_secs(5));
        inv_hop0.generation = u64::try_from(enabled.generation).unwrap();
        inv_hop0.role = GuestRole::Maintenance;
        inv_hop0.site_id = Some(site_self.to_string());
        let _g2 = ports.begin_invocation(&inv_hop0).unwrap();
        let err_hop0 = ports
            .http_fetch(
                &inv_hop0,
                HttpRequest {
                    method: "POST".into(),
                    target: HttpTarget::SiteRelative(SiteTarget {
                        path: "/attendance.php".into(),
                        query: vec![],
                        auth_slot: None,
                    }),
                    headers: vec![],
                    body: Some(b"ok=1".to_vec()),
                    max_bytes: 4096,
                },
            )
            .unwrap_err();
        assert_eq!(err_hop0.code, ErrorCode::PermissionDenied);
        assert_eq!(err_hop0.detail, Some(ErrorDetail::BlockedAddress));
        assert_eq!(self_hits.load(Ordering::SeqCst), 0);

        stop_site.store(true, Ordering::Release);
        stop_self.store(true, Ordering::Release);
        site_srv.join().unwrap();
        self_srv.join().unwrap();
    }
}

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use domain::{MaintenanceVia, Site, SiteId};
use net_guard::TargetPolicy;
use plugin_api::{EndpointRequest, Header};
use plugin_http_support::{HttpEnv, TOKEN, assert_ok, req_json};
use serde_json::json;
use store::plugins::*;
use store::{SiteMaintenanceAction, SiteMaintenanceReceiptFilter, SiteMaintenanceState};

const MAINTENANCE_WASM: &[u8] =
    include_bytes!("../../plugin-host/tests/fixtures/maintenance_fixture.wasm");
const ENDPOINT_WASM: &[u8] =
    include_bytes!("../../plugin-host/tests/fixtures/endpoint_fixture.wasm");

enum StubBehavior {
    DropImmediately,
    PartialBody,
    ChallengeHtml,
    AuthExpiredHtml,
    SuccessHtml,
}

fn spawn_raw_stub(
    behaviors: Vec<StubBehavior>,
) -> (SocketAddr, Arc<AtomicUsize>, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = hits.clone();
    let handle = std::thread::spawn(move || {
        for behavior in behaviors {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            hits_srv.fetch_add(1, Ordering::SeqCst);
            match behavior {
                StubBehavior::DropImmediately => {
                    drop(stream);
                }
                StubBehavior::PartialBody => {
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\nhi");
                    let _ = stream.flush();
                    drop(stream);
                }
                StubBehavior::ChallengeHtml => {
                    let b = "<div id=\"cf-challenge-running\">Checking your browser</div>";
                    let r = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                        b.len()
                    );
                    let _ = stream.write_all(r.as_bytes());
                }
                StubBehavior::AuthExpiredHtml => {
                    let b = "<html><body><div>未登录</div></body></html>";
                    let r = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                        b.len()
                    );
                    let _ = stream.write_all(r.as_bytes());
                }
                StubBehavior::SuccessHtml => {
                    let b = "<html><body><p>签到成功</p><a href=\"logout.php\">Logout</a></body></html>";
                    let r = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                        b.len()
                    );
                    let _ = stream.write_all(r.as_bytes());
                }
            }
        }
    });
    (addr, hits, handle)
}

async fn insert_nexus_site(env: &HttpEnv, url: &str) -> SiteId {
    let (st, _, body) = env
        .send(req_json(
            "POST",
            "/api/v1/sites",
            Some(TOKEN),
            &[],
            Some(json!({
                "name": "EofTestSite",
                "url": url,
                "profile_id": "pterclub",
                "cookie": "uid=1; pass=init",
                "maintenance_via": "http",
                "timezone": "UTC",
                "enabled": true,
            })),
        ))
        .await;
    let created = assert_ok(st, &body, StatusCode::CREATED);
    created["id"].as_str().unwrap().parse().unwrap()
}

fn latest_checkin_receipt_from_state(
    state: &api::ApiState,
    site_id: SiteId,
) -> store::SiteMaintenanceReceipt {
    let page = state
        .store()
        .list_site_maintenance_receipts(
            &SiteMaintenanceReceiptFilter {
                site_id: Some(site_id),
                action: Some(SiteMaintenanceAction::CheckIn),
                state: None,
            },
            None,
            Some(10),
        )
        .unwrap();
    page.items.into_iter().next().expect("receipt")
}

fn latest_checkin_receipt(env: &HttpEnv, site_id: SiteId) -> store::SiteMaintenanceReceipt {
    latest_checkin_receipt_from_state(&env.state, site_id)
}

#[tokio::test]
async fn check_in_post_write_eof_and_partial_body_freeze_receipt_as_unknown() {
    for behavior in [StubBehavior::DropImmediately, StubBehavior::PartialBody] {
        let env = HttpEnv::new().await;
        let (addr, hits, _srv) = spawn_raw_stub(vec![behavior]);
        let site_id = insert_nexus_site(&env, &format!("http://{addr}/")).await;

        let (st1, _, _) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/sites/{site_id}/check-in"),
                Some(TOKEN),
                &[],
                Some(json!({})),
            ))
            .await;
        assert_eq!(st1, StatusCode::BAD_REQUEST);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let r = latest_checkin_receipt(&env, site_id);
        assert_eq!(r.state, SiteMaintenanceState::Unknown);

        // Second check-in in same window must be blocked with 0 extra HTTP requests
        let (st2, _, _) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/sites/{site_id}/check-in"),
                Some(TOKEN),
                &[],
                Some(json!({})),
            ))
            .await;
        assert_eq!(st2, StatusCode::BAD_REQUEST);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn check_in_pre_send_connect_refused_is_failed_and_retryable() {
    let env = HttpEnv::new().await;
    let dead_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);

    let site_id = insert_nexus_site(&env, &format!("http://{dead_addr}/")).await;
    let (st1, _, _) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/sites/{site_id}/check-in"),
            Some(TOKEN),
            &[],
            Some(json!({})),
        ))
        .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);
    assert_eq!(
        latest_checkin_receipt(&env, site_id).state,
        SiteMaintenanceState::Failed
    );

    let (ok_addr, hits, srv) = spawn_raw_stub(vec![StubBehavior::SuccessHtml]);
    let (st_patch, _, _) = env
        .send(req_json(
            "PATCH",
            &format!("/api/v1/sites/{site_id}"),
            Some(TOKEN),
            &[],
            Some(json!({ "url": format!("http://{ok_addr}/") })),
        ))
        .await;
    assert_eq!(st_patch, StatusCode::OK);

    let (st2, _, body2) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/sites/{site_id}/check-in"),
            Some(TOKEN),
            &[],
            Some(json!({})),
        ))
        .await;
    assert_ok(st2, &body2, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        latest_checkin_receipt(&env, site_id).state,
        SiteMaintenanceState::Completed
    );
    srv.join().unwrap();
}

#[tokio::test]
async fn reject_challenge_records_challenge_outcome_vs_auth_expired() {
    let env = HttpEnv::new().await;
    let (addr, hits, srv) = spawn_raw_stub(vec![
        StubBehavior::ChallengeHtml,
        StubBehavior::AuthExpiredHtml,
    ]);
    let site_id = insert_nexus_site(&env, &format!("http://{addr}/")).await;

    let (st1, _, _) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/sites/{site_id}/check-in"),
            Some(TOKEN),
            &[],
            Some(json!({})),
        ))
        .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);
    let r1 = latest_checkin_receipt(&env, site_id);
    assert_eq!(r1.state, SiteMaintenanceState::Failed);
    assert_eq!(r1.outcome.as_deref(), Some("challenge"));

    let (st2, _, _) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/sites/{site_id}/check-in"),
            Some(TOKEN),
            &[],
            Some(json!({})),
        ))
        .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);
    let r2 = latest_checkin_receipt(&env, site_id);
    assert_eq!(r2.state, SiteMaintenanceState::Failed);
    assert_eq!(r2.outcome.as_deref(), Some("auth-expired"));
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    srv.join().unwrap();
}

fn install_maint_plugin(state: &api::ApiState, id: &str, site_id: SiteId) -> PluginRecord {
    let rel = format!("plugins/pkg/{id}/v1/maint.wasm");
    let path = state.store().data_dir().join(&rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, MAINTENANCE_WASM).unwrap();
    let manifest = json!({
        "manifest_version": 1, "id": id, "name": "Maint EOF", "version": "1.0.0",
        "api": "1.0.0", "license": "MIT", "authors": ["Test"], "description": "EOF",
        "config_schema": "config.schema.json", "state_schema": 1,
        "credential_binding": "invocation-site",
        "components": [{
            "id": "maint", "entry": "maint.wasm",
            "world": "crawler:plugin/maintenance-plugin@1.0.0",
            "permissions": ["http", "http:site-auth", "read:sites", "maintenance:provide"],
            "maintenance": [{"id": "maint", "actions": ["verify-session", "check-in"]}]
        }]
    });
    let meta = PluginVersionMetadata {
        plugin_id: id.into(),
        package_hash: format!("{id}-h1"),
        version: "1.0.0".into(),
        manifest_json: serde_json::to_string(&manifest).unwrap(),
        config_schema_json: "{}".into(),
        state_schema: "1".into(),
        artifact_path: rel,
        package_source: "development".into(),
        ui_metadata_ref: None,
        credential_bound: true,
    };
    let p = state.store().register_plugin_version(&meta, 0).unwrap();
    let grants: Vec<_> = [
        "http",
        "http:site-auth",
        "read:sites",
        "maintenance:provide",
    ]
    .into_iter()
    .map(|cap| PluginGrant {
        capability: cap.into(),
        scope: PluginGrantScope::Site(site_id),
        sensitive: cap == "http:site-auth",
    })
    .collect();
    let p = state
        .store()
        .replace_plugin_grants(&p.plugin_id, &p.package_hash, p.revision, &grants)
        .unwrap();
    let snap = state
        .store()
        .begin_plugin_lifecycle(&p.plugin_id, p.revision, uuid::Uuid::new_v4(), true)
        .unwrap();
    state
        .store()
        .finalize_plugin_lifecycle(&PluginLifecycleObservation {
            plugin_id: snap.plugin_id,
            revision: snap.revision,
            generation: snap.generation,
            operation_id: snap.active_operation_id.unwrap(),
            workers_exited: true,
            unknown_effects_reconciled: true,
            validation_succeeded: true,
        })
        .unwrap()
}

#[derive(Default)]
struct OfflineFetcherForTest;
impl indexer::Fetcher for OfflineFetcherForTest {
    fn fetch(&self, _: &indexer::FetchRequest) -> Result<String, indexer::IndexerError> {
        Err(indexer::IndexerError::Fetch("offline".into()))
    }
}

#[test]
fn wasm_maintenance_post_write_eof_freezes_receipt_as_unknown() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (addr, hits, _srv) = spawn_raw_stub(vec![StubBehavior::DropImmediately]);
    let store = Arc::new(api::Store::open(dir.path().join("data")).unwrap());
    let dl = Arc::new(downloader::MemoryDownloader::new(dir.path().join("dl")));
    let fetcher = Arc::new(OfflineFetcherForTest);
    let policy = TargetPolicy::production().with_test_loopback_socket(addr);
    let state = api::ApiState::new_arc(
        store,
        TOKEN.into(),
        indexer::RegistrySnapshot::builtin().unwrap(),
        fetcher,
        dl,
    )
    .unwrap()
    .with_plugin_http_policy_override(policy);

    let site_id = SiteId::new();
    let site = Site {
        id: site_id,
        name: "WasmMaintEof".into(),
        url: format!("http://{addr}"),
        profile_id: "demo".into(),
        cookie: Some("uid=1".into()),
        api_key: None,
        rss_url: None,
        proxy: None,
        rate_limit_per_minute: None,
        cdp_url: None,
        downloader_id: None,
        enabled: true,
        maintenance_via: MaintenanceVia::Http,
        browser_search: false,
        timezone: "UTC".into(),
    };
    state.store().insert_site(&site).unwrap();
    install_maint_plugin(&state, "org.example.maint-eof", site_id);
    api::plugins::sync_registry_snapshot(&state, true).unwrap();

    let obs = state.store().observe_site(site_id).unwrap().unwrap();
    let provider_id = "plugin:org.example.maint-eof/maint";
    let Err(err1) = api::site_maintenance::execute_receipt_maintenance(
        &state,
        &obs,
        indexer::MaintenanceAction::CheckIn,
        Some(provider_id),
        1_795_276_800,
        "http-checkin",
    ) else {
        panic!("expected Err for post-write EOF");
    };
    assert!(matches!(
        err1,
        api::site_maintenance::MaintenanceError::Unknown(_)
    ));
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    let Err(err2) = api::site_maintenance::execute_receipt_maintenance(
        &state,
        &obs,
        indexer::MaintenanceAction::CheckIn,
        Some(provider_id),
        1_795_276_805,
        "http-checkin",
    ) else {
        panic!("expected BlockedUnknown");
    };
    assert!(matches!(
        err2,
        api::site_maintenance::MaintenanceError::BlockedUnknown(_)
    ));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

struct LoopbackGetFetcher;
impl indexer::Fetcher for LoopbackGetFetcher {
    fn fetch(&self, request: &indexer::FetchRequest) -> Result<String, indexer::IndexerError> {
        let parsed = url::Url::parse(&request.url)
            .map_err(|e| indexer::IndexerError::Fetch(e.to_string()))?;
        let host = parsed.host_str().unwrap_or("127.0.0.1");
        let port = parsed.port_or_known_default().unwrap_or(80);
        let path = parsed.path();
        let mut stream = std::net::TcpStream::connect((host, port))
            .map_err(|e| indexer::IndexerError::Fetch(e.to_string()))?;
        let req =
            format!("GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n");
        stream
            .write_all(req.as_bytes())
            .map_err(|e| indexer::IndexerError::Fetch(e.to_string()))?;
        let mut buf = String::new();
        stream
            .read_to_string(&mut buf)
            .map_err(|e| indexer::IndexerError::Fetch(e.to_string()))?;
        Ok(buf
            .split_once("\r\n\r\n")
            .map_or(buf.as_str(), |(_, b)| b)
            .to_string())
    }
}

async fn live_http_env_for_eof() -> HttpEnv {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(api::Store::open(dir.path().join("data")).unwrap());
    let dl = Arc::new(downloader::MemoryDownloader::new(dir.path().join("stage")));
    let state = api::ApiState::new_arc_with_admin_password(
        store,
        TOKEN.into(),
        Some(plugin_http_support::ADMIN_PASS.into()),
        indexer::RegistrySnapshot::builtin().unwrap(),
        Arc::new(LoopbackGetFetcher),
        dl,
    )
    .unwrap();
    let jobs = state.jobs();
    let queue = jobs.acquire().unwrap();
    for def in queue.list_defs().unwrap() {
        if !def.kind.is_plugin() {
            let _ = queue.set_def_enabled_by_id(def.id, false);
        }
    }
    drop(queue);
    HttpEnv {
        _dir: dir,
        app: api::router(state.clone()),
        state,
        member_token: String::new(),
    }
}

fn enable_ep_for_site(env: &HttpEnv, site_id: SiteId) -> PluginRecord {
    let rel = "plugins/pkg/org.example.ep-maint/v1/ep.wasm";
    let path = env.state.store().data_dir().join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, ENDPOINT_WASM).unwrap();
    let meta = PluginVersionMetadata {
        plugin_id: "org.example.ep-maint".into(),
        package_hash: "ep-maint-h1".into(),
        version: "1.0.0".into(),
        manifest_json: "{}".into(),
        config_schema_json: "{}".into(),
        state_schema: "1".into(),
        artifact_path: rel.into(),
        package_source: "development".into(),
        ui_metadata_ref: None,
        credential_bound: true,
    };
    let p = env.state.store().register_plugin_version(&meta, 0).unwrap();
    let grants = vec![
        PluginGrant {
            capability: "kv".into(),
            scope: PluginGrantScope::Site(site_id),
            sensitive: false,
        },
        PluginGrant {
            capability: "command:site.verify-session".into(),
            scope: PluginGrantScope::Site(site_id),
            sensitive: false,
        },
    ];
    let p = env
        .state
        .store()
        .replace_plugin_grants(&p.plugin_id, &p.package_hash, p.revision, &grants)
        .unwrap();
    let snap = env
        .state
        .store()
        .begin_plugin_lifecycle(&p.plugin_id, p.revision, uuid::Uuid::new_v4(), true)
        .unwrap();
    env.state
        .store()
        .finalize_plugin_lifecycle(&PluginLifecycleObservation {
            plugin_id: snap.plugin_id,
            revision: snap.revision,
            generation: snap.generation,
            operation_id: snap.active_operation_id.unwrap(),
            workers_exited: true,
            unknown_effects_reconciled: true,
            validation_succeeded: true,
        })
        .unwrap()
}

#[tokio::test]
async fn guest_site_maintenance_command_executes_end_to_end_via_jobs_tick() {
    let env = live_http_env_for_eof().await;
    let (_addr, hits, _srv) = spawn_raw_stub(vec![StubBehavior::SuccessHtml]);
    let site_id = insert_nexus_site(&env, &format!("http://{_addr}/")).await;
    let enabled = enable_ep_for_site(&env, site_id);

    let obs = env.state.store().observe_site(site_id).unwrap().unwrap();
    let auth = env
        .state
        .store()
        .issue_plugin_state_authority(&enabled, Some(&obs))
        .unwrap();
    let subject = PluginSubject::User(plugin_http_support::admin_id());
    let resp = env
        .state
        .plugins()
        .invoke_endpoint(
            &env.state,
            &enabled,
            auth,
            subject.clone(),
            PluginCommandCause::root("ep-maint-cmd"),
            EndpointRequest {
                method: "POST".into(),
                path: "/submit".into(),
                query: Vec::<Header>::new(),
                body: b"guest-maint-1".to_vec(),
            },
        )
        .unwrap();
    assert_eq!(resp.status, 202);
    let op_id: uuid::Uuid = std::str::from_utf8(&resp.body).unwrap().parse().unwrap();

    let (st_tick, _, body_tick) = env
        .send(req_json(
            "POST",
            "/api/v1/jobs/tick?now=1795276800",
            Some(TOKEN),
            &[],
            Some(json!({})),
        ))
        .await;
    assert_ok(st_tick, &body_tick, StatusCode::OK);

    let op = env
        .state
        .store()
        .get_plugin_operation(&subject, op_id)
        .unwrap()
        .unwrap();
    assert_eq!(op.state, PluginOperationState::Succeeded);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    let page = env
        .state
        .store()
        .list_site_maintenance_receipts(
            &SiteMaintenanceReceiptFilter {
                site_id: Some(site_id),
                action: Some(SiteMaintenanceAction::VerifySession),
                state: None,
            },
            None,
            Some(10),
        )
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].state, SiteMaintenanceState::Completed);
}

fn env_with_timeout_browser() -> HttpEnv {
    use indexer::{Browser, BrowserConfig, IndexerError, PageSession};

    struct TimeoutPage;
    impl PageSession for TimeoutPage {
        fn goto(&self, _url: &str) -> Result<(), IndexerError> {
            Err(IndexerError::Fetch(
                "CDP timeout: operation deadline exceeded".into(),
            ))
        }
        fn content(&self) -> Result<String, IndexerError> {
            Err(IndexerError::Fetch("unreachable".into()))
        }
    }

    let browser = Browser::with_opener(BrowserConfig::enabled_for_test(), |_| {
        Ok(Arc::new(TimeoutPage) as Arc<dyn PageSession>)
    });
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(api::Store::open(dir.path().join("data")).unwrap());
    let dl = Arc::new(downloader::MemoryDownloader::new(dir.path().join("stage")));
    let state = api::ApiState::new_arc_with_admin_password(
        store,
        TOKEN.into(),
        Some(plugin_http_support::ADMIN_PASS.into()),
        indexer::RegistrySnapshot::builtin().unwrap(),
        Arc::new(LoopbackGetFetcher),
        dl,
    )
    .unwrap()
    .with_browser(Arc::new(browser));
    HttpEnv {
        _dir: dir,
        app: api::router(state.clone()),
        state,
        member_token: String::new(),
    }
}

#[tokio::test]
async fn verify_session_browser_timeout_records_failed_and_http_retry_succeeds() {
    let env = env_with_timeout_browser();
    let (addr, _hits, _srv) = spawn_raw_stub(vec![StubBehavior::SuccessHtml]);
    let (st_c, _, b_c) = env
        .send(req_json(
            "POST",
            "/api/v1/sites",
            Some(TOKEN),
            &[],
            Some(json!({
                "name": "AudiencesVerifyTest",
                "url": format!("http://{addr}/"),
                "profile_id": "pterclub",
                "cookie": "uid=1; pass=init",
                "maintenance_via": "browser",
                "timezone": "UTC",
                "enabled": true,
            })),
        ))
        .await;
    let site_id: SiteId = assert_ok(st_c, &b_c, StatusCode::CREATED)["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let verify_receipts = || {
        env.state
            .store()
            .list_site_maintenance_receipts(
                &SiteMaintenanceReceiptFilter {
                    site_id: Some(site_id),
                    action: Some(SiteMaintenanceAction::VerifySession),
                    state: None,
                },
                None,
                Some(10),
            )
            .unwrap()
            .items
    };

    // 1. Browser VerifySession failure must record Failed (never freezing as Unknown)
    let (st1, _, b1) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/sites/{site_id}/verify"),
            Some(TOKEN),
            &[],
            Some(json!({})),
        ))
        .await;
    assert_eq!(assert_ok(st1, &b1, StatusCode::OK)["ok"], false);
    let r1 = verify_receipts();
    assert_eq!(r1.len(), 1);
    assert_eq!(r1[0].state, SiteMaintenanceState::Failed);

    // 2. Switch to HTTP and retry -> must reclaim cleanly and succeed
    let (st_p, _, _) = env
        .send(req_json(
            "PATCH",
            &format!("/api/v1/sites/{site_id}"),
            Some(TOKEN),
            &[],
            Some(json!({ "maintenance_via": "http" })),
        ))
        .await;
    assert_eq!(st_p, StatusCode::OK);

    let (st2, _, b2) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/sites/{site_id}/verify"),
            Some(TOKEN),
            &[],
            Some(json!({})),
        ))
        .await;
    let v2 = assert_ok(st2, &b2, StatusCode::OK);
    assert_eq!(v2["ok"], true, "expected HTTP retry verify ok=true: {v2}");
    let r2 = verify_receipts();
    assert_eq!(r2.len(), 1);
    assert_eq!(r2[0].state, SiteMaintenanceState::Completed);
}
