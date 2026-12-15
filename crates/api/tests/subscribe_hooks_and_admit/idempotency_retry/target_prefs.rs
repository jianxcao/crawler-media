#[path = "auto_route_replay.rs"]
mod auto_route_replay;

use std::sync::atomic::Ordering;

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::super::plugin_http_support::{HttpEnv, TOKEN, assert_err, assert_ok, req_json};
use super::super::support::{
    StubTorrentServer, minimal_torrent_bytes, seed_site_and_subscribe, setup_subscribe_env,
};
use super::{ReleaseGuard, make_barrier_env};

async fn get_target_prefs(env: &HttpEnv) -> Value {
    let (st, _, body) = env
        .send(req_json(
            "GET",
            "/api/v1/downloaders/target-prefs",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_ok(st, &body, StatusCode::OK)
}

#[tokio::test]
async fn manual_replay_preserves_latest_target_prefs() {
    let ctx = setup_subscribe_env("The.Matrix.1999.1080p.BluRay.x264", "pref-a.torrent").await;
    let url_a = ctx.srv.url("pref-a.torrent");
    let url_b = ctx.srv.url("submit-pref-b.torrent");

    let body_a = json!({
        "download_url": url_a,
        "title": "The.Matrix.1999.1080p",
        "site_id": ctx.site_id.to_string(),
        "category": "movies",
        "save_path": "/old",
    });
    let body_b = json!({
        "download_url": url_b,
        "title": "The.Matrix.1999.2160p",
        "site_id": ctx.site_id.to_string(),
        "category": "movies",
        "save_path": "/new",
    });

    let (st_a, _, ba) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r16-pref-a")],
            Some(body_a.clone()),
        ))
        .await;
    assert_ok(st_a, &ba, StatusCode::OK);
    assert_eq!(
        get_target_prefs(&ctx.env).await["movies"]["save_path"],
        "/old"
    );

    let (st_b, _, bb) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r16-pref-b")],
            Some(body_b),
        ))
        .await;
    assert_ok(st_b, &bb, StatusCode::OK);
    let expected_movies_pref = get_target_prefs(&ctx.env).await["movies"].clone();
    assert_eq!(expected_movies_pref["save_path"], "/new");
    assert!(expected_movies_pref["updated_at"].is_string());

    // Replay A -> must return 200 without overwriting movies target_prefs or re-submitting.
    let (st_a2, _, ba2) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r16-pref-a")],
            Some(body_a),
        ))
        .await;
    assert_ok(st_a2, &ba2, StatusCode::OK);
    assert_eq!(
        get_target_prefs(&ctx.env).await["movies"],
        expected_movies_pref,
        "replaying old submit A must keep latest movies target pref (save_path + updated_at)"
    );
    assert_eq!(ctx.dl.inner.submitted().len(), 2);
}

#[tokio::test]
async fn manual_replay_preserves_put_target_prefs_and_failed_submit_does_not_write() {
    let ctx = setup_subscribe_env("The.Matrix.1999.1080p.BluRay.x264", "pref-put.torrent").await;
    let url_fail = ctx.srv.url("pref-fail.torrent");
    let url_ok = ctx.srv.url("pref-ok.torrent");

    // 1. Failed submit must not write target prefs.
    *ctx.srv.status_override.lock().unwrap() = 500;
    let (st_fail, _, bf) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r16-pref-fail")],
            Some(json!({
                "download_url": url_fail,
                "title": "The.Matrix.1999.1080p",
                "site_id": ctx.site_id.to_string(),
                "category": "movies",
                "save_path": "/failed",
            })),
        ))
        .await;
    assert_err(
        st_fail,
        &bf,
        StatusCode::BAD_REQUEST,
        "downloader.add_failed",
    );
    assert!(get_target_prefs(&ctx.env).await["movies"].is_null());

    // 2. Submit A -> manual PUT /manual -> replay A must preserve /manual pref.
    *ctx.srv.status_override.lock().unwrap() = 200;
    let body_a = json!({
        "download_url": url_ok,
        "title": "The.Matrix.1999.1080p",
        "site_id": ctx.site_id.to_string(),
        "category": "movies",
        "save_path": "/old",
    });
    let (st1, _, b1) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r16-pref-put-a")],
            Some(body_a.clone()),
        ))
        .await;
    assert_ok(st1, &b1, StatusCode::OK);

    let manual_pref = json!({
        "kind": "dir",
        "save_path": "/manual",
        "downloader_id": Value::Null,
        "downloader_name": Value::Null,
        "updated_at": "2026-12-04T00:00:00Z",
    });
    let (st_put, _, bp) = ctx
        .env
        .send(req_json(
            "PUT",
            "/api/v1/downloaders/target-prefs/movies",
            Some(TOKEN),
            &[],
            Some(manual_pref.clone()),
        ))
        .await;
    assert_ok(st_put, &bp, StatusCode::OK);

    let (st2, _, b2) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r16-pref-put-a")],
            Some(body_a),
        ))
        .await;
    assert_ok(st2, &b2, StatusCode::OK);
    assert_eq!(get_target_prefs(&ctx.env).await["movies"], manual_pref);
    assert_eq!(ctx.dl.inner.submitted().len(), 1);
}

