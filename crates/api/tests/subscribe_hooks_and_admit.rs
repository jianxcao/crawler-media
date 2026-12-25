#[path = "subscribe_hooks_and_admit/idempotency_retry.rs"]
mod idempotency_retry;
mod intent_and_subscribe_idem {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    use api::{ApiState, Store, router};
    use axum::http::StatusCode;
    use downloader::MemoryDownloader;
    use indexer::RegistrySnapshot;
    use serde_json::json;
    use store::DownloadOperationState;

    use super::plugin_http_support::{ADMIN_PASS, HttpEnv, TOKEN, assert_err, assert_ok, req_json};
    use super::support::{
        StubSearchFetcher, enable_hooks_plugin, minimal_torrent_bytes, nexus_row,
        seed_site_and_subscribe, setup_subscribe_env, spawn_tr_add_stub,
    };

    struct ReleaseGuard(Option<mpsc::Sender<()>>);
    impl Drop for ReleaseGuard {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }

    struct BlockingTorrentServer {
        addr: std::net::SocketAddr,
        fetch_count: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl BlockingTorrentServer {
        fn start(body: Vec<u8>) -> (Self, tokio::sync::oneshot::Receiver<()>, mpsc::Sender<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let fetch_count = Arc::new(AtomicUsize::new(0));
            let (ent_tx, ent_rx) = tokio::sync::oneshot::channel();
            let (rel_tx, rel_rx) = mpsc::channel();
            let ent_slot = Mutex::new(Some(ent_tx));
            let rel_slot = Mutex::new(Some(rel_rx));
            let stop_c = Arc::clone(&stop);
            let count_c = Arc::clone(&fetch_count);
            let handle = std::thread::spawn(move || {
                while !stop_c.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let mut buf = [0u8; 4096];
                            let _ = stream.read(&mut buf);
                            count_c.fetch_add(1, Ordering::SeqCst);
                            if let Some(tx) = ent_slot.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                            if let Some(rx) = rel_slot.lock().unwrap().take() {
                                let _ = rx.recv_timeout(Duration::from_secs(5));
                            }
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/x-bittorrent\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(hdr.as_bytes());
                            let _ = stream.write_all(&body);
                            let _ = stream.flush();
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            (
                Self {
                    addr,
                    fetch_count,
                    stop,
                    handle: Some(handle),
                },
                ent_rx,
                rel_tx,
            )
        }

        fn url(&self, name: &str) -> String {
            format!("http://127.0.0.1:{}/{name}", self.addr.port())
        }
    }

    impl Drop for BlockingTorrentServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn make_blocking_env(
        payload: &str,
        srv_addr: std::net::SocketAddr,
    ) -> (HttpEnv, Arc<MemoryDownloader>) {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let store = Arc::new(Store::open(dir.path().join("data")).unwrap());
        let dl = Arc::new(MemoryDownloader::new(dir.path().join("stage")));
        let state = ApiState::new_arc_with_admin_password(
            store,
            TOKEN.into(),
            Some(ADMIN_PASS.into()),
            RegistrySnapshot::builtin().unwrap(),
            Arc::new(StubSearchFetcher {
                payload: payload.to_string(),
            }),
            dl.clone(),
        )
        .unwrap()
        .with_plugin_http_policy_override(
            net_guard::TargetPolicy::production().with_test_loopback_socket(srv_addr),
        );
        let env = HttpEnv {
            _dir: dir,
            state: state.clone(),
            app: router(state),
            member_token: String::new(),
        };
        (env, dl)
    }

    #[tokio::test]
    async fn manual_submit_subscribe_scoped_idempotency_replay_retry_and_mismatch() {
        let ctx = setup_subscribe_env("The.Matrix.1999.1080p.BluRay.x264", "sub-man.torrent").await;
        let url = ctx.srv.url("sub-man.torrent");
        let hdr = [("idempotency-key", "idem-sub-man-1")];
        let body = json!({
            "download_url": url,
            "title": "The.Matrix.1999.1080p",
            "site_id": ctx.site_id.to_string(),
            "subscribe_id": ctx.sub_id.to_string(),
            "force": false,
        });

        *ctx.srv.status_override.lock().unwrap() = 500;
        let (st1, _, b1) = ctx
            .env
            .send(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &hdr,
                Some(body.clone()),
            ))
            .await;
        assert_err(st1, &b1, StatusCode::BAD_REQUEST, "downloader.add_failed");
        assert!(
            ctx.env
                .state
                .store()
                .load_pending(ctx.sub_id)
                .unwrap()
                .is_empty()
        );

        *ctx.srv.status_override.lock().unwrap() = 200;
        let (st2, _, b2) = ctx
            .env
            .send(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &hdr,
                Some(body.clone()),
            ))
            .await;
        assert_ok(st2, &b2, StatusCode::OK);
        assert_eq!(ctx.dl.inner.submitted().len(), 1);
        let pending = ctx.env.state.store().load_pending(ctx.sub_id).unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].1.submitted_at.is_some());

