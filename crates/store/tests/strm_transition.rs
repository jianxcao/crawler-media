//! M1 TDD tests for in-place local-file -> `.strm` ledger transition.

use domain::{
    Confidence, FileVersion, LedgerId, LibraryId, Media, MediaId, MediaKind, QualitySource,
    UnitKey, UserId,
};
use rusqlite::{Connection, params};
use store::library_write::{DeferredLocalDeletion, WriteScope};
use store::test_support::FixtureFile;
use store::{Store, StoreError, TransferPageQuery};

fn make_media(store: &Store, kind: MediaKind, title: &str) -> Media {
    let media = Media {
        id: MediaId::new(),
        kind,
        title: title.to_string(),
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
    media
}

fn make_library(
    store: &Store,
    kind: MediaKind,
    name: &str,
    roots: &[&std::path::Path],
) -> store::Library {
    let root_strs: Vec<&str> = roots.iter().map(|p| p.to_str().unwrap()).collect();
    store
        .create_library(kind, name, &root_strs, "everyone", true, &[])
        .unwrap()
}

fn insert_local_file(
    store: &Store,
    data_dir: &std::path::Path,
    media_id: MediaId,
    path: &std::path::Path,
    unit: UnitKey,
    source_path: &std::path::Path,
) -> (LedgerId, FileVersion) {
    let file_id = LedgerId::new();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, b"fixture-video-bytes").unwrap();
    let (season, episode) = if unit == UnitKey::WHOLE {
        (None, None)
    } else {
        (Some(unit.season as u32), Some(unit.episode as u32))
    };
    let row = FixtureFile {
        file_id: Some(file_id),
        media_id,
        path: path.to_string_lossy().into_owned(),
        season,
        episode,
        resolution: Some("1080p".into()),
        codec: Some("hevc".into()),
        hdr: Some("HDR10".into()),
        quality_source: QualitySource::Probe,
        confidence: Confidence::High,
        filter_score: Some(85),
        source_path: Some(source_path.to_string_lossy().into_owned()),
        transfer_mode: Some("hardlink".into()),
    };
    store::test_support::publish_fixture_file(store, &row).unwrap();
    let version = store
        .file_coverage_by_id(file_id)
        .unwrap()
        .unwrap()
        .file
        .version;
    let conn = Connection::open(data_dir.join("library.db")).unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO file_details(file_id, source_revision, source_version, tracks_version, video_json, audio_json, subtitle_json, chapters_json, format_duration_ms)
         VALUES (?1, ?2, ?3, 2, '{\"codec\":\"hevc\"}', '[{\"codec\":\"eac3\",\"language\":\"zh\"}]', '[{\"codec\":\"ass\",\"language\":\"zh\"}]', '[{\"start_ms\":0,\"title\":\"Opening\"}]', 5400000)",
        params![file_id.to_string(), version.revision, version.source_version],
    )
    .unwrap();
    conn.execute(
        "UPDATE library_files SET duration_ms = 5400000, tracks_version = 2 WHERE file_id = ?1",
        params![file_id.to_string()],
    )
    .unwrap();
    (file_id, version)
}

fn strm_obs(digest: &str) -> library::SourceObservation {
    library::SourceObservation {
        source_version: format!("strm:{digest}"),
        size_bytes: Some(64),
        modified_ns: Some(999),
        created_ns: Some(999),
        content_digest: Some(digest.to_string()),
    }
}

