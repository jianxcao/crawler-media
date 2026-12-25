//! Public image URLs resolve only the exact current published artifact.
#[path = "management/common.rs"]
mod common;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use api::chapter_frame_service::{chapter_frame_artifact_path, chapter_frame_generation};
use axum::http::StatusCode;
use domain::{LibraryFile, Media, MediaId, MediaKind, UnitKey};
use parking_lot::Mutex;
use serde_json::Value;
use store::test_support::{FixtureFile, publish_fixture_file_units};
use store::{ChapterFrameArtifact, ChapterFrameTargetResult};
use tower::ServiceExt;

struct Fixture {
    _temp: tempfile::TempDir,
    store: api::Store,
    app: axum::Router,
    state: api::ApiState,
    files: Vec<LibraryFile>,
}

fn chapter(start: i64, end: i64) -> library::ChapterMarker {
    library::ChapterMarker {
        start_ms: start,
        end_ms: end,
        title: None,
        marker_type: None,
        synthetic: false,
    }
}

impl Fixture {
    fn new(units: &[UnitKey]) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let store = api::Store::open(temp.path().join("data")).unwrap();
        let root = temp.path().join("episodes");
        std::fs::create_dir(&root).unwrap();
        let library = store
            .create_library(
                MediaKind::Tv,
                "Episodes",
                &[root.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        store
            .set_library_switch_settings(&library.id, None, None, Some(true), None, None)
            .unwrap();
        let media = Media {
            id: MediaId::new(),
            kind: MediaKind::Tv,
            title: "Episodes".into(),
            year: None,
            original_title: None,
            aliases: vec![],
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        };
        store.insert_media(&media).unwrap();
        let mut files = Vec::new();
        for name in ["first", "second"] {
            let path = root.join(format!("{name}.mkv"));
            std::fs::write(&path, b"registered fixture").unwrap();
            let file = publish_fixture_file_units(
                &store,
                &FixtureFile {
                    media_id: media.id,
                    path: path.display().to_string(),
                    ..Default::default()
                },
                units,
            )
            .unwrap();
            store
                .put_cached_chapters(
                    &file.file_id.to_string(),
                    &[
                        chapter(20_000, 30_000),
                        chapter(0, 10_000),
                        chapter(20_000, 30_000),
                    ],
                )
                .unwrap();
            files.push(file);
        }
        let fetcher = Arc::new(common::Fixtures {
            requests: Mutex::new(vec![]),
            bodies: HashMap::new(),
        });
        let downloader = Arc::new(downloader::MemoryDownloader::new(temp.path().join("stage")));
        let state = common::state(temp.path(), fetcher, downloader);
        let app = api::router(state.clone());
        Self {
            _temp: temp,
            store,
            app,
            state,
            files,
        }
    }

    fn publish(&self, which: usize) -> Vec<(String, Vec<u8>, std::path::PathBuf)> {
        let file = &self.files[which];
        let current = self
            .store
            .current_chapter_frame_task(file.file_id)
            .unwrap()
            .unwrap();
        let status = self
            .store
            .ensure_chapter_frame_task(&current.task, true)
            .unwrap();
        let claim = self
            .store
            .claim_chapter_frame_task(&status.task_id)
            .unwrap()
            .unwrap();
        let mut frames = vec![];
        for target in &claim.targets {
            let artifact = target.candidate.as_ref().unwrap();
            let path =
                chapter_frame_artifact_path(&file.path, &claim.generation, target.index, artifact);
            image::RgbImage::from_pixel(
                2,
                2,
                image::Rgb([which as u8 * 100, (target.index % 8) as u8 * 30, 30]),
            )
            .save_with_format(&path, image::ImageFormat::Jpeg)
            .unwrap();
            let bytes = std::fs::read(&path).unwrap();
            let url = format!(
                "/chapters/{}/{}?generation={}&artifact={}-{}",
                file.file_id, target.index, claim.generation, artifact.attempt, artifact.id
            );
            frames.push((url, bytes, path));
        }
        assert!(
            self.store
                .finish_chapter_frame_attempt(
                    &claim.task.id,
                    claim.attempt,
                    &claim
                        .targets
                        .iter()
                        .filter(|target| !target.ready)
                        .map(|target| ready(target.index))
                        .collect::<Vec<_>>()
                )
                .unwrap()
        );
        frames
    }

    fn register_replacement_source(&self, which: usize) -> LibraryFile {
        let file = &self.files[which];
        let observation = library::observe_source(&file.path).unwrap();
        let scope = store::library_write::WriteScope {
            library_id: file.library_id,
            config_revision: self
                .store
                .library_config_revision(&file.library_id.to_string())
                .unwrap(),
        };
        self.store
            .replace_file_source(&scope, file.file_id, &file.version, &observation, 1)
            .unwrap();
        self.store
            .file_coverage_by_id(file.file_id)
            .unwrap()
            .unwrap()
            .file
    }

    async fn get(&self, url: &str) -> axum::response::Response {
        self.app
            .clone()
            .oneshot(common::request(
                "GET",
                &format!("/api/v1{url}"),
                None,
                Value::Null,
            ))
            .await
            .unwrap()
    }
    async fn chapters(&self, unit: UnitKey) -> Vec<Value> {
        let file = &self.files[0];
        let url = format!(
            "/api/v1/libraries/{}/items/{}/chapters?file_id={}&season={}&episode={}",
            file.library_id, file.media_id, file.file_id, unit.season, unit.episode
        );
        let response = self
            .app
            .clone()
            .oneshot(common::request(
                "GET",
                &url,
                Some("management-secret"),
                Value::Null,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        common::json_body(response).await["data"]
            .as_array()
            .unwrap()
            .clone()
    }
}

fn ready(index: usize) -> ChapterFrameTargetResult {
    ChapterFrameTargetResult {
        index,
        ready: true,
        error: None,
    }
}

#[test]
fn artifact_paths_preserve_identity_for_long_legal_source_names() {
    let file = domain::LedgerId::new();
    let generation = chapter_frame_generation(file, "v1", &[(0, 10)], 1);
    let video = std::path::PathBuf::from("/tmp").join(format!("{}.mkv", "界".repeat(80)));
    let artifact = ChapterFrameArtifact {
        attempt: 1,
        id: uuid::Uuid::new_v4().simple().to_string(),
    };
    let path = chapter_frame_artifact_path(&video, &generation, 0, &artifact);
    assert!(
        path.file_name().unwrap().len() <= 255,
        "legal source names must yield legal artifact names: {}",
        path.display()
    );
    let changed = chapter_frame_generation(file, "v2", &[(0, 10)], 1);
    assert_ne!(
        path,
        chapter_frame_artifact_path(&video, &changed, 0, &artifact)
    );
    assert_ne!(
        path,
        chapter_frame_artifact_path(Path::new("/tmp/other.mkv"), &generation, 0, &artifact)
    );
    for changed in [
        chapter_frame_generation(file, "v1", &[(0, 20)], 1),
        chapter_frame_generation(file, "v1", &[(0, 10)], 2),
    ] {
        assert_ne!(
            path,
            chapter_frame_artifact_path(&video, &changed, 0, &artifact)
        );
    }
}

#[test]
fn public_images_require_current_query_identity_and_canonical_target_mapping() {
    let f = Fixture::new(&[UnitKey::new(1, 1)]);
    let first = f.publish(0);
    let second = f.publish(1);
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert_ne!(
            f.get(&format!("/chapters/{}/0", f.files[0].file_id))
                .await
                .status(),
            StatusCode::OK
        );
        let items = f.chapters(UnitKey::new(1, 1)).await;
        for item in &items {
            let index = if item["start_ms"] == 0 { 0 } else { 1 };
            assert_eq!(item["image_url"], first[index].0);
        }
        for (url, expected, _) in first.iter().chain(second.iter()) {
            let response = f.get(url).await;
            assert_eq!(response.status(), StatusCode::OK, "{url}");
            assert_eq!(
                axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap()
                    .as_ref(),
                expected
            );
        }
        let wrong_file = first[0].0.replace(
            &f.files[0].file_id.to_string(),
            &f.files[1].file_id.to_string(),
        );
        assert_eq!(f.get(&wrong_file).await.status(), StatusCode::NOT_FOUND);
        f.store
            .put_cached_chapters(&f.files[0].file_id.to_string(), &[chapter(5_000, 15_000)])
            .unwrap();
        assert_eq!(f.get(&first[0].0).await.status(), StatusCode::NOT_FOUND);
        assert!(
            f.chapters(UnitKey::new(1, 1))
                .await
                .iter()
                .all(|item| item["image_url"].is_null())
        );
    });
}

#[test]
fn missing_or_corrupt_published_images_are_not_advertised_or_served() {
    let f = Fixture::new(&[UnitKey::new(1, 1)]);
    let frames = f.publish(0);
    std::fs::remove_file(&frames[0].2).unwrap();
    std::fs::write(&frames[1].2, b"not a JPEG").unwrap();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert!(
            f.chapters(UnitKey::new(1, 1))
                .await
                .iter()
                .all(|item| item["image_url"].is_null())
        );
        for (url, _, _) in frames {
            assert_eq!(f.get(&url).await.status(), StatusCode::NOT_FOUND);
        }
    });
}

