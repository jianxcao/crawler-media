use domain::{
    Coverage, FetchMode, Filter, FilterAtom, FilterId, Media, MediaId, MediaKind, SiteId,
    Subscribe, SubscribeId, Torrent, UserId,
};
use store::{PendingDownload, Store};

fn make_test_torrent() -> Torrent {
    Torrent {
        id: None,
        site_id: SiteId::new(),
        title: "Test.Movie.2026.1080p".into(),
        enclosure: "https://pt.example/dl/1".into(),
        size_bytes: Some(100),
        seeders: Some(1),
        free: false,
        hr: Some(false),
        imdb_id: None,
        leechers: None,
        snatched: None,
        upload_time: None,
        detail_url: None,
        category: None,
        poster_url: None,
        free_2x: false,
        free_until: None,
    }
}

fn create_sub(store: &Store) -> (SubscribeId, Torrent) {
    let filter = Filter {
        id: FilterId::new(),
        name: "f".into(),
        atoms: vec![FilterAtom {
            priority: 10,
            rule: domain::AtomRule::Resolution("1080p".into()),
            exclude: false,
        }],
        keep_old_versions: false,
    };
    store.insert_filter(&filter).unwrap();
    let media = Media {
        id: MediaId::new(),
        kind: MediaKind::Movie,
        title: "Test Movie".into(),
        year: None,
        original_title: None,
        aliases: Vec::new(),
        tmdb_id: None,
        douban_id: None,
        bangumi_id: None,
        anilist_id: None,
        tvdb_id: None,
    };
    store.insert_media(&media).unwrap();
    let subscribe = Subscribe {
        id: SubscribeId::new(),
        user_id: UserId::new(),
        media_id: media.id,
        coverage: Coverage::Movie,
        fetch_mode: FetchMode::Search,
        filter_id: filter.id,
        wash_cut: false,
        wash_cut_filter_id: None,
        full_season_pack: false,
        downloader_id: None,
        library_id: None,
        tracking_state: "active".into(),
        follow_future: false,
        search_interval_secs: 1800,
        keep_old_versions: false,
    };
    store.insert_subscribe(&subscribe).unwrap();
    (subscribe.id, make_test_torrent())
}

#[test]
fn deleted_subscribe_cannot_be_recreated_by_late_child_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (id, torrent) = create_sub(&store);
    let pending = || PendingDownload {
        torrent: torrent.clone(),
        release_override: None,
        downloader_id: None,
        submitted_at: Some(100),
    };
    let mut facts = domain::SubscribeFacts::default();
    facts.upsert(
        None,
        None,
        domain::QualityFact {
            score: 10,
            path: Some("fixture.mkv".into()),
        },
    );
    store.save_subscribe_facts(id, &facts).unwrap();
    store
        .touch_wanted_searches(id, &[(None, None)], 100)
        .unwrap();
    store.record_pending_submission(id, 10, &pending()).unwrap();
    assert!(store.delete_subscribe(id).unwrap());
    assert!(store.load_pending(id).unwrap().is_empty());
    assert!(store.load_wanted_history(id).unwrap().is_empty());
    assert!(store.load_subscribe_facts(id).unwrap().movie().is_none());

    assert!(
        store.record_pending_submission(id, 10, &pending()).is_err(),
        "a downloader callback must not recreate pending rows after Subscribe deletion"
    );
    assert!(store.save_subscribe_facts(id, &facts).is_err());
    assert!(
        store
            .touch_wanted_searches(id, &[(None, None)], 200)
            .is_err()
    );
    assert!(store.list_all_pending_routed().unwrap().is_empty());
}

fn assert_merge_does_not_bump_timestamp(store: &Store, sub_id: SubscribeId, torrent: &Torrent) {
    store
        .merge_pending(
            sub_id,
            &[(
                60,
                PendingDownload {
                    submitted_at: Some(2000),
                    torrent: torrent.clone(),
                    release_override: None,
                    downloader_id: None,
                },
            )],
        )
        .unwrap();
    let unchanged = store.load_pending(sub_id).unwrap();
    assert_eq!(
        unchanged[0].1.submitted_at,
        Some(1000),
        "普通搜索合并不可延后原有任务的宽限期"
    );
}