        let (st3, _, b3) = ctx
            .env
            .send(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &hdr,
                Some(body),
            ))
            .await;
        assert_ok(st3, &b3, StatusCode::OK);
        assert_eq!(
            ctx.dl.inner.submitted().len(),
            1,
            "subscribe-scoped replay with force=false must return 200 with zero duplicate submit"
        );

        let (st_mis, _, b_mis) = ctx
            .env
            .send(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &hdr,
                Some(json!({
                    "download_url": ctx.srv.url("other-sub-man.torrent"),
                    "title": "The.Matrix.1999.1080p",
                    "site_id": ctx.site_id.to_string(),
                    "subscribe_id": ctx.sub_id.to_string(),
                    "force": false,
                })),
            ))
            .await;
        assert_err(
            st_mis,
            &b_mis,
            StatusCode::BAD_REQUEST,
            "downloader.add_failed",
        );

        let (site2_id, _) = seed_site_and_subscribe(&ctx.env, &ctx.srv.url("")).await;
        let (st_site_mis, _, b_site_mis) = ctx
            .env
            .send(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &hdr,
                Some(json!({
                    "download_url": url,
                    "title": "The.Matrix.1999.1080p",
                    "site_id": site2_id.to_string(),
                    "subscribe_id": ctx.sub_id.to_string(),
                    "force": false,
                })),
            ))
            .await;
        assert_err(
            st_site_mis,
            &b_site_mis,
            StatusCode::BAD_REQUEST,
            "downloader.add_failed",
        );
    }

    #[tokio::test]
    async fn manual_submit_subscribe_scoped_retries_after_deferred_cleared() {
        let ctx = setup_subscribe_env("The.Matrix.DeferDownload.1080p", "sub-def.torrent").await;
        let pid = "org.example.sub-manual-defer";
        enable_hooks_plugin(&ctx.env, pid, &["download.before"]).await;
        let hdr = [("idempotency-key", "idem-sub-man-defer")];
        let body = json!({
            "download_url": ctx.srv.url("sub-def.torrent"),
            "title": "The.Matrix.DeferDownload.1080p",
            "site_id": ctx.site_id.to_string(),
            "subscribe_id": ctx.sub_id.to_string(),
            "force": false,
        });

        let (st1, _, b1) = ctx
            .env
            .send(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &hdr,
                Some(body.clone()),
            ))
            .await;
        assert_err(st1, &b1, StatusCode::CONFLICT, "plugin.deferred");
        assert!(
            ctx.env
                .state
                .store()
                .load_pending(ctx.sub_id)
                .unwrap()
                .is_empty()
        );

        let rev = ctx.env.get_plugin_rev(pid).await;
        ctx.env.disable_plugin(pid, rev, "dis-sub-man-def").await;

        let (st2, _, b2) = ctx
            .env
            .send(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &hdr,
                Some(body.clone()),
            ))
            .await;
        assert_ok(st2, &b2, StatusCode::OK);
        assert_eq!(ctx.dl.inner.submitted().len(), 1);

        let (st3, _, b3) = ctx
            .env
            .send(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &hdr,
                Some(body),
            ))
            .await;
        assert_ok(st3, &b3, StatusCode::OK);
        assert_eq!(ctx.dl.inner.submitted().len(), 1);
    }

    #[tokio::test]
    async fn admit_concurrent_intent_fetch_window_preserves_winner_and_avoids_duplicate_fetch() {
        let (srv, ent_rx, rel_tx) =
            BlockingTorrentServer::start(minimal_torrent_bytes("The.Matrix.1999.1080p", 2048));
        let (env, dl) = make_blocking_env(
            &nexus_row("The.Matrix.1999.1080p", "admit.torrent"),
            srv.addr,
        );
        let (_site_id, sub_id) = seed_site_and_subscribe(&env, &srv.url("")).await;
        let user_id = env
            .state
            .store()
            .get_subscribe(sub_id)
            .unwrap()
            .unwrap()
            .user_id;
        let body =
            json!({ "subscribe_id": sub_id.to_string(), "enclosure": srv.url("admit.torrent") });
        let hdr = [("idempotency-key", "idem-intent-admit")];
        let env_arc = Arc::new(env);
        let env_bg = Arc::clone(&env_arc);
        let body_bg = body.clone();
        let h1 = tokio::spawn(async move {
            env_bg
                .send(req_json(
                    "POST",
                    "/api/v1/search/admit",
                    Some(TOKEN),
                    &[("idempotency-key", "idem-intent-admit")],
                    Some(body_bg),
                ))
                .await
        });
        ent_rx.await.unwrap();
        let rel_guard = ReleaseGuard(Some(rel_tx));

        let op = env_arc
            .state
            .store()
            .get_download_operation_by_idempotency(
                &format!("user:{user_id}"),
                "admit-http:idem-intent-admit",
            )
            .unwrap()
            .unwrap();
        assert_eq!(op.state, DownloadOperationState::Intent);

        let (st_rep, _, b_rep) = env_arc
            .send(req_json(
                "POST",
                "/api/v1/search/admit",
                Some(TOKEN),
                &hdr,
                Some(body),
            ))
            .await;
        assert_ok(st_rep, &b_rep, StatusCode::OK);
        assert_eq!(srv.fetch_count.load(Ordering::SeqCst), 1);

        let (_, sub_other) = seed_site_and_subscribe(&env_arc, &srv.url("")).await;
        let (st_mis, _, b_mis) = env_arc
            .send(req_json(
                "POST",
                "/api/v1/search/admit",
                Some(TOKEN),
                &hdr,
                Some(json!({
                    "subscribe_id": sub_other.to_string(),
                    "enclosure": srv.url("admit.torrent"),
                })),
            ))
            .await;
        assert_err(st_mis, &b_mis, StatusCode::BAD_REQUEST, "subscribe.invalid");

        drop(rel_guard);
        let (st1, _, b1) = h1.await.unwrap();
        assert_ok(st1, &b1, StatusCode::OK);
        assert_eq!(srv.fetch_count.load(Ordering::SeqCst), 1);
        assert_eq!(dl.submitted().len(), 1);
        let pending = env_arc.state.store().load_pending(sub_id).unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].1.submitted_at.is_some());
    }

    #[tokio::test]
    async fn manual_submit_concurrent_intent_fetch_window_avoids_duplicate_fetch() {
        let (srv, ent_rx, rel_tx) =
            BlockingTorrentServer::start(minimal_torrent_bytes("The.Matrix.1999.1080p", 2048));
        let (env, dl) = make_blocking_env("", srv.addr);
        let (site_id, sub_id) = seed_site_and_subscribe(&env, &srv.url("")).await;
        let body = json!({
            "download_url": srv.url("manual-intent.torrent"),
            "title": "The.Matrix.1999.1080p",
            "site_id": site_id.to_string(),
            "subscribe_id": sub_id.to_string(),
            "force": false,
        });
        let hdr = [("idempotency-key", "idem-intent-manual")];
        let env_arc = Arc::new(env);
        let env_bg = Arc::clone(&env_arc);
        let body_bg = body.clone();
        let h1 = tokio::spawn(async move {
            env_bg
                .send(req_json(
                    "POST",
                    "/api/v1/downloaders/submit",
                    Some(TOKEN),
                    &[("idempotency-key", "idem-intent-manual")],
                    Some(body_bg),
                ))
                .await
        });
        ent_rx.await.unwrap();
        let rel_guard = ReleaseGuard(Some(rel_tx));

        let (st_rep, _, b_rep) = env_arc
            .send(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &hdr,
                Some(body),
            ))
            .await;
        assert_ok(st_rep, &b_rep, StatusCode::OK);
        assert_eq!(srv.fetch_count.load(Ordering::SeqCst), 1);
        assert_eq!(dl.submitted().len(), 0);

        drop(rel_guard);
        let (st1, _, b1) = h1.await.unwrap();
        assert_ok(st1, &b1, StatusCode::OK);
        assert_eq!(srv.fetch_count.load(Ordering::SeqCst), 1);
        assert_eq!(dl.submitted().len(), 1);
        let pending = env_arc.state.store().load_pending(sub_id).unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].1.submitted_at.is_some());
    }

    #[tokio::test]
    async fn gate_reject_attributes_rejecting_plugin_id_on_download_operation() {
        let ctx =
            setup_subscribe_env("The.Matrix.RejectDownload.1080p", "reject-attr.torrent").await;
        let pid = "org.example.rej-attr";
        enable_hooks_plugin(&ctx.env, pid, &["download.before"]).await;
        let user_id = ctx
            .env
            .state
            .store()
            .get_subscribe(ctx.sub_id)
            .unwrap()
            .unwrap()
            .user_id;
        let (st, _, b) = ctx
            .env
            .send(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &[("idempotency-key", "idem-rej-attr")],
                Some(json!({
                    "download_url": ctx.srv.url("reject-attr.torrent"),
                    "title": "The.Matrix.RejectDownload.1080p",
                    "site_id": ctx.site_id.to_string(),
                })),
            ))
            .await;
        assert_err(st, &b, StatusCode::BAD_REQUEST, "downloader.add_failed");
        let op = ctx
            .env
            .state
            .store()
            .get_download_operation_by_idempotency(
                &format!("user:{user_id}"),
                "manual-http:idem-rej-attr",
            )
            .unwrap()
            .unwrap();
        assert_eq!(op.state, DownloadOperationState::Rejected);
        assert_eq!(op.plugin_id.as_deref(), Some(pid));
    }

    #[tokio::test]
    async fn admit_and_unpinned_manual_submit_allow_hook_override_with_default_downloader() {
        let dl_a = domain::DownloaderId::new();
        let dl_b = domain::DownloaderId::new();
        let title = format!("The.Matrix.1999.1080p RetargetDl:{dl_b}");
        let ctx = setup_subscribe_env(&title, "retarget-def.torrent").await;
        let (addr_a, adds_a) = spawn_tr_add_stub("1111111111111111111111111111111111111111");
        let (addr_b, adds_b) = spawn_tr_add_stub("2222222222222222222222222222222222222222");
        for (id, name, addr, is_default) in [
            (dl_a, "default-tr", addr_a, true),
            (dl_b, "secondary-tr", addr_b, false),
        ] {
            ctx.env
                .state
                .store()
                .insert_downloader(&api::store::DownloaderRow {
                    id,
                    name: name.into(),
                    kind: "transmission".into(),
                    url: format!("http://{addr}/transmission/rpc"),
                    username: None,
                    password: None,
                    api_key: None,
                    category: None,
                    path_maps: vec![],
                    is_default,
                    enabled: true,
                })
                .unwrap();
        }
        enable_hooks_plugin(&ctx.env, "org.example.def-retarget", &["download.before"]).await;

        let (st_adm, _, b_adm) = ctx
            .env
            .send(req_json(
                "POST",
                "/api/v1/search/admit",
                Some(TOKEN),
                &[],
                Some(json!({
                    "subscribe_id": ctx.sub_id.to_string(),
                    "enclosure": ctx.srv.url("retarget-def.torrent")
                })),
            ))
            .await;
        assert_ok(st_adm, &b_adm, StatusCode::OK);
        assert_eq!(adds_a.load(Ordering::SeqCst), 0);
        assert_eq!(adds_b.load(Ordering::SeqCst), 1);

        let (st_man, _, b_man) = ctx
            .env
            .send(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &[],
                Some(json!({
                    "download_url": ctx.srv.url("submit-retarget.torrent"),
                    "title": format!("Clean.2160p RetargetDl:{dl_b}"),
                    "site_id": ctx.site_id.to_string()
                })),
            ))
            .await;
        assert_ok(st_man, &b_man, StatusCode::OK);
        assert_eq!(adds_a.load(Ordering::SeqCst), 0);
        assert_eq!(adds_b.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn subscribe_falls_back_from_disabled_downloader() {
        let ctx = setup_subscribe_env("The.Matrix.1999.1080p", "sub-fb.torrent").await;
        let dl_disabled_sub = domain::DownloaderId::new();
        let dl_default = domain::DownloaderId::new();
        let (addr_def, adds_def) = spawn_tr_add_stub("3333333333333333333333333333333333333333");
        for (id, name, url, is_default, enabled) in [
            (
                dl_disabled_sub,
                "disabled-sub-dl",
                "http://127.0.0.1:9/transmission/rpc".to_string(),
                false,
                false,
            ),
            (
                dl_default,
                "enabled-default-dl",
                format!("http://{addr_def}/transmission/rpc"),
                true,
                true,
            ),
        ] {
            ctx.env
                .state
                .store()
                .insert_downloader(&api::store::DownloaderRow {
                    id,
                    name: name.into(),
                    kind: "transmission".into(),
                    url,
                    username: None,
                    password: None,
                    api_key: None,
                    category: None,
                    path_maps: vec![],
                    is_default,
                    enabled,
                })
                .unwrap();
        }
        let mut sub = ctx
            .env
            .state
            .store()
            .get_subscribe(ctx.sub_id)
            .unwrap()
            .unwrap();
        sub.downloader_id = Some(dl_disabled_sub);
        ctx.env.state.store().update_subscribe(&sub).unwrap();

        let (st_run, _, b_run) = ctx
            .env
            .send(req_json(
                "POST",
                &format!("/api/v1/subscriptions/{}/run", ctx.sub_id),
                Some(TOKEN),
                &[],
                None,
            ))
            .await;
        assert_ok(st_run, &b_run, StatusCode::OK);
        assert_eq!(ctx.dl.inner.submitted().len(), 1);
        let pending = ctx.env.state.store().load_pending(ctx.sub_id).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].1.downloader_id, Some(dl_default));
        let _ = adds_def;
    }

    #[tokio::test]
    async fn disabled_manual_submit_detects_url_mutation_via_endpoint_fingerprint() {
        let (addr_def, adds_def) = spawn_tr_add_stub("4444444444444444444444444444444444444444");
        let (srv, ent_rx, rel_tx) =
            BlockingTorrentServer::start(minimal_torrent_bytes("Mut.1080p", 2048));
        let rel_guard = ReleaseGuard(Some(rel_tx));
        let (env2, _) = make_blocking_env(&nexus_row("Mut.1080p", "mut.torrent"), srv.addr);
        let (site2, _) = seed_site_and_subscribe(&env2, &srv.url("")).await;
        let dl_mut = domain::DownloaderId::new();
        env2.state
            .store()
            .insert_downloader(&api::store::DownloaderRow {
                id: dl_mut,
                name: "mut-dl".into(),
                kind: "transmission".into(),
                url: "http://127.0.0.1:9/old-rpc".into(),
                username: None,
                password: None,
                api_key: None,
                category: None,
                path_maps: vec![],
                is_default: false,
                enabled: false,
            })
            .unwrap();
        let env_arc = Arc::new(env2);
        let env_req = Arc::clone(&env_arc);
        let req_url = srv.url("mut.torrent");
        let handle = tokio::spawn(async move {
            env_req
                .send(req_json(
                    "POST",
                    "/api/v1/downloaders/submit",
                    Some(TOKEN),
                    &[("idempotency-key", "idem-mut-disabled")],
                    Some(json!({
                        "download_url": req_url,
                        "title": "Mut.1080p",
                        "site_id": site2.to_string(),
                        "downloader_id": dl_mut.to_string()
                    })),
                ))
                .await
        });
        tokio::time::timeout(Duration::from_secs(3), ent_rx)
            .await
            .unwrap()
            .unwrap();
        let new_url = format!("http://{addr_def}/transmission/rpc");
        env_arc
            .state
            .store()
            .mutate_downloader(dl_mut, false, |r| {
                r.url = new_url;
                r.enabled = true;
                Ok(())
            })
            .unwrap();
        drop(rel_guard);

        let (st_mut, _, b_mut) = handle.await.unwrap();
        assert_err(
            st_mut,
            &b_mut,
            StatusCode::BAD_REQUEST,
            "downloader.add_failed",
        );
        assert_eq!(
            adds_def.load(Ordering::SeqCst),
            0,
            "retargeted disabled downloader must not submit to mutated URL"
        );
    }
}
#[path = "plugin_http_support/mod.rs"]
mod plugin_http_support;
mod remediation {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use api::{ApiState, Store, router};
    use axum::http::StatusCode;
    use domain::{DownloaderId, SubscribeId};
    use downloader::{
        ClientSubmitResult, Downloader, DownloaderError, SubmitOptions, SubmitPayload, TaskSnapshot,
    };
    use indexer::RegistrySnapshot;
    use serde_json::json;
    use store::RecordSubscribeDeferInput;

