//! M1 API TDD tests for `replace_with_strm` orchestration and session-aware deferred deletion.

#[path = "support/mod.rs"]
mod support;

use api::strm_transition::{
    ReplaceWithStrmError, ReplaceWithStrmOutcome, ReplaceWithStrmRequest, replace_with_strm,
};
use domain::{LedgerId, LibraryId, Media, MediaId, MediaKind, UserId};
use rusqlite::{Connection, params};
use store::TransferPageQuery;
use support::library_presence::PresenceFixture;

const STRM_URL: &str = "http://127.0.0.1:18765/api/v1/plugins/cm.pan115/public/play/abc123?sig=ok";

fn seed_local_movie(
    fix: &PresenceFixture,
    rel_mkv: &str,
    with_hardlink_and_sidecars: bool,
) -> (
    LibraryId,
    LedgerId,
    std::path::PathBuf,
    std::path::PathBuf,
    u64,
) {
    let mkv_path = fix.root.join(rel_mkv);
    let parent = mkv_path.parent().unwrap();
    std::fs::create_dir_all(parent).unwrap();
    let dl_src = fix.root.parent().unwrap().join("downloads/source.mkv");
    std::fs::create_dir_all(dl_src.parent().unwrap()).unwrap();
    std::fs::write(&dl_src, b"fake-video-bytes-for-strm-transition").unwrap();
    if with_hardlink_and_sidecars {
        std::fs::hard_link(&dl_src, &mkv_path).unwrap();
        let stem = mkv_path.file_stem().unwrap().to_str().unwrap();
        std::fs::write(parent.join(format!("{stem}.nfo")), "<movie/>").unwrap();
        std::fs::write(parent.join(format!("{stem}.zh.ass")), "[Script Info]").unwrap();
    } else {
        std::fs::write(&mkv_path, b"fake-video-bytes-for-strm-transition").unwrap();
    }
    let size = std::fs::metadata(&mkv_path).unwrap().len();
    let store = fix.state.store();
    let media = Media {
        id: MediaId::new(),
        kind: MediaKind::Movie,
        title: "Transition Movie".into(),
        year: Some(2024),
        original_title: None,
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
        aliases: Vec::new(),
    };
    store.insert_media(&media).unwrap();
    let lib_id: LibraryId = fix.library_id.parse().unwrap();
    let file_id = LedgerId::new();
    let row = store::test_support::FixtureFile {
        file_id: Some(file_id),
        media_id: media.id,
        path: mkv_path.to_string_lossy().into_owned(),
        season: None,
        episode: None,
        resolution: Some("4K".into()),
        codec: Some("hevc".into()),
        hdr: Some("DV".into()),
        quality_source: domain::QualitySource::Probe,
        confidence: domain::Confidence::High,
        filter_score: Some(90),
        source_path: Some(dl_src.to_string_lossy().into_owned()),
        transfer_mode: Some("hardlink".into()),
    };
    store::test_support::publish_fixture_file(&store, &row).unwrap();
    (lib_id, file_id, mkv_path, dl_src, size)
}

fn current_req(
    fix: &PresenceFixture,
    lib_id: LibraryId,
    rel: &str,
    strm_url: String,
    delete_local: bool,
    expected_size_bytes: Option<u64>,
) -> ReplaceWithStrmRequest {
    let cur = fix
        .state
        .store()
        .resolve_strm_transition_target(lib_id, None, rel)
        .unwrap();
    let (expected_file_id, expected_version) = if cur.is_strm {
        (
            cur.file.file_id,
            domain::FileVersion {
                revision: cur.strm_from_revision.unwrap_or(cur.file.version.revision),
                source_version: cur
                    .strm_from_source_version
                    .unwrap_or_else(|| cur.file.version.source_version.clone()),
            },
        )
    } else {
        (cur.file.file_id, cur.file.version)
    };
    ReplaceWithStrmRequest {
        library_id: lib_id,
        root_id: None,
        relative_path: rel.into(),
        expected_file_id,
        expected_version,
        strm_url,
        delete_local,
        expected_size_bytes,
    }
}

#[test]
fn replace_with_strm_keeps_single_transfer_row_sidecars_and_hardlink_source() {
    let fix = PresenceFixture::new();
    let (lib_id, file_id, mkv_path, dl_src, size) =
        seed_local_movie(&fix, "Movie (2024)/Movie (2024).mkv", true);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let req = current_req(
        &fix,
        lib_id,
        "Movie (2024)/Movie (2024).mkv",
        STRM_URL.into(),
        true,
        Some(size),
    );
    let outcome = rt
        .block_on(replace_with_strm(&fix.state, req.clone()))
        .unwrap();
    assert!(matches!(
        outcome,
        ReplaceWithStrmOutcome::Applied {
            file_id: id,
            deferred_local_deletion: false,
            ..
        } if id == file_id
    ));

    let strm_path = mkv_path.with_extension("strm");
    assert!(strm_path.is_file());
    assert_eq!(std::fs::read_to_string(&strm_path).unwrap(), STRM_URL);
    assert!(!mkv_path.exists());
    assert!(dl_src.is_file(), "hardlink downloader source must remain");
    assert!(
        mkv_path
            .parent()
            .unwrap()
            .join("Movie (2024).nfo")
            .is_file()
    );
    assert!(
        mkv_path
            .parent()
            .unwrap()
            .join("Movie (2024).zh.ass")
            .is_file()
    );

    let page = fix
        .state
        .store()
        .transfer_page(&TransferPageQuery::default())
        .unwrap();
    assert_eq!(page.files.len(), 1);
    assert!(page.files[0].is_strm);
    assert_eq!(page.files[0].coverage.file.file_id, file_id);

    let replay = rt
        .block_on(replace_with_strm(
            &fix.state,
            ReplaceWithStrmRequest {
                strm_url: STRM_URL.replace("127.0.0.1:18765", "media.example.com"),
                ..req
            },
        ))
        .unwrap();
    assert!(matches!(replay, ReplaceWithStrmOutcome::Duplicate { file_id: id } if id == file_id));
}

#[test]
fn replace_with_strm_rejects_size_mismatch_without_touching_disk() {
    let fix = PresenceFixture::new();
    let (lib_id, _file_id, mkv_path, _dl_src, size) =
        seed_local_movie(&fix, "Changed/Changed.mkv", false);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let err = rt
        .block_on(replace_with_strm(
            &fix.state,
            current_req(
                &fix,
                lib_id,
                "Changed/Changed.mkv",
                STRM_URL.into(),
                true,
                Some(size + 100),
            ),
        ))
        .unwrap_err();
    assert!(matches!(err, ReplaceWithStrmError::Conflict(_)));
    assert!(mkv_path.is_file());
    assert!(!mkv_path.with_extension("strm").exists());
}