#[tokio::test]
async fn concurrent_same_key_only_first_accepted_updates_target_prefs() {
    let srv = StubTorrentServer::start(minimal_torrent_bytes("The.Matrix.1999.1080p", 4096));
    let (env, dl, ent_rx, rel_tx) = make_barrier_env("<table></table>", srv.addr);
    let mut release = ReleaseGuard(Some(rel_tx));
    let (site_id, _) = seed_site_and_subscribe(&env, &srv.url("")).await;
    let body = json!({
        "download_url": srv.url("conc-pref.torrent"),
        "title": "The.Matrix.1999.1080p",
        "site_id": site_id.to_string(),
        "category": "movies",
        "save_path": "/first",
    });
    let key = [("idempotency-key", "r16-pref-conc")];

    let app1 = env.app.clone();
    let body1 = body.clone();
    let t1 = tokio::spawn(async move {
        let resp = tower::ServiceExt::oneshot(
            app1,
            req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &key,
                Some(body1),
            ),
        )
        .await
        .unwrap();
        resp.status()
    });
    ent_rx.await.unwrap();

    // Concurrent replay while t1 is paused inside downloader -> returns 200 without writing pref.
    let (st2, _, b2) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &key,
            Some(body),
        ))
        .await;
    assert_ok(st2, &b2, StatusCode::OK);
    assert!(
        get_target_prefs(&env).await["movies"].is_null(),
        "concurrent in-flight replay must not write target_prefs before first accepted op completes"
    );

    drop(release.0.take());
    assert_eq!(t1.await.unwrap(), StatusCode::OK);
    assert_eq!(
        get_target_prefs(&env).await["movies"]["save_path"],
        "/first"
    );
    assert_eq!(dl.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn manual_same_key_different_category_rejects_changed_request() {
    let ctx = setup_subscribe_env("The.Matrix.1999.1080p.BluRay.x264", "cat-a.torrent").await;
    let url_a = ctx.srv.url("cat-a.torrent");
    let url_sub = ctx.srv.url("cat-sub.torrent");

    // 1) Unattached manual submit: movies -> exact replay OK -> tv with same key rejected -> new key succeeds.
    let body_movies = json!({
        "download_url": url_a,
        "title": "The.Matrix.1999.1080p",
        "site_id": ctx.site_id.to_string(),
        "category": "movies",
        "save_path": "/old",
    });
    let (st1, _, b1) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r18-cat-unsub")],
            Some(body_movies.clone()),
        ))
        .await;
    assert_ok(st1, &b1, StatusCode::OK);
    let movies_pref_first = get_target_prefs(&ctx.env).await["movies"].clone();
    assert_eq!(movies_pref_first["save_path"], "/old");
    assert_eq!(ctx.dl.inner.submitted().len(), 1);

    // Exact replay returns 200.
    let (st_rep, _, b_rep) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r18-cat-unsub")],
            Some(body_movies.clone()),
        ))
        .await;
    assert_ok(st_rep, &b_rep, StatusCode::OK);
    assert_eq!(ctx.dl.inner.submitted().len(), 1);

    // Same key, only category changed to "tv" -> 400 downloader.add_failed before calling remote.
    let mut body_tv = body_movies.clone();
    body_tv["category"] = json!("tv");
    let (st_diff, _, b_diff) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r18-cat-unsub")],
            Some(body_tv.clone()),
        ))
        .await;
    assert_err(
        st_diff,
        &b_diff,
        StatusCode::BAD_REQUEST,
        "downloader.add_failed",
    );
    assert_eq!(ctx.dl.inner.submitted().len(), 1);
    let prefs_after = get_target_prefs(&ctx.env).await;
    assert_eq!(prefs_after["movies"], movies_pref_first);
    assert!(prefs_after["tv"].is_null());

    // Blank vs absent category normalize identically (neither writes target_prefs).
    let body_blank_cat = json!({
        "download_url": ctx.srv.url("cat-blank.torrent"),
        "title": "The.Matrix.1999.1080p",
        "site_id": ctx.site_id.to_string(),
        "category": "   ",
        "save_path": "/blank",
    });
    let body_no_cat = json!({
        "download_url": ctx.srv.url("cat-blank.torrent"),
        "title": "The.Matrix.1999.1080p",
        "site_id": ctx.site_id.to_string(),
        "save_path": "/blank",
    });
    let (st_bl, _, b_bl) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r18-cat-blank")],
            Some(body_blank_cat),
        ))
        .await;
    assert_ok(st_bl, &b_bl, StatusCode::OK);
    let count_after_blank = ctx.dl.inner.submitted().len();
    let (st_nc, _, b_nc) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r18-cat-blank")],
            Some(body_no_cat),
        ))
        .await;
    assert_ok(st_nc, &b_nc, StatusCode::OK);
    assert_eq!(ctx.dl.inner.submitted().len(), count_after_blank);

    // Submitting "tv" with a new key succeeds and writes "tv" target pref.
    let (st_new_tv, _, b_new_tv) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r18-cat-unsub-tv")],
            Some(body_tv),
        ))
        .await;
    assert_ok(st_new_tv, &b_new_tv, StatusCode::OK);
    assert_eq!(get_target_prefs(&ctx.env).await["tv"]["save_path"], "/old");

    // 2) Subscribed manual submit: same key with changed category rejects before remote; new key writes pref.
    let sub_movies = json!({
        "subscribe_id": ctx.sub_id.to_string(),
        "download_url": url_sub,
        "title": "The.Matrix.1999.1080p",
        "site_id": ctx.site_id.to_string(),
        "category": "sub_movies",
        "save_path": "/sub-old",
    });
    let (st_s1, _, b_s1) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r18-cat-sub")],
            Some(sub_movies.clone()),
        ))
        .await;
    assert_ok(st_s1, &b_s1, StatusCode::OK);
    let sub_count_after_first = ctx.dl.inner.submitted().len();
    let mut sub_tv = sub_movies;
    sub_tv["category"] = json!("sub_tv");
    let (st_s_diff, _, b_s_diff) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r18-cat-sub")],
            Some(sub_tv.clone()),
        ))
        .await;
    assert_err(
        st_s_diff,
        &b_s_diff,
        StatusCode::BAD_REQUEST,
        "downloader.add_failed",
    );
    assert_eq!(ctx.dl.inner.submitted().len(), sub_count_after_first);
    assert!(get_target_prefs(&ctx.env).await["sub_tv"].is_null());

    sub_tv["force"] = json!(true);
    let (st_s_new, _, b_s_new) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r18-cat-sub-tv")],
            Some(sub_tv),
        ))
        .await;
    assert_ok(st_s_new, &b_s_new, StatusCode::OK);
    assert_eq!(
        get_target_prefs(&ctx.env).await["sub_tv"]["save_path"],
        "/sub-old"
    );
}