    use super::plugin_http_support::{ADMIN_PASS, HttpEnv, TOKEN, assert_err, assert_ok, req_json};
    use super::support::{
        StubSearchFetcher, StubTorrentServer, enable_hooks_plugin, minimal_torrent_bytes,
        nexus_row, seed_site_and_subscribe, setup_subscribe_env, spawn_tr_add_stub,
    };

    #[tokio::test]
    async fn subscribe_runs_filter_after_and_subscribe_score_with_shared_budget() {
        let ctx = setup_subscribe_env("The.Matrix.OverBudget.1999.1080p", "matrix.torrent").await;
        enable_hooks_plugin(
            &ctx.env,
            "org.example.sub-filter-after",
            &[
                "filter.after",
                "subscribe.score",
                "subscribe.select",
                "download.before",
                "download.after",
            ],
        )
        .await;

        let (st_run, _, b_run) = ctx
            .env
            .send(req_json(
                "POST",
                &format!("/api/v1/subscriptions/{}/run", ctx.sub_id),
                Some(TOKEN),
                &[],
                None,
            ))
            .await;
        assert_ok(st_run, &b_run, StatusCode::OK);

        let (st_act, _, b_act) = ctx
            .env
            .send(req_json(
                "GET",
                &format!("/api/v1/subscriptions/{}/activities", ctx.sub_id),
                Some(TOKEN),
                &[],
                None,
            ))
            .await;
        let act = assert_ok(st_act, &b_act, StatusCode::OK);
        let items = act["items"].as_array().unwrap();
        let find_step = |hook_id: &str| {
            items
                .iter()
                .find(|i| {
                    i["type"].as_str() == Some("hook_trace") && i["kind"].as_str() == Some(hook_id)
                })
                .and_then(|i| i["plugin_trace"]["plugin_steps"].as_array())
                .and_then(|s| s.first())
                .and_then(|s| s["status"].as_str())
                .map(str::to_string)
        };
        assert_eq!(find_step("filter.after").as_deref(), Some("applied"));
        assert_eq!(find_step("subscribe.score").as_deref(), Some("rolled_back"));
        let pending = ctx.env.state.store().load_pending(ctx.sub_id).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].0, 88, "base 80 + filter.after 8; +5 rolled back");
    }

    #[tokio::test]
    async fn activities_redacts_job_error_and_defer_secrets() {
        let ctx = setup_subscribe_env("The.Matrix.1999.1080p", "matrix.torrent").await;
        {
            let jobs = ctx.env.state.jobs();
            let q = jobs.acquire().unwrap();
            let payload = json!({ "subscribe_id": ctx.sub_id.to_string() }).to_string();
            let job = q
                .enqueue(jobs::JobIdentity::subscribe_search(ctx.sub_id), &payload, 0)
                .unwrap();
            let claimed = q.claim(0, 10).unwrap();
            assert!(claimed.iter().any(|c| c.id == job.id));
            q.fail(
                job.id,
                1,
                "upstream error at https://pt.example/api?passkey=JOB_LEAK_123&pass=JOB_PASS_456",
            )
            .unwrap();
        }
        let binding = ctx
            .env
            .state
            .store()
            .subscribe_policy_binding(ctx.sub_id)
            .unwrap()
            .unwrap();
        ctx.env
            .state
            .store()
            .record_subscribe_defer(&RecordSubscribeDeferInput {
                defer_id: uuid::Uuid::new_v4().to_string(),
                subscribe_id: ctx.sub_id,
                subscribe_generation: binding.jobs_sync_generation,
                policy_revision: binding.policy_revision,
                enclosure: "https://pt.example/d.torrent?id=9&pass=ENC_PASS_789".into(),
                info_hash: None,
                plugin_id: Some("org.example.sub".into()),
                hook_id: "download.before".into(),
                reason: "Cookie: uid=1; pass=SECRET_DEFER_PASS".into(),
                next_retry_at: 0,
                now_utc: 100,
            })
            .unwrap();

        let (st, _, body) = ctx
            .env
            .send(req_json(
                "GET",
                &format!("/api/v1/subscriptions/{}/activities", ctx.sub_id),
                Some(TOKEN),
                &[],
                None,
            ))
            .await;
        assert_ok(st, &body, StatusCode::OK);
        let text = body.to_string();
        for secret in [
            "JOB_LEAK_123",
            "JOB_PASS_456",
            "SECRET_DEFER_PASS",
            "ENC_PASS_789",
            "uid=1",
        ] {
            assert!(!text.contains(secret), "leaked {secret} in {text}");
        }
    }

    struct MidflightDeleteDownloader {
        state: Arc<Mutex<Option<ApiState>>>,
        sub_id: Arc<Mutex<Option<SubscribeId>>>,
        already_owned: AtomicBool,
        removed_count: AtomicUsize,
    }

    impl Downloader for MidflightDeleteDownloader {
        fn submit_verified(
            &self,
            payload: &SubmitPayload,
            _opts: &SubmitOptions,
        ) -> Result<ClientSubmitResult, DownloaderError> {
            let st = self.state.lock().unwrap().clone().unwrap();
            let id = self.sub_id.lock().unwrap().unwrap();
            st.mark_subscribe_deleting(id);
            let _ = st.store().delete_subscribe(id);
            Ok(ClientSubmitResult::Added {
                already_owned: self.already_owned.load(Ordering::SeqCst),
                info_hash: payload.info_hash().to_string(),
                receipt: None,
            })
        }
        fn remove_owned(&self, _t: &domain::Torrent, _del: bool) -> Result<(), DownloaderError> {
            let st = self.state.lock().unwrap().clone().unwrap();
            let id = self.sub_id.lock().unwrap().unwrap();
            assert!(
                st.subscribe_guard(id).try_lock().is_some(),
                "subscribe_guard must NOT be held during remove_owned"
            );
            self.removed_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn completed_files(
            &self,
            _: &domain::Torrent,
        ) -> Result<Vec<std::path::PathBuf>, DownloaderError> {
            Ok(vec![])
        }
        fn task_snapshots(&self) -> Result<Vec<TaskSnapshot>, DownloaderError> {
            Ok(vec![])
        }
    }

    #[tokio::test]
    async fn submission_midflight_delete_returns_409_and_drops_guard_before_remove_owned() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let store = Arc::new(Store::open(dir.path().join("data")).unwrap());
        let srv = StubTorrentServer::start(minimal_torrent_bytes("The.Matrix.1999.1080p", 2048));
        let dl = Arc::new(MidflightDeleteDownloader {
            state: Arc::new(Mutex::new(None)),
            sub_id: Arc::new(Mutex::new(None)),
            already_owned: AtomicBool::new(false),
            removed_count: AtomicUsize::new(0),
        });
        let state = ApiState::new_arc_with_admin_password(
            store,
            TOKEN.into(),
            Some(ADMIN_PASS.into()),
            RegistrySnapshot::builtin().unwrap(),
            Arc::new(StubSearchFetcher {
                payload: String::new(),
            }),
            dl.clone(),
        )
        .unwrap()
        .with_plugin_http_policy_override(
            net_guard::TargetPolicy::production().with_test_loopback_socket(srv.addr),
        );
        *dl.state.lock().unwrap() = Some(state.clone());
        let env = HttpEnv {
            _dir: dir,
            state: state.clone(),
            app: router(state),
            member_token: String::new(),
        };
        let (site_id, sub_id) = seed_site_and_subscribe(&env, &srv.url("")).await;
        *dl.sub_id.lock().unwrap() = Some(sub_id);

        let (st, _, body) = env
            .send(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &[],
                Some(json!({
                    "download_url": srv.url("submit.torrent"),
                    "title": "The.Matrix.1999.2160p",
                    "site_id": site_id.to_string(),
                    "subscribe_id": sub_id.to_string(),
                    "force": true
                })),
            ))
            .await;
        assert_err(st, &body, StatusCode::CONFLICT, "subscription.deleting");
        assert_eq!(dl.removed_count.load(Ordering::SeqCst), 1);

        let (_site2, sub2) = seed_site_and_subscribe(&env, &srv.url("")).await;
        *dl.sub_id.lock().unwrap() = Some(sub2);
        dl.already_owned.store(true, Ordering::SeqCst);
        let (st2, _, b2) = env
            .send(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &[],
                Some(json!({
                    "download_url": srv.url("submit.torrent"),
                    "title": "The.Matrix.1999.2160p",
                    "site_id": site_id.to_string(),
                    "subscribe_id": sub2.to_string(),
                    "force": true
                })),
            ))
            .await;
        assert_err(st2, &b2, StatusCode::CONFLICT, "subscription.deleting");
        assert_eq!(
            dl.removed_count.load(Ordering::SeqCst),
            1,
            "already_owned must not remove_owned"
        );
    }

    #[tokio::test]
    async fn admit_cleans_up_unconfirmed_pending_and_persists_patched_downloader_and_allows_retry()
    {
        let ctx = setup_subscribe_env("The.Matrix.1999.1080p.BluRay.x264", "admit.torrent").await;
        let dl_b = DownloaderId::from_uuid(uuid::Uuid::from_u128(
            0xbbbb_bbbb_bbbb_4bbb_8bbb_bbbb_bbbb_bbbb,
        ));
        ctx.env
            .state
            .store()
            .insert_downloader(&api::store::DownloaderRow {
                id: dl_b,
                name: "secondary".into(),
                kind: "transmission".into(),
                url: "http://127.0.0.1:9".into(),
                username: None,
                password: None,
                api_key: None,
                category: None,
                path_maps: vec![],
                is_default: false,
                enabled: true,
            })
            .unwrap();

        *ctx.srv.status_override.lock().unwrap() = 404;
        let url = ctx.srv.url("admit.torrent");
        let (st_err, _, _) = ctx
            .env
            .send(req_json(
                "POST",
                "/api/v1/search/admit",
                Some(TOKEN),
                &[],
                Some(json!({ "subscribe_id": ctx.sub_id.to_string(), "enclosure": url })),
            ))
            .await;
        assert_eq!(st_err, StatusCode::BAD_REQUEST);
        assert!(
            ctx.env
                .state
                .store()
                .load_pending(ctx.sub_id)
                .unwrap()
                .is_empty(),
            "failed admit must clean up unconfirmed pending row"
        );

        *ctx.srv.status_override.lock().unwrap() = 200;
        let (st_ok, _, b_ok) = ctx
            .env
            .send(req_json(
                "POST",
                "/api/v1/search/admit",
                Some(TOKEN),
                &[],
                Some(json!({ "subscribe_id": ctx.sub_id.to_string(), "enclosure": url })),
            ))
            .await;
        assert_ok(st_ok, &b_ok, StatusCode::OK);
        let pending = ctx.env.state.store().load_pending(ctx.sub_id).unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].1.submitted_at.is_some());

        let ctx_defer =
            setup_subscribe_env("The.Matrix.DeferDownload.1080p", "defer.torrent").await;
        enable_hooks_plugin(
            &ctx_defer.env,
            "org.example.admit-defer",
            &["download.before"],
        )
        .await;
        let (st_def, _, b_def) = ctx_defer
            .env
            .send(req_json(
                "POST",
                "/api/v1/search/admit",
                Some(TOKEN),
                &[],
                Some(json!({
                    "subscribe_id": ctx_defer.sub_id.to_string(),
                    "enclosure": ctx_defer.srv.url("defer.torrent")
                })),
            ))
            .await;
        assert_err(st_def, &b_def, StatusCode::CONFLICT, "plugin.deferred");
        assert!(
            ctx_defer
                .env
                .state
                .store()
                .load_pending(ctx_defer.sub_id)
                .unwrap()
                .is_empty(),
            "deferred admit must clean up unconfirmed pending row"
        );
    }

    struct UnknownAndHashDownloader {
        unknown_mode: AtomicBool,
        returned_hash: Mutex<String>,
    }

    impl Downloader for UnknownAndHashDownloader {
        fn submit_verified(
            &self,
            _payload: &SubmitPayload,
            _opts: &SubmitOptions,
        ) -> Result<ClientSubmitResult, DownloaderError> {
            if self.unknown_mode.load(Ordering::SeqCst) {
                Ok(ClientSubmitResult::UnknownOutcome {
                    reason: "network timeout".into(),
                    receipt: None,
                })
            } else {
                Ok(ClientSubmitResult::Added {
                    already_owned: false,
                    info_hash: self.returned_hash.lock().unwrap().clone(),
                    receipt: None,
                })
            }
        }
        fn completed_files(
            &self,
            _: &domain::Torrent,
        ) -> Result<Vec<std::path::PathBuf>, DownloaderError> {
            Ok(vec![])
        }
        fn task_snapshots(&self) -> Result<Vec<TaskSnapshot>, DownloaderError> {
            Ok(vec![])
        }
    }

    #[tokio::test]
    async fn manual_subscribe_run_persists_unknown_pending_and_submitted_hash() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let store = Arc::new(Store::open(dir.path().join("data")).unwrap());
        let srv = StubTorrentServer::start(minimal_torrent_bytes("The.Matrix.1999.1080p", 4096));
        let dl = Arc::new(UnknownAndHashDownloader {
            unknown_mode: AtomicBool::new(true),
            returned_hash: Mutex::new("0123456789abcdef0123456789abcdef01234567".into()),
        });
        let state = ApiState::new_arc_with_admin_password(
            store,
            TOKEN.into(),
            Some(ADMIN_PASS.into()),
            RegistrySnapshot::builtin().unwrap(),
            Arc::new(StubSearchFetcher {
                payload: nexus_row("The.Matrix.1999.1080p.BluRay", "unknown.torrent"),
            }),
            dl.clone(),
        )
        .unwrap()
        .with_plugin_http_policy_override(
            net_guard::TargetPolicy::production().with_test_loopback_socket(srv.addr),
        );
        let env = HttpEnv {
            _dir: dir,
            state: state.clone(),
            app: router(state),
            member_token: String::new(),
        };
        let (_site_id, sub_id) = seed_site_and_subscribe(&env, &srv.url("")).await;
        let (st, _, body) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/subscriptions/{sub_id}/run"),
                Some(TOKEN),
                &[],
                None,
            ))
            .await;
        assert_ok(st, &body, StatusCode::OK);
        let pending = env.state.store().load_pending(sub_id).unwrap();
        assert_eq!(pending.len(), 1, "Unknown run must persist pending row");
        assert!(pending[0].1.submitted_at.is_none());
        assert!(pending[0].1.downloader_id.is_some());

        let (_site2, sub2) = seed_site_and_subscribe(&env, &srv.url("")).await;
        dl.unknown_mode.store(false, Ordering::SeqCst);
        let (st2, _, b2) = env
            .send(req_json(
                "POST",
                &format!("/api/v1/subscriptions/{sub2}/run"),
                Some(TOKEN),
                &[],
                None,
            ))
            .await;
        assert_ok(st2, &b2, StatusCode::OK);
        let hashes = env.state.store().load_pending_info_hashes(sub2).unwrap();
        assert_eq!(
            hashes.get(&srv.url("unknown.torrent")).map(String::as_str),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
    }

    struct CountingSubmissionDl {
        calls: AtomicUsize,
    }

    impl Downloader for CountingSubmissionDl {
        fn submit_verified(
            &self,
            _payload: &SubmitPayload,
            _opts: &SubmitOptions,
        ) -> Result<ClientSubmitResult, DownloaderError> {
            let idx = self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ClientSubmitResult::Added {
                already_owned: false,
                info_hash: format!("{idx:040x}"),
                receipt: None,
            })
        }
        fn completed_files(
            &self,
            _: &domain::Torrent,
        ) -> Result<Vec<std::path::PathBuf>, DownloaderError> {
            Ok(vec![])
        }
        fn task_snapshots(&self) -> Result<Vec<TaskSnapshot>, DownloaderError> {
            Ok(vec![])
        }
    }

    fn read_full_http_request(s: &mut std::net::TcpStream) -> String {
        use std::io::Read;
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut header_end = None;
        let mut expected_total = None;
        while let Ok(n) = s.read(&mut chunk) {
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
            if header_end.is_none()
                && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
            {
                header_end = Some(pos + 4);
                let hdrs = String::from_utf8_lossy(&raw[..pos + 4]);
                let cl = hdrs
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim()
                            .eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                expected_total = Some(pos + 4 + cl);
            }
            if expected_total.is_some_and(|tot| raw.len() >= tot) {
                break;
            }
        }
        String::from_utf8_lossy(&raw).into_owned()
    }

    fn spawn_transmission_add_stub() -> (std::net::SocketAddr, Arc<AtomicUsize>) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let add_calls = Arc::new(AtomicUsize::new(0));
        let add_c = Arc::clone(&add_calls);
        std::thread::spawn(move || {
            while let Ok((mut s, _)) = listener.accept() {
                let req = read_full_http_request(&mut s);
                let body = if req.contains("torrent-add") {
                    add_c.fetch_add(1, Ordering::SeqCst);
                    r#"{"result":"success","arguments":{"torrent-added":{"hashString":"fedcba9876543210fedcba9876543210fedcba98"}}}"#
                } else if req.contains("torrent-get") {
                    r#"{"result":"success","arguments":{"torrents":[]}}"#
                } else {
                    r#"{"result":"success","arguments":{"rpc-version":17,"download-dir":"/downloads"}}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });
        (addr, add_calls)
    }

    #[tokio::test]
    async fn admit_persists_patched_downloader_id_and_http_idempotency_key_replays() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let store = Arc::new(Store::open(dir.path().join("data")).unwrap());
        let srv = StubTorrentServer::start(minimal_torrent_bytes("The.Matrix.1999.1080p", 4096));
        let dl = Arc::new(CountingSubmissionDl {
            calls: AtomicUsize::new(0),
        });
        let dl_b = DownloaderId::from_uuid(uuid::Uuid::from_u128(
            0xbbbb_bbbb_bbbb_4bbb_8bbb_bbbb_bbbb_bbbb,
        ));
        let title = format!("The.Matrix.1080p RetargetDl:{dl_b}");
        let state = ApiState::new_arc_with_admin_password(
            store,
            TOKEN.into(),
            Some(ADMIN_PASS.into()),
            RegistrySnapshot::builtin().unwrap(),
            Arc::new(StubSearchFetcher {
                payload: nexus_row(&title, "admit.torrent"),
            }),
            dl.clone(),
        )
        .unwrap()
        .with_plugin_http_policy_override(
            net_guard::TargetPolicy::production().with_test_loopback_socket(srv.addr),
        );
        let env = HttpEnv {
            _dir: dir,
            state: state.clone(),
            app: router(state),
            member_token: String::new(),
        };
        let (site_id, sub_id) = seed_site_and_subscribe(&env, &srv.url("")).await;
        let (tr_addr, tr_adds) = spawn_transmission_add_stub();
        env.state
            .store()
            .insert_downloader(&api::store::DownloaderRow {
                id: dl_b,
                name: "secondary-tr".into(),
                kind: "transmission".into(),
                url: format!("http://{tr_addr}/transmission/rpc"),
                username: None,
                password: None,
                api_key: None,
                category: None,
                path_maps: vec![],
                is_default: false,
                enabled: true,
            })
            .unwrap();
        enable_hooks_plugin(&env, "org.example.admit-retarget", &["download.before"]).await;

        let enc = srv.url("admit.torrent");
        let payload = json!({ "subscribe_id": sub_id.to_string(), "enclosure": enc });
        let hdr = [("idempotency-key", "k-admit-1")];
        let (st1, _, b1) = env
            .send(req_json(
                "POST",
                "/api/v1/search/admit",
                Some(TOKEN),
                &hdr,
                Some(payload.clone()),
            ))
            .await;
        assert_ok(st1, &b1, StatusCode::OK);
        let (st2, _, b2) = env
            .send(req_json(
                "POST",
                "/api/v1/search/admit",
                Some(TOKEN),
                &hdr,
                Some(payload),
            ))
            .await;
        assert_ok(st2, &b2, StatusCode::OK);
        assert_eq!(
            tr_adds.load(Ordering::SeqCst),
            1,
            "Idempotency-Key must replay admit"
        );
        let pending = env.state.store().load_pending(sub_id).unwrap();
        assert_eq!(pending[0].1.downloader_id, Some(dl_b));

        let sub_hdr = [("idempotency-key", "k-submit-1")];
        let sub_body = json!({ "download_url": srv.url("s.torrent"), "title": "Clean.1080p", "site_id": site_id.to_string() });
        let (ss1, _, bs1) = env
            .send(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &sub_hdr,
                Some(sub_body.clone()),
            ))
            .await;
        assert_ok(ss1, &bs1, StatusCode::OK);
        let (ss2, _, bs2) = env
            .send(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &sub_hdr,
                Some(sub_body),
            ))
            .await;
        assert_ok(ss2, &bs2, StatusCode::OK);
        assert_eq!(
            dl.calls.load(Ordering::SeqCst),
            1,
            "Idempotency-Key must replay manual submit"
        );
    }

    #[tokio::test]
    async fn manual_submit_strips_nil_sentinel_and_preserves_retargeted_downloader_on_replay() {
        let ctx = setup_subscribe_env("The.Matrix.1999.1080p", "nil-check.torrent").await;
        let nil_body = json!({
            "download_url": ctx.srv.url("nil-check.torrent"),
            "title": "The.Matrix.1999.1080p",
            "site_id": ctx.site_id.to_string(),
            "subscribe_id": ctx.sub_id.to_string(),
            "category": "movies"
        });
        let (st_nil, _, b_nil) = ctx
            .env
            .send(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &[],
                Some(nil_body),
            ))
            .await;
        assert_ok(st_nil, &b_nil, StatusCode::OK);
        let prefs_raw = ctx
            .env
            .state
            .store()
            .get_setting("download.target_prefs")
            .unwrap()
            .unwrap();
        let prefs: serde_json::Value = serde_json::from_str(&prefs_raw).unwrap();
        assert!(prefs["movies"]["downloader_id"].is_null(), "{prefs}");
        let pending = ctx.env.state.store().load_pending(ctx.sub_id).unwrap();
        assert_eq!(
            pending[0].1.downloader_id,
            Some(DownloaderId::from_uuid(uuid::Uuid::nil()))
        );

        let (dl_a, dl_b) = (DownloaderId::new(), DownloaderId::new());
        let (addr_a, _) = spawn_tr_add_stub("5555555555555555555555555555555555555555");
        let (addr_b, adds_b) = spawn_tr_add_stub("6666666666666666666666666666666666666666");
        for (id, name, addr, is_default) in [
            (dl_a, "def-a", addr_a, true),
            (dl_b, "sec-b", addr_b, false),
        ] {
            ctx.env
                .state
                .store()
                .insert_downloader(&api::store::DownloaderRow {
                    id,
                    name: name.into(),
                    kind: "transmission".into(),
                    url: format!("http://{addr}/transmission/rpc"),
                    username: None,
                    password: None,
                    api_key: None,
                    category: None,
                    path_maps: vec![],
                    is_default,
                    enabled: true,
                })
                .unwrap();
        }
        let run_uri = format!("/api/v1/subscriptions/{}/run", ctx.sub_id);
        let (st_run, _, b_run) = ctx
            .env
            .send(req_json("POST", &run_uri, Some(TOKEN), &[], None))
            .await;
        assert_ok(st_run, &b_run, StatusCode::OK);

        enable_hooks_plugin(
            &ctx.env,
            "org.example.replay-retarget",
            &["download.before"],
        )
        .await;
        let body = json!({
            "download_url": ctx.srv.url("replay-cat.torrent"),
            "title": format!("Clean.2160p RetargetDl:{dl_b}"),
            "site_id": ctx.site_id.to_string(),
            "category": "uhd"
        });
        for _ in 0..2 {
            let (st, _, b) = ctx
                .env
                .send(req_json(
                    "POST",
                    "/api/v1/downloaders/submit",
                    Some(TOKEN),
                    &[("idempotency-key", "idem-cat-retarget")],
                    Some(body.clone()),
                ))
                .await;
            assert_ok(st, &b, StatusCode::OK);
        }
        assert_eq!(adds_b.load(Ordering::SeqCst), 1);
        let raw2 = ctx
            .env
            .state
            .store()
            .get_setting("download.target_prefs")
            .unwrap()
            .unwrap();
        let prefs_after: serde_json::Value = serde_json::from_str(&raw2).unwrap();
        assert_eq!(
            prefs_after["uhd"]["downloader_id"].as_str(),
            Some(dl_b.to_string().as_str())
        );
    }
}
#[path = "subscribe_hooks_and_admit/support.rs"]
mod support;

