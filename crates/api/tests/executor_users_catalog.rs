//! Admin User and catalog cache operations keep Store waits off Tokio.
mod writer_hold {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/support/writer_hold.rs"
    ));
}
mod fixture {
    use api::{ApiState, Store};
    use domain::{User, UserId, UserRole};
    use downloader::MemoryDownloader;
    use indexer::{FetchRequest, Fetcher, IndexerError, RegistrySnapshot};
    use std::sync::Arc;

    struct NoFetch;
    impl Fetcher for NoFetch {
        fn fetch(&self, _: &FetchRequest) -> Result<String, IndexerError> {
            Err(IndexerError::Fetch("offline fixture".into()))
        }
    }
    pub struct Fixture {
        pub _tmp: tempfile::TempDir,
        pub state: ApiState,
        pub member: UserId,
    }
    impl Fixture {
        pub fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let state = ApiState::new(
                Store::open(tmp.path().join("data")).unwrap(),
                "users-cache-secret".into(),
                RegistrySnapshot::builtin().unwrap(),
                Arc::new(NoFetch),
                Arc::new(MemoryDownloader::new(tmp.path().join("stage"))),
            )
            .unwrap();
            let member = UserId::new();
            {
                let handle = state.store();
                let store = handle.as_ref();
                store
                    .insert_user_with_password(
                        &User {
                            id: member,
                            login: "member".into(),
                            enabled: true,
                            role: UserRole::Member,
                        },
                        "original-password",
                    )
                    .unwrap();
                store.set_user_token(member, "member-session").unwrap();
                store
                    .put_catalog_cache(
                        "tmdb",
                        "/movie/1",
                        r#"{"id":1,"title":"Cached","release_date":"二〇二六"}"#,
                        100,
                        None,
                    )
                    .unwrap();
            }
            Self {
                _tmp: tmp,
                state,
                member,
            }
        }
    }
}
mod views {
    use super::*;

    #[test]
    fn aggregate_cache_preserves_provider_fields_and_deduplicates_keys() {
        let f = Fixture::new();
        {
            let handle = f.state.store();
            let store = handle.as_ref();
            for (source, key, body, at) in [
                (
                    "tmdb",
                    "/movie/1?language=en-US",
                    json!({"title":"English","release_date":"2020-01-01","genres":[{"name":"Drama"}]}),
                    300,
                ),
                (
                    "tmdb",
                    "/movie/1?language=zh-CN",
                    json!({"title":"中文","overview":"Plot","poster_path":"/poster.jpg"}),
                    200,
                ),
                (
                    "tmdb",
                    "/search/tv?query=other",
                    json!({"results":[{"id":2,"name":"TV","first_air_date":"2022-01-01"},{"id":2,"name":"TV"}]}),
                    150,
                ),
                (
                    "douban",
                    "/search_subjects?type=tv",
                    json!({"subjects":[{"id":"3","title":"Douban","rate":"8.5","cover":"https://images.invalid/3.jpg"}]}),
                    140,
                ),
                (
                    "anilist",
                    "/Page",
                    json!({"data":{"Page":{"media":[{"id":4,"title":{"native":"AniList","romaji":"Original"},"format":"MOVIE","averageScore":80,"startDate":{"year":2024},"genres":["Action"]}]}}}),
                    130,
                ),
                (
                    "bangumi",
                    "/search?type=6",
                    json!({"list":[{"id":5,"name_cn":"Bangumi","name":"Original","air_date":"2025-01-01","score":9.0}]}),
                    120,
                ),
            ] {
                store
                    .put_catalog_cache(source, key, &body.to_string(), at, None)
                    .unwrap();
            }
        }
        let response = runtime()
            .block_on(router(f.state).oneshot(request(
                "GET",
                "/api/v1/catalog/cache?view=aggregate",
                Value::Null,
            )))
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        let body: Value = runtime().block_on(async {
            serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap())
                .unwrap()
        });
        let entries = body["data"].as_array().unwrap();
        assert_eq!(entries.len(), 5);
        let movie = entries
            .iter()
            .find(|entry| entry["id"] == "tmdb_movie_1")
            .unwrap();
        assert_eq!(movie["title"], "中文");
        assert_eq!(movie["year"], 2020);
        assert_eq!(movie["overview"], "Plot");
        assert_eq!(
            movie["poster_url"],
            "https://image.tmdb.org/t/p/w500/poster.jpg"
        );
        assert_eq!(movie["genres"], json!(["Drama"]));
        assert_eq!(movie["cached_keys"].as_array().unwrap().len(), 3);
        let tv = entries
            .iter()
            .find(|entry| entry["id"] == "tmdb_tv_2")
            .unwrap();
        assert_eq!(tv["year"], 2022);
        assert_eq!(tv["cached_keys"].as_array().unwrap().len(), 1);
        let douban = entries
            .iter()
            .find(|entry| entry["source"] == "douban")
            .unwrap();
        assert_eq!(douban["kind"], "tv");
        assert_eq!(douban["rating"], 8.5);
        let anilist = entries
            .iter()
            .find(|entry| entry["source"] == "anilist")
            .unwrap();
        assert_eq!(anilist["kind"], "movie");
        assert_eq!(anilist["rating"], 8.0);
        assert_eq!(anilist["original_title"], "Original");
        let bangumi = entries
            .iter()
            .find(|entry| entry["source"] == "bangumi")
            .unwrap();
        assert_eq!(bangumi["kind"], "movie");
        assert_eq!(bangumi["year"], 2025);
    }
}
use api::router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use fixture::Fixture;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tower::ServiceExt;