#[test]
fn actual_submission_refreshes_submitted_at_timestamp() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (sub_id, torrent) = create_sub(&store);

    // 1. 首次插入旧 pending，提交时间为 1000
    store
        .merge_pending(
            sub_id,
            &[(
                50,
                PendingDownload {
                    submitted_at: Some(1000),
                    torrent: torrent.clone(),
                    release_override: None,
                    downloader_id: None,
                },
            )],
        )
        .unwrap();

    let initial = store.load_pending(sub_id).unwrap();
    assert_eq!(initial[0].1.submitted_at, Some(1000));

    // 2. 模拟普通搜索轮次重复命中候选，不应该重置该任务原有的提交时间戳
    assert_merge_does_not_bump_timestamp(&store, sub_id, &torrent);

    // 3. 用户在界面上明确手动重新投递该种子到下载器：必须更新 submitted_at 为当前时间 3000
    store
        .record_pending_submission(
            sub_id,
            80,
            &PendingDownload {
                submitted_at: Some(3000),
                torrent,
                release_override: None,
                downloader_id: None,
            },
        )
        .unwrap();

    let refreshed = store.load_pending(sub_id).unwrap();
    assert_eq!(
        refreshed[0].1.submitted_at,
        Some(3000),
        "确认重投后必须更新 submitted_at 赋予新的宽限期"
    );
}

#[test]
fn pending_torrents_preserve_unknown_and_known_hr_states() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (sub_id, mut torrent) = create_sub(&store);
    for (index, hr) in [None, Some(false), Some(true)].into_iter().enumerate() {
        torrent.hr = hr;
        torrent.enclosure = format!("https://pt.example/dl/{index}");
        store
            .record_pending_submission(
                sub_id,
                100,
                &PendingDownload {
                    submitted_at: None,
                    torrent: torrent.clone(),
                    release_override: None,
                    downloader_id: None,
                },
            )
            .unwrap();
    }
    let loaded = store.load_pending(sub_id).unwrap();
    assert_eq!(loaded.len(), 3);
    for (index, expected) in [None, Some(false), Some(true)].into_iter().enumerate() {
        let pending = loaded
            .iter()
            .find(|(_, pending)| {
                pending.torrent.enclosure == format!("https://pt.example/dl/{index}")
            })
            .unwrap();
        assert_eq!(pending.1.torrent.hr, expected);
    }
}

#[test]
fn batch_pending_submissions_refreshes_all_timestamps() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (sub_id, torrent) = create_sub(&store);

    store
        .merge_pending(
            sub_id,
            &[(
                50,
                PendingDownload {
                    submitted_at: Some(1000),
                    torrent: torrent.clone(),
                    release_override: None,
                    downloader_id: None,
                },
            )],
        )
        .unwrap();

    // 批量重投新候选（带新时间戳 4000）
    store
        .record_pending_submissions(
            sub_id,
            &[(
                90,
                PendingDownload {
                    submitted_at: Some(4000),
                    torrent: torrent.clone(),
                    release_override: None,
                    downloader_id: None,
                },
            )],
        )
        .unwrap();

    let rows = store.load_pending(sub_id).unwrap();
    assert_eq!(
        rows[0].1.submitted_at,
        Some(4000),
        "批量提交必须为每个重投种子刷新时间戳"
    );
}

/// H2: automatic submissions never revive a rejected row; manual ones do.
#[test]
fn rejected_pending_is_only_revived_by_manual_submission() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (id, torrent) = create_sub(&store);
    let pending = || PendingDownload {
        torrent: torrent.clone(),
        release_override: None,
        downloader_id: None,
        submitted_at: None,
    };
    store
        .record_pending_submissions(id, &[(10, pending())])
        .unwrap();
    store
        .mark_pending_rejected(id, std::slice::from_ref(&torrent.enclosure))
        .unwrap();
    assert!(store.load_pending(id).unwrap().is_empty());
    assert!(
        store
            .load_rejected_enclosures(id)
            .unwrap()
            .contains(&torrent.enclosure)
    );

    store
        .record_pending_submissions(id, &[(10, pending())])
        .unwrap();
    store.merge_pending(id, &[(10, pending())]).unwrap();
    assert!(
        store.load_pending(id).unwrap().is_empty(),
        "automatic paths keep it rejected"
    );

    store
        .record_manual_pending_submissions(id, &[(10, pending())])
        .unwrap();
    assert_eq!(
        store.load_pending(id).unwrap().len(),
        1,
        "manual submission revives"
    );
    assert!(store.load_rejected_enclosures(id).unwrap().is_empty());
}

