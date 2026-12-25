use super::*;
use crate::test_support::{FixtureFile, publish_fixture_file};
use domain::{Coverage, FetchMode, FilterId, Media, QualityFact, SubscribeFacts, UnitKey, UserId};
use rusqlite::params;

fn setup_tv_fixture() -> (
    tempfile::TempDir,
    Store,
    MediaId,
    LibraryId,
    domain::LibraryFile,
) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let root = dir.path().join("tv");
    std::fs::create_dir_all(&root).unwrap();
    let lib = store
        .create_library(
            MediaKind::Tv,
            "TV",
            &[root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let library_id: LibraryId = lib.id.parse().unwrap();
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
    (dir, store, media, library_id, file)
}

fn new_media(store: &Store, title: &str) -> MediaId {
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

fn tv_subscribe(
    media_id: MediaId,
    library_id: Option<LibraryId>,
    episode_to: Option<u32>,
    tracking_state: &str,
    wash_cut: bool,
    search_interval_secs: u32,
) -> Subscribe {
    Subscribe {
        id: SubscribeId::new(),
        user_id: UserId::new(),
        media_id,
        coverage: Coverage::Tv {
            season: 1,
            episode_from: 1,
            episode_to,
        },
        fetch_mode: FetchMode::Both,
        filter_id: FilterId::new(),
        wash_cut,
        wash_cut_filter_id: None,
        full_season_pack: false,
        downloader_id: None,
        tracking_state: tracking_state.into(),
        follow_future: false,
        search_interval_secs,
        keep_old_versions: false,
        library_id,
    }
}

fn coverage_due_ms(store: &Store, id: SubscribeId) -> Option<i64> {
    store
        .with_read(crate::Db::Subscribe, |db| {
            Ok(db.query_row(
                "SELECT coverage_due_ms FROM subscribes WHERE id = ?1",
                [id.to_string()],
                |r| r.get::<_, Option<i64>>(0),
            )?)
        })
        .unwrap()
}

fn pending_recheck_row(store: &Store, id: SubscribeId) -> Option<(String, i64)> {
    store
        .with_read(crate::Db::Subscribe, |db| {
            db.query_row(
                "SELECT recheck_id, ready_at_ms FROM subscribe_coverage_rechecks WHERE subscribe_id = ?1",
                [id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(Into::into)
        })
        .unwrap()
}

#[test]
fn schedule_due_coverage_rechecks_respects_eligibility_and_preserves_existing_backoff() {
    let (_dir, store, media, lib_id, file) = setup_tv_fixture();

    let open = tv_subscribe(media, Some(lib_id), None, "completed", false, 1800);
    let bounded_no_fact = tv_subscribe(media, Some(lib_id), Some(1), "completed", false, 1800);
    let bounded_with_fact = tv_subscribe(media, Some(lib_id), Some(1), "completed", false, 1800);
    let wash_open = tv_subscribe(media, Some(lib_id), None, "completed", true, 1800);
    let active_open = tv_subscribe(media, Some(lib_id), None, "active", false, 1800);
    let zero_interval = tv_subscribe(media, Some(lib_id), None, "completed", false, 0);
    for sub in [
        &open,
        &bounded_no_fact,
        &bounded_with_fact,
        &wash_open,
        &active_open,
        &zero_interval,
    ] {
        store.insert_subscribe(sub).unwrap();
    }
    assert!(coverage_due_ms(&store, open.id).is_some());
    assert!(coverage_due_ms(&store, bounded_no_fact.id).is_none());
    assert!(coverage_due_ms(&store, wash_open.id).is_none());
    assert!(coverage_due_ms(&store, active_open.id).is_none());
    assert!(coverage_due_ms(&store, zero_interval.id).is_none());

    // Saving a fact with path_key makes bounded TV eligible.
    let mut facts = SubscribeFacts::default();
    facts.replace(
        Some(1),
        Some(1),
        QualityFact {
            score: 100,
            path: Some(file.path.display().to_string()),
        },
    );
    store
        .save_subscribe_facts(bounded_with_fact.id, &facts)
        .unwrap();
    assert!(coverage_due_ms(&store, bounded_with_fact.id).is_some());

    // Seed an existing pending recheck with a future backoff on `open`.
    let future_backoff_ms = i64::MAX / 4;
    let open_policy_before = store.subscribe_policy_revision(open.id).unwrap();
    store
        .enqueue_subscribe_coverage_recheck(&open, None, future_backoff_ms)
        .unwrap();
    let existing = pending_recheck_row(&store, open.id).unwrap();

    // Move both eligible rows due at `now_ms`.
    let now_ms = 10_000_000_000i64;
    store
        .with_writer(crate::Db::Subscribe, |db| {
            db.execute(
                "UPDATE subscribes SET coverage_due_ms = ?1 WHERE id IN (?2, ?3)",
                params![
                    now_ms,
                    open.id.to_string(),
                    bounded_with_fact.id.to_string()
                ],
            )?;
            Ok(())
        })
        .unwrap();

    let scheduled = store.schedule_due_coverage_rechecks(now_ms, 10).unwrap();
    // Only `bounded_with_fact` is newly inserted; `open` uses ON CONFLICT DO NOTHING.
    assert_eq!(scheduled, 1);
    assert_eq!(pending_recheck_row(&store, open.id).unwrap(), existing);
    assert!(pending_recheck_row(&store, bounded_with_fact.id).is_some());
    assert_eq!(
        coverage_due_ms(&store, open.id),
        Some(now_ms.saturating_add(1800 * 1_000))
    );
    assert_eq!(
        coverage_due_ms(&store, bounded_with_fact.id),
        Some(now_ms.saturating_add(1800 * 1_000))
    );
    assert_eq!(
        store.subscribe_policy_revision(open.id).unwrap(),
        open_policy_before
    );

    // Deleting the last fact clears coverage_due_ms on bounded TV.
    store
        .delete_subscribe_facts_for_seasons(bounded_with_fact.id, &[1])
        .unwrap();
    assert!(coverage_due_ms(&store, bounded_with_fact.id).is_none());

    // Leaving completed clears coverage_due_ms.
    let mut paused = open.clone();
    paused.tracking_state = "paused".into();
    store.update_subscribe(&paused).unwrap();
    assert!(coverage_due_ms(&store, open.id).is_none());
}

#[test]
fn restore_published_unit_clears_only_matching_scope_and_bumps_generation() {
    let (dir, store, media_a, lib_a, file) = setup_tv_fixture();
    let media_b = new_media(&store, "Other");
    let lib_b_root = dir.path().join("tv-b");
    std::fs::create_dir_all(&lib_b_root).unwrap();
    let lib_b: LibraryId = store
        .create_library(
            MediaKind::Tv,
            "TV-B",
            &[lib_b_root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap()
        .id
        .parse()
        .unwrap();
    let path_str = file.path.display().to_string();
    let alias = format!(
        "{}/./{}",
        file.path.parent().unwrap().display(),
        file.path.file_name().unwrap().to_string_lossy()
    );

    store
        .with_library_write(|db| {
            record_units_in_tx(
                db.library,
                file.file_id,
                media_a,
                lib_a,
                1,
                &path_str,
                &[(1, 1), (1, 2)],
                true,
            )?;
            record_units_in_tx(
                db.library,
                file.file_id,
                media_b,
                lib_a,
                1,
                &path_str,
                &[(1, 1)],
                true,
            )?;
            record_units_in_tx(
                db.library,
                file.file_id,
                media_a,
                lib_b,
                1,
                &path_str,
                &[(1, 1)],
                true,
            )?;
            let coverage = crate::path_registration_reviews::PublishedCoverage {
                file_id: file.file_id,
                media_id: media_a,
                library_id: lib_a,
                units: vec![UnitKey::new(1, 1)],
            };
            crate::path_registration_reviews::record_in_tx(db.library, &alias, Some(&coverage))?;
            Ok(())
        })
        .unwrap();

    let rows: Vec<(String, String, i64, i64, i64, i64)> = store
        .with_read(crate::Db::Library, |db| {
            let mut stmt = db.prepare(
                "SELECT media_id, library_id, season, episode, exclude_saved_path, generation
                   FROM pending_subscribe_coverage_reviews
                  ORDER BY media_id, library_id, season, episode",
            )?;
            let out = stmt
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                })?
                .collect::<rusqlite::Result<_>>()?;
            Ok(out)
        })
        .unwrap();
    assert_eq!(rows.len(), 4);
    for (mid, lid, s, e, exclude, generation) in rows {
        if mid == media_a.to_string() && lid == lib_a.to_string() && s == 1 && e == 1 {
            assert_eq!(exclude, 0);
            assert_eq!(generation, 2);
        } else {
            assert_eq!(exclude, 1);
            assert_eq!(generation, 1);
        }
    }
}

#[test]
fn move_file_ownership_refreshes_path_registration_only_for_published_files() {
    let (_dir, store, media_a, lib_a, file) = setup_tv_fixture();
    let media_b = new_media(&store, "Target");
    let path_key = store.recorded_path_key(&file.path.display().to_string());

    // 1. Published file -> refreshed with PublishedCoverage pointing to media_b.
    store
        .with_library_write(|db| {
            let tx = crate::write_tx(db.library)?;
            crate::library_write::reassign::move_file_ownership(&tx, file.file_id, media_b)?;
            crate::library_write::reduce_library_media(&tx, lib_a, media_a)?;
            crate::library_write::reduce_library_media(&tx, lib_a, media_b)?;
            tx.commit()?;
            Ok(())
        })
        .unwrap();
    let reviews = store.due_path_registration_reviews(i64::MAX, 10).unwrap();
    let review = reviews.iter().find(|r| r.path_key == path_key).unwrap();
    let cov = review.published_coverage.as_ref().unwrap();
    assert_eq!(cov.media_id, media_b);
    assert_eq!(cov.library_id, lib_a);
    assert_eq!(cov.units, vec![UnitKey::new(1, 1)]);

    // 2. Non-published file (e.g. rebind_scanned_ledger) -> supersedes snapshot with None.
    let gen_before = review.generation;
    store
        .with_library_write(|db| {
            let tx = crate::write_tx(db.library)?;
            tx.execute(
                "UPDATE library_files SET publication_state = 'pending' WHERE file_id = ?1",
                [file.file_id.to_string()],
            )?;
            crate::library_write::reassign::move_file_ownership(&tx, file.file_id, media_a)?;
            crate::library_write::reduce_library_media(&tx, lib_a, media_b)?;
            crate::library_write::reduce_library_media(&tx, lib_a, media_a)?;
            tx.commit()?;
            Ok(())
        })
        .unwrap();
    let reviews = store.due_path_registration_reviews(i64::MAX, 10).unwrap();
    let review = reviews.iter().find(|r| r.path_key == path_key).unwrap();
    assert!(review.generation > gen_before);
    assert!(
        review.published_coverage.is_none(),
        "unpublished file must not assert PublishedCoverage on ownership move"
    );
}
