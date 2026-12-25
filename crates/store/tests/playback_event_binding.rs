//! Session-bound playback events: an event may only write the target and physical source
//! that were *issued* to its session, and only while that source generation still holds.
//!
//! These are the review-focus regressions: one physical file serving E01 and E02 must keep
//! the two units independent, a late event for the other episode must not close or move the
//! active session, a replaced source must not accept writes from the old session, and a
//! repeated `Stop` must be a no-op rather than a second close.

#[path = "playback_event_support/mod.rs"]
mod playback_event_support;
use playback_event_support::*;

#[test]
fn playback_event_transaction_is_reported_by_store_diagnostics() {
    let (_tmp, f) = seed();
    let item = episode(&f, 1);
    let session = issue(&f, &item, &f.file);
    let bound = event(
        &f,
        item,
        (&session.0, session.1),
        &f.file,
        5_000,
        PlaybackEventType::Progress,
    );
    let (outcome, stats) = f.store.with_stats(store::stats::StatsScope::Library, || {
        f.store.commit_playback_event(&bound, 3_000).unwrap()
    });
    assert_eq!(outcome, EventOutcome::Applied);
    assert_eq!(stats.covered_owned_write_tx_count, 1);
    let json = serde_json::to_value(stats).unwrap();
    assert!(
        json["covered_owned_write_tx_max_ns"]
            .as_u64()
            .is_some_and(|n| n > 0)
    );
    let mut stale = bound.clone();
    stale.source_version = "stale".into();
    let (outcome, stats) = f.store.with_stats(store::stats::StatsScope::Library, || {
        f.store.commit_playback_event(&stale, 3_100).unwrap()
    });
    assert_eq!(outcome, EventOutcome::IgnoredStale);
    assert_eq!(stats.covered_owned_write_tx_count, 1);
    let nested = f
        .store
        .library_write(|db| db.commit_playback_event(&bound, 3_200));
    assert!(matches!(nested, Err(store::StoreError::Invalid(_))));
}

#[test]
fn merged_e02_heartbeat_updates_only_e02() {
    let (_tmp, f) = seed();
    let user: UserId = USER.parse().unwrap();

    // Watch E01 to completion first, then play E02 in its own session.
    let e01 = episode(&f, 1);
    let s01 = issue(&f, &e01, &f.file);
    let out = f
        .store
        .commit_playback_event(
            &event(
                &f,
                e01.clone(),
                (&s01.0, s01.1),
                &f.file,
                2_300_000,
                PlaybackEventType::Stopped,
            ),
            2_000,
        )
        .unwrap();
    assert_eq!(out, EventOutcome::Applied);
    let e01_before = f.store.resolve_playback(user, &e01, None, None).unwrap();

    let e02 = episode(&f, 2);
    let s02 = issue(&f, &e02, &f.file);
    let out = f
        .store
        .commit_playback_event(
            &event(
                &f,
                e02.clone(),
                (&s02.0, s02.1),
                &f.file,
                5_000,
                PlaybackEventType::Progress,
            ),
            3_000,
        )
        .unwrap();
    assert_eq!(out, EventOutcome::Applied);

    let e02_after = f.store.resolve_playback(user, &e02, None, None).unwrap();
    assert_eq!(e02_after.start_ms, 5_000, "the E02 heartbeat moves E02");
    assert_eq!(
        e02_after.status,
        ResumeStatus::Compatible,
        "the E02 binding matches its source"
    );
    let e01_after = f.store.resolve_playback(user, &e01, None, None).unwrap();
    assert_eq!(
        e01_after, e01_before,
        "the shared physical file must not leak E02 progress into E01"
    );
    assert_eq!(
        e01_after.status,
        ResumeStatus::AlreadyPlayed,
        "E01 stays finished: the E02 heartbeat must not un-finish it"
    );
}

#[test]
fn late_other_episode_does_not_close_active_session() {
    let (_tmp, f) = seed();
    let user: UserId = USER.parse().unwrap();

    let e01 = episode(&f, 1);
    let s01 = issue_on(&f, "device_tv", &e01, &f.file);
    let e02 = episode(&f, 2);
    let s02 = issue_on(&f, "device_web", &e02, &f.file);

    // E02 is being watched.
    f.store
        .commit_playback_event(
            &event(
                &f,
                e02.clone(),
                (&s02.0, s02.1),
                &f.file,
                5_000,
                PlaybackEventType::Progress,
            ),
            3_000,
        )
        .unwrap();
    let e02_before = f.store.resolve_playback(user, &e02, None, None).unwrap();
    // Snapshots for the "nothing moves" assertions are taken *before* the refused event: a
    // snapshot read after it would compare a state with itself and could never fail.
    let unit_before = f.store.unit_state(user, f.media_id, 1, 2).unwrap();
    assert_eq!(
        unit_before
            .as_ref()
            .map(|u| (u.position_ms, u.played, u.favorite, u.play_count)),
        Some((5_000, false, false, 0)),
        "positive control: the E02 heartbeat wrote exactly this unit fact"
    );

    let e01_before = f.store.resolve_playback(user, &e01, None, None).unwrap();
    assert_eq!(
        e01_before.status,
        ResumeStatus::NoProgress,
        "E01 was never played"
    );

    // A late E01 Stop arrives carrying E01's target but E02's session: refused, nothing moves.
    let stale = f
        .store
        .commit_playback_event(
            &event(
                &f,
                e01.clone(),
                (&s02.0, s02.1),
                &f.file,
                2_300_000,
                PlaybackEventType::Stopped,
            ),
            4_000,
        )
        .unwrap();
    assert_eq!(
        stale,
        EventOutcome::IgnoredStale,
        "a late event for another episode is stale"
    );

    let e02_after = f.store.resolve_playback(user, &e02, None, None).unwrap();
    assert_eq!(
        e02_after, e02_before,
        "the late E01 event must not move any field of E02's resume record"
    );
    let unit_after = f.store.unit_state(user, f.media_id, 1, 2).unwrap();
    assert_eq!(
        unit_after, unit_before,
        "the late E01 event must not write any playback_units fact (position/played/play_count/...)"
    );
    let e01_after = f.store.resolve_playback(user, &e01, None, None).unwrap();
    assert_eq!(
        e01_after, e01_before,
        "the late E01 event must not write any field of E01's resume record"
    );

    // E02's own session is still active: its next heartbeat still applies.
    let nex = f
        .store
        .commit_playback_event(
            &event(
                &f,
                e02.clone(),
                (&s02.0, s02.1),
                &f.file,
                9_000,
                PlaybackEventType::Progress,
            ),
            5_000,
        )
        .unwrap();
    assert_eq!(
        nex,
        EventOutcome::Applied,
        "the active session was never closed"
    );

    // E01's own session still works for E01.
    let e01_ok = f
        .store
        .commit_playback_event(
            &event_on(
                &f,
                "device_tv",
                e01.clone(),
                (&s01.0, s01.1),
                &f.file,
                7_000,
                PlaybackEventType::Progress,
            ),
            6_000,
        )
        .unwrap();
    assert_eq!(e01_ok, EventOutcome::Applied);
}