use std::sync::atomic::Ordering;

use axum::http::StatusCode;
use plugin_http_support::{TOKEN, assert_ok, req_json};
use serde_json::json;
use store::{RecordSubscribeDeferInput, SubscribeDeferState};
use support::{enable_hooks_plugin, setup_subscribe_env};

async fn assert_activities_have_hooks_and_invalidated_defer(
    env: &plugin_http_support::HttpEnv,
    sub_id: domain::SubscribeId,
) {
    api::drain_plugin_events_for_test(&env.state, store::unix_now_ms().unwrap()).await;
    let (st_act, _, b_act) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/subscriptions/{sub_id}/activities"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let act_data = assert_ok(st_act, &b_act, StatusCode::OK);
    let items = act_data["items"].as_array().unwrap();
    assert!(!b_act.to_string().contains("secret-abc"));
    let hook_kinds: Vec<&str> = items
        .iter()
        .filter(|i| i["type"].as_str() == Some("hook_trace"))
        .filter_map(|i| i["kind"].as_str())
        .collect();
    for expected in [
        "subscribe.score",
        "subscribe.select",
        "download.before",
        "download.after",
    ] {
        assert!(
            hook_kinds.contains(&expected),
            "missing {expected} in {hook_kinds:?}"
        );
    }
    assert!(
        items
            .iter()
            .any(|i| i["type"].as_str() == Some("deferred_candidate")
                && i["status"].as_str() == Some("invalidated"))
    );
}