#[test]
fn transition_file_to_strm_preserves_identity_details_resume_and_single_transfer_row() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let store = Store::open(&data_dir).unwrap();
    let root = tmp.path().join("movies");
    let dl_src = tmp.path().join("downloads/Movie.mkv");
    std::fs::create_dir_all(&root).unwrap();
    let lib = make_library(&store, MediaKind::Movie, "Movies", &[&root]);
    let lib_id: LibraryId = lib.id.parse().unwrap();
    let media = make_media(&store, MediaKind::Movie, "Example");
    let mkv_path = root.join("Example (2024)/Example (2024).mkv");
    let strm_path = root.join("Example (2024)/Example (2024).strm");
    let (file_id, version) = insert_local_file(
        &store,
        &data_dir,
        media.id,
        &mkv_path,
        UnitKey::WHOLE,
        &dl_src,
    );

    let user_id = UserId::new();
    {
        let conn = Connection::open(data_dir.join("library.db")).unwrap();
        conn.execute(
            "INSERT INTO playback_units(user_id, media_id, season, episode, played, has_played_assertion, played_changed_at_ms, favorite, position_ms, duration_ms, resume_file_id, resume_file_revision, resume_source_version, timeline_mode, tracks_version, audio_track, subtitle_track)
             VALUES (?1, ?2, -1, -1, 0, 1, 1000, 1, 420000, 5400000, ?3, ?4, ?5, 'full_file', 2, 'embedded:1', 'embedded:2')",
            params![user_id.to_string(), media.id.to_string(), file_id.to_string(), version.revision, version.source_version],
        )
        .unwrap();
    }

    let lookup = store
        .resolve_strm_transition_target(lib_id, None, "Example (2024)/Example (2024).mkv")
        .unwrap();
    assert_eq!(lookup.file.file_id, file_id);
    assert!(!lookup.is_strm);

    let obs = strm_obs("abc123");
    let res = store
        .transition_file_to_strm(
            &WriteScope {
                library_id: lib_id,
                config_revision: lookup.config_revision,
            },
            file_id,
            &version,
            &strm_path,
            &obs,
            None,
            2000,
        )
        .unwrap();
    assert_eq!(res.file_id, file_id);
    assert_eq!(res.version.revision, version.revision + 1);
    assert_eq!(res.version.source_version, obs.source_version);
    assert!(!res.deferred_local_deletion);

    let page = store.transfer_page(&TransferPageQuery::default()).unwrap();
    assert_eq!(page.files.len(), 1);
    assert_eq!(page.summary.total_files, 1);
    assert_eq!(page.summary.strm_count, 1);
    assert_eq!(page.summary.local_size_bytes, 0);
    let row = &page.files[0];
    assert!(row.is_strm);
    assert_eq!(row.coverage.file.file_id, file_id);
    assert_eq!(
        row.coverage.file.source_path.as_deref(),
        Some(dl_src.as_path())
    );
    assert_eq!(row.coverage.file.resolution.as_deref(), Some("1080p"));
    assert_eq!(row.coverage.file.codec.as_deref(), Some("hevc"));
    assert_eq!(row.coverage.file.hdr.as_deref(), Some("HDR10"));
    assert_eq!(row.effective_duration_ms, Some(5_400_000));

    let conn = Connection::open(data_dir.join("library.db")).unwrap();
    let (detail_rev, detail_src, audio_json): (i64, String, String) = conn
        .query_row(
            "SELECT source_revision, source_version, audio_json FROM file_details WHERE file_id = ?1",
            params![file_id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(detail_rev, res.version.revision);
    assert_eq!(detail_src, obs.source_version);
    assert!(audio_json.contains("eac3"));

    let (res_rev, res_src, pos, fav): (i64, String, i64, i64) = conn
        .query_row(
            "SELECT resume_file_revision, resume_source_version, position_ms, favorite FROM playback_units WHERE user_id = ?1 AND media_id = ?2",
            params![user_id.to_string(), media.id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(res_rev, res.version.revision);
    assert_eq!(res_src, obs.source_version);
    assert_eq!(pos, 420_000);
    assert_eq!(fav, 1);

    let replay = store
        .resolve_strm_transition_target(lib_id, None, "Example (2024)/Example (2024).mkv")
        .unwrap();
    assert!(replay.is_strm);
    assert_eq!(replay.file.file_id, file_id);
}

#[test]
fn transition_file_to_strm_disambiguates_multi_root_libraries() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let store = Store::open(&data_dir).unwrap();
    let root_a = tmp.path().join("disk1");
    let root_b = tmp.path().join("disk2");
    std::fs::create_dir_all(&root_a).unwrap();
    std::fs::create_dir_all(&root_b).unwrap();
    let lib = make_library(&store, MediaKind::Tv, "TV", &[&root_a, &root_b]);
    let lib_id: LibraryId = lib.id.parse().unwrap();
    let media = make_media(&store, MediaKind::Tv, "Show");
    let mkv_b = root_b.join("Show/S01E01.mkv");
    let (file_b, _) = insert_local_file(
        &store,
        &data_dir,
        media.id,
        &mkv_b,
        UnitKey::new(1, 1),
        &tmp.path().join("dl/S01E01.mkv"),
    );

    let err = store
        .resolve_strm_transition_target(lib_id, None, "Show/S01E01.mkv")
        .unwrap_err();
    assert!(
        err.to_string().contains("ambiguous_root"),
        "expected ambiguous_root error, got: {err}"
    );

    let roots = store.list_library_roots().unwrap();
    let root_b_id = roots.iter().find(|r| r.path == root_b).unwrap().id.clone();
    let lookup = store
        .resolve_strm_transition_target(lib_id, Some(&root_b_id), "Show/S01E01.mkv")
        .unwrap();
    assert_eq!(lookup.file.file_id, file_b);
}

#[test]
fn transition_file_to_strm_rejects_stale_version_occupied_target_and_removal() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let store = Store::open(&data_dir).unwrap();
    let root = tmp.path().join("movies");
    std::fs::create_dir_all(&root).unwrap();
    let lib = make_library(&store, MediaKind::Movie, "Movies", &[&root]);
    let lib_id: LibraryId = lib.id.parse().unwrap();
    let media = make_media(&store, MediaKind::Movie, "Movie");
    let mkv = root.join("Movie.mkv");
    let strm = root.join("Movie.strm");
    let (file_id, version) = insert_local_file(
        &store,
        &data_dir,
        media.id,
        &mkv,
        UnitKey::WHOLE,
        &tmp.path().join("dl/Movie.mkv"),
    );
    let lookup = store
        .resolve_strm_transition_target(lib_id, None, "Movie.mkv")
        .unwrap();
    let scope = WriteScope {
        library_id: lib_id,
        config_revision: lookup.config_revision,
    };

    let stale = FileVersion {
        revision: version.revision + 9,
        source_version: version.source_version.clone(),
    };
    assert!(matches!(
        store.transition_file_to_strm(&scope, file_id, &stale, &strm, &strm_obs("s1"), None, 1000),
        Err(StoreError::Protected(_))
    ));

    let other_media = make_media(&store, MediaKind::Movie, "Other");
    let _other = insert_local_file(
        &store,
        &data_dir,
        other_media.id,
        &strm,
        UnitKey::WHOLE,
        &tmp.path().join("dl/Other.mkv"),
    );
    assert!(matches!(
        store.transition_file_to_strm(
            &scope,
            file_id,
            &version,
            &strm,
            &strm_obs("s2"),
            None,
            1000
        ),
        Err(StoreError::Protected(_))
    ));

    let conn = Connection::open(data_dir.join("library.db")).unwrap();
    conn.execute(
        "INSERT INTO library_removals(operation_id, library_id, state, config_revision, created_at_ms, updated_at_ms) VALUES ('op-1', ?1, 'frozen', 1, 0, 0)",
        params![lib_id.to_string()],
    )
    .unwrap();
    assert!(matches!(
        store.transition_file_to_strm(
            &scope,
            file_id,
            &version,
            &root.join("Movie2.strm"),
            &strm_obs("s3"),
            None,
            1000
        ),
        Err(StoreError::Protected(_))
    ));
}

#[test]
fn transition_file_to_strm_enqueues_wait_for_playback_deletion_when_local_session_active() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let store = Store::open(&data_dir).unwrap();
    let root = tmp.path().join("movies");
    std::fs::create_dir_all(&root).unwrap();
    let lib = make_library(&store, MediaKind::Movie, "Movies", &[&root]);
    let lib_id: LibraryId = lib.id.parse().unwrap();
    let media = make_media(&store, MediaKind::Movie, "Playing");
    let mkv = root.join("Playing.mkv");
    let strm = root.join("Playing.strm");
    let (file_id, version) = insert_local_file(
        &store,
        &data_dir,
        media.id,
        &mkv,
        UnitKey::WHOLE,
        &tmp.path().join("dl/Playing.mkv"),
    );
    let lookup = store
        .resolve_strm_transition_target(lib_id, None, "Playing.mkv")
        .unwrap();

    let conn = Connection::open(data_dir.join("library.db")).unwrap();
    conn.execute(
        "INSERT INTO playback_sessions(user_id, device_id, media_id, season, episode, play_method, admin_ended, started_at, last_report_at, file_id, file_revision, source_version, library_id, config_revision, timeline_mode, play_session_id, generation)
         VALUES (?1, 'dev-1', ?2, -1, -1, 'local', 0, 100, 100, ?3, ?4, ?5, ?6, ?7, 'full_file', 'sess-1', 1)",
        params![UserId::new().to_string(), media.id.to_string(), file_id.to_string(), version.revision, version.source_version, lib_id.to_string(), lookup.config_revision],
    )
    .unwrap();
    assert!(store.has_active_local_playback_session(file_id).unwrap());

    let res = store
        .transition_file_to_strm(
            &WriteScope {
                library_id: lib_id,
                config_revision: lookup.config_revision,
            },
            file_id,
            &version,
            &strm,
            &strm_obs("play1"),
            Some(&DeferredLocalDeletion {
                path: mkv.clone(),
                size_bytes: 1000,
                device: 1,
                inode: 42,
                mtime_ns: 123,
                require_target: store::RequiredDeletionTarget {
                    path: strm.to_string_lossy().into_owned(),
                    size_bytes: 32,
                    device: 1,
                    inode: 99,
                    mtime_ns: 456,
                    expected_version: None,
                },
            }),
            2000,
        )
        .unwrap();
    assert!(res.deferred_local_deletion);

    let due = store.list_due_file_deletions(3000).unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].file_id, None);
    assert_eq!(
        due[0].wait_for_playback_file_id.as_deref(),
        Some(file_id.to_string().as_str())
    );
    assert_eq!(due[0].file_inode, Some(42));
}