#[cfg(unix)]
#[test]
fn ffmpeg_clamps_midpoint_to_registered_duration_and_reports_invalid_targets() {
    use api::chapter_frame_service::{
        ChapterFrameRequest, ChapterFrameRunner, worker::FfmpegChapterFrameRunner,
    };
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let video = temp.path().join("video.mkv");
    std::fs::write(&video, b"fixture").unwrap();
    let jpeg = temp.path().join("fixture.jpg");
    image::RgbImage::from_pixel(2, 2, image::Rgb([30, 60, 90]))
        .save_with_format(&jpeg, image::ImageFormat::Jpeg)
        .unwrap();
    let args = temp.path().join("args");
    let exe = temp.path().join("fake-ffmpeg");
    std::fs::write(&exe,format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nfor arg; do out=\"$arg\"; done\ncp '{}' \"$out\"\n",args.display(),jpeg.display())).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let request = ChapterFrameRequest {
        file_id: domain::LedgerId::new(),
        video,
        source_version: "registered".into(),
        generation: "generation".into(),
        attempt: 1,
        targets: vec![(15_000, 25_000), (5, 5)],
        duration_ms: Some(10_000),
        pending_indices: vec![0, 1],
        candidates: (0..2)
            .map(|index| {
                (
                    index,
                    ChapterFrameArtifact {
                        attempt: 1,
                        id: uuid::Uuid::new_v4().simple().to_string(),
                    },
                )
            })
            .collect(),
    };
    let results = FfmpegChapterFrameRunner::new(exe.to_str().unwrap())
        .render(&request, &library::WorkControl::default())
        .unwrap();
    assert!(results[0].staged.is_ok());
    assert_eq!(
        results[1].staged.as_ref().unwrap_err(),
        "invalid_frame_timestamp"
    );
    let args = std::fs::read_to_string(args).unwrap();
    assert!(args.contains("-ss\n9.999\n"), "{args}");
}

mod service {
    //! HTTP consumes the actual service's per-target publication and retry results.
    use super::*;
    use api::chapter_frame_service::{
        ChapterFrameRenderResult, ChapterFrameRequest, ChapterFrameRunner, ChapterFrameStaged,
    };

    struct PartialRunner;
    impl ChapterFrameRunner for PartialRunner {
        fn render(
            &self,
            request: &ChapterFrameRequest,
            _: &library::WorkControl,
        ) -> Result<Vec<ChapterFrameRenderResult>, String> {
            Ok(request
                .candidates
                .iter()
                .map(|(index, artifact)| {
                    if request.attempt == 1 && *index == 1 {
                        return ChapterFrameRenderResult {
                            index: *index,
                            staged: Err("controlled read failure".into()),
                        };
                    }
                    let target = chapter_frame_artifact_path(
                        &request.video,
                        &request.generation,
                        *index,
                        artifact,
                    );
                    let staged = target.with_extension("staging.jpg");
                    image::RgbImage::from_pixel(
                        2,
                        2,
                        image::Rgb([*index as u8 * 100, request.attempt as u8 * 30, 80]),
                    )
                    .save_with_format(&staged, image::ImageFormat::Jpeg)
                    .unwrap();
                    ChapterFrameRenderResult {
                        index: *index,
                        staged: Ok(ChapterFrameStaged { staged, target }),
                    }
                })
                .collect())
        }
    }

    pub(super) async fn wait_state(
        f: &Fixture,
        state: store::ChapterFrameState,
    ) -> store::ChapterFrameTaskSnapshot {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let current = f
                    .store
                    .current_chapter_frame_task(f.files[0].file_id)
                    .unwrap()
                    .unwrap();
                if current.status.state == state {
                    break current;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("chapter service failed to reach the expected state")
    }

    async fn generate(f: &Fixture) {
        let file = &f.files[0];
        let uri = format!(
            "/api/v1/libraries/{}/items/{}/chapters/generate?file_id={}&season=1&episode=1",
            file.library_id, file.media_id, file.file_id
        );
        let response = f
            .app
            .clone()
            .oneshot(common::request(
                "POST",
                &uri,
                Some("management-secret"),
                serde_json::json!({"retry_failed": true}),
            ))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{}",
            common::json_body(response).await
        );
    }