#[tokio::test]
async fn manual_replay_restores_original_pending_score() {
    let title = "The.Matrix.1999.1080p.BluRay.x264";
    let srv = StubTorrentServer::start(minimal_torrent_bytes(title, 4096));
    let url_a = srv.url("score-a.torrent");
    let url_new = srv.url("score-new.torrent");
    let dl = std::sync::Arc::new(downloader::MemoryDownloader::new(
        tempfile::tempdir_in("/tmp").unwrap().keep(),
    ));
    let policy = net_guard::TargetPolicy::production().with_test_loopback_socket(srv.addr);
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    struct EmptyFetcher;
    impl indexer::Fetcher for EmptyFetcher {
        fn fetch(&self, _req: &indexer::FetchRequest) -> Result<String, indexer::IndexerError> {
            Ok("<table></table>".into())
        }
    }
    let open_env = |data_dir: &std::path::Path| {
        let store = std::sync::Arc::new(api::Store::open(data_dir).unwrap());
        let state = api::ApiState::new_arc(
            store,
            TOKEN.into(),
            indexer::RegistrySnapshot::builtin().unwrap(),
            std::sync::Arc::new(EmptyFetcher),
            std::sync::Arc::clone(&dl) as std::sync::Arc<dyn downloader::Downloader>,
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
    };
    let data_dir = dir.path().join("data");
    let env = open_env(&data_dir);
    let (site_id, sub_id) = seed_site_and_subscribe(&env, &srv.url("")).await;
    let body_a = json!({
        "subscribe_id": sub_id.to_string(),
        "download_url": url_a,
        "title": title,
        "site_id": site_id.to_string(),
        "size_bytes": 4096,
    });
    let key_a = [("idempotency-key", "r19-score-a")];

    // 1) Initial submit gets score 80 from filter atom priority 80.
    let (st1, _, b1) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &key_a,
            Some(body_a.clone()),
        ))
        .await;
    assert_ok(st1, &b1, StatusCode::OK);
    let rows1 = env.state.store().load_pending(sub_id).unwrap();
    assert_eq!(rows1.len(), 1);
    assert_eq!(rows1[0].0, 80);
    assert_eq!(dl.submitted().len(), 1);

    // Change filter atom priority to 9.
    let sub = env.state.store().get_subscribe(sub_id).unwrap().unwrap();
    let mut filter = env
        .state
        .store()
        .get_filter(sub.filter_id)
        .unwrap()
        .unwrap();
    filter.atoms[0].priority = 9;
    env.state.store().save_filter(&filter).unwrap();

    // 2) Pending still exists -> replay keeps score 80.
    let (st2, _, b2) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &key_a,
            Some(body_a.clone()),
        ))
        .await;
    assert_ok(st2, &b2, StatusCode::OK);
    assert_eq!(env.state.store().load_pending(sub_id).unwrap()[0].0, 80);

    // 3) Delete pending + record newer wanted grab B -> replay restores score 80 and keeps B in wanted.
    env.state
        .store()
        .record_wanted_grab(
            sub_id,
            None,
            None,
            "The.Matrix.1999.2160p.NEWER",
            1_700_000_500,
        )
        .unwrap();
    env.state.store().delete_pending(sub_id, &url_a).unwrap();
    let (st3, _, b3) = env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &key_a,
            Some(body_a.clone()),
        ))
        .await;
    assert_ok(st3, &b3, StatusCode::OK);
    let rows3 = env.state.store().load_pending(sub_id).unwrap();
    assert_eq!(rows3.len(), 1);
    assert_eq!(
        rows3[0].0, 80,
        "replayed manual pending backfill must restore original score 80 instead of recomputing 9"
    );
    assert_eq!(
        env.state
            .store()
            .load_wanted_history(sub_id)
            .unwrap()
            .get(&(None, None))
            .unwrap()
            .grab_title
            .as_deref(),
        Some("The.Matrix.1999.2160p.NEWER")
    );
    assert_eq!(dl.submitted().len(), 1);

    // 4) Process restart with cleared pending -> replay still restores score 80.
    env.state.store().delete_pending(sub_id, &url_a).unwrap();
    drop(env);
    let restarted = open_env(&data_dir);
    let (st4, _, b4) = restarted
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &key_a,
            Some(body_a),
        ))
        .await;
    assert_ok(st4, &b4, StatusCode::OK);
    let rows4 = restarted.state.store().load_pending(sub_id).unwrap();
    assert_eq!(rows4.len(), 1);
    assert_eq!(rows4[0].0, 80);

    // 5) Independent new key uses current filter score 9.
    let (st5, _, b5) = restarted
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r19-score-new")],
            Some(json!({
                "subscribe_id": sub_id.to_string(),
                "download_url": url_new,
                "title": title,
                "site_id": site_id.to_string(),
                "size_bytes": 4096,
                "force": true,
            })),
        ))
        .await;
    assert_ok(st5, &b5, StatusCode::OK);
    let new_row = restarted
        .state
        .store()
        .load_pending(sub_id)
        .unwrap()
        .into_iter()
        .find(|(_, p)| p.torrent.enclosure == url_new)
        .unwrap();
    assert_eq!(new_row.0, 9);
}

