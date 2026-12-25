#[path = "builtin_boost/support.rs"]
pub(crate) mod support;

mod attribution_and_trust {
    use std::path::Path;

    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use domain::{
        DownloaderId, Media, MediaId, MediaKind, SiteId, SubscribeId, User, UserId, UserRole,
    };
    use serde_json::json;

    use super::support::plugin_http_support::{
        HttpEnv, TOKEN, assert_err, assert_ok,
        plugins_fixture::{install_cm_boost, install_cm_checkin},
        req_json,
    };
    use super::support::poll_op;
    use super::{
        build_ui_pkg, grant_ui_trust_http, login_admin_cookie, publish_real_library_movie,
        send_raw, sha256_hex,
    };

    #[tokio::test]
    async fn ui_query_media_get_enriches_routing_fields_and_enforces_handle_and_search_ownership() {
        let env = HttpEnv::new().await;
        let site_id = env.insert_site("PT-Ownership");
        let lib_dir = env._dir.path().join("movies_lib");
        std::fs::create_dir_all(&lib_dir).unwrap();
        let movie_path = lib_dir.join("Dune.mkv");
        std::fs::write(&movie_path, b"dune").unwrap();
        let (lib_id, lib_media_id) =
            publish_real_library_movie(env.state.store().as_ref(), &lib_dir, &movie_path);

        let catalog_media_id = MediaId::new();
        env.state
            .store()
            .insert_media(&Media {
                id: catalog_media_id,
                kind: MediaKind::Tv,
                title: "Catalog Show".into(),
                year: Some(2024),
                original_title: None,
                tmdb_id: Some("998877".into()),
                douban_id: None,
                tvdb_id: None,
                bangumi_id: None,
                anilist_id: None,
                aliases: vec![],
            })
            .unwrap();

        let pid_full = "org.example.uifull";
        let pkg_full = build_ui_pkg(
            pid_full,
            "uiFullRemote",
            &[
                "read:sites",
                "read:catalog",
                "read:library",
                "command:indexer.search",
            ],
            false,
        );
        env.install_pkg(
            &pkg_full,
            json!([
                { "capability": "read:sites", "scope": { "Site": site_id.to_string() }, "sensitive": false },
                { "capability": "read:catalog", "scope": "Global", "sensitive": false },
                { "capability": "read:library", "scope": { "Object": { "kind": "library", "id": lib_id } }, "sensitive": false },
                { "capability": "command:indexer.search", "scope": "Global", "sensitive": false }
            ]),
        )
        .await;
        let rev_f = env.get_plugin_rev(pid_full).await;
        env.enable_plugin(pid_full, rev_f, "en-full").await;
        grant_ui_trust_http(&env, pid_full).await;

        let (st_m1, _, b_m1) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/plugins/{pid_full}/ui/query"),
                Some(TOKEN),
                &[],
                Some(json!({ "name": "media.get", "input": { "media_id": lib_media_id } })),
            ))
            .await;
        let m1 = assert_ok(st_m1, &b_m1, StatusCode::OK);
        assert_eq!(m1["tmdb_id"], "438631");
        assert_eq!(m1["douban_id"], "26954859");
        assert_eq!(m1["library_id"], lib_id);
        assert_eq!(m1["revision"], "1");

        let (st_m2, _, b_m2) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/plugins/{pid_full}/ui/query"),
                Some(TOKEN),
                &[],
                Some(json!({ "name": "media.get", "input": { "id": catalog_media_id } })),
            ))
            .await;
        let m2 = assert_ok(st_m2, &b_m2, StatusCode::OK);
        assert_eq!(m2["tmdb_id"], "998877");
        assert!(m2["douban_id"].is_null() && m2["library_id"].is_null());
        assert_eq!(m2["revision"], "1");

        assert_handle_caps_and_search_ownership(&env, pid_full, site_id, &lib_id, lib_media_id)
            .await;
    }

    async fn assert_handle_caps_and_search_ownership(
        env: &HttpEnv,
        pid_full: &str,
        site_id: SiteId,
        lib_id: &str,
        media_id: MediaId,
    ) {
        let pid_sites = "org.example.uisitesonly";
        let pkg_sites = build_ui_pkg(pid_sites, "uiSitesOnlyRemote", &["read:sites"], false);
        env.install_pkg(
            &pkg_sites,
            json!([{ "capability": "read:sites", "scope": { "Site": site_id.to_string() }, "sensitive": false }]),
        )
        .await;
        let rev_s = env.get_plugin_rev(pid_sites).await;
        env.enable_plugin(pid_sites, rev_s, "en-so").await;
        grant_ui_trust_http(env, pid_sites).await;

        let (st_ok, _, _) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/plugins/{pid_sites}/ui/query"),
                Some(TOKEN),
                &[],
                Some(json!({ "name": "handles.resolve", "input": { "kind": "site", "id": site_id } })),
            ))
            .await;
        assert_eq!(st_ok, StatusCode::OK);

        for (kind, id) in [
            ("library", lib_id.to_string()),
            ("media", media_id.to_string()),
            ("subscribe", SubscribeId::new().to_string()),
            ("downloader", DownloaderId::new().to_string()),
            ("owned_download", "task-123".to_string()),
            ("download_task", "op-123".to_string()),
        ] {
            let (st_den, _, b_den) = env
                .send(req_json(
                    "POST",
                    &format!("/api/v1/plugins/{pid_sites}/ui/query"),
                    Some(TOKEN),
                    &[],
                    Some(json!({ "name": "handles.resolve", "input": { "kind": kind, "id": id } })),
                ))
                .await;
            assert_err(
                st_den,
                &b_den,
                StatusCode::FORBIDDEN,
                "plugin.capability_denied",
            );
        }

        let rev_f = env.get_plugin_rev(pid_full).await;
        let (st_srch, _, b_srch) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/plugins/{pid_full}/commands"),
                Some(TOKEN),
                &[
                    ("if-match", &format!("\"{rev_f}\"")),
                    ("idempotency-key", "srch-owner-a"),
                ],
                Some(json!({
                    "kind": "indexer.search",
                    "payload": { "site_id": site_id.to_string(), "keyword": "Dune" }
                })),
            ))
            .await;
        let op_id = assert_ok(st_srch, &b_srch, StatusCode::ACCEPTED)["operation_id"]
            .as_str()
            .unwrap()
            .to_string();
        poll_op(env, &op_id).await;

        let user_b = User {
            id: UserId::new(),
            login: "admin-b".into(),
            enabled: true,
            role: UserRole::Admin,
        };
        env.state
            .store()
            .insert_user_with_password(&user_b, "admin2-pass-123456")
            .unwrap();
        env.state
            .store()
            .set_user_token(user_b.id, "admin-b-slice-e-token")
            .unwrap();

        let (st_b, _, b_b) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/plugins/{pid_full}/ui/query"),
                Some("admin-b-slice-e-token"),
                &[],
                Some(
                    json!({ "name": "indexer.cached", "input": { "search_operation_id": op_id } }),
                ),
            ))
            .await;
        assert_err(st_b, &b_b, StatusCode::FORBIDDEN, "plugin.forbidden");

        let (st_a, _, b_a) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/plugins/{pid_full}/ui/query"),
                Some(TOKEN),
                &[],
                Some(
                    json!({ "name": "indexer.cached", "input": { "search_operation_id": op_id } }),
                ),
            ))
            .await;
        assert_ok(st_a, &b_a, StatusCode::OK);
    }

    #[tokio::test]
    async fn sdk_read_endpoints_enforce_ui_attribution_and_external_assets_verify_sha256() {
        let env = HttpEnv::new().await;
        install_cm_checkin(&env, true, true, false, true).await;
        install_cm_boost(&env, true, false, true).await;
        let site_id = env.insert_site("PT-AttrRead");
        let admin_cookie = login_admin_cookie(&env).await;

        let pid = "org.example.attrread";
        let pkg = build_ui_pkg(pid, "attrReadRemote", &["read:sites"], true);
        let pkg_hash = sha256_hex(&pkg);
        env.install_pkg(
            &pkg,
            json!([{ "capability": "kv", "scope": "Global", "sensitive": false }]),
        )
        .await;
        let rev = env.get_plugin_rev(pid).await;
        let en_op = env.enable_plugin(pid, rev, "en-ar").await;
        let own_op_id = en_op["operation_id"].as_str().unwrap().to_string();
        grant_ui_trust_http(&env, pid).await;

        for uri in [
            format!("/api/v1/plugins/{pid}/tasks"),
            format!("/api/v1/plugins/{pid}/tasks/sync/receipts"),
            format!("/api/v1/plugins/{pid}/browser-availability?site_id={site_id}&purpose=search"),
            format!("/api/v1/plugin-operations/{own_op_id}"),
        ] {
            let (st, _, b) = env
                .send(req_json(
                    "GET",
                    &uri,
                    Some(TOKEN),
                    &[
                        ("x-plugin-package", &pkg_hash),
                        ("x-plugin-generation", "999"),
                    ],
                    None,
                ))
                .await;
            assert_err(st, &b, StatusCode::CONFLICT, "plugin.stale_generation");
        }

        let (st_rc_den, _, b_rc_den) = env
            .send(req_json(
                "GET",
                &format!("/api/v1/plugins/{pid}/tasks/sync/receipts"),
                Some(TOKEN),
                &[
                    ("x-plugin-package", &pkg_hash),
                    ("x-plugin-generation", "1"),
                ],
                None,
            ))
            .await;
        assert_err(
            st_rc_den,
            &b_rc_den,
            StatusCode::FORBIDDEN,
            "plugin.capability_denied",
        );

        for (bpid, tid) in [("cm.checkin", "check-in"), ("cm.boost", "traffic-cycle")] {
            let store = env.state.store();
            let bp = store.get_plugin(bpid).unwrap().unwrap();
            env.disable_plugin(bpid, bp.revision, &format!("dis-{tid}"))
                .await;
            let bp = store.get_plugin(bpid).unwrap().unwrap();
            let mut grants = store.get_plugin_grants(bpid).unwrap();
            grants.push(store::plugins::PluginGrant {
                capability: format!("task:run:{tid}"),
                scope: store::plugins::PluginGrantScope::Global,
                sensitive: false,
            });
            let updated = store
                .replace_plugin_grants(bpid, &bp.package_hash, bp.revision, &grants)
                .unwrap();
            env.enable_plugin(bpid, updated.revision, &format!("en-{tid}"))
                .await;
            let bp = store.get_plugin(bpid).unwrap().unwrap();
            let (st_brc, _, b_brc) = env
                .send(req_json(
                    "GET",
                    &format!("/api/v1/plugins/{bpid}/tasks/{tid}/receipts"),
                    Some(TOKEN),
                    &[
                        ("x-plugin-package", &bp.package_hash),
                        ("x-plugin-generation", &bp.generation.to_string()),
                    ],
                    None,
                ))
                .await;
            assert_eq!(st_brc, StatusCode::OK, "{bpid} receipts failed: {b_brc}");
        }

        assert_get_op_cross_plugin_and_corrupted_asset(
            &env,
            pid,
            &pkg_hash,
            &own_op_id,
            &admin_cookie,
        )
        .await;
    }

    async fn assert_get_op_cross_plugin_and_corrupted_asset(
        env: &HttpEnv,
        pid: &str,
        pkg_hash: &str,
        own_op_id: &str,
        admin_cookie: &str,
    ) {
        let (st_own, _, _) = env
            .send(req_json(
                "GET",
                &format!("/api/v1/plugin-operations/{own_op_id}"),
                Some(TOKEN),
                &[("x-plugin-package", pkg_hash), ("x-plugin-generation", "1")],
                None,
            ))
            .await;
        assert_eq!(st_own, StatusCode::OK);

        let boost_rev = env.get_plugin_rev("cm.boost").await;
        let boost_dis = env
            .disable_plugin("cm.boost", boost_rev, "dis-boost-op")
            .await;
        let foreign_op_id = boost_dis["operation_id"].as_str().unwrap();
        let (st_for, _, _) = env
            .send(req_json(
                "GET",
                &format!("/api/v1/plugin-operations/{foreign_op_id}"),
                Some(TOKEN),
                &[("x-plugin-package", pkg_hash), ("x-plugin-generation", "1")],
                None,
            ))
            .await;
        assert!(matches!(
            st_for,
            StatusCode::FORBIDDEN | StatusCode::CONFLICT
        ));

        let asset_uri =
            format!("/api/v1/plugin-ui-assets/{pid}/{pkg_hash}/ui/assets/remoteEntry.js");
        let get_asset = || {
            Request::builder()
                .method("GET")
                .uri(&asset_uri)
                .header(header::COOKIE, format!("mc_session={admin_cookie}"))
                .body(Body::empty())
                .unwrap()
        };
        let (st_ok, _, _) = send_raw(env, get_asset()).await;
        assert_eq!(st_ok, StatusCode::OK);

        let ver = env
            .state
            .store()
            .get_plugin_version(pid, pkg_hash)
            .unwrap()
            .unwrap();
        let pkg_root = if Path::new(&ver.artifact_path).is_absolute() {
            std::path::PathBuf::from(&ver.artifact_path)
        } else {
            env.state.store().data_dir().join(&ver.artifact_path)
        };
        let entry_file = pkg_root.join("ui/assets/remoteEntry.js");
        let orig_entry = std::fs::read(&entry_file).unwrap();
        std::fs::write(&entry_file, b"export const tampered = true;\n").unwrap();

        let (st_t1, _, b_t1) = send_raw(env, get_asset()).await;
        assert_err(
            st_t1,
            &serde_json::from_slice(&b_t1).unwrap(),
            StatusCode::FORBIDDEN,
            "plugin.ui_asset_corrupted",
        );

        std::fs::write(&entry_file, &orig_entry).unwrap();
        let bad_manifest = serde_json::to_vec(&json!({
            "version": 1,
            "files": [{ "path": "ui/assets/remoteEntry.js", "sha256": sha256_hex(&orig_entry), "size": orig_entry.len(), "content_type": "application/javascript" }],
            "tampered": true
        }))
        .unwrap();
        std::fs::write(pkg_root.join("ui/asset-manifest.json"), bad_manifest).unwrap();

        let (st_t2, _, b_t2) = send_raw(env, get_asset()).await;
        assert_err(
            st_t2,
            &serde_json::from_slice(&b_t2).unwrap(),
            StatusCode::FORBIDDEN,
            "plugin.ui_asset_corrupted",
        );
    }

    #[tokio::test]
    async fn ui_trust_grant_and_revoke_replay_cleanly_and_validate_idempotency() {
        let env = HttpEnv::new().await;
        let pid = "org.example.trustreplay";
        let pkg = build_ui_pkg(pid, "trustReplayRemote", &["read:sites"], false);
        let pkg_hash = sha256_hex(&pkg);
        env.install_pkg(&pkg, json!([])).await;

        let (st_p, _, b_p) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/plugins/{pid}/ui-trust/prepare"),
                Some(TOKEN),
                &[],
                Some(json!({})),
            ))
            .await;
        let prep = assert_ok(st_p, &b_p, StatusCode::OK);
        let reauth = env.reauth("plugin-ui-trust").await;
        let grant_body = json!({
            "preparation_id": prep["preparation_id"],
            "package_hash": pkg_hash,
            "consent_token": prep["consent_token"],
            "reauth_token": reauth,
        });

        let long_key = "k".repeat(300);
        let (st_bad_idem, _, b_bad_idem) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/plugins/{pid}/ui-trust/grant"),
                Some(TOKEN),
                &[("if-match", "\"0\""), ("idempotency-key", &long_key)],
                Some(grant_body.clone()),
            ))
            .await;
        assert_eq!(st_bad_idem, StatusCode::BAD_REQUEST, "got {b_bad_idem}");

        let make_grant_req = || {
            req_json(
                "POST",
                &format!("/api/v1/plugins/{pid}/ui-trust/grant"),
                Some(TOKEN),
                &[("if-match", "\"0\""), ("idempotency-key", "uit-replay-g1")],
                Some(grant_body.clone()),
            )
        };
        let ((st_g1, _, b_g1), (st_g2, _, b_g2)) =
            tokio::join!(env.send(make_grant_req()), env.send(make_grant_req()));
        assert_eq!(assert_ok(st_g1, &b_g1, StatusCode::OK)["revision"], 1);
        assert_eq!(assert_ok(st_g2, &b_g2, StatusCode::OK)["revision"], 1);
        let (st_g3, _, b_g3) = env.send(make_grant_req()).await;
        assert_eq!(assert_ok(st_g3, &b_g3, StatusCode::OK)["revision"], 1);

        let (st_conf, _, b_conf) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/plugins/{pid}/ui-trust/grant"),
                Some(TOKEN),
                &[("if-match", "\"0\""), ("idempotency-key", "uit-replay-g1")],
                Some(json!({ "consent_token": "x", "reauth_token": "y" })),
            ))
            .await;
        assert_err(
            st_conf,
            &b_conf,
            StatusCode::CONFLICT,
            "plugin.idempotency_conflict",
        );

        let make_rev_req = || {
            req_json(
                "POST",
                &format!("/api/v1/plugins/{pid}/ui-trust/revoke"),
                Some(TOKEN),
                &[("if-match", "\"1\""), ("idempotency-key", "uit-replay-r1")],
                Some(json!({ "package_hash": pkg_hash })),
            )
        };
        let ((st_r1, _, b_r1), (st_r2, _, b_r2)) =
            tokio::join!(env.send(make_rev_req()), env.send(make_rev_req()));
        assert_eq!(assert_ok(st_r1, &b_r1, StatusCode::OK)["revision"], 2);
        assert_eq!(assert_ok(st_r2, &b_r2, StatusCode::OK)["revision"], 2);

        let audits = env
            .state
            .store()
            .list_plugin_audit_events(pid, None, None, None, Some(50))
            .unwrap()
            .items;
        assert_eq!(
            audits
                .iter()
                .filter(|a| a.action == "ui_trust.grant")
                .count(),
            1
        );
        assert_eq!(
            audits
                .iter()
                .filter(|a| a.action == "ui_trust.revoke")
                .count(),
            1
        );
    }
}
mod builtins_and_budget {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};

    use api::{ApiState, Store, router};
    use axum::http::StatusCode;
    use domain::{DownloaderId, Site, SiteId, Torrent};
    use indexer::{IndexerError, RegistrySnapshot};
    use serde_json::json;
    use store::SiteMaintenanceReceiptFilter;
    use store::plugins::{PluginGrant, PluginGrantScope};

    use super::replace_plugin_grants;
    use super::support::plugin_http_support::{
        ADMIN_PASS, HttpEnv, TOKEN, assert_err, assert_ok,
        plugins_fixture::{install_cm_boost, install_cm_checkin, save_plugin_config_direct},
        req_json,
    };
    use super::support::{BoostTestDownloader, NoopFetcher, StubTorrentServer, poll_op};

    struct MiniAttendanceServer {
        addr: std::net::SocketAddr,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl MiniAttendanceServer {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_c = stop.clone();
            let handle = std::thread::spawn(move || {
                while !stop_c.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut s, _)) => {
                            let _ = s.set_nonblocking(false);
                            let mut buf = [0u8; 1024];
                            let _ = s.read(&mut buf);
                            let body = "<html><body><p>签到成功</p><a href=\"logout.php\">Logout</a></body></html>";
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = s.write_all(hdr.as_bytes());
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                addr,
                stop,
                handle: Some(handle),
            }
        }

        fn addr(&self) -> std::net::SocketAddr {
            self.addr
        }

        fn url(&self) -> String {
            format!("http://{}/", self.addr)
        }
    }

    impl Drop for MiniAttendanceServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    struct RecordingSearchProvider {
        seen_sites: Arc<StdMutex<Vec<SiteId>>>,
        enclosure_url: String,
        desc: indexer::ProviderDescriptor,
    }

    impl indexer::IndexerProvider for RecordingSearchProvider {
        fn descriptor(&self) -> &indexer::ProviderDescriptor {
            &self.desc
        }

        fn search(
            &self,
            _: &indexer::ProviderCallContext<'_>,
            site: &Site,
            _: &indexer::SearchQuery<'_>,
        ) -> Result<Vec<Torrent>, IndexerError> {
            self.seen_sites.lock().unwrap().push(site.id);
            Ok(vec![Torrent {
                site_id: site.id,
                id: Some("cand-1".into()),
                title: "Cand.8K".into(),
                enclosure: self.enclosure_url.clone(),
                size_bytes: Some(8192),
                seeders: Some(10),
                leechers: Some(1),
                snatched: None,
                upload_time: None,
                poster_url: None,
                free: true,
                hr: Some(false),
                imdb_id: None,
                detail_url: None,
                category: None,
                free_2x: false,
                free_until: None,
            }])
        }

        fn rss(
            &self,
            _: &indexer::ProviderCallContext<'_>,
            _: &Site,
            _: Option<&str>,
        ) -> Result<Vec<Torrent>, IndexerError> {
            Ok(vec![])
        }

        fn resolve_download(
            &self,
            _: &indexer::ProviderCallContext<'_>,
            _: &Site,
            _: &Torrent,
        ) -> Result<Option<indexer::ResolvedDownload>, IndexerError> {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn builtin_checkin_and_boost_enforce_config_site_id_grants_and_budget_cap() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let att_srv = MiniAttendanceServer::start();
        let tor_srv = StubTorrentServer::start_dynamic(8192);
        let dl = Arc::new(BoostTestDownloader::new(dir.path().join("stage")));
        let store = Arc::new(Store::open(dir.path().join("data")).unwrap());
        let seen_sites = Arc::new(StdMutex::new(Vec::new()));
        let state = ApiState::new_arc_with_admin_password(
            store,
            TOKEN.into(),
            Some(ADMIN_PASS.into()),
            RegistrySnapshot::builtin().unwrap(),
            Arc::new(NoopFetcher),
            dl,
        )
        .unwrap()
        .with_plugin_http_policy_override(
            net_guard::TargetPolicy::production()
                .with_test_loopback_socket(att_srv.addr())
                .with_test_loopback_socket(tor_srv.addr()),
        );
        {
            let jobs = state.jobs();
            let queue = jobs.acquire().unwrap();
            for def in queue.list_defs().unwrap() {
                if !def.kind.is_plugin() {
                    let _ = queue.set_def_enabled_by_id(def.id, false);
                }
            }
        }
        let env = HttpEnv {
            _dir: dir,
            app: router(state.clone()),
            state,
            member_token: String::new(),
        };
        install_cm_checkin(&env, false, false, false, false).await;
        install_cm_boost(&env, false, false, false).await;

        let insert_site = |name: &str, profile: &str, url: String, cookie: Option<&str>| {
            let id = SiteId::new();
            env.state
                .store()
                .insert_site(&Site {
                    id,
                    name: name.into(),
                    url,
                    profile_id: profile.into(),
                    cookie: cookie.map(Into::into),
                    api_key: None,
                    rss_url: None,
                    proxy: None,
                    rate_limit_per_minute: Some(60),
                    cdp_url: None,
                    downloader_id: None,
                    enabled: true,
                    maintenance_via: domain::MaintenanceVia::Http,
                    browser_search: false,
                    timezone: "UTC".into(),
                })
                .unwrap();
            id
        };
        let (site_a, site_b) = (
            insert_site("Checkin-A", "hdarea", att_srv.url(), Some("c_secure_uid=1")),
            insert_site("Checkin-B", "hdarea", att_srv.url(), Some("c_secure_uid=1")),
        );
        assert_checkin_config_and_grants(&env, site_a, site_b).await;

        let reg = indexer::RegistryCandidate::from_builtin()
            .unwrap()
            .add_indexer_provider(Arc::new(RecordingSearchProvider {
                seen_sites: seen_sites.clone(),
                enclosure_url: tor_srv.url("big.torrent"),
                desc: indexer::ProviderDescriptor {
                    id: "slice_e_idx".into(),
                    name: "SliceEIdx".into(),
                    kind: "builtin".into(),
                    source: indexer::ProviderSource::Builtin,
                    auth_types: vec![indexer::AuthType::Cookie],
                    capabilities: vec![indexer::ProviderCapability::Search],
                    availability: indexer::ProviderAvailability::Enabled,
                    hidden_from_catalog: false,
                },
            }))
            .unwrap();
        env.state.indexer().publish(reg).unwrap();
        let insert_boost_site =
            |name: &str| insert_site(name, "slice_e_idx", "https://pt.example/".into(), None);
        assert_boost_grants_and_budget_cap(&env, &insert_boost_site, &seen_sites).await;
    }

    async fn configure_checkin_site_a_and_enable_task(env: &HttpEnv, site_a: SiteId) -> i64 {
        let rev = env.get_plugin_rev("cm.checkin").await;
        env.disable_plugin("cm.checkin", rev, "chk-dis-e").await;
        let (_, _, cfg_body) = env
            .send(req_json(
                "GET",
                "/api/v1/plugins/cm.checkin/config",
                Some(TOKEN),
                &[],
                None,
            ))
            .await;
        let cfg = assert_ok(StatusCode::OK, &cfg_body, StatusCode::OK);
        let rev_dis = env.get_plugin_rev("cm.checkin").await;
        let (st_put, _, b_put) = env
            .send(req_json(
                "PUT",
                "/api/v1/plugins/cm.checkin/config",
                Some(TOKEN),
                &[
                    ("if-match", &format!("\"{rev_dis}\"")),
                    ("idempotency-key", "chk-cfg-site-a"),
                ],
                Some(json!({
                    "schema_revision": cfg["schema_revision"],
                    "expected_tasks": cfg["tasks"],
                    "values": { "site_id": site_a.to_string() }
                })),
            ))
            .await;
        assert_ok(st_put, &b_put, StatusCode::OK);
        let rev_en = env.get_plugin_rev("cm.checkin").await;
        env.enable_plugin("cm.checkin", rev_en, "chk-en-e").await;

        replace_plugin_grants(
            env.state.store().as_ref(),
            "cm.checkin",
            &[PluginGrant {
                capability: "command:site.check-in".into(),
                scope: PluginGrantScope::Site(site_a),
                sensitive: false,
            }],
        );

        let (_, _, t_body) = env
            .send(req_json(
                "GET",
                "/api/v1/plugins/cm.checkin/tasks",
                Some(TOKEN),
                &[],
                None,
            ))
            .await;
        let def_rev = t_body["data"][0]["definition_revision"].as_i64().unwrap();
        let (st_up, _, b_up) = env
            .send(req_json(
                "POST",
                "/api/v1/plugins/cm.checkin/tasks/check-in/update",
                Some(TOKEN),
                &[
                    ("if-match", &format!("\"{def_rev}\"")),
                    ("idempotency-key", "chk-up-e"),
                ],
                Some(
                    json!({ "enabled": true, "schedule": { "interval_secs": 3600 }, "config": {} }),
                ),
            ))
            .await;
        assert_ok(st_up, &b_up, StatusCode::ACCEPTED);
        def_rev + 1
    }

    async fn assert_checkin_config_and_grants(env: &HttpEnv, site_a: SiteId, site_b: SiteId) {
        let next_def_rev = configure_checkin_site_a_and_enable_task(env, site_a).await;

        let (st_run, _, b_run) = env
            .send(req_json(
                "POST",
                "/api/v1/plugins/cm.checkin/tasks/check-in/run",
                Some(TOKEN),
                &[
                    ("if-match", &format!("\"{next_def_rev}\"")),
                    ("idempotency-key", "chk-run-a"),
                ],
                Some(json!({ "input": {} })),
            ))
            .await;
        assert_ok(st_run, &b_run, StatusCode::ACCEPTED);
        let (st_run_b, _, b_run_b) = env
            .send(req_json(
                "POST",
                "/api/v1/plugins/cm.checkin/tasks/check-in/run",
                Some(TOKEN),
                &[
                    ("if-match", &format!("\"{next_def_rev}\"")),
                    ("idempotency-key", "chk-run-b"),
                ],
                Some(json!({ "input": { "site_id": site_b.to_string() } })),
            ))
            .await;
        assert_ok(st_run_b, &b_run_b, StatusCode::ACCEPTED);
        for _ in 0..20 {
            let _ = env
                .send(req_json(
                    "POST",
                    "/api/v1/jobs/tick",
                    Some(TOKEN),
                    &[],
                    None,
                ))
                .await;
        }

        let list_rc = |sid: SiteId| {
            env.state
                .store()
                .list_site_maintenance_receipts(
                    &SiteMaintenanceReceiptFilter {
                        site_id: Some(sid),
                        action: None,
                        state: None,
                    },
                    None,
                    Some(10),
                )
                .unwrap()
                .items
        };
        let rev = env.get_plugin_rev("cm.checkin").await;
        let (st_cmd_a, _, b_cmd_a) = env
            .send(req_json(
                "POST",
                "/api/v1/plugins/cm.checkin/commands",
                Some(TOKEN),
                &[
                    ("if-match", &format!("\"{rev}\"")),
                    ("idempotency-key", "chk-cmd-a"),
                ],
                Some(json!({
                    "kind": "site.check-in",
                    "payload": { "site_id": site_a.to_string() }
                })),
            ))
            .await;
        let op_a = assert_ok(st_cmd_a, &b_cmd_a, StatusCode::ACCEPTED);
        let done_a = poll_op(env, op_a["operation_id"].as_str().unwrap()).await;
        assert_eq!(done_a["state"], "succeeded", "done_a={done_a}");
        assert_eq!(
            list_rc(site_a).len(),
            1,
            "granted site_a must succeed check-in"
        );
        assert!(list_rc(site_b).is_empty(), "site_b must NOT be checked in");

        let rev_b = env.get_plugin_rev("cm.checkin").await;
        let (st_cmd_b, _, b_cmd_b) = env
            .send(req_json(
                "POST",
                "/api/v1/plugins/cm.checkin/commands",
                Some(TOKEN),
                &[
                    ("if-match", &format!("\"{rev_b}\"")),
                    ("idempotency-key", "chk-cmd-b"),
                ],
                Some(json!({
                    "kind": "site.check-in",
                    "payload": { "site_id": site_b.to_string() }
                })),
            ))
            .await;
        assert_err(
            st_cmd_b,
            &b_cmd_b,
            StatusCode::FORBIDDEN,
            "plugin.forbidden",
        );
        assert!(
            list_rc(site_b).is_empty(),
            "unauthorized site_b must be blocked"
        );
    }

    fn grant_boost_scoped(store: &Store, idx_a: SiteId, dl_id: DownloaderId) {
        let g = |cap: &str, scope: PluginGrantScope| PluginGrant {
            capability: cap.into(),
            scope,
            sensitive: false,
        };
        replace_plugin_grants(
            store,
            "cm.boost",
            &[
                g("kv", PluginGrantScope::Global),
                g("read:boost", PluginGrantScope::Global),
                g("read:downloads", PluginGrantScope::Global),
                g("command:boost.run", PluginGrantScope::Global),
                g("read:sites", PluginGrantScope::Site(idx_a)),
                g("command:indexer.search", PluginGrantScope::Site(idx_a)),
                g(
                    "command:downloader.add",
                    PluginGrantScope::Object {
                        kind: "downloader".into(),
                        id: dl_id.to_string(),
                    },
                ),
            ],
        );
    }

    async fn assert_boost_grants_and_budget_cap(
        env: &HttpEnv,
        insert_site: &dyn Fn(&str) -> SiteId,
        seen_sites: &Arc<StdMutex<Vec<SiteId>>>,
    ) {
        let (idx_a, idx_b) = (insert_site("Boost-Idx-A"), insert_site("Boost-Idx-B"));
        let dl_id = DownloaderId::new();
        env.state
            .store()
            .insert_downloader(&store::DownloaderRow {
                id: dl_id,
                name: "BoostCapDL".into(),
                kind: "qbittorrent".into(),
                url: "http://127.0.0.1:9".into(),
                username: None,
                password: None,
                api_key: None,
                category: None,
                path_maps: vec![],
                is_default: true,
                enabled: true,
            })
            .unwrap();

        save_plugin_config_direct(&env.state, "cm.boost", json!({ "dry_run": false }));
        grant_boost_scoped(env.state.store().as_ref(), idx_a, dl_id);

        let rev = env.get_plugin_rev("cm.boost").await;
        let (st_run, _, b_run) = env
            .send(req_json(
                "POST",
                "/api/v1/plugins/cm.boost/commands",
                Some(TOKEN),
                &[
                    ("if-match", &format!("\"{rev}\"")),
                    ("idempotency-key", "boost-cap-run"),
                ],
                Some(json!({
                    "kind": "boost.run",
                    "payload": { "downloader_id": dl_id.to_string(), "budget_bytes": 4096, "dry_run": false }
                })),
            ))
            .await;
        let run_op = assert_ok(st_run, &b_run, StatusCode::ACCEPTED);
        let done = poll_op(env, run_op["operation_id"].as_str().unwrap()).await;
        assert_eq!(done["state"], "succeeded", "done={done}");
        assert_eq!(
            done["result"]["added"], 0,
            "8192B torrent must be rejected by 4096B budget_cap: {done}"
        );
        assert_eq!(done["result"]["skipped_quota"], true);
        assert_eq!(
            seen_sites.lock().unwrap().clone(),
            vec![idx_a],
            "ungranted idx_b must never be searched"
        );

        let rev2 = env.get_plugin_rev("cm.boost").await;
        let (st_b, _, b_b) = env
            .send(req_json(
                "POST",
                "/api/v1/plugins/cm.boost/commands",
                Some(TOKEN),
                &[
                    ("if-match", &format!("\"{rev2}\"")),
                    ("idempotency-key", "boost-unauth-site"),
                ],
                Some(json!({
                    "kind": "boost.run",
                    "payload": { "sites": [idx_b.to_string()], "downloader_id": dl_id.to_string(), "dry_run": true }
                })),
            ))
            .await;
        let op_b = assert_ok(st_b, &b_b, StatusCode::ACCEPTED);
        let done_b = poll_op(env, op_b["operation_id"].as_str().unwrap()).await;
        assert_ne!(
            done_b["state"], "succeeded",
            "ungranted site must fail: {done_b}"
        );
    }
}

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use api::{ApiState, Store, router};
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use domain::{DownloaderId, Media, MediaId, MediaKind, SiteId};
use downloader::MemoryDownloader;
use indexer::RegistrySnapshot;
use plugin_package::build_deterministic_cmplugin_zip;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use store::plugins::{PluginGrant, PluginLifecycleObservation};
use store::{BoostTaskState, PrepareBoostCleanupPlanInput};
use support::plugin_http_support::{
    ADMIN_PASS, HttpEnv, TOKEN, assert_err, assert_ok,
    plugins_fixture::{install_cm_boost, seed_cm_boost_task},
    req_json,
};
use support::{NoopFetcher, poll_op};
use tower::ServiceExt;
use uuid::Uuid;

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(crate) fn build_ui_pkg(pid: &str, remote: &str, caps: &[&str], with_task: bool) -> Vec<u8> {
    let js = format!("export const remote = '{remote}';\n");
    let asset_manifest = serde_json::to_vec(&json!({
        "version": 1,
        "files": [{ "path": "ui/assets/remoteEntry.js", "sha256": sha256_hex(js.as_bytes()), "size": js.len(), "content_type": "application/javascript" }]
    }))
    .unwrap();
    let task_block = if with_task {
        format!(
            "[[components]]\nid=\"worker\"\nentry=\"components/worker.wasm\"\nworld=\"{}\"\npermissions=[\"kv\"]\n[[components.tasks]]\nid=\"sync\"\ninput_schema=\"schemas/task.schema.json\"\nschedule={{kind=\"interval\",seconds=3600}}\n",
            plugin_host::TASK_WORLD
        )
    } else {
        String::new()
    };
    let manifest = format!(
        "manifest_version=1\nid=\"{pid}\"\nname=\"SliceE\"\nversion=\"1.0.0\"\napi=\"1.0.0\"\nlicense=\"MIT\"\nauthors=[\"T\"]\ndescription=\"fix\"\nconfig_schema=\"schemas/config.schema.json\"\nstate_schema=1\n{task_block}[ui]\nkind=\"federation-react\"\ncontract=\"1.0.0\"\nreact=\"19.3.0\"\nreact_dom=\"19.3.0\"\nremote_name=\"{remote}\"\nentry=\"ui/assets/remoteEntry.js\"\nasset_manifest=\"ui/asset-manifest.json\"\ncapabilities={}\n[[ui.surfaces]]\nkind=\"config\"\nid=\"settings\"\nexpose=\"./Config\"\ntitle=\"Cfg\"\n[[ui.surfaces]]\nkind=\"page\"\nid=\"main\"\nexpose=\"./Page\"\ntitle=\"Main\"\n",
        serde_json::to_string(caps).unwrap()
    );
    let mut entries = BTreeMap::from([
        ("plugin.toml".into(), manifest.into_bytes()),
        (
            "schemas/config.schema.json".into(),
            br#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","additionalProperties":false,"properties":{}}"#
                .to_vec(),
        ),
        ("ui/asset-manifest.json".into(), asset_manifest),
        ("ui/assets/remoteEntry.js".into(), js.into_bytes()),
    ]);
    if with_task {
        entries.insert(
            "schemas/task.schema.json".into(),
            br#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","properties":{}}"#
                .to_vec(),
        );
        entries.insert(
            "components/worker.wasm".into(),
            support::plugin_http_support::pkg::task_wasm().to_vec(),
        );
    }
    build_deterministic_cmplugin_zip(&entries).unwrap()
}