#[tokio::test]
async fn subscribe_hooks_defers_policy_revision_and_activities_trace() {
    let ctx = setup_subscribe_env("The.Matrix.1999.1080p.BluRay.x264", "matrix.torrent").await;
    enable_hooks_plugin(
        &ctx.env,
        "org.example.sub-hooks",
        &[
            "subscribe.score",
            "subscribe.select",
            "download.before",
            "download.after",
        ],
    )
    .await;

    let (st_run, _, b_run) = ctx
        .env
        .send(req_json(
            "POST",
            &format!("/api/v1/subscriptions/{}/run", ctx.sub_id),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_ok(st_run, &b_run, StatusCode::OK);
    assert!(ctx.guard_checked.load(Ordering::SeqCst));
    assert_eq!(
        ctx.dl.inner.submitted()[0].options.save_path.as_deref(),
        Some("plugins/demo")
    );

    let binding = ctx
        .env
        .state
        .store()
        .subscribe_policy_binding(ctx.sub_id)
        .unwrap()
        .unwrap();
    ctx.env
        .state
        .store()
        .record_subscribe_defer(&RecordSubscribeDeferInput {
            defer_id: uuid::Uuid::new_v4().to_string(),
            subscribe_id: ctx.sub_id,
            subscribe_generation: binding.jobs_sync_generation,
            policy_revision: binding.policy_revision,
            enclosure: "https://pt.example/d.torrent?passkey=secret-abc".into(),
            info_hash: None,
            plugin_id: Some("org.example.sub-hooks".into()),
            hook_id: "download.before".into(),
            reason: "rate limit passkey=secret-abc".into(),
            next_retry_at: 0,
            now_utc: 100,
        })
        .unwrap();

    let (st_patch, _, b_patch) = ctx
        .env
        .send(req_json(
            "PATCH",
            &format!("/api/v1/subscriptions/{}", ctx.sub_id),
            Some(TOKEN),
            &[],
            Some(json!({ "search_interval_secs": 1800 })),
        ))
        .await;
    assert_ok(st_patch, &b_patch, StatusCode::OK);
    let binding_after = ctx
        .env
        .state
        .store()
        .subscribe_policy_binding(ctx.sub_id)
        .unwrap()
        .unwrap();
    assert!(binding_after.policy_revision > binding.policy_revision);
    assert_eq!(
        ctx.env
            .state
            .store()
            .list_subscribe_defers(ctx.sub_id, 10)
            .unwrap()[0]
            .state,
        SubscribeDeferState::Invalidated
    );

    assert_activities_have_hooks_and_invalidated_defer(&ctx.env, ctx.sub_id).await;
}

#[tokio::test]
async fn search_admit_and_downloaders_submit_route_through_download_service() {
    let ctx = setup_subscribe_env("The.Matrix.1999.1080p.BluRay.x264", "admit.torrent").await;
    let admit_url = ctx.srv.url("admit.torrent");
    let submit_url = ctx.srv.url("submit.torrent");

    let (st_adm, _, b_adm) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/search/admit",
            Some(TOKEN),
            &[],
            Some(json!({
                "subscribe_id": ctx.sub_id.to_string(),
                "enclosure": admit_url
            })),
        ))
        .await;
    assert_ok(st_adm, &b_adm, StatusCode::OK);
    assert!(ctx.guard_checked.load(Ordering::SeqCst));
    assert_eq!(ctx.dl.inner.submitted().len(), 1);

    let (st_sub, _, b_sub) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[],
            Some(json!({
                "download_url": submit_url,
                "title": "The.Matrix.1999.2160p.WEB-DL",
                "site_id": ctx.site_id.to_string(),
                "subscribe_id": ctx.sub_id.to_string(),
                "force": true
            })),
        ))
        .await;
    assert_ok(st_sub, &b_sub, StatusCode::OK);
    assert_eq!(ctx.dl.inner.submitted().len(), 2);
}

