use super::*;
use crate::test_support::{FixtureFile, publish_fixture_file};
use domain::{Media, MediaKind};
use std::path::PathBuf;

fn setup_pair() -> (tempfile::TempDir, Store, MediaId, MediaId, PathBuf) {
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
    let insert = |title: &str| {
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
    };
    let survivor = insert("Survivor");
    let loser = insert("Loser");
    (dir, store, survivor, loser, root)
}

#[test]
fn review_38_move_media_batch_updates_snapshot_bumps_gen_and_uses_index() {
    let (_dir, store, survivor, loser, root) = setup_pair();
    let path = root.join("S01E01-loser.mkv");
    std::fs::write(&path, b"video").unwrap();
    let file = publish_fixture_file(
        &store,
        &FixtureFile {
            media_id: loser,
            path: path.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let noop = store
        .with_writer(Db::Library, |conn| {
            let tx = crate::write_tx(conn)?;
            let n = move_media_batch_in_tx(&tx, loser, loser)?;
            tx.commit()?;
            Ok(n)
        })
        .unwrap();
    assert_eq!(noop, 0);

    // Record an exclusion row on survivor to verify restore_published_unit_in_tx runs.
    store
        .with_writer(Db::Library, |conn| {
            let tx = crate::write_tx(conn)?;
            crate::subscribe_coverage_reviews::record_units_in_tx(
                &tx,
                file.file_id,
                survivor,
                file.library_id,
                file.version.revision,
                &path.display().to_string(),
                &[(1, 1)],
                true,
            )?;
            tx.commit()?;
            Ok(())
        })
        .unwrap();

    // Verify query plan uses path_registration_review_media index.
    let plan: Vec<String> = store
        .with_read(Db::Library, |db| {
            let mut stmt = db.prepare(
                "EXPLAIN QUERY PLAN
                 SELECT path_key, path, generation, published_coverage_json
                   FROM pending_path_registration_reviews
                  WHERE published_coverage_json IS NOT NULL
                    AND json_extract(published_coverage_json, '$.media_id') = ?1
                  ORDER BY path_key ASC
                  LIMIT 64",
            )?;
            let rows = stmt.query_map([loser.to_string()], |r| r.get::<_, String>(3))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
        .unwrap();
    assert!(
        plan.iter()
            .any(|line| line.contains("path_registration_review_media")),
        "expected path_registration_review_media in query plan, got: {plan:?}"
    );

    let before = store.due_path_registration_reviews(i64::MAX, 10).unwrap()[0].clone();
    store
        .delete_files(file.library_id, &[file.file_id])
        .unwrap();
    let moved = store
        .with_writer(Db::Library, |conn| {
            let tx = crate::write_tx(conn)?;
            let n = move_media_batch_in_tx(&tx, survivor, loser)?;
            tx.commit()?;
            Ok(n)
        })
        .unwrap();
    assert_eq!(moved, 1);
    let after = store.due_path_registration_reviews(i64::MAX, 10).unwrap()[0].clone();
    assert_eq!(after.generation, before.generation + 1);
    assert_eq!(
        after.published_coverage,
        Some(PublishedCoverage {
            file_id: file.file_id,
            media_id: survivor,
            library_id: file.library_id,
            units: vec![UnitKey::new(1, 1)],
        })
    );
    assert!(
        !store
            .acknowledge_path_registration_review(&before.path_key, before.generation)
            .unwrap()
    );
    let excluded = store
        .reclassified_subscribe_paths(survivor, &file.library_id.to_string())
        .unwrap();
    assert!(excluded.is_empty(), "exclusion must be cleared after move");
}