    #[test]
    fn partial_images_are_public_and_explicit_retry_repairs_only_missing_artifacts() {
        let mut f = Fixture::new(&[UnitKey::new(1, 1)]);
        f.state = f.state.with_chapter_frame_runner(Arc::new(PartialRunner));
        let service = f.state.chapter_frames();
        f.app = api::router(f.state.clone());
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            service.start();
            let partial = wait_state(&f, store::ChapterFrameState::Partial).await;
            assert_eq!((partial.status.ready, partial.status.failed), (1, 1));
            let items = f.chapters(UnitKey::new(1, 1)).await;
            let first = items
                .iter()
                .find(|chapter| chapter["start_ms"] == 0)
                .unwrap()["image_url"]
                .as_str()
                .unwrap()
                .to_string();
            assert_eq!(f.get(&first).await.status(), StatusCode::OK);
            assert!(
                items
                    .iter()
                    .filter(|chapter| chapter["start_ms"] != 0)
                    .all(|chapter| chapter["image_url"].is_null())
            );
            let artifact = partial.targets[0].published.as_ref().unwrap();
            let path = chapter_frame_artifact_path(
                &f.files[0].path,
                &partial.status.generation,
                0,
                artifact,
            );
            let bytes = std::fs::read(&path).unwrap();
            let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
            let unchanged = f
                .chapter_request(
                    0,
                    "POST",
                    "/generate",
                    "",
                    serde_json::json!({"retry_failed":false}),
                    Some("management-secret"),
                )
                .await;
            assert_eq!(unchanged.status(), StatusCode::OK);
            let unchanged = common::json_body(unchanged).await;
            assert_eq!(unchanged["data"]["task"]["state"], "partial");
            assert_eq!(unchanged["data"]["task"]["attempt"], partial.status.attempt);
            generate(&f).await;
            let completed = wait_state(&f, store::ChapterFrameState::Completed).await;
            assert_eq!(completed.status.ready, 2);
            assert_eq!(completed.targets[0].published, partial.targets[0].published);
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            assert_eq!(
                std::fs::metadata(&path).unwrap().modified().unwrap(),
                modified
            );
            for item in f.chapters(UnitKey::new(1, 1)).await {
                assert_eq!(
                    f.get(item["image_url"].as_str().unwrap()).await.status(),
                    StatusCode::OK
                );
            }
            std::fs::remove_file(&path).unwrap();
            assert_eq!(f.get(&first).await.status(), StatusCode::NOT_FOUND);
            generate(&f).await;
            let repaired = wait_state(&f, store::ChapterFrameState::Completed).await;
            assert_ne!(
                repaired.targets[0].published,
                completed.targets[0].published
            );
            assert_eq!(
                repaired.targets[1].published,
                completed.targets[1].published
            );
            assert_eq!(f.get(&first).await.status(), StatusCode::NOT_FOUND);
            service.shutdown().await.unwrap();
        });
    }
}

mod selection {
    //! Content generations and file/unit selection never silently reuse old URLs.
    use super::*;

    #[test]
    fn switching_units_keeps_one_file_generation_and_changing_one_unit_preserves_the_union() {
        let f = Fixture::new(&[UnitKey::new(1, 1), UnitKey::new(1, 2)]);
        let file = &f.files[0];
        let marker = |unit, start| store::StoredFileMarker {
            file_id: file.file_id,
            version: file.version.clone(),
            unit,
            intro_start_ms: Some(start),
            intro_end_ms: Some(start + 5_000),
            outro_start_ms: None,
            outro_end_ms: None,
            source: "verified".into(),
            locked: true,
            updated_at: 0,
        };
        f.store
            .put_fixture_marker(&marker(UnitKey::new(1, 1), 1_000))
            .unwrap();
        f.store
            .put_fixture_marker(&marker(UnitKey::new(1, 2), 40_000))
            .unwrap();
        f.publish(0);
        let before = f
            .store
            .current_chapter_frame_task(file.file_id)
            .unwrap()
            .unwrap();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mut second_url = String::new();
            for unit in [
                UnitKey::new(1, 1),
                UnitKey::new(1, 2),
                UnitKey::new(1, 1),
                UnitKey::new(1, 2),
            ] {
                let items = f.chapters(unit).await;
                let intro = items
                    .iter()
                    .find(|chapter| chapter["marker_type"] == "IntroStart")
                    .unwrap();
                assert_eq!(
                    intro["start_ms"],
                    if unit.episode == 1 { 1_000 } else { 40_000 }
                );
                let url = intro["image_url"].as_str().unwrap();
                assert_eq!(f.get(url).await.status(), StatusCode::OK);
                if unit.episode == 2 {
                    second_url = url.to_string();
                }
                assert_eq!(
                    f.store
                        .current_chapter_frame_task(file.file_id)
                        .unwrap()
                        .unwrap()
                        .task
                        .id,
                    before.task.id
                );
            }
            f.store
                .put_fixture_marker(&marker(UnitKey::new(1, 1), 10_000))
                .unwrap();
            let changed = f
                .store
                .current_chapter_frame_task(file.file_id)
                .unwrap()
                .unwrap();
            assert!(changed.task.targets.contains(&(40_000, 45_000)));
            assert!(changed.task.targets.contains(&(10_000, 15_000)));
            assert!(!changed.task.targets.contains(&(1_000, 6_000)));
            assert_eq!(f.get(&second_url).await.status(), StatusCode::NOT_FOUND);
            f.publish(0);
            let second = f.chapters(UnitKey::new(1, 2)).await;
            let intro = second
                .iter()
                .find(|chapter| chapter["marker_type"] == "IntroStart")
                .unwrap();
            assert_eq!(intro["start_ms"], 40_000);
            assert_eq!(
                f.get(intro["image_url"].as_str().unwrap()).await.status(),
                StatusCode::OK
            );
        });
    }

    #[test]
    fn re_adopted_targets_publish_new_artifacts_and_empty_targets_reject_all_old_urls() {
        let f = Fixture::new(&[UnitKey::new(1, 1)]);
        let first = f.publish(0);
        let file = &f.files[0];
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            f.store
                .put_cached_chapters(&file.file_id.to_string(), &[chapter(5_000, 15_000)])
                .unwrap();
            let middle = f.publish(0);
            assert_eq!(f.get(&first[0].0).await.status(), StatusCode::NOT_FOUND);
            f.store
                .put_cached_chapters(
                    &file.file_id.to_string(),
                    &[chapter(20_000, 30_000), chapter(0, 10_000)],
                )
                .unwrap();
            let fresh = f.publish(0);
            assert_ne!(first[0].0, fresh[0].0);
            assert_eq!(f.get(&fresh[0].0).await.status(), StatusCode::OK);
            assert_eq!(f.get(&first[0].0).await.status(), StatusCode::NOT_FOUND);
            assert_eq!(f.get(&middle[0].0).await.status(), StatusCode::NOT_FOUND);
            f.store
                .put_cached_chapters(&file.file_id.to_string(), &[])
                .unwrap();
            assert!(f.chapters(UnitKey::new(1, 1)).await.is_empty());
            assert_eq!(f.get(&fresh[0].0).await.status(), StatusCode::NOT_FOUND);
            assert!(
                f.store
                    .current_chapter_frame_task(file.file_id)
                    .unwrap()
                    .is_none()
            );
        });
    }

    #[test]
    fn late_old_attempt_cannot_replace_or_remove_the_current_http_artifact() {
        let f = Fixture::new(&[UnitKey::new(1, 1)]);
        let file = &f.files[0];
        let snapshot = f
            .store
            .current_chapter_frame_task(file.file_id)
            .unwrap()
            .unwrap();
        let old = f
            .store
            .claim_chapter_frame_task(&snapshot.task.id)
            .unwrap()
            .unwrap();
        f.store.recover_chapter_frame_tasks().unwrap();
        let current = f.publish(0);
        let mtime = std::fs::metadata(&current[0].2)
            .unwrap()
            .modified()
            .unwrap();
        // The fenced worker publishes only its own immutable bytes after the new
        // attempt has already completed. Its old acknowledgement cannot change DB.
        for target in &old.targets {
            let path = chapter_frame_artifact_path(
                &file.path,
                &old.generation,
                target.index,
                target.candidate.as_ref().unwrap(),
            );
            image::RgbImage::from_pixel(2, 2, image::Rgb([255, 255, 255]))
                .save_with_format(path, image::ImageFormat::Jpeg)
                .unwrap();
        }
        assert!(
            !f.store
                .finish_chapter_frame_attempt(&old.task.id, old.attempt, &[ready(0), ready(1)])
                .unwrap()
        );
        for (index, artifact) in f.store.retire_chapter_frame_candidates(&old).unwrap() {
            std::fs::remove_file(chapter_frame_artifact_path(
                &file.path,
                &old.generation,
                index,
                &artifact,
            ))
            .unwrap();
        }
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            for (url, expected, path) in current {
                let response = f.get(&url).await;
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(
                    axum::body::to_bytes(response.into_body(), usize::MAX)
                        .await
                        .unwrap()
                        .as_ref(),
                    expected
                );
                assert!(path.exists());
            }
        });
        let published = f
            .store
            .current_chapter_frame_task(file.file_id)
            .unwrap()
            .unwrap();
        let path = chapter_frame_artifact_path(
            &file.path,
            &published.status.generation,
            0,
            published.targets[0].published.as_ref().unwrap(),
        );
        assert_eq!(std::fs::metadata(path).unwrap().modified().unwrap(), mtime);
    }

    #[test]
    fn a_registered_source_change_rejects_the_previous_image_identity() {
        let f = Fixture::new(&[UnitKey::new(1, 1)]);
        let frames = f.publish(0);
        let file = &f.files[0];
        std::fs::write(&file.path, b"different registered source bytes").unwrap();
        let new = f.register_replacement_source(0);
        assert_ne!(new.version.source_version, file.version.source_version);
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            assert_eq!(f.get(&frames[0].0).await.status(), StatusCode::NOT_FOUND);
        });
    }

    #[test]
    fn same_source_coverage_change_rejects_the_removed_units_published_image() {
        let f = Fixture::new(&[UnitKey::new(1, 1), UnitKey::new(1, 2)]);
        let file = &f.files[0];
        f.store
            .put_fixture_marker(&store::StoredFileMarker {
                file_id: file.file_id,
                version: file.version.clone(),
                unit: UnitKey::new(1, 2),
                intro_start_ms: Some(40_000),
                intro_end_ms: Some(45_000),
                outro_start_ms: None,
                outro_end_ms: None,
                source: "verified".into(),
                locked: true,
                updated_at: 0,
            })
            .unwrap();
        f.publish(0);
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let items = f.chapters(UnitKey::new(1, 2)).await;
            let url = items
                .iter()
                .find(|chapter| chapter["marker_type"] == "IntroStart")
                .unwrap()["image_url"]
                .as_str()
                .unwrap()
                .to_string();
            assert_eq!(f.get(&url).await.status(), StatusCode::OK);
            let updated = publish_fixture_file_units(
                &f.store,
                &FixtureFile {
                    media_id: file.media_id,
                    path: file.path.display().to_string(),
                    ..Default::default()
                },
                &[UnitKey::new(1, 1)],
            )
            .unwrap();
            assert_eq!(updated.version.source_version, file.version.source_version);
            assert_eq!(f.get(&url).await.status(), StatusCode::NOT_FOUND);
        });
    }

    #[test]
    fn a_published_task_outside_current_chapter_facts_cannot_serve_its_image() {
        let f = Fixture::new(&[UnitKey::new(1, 1)]);
        let file = &f.files[0];
        let targets = vec![(50_000, 60_000)];
        f.store
            .ensure_chapter_frame_task(
                &store::ChapterFrameTask {
                    id: "outdated-chapter-facts".into(),
                    file_id: file.file_id,
                    source_version: file.version.source_version.clone(),
                    targets_hash: chapter_frame_generation(
                        file.file_id,
                        &file.version.source_version,
                        &targets,
                        1,
                    ),
                    targets,
                },
                false,
            )
            .unwrap();
        let frames = f.publish(0);
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            assert_eq!(f.get(&frames[0].0).await.status(), StatusCode::NOT_FOUND);
        });
    }
}