#[tokio::test]
async fn failed_patch_preserves_defer() {
    let ctx = setup_subscribe_env("The.Matrix.1999.1080p.BluRay.x264", "matrix.torrent").await;
    let store = ctx.env.state.store();
    let binding = store.subscribe_policy_binding(ctx.sub_id).unwrap().unwrap();
    let now = api::job_loop::unix_now();
    let enclosure = ctx.srv.url("matrix.torrent");
    store
        .record_subscribe_defer(&RecordSubscribeDeferInput {
            defer_id: uuid::Uuid::new_v4().to_string(),
            subscribe_id: ctx.sub_id,
            subscribe_generation: binding.jobs_sync_generation.clone(),
            policy_revision: binding.policy_revision,
            enclosure: enclosure.clone(),
            info_hash: None,
            plugin_id: None,
            hook_id: "subscribe.select".into(),
            reason: "defer one hour".into(),
            next_retry_at: now + 3600,
            now_utc: now,
        })
        .unwrap();
    let route = format!("/api/v1/subscriptions/{}", ctx.sub_id);
    let run = || {
        ctx.env.send(req_json(
            "POST",
            &format!("{route}/run"),
            Some(TOKEN),
            &[],
            None,
        ))
    };
    let (status, _, b) = run().await;
    assert_eq!(status, StatusCode::OK, "{b}");
    assert!(ctx.dl.inner.submitted().is_empty(), "control {b}");
    let jobs = rusqlite::Connection::open(ctx.env._dir.path().join("data/jobs.db")).unwrap();
    jobs.execute_batch(
        "CREATE TRIGGER fail_pause BEFORE UPDATE OF enabled ON job_defs
         WHEN NEW.kind='subscribe_search' AND NEW.enabled=0
         BEGIN SELECT RAISE(ABORT,'synthetic Jobs failure'); END",
    )
    .unwrap();
    let (status, _, body) = ctx
        .env
        .send(req_json(
            "PATCH",
            &route,
            Some(TOKEN),
            &[],
            Some(json!({"tracking_state":"paused"})),
        ))
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    jobs.execute_batch("DROP TRIGGER fail_pause").unwrap();
    assert_eq!(
        store
            .get_subscribe(ctx.sub_id)
            .unwrap()
            .unwrap()
            .tracking_state,
        "active"
    );
    let saved = store
        .get_subscribe_defer(ctx.sub_id, &enclosure)
        .unwrap()
        .unwrap();
    let current = store.subscribe_policy_binding(ctx.sub_id).unwrap().unwrap();
    let (status, _, b) = run().await;
    assert_eq!(status, StatusCode::OK, "{b}");
    assert_eq!(
        ctx.dl.inner.submitted().len(),
        0,
        "deferred candidate submitted early"
    );
    assert_eq!(saved.state, SubscribeDeferState::Deferred);
    assert_eq!(saved.policy_revision, current.policy_revision);
    assert_eq!(saved.next_retry_at, now + 3600);
}

