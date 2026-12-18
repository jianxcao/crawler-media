use std::collections::HashMap;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use api::{Store, router};
use axum::http::StatusCode;
use domain::QualityFact;
use domain::{Confidence, LedgerId, QualitySource, SubscribeId};
use downloader::MemoryDownloader;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::common::*;
use store::test_support::{FixtureFile, publish_fixture_file};

#[tokio::test]
async fn wash_cut_deletes_previous_library_file_and_ledger_row() {
    let tmp = tempfile::tempdir().unwrap();
    let fetcher = Arc::new(Fixtures {
        requests: Mutex::new(Vec::new()),
        bodies: HashMap::from([("search", nexusphp())]),
    });
    let downloader = Arc::new(MemoryDownloader::new(tmp.path().join("stage")));
    let better = tmp.path().join("better.mkv");
    // S1: replacement needs a successful probe of the new file.
    install_fake_ffprobe();
    std::fs::write(&better, probed_video(2160, "hevc", true)).unwrap();
    downloader.map_enclosure("https://pt.example/download.php?id=1&passkey=abc", better);

    let app = router(state(tmp.path(), fetcher, downloader));
    create_site(&app).await;
    let mut body = subscribe_payload("search");
    body["wash_cut"] = json!(true);
    let created = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/subscriptions",
            Some("management-secret"),
            body,
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let created = json_data(created).await;
    let subscribe_id = created["id"].as_str().unwrap();
    let media_id = created["media"]["id"].as_str().unwrap();

    let old = tmp.path().join("data/library/movies/old.mkv");
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    std::fs::write(&old, b"old-1080p").unwrap();
    {
        let store = Store::open(tmp.path().join("data")).unwrap();
        publish_fixture_file(
            &store,
            &FixtureFile {
                file_id: Some(LedgerId::new()),
                media_id: media_id.parse().unwrap(),
                path: old.display().to_string(),
                season: None,
                episode: None,
                resolution: Some("1080p".into()),
                codec: Some("h264".into()),
                hdr: None,
                quality_source: QualitySource::Probe,
                confidence: Confidence::High,
                filter_score: Some(50),
                ..Default::default()
            },
        )
        .unwrap();
        let mut facts = domain::SubscribeFacts::default();
        facts.upsert(
            None,
            None,
            QualityFact {
                score: 50,
                path: Some(old.display().to_string()),
            },
        );
        store
            .save_subscribe_facts(SubscribeId::from_str(subscribe_id).unwrap(), &facts)
            .unwrap();
    }

    let run = app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/subscriptions/{subscribe_id}/run"),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(run.status(), StatusCode::OK);

    assert!(!old.exists(), "previous Library file must be deleted");
    let listed = app
        .oneshot(request(
            "GET",
            "/api/v1/ledger",
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    let rows = json_data(listed).await;
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_ne!(rows[0]["path"].as_str().unwrap(), old.display().to_string());
    assert!(Path::new(rows[0]["path"].as_str().unwrap()).is_file());
}

#[tokio::test]
async fn wash_cut_drops_ledger_when_previous_file_is_already_gone() {
    wash_cut_believes_previous_path_missing(false).await;
}

#[tokio::test]
async fn wash_cut_preserves_previous_file_if_the_absent_path_reappears() {
    wash_cut_believes_previous_path_missing(true).await;
}

struct EarlierAbsent(std::path::PathBuf);
impl api::file_stat_read::FileStatRead for EarlierAbsent {
    fn read_nfo(&self, path: &Path) -> Option<library::NfoMeta> {
        library::read_nfo(path)
    }

    fn metadata(&self, path: &Path) -> std::io::Result<std::fs::Metadata> {
        if path == self.0 {
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        } else {
            std::fs::metadata(path)
        }
    }
}

async fn wash_cut_believes_previous_path_missing(reappeared: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let fetcher = Arc::new(Fixtures {
        requests: Mutex::new(Vec::new()),
        bodies: HashMap::from([("search", nexusphp())]),
    });
    let downloader = Arc::new(MemoryDownloader::new(tmp.path().join("stage")));
    let better = tmp.path().join("better.mkv");
    // S1: replacement needs a successful probe of the new file.
    install_fake_ffprobe();
    std::fs::write(&better, probed_video(2160, "hevc", true)).unwrap();
    downloader.map_enclosure("https://pt.example/download.php?id=1&passkey=abc", better);

    let gone = tmp.path().join("data/library/movies/missing.mkv");
    let api = state(tmp.path(), fetcher, downloader);
    let api = if reappeared {
        std::fs::create_dir_all(gone.parent().unwrap()).unwrap();
        std::fs::write(&gone, b"returned copy").unwrap();
        api.with_file_stat_read(Arc::new(EarlierAbsent(gone.clone())))
    } else {
        api
    };
    let app = router(api);
    create_site(&app).await;
    let mut body = subscribe_payload("search");
    body["wash_cut"] = json!(true);
    let created = json_data(
        app.clone()
            .oneshot(request(
                "POST",
                "/api/v1/subscriptions",
                Some("management-secret"),
                body,
            ))
            .await
            .unwrap(),
    )
    .await;
    let subscribe_id = created["id"].as_str().unwrap();
    let media_id = created["media"]["id"].as_str().unwrap();
    {
        let store = Store::open(tmp.path().join("data")).unwrap();
        publish_fixture_file(
            &store,
            &FixtureFile {
                file_id: Some(LedgerId::new()),
                media_id: media_id.parse().unwrap(),
                path: gone.display().to_string(),
                season: None,
                episode: None,
                resolution: Some("1080p".into()),
                codec: Some("h264".into()),
                hdr: None,
                quality_source: QualitySource::Probe,
                confidence: Confidence::High,
                filter_score: Some(50),
                ..Default::default()
            },
        )
        .unwrap();
        let mut facts = domain::SubscribeFacts::default();
        facts.upsert(
            None,
            None,
            QualityFact {
                score: 50,
                path: Some(gone.display().to_string()),
            },
        );
        store
            .save_subscribe_facts(SubscribeId::from_str(subscribe_id).unwrap(), &facts)
            .unwrap();
    }

    let run = app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/subscriptions/{subscribe_id}/run"),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(run.status(), StatusCode::OK);
    let listed = app
        .oneshot(request(
            "GET",
            "/api/v1/ledger",
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    let rows = json_data(listed).await;
    let rows = rows.as_array().unwrap();
    let paths: Vec<_> = rows
        .iter()
        .map(|row| Path::new(row["path"].as_str().unwrap()))
        .collect();
    assert_eq!(paths.len(), if reappeared { 2 } else { 1 });
    let new = paths
        .iter()
        .find(|path| **path != gone.as_path())
        .expect("replacement registered");
    assert!(new.is_file());
    if reappeared {
        assert!(paths.contains(&gone.as_path()));
        assert_eq!(std::fs::read(&gone).unwrap(), b"returned copy");
    } else {
        assert!(!paths.contains(&gone.as_path()));
        assert!(!gone.exists());
    }
}