mod real {
    //! Explicit local FFmpeg acceptance; no external service or remote source.
    use super::*;

    #[test]
    #[ignore = "requires an installed local ffmpeg; run explicitly for renderer acceptance"]
    fn local_ffmpeg_frames_are_decodable_through_the_public_image_route() {
        let mut f = Fixture::new(&[UnitKey::new(1, 1)]);
        let file = &f.files[0];
        let output = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=64x36:rate=2",
                "-t",
                "2",
                "-c:v",
                "mpeg4",
                "-threads",
                "1",
                "-y",
            ])
            .arg(&file.path)
            .output()
            .expect("installed local ffmpeg");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        f.files[0] = f.register_replacement_source(0);
        f.store
            .put_cached_chapters(
                &f.files[0].file_id.to_string(),
                &[chapter(0, 1_000), chapter(1_000, 2_000)],
            )
            .unwrap();
        f.store
            .put_cached_chapters(&f.files[1].file_id.to_string(), &[])
            .unwrap();
        f.state = f.state.with_chapter_frame_runner(Arc::new(
            api::chapter_frame_service::worker::FfmpegChapterFrameRunner::default(),
        ));
        f.app = api::router(f.state.clone());
        let service = f.state.chapter_frames();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            service.start();
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    let current = f
                        .store
                        .current_chapter_frame_task(f.files[0].file_id)
                        .unwrap()
                        .unwrap();
                    match current.status.state {
                        store::ChapterFrameState::Completed => break,
                        store::ChapterFrameState::Failed | store::ChapterFrameState::Partial => {
                            panic!("{current:?}")
                        }
                        _ => tokio::time::sleep(std::time::Duration::from_millis(5)).await,
                    }
                }
            })
            .await
            .unwrap();
            for item in f.chapters(UnitKey::new(1, 1)).await {
                let response = f.get(item["image_url"].as_str().unwrap()).await;
                assert_eq!(response.status(), StatusCode::OK);
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let image =
                    image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg).unwrap();
                assert_eq!(image.width(), 960);
                assert!(image.height() > 0);
            }
            service.shutdown().await.unwrap();
        });
    }
}

mod cold {
    //! The cold chapter resolver creates durable work without a running dispatcher.
    use super::*;

    struct Chapters;
    impl api::marker_resolver::ChapterProbe for Chapters {
        fn probe(&self, _: &Path) -> Option<Vec<marker::Chapter>> {
            Some(vec![
                marker::Chapter {
                    start_ms: 0,
                    end_ms: 10_000,
                    title: Some("Opening".into()),
                },
                marker::Chapter {
                    start_ms: 10_000,
                    end_ms: 20_000,
                    title: Some("Content".into()),
                },
            ])
        }
    }