fn create_tv_sub(store: &Store, filter_id: FilterId) -> SubscribeId {
    let media = Media {
        id: MediaId::new(),
        kind: MediaKind::Tv,
        title: format!("Show-{}", MediaId::new()),
        year: None,
        original_title: None,
        aliases: Vec::new(),
        tmdb_id: None,
        douban_id: None,
        bangumi_id: None,
        anilist_id: None,
        tvdb_id: None,
    };
    store.insert_media(&media).unwrap();
    let subscribe = Subscribe {
        id: SubscribeId::new(),
        user_id: UserId::new(),
        media_id: media.id,
        coverage: Coverage::Tv {
            season: 1,
            episode_from: 1,
            episode_to: None,
        },
        fetch_mode: FetchMode::Search,
        filter_id,
        wash_cut: false,
        wash_cut_filter_id: None,
        full_season_pack: false,
        downloader_id: None,
        library_id: None,
        tracking_state: "active".into(),
        follow_future: false,
        search_interval_secs: 1800,
        keep_old_versions: false,
    };
    store.insert_subscribe(&subscribe).unwrap();
    subscribe.id
}

fn seed_facts_fixture() -> (tempfile::TempDir, Store, SubscribeId, SubscribeId, String) {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let filter = Filter {
        id: FilterId::new(),
        name: "f-facts".into(),
        atoms: vec![FilterAtom {
            priority: 10,
            rule: domain::AtomRule::Resolution("1080p".into()),
            exclude: false,
        }],
        keep_old_versions: false,
    };
    store.insert_filter(&filter).unwrap();
    let sub_a = create_tv_sub(&store, filter.id);
    let sub_b = create_tv_sub(&store, filter.id);
    let shared_path = "/tv/Show/S01E02-S02E02.mkv".to_string();
    let mut facts_a = domain::SubscribeFacts::default();
    for (s, e, score, path) in [
        (None, None, 5, "/tv/Show/movie.mkv"),
        (Some(1), Some(1), 10, "/tv/Show/S01E01.mkv"),
        (Some(1), Some(2), 12, shared_path.as_str()),
        (Some(2), Some(2), 12, shared_path.as_str()),
        (Some(3), Some(1), 15, "/tv/Show/S03E01.mkv"),
    ] {
        facts_a.upsert(
            s,
            e,
            domain::QualityFact {
                score,
                path: Some(path.into()),
            },
        );
    }
    store.save_subscribe_facts(sub_a, &facts_a).unwrap();

    let mut facts_b = domain::SubscribeFacts::default();
    facts_b.upsert(
        Some(2),
        Some(1),
        domain::QualityFact {
            score: 20,
            path: Some(shared_path.clone()),
        },
    );
    store.save_subscribe_facts(sub_b, &facts_b).unwrap();
    (tmp, store, sub_a, sub_b, shared_path)
}

#[test]
fn delete_subscribe_facts_for_paths_clears_shared_file_slots() {
    let (_tmp, store, sub_a, sub_b, shared_path) = seed_facts_fixture();
    assert_eq!(
        store.delete_subscribe_facts_for_paths(sub_a, &[]).unwrap(),
        0
    );
    assert_eq!(
        store
            .delete_subscribe_facts_for_paths(sub_a, &[shared_path.clone(), shared_path])
            .unwrap(),
        2
    );
    let loaded_a = store.load_subscribe_facts(sub_a).unwrap();
    assert!(loaded_a.get(Some(1), Some(2)).is_none());
    assert!(loaded_a.get(Some(2), Some(2)).is_none());
    assert!(loaded_a.get(Some(1), Some(1)).is_some());
    assert!(loaded_a.movie().is_some());
    assert!(
        store
            .load_subscribe_facts(sub_b)
            .unwrap()
            .get(Some(2), Some(1))
            .is_some()
    );
}