#[test]
fn strm_transition_preserves_locked_and_auto_file_markers_and_chapter_tasks() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let store = Store::open(&data_dir).unwrap();
    let root = tmp.path().join("movies");
    std::fs::create_dir_all(&root).unwrap();
    let lib = make_library(&store, MediaKind::Movie, "Movies", &[&root]);
    let lib_id: LibraryId = lib.id.parse().unwrap();
    let media = make_media(&store, MediaKind::Movie, "Markers Movie");
    let mkv = root.join("Markers.mkv");
    let strm = root.join("Markers.strm");
    let (file_id, version) = insert_local_file(
        &store,
        &data_dir,
        media.id,
        &mkv,
        UnitKey::WHOLE,
        &tmp.path().join("dl/Markers.mkv"),
    );

    {
        let conn = Connection::open(data_dir.join("library.db")).unwrap();
        conn.execute(
            "INSERT INTO file_markers(file_id, file_revision, source_version, season, episode, intro_start_ms, intro_end_ms, outro_start_ms, outro_end_ms, source, locked, updated_at)
             VALUES (?1, ?2, ?3, -1, -1, 10000, 95000, 5000000, 5300000, 'manual', 1, 100)",
            params![file_id.to_string(), version.revision, version.source_version],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO chapter_frame_tasks(id, file_id, source_version, targets_json, targets_hash, generation, attempt, status, results_json, created_at_ms)
             VALUES ('ch-1', ?1, ?2, '[]', 'hash-1', 1, 1, 'completed', '[]', 100)",
            params![file_id.to_string(), version.source_version],
        )
        .unwrap();
    }

    let lookup = store
        .resolve_strm_transition_target(lib_id, None, "Markers.mkv")
        .unwrap();
    let obs = strm_obs("markers-v1");
    let res = store
        .transition_file_to_strm(
            &WriteScope {
                library_id: lib_id,
                config_revision: lookup.config_revision,
            },
            file_id,
            &version,
            &strm,
            &obs,
            None,
            2000,
        )
        .unwrap();

    let marker = store
        .get_file_marker(file_id, UnitKey::WHOLE)
        .unwrap()
        .expect("locked file marker must remain readable after STRM transition");
    assert_eq!(marker.version, res.version);
    assert_eq!(marker.intro_start_ms, Some(10_000));
    assert_eq!(marker.outro_end_ms, Some(5_300_000));
    assert!(marker.locked);

    let ch = store
        .current_chapter_frame_task(file_id)
        .unwrap()
        .expect("published chapter frame task must remain current after STRM transition");
    assert_eq!(ch.task.source_version, res.version.source_version);
}

