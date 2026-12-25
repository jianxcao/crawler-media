use super::*;
use crate::library_write::{FilePublication as PubItem, WriteScope};
use crate::test_support::{FixtureFile, publish_fixture_file};
use domain::{
    Confidence, Coverage, FetchMode, FilePresence, FilePublication, FileVersion, FilterId,
    LedgerId, LibraryFile, Media, MediaId, MediaKind, QualityFact, QualitySource, SubscribeFacts,
    UnitKey, UserId,
};
use std::path::PathBuf;

fn setup() -> (tempfile::TempDir, Store, MediaId, PathBuf) {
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
    (dir, store, media, root)
}

fn make_sub(media_id: MediaId, tracking_state: &str, wash_cut: bool) -> Subscribe {
    Subscribe {
        id: SubscribeId::new(),
        user_id: UserId::new(),
        media_id,
        coverage: Coverage::Tv {
            season: 1,
            episode_from: 1,
            episode_to: Some(2),
        },
        fetch_mode: FetchMode::Both,
        filter_id: FilterId::new(),
        wash_cut,
        wash_cut_filter_id: None,
        full_season_pack: false,
        downloader_id: None,
        tracking_state: tracking_state.into(),
        follow_future: false,
        search_interval_secs: 1800,
        keep_old_versions: false,
        library_id: None,
    }
}