#[test]
fn issued_session_cannot_write_replacement_source() {
    let (tmp, f) = seed();
    let e02 = episode(&f, 2);
    let session = issue(&f, &e02, &f.file);
    f.store
        .commit_playback_event(
            &event(
                &f,
                e02.clone(),
                (&session.0, session.1),
                &f.file,
                5_000,
                PlaybackEventType::Progress,
            ),
            2_000,
        )
        .unwrap();

    // The file is replaced: revision 2, new source version.
    let mut replacement = f.file.clone();
    replacement.file_id = "00000000-0000-0000-0000-000000000012".parse().unwrap();
    replacement.path = "Merged Show/S01E02.replacement.mkv".into();
    replacement.version = FileVersion {
        revision: 2,
        source_version: "v2".into(),
    };
    replacement.source_digest = Some("hash2".into());
    let scope = WriteScope {
        library_id: f.library_id.parse().unwrap(),
        config_revision: 0,
    };
    f.store
        .publish_files(
            &scope,
            &[StorePublication {
                file: &replacement,
                units: &[UnitKey::new(1, 2)],
                expected_version: None,
                nfo_observation: None,
                probe_required: false,
            }],
            3_000,
        )
        .unwrap();

    // The old session may not write the new source, and may not write its old file either
    // once the revision moved on.
    let stale = f
        .store
        .commit_playback_event(
            &event(
                &f,
                e02.clone(),
                (&session.0, session.1),
                &replacement,
                900_000,
                PlaybackEventType::Progress,
            ),
            4_000,
        )
        .unwrap();
    assert_eq!(
        stale,
        EventOutcome::IgnoredStale,
        "issued session cannot write the replacement"
    );

    let mut stale_old = event(
        &f,
        e02.clone(),
        (&session.0, session.1),
        &f.file,
        900_000,
        PlaybackEventType::Progress,
    );
    stale_old.source_id.revision = 1;
    stale_old.source_version = "v1".into();
    let still_ok = f.store.commit_playback_event(&stale_old, 4_100).unwrap();
    assert_eq!(
        still_ok,
        EventOutcome::Applied,
        "the issued (still published) generation keeps its own writes"
    );

    // And progress stays on the original source's timeline, not the replacement's.
    let user: UserId = USER.parse().unwrap();
    let resume = f.store.resolve_playback(user, &e02, None, None).unwrap();
    assert_eq!(resume.start_ms, 900_000);
    assert_eq!(
        resume.status,
        ResumeStatus::Compatible,
        "the bound source is the issued one"
    );
    assert_eq!(
        resume.target.file.file_id, f.file.file_id,
        "no implicit switch to the replacement source"
    );
    drop(tmp);
}

#[test]
fn repeated_stop_is_a_single_close() {
    let (_tmp, f) = seed();
    let user: UserId = USER.parse().unwrap();
    let e02 = episode(&f, 2);
    let session = issue(&f, &e02, &f.file);

    let first = f
        .store
        .commit_playback_event(
            &event(
                &f,
                e02.clone(),
                (&session.0, session.1),
                &f.file,
                2_300_000,
                PlaybackEventType::Stopped,
            ),
            2_000,
        )
        .unwrap();
    assert_eq!(first, EventOutcome::Applied);
    // Positive control for every "the ignored events changed nothing" assertion below: the one
    // Stop must have written this exact state, or the comparison would pass on an empty row.
    let unit_after_first = f.store.unit_state(user, f.media_id, 1, 2).unwrap();
    assert_eq!(
        unit_after_first
            .as_ref()
            .map(|u| (u.position_ms, u.played, u.play_count)),
        Some((2_300_000, true, 1)),
        "the single Stop writes the position, the played flag and one play"
    );
    let resume_after_first = f.store.resolve_playback(user, &e02, None, None).unwrap();

    let second = f
        .store
        .commit_playback_event(
            &event(
                &f,
                e02.clone(),
                (&session.0, session.1),
                &f.file,
                2_300_000,
                PlaybackEventType::Stopped,
            ),
            3_000,
        )
        .unwrap();
    assert_eq!(
        second,
        EventOutcome::IgnoredStale,
        "a repeated Stop writes nothing"
    );

    let beyond = f
        .store
        .commit_playback_event(
            &event(
                &f,
                e02.clone(),
                (&session.0, session.1),
                &f.file,
                10_000,
                PlaybackEventType::Progress,
            ),
            4_000,
        )
        .unwrap();
    assert_eq!(
        beyond,
        EventOutcome::IgnoredStale,
        "a closed session cannot be revived"
    );

    let unit_after_ignored = f.store.unit_state(user, f.media_id, 1, 2).unwrap();
    assert_eq!(
        unit_after_ignored, unit_after_first,
        "a repeated Stop and a post-close Progress must not write any unit fact"
    );
    let played = f.store.resolve_playback(user, &e02, None, None).unwrap();
    assert_eq!(
        played.status,
        ResumeStatus::AlreadyPlayed,
        "positive control: the single Stop really completed the unit"
    );
    assert_eq!(
        played, resume_after_first,
        "the readable resume record is the one the single Stop produced"
    );
    assert_eq!(
        unit_position(&f, 2),
        Some(0),
        "an already-played unit restarts at 0"
    );
}