pub(crate) async fn grant_ui_trust_http(env: &HttpEnv, pid: &str) -> Value {
    let (st_p, _, b_p) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/ui-trust/prepare"),
            Some(TOKEN),
            &[],
            Some(json!({})),
        ))
        .await;
    let prep = assert_ok(st_p, &b_p, StatusCode::OK);
    let rev = prep["trust_revision"].as_i64().unwrap_or(0);
    let reauth = env.reauth("plugin-ui-trust").await;
    let idem = format!("ug-{}", Uuid::new_v4());
    let (st_g, _, b_g) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/ui-trust/grant"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev}\"")),
                ("idempotency-key", &idem),
            ],
            Some(json!({
                "preparation_id": prep["preparation_id"],
                "package_hash": prep["package_hash"],
                "consent_token": prep["consent_token"],
                "reauth_token": reauth,
            })),
        ))
        .await;
    assert_ok(st_g, &b_g, StatusCode::OK)
}

pub(crate) async fn login_admin_cookie(env: &HttpEnv) -> String {
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/auth/login")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "username": "admin", "password": ADMIN_PASS }).to_string(),
        ))
        .unwrap();
    let resp = env.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let sc = resp
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap();
    sc.split(';')
        .next()
        .unwrap()
        .strip_prefix("mc_session=")
        .unwrap()
        .to_string()
}