#[test]
fn s3_publish_records_insert_skips_duplicate_and_bumps_generation() {
    let (_dir, store, media, root) = setup();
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
    let due = store.due_path_registration_reviews(i64::MAX, 10).unwrap();
    assert_eq!(due.len(), 1);
    let r1 = due[0].clone();
    assert_eq!(r1.generation, 1);

    // Duplicate unchanged scan must not bump generation or re-enqueue.
    let scope = WriteScope {
        library_id: file.library_id,
        config_revision: store
            .library_config_revision(&file.library_id.to_string())
            .unwrap(),
    };
    let units = vec![UnitKey {
        season: 1,
        episode: 1,
    }];
    let existing = store
        .file_coverage_by_id(file.file_id)
        .unwrap()
        .unwrap()
        .file;
    let unchanged = store
        .publish_files(
            &scope,
            &[PubItem {
                file: &existing,
                units: &units,
                expected_version: None,
                nfo_observation: None,
                probe_required: false,
            }],
            2_000,
        )
        .unwrap();
    assert_eq!(unchanged.unchanged, 1);
    let after_dup = store.due_path_registration_reviews(i64::MAX, 10).unwrap();
    assert_eq!(after_dup, vec![r1.clone()]);

    // Defer r1, then remove ledger row and re-register same path -> bumps generation & resets ready_at_ms.
    let sub = make_sub(media, "completed", false);
    store.insert_subscribe(&sub).unwrap();
    assert!(
        store
            .defer_path_registration_review(&r1.path_key, r1.generation, 999_999)
            .unwrap()
    );
    assert!(
        store
            .due_path_registration_reviews(1_000, 10)
            .unwrap()
            .is_empty()
    );
    store
        .delete_files(file.library_id, &[file.file_id])
        .unwrap();
    let media_b = MediaId::new();
    store
        .insert_media(&Media {
            id: media_b,
            kind: MediaKind::Tv,
            title: "Show B".into(),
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
    publish_fixture_file(
        &store,
        &FixtureFile {
            media_id: media_b,
            path: path.display().to_string(),
            season: Some(1),
            episode: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    let due2 = store.due_path_registration_reviews(0, 10).unwrap();
    assert_eq!(due2.len(), 1);
    assert_eq!(due2[0].generation, 2);

    // Late ack with generation 1 must not delete generation 2.
    assert!(
        !store
            .acknowledge_path_registration_review(&r1.path_key, r1.generation)
            .unwrap()
    );
    assert_eq!(store.due_path_registration_reviews(0, 10).unwrap(), due2);
    assert!(
        store
            .acknowledge_path_registration_review(&due2[0].path_key, due2[0].generation)
            .unwrap()
    );
    assert!(
        store
            .due_path_registration_reviews(i64::MAX, 10)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn s3_publish_rollback_leaves_no_path_registration_review() {
    let (_dir, store, media, root) = setup();
    let lib = store.default_library(MediaKind::Tv).unwrap().unwrap();
    let scope = WriteScope {
        library_id: lib.id.parse().unwrap(),
        config_revision: store.library_config_revision(&lib.id).unwrap(),
    };
    let good_path = root.join("S01E01.mkv");
    std::fs::write(&good_path, b"video").unwrap();
    let root_id: String = store
        .with_read(Db::Library, |db| {
            Ok(db.query_row(
                "SELECT root_id FROM library_roots WHERE library_id = ?1 LIMIT 1",
                [&lib.id],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let good = LibraryFile {
        file_id: LedgerId::new(),
        library_id: scope.library_id,
        root_id,
        media_id: media,
        kind: MediaKind::Tv,
        path: good_path,
        presence: FilePresence::Present,
        publication: FilePublication::Published,
        version: FileVersion {
            revision: 1,
            source_version: "v1".into(),
        },
        size_bytes: Some(5),
        stat_known: true,
        modified_ns: None,
        created_ns: None,
        source_digest: None,
        source_path: None,
        transfer_mode: None,
        resolution: None,
        codec: None,
        hdr: None,
        quality_source: QualitySource::Release,
        confidence: Confidence::High,
        filter_score: None,
        release_quality: None,
        duration_ms: None,
        tracks_version: 0,
        poster_path: None,
        backdrop_path: None,
        still_path: None,
    };
    let mut bad = good.clone();
    bad.file_id = LedgerId::new();
    bad.path = PathBuf::from("/outside/root/S01E02.mkv");
    let u1 = [UnitKey {
        season: 1,
        episode: 1,
    }];
    let u2 = [UnitKey {
        season: 1,
        episode: 2,
    }];
    assert!(
        store
            .publish_files(
                &scope,
                &[
                    PubItem {
                        file: &good,
                        units: &u1,
                        expected_version: None,
                        nfo_observation: None,
                        probe_required: false,
                    },
                    PubItem {
                        file: &bad,
                        units: &u2,
                        expected_version: None,
                        nfo_observation: None,
                        probe_required: false,
                    },
                ],
                1_000,
            )
            .is_err()
    );
    assert!(
        store
            .due_path_registration_reviews(i64::MAX, 10)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn s3_fact_path_lookup_uses_index_and_pages_eligible_states() {
    let (_dir, store, media, root) = setup();
    let target = root.join("S01E01.mkv").display().to_string();
    let other_path = root.join("S01E02.mkv").display().to_string();
    let completed = make_sub(media, "completed", false);
    let active = make_sub(media, "active", false);
    let paused = make_sub(media, "paused", false);
    let wash_completed = make_sub(media, "completed", true);
    let wash_active = make_sub(media, "active", true);
    let other = make_sub(media, "completed", false);
    for sub in [&completed, &active, &paused, &wash_completed, &wash_active] {
        store.insert_subscribe(sub).unwrap();
        let mut facts = SubscribeFacts::default();
        facts.upsert(
            Some(1),
            Some(1),
            QualityFact {
                score: 100,
                path: Some(target.clone()),
            },
        );
        store.save_subscribe_facts(sub.id, &facts).unwrap();
    }
    store.insert_subscribe(&other).unwrap();
    let mut other_facts = SubscribeFacts::default();
    other_facts.upsert(
        Some(1),
        Some(2),
        QualityFact {
            score: 100,
            path: Some(other_path),
        },
    );
    store.save_subscribe_facts(other.id, &other_facts).unwrap();

    let target_key = store.recorded_path_key(&target);
    let first = store
        .subscribes_for_fact_path_page(&target_key, None, 2)
        .unwrap();
    assert_eq!(first.len(), 2);
    let second = store
        .subscribes_for_fact_path_page(&target_key, Some(first[1].id), 10)
        .unwrap();
    assert_eq!(second.len(), 1);
    let mut ids: Vec<String> = first
        .into_iter()
        .chain(second)
        .map(|s| s.id.to_string())
        .collect();
    ids.sort();
    let mut expected = vec![
        completed.id.to_string(),
        active.id.to_string(),
        paused.id.to_string(),
    ];
    expected.sort();
    assert_eq!(ids, expected);

    // Verify query plan uses subscribe_facts_path_key_idx, not a full table scan.
    let plan: Vec<String> = store
        .with_read(Db::Subscribe, |db| {
            let mut stmt = db.prepare(
                "EXPLAIN QUERY PLAN
                 SELECT DISTINCT s.id
                   FROM subscribe_facts sf
                   JOIN subscribes s ON s.id = sf.subscribe_id
                  WHERE sf.path_key = ?1
                    AND s.tracking_state IN ('completed', 'active', 'paused')
                    AND s.wash_cut = 0
                    AND (?2 IS NULL OR s.id > ?2)
                  ORDER BY s.id ASC
                  LIMIT ?3",
            )?;
            let rows = stmt
                .query_map(params![&target_key, Option::<String>::None, 64_i64], |r| {
                    r.get::<_, String>(3)
                })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
        .unwrap();
    assert!(
        plan.iter()
            .any(|line| line.contains("subscribe_facts_path_key_idx")),
        "expected subscribe_facts_path_key_idx in query plan, got: {plan:?}"
    );
}

#[test]
fn s3_fact_path_key_pages_65_subscribes_and_matches_equivalent_spellings() {
    let (_dir, store, media, root) = setup();
    let canonical = root.join("Caf\u{00e9}.S01E01.mkv").display().to_string();
    let dot_spelling = format!("{}/./Caf\u{00e9}.S01E01.mkv", root.display());
    let nfd_spelling = format!("{}/Cafe\u{0301}.S01E01.mkv", root.display());
    let other_case = root.join("CAF\u{00c9}.S01E01.mkv").display().to_string();
    let mut expected = Vec::with_capacity(65);
    for idx in 0..65 {
        let sub = make_sub(media, "completed", false);
        store.insert_subscribe(&sub).unwrap();
        let spelling = match idx % 3 {
            0 => &canonical,
            1 => &dot_spelling,
            _ => &nfd_spelling,
        };
        let mut facts = SubscribeFacts::default();
        facts.upsert(
            Some(1),
            Some(1),
            QualityFact {
                score: 100,
                path: Some(spelling.clone()),
            },
        );
        store.save_subscribe_facts(sub.id, &facts).unwrap();
        expected.push(sub.id.to_string());
    }
    let unrelated = make_sub(media, "completed", false);
    store.insert_subscribe(&unrelated).unwrap();
    let mut other_facts = SubscribeFacts::default();
    other_facts.upsert(
        Some(1),
        Some(1),
        QualityFact {
            score: 100,
            path: Some(other_case),
        },
    );
    store
        .save_subscribe_facts(unrelated.id, &other_facts)
        .unwrap();

    let key = store.recorded_path_key(&canonical);
    let page1 = store.subscribes_for_fact_path_page(&key, None, 64).unwrap();
    assert_eq!(page1.len(), 64);
    let page2 = store
        .subscribes_for_fact_path_page(&key, Some(page1.last().unwrap().id), 64)
        .unwrap();
    assert_eq!(page2.len(), 1);
    let mut got: Vec<String> = page1
        .into_iter()
        .chain(page2)
        .map(|s| s.id.to_string())
        .collect();
    got.sort();
    expected.sort();
    assert_eq!(got, expected);
}

#[test]
fn s3_published_coverage_snapshot_persists_survives_delete_and_clears_on_pending() {
    let (_dir, store, media, _root) = setup();
    let lib = store.default_library(MediaKind::Tv).unwrap().unwrap();
    let lib_id: LibraryId = lib.id.parse().unwrap();
    let scope = WriteScope {
        library_id: lib_id,
        config_revision: store.library_config_revision(&lib.id).unwrap(),
    };
    let root_id: String = store
        .with_read(Db::Library, |db| {
            Ok(db.query_row(
                "SELECT root_id FROM library_roots WHERE library_id = ?1 LIMIT 1",
                [&lib.id],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let path = lib.root_paths[0].join("S01E02.mkv");
    std::fs::create_dir_all(&lib.root_paths[0]).unwrap();
    std::fs::write(&path, b"video").unwrap();
    let file_id = LedgerId::new();
    let mut file = LibraryFile {
        file_id,
        library_id: lib_id,
        root_id,
        media_id: media,
        kind: MediaKind::Tv,
        path,
        presence: FilePresence::Present,
        publication: FilePublication::Pending,
        version: FileVersion {
            revision: 1,
            source_version: "v1".into(),
        },
        size_bytes: Some(5),
        stat_known: true,
        modified_ns: None,
        created_ns: None,
        source_digest: None,
        source_path: None,
        transfer_mode: None,
        resolution: None,
        codec: None,
        hdr: None,
        quality_source: QualitySource::Release,
        confidence: Confidence::High,
        filter_score: None,
        release_quality: None,
        duration_ms: None,
        tracks_version: 0,
        poster_path: None,
        backdrop_path: None,
        still_path: None,
    };
    let publish_at = |f: &LibraryFile, units: &[UnitKey], ts: i64| {
        store
            .publish_files(
                &scope,
                &[PubItem {
                    file: f,
                    units,
                    expected_version: None,
                    nfo_observation: None,
                    probe_required: false,
                }],
                ts,
            )
            .unwrap();
        store
            .due_path_registration_reviews(i64::MAX, 10)
            .unwrap()
            .pop()
            .unwrap()
    };

    let units = [UnitKey::new(1, 2)];
    let pending_review = publish_at(&file, &units, 1_000);
    assert_eq!(pending_review.generation, 1);
    assert_eq!(pending_review.published_coverage, None);

    // Promoting to Published overwrites snapshot with final units.
    file.publication = FilePublication::Published;
    let updated_units = [UnitKey::new(1, 2), UnitKey::new(1, 3)];
    let published_review = publish_at(&file, &updated_units, 2_000);
    assert_eq!(published_review.generation, 2);
    assert_eq!(
        published_review.published_coverage,
        Some(PublishedCoverage {
            file_id,
            media_id: media,
            library_id: lib_id,
            units: vec![UnitKey::new(1, 2), UnitKey::new(1, 3)],
        })
    );

    // Deleting the ledger row retains the review row and its published snapshot.
    store.delete_files(lib_id, &[file_id]).unwrap();
    let after_delete = store
        .due_path_registration_reviews(i64::MAX, 10)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(after_delete, published_review);

    // Re-inserting as Pending (under a fresh media after orphan cleanup) clears the stale snapshot on conflict.
    let media2 = MediaId::new();
    store
        .insert_media(&Media {
            id: media2,
            kind: MediaKind::Tv,
            title: "Show 2".into(),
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
    let mut pending_again = file;
    pending_again.file_id = LedgerId::new();
    pending_again.media_id = media2;
    pending_again.publication = FilePublication::Pending;
    let cleared = publish_at(&pending_again, &units, 3_000);
    assert_eq!(cleared.generation, 3);
    assert_eq!(cleared.published_coverage, None);
}

#[test]
fn review_697_inplace_coverage_change_refreshes_published_snapshot_and_guards_stale_ack() {
    let (_dir, store, media, root) = setup();
    let path = root.join("S01E01.mkv");
    std::fs::write(&path, b"video").unwrap();
    let mut file = publish_fixture_file(
        &store,
        &FixtureFile {
            media_id: media,
            path: path.display().to_string(),
            season: Some(1),
            episode: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    let scope = WriteScope {
        library_id: file.library_id,
        config_revision: store
            .library_config_revision(&file.library_id.to_string())
            .unwrap(),
    };
    let r1 = store
        .due_path_registration_reviews(i64::MAX, 10)
        .unwrap()
        .remove(0);
    assert_eq!(r1.generation, 1);
    assert_eq!(
        r1.published_coverage.as_ref().unwrap().units,
        vec![UnitKey::new(1, 2)]
    );

    // Same-row coverage change E02 -> E01+E02 (RowPlan::Current) refreshes snapshot & bumps generation.
    let multi = [UnitKey::new(1, 1), UnitKey::new(1, 2)];
    store
        .publish_files(
            &scope,
            &[PubItem {
                file: &file,
                units: &multi,
                expected_version: None,
                nfo_observation: None,
                probe_required: false,
            }],
            2_000,
        )
        .unwrap();
    let r2 = store
        .due_path_registration_reviews(i64::MAX, 10)
        .unwrap()
        .remove(0);
    assert_eq!(r2.generation, 2);
    assert_eq!(
        r2.published_coverage.as_ref().unwrap().units,
        vec![UnitKey::new(1, 1), UnitKey::new(1, 2)]
    );
    // Late ack from generation 1 cannot clear generation 2.
    assert!(
        !store
            .acknowledge_path_registration_review(&r1.path_key, r1.generation)
            .unwrap()
    );

    // Repeated unchanged rescan does not bump generation or re-enqueue.
    store
        .publish_files(
            &scope,
            &[PubItem {
                file: &file,
                units: &multi,
                expected_version: None,
                nfo_observation: None,
                probe_required: false,
            }],
            3_000,
        )
        .unwrap();
    let unchanged = store
        .due_path_registration_reviews(i64::MAX, 10)
        .unwrap()
        .remove(0);
    assert_eq!(unchanged, r2);

    // Published Update (source version changed + coverage changed to E01, staying Published) refreshes snapshot.
    file.publication = FilePublication::Published;
    file.version.source_version = "v2".into();
    let final_units = [UnitKey::new(1, 1)];
    store
        .publish_files(
            &scope,
            &[PubItem {
                file: &file,
                units: &final_units,
                expected_version: None,
                nfo_observation: None,
                probe_required: false,
            }],
            4_000,
        )
        .unwrap();
    let r3 = store
        .due_path_registration_reviews(i64::MAX, 10)
        .unwrap()
        .remove(0);
    assert_eq!(r3.generation, 3);
    assert_eq!(
        r3.published_coverage.as_ref().unwrap().units,
        vec![UnitKey::new(1, 1)]
    );
    assert!(
        !store
            .acknowledge_path_registration_review(&r2.path_key, r2.generation)
            .unwrap()
    );

    // Pending in-place coverage edit must NOT clobber the prior published snapshot.
    file.publication = FilePublication::Pending;
    let pending_units = [UnitKey::new(1, 3)];
    store
        .publish_files(
            &scope,
            &[PubItem {
                file: &file,
                units: &pending_units,
                expected_version: None,
                nfo_observation: None,
                probe_required: false,
            }],
            5_000,
        )
        .unwrap();
    let after_pending = store
        .due_path_registration_reviews(i64::MAX, 10)
        .unwrap()
        .remove(0);
    assert_eq!(after_pending, r3);
    assert_eq!(
        store.due_path_registration_reviews(i64::MAX, 10).unwrap(),
        vec![r3]
    );
}