#[test]
fn delete_subscribe_facts_for_seasons_clears_matching_seasons_only() {
    let (_tmp, store, sub_a, sub_b, _) = seed_facts_fixture();
    assert_eq!(
        store
            .delete_subscribe_facts_for_seasons(sub_a, &[])
            .unwrap(),
        0
    );
    assert_eq!(
        store
            .delete_subscribe_facts_for_seasons(sub_a, &[2, 3, 3])
            .unwrap(),
        2
    );
    let loaded_a = store.load_subscribe_facts(sub_a).unwrap();
    assert!(loaded_a.get(Some(2), Some(2)).is_none());
    assert!(loaded_a.get(Some(3), Some(1)).is_none());
    assert!(loaded_a.get(Some(1), Some(1)).is_some());
    assert!(loaded_a.get(Some(1), Some(2)).is_some());
    assert!(loaded_a.movie().is_some());
    assert!(
        store
            .load_subscribe_facts(sub_b)
            .unwrap()
            .get(Some(2), Some(1))
            .is_some()
    );
}

#[test]
fn replayed_pending_backfill_preserves_original_grace_deadline_and_states() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (sub_id, torrent) = create_sub(&store);
    let orig_ts = 1_700_000_000i64;
    let replay_now = orig_ts + 20 * 60; // 20 min later (> 15 min grace window)
    let dl_id = domain::DownloaderId::new();
    let seed_op = |op_id: &str, enc: &str, hash: Option<&str>, state, sub_at: Option<i64>| {
        let acc = store
            .accept_download_operation(&store::AcceptDownloadOperationInput {
                operation_id: op_id.into(),
                idempotency_key: format!("ik-{op_id}"),
                source_kind: "manual".into(),
                subscribe_id: Some(sub_id),
                plugin_id: None,
                subject: "user:test".into(),
                cause_id: "r17".into(),
                site_id: None,
                downloader_id: Some(dl_id),
                endpoint_fingerprint: None,
                enclosure: enc.into(),
                ownership_tag: format!("cm-op:{op_id}"),
                info_hash: hash.map(str::to_string),
                bytes_digest: None,
                verified_bytes: None,
                request_digest: format!("req-{op_id}"),
                now_utc: orig_ts,
            })
            .unwrap();
        let sub = store
            .transition_download_operation(&store::TransitionDownloadOperationInput {
                operation_id: acc.operation.operation_id,
                expected_revision: acc.operation.revision,
                next_state: store::DownloadOperationState::Submitting,
                downloader_id: Some(dl_id),
                endpoint_fingerprint: None,
                session_id: None,
                task_instance_id: None,
                submit_tags: None,
                requested_paused: None,
                info_hash: hash.map(str::to_string),
                bytes_digest: None,
                verified_bytes: None,
                outcome_code: None,
                error_message: None,
                submitted_at: None,
                now_utc: orig_ts,
            })
            .unwrap();
        store
            .transition_download_operation(&store::TransitionDownloadOperationInput {
                operation_id: sub.operation_id,
                expected_revision: sub.revision,
                next_state: state,
                downloader_id: Some(dl_id),
                endpoint_fingerprint: None,
                session_id: None,
                task_instance_id: None,
                submit_tags: None,
                requested_paused: None,
                info_hash: hash.map(str::to_string),
                bytes_digest: None,
                verified_bytes: None,
                outcome_code: None,
                error_message: None,
                submitted_at: sub_at,
                now_utc: orig_ts,
            })
            .unwrap();
    };
    seed_op(
        "op-r17-1",
        &torrent.enclosure,
        Some("hash-r17"),
        store::DownloadOperationState::Submitted,
        Some(orig_ts),
    );
    let pending = PendingDownload {
        torrent: torrent.clone(),
        release_override: None,
        downloader_id: None,
        submitted_at: Some(orig_ts),
    };

    // Backfill with original submitted_at keeps the row eligible for cleanup under original deadline.
    let outcome = store
        .ensure_replayed_pending_submission(&store::ReplayedPendingInput {
            subscribe_id: sub_id,
            score: 10,
            pending: &pending,
            info_hash: Some("hash-r17"),
            operation_id: Some("op-r17-1"),
            is_unknown: false,
            submitted_at: orig_ts,
        })
        .unwrap();
    assert_eq!(outcome, store::ReplayedPendingOutcome::Inserted);
    let rows = store.load_pending(sub_id).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1.submitted_at, Some(orig_ts));
    assert!(
        replay_now - rows[0].1.submitted_at.unwrap() >= 15 * 60,
        "backfilled pending must remain past the 15-minute grace window"
    );

    // Control 1: active row already exists -> replay keeps original submitted_at.
    let again = store
        .ensure_replayed_pending_submission(&store::ReplayedPendingInput {
            subscribe_id: sub_id,
            score: 10,
            pending: &pending,
            info_hash: Some("hash-r17"),
            operation_id: Some("op-r17-1"),
            is_unknown: false,
            submitted_at: orig_ts,
        })
        .unwrap();
    assert_eq!(again, store::ReplayedPendingOutcome::AlreadyActive);
    assert_eq!(
        store.load_pending(sub_id).unwrap()[0].1.submitted_at,
        Some(orig_ts)
    );

    // Control 2: imported row -> replay preserves terminal state.
    store
        .mark_pending_imported(sub_id, std::slice::from_ref(&torrent.enclosure))
        .unwrap();
    let terminal = store
        .ensure_replayed_pending_submission(&store::ReplayedPendingInput {
            subscribe_id: sub_id,
            score: 10,
            pending: &pending,
            info_hash: Some("hash-r17"),
            operation_id: Some("op-r17-1"),
            is_unknown: false,
            submitted_at: orig_ts,
        })
        .unwrap();
    assert_eq!(terminal, store::ReplayedPendingOutcome::PreservedTerminal);
    assert!(store.load_pending(sub_id).unwrap().is_empty());

    // Control 3: Unknown operation -> zero timestamp (None) and stays None on repeat replay.
    let mut t2 = torrent;
    t2.enclosure = "https://pt.example/dl/unknown".into();
    seed_op(
        "op-r17-u",
        &t2.enclosure,
        None,
        store::DownloadOperationState::Unknown,
        None,
    );
    let pending_unknown = PendingDownload {
        torrent: t2,
        release_override: None,
        downloader_id: None,
        submitted_at: Some(0),
    };
    let u1 = store
        .ensure_replayed_pending_submission(&store::ReplayedPendingInput {
            subscribe_id: sub_id,
            score: 10,
            pending: &pending_unknown,
            info_hash: None,
            operation_id: Some("op-r17-u"),
            is_unknown: true,
            submitted_at: 0,
        })
        .unwrap();
    assert_eq!(u1, store::ReplayedPendingOutcome::Inserted);
    let u2 = store
        .ensure_replayed_pending_submission(&store::ReplayedPendingInput {
            subscribe_id: sub_id,
            score: 10,
            pending: &pending_unknown,
            info_hash: None,
            operation_id: Some("op-r17-u"),
            is_unknown: true,
            submitted_at: 0,
        })
        .unwrap();
    assert_eq!(u2, store::ReplayedPendingOutcome::AlreadyActive);
    let u_rows = store.load_pending(sub_id).unwrap();
    assert_eq!(u_rows.len(), 1);
    assert_eq!(u_rows[0].1.submitted_at, None);
}