#[test]
fn admin_ended_session_is_archived_without_writing_unit_facts() {
    let (_tmp, f) = seed();
    let user: UserId = USER.parse().unwrap();
    let e02 = episode(&f, 2);
    let session = issue(&f, &e02, &f.file);
    let first = f
        .store
        .commit_playback_event(
            &event(
                &f,
                e02.clone(),
                (&session.0, session.1),
                &f.file,
                5_000,
                PlaybackEventType::Progress,
            ),
            2_000,
        )
        .unwrap();
    assert_eq!(first, EventOutcome::Applied);
    assert_eq!(
        unit_position(&f, 2),
        Some(5_000),
        "the session is live and moving"
    );

    // The admin ends this device's playback while the session is still live.
    let mut live = f.store.get_session(user, "device_web").unwrap().unwrap();
    live.admin_ended = true;
    live.last_report_at = 2_500;
    f.store.upsert_session(&live).unwrap();

    // A late heartbeat for the ended session archives the live row instead of moving the
    // watch position: the store owns the admin-ended guard, the API no longer pre-empts it.
    let logs_before = f
        .store
        .list_logs(10, None, None, None, 10_000, Some(user))
        .unwrap()
        .len();
    let ended = f
        .store
        .commit_playback_event(
            &event(
                &f,
                e02.clone(),
                (&session.0, session.1),
                &f.file,
                9_000,
                PlaybackEventType::Progress,
            ),
            3_000,
        )
        .unwrap();
    // 类不变式判别:返回 `Applied` 就必须真的有写入(`IgnoredStale` ⟺ 零写入)。
    // 这里「有写入」= 归档 live 行 + 落一条 play log,两者都在下面被断言。
    assert_eq!(
        ended,
        EventOutcome::Applied,
        "ending the session is a write, so the event is not stale"
    );
    assert!(
        f.store.get_session(user, "device_web").unwrap().is_none(),
        "the admin-ended live row is archived"
    );
    let archived = f
        .store
        .play_session_binding(user, "device_web", &session.0)
        .unwrap()
        .unwrap();
    assert_eq!(
        archived.state,
        PlaySessionIdState::Closed,
        "archiving closes the id row"
    );
    assert_eq!(
        f.store
            .list_logs(10, None, None, None, 10_000, Some(user))
            .unwrap()
            .len(),
        logs_before + 1,
        "the archive of an admin-ended session writes exactly one play log"
    );
    assert_eq!(
        unit_position(&f, 2),
        Some(5_000),
        "an admin-ended heartbeat must not write the position it reports"
    );

    // The close archived `admin_ended`, so the session cannot be revived by a later event.
    let again = f
        .store
        .commit_playback_event(
            &event(
                &f,
                e02.clone(),
                (&session.0, session.1),
                &f.file,
                11_000,
                PlaybackEventType::Progress,
            ),
            3_500,
        )
        .unwrap();
    assert_eq!(
        again,
        EventOutcome::IgnoredStale,
        "the closed session stays closed"
    );
    assert_eq!(unit_position(&f, 2), Some(5_000));
}

#[test]
fn refused_activation_of_a_superseded_pending_session_writes_nothing() {
    let (tmp, f) = seed();
    let user: UserId = USER.parse().unwrap();
    let device = "device_web";
    let e01 = episode(&f, 1);

    let older = issue_on(&f, device, &e01, &f.file);
    let newer = issue_on(&f, device, &e01, &f.file);
    assert!(
        newer.1 > older.1,
        "generations are strictly increasing per device"
    );
    assert!(
        f.store
            .activate_play_session(user, device, &newer.0)
            .unwrap()
    );
    let newer_row = f
        .store
        .play_session_binding(user, device, &newer.0)
        .unwrap()
        .unwrap();
    assert_eq!(
        newer_row.state,
        PlaySessionIdState::Active,
        "activation really activates the row"
    );

    // 夹具:把已被取代的行放回 `pending`。
    // 该前置状态在本仓全部写入路径上不可达:`issue_play_session` 的 generation 恒为
    // `MAX(generation)+1`,任何一次成功激活都会把 generation 更小的 `pending` 行置为
    // `closed`,且没有第二条 INSERT、也没有把行退回 `pending` 的语句。这里直接构造它,
    // 只为钉住「激活被拒绝 ⇒ 零写入」这一不变式;断言只读公开接口 `play_session_binding`。
    let raw = rusqlite::Connection::open(tmp.path().join("library.db")).unwrap();
    let reverted = raw
        .execute(
            "UPDATE playback_session_ids SET state = 'pending' WHERE play_session_id = ?1",
            rusqlite::params![older.0],
        )
        .unwrap();
    assert_eq!(
        reverted, 1,
        "the fixture reverts exactly the superseded row"
    );
    drop(raw);
    let older_before = f
        .store
        .play_session_binding(user, device, &older.0)
        .unwrap();
    let newer_before = f
        .store
        .play_session_binding(user, device, &newer.0)
        .unwrap();

    assert!(
        !f.store
            .activate_play_session(user, device, &older.0)
            .unwrap(),
        "a superseded pending session is refused"
    );
    let binding = f
        .store
        .play_session_binding(user, device, &older.0)
        .unwrap()
        .expect("the refused row must still exist");
    assert_eq!(
        binding.state,
        PlaySessionIdState::Pending,
        "a refused activation must not close the row it refuses"
    );
    assert_eq!(
        (
            f.store
                .play_session_binding(user, device, &older.0)
                .unwrap(),
            f.store
                .play_session_binding(user, device, &newer.0)
                .unwrap()
        ),
        (older_before, newer_before),
        "a refused activation writes nothing on either row"
    );
}

mod actor_barrier {
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    use domain::{
        Confidence, FilePresence, FilePublication, FileVersion, LibraryFile, Media, MediaId,
        MediaKind, PhysicalSourceId, QualitySource, TypedItemId, UnitKey, User, UserId, UserRole,
    };
    use store::library_write::{FilePublication as StorePublication, WriteScope};
    use store::playback::session_ids::PlaybackRenewalError;
    use store::playback::{BoundPlaybackEvent, EventOutcome, PlaybackEventType, PlaybackMutation};
    use store::{Db, Store, StoreError};

    use super::seed;

    struct SignalOnDrop(Option<mpsc::SyncSender<()>>);

