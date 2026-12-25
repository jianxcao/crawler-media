#[test]
fn fresh_fingerprint_replaces_stale_unlocked_intro_marker() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    store
        .create_library(
            MediaKind::Tv,
            "Fixture",
            &[tmp.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let media_id = domain::MediaId::new();
    store
        .insert_media(&domain::Media {
            id: media_id,
            kind: MediaKind::Tv,
            title: "万神殿".into(),
            year: None,
            original_title: None,
            aliases: Vec::new(),
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();
    let mut row = super::super::test_support::coverage(
        media_id,
        &tmp.path().join("Pantheon.S01E01.mkv").display().to_string(),
        Some(1),
        Some(1),
    );
    std::fs::write(&row.file.path, b"fixture").unwrap();
    super::super::test_support::publish_into(&store, &mut row);
    store
        .put_fixture_marker(&crate::store::StoredFileMarker {
            intro_start_ms: Some(0),
            intro_end_ms: Some(104_000),
            outro_start_ms: None,
            outro_end_ms: None,
            source: "theintrodb".into(),
            locked: false,
            updated_at: 0,
            ..store::test_support::fixture_marker(
                &store,
                media_id,
                domain::UnitKey::new(1, 1),
            )
        })
        .unwrap();

    persist_marker(
        &store,
        &[row.clone()],
        crate::store::StoredFileMarker {
            intro_start_ms: Some(0),
            intro_end_ms: Some(180_000),
            outro_start_ms: Some(1_000_000),
            outro_end_ms: Some(1_100_000),
            source: "fingerprint".into(),
            locked: false,
            updated_at: 0,
            ..store::test_support::fixture_marker(
                &store,
                media_id,
                domain::UnitKey::new(1, 1),
            )
        },
        false,
    )
    .unwrap();

    let marker = store
        .get_fixture_marker(media_id, Some(1), Some(1))
        .unwrap()
        .unwrap();
    assert_eq!(marker.intro_end_ms, Some(180_000));
    assert_eq!(marker.outro_start_ms, Some(1_000_000));
    assert_eq!(marker.source, "fingerprint");
}

fn fingerprint_marker(store: &Store, media_id: domain::MediaId) -> crate::store::StoredFileMarker {
    crate::store::StoredFileMarker {
        intro_start_ms: Some(0),
        intro_end_ms: Some(90_000),
        outro_start_ms: Some(1_000_000),
        outro_end_ms: Some(1_060_000),
        source: "fingerprint".into(),
        locked: false,
        updated_at: 0,
        ..store::test_support::fixture_marker(
            store,
            media_id,
            domain::UnitKey::new(1, 1),
        )
    }
}

fn tv_episode(
    tmp: &tempfile::TempDir,
) -> (
    Store,
    domain::MediaId,
    domain::FileCoverage,
    crate::store::Library,
) {
    let store = Store::open(tmp.path()).unwrap();
    // `library_files` 只能登记在某个 Library 的根之下；文件放在 tmp 根，库也以它生根。
    let library = store
        .create_library(
            MediaKind::Tv,
            "Fixture",
            &[tmp.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    store
        .set_library_switch_settings(&library.id, None, None, Some(true), None, None)
        .unwrap();
    let media_id = domain::MediaId::new();
    store
        .insert_media(&domain::Media {
            id: media_id,
            kind: MediaKind::Tv,
            title: "喜剧之王".into(),
            year: Some(2026),
            original_title: None,
            aliases: Vec::new(),
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();
    let video = tmp.path().join("episode.strm");
    std::fs::write(&video, "https://cdn.example.test/episode.mkv\n").unwrap();
    let mut row = super::super::test_support::coverage(
        media_id,
        &video.display().to_string(),
        Some(1),
        Some(1),
    );
    super::super::test_support::publish_into(&store, &mut row);
    (store, media_id, row, library)
}

/// 假 ffmpeg：把参数记到固定文件并复制一张有效 JPEG。路径写死在脚本里，
/// 后台抓帧线程不读环境变量，并行测试也不会互相清掉。
fn recording_ffmpeg(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let ffmpeg = bin.join("ffmpeg");
    let args = dir.join("ffmpeg-args");
    let jpeg = dir.join("fixture.jpg");
    image::RgbImage::from_pixel(2, 2, image::Rgb([25, 50, 75]))
        .save_with_format(&jpeg, image::ImageFormat::Jpeg).unwrap();
    std::fs::write(
        &ffmpeg,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\nprintf '\\n---\\n' >> '{}'\nout=\nwhile [ $# -gt 0 ]; do out=\"$1\"; shift; done\ncp '{}' \"$out\"\n",
            args.display(),
            args.display(),
            jpeg.display(),
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
        seal_executable(&ffmpeg);
    }
    (ffmpeg, args)
}

/// 后台章节抓帧工作的**完成同步点**：等 registry 上该 library 的 lease 全部归还。
///
/// 这里不用固定 sleep / 重试：`wait_idle` 由 lease drop 时的 `notify_waiters`
/// 唤醒，属于确定性同步；超时只是"真卡死时不要挂住测试"的失败检测，
/// 不是同步手段（负载下 2s 太紧会把正常的慢完成误判成失败，DB16）。
const WORK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn chapter_service(
    store: &std::sync::Arc<Store>,
    registry: &std::sync::Arc<crate::library_lifecycle::LibraryWorkRegistry>,
    ffmpeg: &std::path::Path,
) -> std::sync::Arc<crate::chapter_frame_service::ChapterFrameService> {
    std::sync::Arc::new(
        crate::chapter_frame_service::ChapterFrameService::with_runner(
            store.clone(),
            registry.clone(),
            std::sync::Arc::new(
                crate::chapter_frame_service::worker::FfmpegChapterFrameRunner::new(
                    ffmpeg.display().to_string(),
                ),
            ),
        ),
    )
}

#[tokio::test]
async fn fingerprint_marker_extracts_scene_frames_when_library_enables_them() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, media_id, row, library) = tv_episode(&tmp);
    store
        .set_library_switch_settings(&library.id, None, None, Some(true), None, None)
        .unwrap();

    let (ffmpeg, args) = recording_ffmpeg(tmp.path());
    let _updates = persist_marker(
        &store,
        std::slice::from_ref(&row),
        fingerprint_marker(&store, media_id),
        false,
    )
    .unwrap();
    let store = std::sync::Arc::new(store);
    let registry = std::sync::Arc::new(crate::library_lifecycle::LibraryWorkRegistry::default());
    let service = chapter_service(&store, &registry, &ffmpeg);
    service.start();
    service.notify_pending();
    // 必须等抓帧任务**终态**再读参数文件：`args` 由 shell 的 `>>` 重定向先建后写，
    // 只等"文件出现"或 lease 归还会读到还没写入内容的空文件（DB16）。
    tokio::time::timeout(WORK_TIMEOUT, async {
        loop {
            let terminal = store
                .as_ref()
                .chapter_frame_task_counts()
                .unwrap()
                .terminal();
            if terminal > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("background chapter frame work did not finish");
    let _ = service.shutdown().await;
    assert_eq!(store.chapter_frame_task_counts().unwrap().completed, 1);
    let recorded = std::fs::read_to_string(&args).unwrap_or_default();
    assert!(
        recorded.contains("-frames:v"),
        "开启生成章节后，声纹写入片头片尾必须后台抓场景图: {recorded}"
    );
}

#[test]
fn fingerprint_marker_skips_scene_frames_when_library_disables_them() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, media_id, row, library) = tv_episode(&tmp);
    store
        .set_library_switch_settings(&library.id, None, None, Some(false), None, None)
        .unwrap();

    let (ffmpeg, args) = recording_ffmpeg(tmp.path());
    let _updates = persist_marker(
        &store,
        std::slice::from_ref(&row),
        fingerprint_marker(&store, media_id),
        false,
    )
    .unwrap();
    let store = std::sync::Arc::new(store);
    let registry = std::sync::Arc::new(crate::library_lifecycle::LibraryWorkRegistry::default());
    let service = chapter_service(&store, &registry, &ffmpeg);
    service.notify_pending();
    assert!(
        !args.is_file(),
        "关闭生成章节后，声纹写入片头片尾不得抓场景图"
    );
    let marker = store
        .as_ref()
        .get_fixture_marker(media_id, Some(1), Some(1))
        .unwrap()
        .unwrap();
    assert_eq!(marker.source, "fingerprint");
}

#[tokio::test]
async fn cancelling_detached_chapter_frames_reaps_child_and_preserves_sidecars() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, media_id, row, owner) = tv_episode(&tmp);
    store
        .set_library_switch_settings(&owner.id, None, None, Some(true), None, None)
        .unwrap();
    let started = tmp.path().join("frame-started");
    let ffmpeg = tmp.path().join("blocking-ffmpeg");
    std::fs::write(
        &ffmpeg,
        format!(
            "#!/bin/sh\nprintf ready > '{}'\nwhile :; do :; done\n",
            started.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
        seal_executable(&ffmpeg);
    }
    let _updates = persist_marker(
        &store,
        std::slice::from_ref(&row),
        fingerprint_marker(&store, media_id),
        false,
    )
    .unwrap();
    let store = std::sync::Arc::new(store);
    let registry = std::sync::Arc::new(crate::library_lifecycle::LibraryWorkRegistry::default());
    let service = chapter_service(&store, &registry, &ffmpeg);
    service.start();
    service.notify_pending();
    // 条件等待（子进程写出 ready 文件）+ 明确超时；不用固定 sleep 当同步手段。
    tokio::time::timeout(WORK_TIMEOUT, async {
        while !started.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fake ffmpeg did not start");
    let running = store.current_chapter_frame_task(row.file.file_id).unwrap().unwrap();
    registry.freeze(&store, &owner.id).unwrap();
    tokio::time::timeout(WORK_TIMEOUT, registry.wait_idle(&owner.id))
        .await
        .expect("chapter frame work did not stop after freeze");
    let _ = service.shutdown().await;
    let stopped = store.chapter_frame_task_status(&running.task.id).unwrap().unwrap();
    assert_eq!(stopped.state, store::ChapterFrameState::Cancelled);
    assert_eq!(stopped.ready, 0);
    for target in running.targets {
        if let Some(artifact) = target.candidate {
            assert!(!crate::chapter_frame_service::chapter_frame_artifact_path(
                &row.file.path, &running.status.generation, target.index, &artifact,
            ).exists());
        }
    }
    assert_eq!(
        std::fs::read_to_string(&row.file.path).unwrap(),
        "https://cdn.example.test/episode.mkv\n"
    );
    assert!(!std::fs::read_dir(tmp.path()).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".chapter-")
    }));
}

#[test]
fn stale_marker_snapshot_does_not_resurrect_deleted_episode() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, media_id, row, _library) = tv_episode(&tmp);
    let marker = fingerprint_marker(&store, media_id);
    store
        .delete_ledger_path(&row.file.path.display().to_string())
        .unwrap();
    let updates = persist_marker(
        &store,
        std::slice::from_ref(&row),
        marker,
        false,
    )
    .unwrap();
    assert!(updates.is_empty());
    assert!(
        store
            .get_fixture_marker(media_id, Some(1), Some(1))
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .get_cached_chapters(&row.file.file_id.to_string())
            .unwrap()
            .is_none()
    );
}

#[test]
fn marker_snapshot_cannot_follow_reimported_path_to_a_new_ledger_id() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, media_id, row, _library) = tv_episode(&tmp);
    let marker = fingerprint_marker(&store, media_id);
    store
        .delete_ledger_path(&row.file.path.display().to_string())
        .unwrap();
    // Deleting the last file purges the orphan Media; a reimport re-identifies it.
    assert!(store.get_media(media_id).unwrap().is_none());
    store
        .insert_media(&domain::Media {
            id: media_id,
            kind: MediaKind::Tv,
            title: "喜剧之王".into(),
            year: Some(2026),
            original_title: None,
            aliases: Vec::new(),
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();
    let mut reimported = row.clone();
    reimported.file.file_id = LedgerId::new();
    super::super::test_support::publish_into(&store, &mut reimported);
    let updates = persist_marker(
        &store,
        std::slice::from_ref(&row),
        marker,
        false,
    )
    .unwrap();
    assert!(updates.is_empty());
    assert!(
        store
            .get_fixture_marker(media_id, Some(1), Some(1))
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .get_cached_chapters(&reimported.file.file_id.to_string())
            .unwrap()
            .is_none()
    );
}

#[test]
fn frozen_marker_snapshot_does_not_publish_any_result() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, media_id, row, owner) = tv_episode(&tmp);
    store.begin_library_removal(&owner.id).unwrap();
    let updates = persist_marker(
        &store,
        std::slice::from_ref(&row),
        fingerprint_marker(&store, media_id),
        false,
    )
    .unwrap();
    assert!(updates.is_empty());
    assert!(
        store
            .get_fixture_marker(media_id, Some(1), Some(1))
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .get_cached_chapters(&row.file.file_id.to_string())
            .unwrap()
            .is_none()
    );
    assert!(std::path::Path::new(&row.file.path).exists());
}

#[test]
fn marker_publication_skips_frozen_library_but_updates_live_copy() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, media_id, row, frozen) = tv_episode(&tmp);
    let other = tempfile::tempdir().unwrap();
    store
        .create_library(
            MediaKind::Tv,
            "Live",
            &[other.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let mut live = row.clone();
    live.file.file_id = LedgerId::new();
    live.file.path = other.path().join("episode.strm");
    std::fs::write(&live.file.path, "https://fixture.invalid/episode.mkv").unwrap();
    super::super::test_support::publish_into(&store, &mut live);
    let mut live_marker = fingerprint_marker(&store, media_id);
    live_marker.file_id = live.file.file_id;
    live_marker.version = live.file.version.clone();
    store.begin_library_removal(&frozen.id).unwrap();
    let updates = persist_marker(
        &store,
        &[row.clone(), live.clone()],
        live_marker,
        false,
    )
    .unwrap();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].0, live.file.file_id.to_string());
    assert!(
        store
            .get_cached_chapters(&row.file.file_id.to_string())
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .get_cached_chapters(&live.file.file_id.to_string())
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .get_file_marker(live.file.file_id, live.units[0])
            .unwrap()
            .is_some()
    );
}