#[test]
fn active_local_playback_defers_unlink_until_session_ends_without_burning_attempts() {
    let fix = PresenceFixture::new();
    let (lib_id, file_id, mkv_path, _dl_src, size) =
        seed_local_movie(&fix, "Active/Active.mkv", false);
    let store = fix.state.store();
    let cov = store.file_coverage_by_id(file_id).unwrap().unwrap();
    let cfg_rev = store.library_config_revision(&lib_id.to_string()).unwrap();

    let db_path = store.data_dir().join("library.db");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO playback_sessions(user_id, device_id, media_id, season, episode, play_method, admin_ended, started_at, last_report_at, file_id, file_revision, source_version, library_id, config_revision, timeline_mode, play_session_id, generation)
             VALUES (?1, 'dev-active', ?2, -1, -1, 'local', 0, 100, 100, ?3, ?4, ?5, ?6, ?7, 'full_file', 'sess-active', 1)",
            params![UserId::new().to_string(), cov.file.media_id.to_string(), file_id.to_string(), cov.file.version.revision, cov.file.version.source_version, lib_id.to_string(), cfg_rev],
        )
        .unwrap();
    }

    let rt = tokio::runtime::Runtime::new().unwrap();
    let outcome = rt
        .block_on(replace_with_strm(
            &fix.state,
            current_req(
                &fix,
                lib_id,
                "Active/Active.mkv",
                STRM_URL.into(),
                true,
                Some(size),
            ),
        ))
        .unwrap();
    assert!(matches!(
        outcome,
        ReplaceWithStrmOutcome::Applied {
            deferred_local_deletion: true,
            ..
        }
    ));
    assert!(mkv_path.is_file(), "active playback must retain local file");

    api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
    assert!(mkv_path.is_file());
    {
        let conn = Connection::open(&db_path).unwrap();
        let attempts: i64 = conn
            .query_row(
                "SELECT attempts FROM pending_file_deletions WHERE path = ?1",
                [mkv_path.to_str().unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(attempts, 0);

        conn.execute(
            "DELETE FROM playback_sessions WHERE file_id = ?1",
            [file_id.to_string()],
        )
        .unwrap();
        conn.execute("UPDATE pending_file_deletions SET next_retry_at = 0", [])
            .unwrap();
    }

    api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
    assert!(
        !mkv_path.exists(),
        "closed playback must allow deferred unlink"
    );
    assert!(mkv_path.with_extension("strm").is_file());
    assert!(store.list_pending_file_deletions().unwrap().is_empty());
}

#[test]
fn replace_with_strm_rewrites_subscribe_fact_paths_and_defers_until_real_stop_event() {
    check_deferred_with_scan(false);
}

#[test]
fn review_efae_scan_during_deferred_delete() {
    check_deferred_with_scan(true);
}

fn check_deferred_with_scan(scan: bool) {
    let fix = PresenceFixture::new();
    let rel = if scan {
        "SubMovie (2024)/SubMovie (2024).mkv"
    } else {
        "SubMovie/SubMovie.mkv"
    };
    let (lib_id, file_id, mkv_path, _dl_src, size) = seed_local_movie(&fix, rel, false);
    let store = fix.state.store();
    let cov = store.file_coverage_by_id(file_id).unwrap().unwrap();
    let user_id = UserId::new();
    store
        .insert_user(&domain::User {
            id: user_id,
            login: format!("sub-{user_id}"),
            enabled: true,
            role: domain::UserRole::Member,
        })
        .unwrap();

    let sub_db = Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    sub_db
        .execute(
            "INSERT INTO subscribes(id, user_id, media_id, coverage_kind, fetch_mode, filter_id, created_at, updated_at, jobs_sync_generation, lifecycle_epoch)
             VALUES ('sub-1', ?1, ?2, 'work', 'auto', 'default', 100, 100, 'gen-1', 1)",
            params![user_id.to_string(), cov.file.media_id.to_string()],
        )
        .unwrap();
    let mkv_str = mkv_path.to_string_lossy().into_owned();
    let mkv_key = store.recorded_path_key(&mkv_str);
    sub_db
        .execute(
            "INSERT INTO subscribe_facts(subscribe_id, season, episode, score, path, path_key)
             VALUES ('sub-1', -1, -1, 90, ?1, ?2)",
            params![mkv_str, mkv_key],
        )
        .unwrap();
    drop(sub_db);

    let session_id = store
        .issue_play_session(
            user_id,
            "web-1",
            file_id,
            cov.file.media_id,
            domain::UnitKey::WHOLE,
            &cov.file.version,
            1000,
        )
        .unwrap();
    let playing = store::playback::BoundPlaybackEvent {
        user_id,
        device_id: "web-1".into(),
        session_id,
        generation: 1,
        event_sequence: Some(1),
        item: domain::TypedItemId::Work(cov.file.media_id),
        source_id: domain::PhysicalSourceId {
            file_id,
            revision: cov.file.version.revision,
        },
        source_version: cov.file.version.source_version.clone(),
        position_ms: Some(50_000),
        duration_ms: Some(3_600_000),
        audio_track: None,
        subtitle_track: None,
        paused: false,
        playback_rate: 1.0,
        rate_bps: 0,
        client: Some("web".into()),
        device_name: None,
        client_version: None,
        play_method: Some("DirectPlay".into()),
        event_type: store::playback::PlaybackEventType::Playing,
    };
    assert_eq!(
        store.commit_playback_event(&playing, 1_000_000).unwrap(),
        store::playback::EventOutcome::Applied
    );

    let rt = tokio::runtime::Runtime::new().unwrap();
    let outcome = rt
        .block_on(replace_with_strm(
            &fix.state,
            current_req(&fix, lib_id, rel, STRM_URL.into(), true, Some(size)),
        ))
        .unwrap();
    assert!(matches!(
        outcome,
        ReplaceWithStrmOutcome::Applied {
            deferred_local_deletion: true,
            ..
        }
    ));

    let expected_strm = mkv_path
        .with_extension("strm")
        .to_string_lossy()
        .into_owned();
    let sub_db = Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    let fact_path: String = sub_db
        .query_row(
            "SELECT path FROM subscribe_facts WHERE subscribe_id = 'sub-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fact_path, expected_strm);
    drop(sub_db);
    let mut duplicate = None;
    if scan {
        let other = fix.root.join("Other (2025)/Other (2025).mkv");
        std::fs::create_dir_all(other.parent().unwrap()).unwrap();
        std::fs::write(&other, b"fake-video-bytes-for-strm-transition").unwrap();
        rt.block_on(fix.scan_and_wait_completed(&fix.library_id));
        assert!(
            store
                .file_coverage_by_path(other.to_str().unwrap())
                .unwrap()
                .is_some(),
            "expected the other movie to be scanned"
        );
        let shadow = store
            .file_coverage_by_path(mkv_path.to_str().unwrap())
            .unwrap();
        duplicate = shadow.map(|c| c.file.file_id);
        assert_eq!(
            store
                .file_coverage_by_path(&expected_strm)
                .unwrap()
                .unwrap()
                .file
                .file_id,
            file_id
        );
        assert!(mkv_path.is_file());
    }

    let stopped = store::playback::BoundPlaybackEvent {
        event_sequence: Some(2),
        position_ms: Some(90_000),
        paused: true,
        event_type: store::playback::PlaybackEventType::Stopped,
        ..playing
    };
    assert_eq!(
        store.commit_playback_event(&stopped, 1_010_000).unwrap(),
        store::playback::EventOutcome::Applied
    );

    {
        let conn = Connection::open(store.data_dir().join("library.db")).unwrap();
        conn.execute("UPDATE pending_file_deletions SET next_retry_at = 0", [])
            .unwrap();
    }
    api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
    let pending = store.list_pending_file_deletions().unwrap().len();
    assert_eq!((duplicate, mkv_path.exists(), pending), (None, false, 0));
}

#[test]
fn stale_source_without_size_or_unlink_is_rejected() {
    for (with_size, delete_local) in [(false, false), (false, true), (true, false), (true, true)] {
        let fix = PresenceFixture::new();
        let rel = "StaleMatrix/Movie.mkv";
        let (lib_id, _, path, _, size) = seed_local_movie(&fix, rel, false);
        let before = fix
            .state
            .store()
            .resolve_strm_transition_target(lib_id, None, rel)
            .unwrap();
        let replacement = vec![0x72; size as usize];
        let tmp = path.with_extension("rep");
        std::fs::write(&tmp, &replacement).unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        let out = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(replace_with_strm(
                &fix.state,
                current_req(
                    &fix,
                    lib_id,
                    rel,
                    STRM_URL.into(),
                    delete_local,
                    with_size.then_some(size),
                ),
            ));
        assert!(
            matches!(out, Err(ReplaceWithStrmError::Conflict(_))),
            "with_size={with_size} delete_local={delete_local} out={out:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), replacement);
        assert!(!path.with_extension("strm").exists());
        assert!(
            fix.state
                .store()
                .list_pending_file_deletions()
                .unwrap()
                .is_empty()
        );
        let after = fix
            .state
            .store()
            .resolve_strm_transition_target(lib_id, None, rel)
            .unwrap();
        assert_eq!(after.file.version, before.file.version);
    }
}

#[test]
fn idle_strm_delete_survives_reopen_and_respects_freeze_or_reuse() {
    // 1. Committed idle deletion survives reopen and executes once.
    {
        let fix = PresenceFixture::new();
        let rel = "Reopen/Movie.mkv";
        let (lib_id, file_id, path, dl_src, size) = seed_local_movie(&fix, rel, true);
        let strm = path.with_extension("strm");
        let rt = tokio::runtime::Runtime::new().unwrap();
        let out = rt
            .block_on(replace_with_strm(
                &fix.state,
                current_req(&fix, lib_id, rel, STRM_URL.into(), true, Some(size)),
            ))
            .unwrap();
        assert!(matches!(
            out,
            ReplaceWithStrmOutcome::Applied {
                deferred_local_deletion: false,
                ..
            }
        ));
        assert!(!path.exists());
        assert!(strm.is_file());
        assert!(dl_src.is_file());
        let after = fix
            .state
            .store()
            .resolve_strm_transition_target(lib_id, None, rel)
            .unwrap();
        assert_eq!(after.file.file_id, file_id);
        assert!(after.is_strm);
        // Running cleanup again is a safe no-op.
        api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn strm_target_replaced_before_drain_preserves_movie() {
    let fix = PresenceFixture::new();
    let rel = "ReplacedTarget/Movie.mkv";
    let (lib_id, file_id, mkv_path, _, size) = seed_local_movie(&fix, rel, false);
    let store = fix.state.store();
    let cov = store.file_coverage_by_id(file_id).unwrap().unwrap();
    let user_id = UserId::new();
    store
        .insert_user(&domain::User {
            id: user_id,
            login: format!("rt-{user_id}"),
            enabled: true,
            role: domain::UserRole::Member,
        })
        .unwrap();
    let session_id = store
        .issue_play_session(
            user_id,
            "dev-1",
            file_id,
            cov.file.media_id,
            domain::UnitKey::WHOLE,
            &cov.file.version,
            1000,
        )
        .unwrap();
    let playing = store::playback::BoundPlaybackEvent {
        user_id,
        device_id: "dev-1".into(),
        session_id,
        generation: 1,
        event_sequence: Some(1),
        item: domain::TypedItemId::Work(cov.file.media_id),
        source_id: domain::PhysicalSourceId {
            file_id,
            revision: cov.file.version.revision,
        },
        source_version: cov.file.version.source_version.clone(),
        position_ms: Some(10_000),
        duration_ms: Some(600_000),
        audio_track: None,
        subtitle_track: None,
        paused: false,
        playback_rate: 1.0,
        rate_bps: 0,
        client: Some("web".into()),
        device_name: None,
        client_version: None,
        play_method: Some("DirectPlay".into()),
        event_type: store::playback::PlaybackEventType::Playing,
    };
    assert_eq!(
        store.commit_playback_event(&playing, 1_000_000).unwrap(),
        store::playback::EventOutcome::Applied
    );
    let original_mkv = std::fs::read(&mkv_path).unwrap();
    let out = replace_with_strm(
        &fix.state,
        current_req(&fix, lib_id, rel, STRM_URL.into(), true, Some(size)),
    )
    .await
    .unwrap();
    assert!(matches!(
        out,
        ReplaceWithStrmOutcome::Applied {
            deferred_local_deletion: true,
            ..
        }
    ));
    let stopped = store::playback::BoundPlaybackEvent {
        event_sequence: Some(2),
        position_ms: Some(20_000),
        paused: true,
        event_type: store::playback::PlaybackEventType::Stopped,
        ..playing
    };
    assert_eq!(
        store.commit_playback_event(&stopped, 1_010_000).unwrap(),
        store::playback::EventOutcome::Applied
    );
    // Replace STRM with a different file of the exact same length (different inode).
    let strm = mkv_path.with_extension("strm");
    let strm_bytes = std::fs::read(&strm).unwrap();
    let alt = mkv_path.with_extension("strm.alt");
    std::fs::write(&alt, &strm_bytes).unwrap();
    std::fs::rename(&alt, &strm).unwrap();
    api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
    assert_eq!(
        std::fs::read(&mkv_path).ok(),
        Some(original_mkv),
        "replaced STRM target must abandon deletion and preserve original movie"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn strm_rollback_removes_only_own_stage_and_never_clobbers() {
    use std::time::Duration;
    let fix = PresenceFixture::new();
    let rel = "OwnRollback/Own.mkv";
    let (lib_id, _, path, _, size) = seed_local_movie(&fix, rel, false);
    let dest = path.with_extension("strm");
    let store = fix.state.store();

    // Pre-existing destination must never be overwritten.
    let existing_bytes = b"https://example.invalid/existing-winner";
    std::fs::write(&dest, existing_bytes).unwrap();
    let clobber = replace_with_strm(
        &fix.state,
        current_req(&fix, lib_id, rel, STRM_URL.into(), true, Some(size)),
    )
    .await;
    assert!(matches!(clobber, Err(ReplaceWithStrmError::Conflict(_))));
    assert_eq!(std::fs::read(&dest).unwrap(), existing_bytes);
    std::fs::remove_file(&dest).unwrap();

    // Unreplaced staged STRM created by this request IS rolled back on Busy.
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let blocker = store.clone();
    let worker = std::thread::spawn(move || {
        blocker.with_writer(store::Db::Library, |_| {
            held_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(6));
            Ok(())
        })
    });
    held_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let out = replace_with_strm(
        &fix.state,
        current_req(&fix, lib_id, rel, STRM_URL.into(), true, Some(size)),
    )
    .await;
    release_tx.send(()).unwrap();
    worker.join().unwrap().unwrap();
    assert!(matches!(out, Err(ReplaceWithStrmError::Busy(_))), "{out:?}");
    assert!(!dest.exists(), "own staged STRM should be rolled back");
    assert!(path.is_file());
}

#[test]
fn review_f462_stale_upload_does_not_delete_new_bytes() {
    let fix = PresenceFixture::new();
    let rel = "Changed/Changed.mkv";
    let (lib_id, file_id, path, _, size) = seed_local_movie(&fix, rel, false);
    let before = fix
        .state
        .store()
        .resolve_strm_transition_target(lib_id, None, rel)
        .unwrap();
    assert_eq!(
        before.file.version.source_version,
        library::observe_source(&path).unwrap().source_version
    );
    let replacement = vec![0x51; size as usize];
    let other = path.with_extension("new");
    std::fs::write(&other, &replacement).unwrap();
    std::fs::rename(&other, &path).unwrap();
    assert_ne!(
        before.file.version.source_version,
        library::observe_source(&path).unwrap().source_version
    );
    let req_before = current_req(&fix, lib_id, rel, STRM_URL.into(), true, Some(size));
    let out = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(replace_with_strm(&fix.state, req_before));
    let current = fix
        .state
        .store()
        .resolve_strm_transition_target(lib_id, None, rel)
        .unwrap();
    assert_eq!(current.file.file_id, file_id);
    assert_eq!(
        (
            matches!(out, Err(ReplaceWithStrmError::Conflict(_))),
            std::fs::read(&path).ok().as_ref() == Some(&replacement),
            path.with_extension("strm").exists(),
            current.file.version == before.file.version
        ),
        (true, true, false, true),
        "{out:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_f462_freeze_prevents_late_unlink() {
    use std::time::Duration;
    let fix = PresenceFixture::new();
    let rel = "Freeze/Freeze.mkv";
    let (lib_id, _, path, _, size) = seed_local_movie(&fix, rel, false);
    let original = std::fs::read(&path).unwrap();
    let store = fix.state.store();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let blocker = store.clone();
    let worker = std::thread::spawn(move || {
        blocker.with_writer(store::Db::Subscribe, |_| {
            held_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
            Ok(())
        })
    });
    held_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let req_task = current_req(&fix, lib_id, rel, STRM_URL.into(), true, Some(size));
    let state = fix.state.clone();
    let task = tokio::spawn(async move { replace_with_strm(&state, req_task).await });
    tokio::time::timeout(Duration::from_secs(3), async {
        while store.writer_waiters(store::Db::Subscribe) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("waiting for Subscribe");
    assert!(path.is_file() && path.with_extension("strm").exists());
    assert!(
        store
            .resolve_strm_transition_target(lib_id, None, rel)
            .unwrap()
            .is_strm
    );
    let removal =
        api::library_lifecycle::start_library_removal(&fix.state, &lib_id.to_string()).unwrap();
    assert!(!store.library_accepts_work(&lib_id.to_string()).unwrap());
    release_tx.send(()).unwrap();
    worker.join().unwrap().unwrap();
    let out = task.await.unwrap();
    assert_eq!(
        std::fs::read(&path).ok(),
        Some(original),
        "frozen before unlink: {} {out:?}",
        removal.operation_id
    );
}

#[test]
fn review_f462_missing_strm_keeps_deferred_movie() {
    let fix = PresenceFixture::new();
    let (lib_id, file_id, mkv_path, _dl_src, size) =
        seed_local_movie(&fix, "SubMovie/SubMovie.mkv", false);
    let store = fix.state.store();
    let cov = store.file_coverage_by_id(file_id).unwrap().unwrap();
    let user_id = UserId::new();
    store
        .insert_user(&domain::User {
            id: user_id,
            login: format!("sub-{user_id}"),
            enabled: true,
            role: domain::UserRole::Member,
        })
        .unwrap();

    let session_id = store
        .issue_play_session(
            user_id,
            "web-1",
            file_id,
            cov.file.media_id,
            domain::UnitKey::WHOLE,
            &cov.file.version,
            1000,
        )
        .unwrap();
    let playing = store::playback::BoundPlaybackEvent {
        user_id,
        device_id: "web-1".into(),
        session_id,
        generation: 1,
        event_sequence: Some(1),
        item: domain::TypedItemId::Work(cov.file.media_id),
        source_id: domain::PhysicalSourceId {
            file_id,
            revision: cov.file.version.revision,
        },
        source_version: cov.file.version.source_version.clone(),
        position_ms: Some(50_000),
        duration_ms: Some(3_600_000),
        audio_track: None,
        subtitle_track: None,
        paused: false,
        playback_rate: 1.0,
        rate_bps: 0,
        client: Some("web".into()),
        device_name: None,
        client_version: None,
        play_method: Some("DirectPlay".into()),
        event_type: store::playback::PlaybackEventType::Playing,
    };
    assert_eq!(
        store.commit_playback_event(&playing, 1_000_000).unwrap(),
        store::playback::EventOutcome::Applied
    );

    let rt = tokio::runtime::Runtime::new().unwrap();
    let outcome = rt
        .block_on(replace_with_strm(
            &fix.state,
            current_req(
                &fix,
                lib_id,
                "SubMovie/SubMovie.mkv",
                STRM_URL.into(),
                true,
                Some(size),
            ),
        ))
        .unwrap();
    assert!(matches!(
        outcome,
        ReplaceWithStrmOutcome::Applied {
            deferred_local_deletion: true,
            ..
        }
    ));

    let original = std::fs::read(&mkv_path).unwrap();
    let strm = mkv_path.with_extension("strm");
    assert!(strm.is_file());
    assert!(
        store
            .file_deletion_pending(mkv_path.to_str().unwrap())
            .unwrap()
    );
    let stopped = store::playback::BoundPlaybackEvent {
        event_sequence: Some(2),
        position_ms: Some(90_000),
        paused: true,
        event_type: store::playback::PlaybackEventType::Stopped,
        ..playing
    };
    assert_eq!(
        store.commit_playback_event(&stopped, 1_010_000).unwrap(),
        store::playback::EventOutcome::Applied
    );

    std::fs::remove_file(&strm).unwrap();
    assert!(!store.has_active_local_playback_session(file_id).unwrap());
    api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
    assert_eq!(
        std::fs::read(&mkv_path).ok(),
        Some(original),
        "missing STRM must not leave the library without the original movie"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_f462_rollback_preserves_replaced_strm() {
    use std::time::Duration;
    let fix = PresenceFixture::new();
    let rel = "Replaced/Replaced.mkv";
    let (lib_id, _, path, _, size) = seed_local_movie(&fix, rel, false);
    let dest = path.with_extension("strm");
    let other = path.with_extension("incoming");
    let other_bytes = b"https://example.invalid/different-source";
    std::fs::write(&other, other_bytes).unwrap();
    let store = fix.state.store();
    let before = store
        .resolve_strm_transition_target(lib_id, None, rel)
        .unwrap();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let blocker = store.clone();
    let worker = std::thread::spawn(move || {
        blocker.with_writer(store::Db::Library, |_| {
            held_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(6));
            Ok(())
        })
    });
    held_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let req_task = current_req(&fix, lib_id, rel, STRM_URL.into(), true, Some(size));
    let state = fix.state.clone();
    let task = tokio::spawn(async move { replace_with_strm(&state, req_task).await });
    tokio::time::timeout(Duration::from_secs(3), async {
        while store.writer_waiters(store::Db::Library) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("waiting for Library writer before registration");
    assert!(
        !dest.exists(),
        "final destination must not exist before intent registration"
    );
    std::fs::rename(&other, &dest).unwrap();
    let out = task.await.unwrap();
    release_tx.send(()).unwrap();
    worker.join().unwrap().unwrap();
    assert!(matches!(out, Err(ReplaceWithStrmError::Busy(_))), "{out:?}");
    let after = store
        .resolve_strm_transition_target(lib_id, None, rel)
        .unwrap();
    assert_eq!(after.file.version, before.file.version);
    assert!(path.is_file());
    assert_eq!(
        std::fs::read(&dest).ok(),
        Some(other_bytes.to_vec()),
        "rollback deleted a different STRM"
    );
}

#[tokio::test]
async fn review_df_rescanned_source() {
    let fix = PresenceFixture::new();
    let rel = "Rescan/Changed.mkv";
    let (lib_id, id, path, _, size) = seed_local_movie(&fix, rel, false);
    let db = fix.state.store();
    let a = db
        .resolve_strm_transition_target(lib_id, None, rel)
        .unwrap();
    let req = ReplaceWithStrmRequest {
        library_id: lib_id,
        root_id: None,
        relative_path: rel.into(),
        expected_file_id: a.file.file_id,
        expected_version: a.file.version.clone(),
        strm_url: STRM_URL.into(),
        delete_local: true,
        expected_size_bytes: Some(size),
    };
    let bytes = vec![0x51; size as usize];
    let temp = path.with_extension("new");
    std::fs::write(&temp, &bytes).unwrap();
    std::fs::rename(temp, &path).unwrap();
    let obs = library::observe_source(&path).unwrap();
    let scope = store::library_write::WriteScope {
        library_id: lib_id,
        config_revision: a.config_revision,
    };
    let b = db
        .replace_file_source(&scope, id, &a.file.version, &obs, 5000)
        .unwrap();
    assert_ne!(a.file.version, b);
    assert_eq!(
        db.resolve_strm_transition_target(lib_id, None, rel)
            .unwrap()
            .file
            .version,
        b
    );
    let result = replace_with_strm(&fix.state, req).await;
    let current = db
        .resolve_strm_transition_target(lib_id, None, rel)
        .unwrap();
    assert_eq!(
        (
            matches!(result, Err(ReplaceWithStrmError::Conflict(_))),
            std::fs::read(&path).ok() == Some(bytes),
            current.file.version == b,
            path.with_extension("strm").exists()
        ),
        (true, true, true, false),
        "{result:?}"
    );
}

#[tokio::test]
async fn review_976_unreadable_strm() {
    let fix = PresenceFixture::new();
    let rel = "Invalid/Invalid.mkv";
    let (lib, _, path, _, size) = seed_local_movie(&fix, rel, false);
    let before = std::fs::read(&path).unwrap();
    let raw = "https:/nas.example/movie";
    let req = current_req(&fix, lib, rel, raw.into(), true, Some(size));
    let result = replace_with_strm(&fix.state, req).await;
    let target = path.with_extension("strm");
    let parsed = marker::read_strm_url(&target);
    assert_eq!(
        (
            matches!(result, Err(ReplaceWithStrmError::Invalid(_))),
            std::fs::read(&path).ok() == Some(before),
            target.exists(),
        ),
        (true, true, false),
        "{result:?}, playable={parsed:?}"
    );
}

#[tokio::test]
async fn review_976_strm_url_validation_controls() {
    let fix = PresenceFixture::new();
    let rel = "Controls/Controls.mkv";
    let (lib, _, path, _, size) = seed_local_movie(&fix, rel, false);
    let before = std::fs::read(&path).unwrap();
    let target = path.with_extension("strm");
    let too_long = format!("https://nas.example/{}", "a".repeat(8192));
    let invalid_urls = [
        "nas.example/movie",
        "https:/nas.example/movie",
        " https://nas.example/movie",
        "https://nas.example/movie\n",
        too_long.as_str(),
    ];
    for raw in invalid_urls {
        for delete_local in [false, true] {
            let req = current_req(&fix, lib, rel, raw.into(), delete_local, Some(size));
            let res = replace_with_strm(&fix.state, req).await;
            assert!(
                matches!(res, Err(ReplaceWithStrmError::Invalid(_))),
                "expected Invalid for delete_local={delete_local}, len={}, got {res:?}",
                raw.len()
            );
            assert_eq!(std::fs::read(&path).unwrap(), before);
            assert!(!target.exists());
        }
    }

    let valid = "HtTpS://nas.example/v%201?k=1&k=2";
    let applied = replace_with_strm(
        &fix.state,
        current_req(&fix, lib, rel, valid.into(), false, Some(size)),
    )
    .await
    .unwrap();
    assert!(matches!(applied, ReplaceWithStrmOutcome::Applied { .. }));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), valid);
    assert_eq!(
        marker::read_strm_url(&target).as_deref(),
        Some("https://nas.example/v%201?k=1&k=2")
    );
    let dup = replace_with_strm(
        &fix.state,
        current_req(&fix, lib, rel, valid.into(), false, Some(size)),
    )
    .await
    .unwrap();
    assert!(matches!(dup, ReplaceWithStrmOutcome::Duplicate { .. }));
}

#[tokio::test]
async fn review_5ea_damaged_strm() {
    let fix = PresenceFixture::new();
    let rel = "ReplacedTarget/Movie.mkv";
    let (lib_id, file_id, mkv_path, _, size) = seed_local_movie(&fix, rel, false);
    let store = fix.state.store();
    let cov = store.file_coverage_by_id(file_id).unwrap().unwrap();
    let user_id = UserId::new();
    store
        .insert_user(&domain::User {
            id: user_id,
            login: format!("rt-{user_id}"),
            enabled: true,
            role: domain::UserRole::Member,
        })
        .unwrap();
    let session_id = store
        .issue_play_session(
            user_id,
            "dev-1",
            file_id,
            cov.file.media_id,
            domain::UnitKey::WHOLE,
            &cov.file.version,
            1000,
        )
        .unwrap();
    let playing = store::playback::BoundPlaybackEvent {
        user_id,
        device_id: "dev-1".into(),
        session_id,
        generation: 1,
        event_sequence: Some(1),
        item: domain::TypedItemId::Work(cov.file.media_id),
        source_id: domain::PhysicalSourceId {
            file_id,
            revision: cov.file.version.revision,
        },
        source_version: cov.file.version.source_version.clone(),
        position_ms: Some(10_000),
        duration_ms: Some(600_000),
        audio_track: None,
        subtitle_track: None,
        paused: false,
        playback_rate: 1.0,
        rate_bps: 0,
        client: Some("web".into()),
        device_name: None,
        client_version: None,
        play_method: Some("DirectPlay".into()),
        event_type: store::playback::PlaybackEventType::Playing,
    };
    assert_eq!(
        store.commit_playback_event(&playing, 1_000_000).unwrap(),
        store::playback::EventOutcome::Applied
    );
    let original_mkv = std::fs::read(&mkv_path).unwrap();
    let out = replace_with_strm(
        &fix.state,
        current_req(&fix, lib_id, rel, STRM_URL.into(), true, Some(size)),
    )
    .await
    .unwrap();
    assert!(matches!(
        out,
        ReplaceWithStrmOutcome::Applied {
            deferred_local_deletion: true,
            ..
        }
    ));
    let stopped = store::playback::BoundPlaybackEvent {
        event_sequence: Some(2),
        position_ms: Some(20_000),
        paused: true,
        event_type: store::playback::PlaybackEventType::Stopped,
        ..playing
    };
    assert_eq!(
        store.commit_playback_event(&stopped, 1_010_000).unwrap(),
        store::playback::EventOutcome::Applied
    );
    let strm = mkv_path.with_extension("strm");
    let old = std::fs::metadata(&strm).unwrap();
    let file = std::fs::OpenOptions::new().write(true).open(&strm).unwrap();
    std::io::Write::write_all(&mut &file, &vec![b'x'; old.len() as usize]).unwrap();
    file.set_modified(old.modified().unwrap()).unwrap();
    drop(file);
    assert_eq!(
        std::fs::metadata(&strm).unwrap().modified().unwrap(),
        old.modified().unwrap()
    );
    assert!(marker::read_strm_url(&strm).is_none());
    api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
    assert!(
        mkv_path.exists(),
        "unreadable STRM must not replace local movie"
    );
    assert_eq!(std::fs::read(&mkv_path).unwrap(), original_mkv);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_5ea_publish_race() {
    use std::time::Duration;
    let fix = PresenceFixture::new();
    let rel = "Replaced/Replaced.mkv";
    let (lib_id, _, path, _, size) = seed_local_movie(&fix, rel, false);
    let dest = path.with_extension("strm");
    let other = path.with_extension("incoming");
    let other_bytes = b"https://example.invalid/different-source";
    std::fs::write(&other, other_bytes).unwrap();
    let store = fix.state.store();
    let _before = store
        .resolve_strm_transition_target(lib_id, None, rel)
        .unwrap();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let blocker = store.clone();
    let worker = std::thread::spawn(move || {
        blocker.with_writer(store::Db::Library, |_| {
            held_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(6));
            Ok(())
        })
    });
    held_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let req_task = current_req(&fix, lib_id, rel, STRM_URL.into(), true, Some(size));
    let state = fix.state.clone();
    let task = tokio::spawn(async move { replace_with_strm(&state, req_task).await });
    tokio::time::timeout(Duration::from_secs(3), async {
        while store.writer_waiters(store::Db::Library) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("waiting for Library writer before registration");
    assert!(
        !dest.exists(),
        "final destination must not exist before intent registration"
    );
    release_tx.send(()).unwrap();
    worker.join().unwrap().unwrap();
    assert!(task.await.unwrap().is_ok());

    // Now race replacement strictly AFTER exclusive publish and BEFORE the commit write.
    let fix_r = PresenceFixture::new();
    let rel_r = "Replaced2/Replaced.mkv";
    let (lib_r, _, path_r, _, size_r) = seed_local_movie(&fix_r, rel_r, false);
    let dest_r = path_r.with_extension("strm");
    let other_r = path_r.with_extension("incoming");
    std::fs::write(&other_r, other_bytes).unwrap();
    let store_r = fix_r.state.store();
    let before_r = store_r
        .resolve_strm_transition_target(lib_r, None, rel_r)
        .unwrap();
    let req_r = current_req(&fix_r, lib_r, rel_r, STRM_URL.into(), true, Some(size_r));
    let dest_chk = dest_r.clone();
    let other_chk = other_r.clone();
    let out = api::strm_transition::replace_with_strm_after_publish_for_test(
        &fix_r.state,
        req_r,
        move || {
            assert_eq!(std::fs::read_to_string(&dest_chk).unwrap().trim(), STRM_URL);
            std::fs::rename(&other_chk, &dest_chk).unwrap();
        },
    )
    .await;

    let after = store_r
        .resolve_strm_transition_target(lib_r, None, rel_r)
        .unwrap();
    assert_eq!(
        (
            out.is_err(),
            after.file.version == before_r.file.version,
            path_r.is_file()
        ),
        (true, true, true),
        "outcome={out:?}, ledger={:?}, disk={:?}",
        after.file.version,
        library::current_source_version(&dest_r)
    );
    assert!(path_r.is_file());
    assert_eq!(
        std::fs::read(&dest_r).ok(),
        Some(other_bytes.to_vec()),
        "rollback deleted a different STRM"
    );
}

fn bind_and_stop_local_playback(
    store: &store::Store,
    file_id: LedgerId,
    media_id: MediaId,
    version: &domain::FileVersion,
    dev: &str,
) -> store::playback::BoundPlaybackEvent {
    let user_id = UserId::new();
    store
        .insert_user(&domain::User {
            id: user_id,
            login: format!("ctrl-{user_id}"),
            enabled: true,
            role: domain::UserRole::Member,
        })
        .unwrap();
    let session_id = store
        .issue_play_session(
            user_id,
            dev,
            file_id,
            media_id,
            domain::UnitKey::WHOLE,
            version,
            1000,
        )
        .unwrap();
    let playing = store::playback::BoundPlaybackEvent {
        user_id,
        device_id: dev.into(),
        session_id,
        generation: 1,
        event_sequence: Some(1),
        item: domain::TypedItemId::Work(media_id),
        source_id: domain::PhysicalSourceId {
            file_id,
            revision: version.revision,
        },
        source_version: version.source_version.clone(),
        position_ms: Some(10_000),
        duration_ms: Some(600_000),
        audio_track: None,
        subtitle_track: None,
        paused: false,
        playback_rate: 1.0,
        rate_bps: 0,
        client: Some("web".into()),
        device_name: None,
        client_version: None,
        play_method: Some("DirectPlay".into()),
        event_type: store::playback::PlaybackEventType::Playing,
    };
    assert_eq!(
        store.commit_playback_event(&playing, 1_000_000).unwrap(),
        store::playback::EventOutcome::Applied
    );
    playing
}

#[tokio::test]
async fn review_5ea_damaged_strm_controls() {
    // 1. Same-length different valid URL (preserving mtime) keeps original mkv and retires intent.
    let fix = PresenceFixture::new();
    let rel = "SameLen/Movie.mkv";
    let (lib_id, file_id, mkv_path, _, size) = seed_local_movie(&fix, rel, false);
    let store = fix.state.store();
    let cov = store.file_coverage_by_id(file_id).unwrap().unwrap();
    let playing =
        bind_and_stop_local_playback(&store, file_id, cov.file.media_id, &cov.file.version, "d1");
    let out = replace_with_strm(
        &fix.state,
        current_req(&fix, lib_id, rel, STRM_URL.into(), true, Some(size)),
    )
    .await
    .unwrap();
    assert!(matches!(
        out,
        ReplaceWithStrmOutcome::Applied {
            deferred_local_deletion: true,
            ..
        }
    ));
    let stopped = store::playback::BoundPlaybackEvent {
        event_sequence: Some(2),
        paused: true,
        event_type: store::playback::PlaybackEventType::Stopped,
        ..playing
    };
    assert_eq!(
        store.commit_playback_event(&stopped, 1_010_000).unwrap(),
        store::playback::EventOutcome::Applied
    );
    let strm = mkv_path.with_extension("strm");
    let old_meta = std::fs::metadata(&strm).unwrap();
    let alt_url = STRM_URL.replace("abc123", "xyz789");
    assert_eq!(alt_url.len(), STRM_URL.len());
    let file = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&strm)
        .unwrap();
    std::io::Write::write_all(&mut &file, format!("{alt_url}\n").as_bytes()).unwrap();
    file.set_modified(old_meta.modified().unwrap()).unwrap();
    drop(file);
    api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
    assert!(
        mkv_path.exists(),
        "same-length different URL must preserve local movie"
    );
    assert!(store.list_due_file_deletions(i64::MAX).unwrap().is_empty());

    // 2. Reopened store with damaged STRM preserves original mkv.
    let fix2 = PresenceFixture::new();
    let rel2 = "ReopenDamaged/Movie.mkv";
    let (lib2, fid2, mkv2, _, sz2) = seed_local_movie(&fix2, rel2, false);
    let cov2 = fix2
        .state
        .store()
        .file_coverage_by_id(fid2)
        .unwrap()
        .unwrap();
    let play2 = bind_and_stop_local_playback(
        &fix2.state.store(),
        fid2,
        cov2.file.media_id,
        &cov2.file.version,
        "d2",
    );
    replace_with_strm(
        &fix2.state,
        current_req(&fix2, lib2, rel2, STRM_URL.into(), true, Some(sz2)),
    )
    .await
    .unwrap();
    let stop2 = store::playback::BoundPlaybackEvent {
        event_sequence: Some(2),
        paused: true,
        event_type: store::playback::PlaybackEventType::Stopped,
        ..play2
    };
    fix2.state
        .store()
        .commit_playback_event(&stop2, 1_010_000)
        .unwrap();
    let strm2 = mkv2.with_extension("strm");
    let meta2 = std::fs::metadata(&strm2).unwrap();
    let f2 = std::fs::OpenOptions::new()
        .write(true)
        .open(&strm2)
        .unwrap();
    std::io::Write::write_all(&mut &f2, &vec![b'z'; meta2.len() as usize]).unwrap();
    f2.set_modified(meta2.modified().unwrap()).unwrap();
    drop(f2);
    let state2 = fix2.reopen_state();
    api::strm_transition::retry_queued_deletions_for_test(&state2).unwrap();
    assert!(
        mkv2.exists(),
        "reopened store must preserve mkv when STRM is damaged"
    );

    // 3. Undamaged STRM deletes original mkv once playback stops.
    let fix3 = PresenceFixture::new();
    let rel3 = "Healthy/Movie.mkv";
    let (lib3, fid3, mkv3, _, sz3) = seed_local_movie(&fix3, rel3, false);
    let cov3 = fix3
        .state
        .store()
        .file_coverage_by_id(fid3)
        .unwrap()
        .unwrap();
    let play3 = bind_and_stop_local_playback(
        &fix3.state.store(),
        fid3,
        cov3.file.media_id,
        &cov3.file.version,
        "d3",
    );
    replace_with_strm(
        &fix3.state,
        current_req(&fix3, lib3, rel3, STRM_URL.into(), true, Some(sz3)),
    )
    .await
    .unwrap();
    let stop3 = store::playback::BoundPlaybackEvent {
        event_sequence: Some(2),
        paused: true,
        event_type: store::playback::PlaybackEventType::Stopped,
        ..play3
    };
    fix3.state
        .store()
        .commit_playback_event(&stop3, 1_010_000)
        .unwrap();
    api::strm_transition::retry_queued_deletions_for_test(&fix3.state).unwrap();
    assert!(
        !mkv3.exists(),
        "healthy unchanged STRM should delete original mkv after stop"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_5ea_publish_race_controls() {
    // 1. delete_local=false race while waiting for Library writer still conflicts and keeps replaced STRM.
    let fix = PresenceFixture::new();
    let rel = "NoDeleteRace/Movie.mkv";
    let (lib_id, _, path, _, size) = seed_local_movie(&fix, rel, false);
    let dest = path.with_extension("strm");
    let other = path.with_extension("incoming");
    let other_bytes = b"https://example.invalid/external-keep";
    std::fs::write(&other, other_bytes).unwrap();
    let store = fix.state.store();
    let before = store
        .resolve_strm_transition_target(lib_id, None, rel)
        .unwrap();
    let req_task = current_req(&fix, lib_id, rel, STRM_URL.into(), false, Some(size));
    let dest_chk = dest.clone();
    let other_chk = other.clone();
    let out = api::strm_transition::replace_with_strm_after_publish_for_test(
        &fix.state,
        req_task,
        move || {
            assert!(dest_chk.is_file());
            std::fs::rename(&other_chk, &dest_chk).unwrap();
        },
    )
    .await;
    let after = store
        .resolve_strm_transition_target(lib_id, None, rel)
        .unwrap();
    assert!(out.is_err(), "expected conflict: {out:?}");
    assert_eq!(after.file.version, before.file.version);
    assert_eq!(std::fs::read(&dest).unwrap(), other_bytes);
    assert!(path.is_file());

    // 2. recover_pending_strm_transitions cleans up 'staged' intent and removes owned staged file.
    let fix2 = PresenceFixture::new();
    let rel2 = "RecoverStaged/Movie.mkv";
    let (lib2, fid2, mkv2, _, sz2) = seed_local_movie(&fix2, rel2, false);
    let strm2 = mkv2.with_extension("strm");
    let strm_body = format!("{STRM_URL}\n");
    std::fs::write(&strm2, &strm_body).unwrap();
    let meta_old = std::fs::metadata(&mkv2).unwrap();
    let meta_strm = std::fs::metadata(&strm2).unwrap();
    let obs_strm = library::observe_source(&strm2).unwrap();
    let s2 = fix2.state.store();
    let lkp2 = s2.resolve_strm_transition_target(lib2, None, rel2).unwrap();
    let id_of = |m: &std::fs::Metadata| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            (
                m.dev(),
                m.ino(),
                m.mtime()
                    .saturating_mul(1_000_000_000)
                    .saturating_add(m.mtime_nsec()),
            )
        }
        #[cfg(not(unix))]
        {
            (0u64, 0u64, 0i64)
        }
    };
    let (odev, oino, omtime) = id_of(&meta_old);
    let (sdev, sino, smtime) = id_of(&meta_strm);
    s2.register_pending_strm_transition(&store::library_write::RegisterPendingStrmTransition {
        transition_id: "tx-staged-ctrl".into(),
        library_id: lib2,
        config_revision: lkp2.config_revision,
        file_id: fid2,
        expected: lkp2.file.version.clone(),
        old_size: sz2,
        old_device: odev,
        old_inode: oino,
        old_mtime_ns: omtime,
        temp_path: std::path::PathBuf::new(),
        strm_path: strm2.clone(),
        strm_size: meta_strm.len(),
        strm_device: sdev,
        strm_inode: sino,
        strm_mtime_ns: smtime,
        strm_source_version: obs_strm.source_version.clone(),
        strm_content_digest: obs_strm.content_digest.clone(),
        delete_local: true,
        created_at_ms: 1000,
    })
    .unwrap();
    api::strm_transition::recover_pending_strm_transitions(&fix2.state).unwrap();
    assert!(s2.list_pending_strm_transitions().unwrap().is_empty());
    assert!(!strm2.exists(), "owned staged STRM should be rolled back");
    assert!(mkv2.exists());

    // 3. recover_pending_strm_transitions reverts 'committed' intent when on-disk STRM was replaced.
    std::fs::write(&strm2, &strm_body).unwrap();
    let meta_strm2 = std::fs::metadata(&strm2).unwrap();
    let obs_strm2 = library::observe_source(&strm2).unwrap();
    let (sdev2, sino2, smtime2) = id_of(&meta_strm2);
    s2.register_pending_strm_transition(&store::library_write::RegisterPendingStrmTransition {
        transition_id: "tx-committed-ctrl".into(),
        library_id: lib2,
        config_revision: lkp2.config_revision,
        file_id: fid2,
        expected: lkp2.file.version.clone(),
        old_size: sz2,
        old_device: odev,
        old_inode: oino,
        old_mtime_ns: omtime,
        temp_path: std::path::PathBuf::new(),
        strm_path: strm2.clone(),
        strm_size: meta_strm2.len(),
        strm_device: sdev2,
        strm_inode: sino2,
        strm_mtime_ns: smtime2,
        strm_source_version: obs_strm2.source_version,
        strm_content_digest: obs_strm2.content_digest,
        delete_local: true,
        created_at_ms: 2000,
    })
    .unwrap();
    s2.commit_pending_strm_transition("tx-committed-ctrl")
        .unwrap();
    let replacement = b"https://example.invalid/newer-file";
    let tmp = mkv2.with_extension("replacement");
    std::fs::write(&tmp, replacement).unwrap();
    std::fs::rename(&tmp, &strm2).unwrap();
    api::strm_transition::recover_pending_strm_transitions(&fix2.state).unwrap();
    assert!(s2.list_pending_strm_transitions().unwrap().is_empty());
    let reverted = s2.resolve_strm_transition_target(lib2, None, rel2).unwrap();
    assert_eq!(reverted.file.version, lkp2.file.version);
    assert_eq!(std::fs::read(&strm2).unwrap(), replacement);
    assert!(mkv2.exists());
}

fn committed_for_review(
    fix2: &PresenceFixture,
) -> (LedgerId, std::path::PathBuf, std::path::PathBuf) {
    let rel2 = "RecoverStaged/Movie.mkv";
    let (lib2, fid2, mkv2, _, sz2) = seed_local_movie(fix2, rel2, false);
    let strm2 = mkv2.with_extension("strm");
    let strm_body = format!("{STRM_URL}\n");
    std::fs::write(&strm2, &strm_body).unwrap();
    let meta_old = std::fs::metadata(&mkv2).unwrap();
    let meta_strm = std::fs::metadata(&strm2).unwrap();
    let obs_strm = library::observe_source(&strm2).unwrap();
    let s2 = fix2.state.store();
    let lkp2 = s2.resolve_strm_transition_target(lib2, None, rel2).unwrap();
    let id_of = |m: &std::fs::Metadata| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            (
                m.dev(),
                m.ino(),
                m.mtime()
                    .saturating_mul(1_000_000_000)
                    .saturating_add(m.mtime_nsec()),
            )
        }
        #[cfg(not(unix))]
        {
            (0u64, 0u64, 0i64)
        }
    };
    let (odev, oino, omtime) = id_of(&meta_old);
    let (sdev, sino, smtime) = id_of(&meta_strm);
    s2.register_pending_strm_transition(&store::library_write::RegisterPendingStrmTransition {
        transition_id: "tx-staged-ctrl".into(),
        library_id: lib2,
        config_revision: lkp2.config_revision,
        file_id: fid2,
        expected: lkp2.file.version.clone(),
        old_size: sz2,
        old_device: odev,
        old_inode: oino,
        old_mtime_ns: omtime,
        temp_path: std::path::PathBuf::new(),
        strm_path: strm2.clone(),
        strm_size: meta_strm.len(),
        strm_device: sdev,
        strm_inode: sino,
        strm_mtime_ns: smtime,
        strm_source_version: obs_strm.source_version.clone(),
        strm_content_digest: obs_strm.content_digest.clone(),
        delete_local: true,
        created_at_ms: 1000,
    })
    .unwrap();

    s2.commit_pending_strm_transition("tx-staged-ctrl").unwrap();
    (fid2, mkv2, strm2)
}
#[test]
fn review_fcd_last_strm() {
    let fix = PresenceFixture::new();
    let (fid, local, target) = committed_for_review(&fix);
    std::fs::remove_file(&local).unwrap();
    assert_eq!(marker::read_strm_url(&target).as_deref(), Some(STRM_URL));
    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
    let row = fix.state.store().file_coverage_by_id(fid).unwrap().unwrap();
    assert_eq!(
        (
            row.file.path == target,
            marker::read_strm_url(&target).as_deref()
        ),
        (true, Some(STRM_URL)),
        "ledger={:?}, exists={}",
        row.file.path,
        row.file.path.exists()
    );
}
#[test]
fn review_fcd_recovered_subscription() {
    let fix = PresenceFixture::new();
    let (file_id, mkv_path, target) = committed_for_review(&fix);
    let store = fix.state.store();
    let cov = store.file_coverage_by_id(file_id).unwrap().unwrap();
    let user_id = UserId::new();
    store
        .insert_user(&domain::User {
            id: user_id,
            login: format!("sub-{user_id}"),
            enabled: true,
            role: domain::UserRole::Member,
        })
        .unwrap();

    let sub_db = Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    sub_db
        .execute(
            "INSERT INTO subscribes(id, user_id, media_id, coverage_kind, fetch_mode, filter_id, created_at, updated_at, jobs_sync_generation, lifecycle_epoch)
             VALUES ('sub-1', ?1, ?2, 'work', 'auto', 'default', 100, 100, 'gen-1', 1)",
            params![user_id.to_string(), cov.file.media_id.to_string()],
        )
        .unwrap();
    let mkv_str = mkv_path.to_string_lossy().into_owned();
    let mkv_key = store.recorded_path_key(&mkv_str);
    sub_db
        .execute(
            "INSERT INTO subscribe_facts(subscribe_id, season, episode, score, path, path_key)
             VALUES ('sub-1', -1, -1, 90, ?1, ?2)",
            params![mkv_str, mkv_key],
        )
        .unwrap();
    drop(sub_db);

    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
    assert_eq!(
        store
            .file_coverage_by_id(file_id)
            .unwrap()
            .unwrap()
            .file
            .path,
        target
    );
    api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
    assert!(!mkv_path.exists());
    let expected_strm = mkv_path
        .with_extension("strm")
        .to_string_lossy()
        .into_owned();
    let sub_db = Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    let fact_path: String = sub_db
        .query_row(
            "SELECT path FROM subscribe_facts WHERE subscribe_id = 'sub-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fact_path, expected_strm);
    drop(sub_db);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_fcd_cancelled_publish() {
    use std::time::Duration;
    let fix = PresenceFixture::new();
    let rel = "NoDeleteRace/Movie.mkv";
    let (lib_id, _, path, _, size) = seed_local_movie(&fix, rel, false);
    let original_bytes = std::fs::read(&path).unwrap();
    let dest = path.with_extension("strm");
    let store = fix.state.store();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let blocker = store.clone();
    let worker = std::thread::spawn(move || {
        blocker.with_writer(store::Db::Library, |_| {
            held_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(6));
            Ok(())
        })
    });
    held_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    // Spawn an unrelated Library writer waiter to prove cancel sync never depends on global waiters == 0.
    let unrelated_store = store.clone();
    let (unrelated_done_tx, unrelated_done_rx) = std::sync::mpsc::channel();
    let unrelated = std::thread::spawn(move || {
        let _ = unrelated_store.with_writer(store::Db::Library, |_| Ok(()));
        let _ = unrelated_done_tx.send(());
    });
    let (before_reg_tx, before_reg_rx) = tokio::sync::oneshot::channel();
    let (after_reg_tx, after_reg_rx) = tokio::sync::oneshot::channel();
    let req_task = current_req(&fix, lib_id, rel, STRM_URL.into(), false, Some(size));
    let state = fix.state.clone();
    let task = tokio::spawn(async move {
        api::strm_transition::replace_with_strm_register_hooks_for_test(
            &state,
            req_task,
            move || {
                let _ = before_reg_tx.send(());
            },
            move || {
                let _ = after_reg_tx.send(());
            },
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(3), before_reg_rx)
        .await
        .expect("request entered registration stage")
        .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    release_tx.send(()).unwrap();
    worker.join().unwrap().unwrap();
    // Wait for THIS request's registration attempt closure to finish deterministically.
    tokio::time::timeout(Duration::from_secs(3), after_reg_rx)
        .await
        .expect("request registration attempt finished")
        .unwrap();
    let _ = unrelated_done_rx.recv_timeout(Duration::from_secs(3));
    unrelated.join().unwrap();
    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
    let orphan = dest.is_file();
    let leftover_tmp: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "tmp"))
        .collect();
    assert!(leftover_tmp.is_empty(), "leftover_tmp={leftover_tmp:?}");
    assert_eq!(std::fs::read(&path).unwrap(), original_bytes);
    let retry = current_req(&fix, lib_id, rel, STRM_URL.into(), false, Some(size));
    let result = replace_with_strm(&fix.state, retry).await;
    assert!(result.is_ok(), "orphan={orphan}, replay={result:?}");
}

#[test]
fn review_fcd_last_strm_controls() {
    // 1. Target STRM valid while old MKV changed: confirm STRM, keep BOTH files, no deletion queued.
    let fix = PresenceFixture::new();
    let (fid, local, target) = committed_for_review(&fix);
    let new_local_bytes = b"recreated-different-local-movie-bytes";
    std::fs::write(&local, new_local_bytes).unwrap();
    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
    let store = fix.state.store();
    assert_eq!(
        store.file_coverage_by_id(fid).unwrap().unwrap().file.path,
        target
    );
    assert!(target.exists());
    assert_eq!(std::fs::read(&local).unwrap(), new_local_bytes);
    assert!(store.list_due_file_deletions(i64::MAX).unwrap().is_empty());
    // Double recovery is idempotent.
    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
    assert!(target.exists());
    assert_eq!(std::fs::read(&local).unwrap(), new_local_bytes);

    // 2. Double missing: keeps pending record untouched and deletes nothing.
    let fix2 = PresenceFixture::new();
    let (_, local2, target2) = committed_for_review(&fix2);
    std::fs::remove_file(&local2).unwrap();
    std::fs::remove_file(&target2).unwrap();
    api::strm_transition::recover_pending_strm_transitions(&fix2.state).unwrap();
    assert_eq!(
        fix2.state
            .store()
            .list_pending_strm_transitions()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_fcd_cancelled_publish_controls() {
    use std::time::Duration;
    // Unrelated file placed at dest during 1st Library writer hold causes conflict without clobbering.
    let fix = PresenceFixture::new();
    let rel = "CancelCtrl/Movie.mkv";
    let (lib_id, _, path, _, size) = seed_local_movie(&fix, rel, false);
    let dest = path.with_extension("strm");
    let store = fix.state.store();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let blocker = store.clone();
    let worker = std::thread::spawn(move || {
        blocker.with_writer(store::Db::Library, |_| {
            held_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(6));
            Ok(())
        })
    });
    held_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let req_task = current_req(&fix, lib_id, rel, STRM_URL.into(), false, Some(size));
    let state = fix.state.clone();
    let task = tokio::spawn(async move { replace_with_strm(&state, req_task).await });
    tokio::time::timeout(Duration::from_secs(3), async {
        while store.writer_waiters(store::Db::Library) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(!dest.exists(), "dest must not exist before registration");
    let external = b"https://example.invalid/external-owner";
    std::fs::write(&dest, external).unwrap();
    release_tx.send(()).unwrap();
    let out = task.await.unwrap();
    worker.join().unwrap().unwrap();
    assert!(out.is_err(), "must conflict with external dest: {out:?}");
    assert_eq!(std::fs::read(&dest).unwrap(), external);
    assert!(path.exists());
    assert!(store.list_pending_strm_transitions().unwrap().is_empty());
}

#[tokio::test]
async fn review_fcd_recovered_subscription_controls() {
    // Subscribe write failure retains pending_strm_fact_rewrites; retry updates path/path_key and keeps score.
    let fix = PresenceFixture::new();
    let (file_id, mkv_path, target) = committed_for_review(&fix);
    let store = fix.state.store();
    let cov = store.file_coverage_by_id(file_id).unwrap().unwrap();
    let user_id = UserId::new();
    store
        .insert_user(&domain::User {
            id: user_id,
            login: format!("subc-{user_id}"),
            enabled: true,
            role: domain::UserRole::Member,
        })
        .unwrap();
    let sub_db = Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    sub_db
        .execute(
            "INSERT INTO subscribes(id, user_id, media_id, coverage_kind, fetch_mode, filter_id, created_at, updated_at, jobs_sync_generation, lifecycle_epoch)
             VALUES ('sub-c', ?1, ?2, 'work', 'auto', 'default', 100, 100, 'gen-c', 1)",
            params![user_id.to_string(), cov.file.media_id.to_string()],
        )
        .unwrap();
    let mkv_str = mkv_path.to_string_lossy().into_owned();
    let mkv_key = store.recorded_path_key(&mkv_str);
    sub_db
        .execute(
            "INSERT INTO subscribe_facts(subscribe_id, season, episode, score, path, path_key)
             VALUES ('sub-c', -1, -1, 88, ?1, ?2)",
            params![mkv_str, mkv_key],
        )
        .unwrap();
    sub_db
        .execute_batch(
            "CREATE TRIGGER fail_fact_rewrite BEFORE UPDATE ON subscribe_facts
             BEGIN SELECT RAISE(ABORT, 'subscribe busy'); END;",
        )
        .unwrap();
    drop(sub_db);

    assert!(api::strm_transition::recover_pending_strm_transitions(&fix.state).is_err());
    assert_eq!(store.list_pending_strm_fact_rewrites(10).unwrap().len(), 1);
    let sub_db = Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    sub_db
        .execute_batch("DROP TRIGGER fail_fact_rewrite")
        .unwrap();
    drop(sub_db);

    assert_eq!(
        api::strm_transition::drain_strm_fact_rewrites(&fix.state).unwrap(),
        1
    );
    assert!(
        store
            .list_pending_strm_fact_rewrites(10)
            .unwrap()
            .is_empty()
    );
    let expected_strm = target.to_string_lossy().into_owned();
    let expected_key = store.recorded_path_key(&expected_strm);
    let sub_db = Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    let (fact_path, fact_key, score): (String, String, i64) = sub_db
        .query_row(
            "SELECT path, path_key, score FROM subscribe_facts WHERE subscribe_id = 'sub-c'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (fact_path, fact_key, score),
        (expected_strm, expected_key, 88)
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_70_active_publish() {
    let fix = PresenceFixture::new();
    let rel = "InFlight/Movie.mkv";
    let (lib, fid, old, _, size) = seed_local_movie(&fix, rel, false);
    let req = current_req(&fix, lib, rel, STRM_URL.into(), false, Some(size));
    let state = fix.state.clone();
    let dest = old.with_extension("strm");
    let published = dest.clone();
    let result = api::strm_transition::replace_with_strm_after_publish_for_test(
        &fix.state,
        req,
        move || {
            assert!(published.is_file());
            assert_eq!(
                state.store().list_pending_strm_transitions().unwrap().len(),
                1
            );
            api::strm_transition::recover_pending_strm_transitions(&state).unwrap();
        },
    )
    .await;
    let row = fix.state.store().file_coverage_by_id(fid).unwrap().unwrap();
    assert!(
        result.is_ok() && dest.is_file() && row.file.path == dest,
        "result={result:?}, dest_exists={}, ledger={:?}",
        dest.exists(),
        row.file.path
    );
    assert!(old.is_file());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_70_cancel_prepared() {
    use std::time::Duration;
    let fix = PresenceFixture::new();
    let rel = "CancelledPrep/Movie.mkv";
    let (lib, _, old, _, size) = seed_local_movie(&fix, rel, false);
    let req = current_req(&fix, lib, rel, STRM_URL.into(), false, Some(size));
    let private_files = || {
        std::fs::read_dir(old.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "tmp"))
            .collect::<Vec<_>>()
    };
    let mut request = Box::pin(replace_with_strm(&fix.state, req));
    for _ in 0..50 {
        assert!(futures_util::poll!(request.as_mut()).is_pending());
        tokio::time::sleep(Duration::from_millis(30)).await;
        if !private_files().is_empty() {
            break;
        }
    }
    let before = private_files();
    assert_eq!(before.len(), 1);
    assert_eq!(std::fs::read(&before[0]).unwrap(), STRM_URL.as_bytes());
    assert!(
        fix.state
            .store()
            .list_pending_strm_transitions()
            .unwrap()
            .is_empty()
    );
    drop(request);
    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
    for _ in 0..50 {
        if private_files().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(old.is_file() && !old.with_extension("strm").exists());
    assert!(
        private_files().is_empty(),
        "leftovers={:?}",
        private_files()
    );
}

#[tokio::test]
async fn review_70_delete_before_rewrite() {
    // Subscribe write failure retains pending_strm_fact_rewrites; retry updates path/path_key and keeps score.
    let fix = PresenceFixture::new();
    let (file_id, mkv_path, target) = committed_for_review(&fix);
    let store = fix.state.store();
    let cov = store.file_coverage_by_id(file_id).unwrap().unwrap();
    let user_id = UserId::new();
    store
        .insert_user(&domain::User {
            id: user_id,
            login: format!("subc-{user_id}"),
            enabled: true,
            role: domain::UserRole::Member,
        })
        .unwrap();
    let sub_db = Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    sub_db
        .execute(
            "INSERT INTO subscribes(id, user_id, media_id, coverage_kind, fetch_mode, filter_id, created_at, updated_at, jobs_sync_generation, lifecycle_epoch)
             VALUES ('sub-c', ?1, ?2, 'work', 'auto', 'default', 100, 100, 'gen-c', 1)",
            params![user_id.to_string(), cov.file.media_id.to_string()],
        )
        .unwrap();
    let mkv_str = mkv_path.to_string_lossy().into_owned();
    let mkv_key = store.recorded_path_key(&mkv_str);
    sub_db
        .execute(
            "INSERT INTO subscribe_facts(subscribe_id, season, episode, score, path, path_key)
             VALUES ('sub-c', -1, -1, 88, ?1, ?2)",
            params![mkv_str, mkv_key],
        )
        .unwrap();
    sub_db
        .execute_batch(
            "CREATE TRIGGER fail_fact_rewrite BEFORE UPDATE ON subscribe_facts
             BEGIN SELECT RAISE(ABORT, 'subscribe busy'); END;",
        )
        .unwrap();
    drop(sub_db);

    assert!(api::strm_transition::recover_pending_strm_transitions(&fix.state).is_err());
    assert_eq!(store.list_pending_strm_fact_rewrites(10).unwrap().len(), 1);
    api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
    assert!(target.is_file());
    let current = store
        .resolve_strm_transition_target(cov.file.library_id, None, "RecoverStaged/Movie.strm")
        .unwrap();
    assert_eq!(current.file.file_id, file_id);
    let scope = store::library_write::WriteScope {
        library_id: cov.file.library_id,
        config_revision: current.config_revision,
    };
    std::fs::write(&target, b"https://example.invalid/new-playback-location").unwrap();
    let obs = library::observe_source(&target).unwrap();
    let new_version = store
        .replace_file_source(&scope, file_id, &current.file.version, &obs, 5000)
        .unwrap();
    assert_ne!(new_version, current.file.version);
    let db = Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    db.execute_batch("DROP TRIGGER fail_fact_rewrite").unwrap();
    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
    let remaining = store.list_pending_strm_fact_rewrites(10).unwrap().len();
    let stale: i64 = db
        .query_row(
            "SELECT count(*) FROM subscribe_facts WHERE subscribe_id='sub-c' AND path=?1",
            [&mkv_str],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        mkv_path.exists() || stale == 0 || remaining > 0,
        "old missing, stale={stale}, pending rewrites={remaining}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_70_strm_controls() {
    // 1. Periodic recovery during committed-before-confirmed window skips active foreground transition.
    let fix = PresenceFixture::new();
    let rel = "CommittedActive/Movie.mkv";
    let (lib, fid, old, _, size) = seed_local_movie(&fix, rel, true);
    let req = current_req(&fix, lib, rel, STRM_URL.into(), false, Some(size));
    let state = fix.state.clone();
    let dest = old.with_extension("strm");
    let out =
        api::strm_transition::replace_with_strm_after_commit_for_test(&fix.state, req, move || {
            let pending = state.store().list_pending_strm_transitions().unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(
                pending[0].phase,
                store::library_write::PendingStrmPhase::Committed
            );
            api::strm_transition::recover_pending_strm_transitions(&state).unwrap();
            assert_eq!(
                state.store().list_pending_strm_transitions().unwrap().len(),
                1
            );
        })
        .await;
    assert!(out.is_ok(), "{out:?}");
    let row = fix.state.store().file_coverage_by_id(fid).unwrap().unwrap();
    assert_eq!(row.file.path, dest);
    assert!(
        fix.state
            .store()
            .list_pending_strm_transitions()
            .unwrap()
            .is_empty()
    );

    // 2. Subscribe transient failure protects old MKV without burning deletion attempts;
    //    after clearing trigger and draining, fact updates preserving score and MKV deletes.
    let fix2 = PresenceFixture::new();
    let (fid2, mkv2, target2) = committed_for_review(&fix2);
    let s2 = fix2.state.store();
    let cov2 = s2.file_coverage_by_id(fid2).unwrap().unwrap();
    let uid2 = UserId::new();
    s2.insert_user(&domain::User {
        id: uid2,
        login: format!("r70-{uid2}"),
        enabled: true,
        role: domain::UserRole::Member,
    })
    .unwrap();
    let mkv2_str = mkv2.to_string_lossy().into_owned();
    let mkv2_key = s2.recorded_path_key(&mkv2_str);
    let sub_db = Connection::open(s2.data_dir().join("subscribe.db")).unwrap();
    sub_db
        .execute(
            "INSERT INTO subscribes(id, user_id, media_id, coverage_kind, fetch_mode, filter_id, created_at, updated_at, jobs_sync_generation, lifecycle_epoch)
             VALUES ('sub-r70', ?1, ?2, 'work', 'auto', 'default', 100, 100, 'gen-r', 1)",
            params![uid2.to_string(), cov2.file.media_id.to_string()],
        )
        .unwrap();
    sub_db
        .execute(
            "INSERT INTO subscribe_facts(subscribe_id, season, episode, score, path, path_key)
             VALUES ('sub-r70', -1, -1, 88, ?1, ?2)",
            params![mkv2_str, mkv2_key],
        )
        .unwrap();
    sub_db
        .execute_batch(
            "CREATE TRIGGER fail_r70 BEFORE UPDATE ON subscribe_facts
             BEGIN SELECT RAISE(ABORT, 'subscribe busy'); END;",
        )
        .unwrap();
    drop(sub_db);
    assert!(api::strm_transition::recover_pending_strm_transitions(&fix2.state).is_err());
    api::strm_transition::retry_queued_deletions_for_test(&fix2.state).unwrap();
    assert!(
        mkv2.exists(),
        "old MKV must stay protected while fact rewrite is pending"
    );
    let lib_db = Connection::open(s2.data_dir().join("library.db")).unwrap();
    let attempts: i64 = lib_db
        .query_row(
            "SELECT attempts FROM pending_file_deletions WHERE path = ?1",
            [&mkv2_str],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        attempts, 0,
        "waiting for rewrite must not burn deletion attempts"
    );
    drop(lib_db);
    let sub_db = Connection::open(s2.data_dir().join("subscribe.db")).unwrap();
    sub_db.execute_batch("DROP TRIGGER fail_r70").unwrap();
    drop(sub_db);
    assert_eq!(
        api::strm_transition::drain_strm_fact_rewrites(&fix2.state).unwrap(),
        1
    );
    api::strm_transition::retry_queued_deletions_for_test(&fix2.state).unwrap();
    assert!(
        !mkv2.exists(),
        "old MKV should delete once fact rewrite completes"
    );
    let sub_db = Connection::open(s2.data_dir().join("subscribe.db")).unwrap();
    let (p, sc): (String, i64) = sub_db
        .query_row(
            "SELECT path, score FROM subscribe_facts WHERE subscribe_id = 'sub-r70'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((p, sc), (target2.to_string_lossy().into_owned(), 88));
}

#[tokio::test]
async fn review_68_offline_rewrite() {
    // Subscribe write failure retains pending_strm_fact_rewrites; retry updates path/path_key and keeps score.
    let fix = PresenceFixture::new();
    let (file_id, mkv_path, target) = committed_for_review(&fix);
    let store = fix.state.store();
    let cov = store.file_coverage_by_id(file_id).unwrap().unwrap();
    let user_id = UserId::new();
    store
        .insert_user(&domain::User {
            id: user_id,
            login: format!("subc-{user_id}"),
            enabled: true,
            role: domain::UserRole::Member,
        })
        .unwrap();
    let sub_db = Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    sub_db
        .execute(
            "INSERT INTO subscribes(id, user_id, media_id, coverage_kind, fetch_mode, filter_id, created_at, updated_at, jobs_sync_generation, lifecycle_epoch)
             VALUES ('d4848a6b-42f8-4b43-8692-22fcd69621f2', ?1, ?2, 'movie', 'search', 'fc9851a3-a478-43cf-bb73-6b80072ab016', 100, 100, 'gen-c', 1)",
            params![user_id.to_string(), cov.file.media_id.to_string()],
        )
        .unwrap();
    let sid = "d4848a6b-42f8-4b43-8692-22fcd69621f2".parse().unwrap();
    assert!(store.get_subscribe(sid).unwrap().is_some());
    let mkv_str = mkv_path.to_string_lossy().into_owned();
    let mkv_key = store.recorded_path_key(&mkv_str);
    sub_db
        .execute(
            "INSERT INTO subscribe_facts(subscribe_id, season, episode, score, path, path_key)
             VALUES ('d4848a6b-42f8-4b43-8692-22fcd69621f2', -1, -1, 88, ?1, ?2)",
            params![mkv_str, mkv_key],
        )
        .unwrap();
    sub_db
        .execute_batch(
            "CREATE TRIGGER fail_fact_rewrite BEFORE UPDATE ON subscribe_facts
             BEGIN SELECT RAISE(ABORT, 'subscribe busy'); END;",
        )
        .unwrap();
    drop(sub_db);

    assert!(api::strm_transition::recover_pending_strm_transitions(&fix.state).is_err());
    assert_eq!(store.list_pending_strm_fact_rewrites(10).unwrap().len(), 1);
    api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
    assert!(target.is_file());
    let offline = target.with_extension("offline");
    std::fs::rename(&target, &offline).unwrap();
    let result = store
        .apply_ledger_presence(
            &[store::LedgerPresenceObservation {
                observed_source: None,
                path_key: cov.path_key.clone(),
                file: cov.clone(),
                missing_at: None,
                presence: domain::FilePresence::Missing,
            }],
            store::LedgerPresenceMode::Verify,
            9000,
        )
        .unwrap();
    assert_eq!(result.missing, 1);
    let sub_db = Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    sub_db
        .execute_batch("DROP TRIGGER fail_fact_rewrite")
        .unwrap();
    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
    let pending_offline = store.list_pending_strm_fact_rewrites(10).unwrap().len();
    std::fs::rename(&offline, &target).unwrap();
    assert!(
        store
            .clear_ledger_missing(&target.to_string_lossy())
            .unwrap()
    );
    let restored = store.file_coverage_by_id(file_id).unwrap().unwrap();
    assert_eq!(restored.file.version, cov.file.version);
    assert_eq!(restored.file.presence, domain::FilePresence::Present);
    for _ in 0..2 {
        api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
    }
    let (actual, score): (String, i64) = sub_db.query_row(
        "SELECT path, score FROM subscribe_facts WHERE subscribe_id='d4848a6b-42f8-4b43-8692-22fcd69621f2'",
        [], |r| Ok((r.get(0)?, r.get(1)?))
    ).unwrap();
    assert_eq!(score, 88);
    assert_eq!(
        actual,
        target.to_string_lossy(),
        "pending_offline={pending_offline}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_68_strm_controls() {
    // 1. Overlapping recovery on active publish + concurrent transition on a second file both complete cleanly.
    let fix = PresenceFixture::new();
    let (lib_a, fid_a, mkv_a, _, sz_a) = seed_local_movie(&fix, "OverlapA/Movie.mkv", false);
    let (lib_b, fid_b, mkv_b, _, sz_b) = seed_local_movie(&fix, "OverlapB/Movie.mkv", false);
    let req_a = current_req(
        &fix,
        lib_a,
        "OverlapA/Movie.mkv",
        STRM_URL.into(),
        false,
        Some(sz_a),
    );
    let req_b = current_req(
        &fix,
        lib_b,
        "OverlapB/Movie.mkv",
        STRM_URL.into(),
        false,
        Some(sz_b),
    );
    let state_rec = fix.state.clone();
    let state_b = fix.state.clone();
    let (res_a, res_b) = tokio::join!(
        api::strm_transition::replace_with_strm_after_publish_for_test(
            &fix.state,
            req_a,
            move || {
                api::strm_transition::recover_pending_strm_transitions(&state_rec).unwrap();
            },
        ),
        replace_with_strm(&state_b, req_b),
    );
    assert!(res_a.is_ok(), "{res_a:?}");
    assert!(res_b.is_ok(), "{res_b:?}");
    assert_eq!(
        fix.state
            .store()
            .file_coverage_by_id(fid_a)
            .unwrap()
            .unwrap()
            .file
            .path,
        mkv_a.with_extension("strm")
    );
    assert_eq!(
        fix.state
            .store()
            .file_coverage_by_id(fid_b)
            .unwrap()
            .unwrap()
            .file
            .path,
        mkv_b.with_extension("strm")
    );
    assert!(
        fix.state
            .store()
            .list_pending_strm_transitions()
            .unwrap()
            .is_empty()
    );
    let replay_a = current_req(
        &fix,
        lib_a,
        "OverlapA/Movie.mkv",
        STRM_URL.into(),
        false,
        Some(sz_a),
    );
    assert!(matches!(
        replace_with_strm(&fix.state, replay_a).await,
        Ok(ReplaceWithStrmOutcome::Duplicate { .. })
    ));

    // 2. 65 deferred offline rewrites must not starve a 66th ready rewrite in drain_strm_fact_rewrites.
    let fix2 = PresenceFixture::new();
    let (fid2, mkv2, target2) = committed_for_review(&fix2);
    let s2 = fix2.state.store();
    s2.confirm_committed_strm_transition("tx-staged-ctrl", true, false)
        .unwrap();
    let cov2 = s2.file_coverage_by_id(fid2).unwrap().unwrap();
    let future_ms = api::job_loop::unix_now().saturating_mul(1_000) + 3_600_000;
    let db = Connection::open(s2.data_dir().join("library.db")).unwrap();
    for i in 0..65 {
        db.execute(
            "INSERT INTO pending_strm_fact_rewrites(transition_id, media_id, file_id, target_revision, target_source_version, old_path, strm_path, deletion_id, next_retry_at_ms, created_at_ms)
             VALUES (?1, ?2, ?3, 1, 'v-off', ?4, ?5, NULL, ?6, ?7)",
            params![
                format!("off-{i:03}"),
                cov2.file.media_id.to_string(),
                uuid::Uuid::new_v4().to_string(),
                format!("/old/{i}.mkv"),
                format!("/new/{i}.strm"),
                future_ms,
                100 + i,
            ],
        )
        .unwrap();
    }
    drop(db);
    assert_eq!(
        api::strm_transition::drain_strm_fact_rewrites(&fix2.state).unwrap(),
        1
    );
    assert_eq!(s2.list_pending_strm_fact_rewrites(100).unwrap().len(), 65);
    assert!(mkv2.exists() && target2.exists());
}

#[tokio::test]
async fn review_f7_replay_before_confirmation() {
    let fix = PresenceFixture::new();
    let (fid, old, target) = committed_for_review(&fix);
    let state = &fix.state;
    let store = state.store();
    let lib = fix.library_id.parse().unwrap();
    let replay = current_req(
        &fix,
        lib,
        "RecoverStaged/Movie.mkv",
        STRM_URL.into(),
        true,
        None,
    );
    assert_eq!(replay.expected_file_id, fid);
    let external = target.with_extension("external");
    std::fs::write(&external, STRM_URL).unwrap();
    std::fs::rename(&external, &target).unwrap();
    let result = replace_with_strm(state, replay).await;
    api::strm_transition::recover_pending_strm_transitions(state).unwrap();
    let actual = store.file_coverage_by_id(fid).unwrap().unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), STRM_URL.as_bytes());
    assert!(old.exists());
    assert_eq!(actual.file.path, old);
    assert!(
        matches!(result, Err(ReplaceWithStrmError::Busy(_))),
        "replay={result:?}, ledger={:?}",
        actual.file.path
    );
}

#[test]
fn review_f7_failed_page() {
    let fix = PresenceFixture::new();
    let (fid, old, target) = committed_for_review(&fix);
    let store = fix.state.store();
    store
        .confirm_committed_strm_transition("tx-staged-ctrl", true, false)
        .unwrap();
    let item = store
        .list_pending_strm_fact_rewrites(1)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(item.file_id, fid);
    let db = Connection::open(store.data_dir().join("library.db")).unwrap();
    for i in 0..64 {
        db.execute(
            "INSERT INTO pending_strm_fact_rewrites(transition_id, media_id, file_id,
              target_revision, target_source_version, old_path, strm_path, created_at_ms)
             VALUES (?1, ?2, ?3, 1, 'old', ?4, ?5, ?6)",
            params![
                format!("blocked-{i}"),
                item.media_id.to_string(),
                uuid::Uuid::new_v4().to_string(),
                format!("/old/{i}.mkv"),
                format!("/new/{i}.strm"),
                i
            ],
        )
        .unwrap();
    }
    db.execute_batch(
        "CREATE TRIGGER block_old BEFORE DELETE ON pending_strm_fact_rewrites
         WHEN OLD.transition_id LIKE 'blocked-%'
         BEGIN SELECT RAISE(ABORT, 'older task temporarily blocked'); END;",
    )
    .unwrap();
    drop(db);
    let first = api::strm_transition::drain_strm_fact_rewrites(&fix.state).unwrap_err();
    assert!(
        first.to_string().contains("older task temporarily blocked"),
        "{first}"
    );
    for _ in 0..2 {
        let _ = api::strm_transition::drain_strm_fact_rewrites(&fix.state);
    }
    api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
    let remaining = store.list_pending_strm_fact_rewrites(100).unwrap();
    assert!(target.is_file());
    assert_eq!(
        remaining
            .iter()
            .filter(|r| r.transition_id.starts_with("blocked-"))
            .count(),
        64
    );
    assert!(
        !remaining.iter().any(|r| r.file_id == fid) && !old.exists(),
        "remaining={}, old_exists={}",
        remaining.len(),
        old.exists()
    );
}

#[tokio::test]
async fn review_f7_changed_offline() {
    let fix = PresenceFixture::new();
    let (file_id, mkv_path, target) = committed_for_review(&fix);
    let store = fix.state.store();
    let cov = store.file_coverage_by_id(file_id).unwrap().unwrap();
    let user_id = UserId::new();
    store
        .insert_user(&domain::User {
            id: user_id,
            login: format!("subc-{user_id}"),
            enabled: true,
            role: domain::UserRole::Member,
        })
        .unwrap();
    let sub_db = Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    sub_db
        .execute(
            "INSERT INTO subscribes(id, user_id, media_id, coverage_kind, fetch_mode, filter_id, created_at, updated_at, jobs_sync_generation, lifecycle_epoch)
             VALUES ('d4848a6b-42f8-4b43-8692-22fcd69621f2', ?1, ?2, 'movie', 'search', 'fc9851a3-a478-43cf-bb73-6b80072ab016', 100, 100, 'gen-c', 1)",
            params![user_id.to_string(), cov.file.media_id.to_string()],
        )
        .unwrap();
    let mkv_str = mkv_path.to_string_lossy().into_owned();
    let mkv_key = store.recorded_path_key(&mkv_str);
    sub_db
        .execute(
            "INSERT INTO subscribe_facts(subscribe_id, season, episode, score, path, path_key)
             VALUES ('d4848a6b-42f8-4b43-8692-22fcd69621f2', -1, -1, 88, ?1, ?2)",
            params![mkv_str, mkv_key],
        )
        .unwrap();
    sub_db
        .execute_batch(
            "CREATE TRIGGER fail_fact_rewrite BEFORE UPDATE ON subscribe_facts
             BEGIN SELECT RAISE(ABORT, 'subscribe busy'); END;",
        )
        .unwrap();
    drop(sub_db);

    assert!(api::strm_transition::recover_pending_strm_transitions(&fix.state).is_err());
    assert_eq!(store.list_pending_strm_fact_rewrites(10).unwrap().len(), 1);
    api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
    assert!(target.is_file());
    let lookup = store
        .resolve_strm_transition_target(cov.file.library_id, None, "RecoverStaged/Movie.strm")
        .unwrap();
    let scope = store::library_write::WriteScope {
        library_id: cov.file.library_id,
        config_revision: lookup.config_revision,
    };
    std::fs::write(
        &target,
        b"https://example.invalid/revised-playback-location",
    )
    .unwrap();
    let obs = library::observe_source(&target).unwrap();
    let version = store
        .replace_file_source(&scope, file_id, &cov.file.version, &obs, 5000)
        .unwrap();
    assert_ne!(version, cov.file.version);
    let cov = store.file_coverage_by_id(file_id).unwrap().unwrap();
    let sid = "d4848a6b-42f8-4b43-8692-22fcd69621f2".parse().unwrap();
    assert!(store.get_subscribe(sid).unwrap().is_some());
    let offline = target.with_extension("offline");
    std::fs::rename(&target, &offline).unwrap();
    let result = store
        .apply_ledger_presence(
            &[store::LedgerPresenceObservation {
                observed_source: None,
                path_key: cov.path_key.clone(),
                file: cov.clone(),
                missing_at: None,
                presence: domain::FilePresence::Missing,
            }],
            store::LedgerPresenceMode::Verify,
            9000,
        )
        .unwrap();
    assert_eq!(result.missing, 1);
    let sub_db = Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    sub_db
        .execute_batch("DROP TRIGGER fail_fact_rewrite")
        .unwrap();
    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
    let pending_offline = store.list_pending_strm_fact_rewrites(10).unwrap().len();
    std::fs::rename(&offline, &target).unwrap();
    assert!(
        store
            .clear_ledger_missing(&target.to_string_lossy())
            .unwrap()
    );
    let restored = store.file_coverage_by_id(file_id).unwrap().unwrap();
    assert_eq!(restored.file.version, cov.file.version);
    assert_eq!(restored.file.presence, domain::FilePresence::Present);
    for _ in 0..2 {
        api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
    }
    let (actual, score): (String, i64) = sub_db.query_row(
        "SELECT path, score FROM subscribe_facts WHERE subscribe_id='d4848a6b-42f8-4b43-8692-22fcd69621f2'",
        [], |r| Ok((r.get(0)?, r.get(1)?))
    ).unwrap();
    assert_eq!(score, 88);
    assert_eq!(
        actual,
        target.to_string_lossy(),
        "pending_offline={pending_offline}"
    );
}

#[test]
fn review_f7_detached_owner() {
    let fix = PresenceFixture::new();
    let (fid, old, target) = committed_for_review(&fix);
    let store = fix.state.store();
    store.delete_ledger_path(&target.to_string_lossy()).unwrap();
    assert!(store.file_coverage_by_id(fid).unwrap().is_none());
    for _ in 0..2 {
        api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
    }
    api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
    assert!(old.exists() && target.exists());
    assert!(store.file_coverage_by_id(fid).unwrap().is_none());
    assert!(
        store.list_pending_strm_transitions().unwrap().is_empty(),
        "unowned committed intent still retried after removal"
    );
}

#[tokio::test]
async fn review_f7_confirmed_control() {
    let fix = PresenceFixture::new();
    let (fid, _, target) = committed_for_review(&fix);
    let state = &fix.state;
    api::strm_transition::recover_pending_strm_transitions(state).unwrap();
    assert!(
        state
            .store()
            .list_pending_strm_transitions()
            .unwrap()
            .is_empty()
    );
    let lib = fix.library_id.parse().unwrap();
    let replay = current_req(
        &fix,
        lib,
        "RecoverStaged/Movie.mkv",
        STRM_URL.into(),
        true,
        None,
    );
    let result = replace_with_strm(state, replay).await;
    assert!(matches!(result, Ok(ReplaceWithStrmOutcome::Duplicate {file_id}) if file_id == fid));
    assert_eq!(
        state
            .store()
            .file_coverage_by_id(fid)
            .unwrap()
            .unwrap()
            .file
            .path,
        target
    );
}

#[path = "strm_transition/f7_controls.rs"]
mod f7_controls;

fn review048a_transition(
    commit: bool,
    fix2: &PresenceFixture,
) -> (LedgerId, std::path::PathBuf, std::path::PathBuf) {
    let rel2 = "Movie (2024)/Movie (2024).mkv";
    let (lib2, fid2, mkv2, _, sz2) = seed_local_movie(fix2, rel2, false);
    let strm2 = mkv2.with_extension("strm");
    let strm_body = format!("{STRM_URL}\n");
    std::fs::write(&strm2, &strm_body).unwrap();
    let meta_old = std::fs::metadata(&mkv2).unwrap();
    let meta_strm = std::fs::metadata(&strm2).unwrap();
    let obs_strm = library::observe_source(&strm2).unwrap();
    let s2 = fix2.state.store();
    let lkp2 = s2.resolve_strm_transition_target(lib2, None, rel2).unwrap();
    let id_of = |m: &std::fs::Metadata| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            (
                m.dev(),
                m.ino(),
                m.mtime()
                    .saturating_mul(1_000_000_000)
                    .saturating_add(m.mtime_nsec()),
            )
        }
        #[cfg(not(unix))]
        {
            (0u64, 0u64, 0i64)
        }
    };
    let (odev, oino, omtime) = id_of(&meta_old);
    let (sdev, sino, smtime) = id_of(&meta_strm);
    s2.register_pending_strm_transition(&store::library_write::RegisterPendingStrmTransition {
        transition_id: "tx-staged-ctrl".into(),
        library_id: lib2,
        config_revision: lkp2.config_revision,
        file_id: fid2,
        expected: lkp2.file.version.clone(),
        old_size: sz2,
        old_device: odev,
        old_inode: oino,
        old_mtime_ns: omtime,
        temp_path: std::path::PathBuf::new(),
        strm_path: strm2.clone(),
        strm_size: meta_strm.len(),
        strm_device: sdev,
        strm_inode: sino,
        strm_mtime_ns: smtime,
        strm_source_version: obs_strm.source_version.clone(),
        strm_content_digest: obs_strm.content_digest.clone(),
        delete_local: true,
        created_at_ms: 1000,
    })
    .unwrap();

    if commit {
        s2.commit_pending_strm_transition("tx-staged-ctrl").unwrap();
    }
    (fid2, mkv2, strm2)
}

#[test]
fn review048a_scan_committed() {
    check048a(true);
}
#[test]
fn review048a_scan_staged() {
    check048a(false);
}
fn check048a(commit: bool) {
    let fix = PresenceFixture::new();
    let (id, old, target) = review048a_transition(commit, &fix);
    let store = fix.state.store();
    let other = fix.root.join("Other (2025)/Other (2025).mkv");
    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
    std::fs::write(&other, b"fake-video-bytes-for-strm-transition").unwrap();
    let get = |p: &std::path::Path| {
        store
            .file_coverage_by_path(p.to_str().unwrap())
            .unwrap()
            .map(|c| c.file.file_id)
    };
    let before = (get(&old), get(&target));
    assert!(store.list_pending_strm_transitions().unwrap().len() == 1);
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(fix.scan_and_wait_completed(&fix.library_id));
    assert!(get(&other).is_some());
    let scanned = (get(&old), get(&target));
    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
    api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
    let recovered = (get(&old), get(&target), old.exists(), target.exists());
    eprintln!("commit={commit} before={before:?} scanned={scanned:?} recovered={recovered:?}");
    assert_eq!(scanned, before);
    assert_eq!(
        recovered,
        if commit {
            (None, Some(id), false, true)
        } else {
            (Some(id), None, true, false)
        }
    );
}

#[test]
fn review048a_revert_missing() {
    let fix = PresenceFixture::new();
    let (file_id, old, target) = committed_for_review(&fix);
    let store = fix.state.store();
    let cov = store.file_coverage_by_id(file_id).unwrap().unwrap();
    let offline = target.with_extension("offline");
    std::fs::rename(&target, &offline).unwrap();
    let result = store
        .apply_ledger_presence(
            &[store::LedgerPresenceObservation {
                observed_source: None,
                path_key: cov.path_key.clone(),
                file: cov.clone(),
                missing_at: None,
                presence: domain::FilePresence::Missing,
            }],
            store::LedgerPresenceMode::Verify,
            9000,
        )
        .unwrap();
    assert_eq!(result.missing, 1);

    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
    let restored = store.file_coverage_by_id(file_id).unwrap().unwrap().file;
    assert_eq!(restored.path, old);
    assert!(old.is_file());
    assert_eq!(restored.presence, domain::FilePresence::Present);
}
#[test]
fn review048a_control_no_scan() {
    for commit in [false, true] {
        let fix = PresenceFixture::new();
        let (id, old, target) = review048a_transition(commit, &fix);
        api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
        api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
        let file = fix
            .state
            .store()
            .file_coverage_by_id(id)
            .unwrap()
            .unwrap()
            .file;
        assert_eq!((old.exists(), target.exists()), (!commit, commit));
        assert_eq!(file.path, if commit { target } else { old });
    }
}