    impl Drop for SignalOnDrop {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.try_send(());
            }
        }
    }

    fn seed_active_member(store: &Store, library_id: &str, login: &str) -> UserId {
        let user = UserId::new();
        store
            .insert_user(&User {
                id: user,
                login: login.into(),
                enabled: true,
                role: UserRole::Member,
            })
            .unwrap();
        store
            .update_library(library_id, None, None, Some(("selected", true, &[user])))
            .unwrap();
        user
    }

    fn issue_and_prime_progress(
        store: &Store,
        user_id: UserId,
        device: &str,
        media_id: MediaId,
        file: &LibraryFile,
    ) -> (String, i64) {
        let sid = store
            .issue_play_session(
                user_id,
                device,
                file.file_id,
                media_id,
                UnitKey::new(1, 1),
                &file.version,
                1_000,
            )
            .unwrap();
        let generation = store
            .play_session_binding(user_id, device, &sid)
            .unwrap()
            .unwrap()
            .generation;
        let ev = make_event(
            user_id,
            device,
            &sid,
            generation,
            1,
            media_id,
            file,
            5_000,
            PlaybackEventType::Progress,
        );
        assert_eq!(
            store.commit_playback_event(&ev, 2_000).unwrap(),
            EventOutcome::Applied
        );
        (sid, generation)
    }

    #[allow(clippy::too_many_arguments)]
    fn make_event(
        user_id: UserId,
        device_id: &str,
        session_id: &str,
        generation: i64,
        seq: i64,
        media: MediaId,
        file: &LibraryFile,
        pos: i64,
        event_type: PlaybackEventType,
    ) -> BoundPlaybackEvent {
        BoundPlaybackEvent {
            user_id,
            device_id: device_id.into(),
            session_id: session_id.into(),
            generation,
            event_sequence: Some(seq),
            item: TypedItemId::Unit {
                media,
                key: UnitKey::new(1, 1),
            },
            source_id: PhysicalSourceId {
                file_id: file.file_id,
                revision: file.version.revision,
            },
            source_version: file.version.source_version.clone(),
            position_ms: Some(pos),
            duration_ms: Some(2_400_000),
            audio_track: None,
            subtitle_track: None,
            paused: false,
            playback_rate: 1.0,
            rate_bps: 0,
            client: Some("Web".into()),
            device_name: None,
            client_version: None,
            play_method: None,
            event_type,
        }
    }

    struct RaceSession<'a> {
        user: UserId,
        device: &'a str,
        sid: &'a str,
        generation: i64,
    }

    fn assert_before_writer_race_stale(
        store: Arc<Store>,
        media_id: MediaId,
        file: &LibraryFile,
        target: RaceSession<'_>,
        mutate_app: impl FnOnce(&Store),
    ) {
        let RaceSession {
            user,
            device,
            sid,
            generation,
        } = target;
        let unit_before = store.unit_state(user, media_id, 1, 1).unwrap();
        let logs_before = store
            .list_logs(20, None, None, None, 10_000, Some(user))
            .unwrap();
        let (pre_tx, pre_rx) = mpsc::sync_channel::<()>(1);
        let (go_tx, go_rx) = mpsc::sync_channel::<()>(1);
        let stop_event = make_event(
            user,
            device,
            sid,
            generation,
            2,
            media_id,
            file,
            2_300_000,
            PlaybackEventType::Stopped,
        );
        let outcome = std::thread::scope(|scope| {
            let store_ev = Arc::clone(&store);
            let go_guard = SignalOnDrop(Some(go_tx.clone()));
            let handle = scope.spawn(move || {
                let _pre_guard = SignalOnDrop(Some(pre_tx.clone()));
                store_ev
                    .commit_playback_event_observed(&stop_event, 3_000, || {
                        let _ = pre_tx.try_send(());
                        go_rx
                            .recv_timeout(Duration::from_secs(5))
                            .expect("race gate signal timed out");
                    })
                    .unwrap()
            });
            pre_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("worker did not reach before_writer hook");
            mutate_app(&store);
            let _ = go_tx.try_send(());
            drop(go_guard);
            handle.join().unwrap()
        });
        assert_eq!(outcome, EventOutcome::IgnoredStale);
        assert_eq!(store.unit_state(user, media_id, 1, 1).unwrap(), unit_before);
        assert_eq!(
            store
                .list_logs(20, None, None, None, 10_000, Some(user))
                .unwrap(),
            logs_before
        );
        assert_eq!(
            store
                .play_session_binding(user, device, sid)
                .unwrap()
                .unwrap()
                .last_event_sequence,
            Some(1)
        );
        assert_eq!(
            store
                .get_session(user, device)
                .unwrap()
                .unwrap()
                .position_ms,
            5_000
        );
    }

    #[test]
    fn before_writer_race_with_revoke_device_is_ignored_stale() {
        let (_tmp, f) = seed();
        let store = Arc::new(f.store);
        let member = seed_active_member(&store, &f.library_id, "race_revoked_dev");
        store.set_user_token(member, "tok-race").unwrap();
        store
            .bind_playback_credential(member, "dev_race", "tok-race")
            .unwrap();
        let (sid, generation) =
            issue_and_prime_progress(&store, member, "dev_race", f.media_id, &f.file);
        assert_before_writer_race_stale(
            store,
            f.media_id,
            &f.file,
            RaceSession {
                user: member,
                device: "dev_race",
                sid: &sid,
                generation,
            },
            |s| s.revoke_device(member, "dev_race").unwrap(),
        );
    }

    #[test]
    fn before_writer_race_with_disable_user_is_ignored_stale() {
        let (_tmp, f) = seed();
        let store = Arc::new(f.store);
        let member = seed_active_member(&store, &f.library_id, "race_disabled_user");
        let (sid, generation) =
            issue_and_prime_progress(&store, member, "dev_dis", f.media_id, &f.file);
        assert_before_writer_race_stale(
            store,
            f.media_id,
            &f.file,
            RaceSession {
                user: member,
                device: "dev_dis",
                sid: &sid,
                generation,
            },
            |s| {
                s.save_user(&User {
                    id: member,
                    login: "race_disabled_user".into(),
                    enabled: false,
                    role: UserRole::Member,
                })
                .unwrap();
            },
        );
    }

    #[test]
    fn before_writer_race_with_accept_user_removal_is_ignored_stale() {
        let (_tmp, f) = seed();
        let store = Arc::new(f.store);
        let member = seed_active_member(&store, &f.library_id, "race_removing_user");
        let (sid, generation) =
            issue_and_prime_progress(&store, member, "dev_rem", f.media_id, &f.file);
        assert_before_writer_race_stale(
            store,
            f.media_id,
            &f.file,
            RaceSession {
                user: member,
                device: "dev_rem",
                sid: &sid,
                generation,
            },
            |s| {
                s.app_write(|app| {
                    app.accept_user_removal(member, &format!("user_removal.{member}"), "{}")
                })
                .unwrap();
            },
        );
    }

    #[test]
    fn before_writer_race_with_role_promotion_on_hidden_admin_library_is_ignored_stale() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(tmp.path()).unwrap());
        let media_id = MediaId::new();
        store
            .insert_media(&Media {
                id: media_id,
                kind: MediaKind::Tv,
                title: "Hidden Admin Show".into(),
                year: Some(2024),
                original_title: None,
                tmdb_id: None,
                douban_id: None,
                tvdb_id: None,
                bangumi_id: None,
                anilist_id: None,
                aliases: vec![],
            })
            .unwrap();
        let lib = store
            .create_library(MediaKind::Tv, "HiddenTV", &["/htv"], "everyone", false, &[])
            .unwrap();
        let root_id = store
            .list_library_roots()
            .unwrap()
            .into_iter()
            .find(|r| r.library_id == lib.id)
            .unwrap()
            .id;
        let file = LibraryFile {
            file_id: "00000000-0000-0000-0000-000000000022".parse().unwrap(),
            library_id: lib.id.parse().unwrap(),
            root_id,
            media_id,
            kind: MediaKind::Tv,
            path: "Hidden Admin Show/S01E01.mkv".into(),
            version: FileVersion {
                revision: 1,
                source_version: "v1".into(),
            },
            presence: FilePresence::Present,
            publication: FilePublication::Published,
            size_bytes: Some(1_000_000),
            stat_known: true,
            created_ns: Some(100),
            modified_ns: Some(200),
            source_digest: Some("h2".into()),
            source_path: None,
            transfer_mode: None,
            resolution: Some("1080p".into()),
            codec: Some("hevc".into()),
            hdr: None,
            quality_source: QualitySource::Probe,
            confidence: Confidence::High,
            filter_score: None,
            release_quality: None,
            duration_ms: Some(2_400_000),
            tracks_version: store::library_write::probe::CURRENT_TRACKS_VERSION,
            poster_path: None,
            backdrop_path: None,
            still_path: None,
        };
        let scope = WriteScope {
            library_id: lib.id.parse().unwrap(),
            config_revision: 0,
        };
        store
            .publish_files(
                &scope,
                &[StorePublication {
                    file: &file,
                    units: &[UnitKey::new(1, 1)],
                    expected_version: None,
                    nfo_observation: None,
                    probe_required: false,
                }],
                1_000,
            )
            .unwrap();
        let member = UserId::new();
        store
            .insert_user(&User {
                id: member,
                login: "promoted".into(),
                enabled: true,
                role: UserRole::Member,
            })
            .unwrap();
        let (sid, generation) =
            issue_and_prime_progress(&store, member, "dev_prom", media_id, &file);
        assert_before_writer_race_stale(
            store,
            media_id,
            &file,
            RaceSession {
                user: member,
                device: "dev_prom",
                sid: &sid,
                generation,
            },
            |s| {
                s.save_user(&User {
                    id: member,
                    login: "promoted".into(),
                    enabled: true,
                    role: UserRole::Admin,
                })
                .unwrap();
            },
        );
    }

    fn assert_issue_and_renew_protected(
        store: &Store,
        user: UserId,
        device: &str,
        media_id: MediaId,
        file: &LibraryFile,
        prev_sid: &str,
        resolved: &store::ResolvedResume,
    ) {
        assert!(matches!(
            store.issue_play_session(
                user,
                device,
                file.file_id,
                media_id,
                UnitKey::new(1, 1),
                &file.version,
                1_001,
            ),
            Err(StoreError::Protected(_))
        ));
        assert!(matches!(
            store.renew_play_session(user, device, prev_sid, resolved, 1_002),
            Err(PlaybackRenewalError::Store(StoreError::Protected(_)))
        ));
    }

    #[test]
    fn issue_and_renew_reject_revoked_device_disabled_user_and_removing_user() {
        let (_tmp, f) = seed();
        let item = TypedItemId::Unit {
            media: f.media_id,
            key: UnitKey::new(1, 1),
        };

        // (a) Revoked device
        let dev_user = seed_active_member(&f.store, &f.library_id, "actor_rev_dev");
        f.store.set_user_token(dev_user, "tok-a").unwrap();
        f.store
            .bind_playback_credential(dev_user, "dev_a", "tok-a")
            .unwrap();
        let resolved_a = f
            .store
            .resolve_playback(dev_user, &item, None, None)
            .unwrap();
        let orig_a = f
            .store
            .issue_play_session(
                dev_user,
                "dev_a",
                f.file.file_id,
                f.media_id,
                UnitKey::new(1, 1),
                &f.file.version,
                1_000,
            )
            .unwrap();
        f.store.revoke_device(dev_user, "dev_a").unwrap();
        assert_issue_and_renew_protected(
            &f.store,
            dev_user,
            "dev_a",
            f.media_id,
            &f.file,
            &orig_a,
            &resolved_a,
        );
        assert_eq!(
            f.store
                .play_session_binding(dev_user, "dev_a", &orig_a)
                .unwrap()
                .unwrap()
                .generation,
            1
        );

        // (b) Disabled user
        let dis_user = seed_active_member(&f.store, &f.library_id, "actor_dis");
        let resolved_b = f
            .store
            .resolve_playback(dis_user, &item, None, None)
            .unwrap();
        let orig_b = f
            .store
            .issue_play_session(
                dis_user,
                "dev_b",
                f.file.file_id,
                f.media_id,
                UnitKey::new(1, 1),
                &f.file.version,
                1_000,
            )
            .unwrap();
        f.store
            .save_user(&User {
                id: dis_user,
                login: "actor_dis".into(),
                enabled: false,
                role: UserRole::Member,
            })
            .unwrap();
        assert_issue_and_renew_protected(
            &f.store,
            dis_user,
            "dev_b",
            f.media_id,
            &f.file,
            &orig_b,
            &resolved_b,
        );

        // (c) Removing user
        let rem_user = seed_active_member(&f.store, &f.library_id, "actor_rem");
        let resolved_c = f
            .store
            .resolve_playback(rem_user, &item, None, None)
            .unwrap();
        let orig_c = f
            .store
            .issue_play_session(
                rem_user,
                "dev_c",
                f.file.file_id,
                f.media_id,
                UnitKey::new(1, 1),
                &f.file.version,
                1_000,
            )
            .unwrap();
        f.store
            .app_write(|app| {
                app.accept_user_removal(rem_user, &format!("user_removal.{rem_user}"), "{}")
            })
            .unwrap();
        assert_issue_and_renew_protected(
            &f.store,
            rem_user,
            "dev_c",
            f.media_id,
            &f.file,
            &orig_c,
            &resolved_c,
        );
    }

    fn assert_verified_library_writes_succeed(
        store: &Store,
        member: UserId,
        media_id: MediaId,
        file: &LibraryFile,
        sid: &str,
        generation: i64,
        resolved: &store::ResolvedResume,
    ) {
        let ev = make_event(
            member,
            "dev_maint",
            sid,
            generation,
            2,
            media_id,
            file,
            8_000,
            PlaybackEventType::Progress,
        );
        assert_eq!(
            store.commit_playback_event(&ev, 2_500).unwrap(),
            EventOutcome::Applied
        );
        store
            .renew_play_session(member, "dev_maint", sid, resolved, 2_600)
            .unwrap();
        store
            .issue_play_session(
                member,
                "dev_maint_2",
                file.file_id,
                media_id,
                UnitKey::new(1, 1),
                &file.version,
                2_700,
            )
            .unwrap();
        store
            .mutate_playback(
                media_id,
                &PlaybackMutation::marks(member, 1, 1, Some(true), None),
                2_800,
            )
            .unwrap();
    }

    #[test]
    fn maintenance_writer_on_app_does_not_block_verified_actor_library_writes_and_serializes_app_mutations()
     {
        let (_tmp, f) = seed();
        let store = Arc::new(f.store);
        let member = seed_active_member(&store, &f.library_id, "maint_actor");
        store.set_user_token(member, "tok-maint").unwrap();
        store
            .bind_playback_credential(member, "dev_maint", "tok-maint")
            .unwrap();
        let (sid, generation) =
            issue_and_prime_progress(&store, member, "dev_maint", f.media_id, &f.file);
        let item = TypedItemId::Unit {
            media: f.media_id,
            key: UnitKey::new(1, 1),
        };
        let resolved = store.resolve_playback(member, &item, None, None).unwrap();

        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        std::thread::scope(|scope| {
            let store_bg = Arc::clone(&store);
            let release_guard = SignalOnDrop(Some(release_tx.clone()));
            let handle = scope.spawn(move || {
                let _entered_guard = SignalOnDrop(Some(entered_tx.clone()));
                store_bg
                    .with_maintenance_writer(Db::App, |_conn| {
                        let _ = entered_tx.try_send(());
                        release_rx
                            .recv_timeout(Duration::from_secs(5))
                            .expect("maintenance release signal timed out");
                        Ok(())
                    })
                    .unwrap();
            });
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("worker did not enter maintenance writer");

            assert_verified_library_writes_succeed(
                &store, member, f.media_id, &f.file, &sid, generation, &resolved,
            );
            assert!(matches!(
                store
                    .writers()
                    .with_writer_timeout(Duration::from_millis(50), Db::App, |_| Ok(())),
                Err(StoreError::WriteBusy)
            ));

            let _ = release_tx.try_send(());
            drop(release_guard);
            handle.join().unwrap();
        });

        store.revoke_device(member, "dev_maint").unwrap();
        let post_revoke = make_event(
            member,
            "dev_maint",
            &sid,
            generation,
            3,
            f.media_id,
            &f.file,
            9_000,
            PlaybackEventType::Progress,
        );
        assert_eq!(
            store.commit_playback_event(&post_revoke, 3_000).unwrap(),
            EventOutcome::IgnoredStale
        );
        assert!(matches!(
            store.issue_play_session(
                member,
                "dev_maint",
                f.file.file_id,
                f.media_id,
                UnitKey::new(1, 1),
                &f.file.version,
                3_100,
            ),
            Err(StoreError::Protected(_))
        ));
        store
            .save_user(&User {
                id: member,
                login: "maint_actor".into(),
                enabled: false,
                role: UserRole::Member,
            })
            .unwrap();
        assert!(matches!(
            store.mutate_playback(
                f.media_id,
                &PlaybackMutation::marks(member, 1, 1, Some(false), None),
                3_200,
            ),
            Err(StoreError::Protected(_))
        ));
    }
}
mod revocation {
    use std::collections::BTreeMap;
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    use domain::{
        FilePresence, FilePublication, LibraryFile, Media, MediaId, MediaKind, PhysicalSourceId,
        TypedItemId, UnitKey, User, UserId, UserRole,
    };
    use store::playback::session_ids::PlaybackRenewalError;
    use store::playback::{
        BoundPlaybackEvent, EventOutcome, MediaMergeRequest, PlaySessionIdState, PlaybackEventType,
        PlaybackMutation,
    };
    use store::{Store, StoreError};

