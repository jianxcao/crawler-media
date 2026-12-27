//! Supplementary control tests for the f7e618b8 STRM transition review fixes.

use super::*;

fn file_id_tuple(m: &std::fs::Metadata) -> (u64, u64, i64) {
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
        (0, 0, 0)
    }
}

fn insert_movie_subscribe(
    store: &store::Store,
    library_id: LibraryId,
    media_id: MediaId,
    sub_id: &str,
    tracking_state: &str,
    mkv_path: &std::path::Path,
    score: i64,
) {
    let uid = UserId::new();
    store
        .insert_user(&domain::User {
            id: uid,
            login: format!("f7-{uid}"),
            enabled: true,
            role: domain::UserRole::Member,
        })
        .unwrap();
    let db = Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    db.execute(
        "INSERT INTO subscribes(id, user_id, media_id, library_id, coverage_kind, fetch_mode, filter_id, tracking_state, created_at, updated_at, jobs_sync_generation, lifecycle_epoch)
         VALUES (?1, ?2, ?3, ?4, 'movie', 'search', 'fc9851a3-a478-43cf-bb73-6b80072ab016', ?5, 100, 100, 'gen-f7', 1)",
        params![
            sub_id,
            uid.to_string(),
            media_id.to_string(),
            library_id.to_string(),
            tracking_state,
        ],
    )
    .unwrap();
    let path_str = mkv_path.to_string_lossy().into_owned();
    let path_key = store.recorded_path_key(&path_str);
    db.execute(
        "INSERT INTO subscribe_facts(subscribe_id, season, episode, score, path, path_key)
         VALUES (?1, -1, -1, ?2, ?3, ?4)",
        params![sub_id, score, path_str, path_key],
    )
    .unwrap();
}

#[tokio::test]
async fn review_f7_staged_replay_and_confirmed_guards() {
    let fix = PresenceFixture::new();
    let rel = "StagedGuard/Movie.mkv";
    let (lib, fid, old, _, sz) = seed_local_movie(&fix, rel, false);
    let store = fix.state.store();
    let lkp = store
        .resolve_strm_transition_target(lib, None, rel)
        .unwrap();
    let meta = std::fs::metadata(&old).unwrap();
    let (dev, ino, mtime) = file_id_tuple(&meta);
    let req = current_req(&fix, lib, rel, STRM_URL.into(), false, Some(sz));
    let mut wrong_ver = req.clone();
    wrong_ver.expected_version.source_version = "wrong-src".into();

    store
        .register_pending_strm_transition(&store::library_write::RegisterPendingStrmTransition {
            transition_id: "tx-f7-staged".into(),
            library_id: lib,
            config_revision: lkp.config_revision,
            file_id: fid,
            expected: lkp.file.version.clone(),
            old_size: sz,
            old_device: dev,
            old_inode: ino,
            old_mtime_ns: mtime,
            temp_path: old.with_extension("f7.tmp"),
            strm_path: old.with_extension("strm"),
            strm_size: 10,
            strm_device: dev,
            strm_inode: ino + 1,
            strm_mtime_ns: mtime,
            strm_source_version: "strm:f7".into(),
            strm_content_digest: None,
            delete_local: false,
            created_at_ms: 1000,
        })
        .unwrap();

    // Mismatched version is still Conflict; matching staged replay is Busy.
    assert!(matches!(
        replace_with_strm(&fix.state, wrong_ver).await,
        Err(ReplaceWithStrmError::Conflict(_))
    ));
    assert!(matches!(
        replace_with_strm(&fix.state, req.clone()).await,
        Err(ReplaceWithStrmError::Busy(_))
    ));

    // Confirm transition via recovery, then verify URL / version / offline / active playback guards.
    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
    assert!(store.list_pending_strm_transitions().unwrap().is_empty());
    let applied = replace_with_strm(&fix.state, req.clone()).await;
    assert!(
        matches!(applied, Ok(ReplaceWithStrmOutcome::Applied { file_id, .. }) if file_id == fid),
        "{applied:?}"
    );

    let mut diff_url = req.clone();
    diff_url.strm_url = "https://example.invalid/other.mp4".into();
    assert!(matches!(
        replace_with_strm(&fix.state, diff_url).await,
        Err(ReplaceWithStrmError::Conflict(_))
    ));
    let mut diff_ver = req.clone();
    diff_ver.expected_version.source_version = "other-src".into();
    assert!(matches!(
        replace_with_strm(&fix.state, diff_ver).await,
        Err(ReplaceWithStrmError::Conflict(_))
    ));

    // Active local playback session must still allow Duplicate replay without unlinking local file.
    let cov_cur = store.file_coverage_by_id(fid).unwrap().unwrap();
    let cfg_rev = store
        .resolve_strm_transition_target(lib, None, rel)
        .unwrap()
        .config_revision;
    let lib_db = Connection::open(store.data_dir().join("library.db")).unwrap();
    lib_db
        .execute(
            "INSERT INTO playback_sessions(user_id, device_id, media_id, season, episode, play_method, admin_ended, started_at, last_report_at, file_id, file_revision, source_version, library_id, config_revision, timeline_mode, play_session_id, generation)
             VALUES (?1, 'dev-f7', ?2, -1, -1, 'local', 0, 100, 100, ?3, ?4, ?5, ?6, ?7, 'full_file', 'sess-f7', 1)",
            params![
                UserId::new().to_string(),
                cov_cur.file.media_id.to_string(),
                fid.to_string(),
                cov_cur.file.version.revision,
                cov_cur.file.version.source_version,
                lib.to_string(),
                cfg_rev,
            ],
        )
        .unwrap();
    drop(lib_db);
    assert!(matches!(
        replace_with_strm(&fix.state, req.clone()).await,
        Ok(ReplaceWithStrmOutcome::Duplicate { file_id }) if file_id == fid
    ));
    assert!(
        old.exists(),
        "active local session must keep old local file"
    );

    // Offline (Missing) confirmed STRM replay returns Busy.
    let cov = store.file_coverage_by_id(fid).unwrap().unwrap();
    store
        .apply_ledger_presence(
            &[store::LedgerPresenceObservation {
                observed_source: None,
                path_key: cov.path_key.clone(),
                file: cov,
                missing_at: None,
                presence: domain::FilePresence::Missing,
            }],
            store::LedgerPresenceMode::Verify,
            2000,
        )
        .unwrap();
    assert!(matches!(
        replace_with_strm(&fix.state, req).await,
        Err(ReplaceWithStrmError::Busy(_))
    ));
}

