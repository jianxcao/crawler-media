use std::collections::HashMap;
use std::sync::Arc;

use api::{Store, router};
use axum::http::StatusCode;
use downloader::MemoryDownloader;
use parking_lot::Mutex;
use serde_json::Value;
use tower::ServiceExt;

use super::common::*;

#[tokio::test]
async fn catalog_cache_lists_seeded_rows_and_delete_removes_key() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let store = Store::open(&data).unwrap();
    store
        .put_catalog_cache(
            "tmdb",
            "/search/movie?query=matrix",
            r#"{"results":[{"title":"The Matrix"}]}"#,
            100,
            Some(200),
        )
        .unwrap();
    drop(store);

    let app = router(state(
        tmp.path(),
        Arc::new(Fixtures {
            requests: Mutex::new(Vec::new()),
            bodies: HashMap::new(),
        }),
        Arc::new(MemoryDownloader::new(tmp.path().join("stage"))),
    ));
    let listed = app
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/catalog/cache",
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(listed.status(), StatusCode::OK);
    let rows = json_data(listed).await;
    let row = &rows.as_array().unwrap()[0];
    assert_eq!(row["source"], "tmdb");
    assert_eq!(row["cache_key"], "/search/movie?query=matrix");
    assert_eq!(row["fetched_at"], 100);
    assert_eq!(row["expires_at"], 200);
    assert_eq!(row["title"], "The Matrix");

    let deleted = app
        .clone()
        .oneshot(request(
            "DELETE",
            "/api/v1/catalog/cache?source=tmdb&cache_key=%2Fsearch%2Fmovie%3Fquery%3Dmatrix",
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    let listed = app
        .oneshot(request(
            "GET",
            "/api/v1/catalog/cache",
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert!(json_data(listed).await.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn catalog_cache_rejects_ambiguous_source_id_deletion() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let store = Store::open(&data).unwrap();
    for key in ["/movie/1", "/movie/10"] {
        store
            .put_catalog_cache("tmdb", key, r#"{"title":"cached"}"#, 100, None)
            .unwrap();
    }
    drop(store);
    let app = router(state(
        tmp.path(),
        Arc::new(Fixtures {
            requests: Mutex::new(Vec::new()),
            bodies: HashMap::new(),
        }),
        Arc::new(MemoryDownloader::new(tmp.path().join("stage"))),
    ));
    let response = app
        .clone()
        .oneshot(request(
            "DELETE",
            "/api/v1/catalog/cache?source=tmdb&source_id=1",
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error = json_error(response).await;
    assert_eq!(error["code"], "catalog.invalid");
    let remaining = Store::open(&data).unwrap().list_catalog_cache().unwrap();
    assert_eq!(
        remaining.len(),
        2,
        "ambiguous source ids cannot remove other cache rows"
    );
}

#[tokio::test]
async fn catalog_cache_aggregate_ignores_tmdb_subresource_keys() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join("data")).unwrap();
    store
        .put_catalog_cache(
            "tmdb",
            "/tv/123",
            r#"{"name":"Real Show","first_air_date":"2020-01-01"}"#,
            100,
            None,
        )
        .unwrap();
    store
        .put_catalog_cache(
            "tmdb",
            "/tv/123/season/1",
            r#"{"name":"Season 1","air_date":"2020-01-01","poster_path":"/s1.jpg"}"#,
            200,
            None,
        )
        .unwrap();
    store
        .put_catalog_cache(
            "tmdb",
            "/tv/999/season/1",
            r#"{"name":"Season 1","air_date":"2021-01-01"}"#,
            300,
            None,
        )
        .unwrap();
    drop(store);

    let app = router(state(
        tmp.path(),
        Arc::new(Fixtures {
            requests: Mutex::new(Vec::new()),
            bodies: HashMap::new(),
        }),
        Arc::new(MemoryDownloader::new(tmp.path().join("stage"))),
    ));
    let resp = app
        .oneshot(request(
            "GET",
            "/api/v1/catalog/cache?view=aggregate",
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let data = json_data(resp).await;
    let entries = data.as_array().unwrap();
    assert_eq!(
        entries.len(),
        1,
        "subresource keys must not aggregate as works: {entries:?}"
    );
    assert_eq!(entries[0]["id"], "tmdb_tv_123");
    assert_eq!(entries[0]["title"], "Real Show");
}

async fn catalog_page(app: &axum::Router, token: &str, query: &str) -> Value {
    let response = app.clone().oneshot(request(
        "GET", &format!("/api/v1/catalog/cache?{query}"), Some(token), Value::Null,
    )).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    json_body(response).await
}

fn catalog_state(tmp: &tempfile::TempDir) -> api::ApiState {
    state(
        tmp.path(),
        Arc::new(Fixtures {
            requests: Mutex::new(Vec::new()),
            bodies: HashMap::new(),
        }),
        Arc::new(MemoryDownloader::new(tmp.path().join("stage"))),
    )
}

#[tokio::test]
async fn catalog_pages_merge_all_keys_before_filtering_counting_and_paging() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let state = catalog_state(&tmp);
    let store = state.store();
    for (source, key, body, at) in [
        ("tmdb", "/movie/42?language=en-US", r#"{"title":"New","original_title":"ÉtÉ","genres":[{"name":"科幻"}]}"#, 500),
        ("tmdb", "/movie/42?language=zh-CN", r#"{"title":"深海","overview":"100%_A","poster_path":"/zh.jpg"}"#, 100),
        ("tmdb", "/search/movie?q=sea", r#"{"results":[{"id":42,"title":"Old","release_date":"2023-01-01"},{"id":42},{"id":55,"title":"Second"}]}"#, 300),
        ("tmdb", "/tv/42", r#"{"name":"Series"}"#, 300),
        ("tmdb", "/movie/10", r#"{"title":" - "}"#, 700),
        ("tmdb", "/movie/12", r#"{"title":" "}"#, 700),
        ("fanart", "/movie/42", r#"{"title":"Raw only"}"#, 900),
        ("tvdb", "show", "<html>", 800),
        ("douban", "/j/search_subjects?type=tv", r#"{"subjects":[{"id":"42","title":"深海电视"}]}"#, 200),
    ] {
        store.put_catalog_cache(source, key, body, at, Some(at + 10)).unwrap();
    }
    let app = router(state);
    let (_, member) = create_member(&app, "catalog-pager").await;
    let first = catalog_page(&app, &member, "view=aggregate&page=1&page_size=1").await;
    assert_eq!(first["data"].as_array().unwrap().len(), 1, "{first}");
    assert_eq!(first["total"], 4);
    assert_eq!(first["source_counts"], serde_json::json!({"tmdb":3, "douban":1, "anilist":0, "bangumi":0}));
    let movie = &first["data"][0];
    assert_eq!(movie["id"], "tmdb_movie_42");
    assert_eq!(movie["title"], "深海");
    assert_eq!(movie["year"], 2023);
    assert_eq!(movie["overview"], "100%_A");
    assert_eq!(movie["fetched_at"], 500);
    assert_eq!(movie["expires_at"], 510);
    assert_eq!(movie["cached_keys"], serde_json::json!(["/movie/42?language=en-US", "/search/movie?q=sea", "/movie/42?language=zh-CN"]));
    for (page, id) in [(2, "tmdb_movie_55"), (3, "tmdb_tv_42"), (4, "douban_tv_42")] {
        let next = catalog_page(&app, &member, &format!("view=aggregate&page={page}&page_size=1")).await;
        assert_eq!(next["data"][0]["id"], id, "{next}");
        assert_eq!(next["total"], 4);
    }
    for term in ["深海", "été", "100%_a", "科幻"] {
        let encoded = url::form_urlencoded::Serializer::new(String::new()).append_pair("q", term).finish();
        let query = format!("view=aggregate&kind=movie&source=tmdb&page_size=1&{encoded}");
        let page = catalog_page(&app, &member, &query).await;
        assert_eq!(page["total"], 1, "{term}: {page}");
        assert_eq!(page["data"][0], *movie);
        assert_eq!(page["source_counts"], first["source_counts"]);
    }
    let raw = catalog_page(&app, &member, "page=1&page_size=2").await;
    assert_eq!(raw["total"], 9);
    assert_eq!(raw["data"].as_array().unwrap().len(), 2);
    assert_eq!(raw["data"][0]["title"], "Raw only");
    assert_eq!(raw["data"][1]["title"], "-");
    assert!(raw["data"][0].get("body").is_none());
    let denied = app.clone().oneshot(request("DELETE", "/api/v1/catalog/cache?source=tmdb&cache_key=%2Ftv%2F42", Some(&member), Value::Null)).await.unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn catalog_pages_follow_replacement_retention_and_independent_cache_deletes() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let state = catalog_state(&tmp);
    let store = state.store();
    let app = router(state);
    let raw = media::response_cache::open(store.cache_db_path()).unwrap();
    let source = media::response_cache::CacheSource::Tmdb;
    let list = "/search/movie?page=1";
    let detail = "/movie/1";
    store.put_catalog_cache("tmdb", detail, r#"{"title":"Detail"}"#, 1, Some(2)).unwrap();
    media::response_cache::put(&raw, source, list, r#"{"results":[{"id":1,"title":"From List"},{"id":2,"title":"Another"}]}"#, 10, Some(11)).unwrap();
    let page = || catalog_page(&app, "management-secret", "view=aggregate");
    let initial = page().await;
    assert_eq!(initial["total"], 2);
    assert_eq!(initial["data"][0]["cached_keys"], serde_json::json!([list, detail]));
    store.put_catalog_cache("tmdb", list, r#"{"results":[{"id":1,"title":"Replacement"}]}"#, 20, None).unwrap();
    let replaced = page().await;
    assert_eq!(replaced["total"], 1);
    assert_eq!(replaced["data"][0]["title"], "Replacement");
    for dry_run in [true, false] {
        let result = store.prune_data_history(store::RetentionClass::TransientCatalog, 30_000, None, 100, dry_run).unwrap();
        assert_eq!(result.deleted, usize::from(!dry_run));
        if dry_run { assert_eq!(page().await, replaced); }
    }
    let kept = page().await;
    assert_eq!(kept["data"][0]["title"], "Detail");
    assert_eq!(kept["data"][0]["cached_keys"], serde_json::json!([detail]));
    media::response_cache::delete(&raw, source, detail).unwrap();
    assert_eq!(page().await["total"], 0);
    store.put_catalog_cache("tmdb", detail, r#"{"title":"Restored"}"#, 30, None).unwrap();
    assert_eq!(page().await["total"], 1);
    store.put_catalog_cache("tmdb", detail, "invalid", 50, None).unwrap();
    assert_eq!(page().await["total"], 0);
    assert_eq!(store.get_catalog_cache("tmdb", detail).unwrap().as_deref(), Some("invalid"));
}

#[tokio::test]
async fn catalog_rejects_unbounded_or_unknown_page_filters() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let app = router(catalog_state(&tmp));
    for query in ["page=0", "page_size=0", "page_size=201", "page=NaN", "page=18446744073709551615", "view=aggregate&kind=person", "view=aggregate&source=other", "view=other"] {
        let response = app.clone().oneshot(request("GET", &format!("/api/v1/catalog/cache?{query}"), Some("management-secret"), Value::Null)).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
        assert_eq!(json_error(response).await["code"], "catalog.invalid");
    }
}
