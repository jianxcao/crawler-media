use super::*;
use crate::test_support::{FixtureFile, publish_fixture_file};
use domain::Media;

fn setup() -> (tempfile::TempDir, Store, MediaId, domain::LibraryFile) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let root = dir.path().join("tv");
    std::fs::create_dir_all(&root).unwrap();
    store
        .create_library(
            MediaKind::Tv,
            "TV",
            &[root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let media = MediaId::new();
    store
        .insert_media(&Media {
            id: media,
            kind: MediaKind::Tv,
            title: "Show".into(),
            year: Some(2025),
            original_title: None,
            aliases: vec![],
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();
    let path = root.join("S01E01.mkv");
    std::fs::write(&path, b"video").unwrap();
    let file = publish_fixture_file(
        &store,
        &FixtureFile {
            media_id: media,
            path: path.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    (dir, store, media, file)
}

fn insert_other_media(store: &Store, title: &str) -> MediaId {
    let id = MediaId::new();
    store
        .insert_media(&Media {
            id,
            kind: MediaKind::Tv,
            title: title.into(),
            year: Some(2025),
            original_title: None,
            aliases: vec![],
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();
    id
}

fn run_merge(store: &Store, survivor: MediaId, loser: MediaId) {
    let op = store
        .begin_media_merge(
            &crate::playback::types::MediaMergeRequest {
                request_id: MediaId::new().to_string(),
                survivor,
                loser,
                survivor_revision: store.media_revision(survivor).unwrap().unwrap(),
                loser_revision: store.media_revision(loser).unwrap().unwrap(),
                refresh_targets: Default::default(),
            },
            1000,
        )
        .unwrap();
    for _ in 0..16 {
        let status = store.advance_media_merge(&op, 1000).unwrap();
        if status.state == "succeeded" {
            return;
        }
        if status.state == "failed" {
            panic!("merge {op} failed: {:?}", status.error);
        }
    }
    panic!("merge {op} did not finish");
}

#[test]
fn exclude_saved_path_upgrades_monotonically_and_guards_stale_ack() {
    let (dir, store, media_a, file) = setup();
    let media_b = insert_other_media(&store, "Target B");
    let keep_b = dir.path().join("tv/keep_b.mkv");
    std::fs::write(&keep_b, b"video").unwrap();
    publish_fixture_file(
        &store,
        &FixtureFile {
            media_id: media_b,
            path: keep_b.display().to_string(),
            season: Some(1),
            episode: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    let path = file.path.to_string_lossy().into_owned();
    let req = crate::library_write::ReassignFiles {
        files: vec![(file.file_id, file.version.clone())],
        from: media_a,
        to: media_b,
        expected_media_revision: store.media_revision(media_a).unwrap().unwrap(),
    };
    store.reassign_files(&req, 1000).unwrap();
    store
        .delete_ledger_file_for_review(file.file_id, file.library_id, &path, &file.version)
        .unwrap();
    let reviews = store
        .due_subscribe_coverage_reviews(i64::MAX, 10, Some(file.file_id))
        .unwrap();
    assert_eq!(reviews.len(), 2);
    let review_a = reviews.iter().find(|r| r.media_id == media_a).unwrap();
    let review_b = reviews.iter().find(|r| r.media_id == media_b).unwrap();
    assert!(review_a.exclude_saved_path && !review_b.exclude_saved_path);
    assert!(
        store
            .reclassified_subscribe_paths(media_b, &file.library_id.to_string())
            .unwrap()
            .is_empty()
    );
    // Different ready_at_ms proves MIN is preserved across collision merge.
    store
        .defer_subscribe_coverage_review(review_a, 500)
        .unwrap();
    store
        .defer_subscribe_coverage_review(review_b, 900)
        .unwrap();
    // Isolate collision MAX(exclude_saved_path) + MIN(ready_at_ms) from S3 restore.
    super::tests_review_9cc::drain_path_registration_reviews(&store);
    run_merge(&store, media_b, media_a);
    let merged = store
        .due_subscribe_coverage_reviews(i64::MAX, 10, Some(file.file_id))
        .unwrap();
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].media_id, media_b);
    assert!(merged[0].exclude_saved_path);
    assert!(
        store
            .reclassified_subscribe_paths(media_b, &file.library_id.to_string())
            .unwrap()
            .contains(&((Some(1), Some(1)), store.recorded_path_key(&path)))
    );
    assert_eq!(
        store
            .due_subscribe_coverage_reviews(500, 10, Some(file.file_id))
            .unwrap()
            .len(),
        1
    );
    // Stale ACKs (exclude=false or loser review_a) must not delete the row.
    store
        .acknowledge_subscribe_coverage_review(review_b)
        .unwrap();
    store
        .acknowledge_subscribe_coverage_review(review_a)
        .unwrap();
    let still_there = store
        .due_subscribe_coverage_reviews(i64::MAX, 10, Some(file.file_id))
        .unwrap();
    assert_eq!(still_there.len(), 1);
    assert!(still_there[0].exclude_saved_path);
    store
        .acknowledge_subscribe_coverage_review(&still_there[0])
        .unwrap();
    assert!(
        store
            .due_subscribe_coverage_reviews(i64::MAX, 10, Some(file.file_id))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn move_media_batch_merges_over_64_rows_without_losing_strict_flag() {
    let (dir, store, media_a, first) = setup();
    let media_b = insert_other_media(&store, "Target B");
    let root = dir.path().join("tv");
    let mut moved = vec![(first.file_id, first.version.clone())];
    for ep in 2..=65 {
        let p = root.join(format!("S01E{ep:02}.mkv"));
        std::fs::write(&p, b"video").unwrap();
        let f = publish_fixture_file(
            &store,
            &FixtureFile {
                media_id: media_a,
                path: p.display().to_string(),
                season: Some(1),
                episode: Some(ep),
                ..Default::default()
            },
        )
        .unwrap();
        moved.push((f.file_id, f.version));
    }
    store
        .reassign_files(
            &crate::library_write::ReassignFiles {
                files: moved,
                from: media_a,
                to: media_b,
                expected_media_revision: store.media_revision(media_a).unwrap().unwrap(),
            },
            1000,
        )
        .unwrap();
    // Delete one ledger row on B so one of the 65 reviews collides during merge (loser=B, survivor=A).
    let collide_path = first.path.to_string_lossy().into_owned();
    store
        .delete_ledger_file_for_review(
            first.file_id,
            first.library_id,
            &collide_path,
            &first.version,
        )
        .unwrap();
    assert_eq!(
        store
            .due_subscribe_coverage_reviews(i64::MAX, 64, None)
            .unwrap()
            .len(),
        64
    );
    // Isolate MAX(exclude_saved_path, ?) preservation from merge-time restore.
    super::tests_review_9cc::drain_path_registration_reviews(&store);
    run_merge(&store, media_a, media_b);
    let remaining: Vec<(String, i64)> = store
        .with_read(crate::Db::Library, |conn| {
            let mut stmt = conn.prepare(
                "SELECT media_id, exclude_saved_path FROM pending_subscribe_coverage_reviews",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap();
    assert_eq!(remaining.len(), 65);
    assert!(
        remaining
            .iter()
            .all(|(m, ex)| m == &media_a.to_string() && *ex == 1)
    );
}

#[test]
fn delete_ledger_file_for_review_checks_version_and_rolls_back_on_review_failure() {
    let (_dir, store, _media, file) = setup();
    let path = file.path.to_string_lossy().into_owned();
    let wrong_version = domain::FileVersion {
        revision: file.version.revision + 1,
        source_version: file.version.source_version.clone(),
    };
    assert!(matches!(
        store.delete_ledger_file_for_review(file.file_id, file.library_id, &path, &wrong_version),
        Err(StoreError::Conflict(_))
    ));
    assert!(store.file_coverage_by_id(file.file_id).unwrap().is_some());

    let db = rusqlite::Connection::open(store.data_dir().join("library.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER abort_review BEFORE INSERT ON pending_subscribe_coverage_reviews
         BEGIN SELECT RAISE(ABORT, 'review write failed'); END;",
    )
    .unwrap();
    assert!(
        store
            .delete_ledger_file_for_review(file.file_id, file.library_id, &path, &file.version)
            .is_err()
    );
    // Transaction rolled back: ledger row still exists and no review row persisted.
    assert!(store.file_coverage_by_id(file.file_id).unwrap().is_some());
    assert!(
        store
            .due_subscribe_coverage_reviews(i64::MAX, 10, Some(file.file_id))
            .unwrap()
            .is_empty()
    );

    db.execute_batch("DROP TRIGGER abort_review").unwrap();
    store
        .delete_ledger_file_for_review(file.file_id, file.library_id, &path, &file.version)
        .unwrap();
    assert!(store.file_coverage_by_id(file.file_id).unwrap().is_none());
    let reviews = store
        .due_subscribe_coverage_reviews(i64::MAX, 10, Some(file.file_id))
        .unwrap();
    assert_eq!(reviews.len(), 1);
    assert!(!reviews[0].exclude_saved_path);
}

#[test]
fn complete_file_deletion_returns_id_only_when_matching_row_deleted() {
    let (dir, store, _media, file) = setup();
    let path = file.path.to_string_lossy().into_owned();
    store
        .enqueue_file_deletion_observed(&path, "test", crate::file_identity(&path))
        .unwrap();
    let entry = store.due_file_deletion(&path, i64::MAX).unwrap().unwrap();
    assert_eq!(
        store.complete_file_deletion(&entry).unwrap(),
        Some(file.file_id)
    );
    // Replaying the already-consumed intent returns None.
    assert_eq!(store.complete_file_deletion(&entry).unwrap(), None);

    // Leftover-only deletion with no library_files row returns None.
    let leftover = dir.path().join("leftover.nfo");
    std::fs::write(&leftover, b"nfo").unwrap();
    let leftover_str = leftover.to_string_lossy().into_owned();
    store
        .enqueue_file_deletion_observed(
            &leftover_str,
            "leftover",
            crate::file_identity(&leftover_str),
        )
        .unwrap();
    let leftover_entry = store
        .due_file_deletion(&leftover_str, i64::MAX)
        .unwrap()
        .unwrap();
    assert_eq!(store.complete_file_deletion(&leftover_entry).unwrap(), None);
}

#[test]
fn s2_generation_guards_late_defer_and_merge_rename() {
    let (_dir, store, media_a, file) = setup();
    let media_b = insert_other_media(&store, "Target B");
    store
        .with_library_write(|db| record_in_tx(db.library, file.file_id, false))
        .unwrap();
    let first = store
        .due_subscribe_coverage_reviews(i64::MAX, 10, Some(file.file_id))
        .unwrap()
        .remove(0);
    assert_eq!(first.generation, 1);

    // Defer first generation far in the future.
    store
        .defer_subscribe_coverage_review(&first, 50_000)
        .unwrap();
    assert!(
        store
            .due_subscribe_coverage_reviews(100, 10, Some(file.file_id))
            .unwrap()
            .is_empty()
    );

    // Conflict bumps generation, wakes immediately (ready_at_ms=0), upgrades exclude flag.
    store
        .with_library_write(|db| record_in_tx(db.library, file.file_id, true))
        .unwrap();
    let second = store
        .due_subscribe_coverage_reviews(0, 10, Some(file.file_id))
        .unwrap()
        .remove(0);
    assert_eq!(second.generation, 2);
    assert!(second.exclude_saved_path);

    // Stale defer and stale ack from generation 1 cannot delay or delete generation 2.
    store
        .defer_subscribe_coverage_review(&first, 999_999)
        .unwrap();
    store.acknowledge_subscribe_coverage_review(&first).unwrap();
    let still_due = store
        .due_subscribe_coverage_reviews(0, 10, Some(file.file_id))
        .unwrap();
    assert_eq!(still_due.len(), 1);
    assert_eq!(still_due[0].generation, 2);

    // Rename branch in move_media_batch_in_tx also bumps generation.
    let moved = store
        .with_library_write(|db| move_media_batch_in_tx(db.library, media_b, media_a))
        .unwrap();
    assert_eq!(moved, 1);
    let renamed = store
        .due_subscribe_coverage_reviews(0, 10, Some(file.file_id))
        .unwrap()
        .remove(0);
    assert_eq!(renamed.media_id, media_b);
    assert_eq!(renamed.generation, 3);
    store
        .defer_subscribe_coverage_review(&second, 888_888)
        .unwrap();
    assert_eq!(
        store
            .due_subscribe_coverage_reviews(0, 10, Some(file.file_id))
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn s5_republish_records_only_removed_units_and_ignores_adds_or_reorders() {
    let (dir, store, media, first) = setup();
    let path = first.path.display().to_string();
    let scope = crate::library_write::WriteScope {
        library_id: first.library_id,
        config_revision: store
            .library_config_revision(&first.library_id.to_string())
            .unwrap(),
    };

    let make_units = |eps: &[(i32, i32)]| -> Vec<domain::UnitKey> {
        eps.iter()
            .map(|&(season, episode)| domain::UnitKey { season, episode })
            .collect()
    };

    // Add-only: S01E01 -> S01E01 + S01E02 -> zero reviews.
    let units_12 = make_units(&[(1, 1), (1, 2)]);
    store
        .publish_files(
            &scope,
            &[crate::library_write::FilePublication {
                file: &first,
                units: &units_12,
                expected_version: None,
                probe_required: false,
                nfo_observation: None,
            }],
            2000,
        )
        .unwrap();
    assert!(
        store
            .due_subscribe_coverage_reviews(i64::MAX, 10, Some(first.file_id))
            .unwrap()
            .is_empty()
    );

    // Same units, reversed order -> zero reviews.
    let units_21 = make_units(&[(1, 2), (1, 1)]);
    store
        .publish_files(
            &scope,
            &[crate::library_write::FilePublication {
                file: &first,
                units: &units_21,
                expected_version: None,
                probe_required: false,
                nfo_observation: None,
            }],
            2001,
        )
        .unwrap();
    assert!(
        store
            .due_subscribe_coverage_reviews(i64::MAX, 10, Some(first.file_id))
            .unwrap()
            .is_empty()
    );

    // Shrink multi-episode file: S01E01 + S01E02 -> S01E02 -> review for E01 ONLY with exclude=true.
    let units_2 = make_units(&[(1, 2)]);
    store
        .publish_files(
            &scope,
            &[crate::library_write::FilePublication {
                file: &first,
                units: &units_2,
                expected_version: None,
                probe_required: false,
                nfo_observation: None,
            }],
            2002,
        )
        .unwrap();
    let reviews = store
        .due_subscribe_coverage_reviews(i64::MAX, 10, Some(first.file_id))
        .unwrap();
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].media_id, media);
    assert_eq!(reviews[0].unit, (Some(1), Some(1)));
    assert!(reviews[0].exclude_saved_path);
    assert_eq!(reviews[0].path, path);

    // Brand-new file insert -> zero reviews.
    let second_path = dir.path().join("tv/S01E03.mkv");
    std::fs::write(&second_path, b"video").unwrap();
    let second = publish_fixture_file(
        &store,
        &FixtureFile {
            media_id: media,
            path: second_path.display().to_string(),
            season: Some(1),
            episode: Some(3),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        store
            .due_subscribe_coverage_reviews(i64::MAX, 10, Some(second.file_id))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn s3_root_changes_record_ownership_reviews_including_removed_and_extra_roots() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let r1 = dir.path().join("tv1");
    let r2 = dir.path().join("tv2");
    let r3 = dir.path().join("tv3");
    std::fs::create_dir_all(&r1).unwrap();
    std::fs::create_dir_all(&r2).unwrap();
    std::fs::create_dir_all(&r3).unwrap();

    let lib = store
        .create_library(
            MediaKind::Tv,
            "TV",
            &[r1.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    assert_eq!(store.pending_root_ownership_reviews().unwrap().len(), 1);

    // Update library roots: replace r1 (removed) with r2 (added) -> BOTH recorded.
    store
        .update_library_full(
            &lib.id,
            None,
            Some(&[r2.to_str().unwrap()]),
            None,
            None,
            None,
        )
        .unwrap();
    let pending = store.pending_root_ownership_reviews().unwrap();
    let paths: std::collections::HashSet<_> =
        pending.iter().map(|r| r.root_path.as_str()).collect();
    assert!(paths.contains(r1.to_str().unwrap()));
    assert!(paths.contains(r2.to_str().unwrap()));

    // Insert and delete extra root -> recorded.
    let extra = store
        .insert_library_root(MediaKind::Tv, r3.to_str().unwrap())
        .unwrap();
    let gen_before = store
        .pending_root_ownership_reviews()
        .unwrap()
        .into_iter()
        .find(|r| r.root_path == r3.to_str().unwrap())
        .unwrap()
        .generation;
    assert!(store.delete_extra_library_root(&extra.id).unwrap());
    let gen_after = store
        .pending_root_ownership_reviews()
        .unwrap()
        .into_iter()
        .find(|r| r.root_path == r3.to_str().unwrap())
        .unwrap()
        .generation;
    assert_ne!(gen_before, gen_after);
}

#[test]
fn s1_coverage_recheck_is_isolated_from_completion_and_guards_recheck_id() {
    let (_dir, store, media, _file) = setup();
    let sub = domain::Subscribe {
        id: SubscribeId::new(),
        user_id: domain::UserId::new(),
        media_id: media,
        coverage: domain::Coverage::Tv {
            season: 1,
            episode_from: 1,
            episode_to: None,
        },
        fetch_mode: domain::FetchMode::Both,
        filter_id: domain::FilterId::new(),
        wash_cut: false,
        wash_cut_filter_id: None,
        full_season_pack: false,
        downloader_id: None,
        tracking_state: "active".into(),
        follow_future: false,
        search_interval_secs: 1800,
        keep_old_versions: false,
        library_id: None,
    };
    store.insert_subscribe(&sub).unwrap();
    let event = store
        .accept_subscribe_completion(&sub, None, 1000)
        .unwrap()
        .unwrap();
    let completed = store.get_subscribe(sub.id).unwrap().unwrap();
    let last_event_before: Option<String> = store
        .with_read(crate::Db::Subscribe, |db| {
            Ok(db.query_row(
                "SELECT last_completion_event_id FROM subscribes WHERE id=?1",
                [sub.id.to_string()],
                |r| r.get(0),
            )?)
        })
        .unwrap();

    // Enqueue recheck coexisting with subscribe_completion_pending.
    assert!(
        store
            .enqueue_subscribe_coverage_recheck(&completed, None, 2000)
            .unwrap()
    );
    assert!(
        store
            .pending_subscribe_completion(sub.id)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        store
            .pending_subscribe_completion(sub.id)
            .unwrap()
            .unwrap()
            .event_id,
        event.event_id
    );
    let r1 = store
        .pending_subscribe_coverage_recheck(sub.id)
        .unwrap()
        .unwrap();

    // Re-enqueue replaces recheck_id and does NOT touch last_completion_event_id.
    assert!(
        store
            .enqueue_subscribe_coverage_recheck(&completed, None, 3000)
            .unwrap()
    );
    let r2 = store
        .pending_subscribe_coverage_recheck(sub.id)
        .unwrap()
        .unwrap();
    assert_ne!(r1.recheck_id, r2.recheck_id);
    let last_event_after: Option<String> = store
        .with_read(crate::Db::Subscribe, |db| {
            Ok(db.query_row(
                "SELECT last_completion_event_id FROM subscribes WHERE id=?1",
                [sub.id.to_string()],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(last_event_before, last_event_after);

    // Stale recheck_id cannot ack or defer r2.
    assert!(
        !store
            .acknowledge_subscribe_coverage_recheck(&r1, || Ok(()))
            .unwrap()
    );
    assert!(
        !store
            .defer_subscribe_coverage_recheck(&r1, 999_999, || true)
            .unwrap()
    );
    assert_eq!(
        store.pending_subscribe_coverage_recheck(sub.id).unwrap(),
        Some(r2.clone())
    );

    // Compatible policy change retains recheck with refreshed id/revision and drops old catalog observation.
    let mut edited = completed.clone();
    edited.search_interval_secs = 3600;
    store.update_subscribe(&edited).unwrap();
    let refreshed = store
        .pending_subscribe_coverage_recheck(sub.id)
        .unwrap()
        .unwrap();
    assert_ne!(refreshed.recheck_id, r2.recheck_id);
    assert!(refreshed.policy_revision > r2.policy_revision);
    assert!(refreshed.catalog.is_none());
    assert!(
        !store
            .acknowledge_subscribe_coverage_recheck(&r2, || Ok(()))
            .unwrap()
    );
    // Moving out of completed clears the pending recheck.
    let mut paused = store.get_subscribe(sub.id).unwrap().unwrap();
    paused.tracking_state = "paused".into();
    store.update_subscribe(&paused).unwrap();
    assert!(
        store
            .pending_subscribe_coverage_recheck(sub.id)
            .unwrap()
            .is_none()
    );
}

#[test]
fn s4_delete_observed_subscribe_facts_preserves_concurrently_replaced_rows() {
    let (_dir, store, media, file) = setup();
    let sub = domain::Subscribe {
        id: SubscribeId::new(),
        user_id: domain::UserId::new(),
        media_id: media,
        coverage: domain::Coverage::Tv {
            season: 1,
            episode_from: 1,
            episode_to: Some(2),
        },
        fetch_mode: domain::FetchMode::Both,
        filter_id: domain::FilterId::new(),
        wash_cut: false,
        wash_cut_filter_id: None,
        full_season_pack: false,
        downloader_id: None,
        tracking_state: "completed".into(),
        follow_future: false,
        search_interval_secs: 1800,
        keep_old_versions: false,
        library_id: None,
    };
    store.insert_subscribe(&sub).unwrap();
    let mut facts = domain::SubscribeFacts::default();
    let p1 = file.path.display().to_string();
    let p2 = "/tmp/s01e02.mkv".to_string();
    facts.upsert(
        Some(1),
        Some(1),
        domain::QualityFact {
            score: 100,
            path: Some(p1.clone()),
        },
    );
    facts.upsert(
        Some(1),
        Some(2),
        domain::QualityFact {
            score: 200,
            path: Some(p2.clone()),
        },
    );
    store.save_subscribe_facts(sub.id, &facts).unwrap();
    let observed = store.load_subscribe_fact_rows(sub.id).unwrap();
    assert_eq!(observed.len(), 2);

    // Concurrent ingest replaces S01E01 with a higher score and different path.
    let mut replaced = domain::SubscribeFacts::default();
    replaced.upsert(
        Some(1),
        Some(1),
        domain::QualityFact {
            score: 300,
            path: Some("/tmp/s01e01-new.mkv".into()),
        },
    );
    store.save_subscribe_facts(sub.id, &replaced).unwrap();

    // Deleting pre-observation facts removes only unchanged S01E02.
    let policy_revision = store.subscribe_policy_revision(sub.id).unwrap().unwrap();
    assert_eq!(
        store
            .delete_observed_subscribe_facts(sub.id, policy_revision, &observed, 5_000)
            .unwrap(),
        1
    );
    assert!(
        store
            .pending_subscribe_coverage_recheck(sub.id)
            .unwrap()
            .is_some()
    );
    let remaining = store.load_subscribe_fact_rows(sub.id).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].season, 1);
    assert_eq!(remaining[0].episode, 1);
    assert_eq!(remaining[0].score, 300);
    assert_eq!(remaining[0].path, "/tmp/s01e01-new.mkv");
}