pub(crate) async fn send_raw(
    env: &HttpEnv,
    req: Request<Body>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let resp = env.app.clone().oneshot(req).await.unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, headers, bytes)
}

pub(crate) fn publish_real_library_movie(
    store: &Store,
    root_dir: &Path,
    file_path: &Path,
) -> (String, MediaId) {
    let lib = store
        .create_library(
            MediaKind::Movie,
            "Movies",
            &[root_dir.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let root = store
        .list_library_roots()
        .unwrap()
        .into_iter()
        .find(|r| r.library_id.as_str() == lib.id.as_str())
        .unwrap();
    let media_id = MediaId::new();
    store
        .insert_media(&Media {
            id: media_id,
            kind: MediaKind::Movie,
            title: "Café Movie".into(),
            year: Some(2025),
            original_title: None,
            tmdb_id: Some("438631".into()),
            douban_id: Some("26954859".into()),
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
            aliases: vec![],
        })
        .unwrap();
    let pkey = store::path_key::canonical_existing_key(&file_path.to_string_lossy());
    store
        .with_writer(store::Db::Library, |conn| {
            conn.execute(
                "INSERT INTO library_files (file_id, library_id, root_id, media_id, kind, path_key, display_path, presence_state, publication_state, file_revision, source_version, source_path, quality_source, confidence)
                 VALUES (?1, ?2, ?3, ?4, 'movie', ?5, ?5, 'present', 'published', 1, 'v1', ?5, 'release', 'high')",
                rusqlite::params![Uuid::new_v4().to_string(), lib.id, root.id, media_id.to_string(), pkey],
            )?;
            Ok(())
        })
        .unwrap();
    (lib.id, media_id)
}

pub(crate) fn flip_plugin_enabled(
    store: &Store,
    pid: &str,
    rev: i64,
    enabled: bool,
) -> store::plugins::PluginRecord {
    let step = store
        .begin_plugin_lifecycle(pid, rev, Uuid::new_v4(), enabled)
        .unwrap();
    store
        .finalize_plugin_lifecycle(&PluginLifecycleObservation {
            plugin_id: step.plugin_id,
            operation_id: step.active_operation_id.unwrap(),
            revision: step.revision,
            generation: step.generation,
            workers_exited: true,
            unknown_effects_reconciled: true,
            validation_succeeded: true,
        })
        .unwrap()
}

pub(crate) fn replace_plugin_grants(store: &Store, pid: &str, grants: &[PluginGrant]) {
    let cur = store.get_plugin(pid).unwrap().unwrap();
    let mut cur = flip_plugin_enabled(store, pid, cur.revision, false);
    let existing = store.get_plugin_grants(pid).unwrap();
    if !existing.is_empty() {
        cur = store
            .revoke_plugin_permissions(pid, &cur.package_hash, cur.revision, &existing, None)
            .unwrap();
    }
    if !grants.is_empty() {
        cur = store
            .grant_plugin_permissions(pid, &cur.package_hash, cur.revision, grants)
            .unwrap();
    }
    let _ = flip_plugin_enabled(store, pid, cur.revision, true);
}

#[cfg(unix)]
#[tokio::test]
async fn symlinked_and_nfd_library_or_sibling_paths_block_boost_cleanup() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (real_lib, real_shared, stage) = (
        dir.path().join("real_lib"),
        dir.path().join("real_shared"),
        dir.path().join("stage"),
    );
    for d in [&real_lib, &real_shared, &stage] {
        std::fs::create_dir_all(d).unwrap();
    }
    let (lib_file, shared_file) = (
        real_lib.join("Caf\u{00e9}.mkv"),
        real_shared.join("Shared.mkv"),
    );
    std::fs::write(&lib_file, b"published-movie").unwrap();
    std::fs::write(&shared_file, b"shared-sibling").unwrap();
    let (sym_lib, sym_a, sym_b) = (
        stage.join("sym_lib"),
        stage.join("sym_a"),
        stage.join("sym_b"),
    );
    std::os::unix::fs::symlink(&real_lib, &sym_lib).unwrap();
    std::os::unix::fs::symlink(&real_shared, &sym_a).unwrap();
    std::os::unix::fs::symlink(&real_shared, &sym_b).unwrap();

    let dl = Arc::new(MemoryDownloader::new(stage.clone()));
    let store = Arc::new(Store::open(dir.path().join("data")).unwrap());
    let state = ApiState::new_arc_with_admin_password(
        store,
        TOKEN.into(),
        Some(ADMIN_PASS.into()),
        RegistrySnapshot::builtin().unwrap(),
        Arc::new(NoopFetcher),
        dl,
    )
    .unwrap();
    let env = HttpEnv {
        _dir: dir,
        app: router(state.clone()),
        state,
        member_token: String::new(),
    };
    install_cm_boost(&env, true, false, true).await;
    let (site_id, dl_id) = (env.insert_site("PT-Sym"), DownloaderId::new());
    env.state
        .store()
        .insert_downloader(&store::DownloaderRow {
            id: dl_id,
            name: "SymDL".into(),
            kind: "qbittorrent".into(),
            url: "http://127.0.0.1:9".into(),
            username: None,
            password: None,
            api_key: None,
            category: None,
            path_maps: vec![downloader::PathMap {
                from: "/dl".into(),
                to: real_shared.clone(),
            }],
            is_default: true,
            enabled: true,
        })
        .unwrap();
    publish_real_library_movie(env.state.store().as_ref(), &real_lib, &lib_file);

    let (tf_lib, tf_sib_b) = seed_symlinked_boost_tasks(
        env.state.store().as_ref(),
        dl_id,
        site_id,
        &stage,
        &real_shared,
        &sym_lib,
        &sym_a,
        &sym_b,
    );
    assert_symlink_protections_enforced(&env, &tf_lib, &tf_sib_b, &lib_file, &shared_file).await;
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn seed_symlinked_boost_tasks(
    store: &Store,
    dl_id: DownloaderId,
    site_id: SiteId,
    stage: &Path,
    real_shared: &Path,
    sym_lib: &Path,
    sym_a: &Path,
    sym_b: &Path,
) -> (String, String) {
    let nfd_sym_path = format!("{}/Cafe\u{0301}.mkv", sym_lib.display());
    let tf_lib = seed_cm_boost_task(
        store,
        dl_id,
        site_id,
        "sym-lib",
        "1111000011111111111111111111111111111111",
        BoostTaskState::Seeding,
        128,
        0,
        Some(false),
        None,
    );
    let lib_plan = json!({ "save_path": stage, "paths": [nfd_sym_path] }).to_string();
    store
        .mark_boost_task_retained_with_paths(&tf_lib, 1, 128, Some(&lib_plan), 1_700_000_010)
        .unwrap();

    let tf_sib_a = seed_cm_boost_task(
        store,
        dl_id,
        site_id,
        "sym-sib-a",
        "2222000011111111111111111111111111111111",
        BoostTaskState::Seeding,
        64,
        0,
        Some(false),
        None,
    );
    store
        .mark_boost_task_retained_with_paths(
            &tf_sib_a,
            1,
            64,
            Some(&json!({ "paths": [sym_a.join("Shared.mkv")] }).to_string()),
            1_700_000_010,
        )
        .unwrap();

    let tf_sib_b = seed_cm_boost_task(
        store,
        dl_id,
        site_id,
        "sym-sib-b",
        "3333000011111111111111111111111111111111",
        BoostTaskState::Seeding,
        64,
        0,
        Some(false),
        None,
    );
    let sib_b_plan = json!({
        "save_path": real_shared,
        "allowed_roots": [real_shared],
        "paths": [sym_b.join("Shared.mkv")]
    })
    .to_string();
    let ret_b = store
        .mark_boost_task_retained_with_paths(&tf_sib_b, 1, 64, Some(&sib_b_plan), 1_700_000_010)
        .unwrap();
    store
        .prepare_boost_cleanup_plan(&PrepareBoostCleanupPlanInput {
            task_fact_id: tf_sib_b.clone(),
            expected_revision: ret_b.revision,
            cleanup_plan_handle: "plan-sym-sib".into(),
            cleanup_plan_json: sib_b_plan,
            ttl_secs: 600,
            now_utc: api::job_loop::unix_now(),
        })
        .unwrap();
    (tf_lib, tf_sib_b)
}

#[cfg(unix)]
async fn assert_symlink_protections_enforced(
    env: &HttpEnv,
    tf_lib: &str,
    tf_sib_b: &str,
    lib_file: &Path,
    shared_file: &Path,
) {
    let (st_bs, _, b_bs) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/cm.boost/brush-state",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let bs = assert_ok(st_bs, &b_bs, StatusCode::OK);
    let lib_task = bs["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["task_id"] == tf_lib)
        .unwrap();
    assert_eq!(
        lib_task["library_referenced"], true,
        "symlink+NFD library file must be protected: {lib_task}"
    );

    let (st_prev, _, b_prev) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/cm.boost/brush-cleanup-preview?task_ids={tf_lib},{tf_sib_b}"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let prev = assert_ok(st_prev, &b_prev, StatusCode::OK);
    assert_eq!(prev["eligible_count"], 0);
    assert_eq!(prev["blocked_count"], 2);

    let (st_plan, _, b_plan) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/cm.boost/brush-cleanup-preview?plan_handle=plan-sym-sib",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_err(
        st_plan,
        &b_plan,
        StatusCode::CONFLICT,
        "plugin.cleanup_blocked",
    );

    let rev = env.get_plugin_rev("cm.boost").await;
    let (st_prep, _, b_prep) = env
        .send(req_json(
            "POST",
            "/api/v1/plugins/cm.boost/commands",
            Some(TOKEN),
            &[
                ("If-Match", &format!("\"{rev}\"")),
                ("Idempotency-Key", "prep-sym-lib"),
            ],
            Some(json!({ "kind": "downloader.prepare-cleanup", "payload": { "task_ids": [tf_lib] } })),
        ))
        .await;
    let prep_op = assert_ok(st_prep, &b_prep, StatusCode::ACCEPTED);
    let done = poll_op(env, prep_op["operation_id"].as_str().unwrap()).await;
    assert_eq!(done["state"], "rejected");
    assert_eq!(done["phase"], "protection-denied:library-referenced");
    assert!(lib_file.exists() && shared_file.exists());
}

#[tokio::test]
async fn ui_attributed_indexer_search_rejects_site_ids_bypass_and_delete_files_accepts_string_revision()
 {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let stage = dir.path().join("stage");
    std::fs::create_dir_all(&stage).unwrap();
    let victim = stage.join("StringRev.mkv");
    std::fs::write(&victim, b"delete-me").unwrap();
    let dl = Arc::new(MemoryDownloader::new(stage.clone()));
    let store = Arc::new(Store::open(dir.path().join("data")).unwrap());
    let state = ApiState::new_arc_with_admin_password(
        store,
        TOKEN.into(),
        Some(ADMIN_PASS.into()),
        RegistrySnapshot::builtin().unwrap(),
        Arc::new(NoopFetcher),
        dl,
    )
    .unwrap();
    let env = HttpEnv {
        _dir: dir,
        app: router(state.clone()),
        state,
        member_token: String::new(),
    };
    install_cm_boost(&env, true, false, true).await;
    let (site_id, dl_id) = (env.insert_site("PT-Bypass"), DownloaderId::new());
    env.state
        .store()
        .insert_downloader(&store::DownloaderRow {
            id: dl_id,
            name: "StrRevDL".into(),
            kind: "qbittorrent".into(),
            url: "http://127.0.0.1:9".into(),
            username: None,
            password: None,
            api_key: None,
            category: None,
            path_maps: vec![],
            is_default: true,
            enabled: true,
        })
        .unwrap();

    let pid = "org.example.searchbypass";
    let pkg = build_ui_pkg(
        pid,
        "searchBypassRemote",
        &["read:sites", "command:indexer.search"],
        false,
    );
    let pkg_hash = sha256_hex(&pkg);
    env.install_pkg(
        &pkg,
        json!([{ "capability": "command:indexer.search", "scope": "Global", "sensitive": false }]),
    )
    .await;
    let rev = env.get_plugin_rev(pid).await;
    env.enable_plugin(pid, rev, "en-sb").await;
    grant_ui_trust_http(&env, pid).await;

    for (idem, payload) in [
        (
            "bypass-site-ids",
            json!({ "site_ids": [site_id.to_string()], "keyword": "Dune" }),
        ),
        ("bypass-no-handle", json!({ "keyword": "Dune" })),
    ] {
        let (st, _, body) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/plugins/{pid}/commands"),
                Some(TOKEN),
                &[
                    ("idempotency-key", idem),
                    ("x-plugin-package", &pkg_hash),
                    ("x-plugin-generation", "1"),
                ],
                Some(json!({
                    "kind": "indexer.search",
                    "targets": [{ "kind": "global" }],
                    "payload": payload
                })),
            ))
            .await;
        assert!(
            matches!(st, StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN),
            "expected 400/403 for {idem}, got {st}: {body}"
        );
    }

    assert_delete_files_string_revision(&env, dl_id, site_id, &stage, &victim).await;
}