    use super::seed;

    struct MemberSession<'a> {
        user_id: UserId,
        device: &'a str,
        sid: String,
        generation: i64,
    }

    fn member_event(
        f_media: MediaId,
        file: &LibraryFile,
        session: &MemberSession<'_>,
        seq: i64,
        pos: i64,
        event_type: PlaybackEventType,
    ) -> BoundPlaybackEvent {
        BoundPlaybackEvent {
            user_id: session.user_id,
            device_id: session.device.into(),
            session_id: session.sid.clone(),
            generation: session.generation,
            event_sequence: Some(seq),
            item: TypedItemId::Unit {
                media: f_media,
                key: UnitKey::new(1, 1),
            },
            source_id: PhysicalSourceId {
                file_id: file.file_id,
                revision: file.version.revision,
            },
            source_version: file.version.source_version.clone(),
            position_ms: Some(pos),
            duration_ms: Some(2_400_000),
            audio_track: None,
            subtitle_track: None,
            paused: false,
            playback_rate: 1.0,
            rate_bps: 0,
            client: Some("Web".into()),
            device_name: None,
            client_version: None,
            play_method: None,
            event_type,
        }
    }

    fn issue_member_session<'a>(
        store: &Store,
        user_id: UserId,
        device: &'a str,
        media_id: MediaId,
        file: &LibraryFile,
    ) -> MemberSession<'a> {
        let sid = store
            .issue_play_session(
                user_id,
                device,
                file.file_id,
                media_id,
                UnitKey::new(1, 1),
                &file.version,
                1_000,
            )
            .unwrap();
        let generation = store
            .play_session_binding(user_id, device, &sid)
            .unwrap()
            .unwrap()
            .generation;
        MemberSession {
            user_id,
            device,
            sid,
            generation,
        }
    }

    fn seed_two_members(store: &Store, library_id: &str) -> (UserId, UserId) {
        let (member, kept) = (UserId::new(), UserId::new());
        for (id, login) in [(member, "revoked_member"), (kept, "kept_member")] {
            store
                .insert_user(&User {
                    id,
                    login: login.into(),
                    enabled: true,
                    role: UserRole::Member,
                })
                .unwrap();
        }
        store
            .update_library(
                library_id,
                None,
                None,
                Some(("selected", true, &[member, kept])),
            )
            .unwrap();
        (member, kept)
    }

    #[test]
    fn revoked_member_queued_playback_event_is_ignored_stale() {
        let (_tmp, f) = seed();
        let store = Arc::new(f.store);
        let (member, kept) = seed_two_members(&store, &f.library_id);
        let member_session =
            issue_member_session(&store, member, "dev_member", f.media_id, &f.file);
        let kept_session = issue_member_session(&store, kept, "dev_kept", f.media_id, &f.file);

        let ev1 = member_event(
            f.media_id,
            &f.file,
            &member_session,
            1,
            5_000,
            PlaybackEventType::Progress,
        );
        assert_eq!(
            store.commit_playback_event(&ev1, 2_000).unwrap(),
            EventOutcome::Applied
        );
        let unit_before = store.unit_state(member, f.media_id, 1, 1).unwrap();
        let logs_before = store
            .list_logs(20, None, None, None, 10_000, Some(member))
            .unwrap();

        struct SignalOnDrop(Option<mpsc::SyncSender<()>>);
        impl Drop for SignalOnDrop {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.try_send(());
                }
            }
        }

        let (pre_tx, pre_rx) = mpsc::sync_channel::<()>(1);
        let (rev_tx, rev_rx) = mpsc::sync_channel::<()>(1);
        let stop_event = member_event(
            f.media_id,
            &f.file,
            &member_session,
            2,
            2_300_000,
            PlaybackEventType::Stopped,
        );
        let outcome = std::thread::scope(|scope| {
            let store_ev = Arc::clone(&store);
            let rev_guard = SignalOnDrop(Some(rev_tx.clone()));
            let handle = scope.spawn(move || {
                let _pre_guard = SignalOnDrop(Some(pre_tx.clone()));
                store_ev
                    .commit_playback_event_observed(&stop_event, 3_000, || {
                        let _ = pre_tx.try_send(());
                        rev_rx
                            .recv_timeout(Duration::from_secs(5))
                            .expect("revocation signal timed out");
                    })
                    .unwrap()
            });
            pre_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("worker did not reach before_writer hook");
            store
                .update_library(&f.library_id, None, None, Some(("selected", true, &[kept])))
                .unwrap();
            let _ = rev_tx.try_send(());
            drop(rev_guard);
            handle.join().unwrap()
        });

        assert_eq!(outcome, EventOutcome::IgnoredStale);
        assert_eq!(
            store.unit_state(member, f.media_id, 1, 1).unwrap(),
            unit_before
        );
        assert_eq!(
            store
                .list_logs(20, None, None, None, 10_000, Some(member))
                .unwrap(),
            logs_before
        );
        assert_eq!(
            store
                .play_session_binding(member, "dev_member", &member_session.sid)
                .unwrap()
                .unwrap()
                .last_event_sequence,
            Some(1)
        );

        // Positive control: a member who kept access still commits normally.
        let kept_ev = member_event(
            f.media_id,
            &f.file,
            &kept_session,
            1,
            12_000,
            PlaybackEventType::Progress,
        );
        assert_eq!(
            store.commit_playback_event(&kept_ev, 4_000).unwrap(),
            EventOutcome::Applied
        );
        assert_eq!(
            store
                .unit_state(kept, f.media_id, 1, 1)
                .unwrap()
                .unwrap()
                .position_ms,
            12_000
        );
    }

    fn insert_test_media(store: &Store, id: MediaId, title: &str) {
        store
            .insert_media(&Media {
                id,
                kind: MediaKind::Tv,
                title: title.into(),
                year: Some(2024),
                original_title: None,
                tmdb_id: None,
                douban_id: None,
                tvdb_id: None,
                bangumi_id: None,
                anilist_id: None,
                aliases: vec![],
            })
            .unwrap();
    }

    #[test]
    fn mutate_playback_enforces_library_visibility_and_published_state() {
        let (_tmp, f) = seed();
        let admin = UserId::new();
        let member = UserId::new();
        for (id, login, role) in [
            (admin, "vis_admin", UserRole::Admin),
            (member, "vis_member", UserRole::Member),
        ] {
            f.store
                .insert_user(&User {
                    id,
                    login: login.into(),
                    enabled: true,
                    role,
                })
                .unwrap();
        }

        // Hidden to admin (`admin_visible = false`) -> Missing
        f.store
            .update_library(&f.library_id, None, None, Some(("everyone", false, &[])))
            .unwrap();
        assert!(matches!(
            f.store.mutate_playback(
                f.media_id,
                &PlaybackMutation::marks(admin, 1, 1, Some(true), None),
                2_000,
            ),
            Err(StoreError::Missing(_))
        ));
        assert!(f.store.unit_rows(admin, f.media_id).unwrap().is_empty());

        // Selected excluding member -> Missing
        f.store
            .update_library(&f.library_id, None, None, Some(("selected", true, &[])))
            .unwrap();
        assert!(matches!(
            f.store.mutate_playback(
                f.media_id,
                &PlaybackMutation::marks(member, 1, 1, Some(true), None),
                2_000,
            ),
            Err(StoreError::Missing(_))
        ));
        assert!(f.store.unit_rows(member, f.media_id).unwrap().is_empty());

        // Unowned media -> Missing
        f.store
            .update_library(&f.library_id, None, None, Some(("everyone", true, &[])))
            .unwrap();
        let unowned = MediaId::new();
        insert_test_media(&f.store, unowned, "Unowned");
        assert!(matches!(
            f.store.mutate_playback(
                unowned,
                &PlaybackMutation::marks(member, 1, 1, Some(true), None),
                2_000,
            ),
            Err(StoreError::Missing(_))
        ));

        // Pending-only media -> Missing
        store::test_support::force_file_states(
            &f.store,
            f.file.file_id,
            FilePresence::Present,
            FilePublication::Pending,
        )
        .unwrap();
        assert!(matches!(
            f.store.mutate_playback(
                f.media_id,
                &PlaybackMutation::marks(member, 1, 1, Some(true), None),
                2_900,
            ),
            Err(StoreError::Missing(_))
        ));

        // Library under removal -> Missing
        store::test_support::force_file_states(
            &f.store,
            f.file.file_id,
            FilePresence::Present,
            FilePublication::Published,
        )
        .unwrap();
        f.store.begin_library_removal(&f.library_id).unwrap();
        assert!(matches!(
            f.store.mutate_playback(
                f.media_id,
                &PlaybackMutation::marks(member, 1, 1, Some(true), None),
                3_000,
            ),
            Err(StoreError::Missing(_))
        ));
    }

    #[test]
    fn mutate_playback_enforces_actor_and_protected_precedence() {
        let (_tmp, f) = seed();
        let member = UserId::new();
        let removed = UserId::new();
        let disabled = UserId::new();
        for (id, login) in [
            (member, "vis_member2"),
            (removed, "vis_removed"),
            (disabled, "vis_disabled"),
        ] {
            f.store
                .insert_user(&User {
                    id,
                    login: login.into(),
                    enabled: true,
                    role: UserRole::Member,
                })
                .unwrap();
        }

        // Inactive actors -> Protected
        let unknown = UserId::new();
        assert!(matches!(
            f.store.mutate_playback(
                f.media_id,
                &PlaybackMutation::marks(unknown, 1, 1, Some(true), None),
                2_000,
            ),
            Err(StoreError::Protected(_))
        ));
        f.store
            .save_user(&User {
                id: disabled,
                login: "vis_disabled".into(),
                enabled: false,
                role: UserRole::Member,
            })
            .unwrap();
        assert!(matches!(
            f.store.mutate_playback(
                f.media_id,
                &PlaybackMutation::marks(disabled, 1, 1, Some(true), None),
                2_000,
            ),
            Err(StoreError::Protected(_))
        ));
        f.store
            .app_write(|app| {
                app.accept_user_removal(removed, &format!("user_removal.{removed}"), "{}")
            })
            .unwrap();
        assert!(matches!(
            f.store.mutate_playback(
                f.media_id,
                &PlaybackMutation::marks(removed, 1, 1, Some(true), None),
                2_000,
            ),
            Err(StoreError::Protected(_))
        ));

        // Merging / retired loser preserves Protected before visibility
        let loser = MediaId::new();
        insert_test_media(&f.store, loser, "Loser");
        let op = f
            .store
            .begin_media_merge(
                &MediaMergeRequest {
                    request_id: "00000000-0000-0000-0001-0000000000b1".into(),
                    survivor: f.media_id,
                    loser,
                    survivor_revision: 0,
                    loser_revision: 0,
                    refresh_targets: BTreeMap::from([("tmdb".into(), f.media_id.to_string())]),
                },
                2_500,
            )
            .unwrap();
        assert!(matches!(
            f.store.mutate_playback(
                loser,
                &PlaybackMutation::marks(member, 1, 1, Some(true), None),
                2_600,
            ),
            Err(StoreError::Protected(_))
        ));
        assert_eq!(
            f.store.advance_media_merge(&op, 2_700).unwrap().state,
            "succeeded"
        );
        let err = f
            .store
            .mutate_playback(
                loser,
                &PlaybackMutation::marks(member, 1, 1, Some(true), None),
                2_800,
            )
            .unwrap_err();
        assert!(matches!(err, StoreError::Protected(_)), "{err}");
        assert!(err.to_string().contains(&f.media_id.to_string()), "{err}");
    }

    fn issue_and_activate_session<'a>(
        store: &Store,
        user: UserId,
        device: &'a str,
        media_id: MediaId,
        file: &LibraryFile,
        pos: i64,
    ) -> MemberSession<'a> {
        let s = issue_member_session(store, user, device, media_id, file);
        let ev = member_event(media_id, file, &s, 1, pos, PlaybackEventType::Progress);
        assert_eq!(
            store.commit_playback_event(&ev, 2_000).unwrap(),
            EventOutcome::Applied
        );
        s
    }

    #[test]
    fn revoke_device_sessions_archives_live_closes_pending_and_preserves_other_devices() {
        let (_tmp, f) = seed();
        let member = UserId::new();
        f.store
            .insert_user(&User {
                id: member,
                login: "rev_sess_member".into(),
                enabled: true,
                role: UserRole::Member,
            })
            .unwrap();
        let resolved = f
            .store
            .resolve_playback(
                member,
                &TypedItemId::Unit {
                    media: f.media_id,
                    key: UnitKey::new(1, 1),
                },
                None,
                None,
            )
            .unwrap();

        let s_live =
            issue_and_activate_session(&f.store, member, "dev_target", f.media_id, &f.file, 15_000);
        let s_pending = issue_member_session(&f.store, member, "dev_target", f.media_id, &f.file);
        let s_other =
            issue_and_activate_session(&f.store, member, "dev_other", f.media_id, &f.file, 25_000);
        let s_other_pending =
            issue_member_session(&f.store, member, "dev_other", f.media_id, &f.file);

        assert!(
            f.store
                .revoke_device_sessions(member, "dev_target", 5_000)
                .unwrap()
        );
        assert!(f.store.get_session(member, "dev_target").unwrap().is_none());
        assert!(
            f.store
                .device_was_admin_ended(member, "dev_target", 5_000, 60)
                .unwrap()
        );
        assert!(
            f.store
                .archived_play_session_was_admin_ended(
                    member,
                    "dev_target",
                    &s_live.sid,
                    s_live.generation,
                    5_000,
                    60,
                )
                .unwrap()
        );
        for sid in [&s_live.sid, &s_pending.sid] {
            assert_eq!(
                f.store
                    .play_session_binding(member, "dev_target", sid)
                    .unwrap()
                    .unwrap()
                    .state,
                PlaySessionIdState::Closed
            );
        }
        assert!(matches!(
            f.store
                .renew_play_session(member, "dev_target", &s_live.sid, &resolved, 5_001),
            Err(PlaybackRenewalError::EndedByAdmin)
        ));

        // Other device untouched
        assert!(f.store.get_session(member, "dev_other").unwrap().is_some());
        assert_eq!(
            f.store
                .play_session_binding(member, "dev_other", &s_other.sid)
                .unwrap()
                .unwrap()
                .state,
            PlaySessionIdState::Active
        );
        assert_eq!(
            f.store
                .play_session_binding(member, "dev_other", &s_other_pending.sid)
                .unwrap()
                .unwrap()
                .state,
            PlaySessionIdState::Pending
        );
        assert!(
            !f.store
                .device_was_admin_ended(member, "dev_other", 5_000, 60)
                .unwrap()
        );
    }

    #[test]
    fn revoke_device_sessions_handles_pending_only_and_idempotency() {
        let (_tmp, f) = seed();
        let member = UserId::new();
        f.store
            .insert_user(&User {
                id: member,
                login: "rev_sess_pending".into(),
                enabled: true,
                role: UserRole::Member,
            })
            .unwrap();
        let s_only_pending =
            issue_member_session(&f.store, member, "dev_pending_only", f.media_id, &f.file);
        let logs_before = f
            .store
            .list_logs(20, None, None, None, 10_000, Some(member))
            .unwrap()
            .len();
        assert!(
            f.store
                .revoke_device_sessions(member, "dev_pending_only", 5_000)
                .unwrap()
        );
        assert_eq!(
            f.store
                .play_session_binding(member, "dev_pending_only", &s_only_pending.sid)
                .unwrap()
                .unwrap()
                .state,
            PlaySessionIdState::Closed
        );
        assert_eq!(
            f.store
                .list_logs(20, None, None, None, 10_000, Some(member))
                .unwrap()
                .len(),
            logs_before
        );
        assert!(
            !f.store
                .revoke_device_sessions(member, "dev_pending_only", 5_001)
                .unwrap()
        );
        assert!(
            !f.store
                .revoke_device_sessions(member, "dev_unknown", 5_001)
                .unwrap()
        );
    }
}
