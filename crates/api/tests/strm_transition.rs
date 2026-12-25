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

#[test]
fn replace_with_strm_keeps_single_transfer_row_sidecars_and_hardlink_source() {
    let fix = PresenceFixture::new();
    let (lib_id, file_id, mkv_path, dl_src, size) =
        seed_local_movie(&fix, "Movie (2024)/Movie (2024).mkv", true);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let outcome = rt
        .block_on(replace_with_strm(
            &fix.state,
            ReplaceWithStrmRequest {
                library_id: lib_id,
                root_id: None,
                relative_path: "Movie (2024)/Movie (2024).mkv".into(),
                strm_url: STRM_URL.into(),
                delete_local: true,
                expected_size_bytes: Some(size),
            },
        ))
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
                library_id: lib_id,
                root_id: None,
                relative_path: "Movie (2024)/Movie (2024).mkv".into(),
                strm_url: STRM_URL.replace("127.0.0.1:18765", "media.example.com"),
                delete_local: true,
                expected_size_bytes: Some(size),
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
            ReplaceWithStrmRequest {
                library_id: lib_id,
                root_id: None,
                relative_path: "Changed/Changed.mkv".into(),
                strm_url: STRM_URL.into(),
                delete_local: true,
                expected_size_bytes: Some(size + 100),
            },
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
            ReplaceWithStrmRequest {
                library_id: lib_id,
                root_id: None,
                relative_path: "Active/Active.mkv".into(),
                strm_url: STRM_URL.into(),
                delete_local: true,
                expected_size_bytes: Some(size),
            },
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
            ReplaceWithStrmRequest {
                library_id: lib_id,
                root_id: None,
                relative_path: "SubMovie/SubMovie.mkv".into(),
                strm_url: STRM_URL.into(),
                delete_local: true,
                expected_size_bytes: Some(size),
            },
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
    assert!(!mkv_path.exists());
    assert!(store.list_pending_file_deletions().unwrap().is_empty());
}