    #[test]
    fn cold_resolver_persists_its_visible_timeline_and_frame_obligation() {
        let mut f = Fixture::new(&[UnitKey::new(1, 1)]);
        f.store
            .clear_cached_chapters(&f.files[0].file_id.to_string())
            .unwrap();
        f.state = f.state.with_chapter_probe(Arc::new(Chapters));
        f.app = api::router(f.state.clone());
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let items = f.chapters(UnitKey::new(1, 1)).await;
            let current = f
                .store
                .current_chapter_frame_task(f.files[0].file_id)
                .unwrap()
                .expect("cold resolution must commit a durable frame obligation");
            let mut visible = items
                .iter()
                .map(|item| {
                    (
                        item["start_ms"].as_i64().unwrap(),
                        item["end_ms"].as_i64().unwrap(),
                    )
                })
                .collect::<Vec<_>>();
            visible.sort_unstable();
            visible.dedup();
            assert_eq!(current.task.targets, visible);
            assert_eq!(current.status.state, store::ChapterFrameState::Queued);
            let old_id = current.task.id;
            assert_eq!(f.chapters(UnitKey::new(1, 1)).await, items);
            assert_eq!(
                f.store
                    .current_chapter_frame_task(f.files[0].file_id)
                    .unwrap()
                    .unwrap()
                    .task
                    .id,
                old_id
            );
            f.publish(0);
            for item in f.chapters(UnitKey::new(1, 1)).await {
                assert_eq!(
                    f.get(item["image_url"].as_str().unwrap()).await.status(),
                    StatusCode::OK
                );
            }
        });
    }
}

mod metadata {
    //! Metadata publication must dispatch replacement images after the service is idle.
    use super::*;
    use api::chapter_frame_service::{
        ChapterFrameRenderResult, ChapterFrameRequest, ChapterFrameRunner, ChapterFrameStaged,
    };
    use std::time::Duration;

    struct DurationTracks;
    impl api::probe_manager::TracksProbe for DurationTracks {
        fn probe(
            &self,
            _: &Path,
            _: &library::WorkControl,
        ) -> Result<(library::Tracks, Option<i64>), library::LibraryError> {
            Ok((library::Tracks::default(), Some(20_000)))
        }
    }

    struct Frames;
    impl ChapterFrameRunner for Frames {
        fn render(
            &self,
            request: &ChapterFrameRequest,
            _: &library::WorkControl,
        ) -> Result<Vec<ChapterFrameRenderResult>, String> {
            Ok(request
                .candidates
                .iter()
                .map(|(index, artifact)| {
                    let target = chapter_frame_artifact_path(
                        &request.video,
                        &request.generation,
                        *index,
                        artifact,
                    );
                    let staged = target.with_extension("staging.jpg");
                    image::RgbImage::from_pixel(2, 2, image::Rgb([30, 60, 90]))
                        .save_with_format(&staged, image::ImageFormat::Jpeg)
                        .unwrap();
                    ChapterFrameRenderResult {
                        index: *index,
                        staged: Ok(ChapterFrameStaged { staged, target }),
                    }
                })
                .collect())
        }
    }

    fn fixture() -> Fixture {
        // The synchronous test constructs ApiState before entering a runtime, so
        // only the explicitly installed fake media engines can be started below.
        let mut f = Fixture::new(&[UnitKey::new(1, 1)]);
        for file in &f.files {
            f.store
                .put_cached_chapters(&file.file_id.to_string(), &[])
                .unwrap();
        }
        let file = &f.files[0];
        assert!(
            !f.store
                .get_library(&file.library_id.to_string())
                .unwrap()
                .unwrap()
                .enable_fingerprint
        );
        f.store
            .publish_probe_result(
                file.file_id,
                &store::library_write::probe::ProbePublication {
                    expected: &file.version,
                    tracks_version: store::library_write::probe::CURRENT_TRACKS_VERSION,
                    resolution: None,
                    codec: None,
                    hdr: store::library_write::probe::Observed::NotObserved,
                    duration_ms: Some(10_000),
                    details: None,
                },
                1,
            )
            .unwrap();
        f.store
            .put_fixture_marker(&store::StoredFileMarker {
                file_id: file.file_id,
                version: file.version.clone(),
                unit: UnitKey::new(1, 1),
                intro_start_ms: Some(3_000),
                intro_end_ms: Some(5_000),
                outro_start_ms: None,
                outro_end_ms: None,
                source: "verified".into(),
                locked: true,
                updated_at: 0,
            })
            .unwrap();
        f.state.probe = Arc::new(
            api::probe_manager::ProbeManager::new(f.state.store())
                .unwrap()
                .with_tracks_probe(Arc::new(DurationTracks)),
        );
        f.state = f.state.with_chapter_frame_runner(Arc::new(Frames));
        f.app = api::router(f.state.clone());
        f
    }

    fn last_image(file: domain::LedgerId, snapshot: &store::ChapterFrameTaskSnapshot) -> String {
        let target = snapshot.targets.last().unwrap();
        let artifact = target.published.as_ref().unwrap();
        format!(
            "/chapters/{file}/{}?generation={}&artifact={}-{}",
            target.index, snapshot.status.generation, artifact.attempt, artifact.id
        )
    }

    async fn probe_duration(f: &Fixture) {
        let row = f
            .store
            .file_coverage_by_id(f.files[0].file_id)
            .unwrap()
            .unwrap();
        assert!(f.state.probe.enqueue_force(api::probe_manager::ProbeUnit {
            kind: row.file.kind,
            row,
            force_fingerprint: false,
            reuse_fingerprint_cache: false,
            overwrite_markers: false,
            reuse_media_info_cache: false,
            marker_refresh_id: None,
            job_id: None,
        }));
        assert!(f.state.probe.try_start_workers());
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let job = f
                    .store
                    .latest_probe_job_for_scope(&format!("ledger:{}", f.files[0].file_id))
                    .unwrap()
                    .unwrap();
                if !job.is_active() {
                    assert_eq!(job.status, "succeeded");
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("metadata job must finish without a marker publication");
    }

    #[test]
    fn duration_only_metadata_publication_wakes_the_idle_frame_service() {
        let f = fixture();
        let file = &f.files[0];
        let marker = f
            .store
            .get_file_marker(file.file_id, UnitKey::new(1, 1))
            .unwrap()
            .unwrap();
        let service = f.state.chapter_frames();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            service.start();
            let old = super::service::wait_state(&f, store::ChapterFrameState::Completed).await;
            tokio::time::timeout(Duration::from_secs(5), async {
                while service.pending_memory() != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("chapter frame pending_memory must drain");
            assert_eq!(service.dispatch_once().await.unwrap(), 0);
            // Let both workers finish their empty refill and await the next wakeup.
            tokio::time::sleep(Duration::from_millis(30)).await;
            let old_url = last_image(file.file_id, &old);
            assert_eq!(f.get(&old_url).await.status(), StatusCode::OK);
            probe_duration(&f).await;
            let row = f.store.file_coverage_by_id(file.file_id).unwrap().unwrap();
            assert_eq!(row.file.duration_ms, Some(20_000));
            assert_eq!(row.file.version, file.version);
            assert_eq!(
                f.store
                    .get_file_marker(file.file_id, UnitKey::new(1, 1))
                    .unwrap()
                    .unwrap(),
                marker
            );
            assert_eq!(f.get(&old_url).await.status(), StatusCode::NOT_FOUND);
            let replacement = f
                .store
                .current_chapter_frame_task(file.file_id)
                .unwrap()
                .unwrap();
            assert_ne!(replacement.task.id, old.task.id);
            assert_eq!(replacement.task.targets.last(), Some(&(5_000, 20_000)));
            assert_eq!(
                f.store
                    .chapter_frame_task_status(&old.task.id)
                    .unwrap()
                    .unwrap()
                    .state,
                store::ChapterFrameState::Superseded
            );
            let completed = tokio::time::timeout(
                Duration::from_secs(2),
                super::service::wait_state(&f, store::ChapterFrameState::Completed),
            )
            .await;
            f.state.probe.shutdown_workers().await.unwrap();
            service.shutdown().await.unwrap();
            let completed = completed.unwrap_or_else(|error| {
                panic!(
                    "duration publication did not dispatch replacement: {error}; current={:?}",
                    f.store.current_chapter_frame_task(file.file_id).unwrap()
                )
            });
            let response = f.get(&last_image(file.file_id, &completed)).await;
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg).is_ok());
        });
    }
}

