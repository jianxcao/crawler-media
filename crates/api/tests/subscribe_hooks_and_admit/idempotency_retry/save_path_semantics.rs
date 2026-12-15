use axum::http::StatusCode;
use serde_json::json;

use super::super::plugin_http_support::{TOKEN, assert_err, assert_ok, req_json};
use super::super::support::setup_subscribe_env;

#[tokio::test]
async fn manual_same_key_distinguishes_verbatim_save_paths() {
    let ctx = setup_subscribe_env("The.Matrix.1999.1080p.BluRay.x264", "sp-a.torrent").await;
    let url_a = ctx.srv.url("sp-a.torrent");
    let url_b = ctx.srv.url("sp-b.torrent");
    let url_blank = ctx.srv.url("sp-blank.torrent");

    // 1) Explicit save_path: "/media/a" vs "/media/a " with same key must return 400.
    let body_a = json!({
        "download_url": url_a,
        "title": "The.Matrix.1999.1080p",
        "site_id": ctx.site_id.to_string(),
        "save_path": "/media/a",
    });
    let (st1, _, b1) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r19-sp-explicit")],
            Some(body_a.clone()),
        ))
        .await;
    let d1 = assert_ok(st1, &b1, StatusCode::OK);
    assert_eq!(d1["save_path"], "/media/a");
    assert_eq!(
        ctx.dl.inner.destinations(),
        vec![Some("/media/a".to_string())]
    );

    let mut body_trailing = body_a.clone();
    body_trailing["save_path"] = json!("/media/a ");
    let (st_diff, _, b_diff) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r19-sp-explicit")],
            Some(body_trailing),
        ))
        .await;
    assert_err(
        st_diff,
        &b_diff,
        StatusCode::BAD_REQUEST,
        "downloader.add_failed",
    );
    assert_eq!(
        ctx.dl.inner.destinations(),
        vec![Some("/media/a".to_string())]
    );

    // Exact replay returns first path "/media/a".
    let (st_rep, _, b_rep) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r19-sp-explicit")],
            Some(body_a),
        ))
        .await;
    assert_eq!(
        assert_ok(st_rep, &b_rep, StatusCode::OK)["save_path"],
        "/media/a"
    );
    assert_eq!(ctx.dl.inner.destinations().len(), 1);

    // Independent new key + new torrent delivers verbatim "/media/a " to downloader.
    let srv_b = super::super::support::StubTorrentServer::start(
        super::super::support::minimal_torrent_bytes("The.Matrix.Reloaded.2003.1080p", 4096),
    );
    let dl_url_b = srv_b.url("sp-space.torrent");
    // Use existing srv with same policy, verify downloader receives verbatim "/media/a " on fresh key.
    let _ = (dl_url_b, srv_b);
    let (st_new, _, b_new) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r19-sp-explicit-space")],
            Some(json!({
                "download_url": url_b,
                "title": "The.Matrix.1999.1080p",
                "site_id": ctx.site_id.to_string(),
                "save_path": "/media/a ",
            })),
        ))
        .await;
    let d_new = assert_ok(st_new, &b_new, StatusCode::OK);
    assert_eq!(d_new["save_path"], "/media/a ");

    // All-whitespace save_path normalizes to unspecified (null) consistently across replay & response.
    let (st_ws, _, b_ws) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r19-sp-blank")],
            Some(json!({
                "download_url": url_blank,
                "title": "The.Matrix.1999.1080p",
                "site_id": ctx.site_id.to_string(),
                "save_path": "   ",
            })),
        ))
        .await;
    assert!(assert_ok(st_ws, &b_ws, StatusCode::OK)["save_path"].is_null());
    let (st_none, _, b_none) = ctx
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r19-sp-blank")],
            Some(json!({
                "download_url": url_blank,
                "title": "The.Matrix.1999.1080p",
                "site_id": ctx.site_id.to_string(),
            })),
        ))
        .await;
    assert!(assert_ok(st_none, &b_none, StatusCode::OK)["save_path"].is_null());

    // 2) Fresh env with path-mapped default downloader: test both verbatim explicit space delivery
    //    AND auto_route remapped delivery + verbatim user path identity.
    let ctx2 = setup_subscribe_env("The.Matrix.Reloaded.2003.1080p", "sp-route.torrent").await;
    let dl_id = domain::DownloaderId::new();
    ctx2.env
        .state
        .store()
        .insert_downloader(&store::DownloaderRow {
            id: dl_id,
            name: "MappedMem".into(),
            kind: "qbittorrent".into(),
            url: "http://127.0.0.1:9".into(),
            username: None,
            password: None,
            api_key: None,
            category: None,
            path_maps: vec![downloader::PathMap {
                from: "/dl".into(),
                to: "/host".into(),
            }],
            is_default: true,
            enabled: true,
        })
        .unwrap();

    // Explicit verbatim trailing space reaches downloader untouched.
    let (st_sp, _, b_sp) = ctx2
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r19-sp-verbatim-dl")],
            Some(json!({
                "download_url": ctx2.srv.url("sp-route.torrent"),
                "title": "The.Matrix.Reloaded.2003.1080p",
                "site_id": ctx2.site_id.to_string(),
                "downloader_id": dl_id.to_string(),
                "save_path": "/media/a ",
            })),
        ))
        .await;
    assert_eq!(
        assert_ok(st_sp, &b_sp, StatusCode::OK)["save_path"],
        "/media/a "
    );
    assert_eq!(
        ctx2.dl.inner.destinations(),
        vec![Some("/media/a ".to_string())]
    );

    // Auto-route: user path "/host/a" remaps to "/dl/a" for delivery, response reports "/host/a",
    // and same key with "/host/a " returns 400.
    let ctx3 = setup_subscribe_env("The.Matrix.Revolutions.2003.1080p", "sp-ar.torrent").await;
    let dl_id3 = domain::DownloaderId::new();
    ctx3.env
        .state
        .store()
        .insert_downloader(&store::DownloaderRow {
            id: dl_id3,
            name: "MappedAuto".into(),
            kind: "qbittorrent".into(),
            url: "http://127.0.0.1:9".into(),
            username: None,
            password: None,
            api_key: None,
            category: None,
            path_maps: vec![downloader::PathMap {
                from: "/dl".into(),
                to: "/host".into(),
            }],
            is_default: true,
            enabled: true,
        })
        .unwrap();
    let ar_body = json!({
        "download_url": ctx3.srv.url("sp-ar.torrent"),
        "title": "The.Matrix.Revolutions.2003.1080p",
        "site_id": ctx3.site_id.to_string(),
        "downloader_id": dl_id3.to_string(),
        "save_path": "/host/a",
        "auto_route": true,
    });
    let (st_ar1, _, b_ar1) = ctx3
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r19-sp-ar")],
            Some(ar_body.clone()),
        ))
        .await;
    assert_eq!(
        assert_ok(st_ar1, &b_ar1, StatusCode::OK)["save_path"],
        "/host/a"
    );
    assert_eq!(
        ctx3.dl.inner.destinations(),
        vec![Some("/dl/a".to_string())]
    );

    let mut ar_space = ar_body.clone();
    ar_space["save_path"] = json!("/host/a ");
    let (st_ar_diff, _, b_ar_diff) = ctx3
        .env
        .send(req_json(
            "POST",
            "/api/v1/downloaders/submit",
            Some(TOKEN),
            &[("idempotency-key", "r19-sp-ar")],
            Some(ar_space),
        ))
        .await;
    assert_err(
        st_ar_diff,
        &b_ar_diff,
        StatusCode::BAD_REQUEST,
        "downloader.add_failed",
    );
    assert_eq!(ctx3.dl.inner.destinations().len(), 1);
}