/// Re-create a freshly written test script from a child process before it is
/// exec'd. A sibling test thread's fork can inherit this process's (CLOEXEC)
/// write fd for the script inode until that child execs, making our exec fail
/// with ETXTBSY. Rename-into-place does not help (the fd pins the inode); a
/// copy made by `cp` gives a new inode this process never opened for writing.
#[cfg(unix)]
fn seal_executable(path: &std::path::Path) {
    let mut sealed = path.as_os_str().to_owned();
    sealed.push(".sealed");
    let status = std::process::Command::new("cp")
        .arg("-p")
        .arg(path)
        .arg(&sealed)
        .status()
        .expect("spawn cp to seal test executable");
    assert!(status.success(), "cp failed sealing {}", path.display());
    std::fs::rename(&sealed, path).expect("rename sealed test executable");
}

#[test]
fn automatic_marker_batch_rolls_back_when_second_marker_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, media_id, row, _) = tv_episode(&tmp);
    let mut second = super::super::test_support::coverage(
        media_id,
        &tmp.path().join("episode2.strm").display().to_string(),
        Some(1),
        Some(2),
    );
    std::fs::write(&second.file.path, "https://fixture.invalid/episode2.mkv").unwrap();
    super::super::test_support::publish_into(&store, &mut second);
    let members = store::observe_sources(
        &store
            .source_snapshots(&[row.file.file_id, second.file.file_id])
            .unwrap(),
    );
    let first_marker = fingerprint_marker(&store, media_id);
    let mut second_marker = first_marker.clone();
    second_marker.unit.episode = 2;
    second_marker.file_id = second.file.file_id;
    second_marker.version = second.file.version.clone();
    let conn = rusqlite::Connection::open(tmp.path().join("library.db")).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_second_marker BEFORE INSERT ON file_markers
        WHEN NEW.episode = 2
        BEGIN SELECT RAISE(ABORT, 'second marker rejected'); END",
    )
    .unwrap();
    assert!(
        store
            .merge_marker_results_checked(
                &[row, second],
                &members,
                &[first_marker, second_marker],
                false,
            )
            .is_err()
    );
    assert!(
        store
            .get_fixture_marker(media_id, Some(1), Some(1))
            .unwrap()
            .is_none(),
        "failure on the second marker must roll back the first"
    );
    assert!(
        store
            .get_fixture_marker(media_id, Some(1), Some(2))
            .unwrap()
            .is_none()
    );
}
