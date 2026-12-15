use axum::http::StatusCode;
use domain::DownloaderId;
use downloader::PathMap;
use serde_json::{Value, json};

use super::super::super::plugin_http_support::{HttpEnv, TOKEN, assert_err, assert_ok, req_json};
use super::super::super::support::{
    StubTorrentServer, minimal_torrent_bytes, seed_site_and_subscribe,
};
use super::get_target_prefs;

struct EmptyFetcher;

impl indexer::Fetcher for EmptyFetcher {
    fn fetch(&self, _req: &indexer::FetchRequest) -> Result<String, indexer::IndexerError> {
        Ok("<table></table>".into())
    }
}

fn open_auto_route_env(
    data_dir: &std::path::Path,
    dl: &std::sync::Arc<downloader::MemoryDownloader>,
    policy: &net_guard::TargetPolicy,
) -> HttpEnv {
    let store = std::sync::Arc::new(api::Store::open(data_dir).unwrap());
    let state = api::ApiState::new_arc(
        store,
        TOKEN.into(),
        indexer::RegistrySnapshot::builtin().unwrap(),
        std::sync::Arc::new(EmptyFetcher),
        std::sync::Arc::clone(dl) as std::sync::Arc<dyn downloader::Downloader>,
    )
    .unwrap()
    .with_plugin_http_policy_override(policy.clone());
    let app = api::router(state.clone());
    HttpEnv {
        _dir: tempfile::tempdir_in("/tmp").unwrap(),
        app,
        state,
        member_token: String::new(),
    }
}

async fn create_member_token(env: &HttpEnv) -> String {
    let (st_c, _, bc) = env
        .send(req_json(
            "POST",
            "/api/v1/users",
            Some(TOKEN),
            &[],
            Some(json!({
                "login": "r21-other-member",
                "password": "member-password-123",
            })),
        ))
        .await;
    assert_ok(st_c, &bc, StatusCode::CREATED);
    let (st_l, _, bl) = env
        .send(req_json(
            "POST",
            "/api/v1/auth/login",
            None,
            &[],
            Some(json!({
                "username": "r21-other-member",
                "password": "member-password-123",
            })),
        ))
        .await;
    let data = assert_ok(st_l, &bl, StatusCode::OK);
    data["token"].as_str().unwrap().to_string()
}

#[allow(clippy::too_many_arguments)]
async fn assert_disabled_replays_and_guards(
    env: &HttpEnv,
    dl: &downloader::MemoryDownloader,
    sub_body: &Value,
    nosub_body: &Value,
    expected_sub_data: &Value,
    expected_nosub_data: &Value,
    expected_pref: &Value,
    member_token: &str,
    label: &str,
) {
    let (st_sub, _, b_sub) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r21-auto-sub")],
            Some(sub_body.clone()),
        ))
        .await;
    let d_sub = assert_ok(st_sub, &b_sub, StatusCode::OK);
    assert_eq!(&d_sub, expected_sub_data, "{label}: sub replay response");

    let (st_nosub, _, b_nosub) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r21-auto-nosub")],
            Some(nosub_body.clone()),
        ))
        .await;
    let d_nosub = assert_ok(st_nosub, &b_nosub, StatusCode::OK);
    assert_eq!(
        &d_nosub, expected_nosub_data,
        "{label}: nosub replay response"
    );
    assert_eq!(dl.submitted().len(), 2, "{label}: zero new remote tasks");
    assert_eq!(
        &get_target_prefs(env).await["movies"],
        expected_pref,
        "{label}: target_prefs and updated_at must stay unchanged"
    );

    // New key with all downloaders disabled -> 400 downloader.missing.
    let (st_new, _, b_new) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r21-auto-new-key")],
            Some(nosub_body.clone()),
        ))
        .await;
    assert_err(
        st_new,
        &b_new,
        StatusCode::BAD_REQUEST,
        "downloader.missing",
    );

    // Same key with changed payload -> idempotency conflict.
    let mut mutated = sub_body.clone();
    mutated["save_path"] = json!("/media/movies-changed");
    let (st_mut, _, b_mut) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r21-auto-sub")],
            Some(mutated),
        ))
        .await;
    assert_err(
        st_mut,
        &b_mut,
        StatusCode::BAD_REQUEST,
        "downloader.add_failed",
    );

    // Another user requesting the subscription must still get 403 auth.forbidden.
    let (st_forbid, _, b_forbid) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(member_token),
            &[("idempotency-key", "r21-auto-sub")],
            Some(sub_body.clone()),
        ))
        .await;
    assert_err(
        st_forbid,
        &b_forbid,
        StatusCode::FORBIDDEN,
        "auth.forbidden",
    );
    assert_eq!(
        dl.submitted().len(),
        2,
        "{label}: still 2 tasks after guards"
    );
}