async fn assert_delete_files_string_revision(
    env: &HttpEnv,
    dl_id: DownloaderId,
    site_id: SiteId,
    stage: &Path,
    victim: &Path,
) {
    let tf_id = seed_cm_boost_task(
        env.state.store().as_ref(),
        dl_id,
        site_id,
        "str-rev",
        "4444000011111111111111111111111111111111",
        BoostTaskState::Seeding,
        64,
        0,
        Some(false),
        None,
    );
    let pjson = support::plugin_http_support::plugins_fixture::cleanup_plan_json_with_identities(
        &env.state.store(),
        &tf_id,
        stage,
        &[stage],
        &[victim],
    );
    let ret = env
        .state
        .store()
        .mark_boost_task_retained_with_paths(&tf_id, 1, 64, Some(&pjson), 1_700_000_010)
        .unwrap();
    let planned = env
        .state
        .store()
        .prepare_boost_cleanup_plan(&PrepareBoostCleanupPlanInput {
            task_fact_id: tf_id,
            expected_revision: ret.revision,
            cleanup_plan_handle: "plan-str-rev".into(),
            cleanup_plan_json: pjson,
            ttl_secs: 600,
            now_utc: api::job_loop::unix_now(),
        })
        .unwrap();
    let (st_prev, _, b_prev) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/cm.boost/brush-cleanup-preview?plan_handle=plan-str-rev",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let tok = assert_ok(st_prev, &b_prev, StatusCode::OK)["confirmation_token"]
        .as_str()
        .unwrap()
        .to_string();
    let bp = env.state.store().get_plugin("cm.boost").unwrap().unwrap();
    let (st_df, _, b_df) = env
        .send(req_json(
            "POST",
            "/api/v1/plugins/cm.boost/commands",
            Some(TOKEN),
            &[
                ("Idempotency-Key", "df-string-rev"),
                ("X-Plugin-Package", &bp.package_hash),
                ("X-Plugin-Generation", &bp.generation.to_string()),
            ],
            Some(json!({
                "kind": "downloader.delete-files",
                "payload": {
                    "host_file_plan_handle": "plan-str-rev",
                    "revision": planned.revision.to_string(),
                    "reason": "host-cleanup-confirmed",
                    "confirmation_token": tok
                }
            })),
        ))
        .await;
    let df_op = assert_ok(st_df, &b_df, StatusCode::ACCEPTED);
    let done = poll_op(env, df_op["operation_id"].as_str().unwrap()).await;
    assert_eq!(done["state"], "succeeded");
    assert!(!victim.exists());
}