#[tokio::test]
async fn failed_patch_preserves_rejected_and_policy_edit_still_invalidates() {
    let ctx = setup_subscribe_env("The.Matrix.1999.1080p.BluRay.x264", "matrix.torrent").await;
    let store = ctx.env.state.store();
    let binding = store.subscribe_policy_binding(ctx.sub_id).unwrap().unwrap();
    let now = api::job_loop::unix_now();
    let enclosure = ctx.srv.url("matrix.torrent");
    // 10 defer attempts followed by 11th -> rejected.
    for attempt in 1..=10 {
        let _ = store.record_subscribe_defer(&RecordSubscribeDeferInput {
            defer_id: uuid::Uuid::new_v4().to_string(),
            subscribe_id: ctx.sub_id,
            subscribe_generation: binding.jobs_sync_generation.clone(),
            policy_revision: binding.policy_revision,
            enclosure: enclosure.clone(),
            info_hash: None,
            plugin_id: None,
            hook_id: "subscribe.select".into(),
            reason: format!("attempt {attempt}"),
            next_retry_at: now + 3600,
            now_utc: now,
        });
    }
    let err = store
        .record_subscribe_defer(&RecordSubscribeDeferInput {
            defer_id: uuid::Uuid::new_v4().to_string(),
            subscribe_id: ctx.sub_id,
            subscribe_generation: binding.jobs_sync_generation.clone(),
            policy_revision: binding.policy_revision,
            enclosure: enclosure.clone(),
            info_hash: None,
            plugin_id: None,
            hook_id: "subscribe.select".into(),
            reason: "attempt 11".into(),
            next_retry_at: now + 3600,
            now_utc: now,
        })
        .unwrap();
    assert_eq!(err.state, SubscribeDeferState::Rejected);

    let route = format!("/api/v1/subscriptions/{}", ctx.sub_id);
    let jobs = rusqlite::Connection::open(ctx.env._dir.path().join("data/jobs.db")).unwrap();
    jobs.execute_batch(
        "CREATE TRIGGER fail_pause BEFORE UPDATE OF enabled ON job_defs
         WHEN NEW.kind='subscribe_search' AND NEW.enabled=0
         BEGIN SELECT RAISE(ABORT,'synthetic Jobs failure'); END",
    )
    .unwrap();
    let (status, _, body) = ctx
        .env
        .send(req_json(
            "PATCH",
            &route,
            Some(TOKEN),
            &[],
            Some(json!({"tracking_state":"paused"})),
        ))
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    jobs.execute_batch("DROP TRIGGER fail_pause").unwrap();
    let saved = store
        .get_subscribe_defer(ctx.sub_id, &enclosure)
        .unwrap()
        .unwrap();
    let current = store.subscribe_policy_binding(ctx.sub_id).unwrap().unwrap();
    assert_eq!(saved.state, SubscribeDeferState::Rejected);
    assert_eq!(saved.policy_revision, current.policy_revision);
    let (status, _, b) = ctx
        .env
        .send(req_json(
            "POST",
            &format!("{route}/run"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{b}");
    assert_eq!(ctx.dl.inner.submitted().len(), 0);

    // Successful policy edit still invalidates old decisions.
    let (status, _, body) = ctx
        .env
        .send(req_json(
            "PATCH",
            &route,
            Some(TOKEN),
            &[],
            Some(json!({"search_interval_secs":3600})),
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let after_edit = store
        .get_subscribe_defer(ctx.sub_id, &enclosure)
        .unwrap()
        .unwrap();
    let after_binding = store.subscribe_policy_binding(ctx.sub_id).unwrap().unwrap();
    assert_ne!(after_edit.policy_revision, after_binding.policy_revision);
}

#[tokio::test]
async fn rollback_subscribe_edit_fails_on_defer_cas_conflict_and_expired_defer_reevaluates() {
    let ctx = setup_subscribe_env("The.Matrix.1999.1080p.BluRay.x264", "matrix.torrent").await;
    let store = ctx.env.state.store();
    let binding = store.subscribe_policy_binding(ctx.sub_id).unwrap().unwrap();
    let now = api::job_loop::unix_now();
    let enclosure = ctx.srv.url("matrix.torrent");
    store
        .record_subscribe_defer(&RecordSubscribeDeferInput {
            defer_id: uuid::Uuid::new_v4().to_string(),
            subscribe_id: ctx.sub_id,
            subscribe_generation: binding.jobs_sync_generation.clone(),
            policy_revision: binding.policy_revision,
            enclosure: enclosure.clone(),
            info_hash: None,
            plugin_id: None,
            hook_id: "subscribe.select".into(),
            reason: "short defer".into(),
            next_retry_at: now - 1,
            now_utc: now - 10,
        })
        .unwrap();
    // Simulate concurrent modification to the deferred row before rollback runs.
    let mut sub = store.get_subscribe(ctx.sub_id).unwrap().unwrap();
    sub.tracking_state = "paused".into();
    let edit = store.update_nonoverlapping_subscribe(&sub, None).unwrap();
    let db = rusqlite::Connection::open(ctx.env._dir.path().join("data/subscribe.db")).unwrap();
    db.execute(
        "UPDATE subscribe_deferred_candidates SET revision = revision + 1 WHERE subscribe_id = ?1",
        [ctx.sub_id.to_string()],
    )
    .unwrap();
    let err = store.rollback_subscribe_edit(&edit).unwrap_err();
    assert!(
        matches!(err, store::StoreError::Conflict(_)),
        "expected Conflict on CAS mismatch, got {err:?}"
    );
    // Subscription must remain at paused (tx rolled back atomically).
    assert_eq!(
        store
            .get_subscribe(ctx.sub_id)
            .unwrap()
            .unwrap()
            .tracking_state,
        "paused"
    );

    // Expired candidate on an active subscription is re-evaluated normally.
    sub.tracking_state = "active".into();
    store.update_nonoverlapping_subscribe(&sub, None).unwrap();
    let b2 = store.subscribe_policy_binding(ctx.sub_id).unwrap().unwrap();
    store
        .record_subscribe_defer(&RecordSubscribeDeferInput {
            defer_id: uuid::Uuid::new_v4().to_string(),
            subscribe_id: ctx.sub_id,
            subscribe_generation: b2.jobs_sync_generation,
            policy_revision: b2.policy_revision,
            enclosure,
            info_hash: None,
            plugin_id: None,
            hook_id: "subscribe.select".into(),
            reason: "expired defer".into(),
            next_retry_at: now - 1,
            now_utc: now - 10,
        })
        .unwrap();
    let route = format!("/api/v1/subscriptions/{}", ctx.sub_id);
    let (status, _, body) = ctx
        .env
        .send(req_json(
            "POST",
            &format!("{route}/run"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(ctx.dl.inner.submitted().len(), 1);
}