mod status {
    //! Selected-file HTTP status is read-only and reports actual immutable images.
    use super::*;
    use serde_json::json;

    impl Fixture {
        pub(super) async fn chapter_request(
            &self,
            which: usize,
            method: &str,
            action: &str,
            extra: &str,
            body: Value,
            token: Option<&str>,
        ) -> axum::response::Response {
            let file = &self.files[which];
            let url = format!(
                "/api/v1/libraries/{}/items/{}/chapters{action}?file_id={}&season=1&episode=1{extra}",
                file.library_id, file.media_id, file.file_id
            );
            self.app
                .clone()
                .oneshot(common::request(method, &url, token, body))
                .await
                .unwrap()
        }
        pub(super) async fn frame_status(&self, which: usize, extra: &str) -> Value {
            let response = self
                .chapter_request(
                    which,
                    "GET",
                    "/frame-status",
                    extra,
                    Value::Null,
                    Some("management-secret"),
                )
                .await;
            assert_eq!(response.status(), StatusCode::OK);
            common::json_body(response).await["data"].clone()
        }
    }

    #[test]
    fn chapter_status_selects_file_and_detects_recurrent_task_identity() {
        let f = Fixture::new(&[UnitKey::new(1, 1)]);
        let a = f
            .store
            .current_chapter_frame_task(f.files[0].file_id)
            .unwrap()
            .unwrap();
        let b = f
            .store
            .current_chapter_frame_task(f.files[1].file_id)
            .unwrap()
            .unwrap();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            assert_eq!(f.frame_status(0, "").await["task"]["task_id"], a.task.id);
            assert_eq!(f.frame_status(1, "").await["task"]["task_id"], b.task.id);
            let old = format!("&task_id=historical-a&generation={}", a.status.generation);
            let current = f.frame_status(0, &old).await;
            assert_eq!(current["superseded"], true);
            assert_eq!(current["task"]["task_id"], a.task.id);
            for extra in ["&task_id=alone", "&generation=alone"] {
                assert_eq!(
                    f.chapter_request(
                        0,
                        "GET",
                        "/frame-status",
                        extra,
                        Value::Null,
                        Some("management-secret")
                    )
                    .await
                    .status(),
                    StatusCode::BAD_REQUEST
                );
            }
            assert_eq!(
                f.chapter_request(0, "GET", "/frame-status", "", Value::Null, None)
                    .await
                    .status(),
                StatusCode::UNAUTHORIZED
            );
            let result = f
                .chapter_request(
                    0,
                    "POST",
                    "/generate",
                    "",
                    json!({"retry_failed": false}),
                    Some("management-secret"),
                )
                .await;
            assert_eq!(result.status(), StatusCode::OK);
            let result = common::json_body(result).await;
            assert_eq!(result["data"]["task"]["task_id"], a.task.id);
            assert_eq!(result["data"]["task"]["state"], "queued");
            assert_eq!(result["data"]["empty"], false);
            let again = f
                .chapter_request(
                    0,
                    "POST",
                    "/generate",
                    "",
                    json!({"retry_failed": false}),
                    Some("management-secret"),
                )
                .await;
            assert_eq!(common::json_body(again).await["data"], result["data"]);
        });
    }

    #[test]
    fn completed_status_projects_missing_or_corrupt_artifacts_without_repairing() {
        for corrupt in [false, true] {
            let f = Fixture::new(&[UnitKey::new(1, 1)]);
            let frames = f.publish(0);
            let before = f
                .store
                .current_chapter_frame_task(f.files[0].file_id)
                .unwrap()
                .unwrap();
            let modified = std::fs::metadata(&frames[1].2).unwrap().modified().unwrap();
            if corrupt {
                std::fs::write(&frames[0].2, b"corrupt").unwrap();
            } else {
                std::fs::remove_file(&frames[0].2).unwrap();
            }
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let status = f.frame_status(0, "").await;
                assert_eq!(status["task"]["state"], "partial");
                assert_eq!(status["task"]["ready"], 1);
                assert_eq!(status["task"]["failed"], 1);
                assert!(status["task"]["targets"][0]["error"].is_string());
                assert_eq!(
                    f.store
                        .current_chapter_frame_task(f.files[0].file_id)
                        .unwrap()
                        .unwrap(),
                    before
                );
                let repaired = f
                    .chapter_request(
                        0,
                        "POST",
                        "/generate",
                        "",
                        json!({"retry_failed": true}),
                        Some("management-secret"),
                    )
                    .await;
                assert_eq!(repaired.status(), StatusCode::OK);
                assert_eq!(
                    common::json_body(repaired).await["data"]["task"]["state"],
                    "queued"
                );
            });
            let after = f
                .store
                .current_chapter_frame_task(f.files[0].file_id)
                .unwrap()
                .unwrap();
            assert_eq!(after.targets[1].published, before.targets[1].published);
            assert_eq!(
                std::fs::metadata(&frames[1].2).unwrap().modified().unwrap(),
                modified
            );
        }
    }

    #[test]
    fn chapter_status_rejects_wrong_library_media_unit_and_missing_file() {
        let f = Fixture::new(&[UnitKey::new(1, 1)]);
        let file = &f.files[0];
        let other = f
            .store
            .create_library(
                MediaKind::Tv,
                "Private",
                &[f._temp.path().join("private").to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let missing = format!(
                "/api/v1/libraries/{}/items/{}/chapters/frame-status?season=1&episode=1",
                file.library_id, file.media_id
            );
            let response = f
                .app
                .clone()
                .oneshot(common::request(
                    "GET",
                    &missing,
                    Some("management-secret"),
                    Value::Null,
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            for suffix in [
                format!("{}/items/{}", other.id, file.media_id),
                format!("{}/items/{}", file.library_id, MediaId::new()),
            ] {
                let url = format!(
                    "/api/v1/libraries/{suffix}/chapters/frame-status?file_id={}&season=1&episode=1",
                    file.file_id
                );
                let response = f
                    .app
                    .clone()
                    .oneshot(common::request(
                        "GET",
                        &url,
                        Some("management-secret"),
                        Value::Null,
                    ))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
            }
            assert_eq!(
                f.chapter_request(
                    0,
                    "GET",
                    "/frame-status",
                    "&episode=2",
                    Value::Null,
                    Some("management-secret")
                )
                .await
                .status(),
                StatusCode::BAD_REQUEST
            );
            let url = format!(
                "/api/v1/libraries/{}/items/{}/chapters/frame-status?file_id={}&season=1&episode=2",
                file.library_id, file.media_id, file.file_id
            );
            let response = f
                .app
                .clone()
                .oneshot(common::request(
                    "GET",
                    &url,
                    Some("management-secret"),
                    Value::Null,
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        });
    }

    #[test]
    fn empty_targets_supersede_old_tracking_without_creating_a_task() {
        let f = Fixture::new(&[UnitKey::new(1, 1)]);
        let old = f
            .store
            .current_chapter_frame_task(f.files[0].file_id)
            .unwrap()
            .unwrap();
        f.store
            .clear_cached_chapters(&f.files[0].file_id.to_string())
            .unwrap();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let status = f
                .frame_status(
                    0,
                    &format!(
                        "&task_id={}&generation={}",
                        old.task.id, old.status.generation
                    ),
                )
                .await;
            assert_eq!(
                status,
                json!({"task": null, "empty": true, "superseded": true})
            );
            let result = f
                .chapter_request(
                    0,
                    "POST",
                    "/generate",
                    "",
                    json!({"retry_failed": false}),
                    Some("management-secret"),
                )
                .await;
            assert_eq!(result.status(), StatusCode::OK);
            assert_eq!(
                common::json_body(result).await["data"],
                json!({"task":null,"empty":true})
            );
        });
    }
}

mod status_selection {
    //! Ownership, recurrent content and distinct versions through the public router.
    use super::*;
    use serde_json::json;

    #[test]
    fn current_status_detects_actual_a_b_a_recurrence() {
        let f = Fixture::new(&[UnitKey::new(1, 1)]);
        let file = &f.files[0];
        let a = f
            .store
            .current_chapter_frame_task(file.file_id)
            .unwrap()
            .unwrap();
        f.store
            .put_cached_chapters(&file.file_id.to_string(), &[chapter(100, 200)])
            .unwrap();
        f.store
            .put_cached_chapters(
                &file.file_id.to_string(),
                &[chapter(0, 10_000), chapter(20_000, 30_000)],
            )
            .unwrap();
        let recurrent = f
            .store
            .current_chapter_frame_task(file.file_id)
            .unwrap()
            .unwrap();
        assert_eq!(a.status.generation, recurrent.status.generation);
        assert_ne!(a.task.id, recurrent.task.id);
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let observed = f
                .frame_status(
                    0,
                    &format!("&task_id={}&generation={}", a.task.id, a.status.generation),
                )
                .await;
            assert_eq!(observed["superseded"], true);
            assert_eq!(observed["task"]["task_id"], recurrent.task.id);
        });
    }

    #[test]
    fn selected_versions_keep_distinct_chapters_tasks_and_generated_images() {
        let f = Fixture::new(&[UnitKey::new(1, 1)]);
        f.store
            .put_cached_chapters(&f.files[1].file_id.to_string(), &[chapter(40_000, 50_000)])
            .unwrap();
        let first = f.publish(0);
        let second = f.publish(1);
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            for (which, start, image) in [(0, 0, &first[0].0), (1, 40_000, &second[0].0)] {
                let response = f
                    .chapter_request(which, "GET", "", "", Value::Null, Some("management-secret"))
                    .await;
                assert_eq!(response.status(), StatusCode::OK);
                let body = common::json_body(response).await;
                let selected = body["data"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|item| item["start_ms"] == start)
                    .unwrap();
                assert_eq!(selected["image_url"], *image);
                let response = f
                    .chapter_request(
                        which,
                        "POST",
                        "/generate",
                        "",
                        json!({"retry_failed": false}),
                        Some("management-secret"),
                    )
                    .await;
                let generated = common::json_body(response).await;
                assert_eq!(generated["data"]["task"]["state"], "completed");
                assert_eq!(
                    generated["data"]["task"],
                    f.frame_status(which, "").await["task"]
                );
            }
        });
    }

    #[test]
    fn member_status_is_visible_only_in_authorized_library_and_generate_stays_admin() {
        let f = Fixture::new(&[UnitKey::new(1, 1)]);
        let user = domain::User {
            id: domain::UserId::new(),
            login: "viewer".into(),
            enabled: true,
            role: domain::UserRole::Member,
        };
        f.store.insert_user(&user).unwrap();
        f.store.set_user_token(user.id, "member-fixture").unwrap();
        let file = &f.files[0];
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            assert_eq!(
                f.chapter_request(
                    0,
                    "GET",
                    "/frame-status",
                    "",
                    Value::Null,
                    Some("member-fixture")
                )
                .await
                .status(),
                StatusCode::OK
            );
            assert_eq!(
                f.chapter_request(
                    0,
                    "POST",
                    "/generate",
                    "",
                    json!({"retry_failed": false}),
                    Some("member-fixture")
                )
                .await
                .status(),
                StatusCode::FORBIDDEN
            );
            f.store
                .update_library(
                    &file.library_id.to_string(),
                    None,
                    None,
                    Some(("selected", true, &[])),
                )
                .unwrap();
            let current = f
                .store
                .current_chapter_frame_task(file.file_id)
                .unwrap()
                .unwrap();
            let response = f
                .chapter_request(
                    0,
                    "GET",
                    "/frame-status",
                    &format!(
                        "&task_id={}&generation={}",
                        current.task.id, current.status.generation
                    ),
                    Value::Null,
                    Some("member-fixture"),
                )
                .await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert!(
                !common::json_body(response)
                    .await
                    .to_string()
                    .contains(&current.task.id)
            );
        });
    }

    #[test]
    fn disabled_chapter_images_are_rejected_instead_of_reported_as_empty() {
        let f = Fixture::new(&[UnitKey::new(1, 1)]);
        f.store
            .set_library_switch_settings(
                &f.files[0].library_id.to_string(),
                None,
                None,
                Some(false),
                None,
                None,
            )
            .unwrap();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let response = f
                .chapter_request(
                    0,
                    "POST",
                    "/generate",
                    "",
                    json!({"retry_failed":false}),
                    Some("management-secret"),
                )
                .await;
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(
                common::json_body(response).await["error"]["code"],
                "chapters.disabled"
            );
        });
    }
}