#[tokio::test]
async fn review_f7_reversion_unknown_double_bump_and_reuse_guards() {
    // 1. Re-version -> Unknown -> second re-version -> restore -> repeated recover migrates path/path_key/score
    //    and revokes old pending_file_deletions.
    let fix = PresenceFixture::new();
    let (fid, mkv, target) = committed_for_review(&fix);
    let store = fix.state.store();
    let cov = store.file_coverage_by_id(fid).unwrap().unwrap();
    let sid = "11111111-42f8-4b43-8692-22fcd69621f2";
    insert_movie_subscribe(
        &store,
        cov.file.library_id,
        cov.file.media_id,
        sid,
        "active",
        &mkv,
        88,
    );
    let sub_db = Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    sub_db
        .execute_batch(
            "CREATE TRIGGER fail_fact BEFORE UPDATE ON subscribe_facts
             BEGIN SELECT RAISE(ABORT, 'busy'); END;",
        )
        .unwrap();
    assert!(api::strm_transition::recover_pending_strm_transitions(&fix.state).is_err());
    let del_before: i64 = Connection::open(store.data_dir().join("library.db"))
        .unwrap()
        .query_row("SELECT count(*) FROM pending_file_deletions", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(del_before, 1);

    // Re-version v1 -> v2, mark Unknown, drop trigger, run recover: deletion revoked, rewrite kept.
    let lkp = store
        .resolve_strm_transition_target(cov.file.library_id, None, "RecoverStaged/Movie.strm")
        .unwrap();
    let scope = store::library_write::WriteScope {
        library_id: cov.file.library_id,
        config_revision: lkp.config_revision,
    };
    std::fs::write(&target, b"https://example.invalid/v2").unwrap();
    let obs2 = library::observe_source(&target).unwrap();
    store
        .replace_file_source(&scope, fid, &cov.file.version, &obs2, 5000)
        .unwrap();
    let cov2 = store.file_coverage_by_id(fid).unwrap().unwrap();
    Connection::open(store.data_dir().join("library.db"))
        .unwrap()
        .execute(
            "UPDATE library_files SET presence_state = 'unknown' WHERE file_id = ?1",
            [fid.to_string()],
        )
        .unwrap();
    sub_db.execute_batch("DROP TRIGGER fail_fact").unwrap();
    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
    assert_eq!(store.list_pending_strm_fact_rewrites(10).unwrap().len(), 1);
    let del_after: i64 = Connection::open(store.data_dir().join("library.db"))
        .unwrap()
        .query_row("SELECT count(*) FROM pending_file_deletions", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(del_after, 0, "stale deletion permit must be revoked");

    // Second re-version v2 -> v3 while offline, then restore Present and recover twice.
    std::fs::write(&target, b"https://example.invalid/v3").unwrap();
    let obs3 = library::observe_source(&target).unwrap();
    store
        .replace_file_source(&scope, fid, &cov2.file.version, &obs3, 6000)
        .unwrap();
    assert!(
        store
            .clear_ledger_missing(&target.to_string_lossy())
            .unwrap()
    );
    for _ in 0..2 {
        api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
    }
    let (actual_path, actual_key, score): (String, String, i64) = sub_db
        .query_row(
            "SELECT path, path_key, score FROM subscribe_facts WHERE subscribe_id = ?1",
            [sid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    let expected_str = target.to_string_lossy().into_owned();
    assert_eq!(actual_path, expected_str);
    assert_eq!(actual_key, store.recorded_path_key(&expected_str));
    assert_eq!(score, 88);
    assert!(
        store
            .list_pending_strm_fact_rewrites(10)
            .unwrap()
            .is_empty()
    );

    // 2. Reused old_path by a new file must NOT migrate that new file's facts to .strm.
    let fix2 = PresenceFixture::new();
    let (fid2, mkv2, target2) = committed_for_review(&fix2);
    let s2 = fix2.state.store();
    s2.confirm_committed_strm_transition("tx-staged-ctrl", false, false)
        .unwrap();
    let cov_a = s2.file_coverage_by_id(fid2).unwrap().unwrap();
    let sid2 = "22222222-42f8-4b43-8692-22fcd69621f2";
    insert_movie_subscribe(
        &s2,
        cov_a.file.library_id,
        cov_a.file.media_id,
        sid2,
        "active",
        &mkv2,
        91,
    );
    store::test_support::publish_fixture_file(
        &s2,
        &store::test_support::FixtureFile {
            file_id: Some(LedgerId::new()),
            media_id: cov_a.file.media_id,
            path: mkv2.to_string_lossy().into_owned(),
            season: None,
            episode: None,
            resolution: Some("4K".into()),
            codec: Some("hevc".into()),
            hdr: None,
            quality_source: domain::QualitySource::Probe,
            confidence: domain::Confidence::High,
            filter_score: Some(91),
            source_path: None,
            transfer_mode: Some("copy".into()),
        },
    )
    .unwrap();
    let old_owner_check = s2.file_coverage_by_path(&mkv2.to_string_lossy()).unwrap();
    assert!(
        old_owner_check
            .as_ref()
            .is_some_and(|c| c.file.file_id != fid2),
        "expected reused old_path owner != fid2, got {old_owner_check:?}"
    );
    api::strm_transition::drain_strm_fact_rewrites(&fix2.state).unwrap();
    let path_after: String = Connection::open(s2.data_dir().join("subscribe.db"))
        .unwrap()
        .query_row(
            "SELECT path FROM subscribe_facts WHERE subscribe_id = ?1",
            [sid2],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        path_after,
        mkv2.to_string_lossy(),
        "reused old_path must not be migrated"
    );
    assert!(target2.exists());

    // 3. Deleted target with active subscribe invalidates stale old_path fact before completing.
    let fix3 = PresenceFixture::new();
    let (fid3, mkv3, target3) = committed_for_review(&fix3);
    let s3 = fix3.state.store();
    s3.confirm_committed_strm_transition("tx-staged-ctrl", false, false)
        .unwrap();
    let cov3 = s3.file_coverage_by_id(fid3).unwrap().unwrap();
    let sid3 = "33333333-42f8-4b43-8692-22fcd69621f2";
    insert_movie_subscribe(
        &s3,
        cov3.file.library_id,
        cov3.file.media_id,
        sid3,
        "active",
        &mkv3,
        77,
    );
    s3.delete_ledger_path(&target3.to_string_lossy()).unwrap();
    api::strm_transition::drain_strm_fact_rewrites(&fix3.state).unwrap();
    let stale_cnt: i64 = Connection::open(s3.data_dir().join("subscribe.db"))
        .unwrap()
        .query_row(
            "SELECT count(*) FROM subscribe_facts WHERE subscribe_id = ?1",
            [sid3],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stale_cnt, 0, "stale old_path fact must be invalidated");
    assert!(s3.list_pending_strm_fact_rewrites(10).unwrap().is_empty());
}

fn seed_blocked_rewrites(db: &Connection, media_id: MediaId, count: i64) {
    for i in 0..count {
        db.execute(
            "INSERT INTO pending_strm_fact_rewrites(transition_id, media_id, file_id,
              target_revision, target_source_version, old_path, strm_path, created_at_ms)
             VALUES (?1, ?2, ?3, 1, 'old', ?4, ?5, ?6)",
            params![
                format!("blk-{i:03}"),
                media_id.to_string(),
                uuid::Uuid::new_v4().to_string(),
                format!("/old/{i}.mkv"),
                format!("/new/{i}.strm"),
                i,
            ],
        )
        .unwrap();
    }
    db.execute_batch(
        "CREATE TRIGGER block_f7_old BEFORE DELETE ON pending_strm_fact_rewrites
         WHEN OLD.transition_id LIKE 'blk-%'
         BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
    )
    .unwrap();
}

#[test]
fn review_f7_page_boundaries_and_concurrent_drain() {
    // 1. 63 failing + 1 healthy => healthy drains on call 1 (total page == 64, not deferred).
    let fix63 = PresenceFixture::new();
    let (fid63, _, _) = committed_for_review(&fix63);
    let s63 = fix63.state.store();
    s63.confirm_committed_strm_transition("tx-staged-ctrl", false, false)
        .unwrap();
    let mid63 = s63
        .file_coverage_by_id(fid63)
        .unwrap()
        .unwrap()
        .file
        .media_id;
    let db63 = Connection::open(s63.data_dir().join("library.db")).unwrap();
    seed_blocked_rewrites(&db63, mid63, 63);
    assert!(api::strm_transition::drain_strm_fact_rewrites(&fix63.state).is_err());
    let rem63 = s63.list_pending_strm_fact_rewrites(100).unwrap();
    assert_eq!(rem63.len(), 63);
    assert!(rem63.iter().all(|r| r.next_retry_at_ms == 0));

    // 2. 64 failing + 0 healthy => exact single page, not deferred.
    let fix64 = PresenceFixture::new();
    let (fid64, _, _) = committed_for_review(&fix64);
    let s64 = fix64.state.store();
    let mid64 = s64
        .file_coverage_by_id(fid64)
        .unwrap()
        .unwrap()
        .file
        .media_id;
    let db64 = Connection::open(s64.data_dir().join("library.db")).unwrap();
    seed_blocked_rewrites(&db64, mid64, 64);
    assert!(api::strm_transition::drain_strm_fact_rewrites(&fix64.state).is_err());
    assert!(
        s64.list_pending_strm_fact_rewrites(100)
            .unwrap()
            .iter()
            .all(|r| r.next_retry_at_ms == 0)
    );

    // 3. 65 failing + 1 healthy => overflow defers page 1; healthy drains; after clearing trigger & expiring, all drain.
    let fix65 = PresenceFixture::new();
    let (fid65, _, _) = committed_for_review(&fix65);
    let s65 = fix65.state.store();
    s65.confirm_committed_strm_transition("tx-staged-ctrl", false, false)
        .unwrap();
    let mid65 = s65
        .file_coverage_by_id(fid65)
        .unwrap()
        .unwrap()
        .file
        .media_id;
    let db65 = Connection::open(s65.data_dir().join("library.db")).unwrap();
    seed_blocked_rewrites(&db65, mid65, 65);
    assert!(api::strm_transition::drain_strm_fact_rewrites(&fix65.state).is_err());
    let _ = api::strm_transition::drain_strm_fact_rewrites(&fix65.state);
    assert!(
        !s65.list_pending_strm_fact_rewrites(100)
            .unwrap()
            .iter()
            .any(|r| r.file_id == fid65)
    );
    db65.execute_batch("DROP TRIGGER block_f7_old").unwrap();
    db65.execute(
        "UPDATE pending_strm_fact_rewrites SET next_retry_at_ms = 0",
        [],
    )
    .unwrap();
    assert_eq!(
        api::strm_transition::drain_strm_fact_rewrites(&fix65.state).unwrap(),
        64
    );
    assert_eq!(
        api::strm_transition::drain_strm_fact_rewrites(&fix65.state).unwrap(),
        1
    );
    assert!(s65.list_pending_strm_fact_rewrites(100).unwrap().is_empty());

    // 4. Concurrent double drain counts a single completed rewrite exactly once.
    let fixc = PresenceFixture::new();
    let _ = committed_for_review(&fixc);
    fixc.state
        .store()
        .confirm_committed_strm_transition("tx-staged-ctrl", false, false)
        .unwrap();
    let st1 = fixc.state.clone();
    let st2 = fixc.state.clone();
    let h1 =
        std::thread::spawn(move || api::strm_transition::drain_strm_fact_rewrites(&st1).unwrap());
    let h2 =
        std::thread::spawn(move || api::strm_transition::drain_strm_fact_rewrites(&st2).unwrap());
    assert_eq!(h1.join().unwrap() + h2.join().unwrap(), 1);
}

#[test]
fn review_f7_detached_rollback_reimport_and_library_removal() {
    // 1. Trigger aborting pending_strm_transitions delete rolls back library_files delete atomically.
    let fix = PresenceFixture::new();
    let (fid, _, target) = committed_for_review(&fix);
    let store = fix.state.store();
    let db = Connection::open(store.data_dir().join("library.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER abort_tx_del BEFORE DELETE ON pending_strm_transitions
         BEGIN SELECT RAISE(ABORT, 'tx delete blocked'); END;",
    )
    .unwrap();
    assert!(store.delete_ledger_path(&target.to_string_lossy()).is_err());
    assert!(store.file_coverage_by_id(fid).unwrap().is_some());
    assert_eq!(store.list_pending_strm_transitions().unwrap().len(), 1);
    db.execute_batch("DROP TRIGGER abort_tx_del").unwrap();

    // 2. Delete + re-import a new file at same path + recover leaves new file untouched.
    store.delete_ledger_path(&target.to_string_lossy()).unwrap();
    let cov_new_id = LedgerId::new();
    let media_new = Media {
        id: MediaId::new(),
        kind: MediaKind::Movie,
        title: "Reimported".into(),
        year: Some(2025),
        original_title: None,
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
        aliases: Vec::new(),
    };
    store.insert_media(&media_new).unwrap();
    store::test_support::publish_fixture_file(
        &store,
        &store::test_support::FixtureFile {
            file_id: Some(cov_new_id),
            media_id: media_new.id,
            path: target.to_string_lossy().into_owned(),
            season: None,
            episode: None,
            resolution: None,
            codec: None,
            hdr: None,
            quality_source: domain::QualitySource::Probe,
            confidence: domain::Confidence::High,
            filter_score: None,
            source_path: None,
            transfer_mode: Some("copy".into()),
        },
    )
    .unwrap();
    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
    assert!(store.list_pending_strm_transitions().unwrap().is_empty());
    assert!(store.file_coverage_by_id(cov_new_id).unwrap().is_some());
    assert!(target.exists());

    // 3. Whole-library removal clears committed pending transitions.
    let fix2 = PresenceFixture::new();
    let _ = committed_for_review(&fix2);
    let s2 = fix2.state.store();
    let op = s2.begin_library_removal(&fix2.library_id).unwrap();
    s2.set_removal_state(&op.operation_id, "cleaning", None)
        .unwrap();
    s2.clean_library_removal(&op.operation_id).unwrap();
    assert!(
        s2.list_pending_strm_transitions().unwrap().is_empty(),
        "whole-library removal must leave no committed pending transitions"
    );
}
