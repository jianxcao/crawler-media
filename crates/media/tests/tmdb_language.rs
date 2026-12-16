use std::sync::{Arc, Mutex};

use media::{CatalogGet, Tmdb, TmdbError};

struct LocalizedCatalog(Arc<Mutex<Vec<String>>>);

impl CatalogGet for LocalizedCatalog {
    fn get(&self, path: &str) -> Result<String, TmdbError> {
        self.0.lock().unwrap().push(path.to_string());
        let title = if path.ends_with("language=zh-CN") {
            "火线"
        } else {
            "The Wire"
        };
        Ok(serde_json::json!({"results": [{
            "id": 1438, "name": title, "original_name": "The Wire",
            "first_air_date": "2002-06-02"
        }]})
        .to_string())
    }
}

#[test]
fn blank_language_keeps_chinese_default_and_avoids_legacy_english_cache() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("catalog.db");
    let paths = Arc::new(Mutex::new(Vec::new()));
    let client = Tmdb::new_at(LocalizedCatalog(paths.clone()), &db, 100).unwrap();
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute(
        "INSERT INTO tmdb_cache (cache_key, body, fetched_at) VALUES (?1, ?2, 100)",
        rusqlite::params![
            "/search/tv?query=wire&first_air_date_year=2002",
            r#"{"results":[{"id":1438,"name":"The Wire","first_air_date":"2002-06-02"}]}"#,
        ],
    )
    .unwrap();

    for language in ["", "   "] {
        let client = Tmdb::new_at(LocalizedCatalog(paths.clone()), &db, 100)
            .unwrap()
            .with_language(language);
        assert_eq!(
            client.search_tv_year("wire", Some(2002)).unwrap()[0]
                .media
                .title,
            "火线"
        );
    }
    assert_eq!(
        paths.lock().unwrap().as_slice(),
        ["/search/tv?query=wire&first_air_date_year=2002&language=zh-CN"]
    );
    // The configured language still partitions the cache and selects that locale.
    assert_eq!(
        client.with_language("en-US").search_tv("wire").unwrap()[0]
            .media
            .title,
        "The Wire"
    );
}

#[test]
fn search_movie_year_passes_year_and_parses_popularity_votes_and_strips_zero_width() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("catalog.db");
    let paths = Arc::new(Mutex::new(Vec::new()));
    struct RichSearch(Arc<Mutex<Vec<String>>>);
    impl CatalogGet for RichSearch {
        fn get(&self, path: &str) -> Result<String, TmdbError> {
            self.0.lock().unwrap().push(path.to_string());
            if path.starts_with("/search/movie") {
                return Ok(serde_json::json!({
                    "results": [{
                        "id": 258865,
                        "title": "白日提灯\u{200b}",
                        "original_title": "白日提灯\u{200b}",
                        "release_date": "2026-03-28",
                        "overview": "简介正文\u{200c}。",
                        "vote_average": 7.9,
                        "vote_count": 42,
                        "popularity": 9.63
                    }]
                })
                .to_string());
            }
            if path.starts_with("/tv/258865/season/1") {
                return Ok(serde_json::json!({
                    "episodes": [{
                        "episode_number": 1,
                        "name": "第一集\u{200b}",
                        "overview": "分集简介\u{200c}。"
                    }]
                })
                .to_string());
            }
            Ok(serde_json::json!({
                "id": 258865,
                "name": "白日提灯\u{200b}",
                "original_name": "白日提灯\u{200b}",
                "first_air_date": "2026-03-28",
                "overview": "剧情\u{200c}介绍\u{feff}",
                "tagline": "标语\u{200d}文字",
                "alternative_titles": { "results": [{ "title": "慕胥辞\u{200b}" }] }
            })
            .to_string())
        }
    }
    let client = Tmdb::new_at(RichSearch(paths.clone()), &db, 100).unwrap();
    let hits = client.search_movie_year("白日提灯", Some(2026)).unwrap();
    assert_eq!(
        paths.lock().unwrap().as_slice(),
        ["/search/movie?query=%E7%99%BD%E6%97%A5%E6%8F%90%E7%81%AF&year=2026&language=zh-CN"]
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].media.title, "白日提灯");
    assert_eq!(hits[0].media.original_title, None);
    assert_eq!(hits[0].overview.as_deref(), Some("简介正文。"));
    assert_eq!(hits[0].vote_count, Some(42));
    assert!((hits[0].popularity.unwrap() - 9.63).abs() < 0.01);

    let media = client.tv_details("258865").unwrap();
    assert_eq!(media.title, "白日提灯");
    assert_eq!(media.original_title, None);
    assert_eq!(media.aliases, vec!["慕胥辞"]);

    let meta = client
        .details_with_meta(domain::MediaKind::Tv, "258865")
        .unwrap();
    assert_eq!(meta.overview.as_deref(), Some("剧情介绍"));
    assert_eq!(meta.tagline.as_deref(), Some("标语文字"));

    let episodes = client.season_details("258865", 1).unwrap();
    assert_eq!(episodes[0].name.as_deref(), Some("第一集"));
    assert_eq!(episodes[0].overview.as_deref(), Some("分集简介。"));
}