#[test]
fn direct_play_and_live_session_survive_strm_transition_and_close_cleanly() {
    check_direct_play_stop(false);
}

#[test]
fn review_efae_stop_after_strm_without_duration() {
    check_direct_play_stop(true);
}

fn check_direct_play_stop(omit_duration: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let store = Store::open(&data_dir).unwrap();
    let root = tmp.path().join("movies");
    std::fs::create_dir_all(&root).unwrap();
    let lib = make_library(&store, MediaKind::Movie, "Movies", &[&root]);
    let lib_id: LibraryId = lib.id.parse().unwrap();
    let media = make_media(&store, MediaKind::Movie, "DirectPlay Movie");
    let mkv = root.join("DirectPlay.mkv");
    let strm = root.join("DirectPlay.strm");
    let (file_id, version) = insert_local_file(
        &store,
        &data_dir,
        media.id,
        &mkv,
        UnitKey::WHOLE,
        &tmp.path().join("dl/DirectPlay.mkv"),
    );

    let user_id = UserId::new();
    store
        .insert_user(&domain::User {
            id: user_id,
            login: format!("dp-{user_id}"),
            enabled: true,
            role: domain::UserRole::Member,
        })
        .unwrap();

    let session_id = store
        .issue_play_session(
            user_id,
            "infuse-atv",
            file_id,
            media.id,
            UnitKey::WHOLE,
            &version,
            1000,
        )
        .unwrap();

    let playing = store::playback::BoundPlaybackEvent {
        user_id,
        device_id: "infuse-atv".into(),
        session_id: session_id.clone(),
        generation: 1,
        event_sequence: Some(1),
        item: domain::TypedItemId::Work(media.id),
        source_id: domain::PhysicalSourceId {
            file_id,
            revision: version.revision,
        },
        source_version: version.source_version.clone(),
        position_ms: Some(120_000),
        duration_ms: Some(5_400_000),
        audio_track: None,
        subtitle_track: None,
        paused: false,
        playback_rate: 1.0,
        rate_bps: 0,
        client: Some("Infuse".into()),
        device_name: Some("Living Room".into()),
        client_version: None,
        play_method: Some("DirectPlay".into()),
        event_type: store::playback::PlaybackEventType::Playing,
    };
    assert_eq!(
        store.commit_playback_event(&playing, 1_000_000).unwrap(),
        store::playback::EventOutcome::Applied
    );
    assert!(
        store.has_active_local_playback_session(file_id).unwrap(),
        "DirectPlay session on local file must defer unlink"
    );

    let lookup = store
        .resolve_strm_transition_target(lib_id, None, "DirectPlay.mkv")
        .unwrap();
    let res = store
        .transition_file_to_strm(
            &WriteScope {
                library_id: lib_id,
                config_revision: lookup.config_revision,
            },
            file_id,
            &version,
            &strm,
            &strm_obs("dp-strm"),
            Some(&DeferredLocalDeletion {
                path: mkv.clone(),
                size_bytes: 19,
                device: 1,
                inode: 77,
                mtime_ns: 123,
                require_target: store::RequiredDeletionTarget {
                    path: strm.to_string_lossy().into_owned(),
                    size_bytes: 32,
                    device: 1,
                    inode: 88,
                    mtime_ns: 456,
                    expected_version: None,
                },
            }),
            1_005_000,
        )
        .unwrap();
    assert!(res.deferred_local_deletion);

    let stopped = store::playback::BoundPlaybackEvent {
        event_sequence: Some(2),
        position_ms: Some(if omit_duration { 5_200_000 } else { 300_000 }),
        duration_ms: if omit_duration {
            None
        } else {
            playing.duration_ms
        },
        paused: true,
        event_type: store::playback::PlaybackEventType::Stopped,
        ..playing
    };
    assert_eq!(
        store.commit_playback_event(&stopped, 1_010_000).unwrap(),
        store::playback::EventOutcome::Applied,
        "in-flight DirectPlay Stopped event must survive in-place STRM transition"
    );
    assert!(
        !store.has_active_local_playback_session(file_id).unwrap(),
        "session must be closed after Stopped event"
    );

    if omit_duration {
        let unit = store
            .unit_state(user_id, media.id, -1, -1)
            .unwrap()
            .unwrap();
        let logs = store
            .list_logs(10, None, None, None, 1010, Some(user_id))
            .unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(
            (
                unit.duration_ms,
                unit.played,
                unit.play_count,
                logs[0].completed
            ),
            (Some(5_400_000), true, 1, true)
        );
        return;
    }
    let conn = Connection::open(data_dir.join("library.db")).unwrap();
    let (res_rev, res_src, pos): (i64, String, i64) = conn
        .query_row(
            "SELECT resume_file_revision, resume_source_version, position_ms
             FROM playback_units WHERE user_id = ?1 AND media_id = ?2",
            params![user_id.to_string(), media.id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(res_rev, res.version.revision);
    assert_eq!(res_src, res.version.source_version);
    assert_eq!(pos, 300_000);
}

#[test]
fn review_efae_defer_unattempted_delivery_restores_attempt_budget() {
    use store::plugin_events::{
        ClaimDueDeliveriesInput, EmitOutboxEventInput, OutboxDb, SeedSubscriberDeliveriesInput,
    };
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join("data")).unwrap();
    store
        .emit_outbox_event(
            OutboxDb::App,
            &EmitOutboxEventInput {
                event_id: "evt-defer-1".into(),
                schema_version: 1,
                event_domain: "test".into(),
                event_kind: "download.after".into(),
                entity_type: "download".into(),
                entity_id: "dl-1".into(),
                entity_sequence: None,
                entity_revision: 1,
                cause_id: "cause-1".into(),
                subject: "system".into(),
                site_id: None,
                subscribe_id: None,
                library_id: None,
                handles_json: "[]".into(),
                payload_json: "{}".into(),
                occurred_at: 1_000,
                created_at: 1_000,
            },
        )
        .unwrap();
    store
        .seed_event_fanout(
            OutboxDb::App,
            &SeedSubscriberDeliveriesInput {
                event_id: "evt-defer-1".into(),
                plugin_ids: vec!["proc.demo".into()],
                next_attempt_at: 1_000,
                now_ms: 1_000,
            },
        )
        .unwrap();
    let claimed = store
        .claim_due_deliveries(
            OutboxDb::App,
            &ClaimDueDeliveriesInput {
                plugin_id: Some("proc.demo".into()),
                now_ms: 1_000,
                lease_duration_ms: 5_000,
                limit: Some(1),
            },
        )
        .unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].delivery.attempt_count, 1);
    let deferred = store
        .defer_unattempted_delivery(
            OutboxDb::App,
            "evt-defer-1",
            "proc.demo",
            &claimed[0].claim_nonce,
            2_000,
            1_000,
        )
        .unwrap();
    assert!(deferred);
    // Stale claim_nonce must not mutate again.
    let stale = store
        .defer_unattempted_delivery(
            OutboxDb::App,
            "evt-defer-1",
            "proc.demo",
            &claimed[0].claim_nonce,
            3_000,
            2_000,
        )
        .unwrap();
    assert!(!stale);
    let delivery = store
        .get_delivery_receipt(OutboxDb::App, "evt-defer-1", "proc.demo")
        .unwrap()
        .unwrap();
    assert_eq!(delivery.attempt_count, 0);
    assert_eq!(delivery.next_attempt_at, 2_000);
    assert_eq!(
        delivery.status,
        store::plugin_events::OutboxDeliveryStatus::Pending
    );
}