mod browser {
    //! Explicitly ignored loopback browser fixture. No production control endpoint.
    use super::*;
    use api::chapter_frame_service::{
        ChapterFrameRenderResult, ChapterFrameRequest, ChapterFrameRunner, ChapterFrameStaged,
    };

    struct BrowserFrames {
        control: std::path::PathBuf,
    }
    impl ChapterFrameRunner for BrowserFrames {
        fn render(
            &self,
            request: &ChapterFrameRequest,
            work: &library::WorkControl,
        ) -> Result<Vec<ChapterFrameRenderResult>, String> {
            while !self.control.join("release").exists() {
                if work.is_cancelled() {
                    return Err("browser fixture stopped".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Ok(request
                .candidates
                .iter()
                .map(|(index, artifact)| {
                    if request
                        .video
                        .file_stem()
                        .is_some_and(|name| name == "first")
                        && request.attempt == 1
                        && *index == 1
                    {
                        return ChapterFrameRenderResult {
                            index: *index,
                            staged: Err("controlled first-attempt failure".into()),
                        };
                    }
                    let target = chapter_frame_artifact_path(
                        &request.video,
                        &request.generation,
                        *index,
                        artifact,
                    );
                    let staged = target.with_extension("staging.jpg");
                    image::RgbImage::from_pixel(
                        320,
                        180,
                        image::Rgb([
                            if request
                                .video
                                .file_stem()
                                .is_some_and(|name| name == "first")
                            {
                                180
                            } else {
                                40
                            },
                            40 + (*index % 5) as u8 * 30,
                            120,
                        ]),
                    )
                    .save_with_format(&staged, image::ImageFormat::Jpeg)
                    .unwrap();
                    ChapterFrameRenderResult {
                        index: *index,
                        staged: Ok(ChapterFrameStaged { staged, target }),
                    }
                })
                .collect())
        }
    }
    struct NoChapters;
    impl api::marker_resolver::ChapterProbe for NoChapters {
        fn probe(&self, _: &Path) -> Option<Vec<marker::Chapter>> {
            Some(vec![])
        }
    }

    fn replace_browser_source(store: &api::Store, file_id: domain::LedgerId) {
        let row = store.file_coverage_by_id(file_id).unwrap().unwrap();
        std::fs::write(
            &row.file.path,
            format!(
                "local browser replacement {:?}",
                std::time::SystemTime::now()
            ),
        )
        .unwrap();
        let observed = library::observe_source(&row.file.path).unwrap();
        let scope = store::library_write::WriteScope {
            library_id: row.file.library_id,
            config_revision: store
                .library_config_revision(&row.file.library_id.to_string())
                .unwrap(),
        };
        store
            .replace_file_source(&scope, file_id, &row.file.version, &observed, 1)
            .unwrap();
        store
            .put_cached_chapters(
                &file_id.to_string(),
                &[chapter(0, 10_000), chapter(20_000, 30_000)],
            )
            .unwrap();
    }

    fn prepare_browser() -> (Fixture, std::path::PathBuf) {
        let mut f = Fixture::new(&[UnitKey::new(1, 1)]);
        let control = f._temp.path().join("control");
        std::fs::create_dir(&control).unwrap();
        let second = &f.files[1];
        f.store
            .put_cached_chapters(&second.file_id.to_string(), &[])
            .unwrap();
        f.store
            .put_fixture_marker(&store::StoredFileMarker {
                file_id: second.file_id,
                version: second.version.clone(),
                unit: UnitKey::new(1, 1),
                intro_start_ms: Some(40_000),
                intro_end_ms: Some(50_000),
                outro_start_ms: None,
                outro_end_ms: None,
                source: "voiceprint".into(),
                locked: true,
                updated_at: 1,
            })
            .unwrap();
        let third_path = f._temp.path().join("episodes/episode-two.mkv");
        std::fs::write(&third_path, b"local browser fixture").unwrap();
        let third = publish_fixture_file_units(
            &f.store,
            &FixtureFile {
                media_id: second.media_id,
                path: third_path.display().to_string(),
                ..Default::default()
            },
            &[UnitKey::new(1, 2)],
        )
        .unwrap();
        f.store
            .put_cached_chapters(
                &third.file_id.to_string(),
                &[chapter(60_000, 70_000), chapter(70_000, 80_000)],
            )
            .unwrap();
        f.files.push(third);
        // All inputs are local and already cached; no production ffprobe/remote reader is needed.
        f.state = f
            .state
            .with_chapter_probe(Arc::new(NoChapters))
            .with_chapter_frame_runner(Arc::new(BrowserFrames {
                control: control.clone(),
            }));
        let admin = f.store.admin_user_id().unwrap();
        f.store.set_password(admin, "browser-fixture-pass").unwrap();
        f.app = api::router(f.state.clone());
        (f, control)
    }

    #[test]
    #[ignore = "manual loopback browser fixture; launch compiled test binary outside build lock"]
    fn chapter_frame_browser() {
        let (f, control) = prepare_browser();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            println!(
                "B3_BROWSER_BACKEND=http://{}",
                listener.local_addr().unwrap()
            );
            println!("B3_BROWSER_CONTROL={}", control.display());
            println!(
                "B3_BROWSER_DETAIL=/library/{}/item/{}",
                f.files[0].library_id, f.files[0].media_id
            );
            for (index, file) in f.files.iter().enumerate() {
                println!("B3_BROWSER_FILE_{index}={}", file.file_id);
            }
            println!("B3_BROWSER_LOGIN=admin (password in task-3-report.md)");
            let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
            let app = f.app.clone();
            let server = tokio::spawn(async move {
                axum::serve(listener, app)
                    .with_graceful_shutdown(async {
                        let _ = shutdown_rx.await;
                    })
                    .await
                    .unwrap();
            });
            let service = f.state.chapter_frames();
            let mut started = false;
            loop {
                if control.join("stop").exists() {
                    break;
                }
                if !started && control.join("start").exists() {
                    service.start();
                    started = true;
                }
                if control.join("replace-source").exists() {
                    let store = f.state.store();
                    let file = f.files[0].file_id;
                    tokio::task::spawn_blocking(move || replace_browser_source(&store, file))
                        .await
                        .unwrap();
                    std::fs::remove_file(control.join("replace-source")).unwrap();
                    service.notify_pending();
                }
                for (command, chapters) in [
                    (
                        "source-b",
                        vec![chapter(5_000, 15_000), chapter(15_000, 25_000)],
                    ),
                    (
                        "source-a",
                        vec![chapter(0, 10_000), chapter(20_000, 30_000)],
                    ),
                    ("empty", vec![]),
                ] {
                    let command = control.join(command);
                    if command.exists() {
                        let store = f.state.store();
                        let file = f.files[0].file_id;
                        tokio::task::spawn_blocking(move || {
                            store
                                .put_cached_chapters(&file.to_string(), &chapters)
                                .unwrap()
                        })
                        .await
                        .unwrap();
                        std::fs::remove_file(command).unwrap();
                        service.notify_pending();
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            std::fs::write(control.join("release"), []).unwrap();
            service.shutdown().await.unwrap();
            let _ = shutdown.send(());
            server.await.unwrap();
        });
    }
}