#[tokio::test]
async fn auto_route_replay_after_last_downloader_is_disabled() {
    let title = "The.Matrix.1999.1080p.BluRay.x264";
    let srv = StubTorrentServer::start(minimal_torrent_bytes(title, 4096));
    let dl = std::sync::Arc::new(downloader::MemoryDownloader::new(
        tempfile::tempdir_in("/tmp").unwrap().keep(),
    ));
    let policy = net_guard::TargetPolicy::production().with_test_loopback_socket(srv.addr);
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let data_dir = dir.path().join("data");
    let env = open_auto_route_env(&data_dir, &dl, &policy);
    let (site_id, sub_id) = seed_site_and_subscribe(&env, &srv.url("")).await;
    let member_token = create_member_token(&env).await;

    let dl_id = DownloaderId::new();
    env.state
        .store()
        .insert_downloader(&store::DownloaderRow {
            id: dl_id,
            name: "AutoRouteDefault".into(),
            kind: "qbittorrent".into(),
            url: "http://127.0.0.1:9999".into(),
            username: None,
            password: None,
            api_key: None,
            category: None,
            path_maps: vec![PathMap::new("/media/movies", "/downloads/movies")],
            is_default: true,
            enabled: true,
        })
        .unwrap();

    let sub_body = json!({
        "subscribe_id": sub_id.to_string(),
        "download_url": srv.url("auto-sub.torrent"),
        "title": title,
        "site_id": site_id.to_string(),
        "category": "movies",
        "save_path": "/media/movies",
        "auto_route": true,
    });
    let nosub_body = json!({
        "download_url": srv.url("submit-auto-nosub.torrent"),
        "title": "The.Matrix.1999.2160p",
        "site_id": site_id.to_string(),
        "category": "movies",
        "save_path": "/media/movies",
        "auto_route": true,
    });

    let (st1, _, b1) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r21-auto-sub")],
            Some(sub_body.clone()),
        ))
        .await;
    let first_sub_data = assert_ok(st1, &b1, StatusCode::OK);
    assert_eq!(first_sub_data["save_path"], "/media/movies");

    let (st2, _, b2) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r21-auto-nosub")],
            Some(nosub_body.clone()),
        ))
        .await;
    let first_nosub_data = assert_ok(st2, &b2, StatusCode::OK);
    assert_eq!(first_nosub_data["save_path"], "/media/movies");
    assert_eq!(dl.submitted().len(), 2);
    let expected_pref = get_target_prefs(&env).await["movies"].clone();
    assert_eq!(expected_pref["save_path"], "/media/movies");
    assert!(expected_pref["updated_at"].is_string());

    // Disable the only downloader.
    assert!(
        env.state
            .store()
            .set_downloader_enabled(dl_id, false)
            .unwrap()
    );
    assert!(env.state.store().default_downloader().unwrap().is_none());
    assert_eq!(env.state.store().load_pending(sub_id).unwrap().len(), 1);

    assert_disabled_replays_and_guards(
        &env,
        &dl,
        &sub_body,
        &nosub_body,
        &first_sub_data,
        &first_nosub_data,
        &expected_pref,
        &member_token,
        "live-disabled",
    )
    .await;

    // Reopen Store and verify replays + guards persist across restart.
    drop(env);
    let restarted = open_auto_route_env(&data_dir, &dl, &policy);
    assert_disabled_replays_and_guards(
        &restarted,
        &dl,
        &sub_body,
        &nosub_body,
        &first_sub_data,
        &first_nosub_data,
        &expected_pref,
        &member_token,
        "reopened-disabled",
    )
    .await;
}