fn request(method: &str, uri: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", "Bearer users-cache-secret")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}
fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}
fn route(f: &Fixture, index: usize) -> (&'static str, String, Value, u16) {
    match index {
        0 => ("GET", "/api/v1/users".into(), Value::Null, 200),
        1 => (
            "POST",
            "/api/v1/users".into(),
            json!({"login":"created","password":"created-password"}),
            201,
        ),
        2 => (
            "PATCH",
            format!("/api/v1/users/{}", f.member),
            json!({"login":"renamed"}),
            200,
        ),
        3 => (
            "PATCH",
            format!("/api/v1/users/{}", f.member),
            json!({"password":"changed-password"}),
            200,
        ),
        4 => (
            "DELETE",
            format!("/api/v1/users/{}", f.member),
            Value::Null,
            202,
        ),
        5 => (
            "GET",
            "/api/v1/users/removals/missing".into(),
            Value::Null,
            404,
        ),
        6 => ("GET", "/api/v1/catalog/cache".into(), Value::Null, 200),
        _ => (
            "DELETE",
            "/api/v1/catalog/cache?source=tmdb&cache_key=%2Fmovie%2F1".into(),
            Value::Null,
            200,
        ),
    }
}
fn hold_store(f: &Fixture, readonly: bool, db: store::Db) -> std::thread::JoinHandle<()> {
    let store = f.state.store();
    let state = f.state.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let held = std::thread::spawn(move || {
        let _guard = crate::writer_hold::WriterHold::acquire(store.clone(), db);
        tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        if readonly {
            let _ = state.with_instance_writable(false);
        }
    });
    rx.recv_timeout(Duration::from_secs(3)).unwrap();
    held
}
#[test]
fn user_and_cache_routes_keep_executor_responsive() {
    let mut blocked = Vec::new();
    for index in 0..8 {
        let f = Fixture::new();
        let (method, uri, body, expected) = route(&f, index);
        let app = router(f.state.clone());
        let held = hold_store(
            &f,
            false,
            if index >= 6 {
                store::Db::Cache
            } else {
                store::Db::App
            },
        );
        let (response, elapsed) = runtime().block_on(async {
            let started = Instant::now();
            tokio::join!(app.oneshot(request(method, &uri, body)), async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                started.elapsed()
            })
        });
        held.join().unwrap();
        assert_eq!(
            response.unwrap().status().as_u16(),
            expected,
            "{method} {uri}"
        );
        if elapsed >= Duration::from_millis(200) {
            blocked.push(format!("{method} {uri}: {elapsed:?}"));
        }
    }
    assert!(blocked.is_empty(), "Store blocked executor: {blocked:?}");
}
#[test]
fn user_and_cache_mutations_recheck_admission_after_wait() {
    for index in [1, 2, 3, 4, 7] {
        let f = Fixture::new();
        let (method, uri, body, _) = route(&f, index);
        let app = router(f.state.clone());
        let held = hold_store(
            &f,
            true,
            if index >= 6 {
                store::Db::Cache
            } else {
                store::Db::App
            },
        );
        let response = runtime()
            .block_on(app.oneshot(request(method, &uri, body)))
            .unwrap();
        held.join().unwrap();
        assert_eq!(response.status().as_u16(), 409, "{method} {uri}");
        let handle = f.state.store();
        let store = handle.as_ref();
        assert_eq!(store.get_user(f.member).unwrap().unwrap().login, "member");
        let credential = store.login_credential("member").unwrap().unwrap();
        assert!(store::password::verify_password(
            "original-password",
            &credential.observed_password
        ));
        assert!(store.user_by_token("member-session").unwrap().is_some());
        assert_eq!(store.list_users().unwrap().len(), 2);
        assert_eq!(store.list_catalog_cache().unwrap().len(), 1);
    }
}
#[test]
fn aggregate_cache_ignores_non_ascii_year_without_panicking() {
    let f = Fixture::new();
    let response = runtime()
        .block_on(router(f.state).oneshot(request(
            "GET",
            "/api/v1/catalog/cache?view=aggregate",
            Value::Null,
        )))
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = runtime().block_on(async {
        serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap()).unwrap()
    });
    assert_eq!(body["data"][0]["title"], "Cached");
    assert!(body["data"][0]["year"].is_null());
}