#[test]
fn unknown_operation_unproven_ownership_replays_while_deleted_is_stale() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Store::open(dir.path()).unwrap();
    let (sub_id, mut torrent) = create_sub(&store);
    torrent.enclosure = "https://pt.example/dl/unknown-unproven".into();
    let dl_id = domain::DownloaderId::new();
    let now = 1_700_000_000i64;
    let acc = store
        .accept_download_operation(&store::AcceptDownloadOperationInput {
            operation_id: "op-unk-own".into(),
            idempotency_key: "ik-unk-own".into(),
            source_kind: "manual".into(),
            subscribe_id: Some(sub_id),
            plugin_id: None,
            subject: "user:test".into(),
            cause_id: "r26".into(),
            site_id: None,
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            enclosure: torrent.enclosure.clone(),
            ownership_tag: "cm-op:op-unk-own".into(),
            info_hash: Some("hash-unk-own".into()),
            bytes_digest: None,
            verified_bytes: None,
            request_digest: "req-unk-own".into(),
            now_utc: now,
        })
        .unwrap();
    let sub_op = store
        .transition_download_operation(&store::TransitionDownloadOperationInput {
            operation_id: acc.operation.operation_id,
            expected_revision: acc.operation.revision,
            next_state: store::DownloadOperationState::Submitting,
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            submit_tags: None,
            requested_paused: None,
            info_hash: Some("hash-unk-own".into()),
            bytes_digest: None,
            verified_bytes: None,
            outcome_code: None,
            error_message: None,
            submitted_at: None,
            now_utc: now,
        })
        .unwrap();
    store
        .transition_download_operation(&store::TransitionDownloadOperationInput {
            operation_id: sub_op.operation_id,
            expected_revision: sub_op.revision,
            next_state: store::DownloadOperationState::Unknown,
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            submit_tags: None,
            requested_paused: None,
            info_hash: Some("hash-unk-own".into()),
            bytes_digest: None,
            verified_bytes: None,
            outcome_code: Some("unknown".into()),
            error_message: None,
            submitted_at: None,
            now_utc: now,
        })
        .unwrap();
    store
        .record_download_ownership(&store::RecordDownloadOwnershipInput {
            downloader_id: dl_id,
            ownership_tag: "cm-op:op-unk-own".into(),
            info_hash: Some("hash-unk-own".into()),
            operation_id: "op-unk-own".into(),
            subscribe_id: Some(sub_id),
            plugin_id: None,
            subject: "user:test".into(),
            site_id: None,
            enclosure: torrent.enclosure.clone(),
            ownership_state: store::DownloadOwnershipState::Unproven,
            provenance_kind: store::DownloadProvenanceKind::Unproven,
            verified_bytes: None,
            bytes_digest: None,
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            fresh_creation_proof: None,
            now_utc: now,
        })
        .unwrap();

    let pending = PendingDownload {
        torrent: torrent.clone(),
        release_override: None,
        downloader_id: Some(dl_id),
        submitted_at: Some(0),
    };
    let res = store
        .ensure_replayed_pending_submission(&store::ReplayedPendingInput {
            subscribe_id: sub_id,
            score: 10,
            pending: &pending,
            info_hash: Some("hash-unk-own"),
            operation_id: Some("op-unk-own"),
            is_unknown: true,
            submitted_at: 0,
        })
        .unwrap();
    assert_eq!(res, store::ReplayedPendingOutcome::Inserted);

    store
        .record_download_ownership(&store::RecordDownloadOwnershipInput {
            downloader_id: dl_id,
            ownership_tag: "cm-op:op-unk-own".into(),
            info_hash: Some("hash-unk-own".into()),
            operation_id: "op-unk-own".into(),
            subscribe_id: Some(sub_id),
            plugin_id: None,
            subject: "user:test".into(),
            site_id: None,
            enclosure: torrent.enclosure,
            ownership_state: store::DownloadOwnershipState::Deleted,
            provenance_kind: store::DownloadProvenanceKind::Unproven,
            verified_bytes: None,
            bytes_digest: None,
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            fresh_creation_proof: None,
            now_utc: now + 1,
        })
        .unwrap();
    let stale = store
        .ensure_replayed_pending_submission(&store::ReplayedPendingInput {
            subscribe_id: sub_id,
            score: 10,
            pending: &pending,
            info_hash: Some("hash-unk-own"),
            operation_id: Some("op-unk-own"),
            is_unknown: true,
            submitted_at: 0,
        })
        .unwrap();
    assert_eq!(stale, store::ReplayedPendingOutcome::StaleOperation);
}