async fn seed_tv_subscribe_for_range_replay(
    env: &HttpEnv,
    base_url: &str,
) -> (domain::SiteId, domain::SubscribeId, DownloaderId) {
    let site_id = domain::SiteId::new();
    env.state
        .store()
        .insert_site(&domain::Site {
            id: site_id,
            name: "RangeTestSite".into(),
            url: base_url.into(),
            profile_id: "demo".into(),
            cookie: Some("uid=1; pass=abc".into()),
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
    let dl_id = DownloaderId::new();
    env.state
        .store()
        .insert_downloader(&store::DownloaderRow {
            id: dl_id,
            name: "RangeDl".into(),
            kind: "qbittorrent".into(),
            url: "http://127.0.0.1:9998".into(),
            username: None,
            password: None,
            api_key: None,
            category: None,
            path_maps: vec![PathMap::new("/media/tv", "/downloads/tv")],
            is_default: true,
            enabled: true,
        })
        .unwrap();
    let (st_rs, _, b_rs) = env
        .send(req_json(
            "POST",
            "/api/v1/rule-sets",
            Some(TOKEN),
            &[],
            Some(json!({
                "name": "TvRule",
                "atoms": [{ "kind": "title_match", "value": "Severance", "priority": 80 }]
            })),
        ))
        .await;
    let rs = assert_ok(st_rs, &b_rs, StatusCode::CREATED);
    let (st_sub, _, b_sub) = env
        .send(req_json(
            "POST",
            "/api/v1/subscriptions",
            Some(TOKEN),
            &[],
            Some(json!({
                "media": {
                    "kind": "tv",
                    "title": "Severance",
                    "original_title": "Severance",
                    "year": 2022
                },
                "coverage": {
                    "kind": "tv",
                    "season": 1,
                    "episode_from": 1,
                    "episode_to": null
                },
                "fetch_mode": "search",
                "filter_id": rs["id"].as_str().unwrap()
            })),
        ))
        .await;
    let sub = assert_ok(st_sub, &b_sub, StatusCode::CREATED);
    (site_id, sub["id"].as_str().unwrap().parse().unwrap(), dl_id)
}

#[tokio::test]
async fn replay_after_subscribe_range_narrowed_returns_original_receipt_and_guards_new_writes() {
    let ep1_title = "Severance.S01E01.1080p.WEB-DL.x264";
    let ep2_title = "Severance.S01E02.1080p.WEB-DL.x264";
    let srv = StubTorrentServer::start(minimal_torrent_bytes(ep1_title, 4096));
    let dl = std::sync::Arc::new(downloader::MemoryDownloader::new(
        tempfile::tempdir_in("/tmp").unwrap().keep(),
    ));
    let policy = net_guard::TargetPolicy::production().with_test_loopback_socket(srv.addr);
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let env = open_auto_route_env(&dir.path().join("data"), &dl, &policy);
    let (site_id, sub_id, _dl_id) = seed_tv_subscribe_for_range_replay(&env, &srv.url("")).await;
    let member_token = create_member_token(&env).await;

    let ep1_body = json!({
        "subscribe_id": sub_id.to_string(),
        "download_url": srv.url("ep1.torrent"),
        "title": ep1_title,
        "site_id": site_id.to_string(),
        "category": "tv",
        "save_path": "/media/tv",
    });
    let ep2_body = json!({
        "subscribe_id": sub_id.to_string(),
        "download_url": srv.url("submit-ep2.torrent"),
        "title": ep2_title,
        "site_id": site_id.to_string(),
        "category": "tv",
        "save_path": "/media/tv",
    });

    // Initial submissions for E01 (K1) and E02 (K2).
    let (st1, _, b1) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r22-range-e01")],
            Some(ep1_body.clone()),
        ))
        .await;
    let first_ep1 = assert_ok(st1, &b1, StatusCode::OK);
    let (st2, _, b2) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r22-range-e02")],
            Some(ep2_body.clone()),
        ))
        .await;
    let first_ep2 = assert_ok(st2, &b2, StatusCode::OK);
    assert_eq!(dl.submitted().len(), 2);
    assert_eq!(env.state.store().load_pending(sub_id).unwrap().len(), 2);

    let sub_row = env.state.store().get_subscribe(sub_id).unwrap().unwrap();
    let subject = format!("user:{}", sub_row.user_id);
    let op1_before = env
        .state
        .store()
        .get_download_operation_by_idempotency(&subject, "manual-http:r22-range-e01")
        .unwrap()
        .unwrap();

    // Narrow subscription range via real PATCH from E01.. to E02...
    let (st_patch, _, b_patch) = env
        .send(req_json(
            "PATCH",
            &format!("/api/v1/subscriptions/{sub_id}"),
            Some(TOKEN),
            &[],
            Some(json!({
                "coverage": {
                    "kind": "tv",
                    "season": 1,
                    "episode_from": 2,
                    "episode_to": null
                }
            })),
        ))
        .await;
    assert_ok(st_patch, &b_patch, StatusCode::OK);

    // 1. Replay K1 with existing pending present -> must return original 200 receipt,
    //    keep same operation_id and remote task count.
    let (st_r1, _, b_r1) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r22-range-e01")],
            Some(ep1_body.clone()),
        ))
        .await;
    assert_eq!(assert_ok(st_r1, &b_r1, StatusCode::OK), first_ep1);
    assert_eq!(dl.submitted().len(), 2);
    let op1_after = env
        .state
        .store()
        .get_download_operation_by_idempotency(&subject, "manual-http:r22-range-e01")
        .unwrap()
        .unwrap();
    assert_eq!(op1_after.operation_id, op1_before.operation_id);
    assert_eq!(env.state.store().load_pending(sub_id).unwrap().len(), 2);

    // 2. Clear pending rows -> replaying out-of-range K1 returns 200 and leaves pending at 0,
    //    while replaying in-range K2 returns 200 and recovers K2's pending row.
    assert_cleared_pending_and_guards(
        &env,
        &dl,
        sub_id,
        &srv,
        &ep1_body,
        &ep2_body,
        &first_ep1,
        &first_ep2,
        &member_token,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn assert_cleared_pending_and_guards(
    env: &HttpEnv,
    dl: &downloader::MemoryDownloader,
    sub_id: domain::SubscribeId,
    srv: &StubTorrentServer,
    ep1_body: &Value,
    ep2_body: &Value,
    first_ep1: &Value,
    first_ep2: &Value,
    member_token: &str,
) {
    env.state
        .store()
        .delete_pending(sub_id, &srv.url("ep1.torrent"))
        .unwrap();
    env.state
        .store()
        .delete_pending(sub_id, &srv.url("submit-ep2.torrent"))
        .unwrap();
    assert_eq!(env.state.store().load_pending(sub_id).unwrap().len(), 0);

    let (st_r1_cleared, _, b_r1_cleared) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r22-range-e01")],
            Some(ep1_body.clone()),
        ))
        .await;
    assert_eq!(
        assert_ok(st_r1_cleared, &b_r1_cleared, StatusCode::OK),
        *first_ep1
    );
    assert_eq!(
        env.state.store().load_pending(sub_id).unwrap().len(),
        0,
        "out-of-range replay must NOT recreate cleared pending"
    );

    let (st_r2_cleared, _, b_r2_cleared) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r22-range-e02")],
            Some(ep2_body.clone()),
        ))
        .await;
    assert_eq!(
        assert_ok(st_r2_cleared, &b_r2_cleared, StatusCode::OK),
        *first_ep2
    );
    let recovered = env.state.store().load_pending(sub_id).unwrap();
    assert_eq!(
        recovered.len(),
        1,
        "in-range replay must recover cleared pending"
    );
    assert_eq!(
        recovered[0].1.torrent.enclosure,
        srv.url("submit-ep2.torrent")
    );
    assert_eq!(dl.submitted().len(), 2);

    // 3. Guards: new key for E01 -> 400 subscribe.torrent_mismatch; same key with mutated
    //    payload -> idempotency conflict; unauthorized account -> 403 auth.forbidden.
    let (st_new, _, b_new) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r22-range-e01-new")],
            Some(ep1_body.clone()),
        ))
        .await;
    assert_err(
        st_new,
        &b_new,
        StatusCode::BAD_REQUEST,
        "subscribe.torrent_mismatch",
    );

    let mut mutated = ep1_body.clone();
    mutated["save_path"] = json!("/media/tv-changed");
    let (st_mut, _, b_mut) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r22-range-e01")],
            Some(mutated),
        ))
        .await;
    assert_err(
        st_mut,
        &b_mut,
        StatusCode::BAD_REQUEST,
        "downloader.add_failed",
    );

    let (st_forbid, _, b_forbid) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(member_token),
            &[("idempotency-key", "r22-range-e01")],
            Some(ep1_body.clone()),
        ))
        .await;
    assert_err(
        st_forbid,
        &b_forbid,
        StatusCode::FORBIDDEN,
        "auth.forbidden",
    );
    assert_eq!(dl.submitted().len(), 2);
}