#[tokio::test]
async fn manual_same_key_rejects_changed_torrent_metadata() {
    let ctx = setup_subscribe_env("The.Matrix.1999.1080p.BluRay.x264", "meta-a.torrent").await;
    let url = ctx.srv.url("meta-a.torrent");
    let key = [("idempotency-key", "r19-meta-key")];
    let orig = json!({
        "subscribe_id": ctx.sub_id.to_string(),
        "download_url": url,
        "title": "The.Matrix.1999.1080p.BluRay.x264",
        "site_id": ctx.site_id.to_string(),
        "size_bytes": 4096,
        "torrent_id": "tid-1",
        "publish_time": "2026-12-01T00:00:00Z",
    });

    let (st1, _, b1) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &key,
            Some(orig.clone()),
        ))
        .await;
    assert_ok(st1, &b1, StatusCode::OK);
    assert_eq!(ctx.dl.inner.submitted().len(), 1);

    let variants = [
        ("size_bytes", json!(8_888_888)),
        ("torrent_id", json!("tid-2")),
        ("publish_time", json!("2026-12-02T00:00:00Z")),
    ];

    // 1) While pending exists, mutating any persisted metadata field must return 400 and keep existing row.
    for (field, val) in &variants {
        let mut mutated = orig.clone();
        mutated[*field] = val.clone();
        let (st, _, body) = ctx
            .env
            .send(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &key,
                Some(mutated),
            ))
            .await;
        assert_err(st, &body, StatusCode::BAD_REQUEST, "downloader.add_failed");
        let rows = ctx.env.state.store().load_pending(ctx.sub_id).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1.torrent.size_bytes, Some(4096));
        assert_eq!(rows[0].1.torrent.id.as_deref(), Some("tid-1"));
        assert_eq!(
            rows[0].1.torrent.upload_time.as_deref(),
            Some("2026-12-01T00:00:00Z")
        );
    }

    // 2) After clearing pending, mutating any field still returns 400 and leaves queue empty.
    ctx.env
        .state
        .store()
        .delete_pending(ctx.sub_id, &url)
        .unwrap();
    for (field, val) in &variants {
        let mut mutated = orig.clone();
        mutated[*field] = val.clone();
        let (st, _, body) = ctx
            .env
            .send(req_json(
                "POST",
                "/api/v1/downloaders/submit",
                Some(TOKEN),
                &key,
                Some(mutated),
            ))
            .await;
        assert_err(st, &body, StatusCode::BAD_REQUEST, "downloader.add_failed");
        assert!(
            ctx.env
                .state
                .store()
                .load_pending(ctx.sub_id)
                .unwrap()
                .is_empty(),
            "failed mutated replay for {field} must keep pending queue empty"
        );
    }

    // 3) Exact original replay succeeds and restores original metadata (4,096 bytes) with 1 remote task.
    let (st_ok, _, b_ok) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &key,
            Some(orig),
        ))
        .await;
    assert_ok(st_ok, &b_ok, StatusCode::OK);
    let rows = ctx.env.state.store().load_pending(ctx.sub_id).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1.torrent.size_bytes, Some(4096));
    assert_eq!(rows[0].1.torrent.id.as_deref(), Some("tid-1"));
    assert_eq!(
        rows[0].1.torrent.upload_time.as_deref(),
        Some("2026-12-01T00:00:00Z")
    );
    assert_eq!(ctx.dl.inner.submitted().len(), 1);
}
