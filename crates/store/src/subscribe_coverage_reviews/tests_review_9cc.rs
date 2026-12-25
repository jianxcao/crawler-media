use super::*;
use crate::Db;
use crate::test_support::{FixtureFile, publish_fixture_file};
use domain::{Media, UnitKey};

pub(super) fn drain_path_registration_reviews(store: &Store) {
    loop {
        let batch = store.due_path_registration_reviews(i64::MAX, 64).unwrap();
        if batch.is_empty() {
            break;
        }
        for review in batch {
            store
                .acknowledge_path_registration_review(&review.path_key, review.generation)
                .unwrap();
        }
    }
}

fn setup_two_media() -> (
    tempfile::TempDir,
    Store,
    LibraryId,
    MediaId,
    MediaId,
    std::path::PathBuf,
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
    let lib_id: LibraryId = lib.id.parse().unwrap();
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
    let a = insert("A");
    let b = insert("B");
    (dir, store, lib_id, a, b, root)
}

fn excluded_entries(
    store: &Store,
    media: MediaId,
    lib: LibraryId,
) -> HashSet<(SubscribeUnit, String)> {
    store
        .reclassified_subscribe_paths(media, &lib.to_string())
        .unwrap()
}

fn record_exclusion(
    store: &Store,
    file_id: LedgerId,
    media_id: MediaId,
    library_id: LibraryId,
    revision: i64,
    path: &str,
    unit: (i32, i32),
) {
    store
        .with_writer(Db::Library, |conn| {
            let tx = crate::write_tx(conn)?;
            record_units_in_tx(
                &tx,
                file_id,
                media_id,
                library_id,
                revision,
                path,
                &[unit],
                true,
            )?;
            tx.commit()?;
            Ok(())
        })
        .unwrap();
}

#[test]
fn review_9cc_reverse_merge_keeps_e02_and_other_library_exclusions() {
    let (dir, store, lib1_id, loser, survivor, root) = setup_two_media();
    let other_root = dir.path().join("tv-other");
    std::fs::create_dir_all(&other_root).unwrap();
    let other_lib = store
        .create_library(
            MediaKind::Tv,
            "TV Other",
            &[other_root.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap();
    let other_lib_id: LibraryId = other_lib.id.parse().unwrap();

    // Path republished on survivor as E02 must NOT clear S01E01 exclusion.
    let e02_path = root.join("republished.mkv");
    std::fs::write(&e02_path, b"v").unwrap();
    let e02_file = publish_fixture_file(
        &store,
        &FixtureFile {
            media_id: survivor,
            path: e02_path.display().to_string(),
            season: Some(1),
            episode: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    record_exclusion(
        &store,
        e02_file.file_id,
        loser,
        lib1_id,
        1,
        &e02_path.display().to_string(),
        (1, 1),
    );

    // Path published on survivor in other_lib must NOT clear lib1 exclusion.
    let lib2_path = other_root.join("other-lib.mkv");
    std::fs::write(&lib2_path, b"v").unwrap();
    let lib2_file = publish_fixture_file(
        &store,
        &FixtureFile {
            media_id: survivor,
            path: lib2_path.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(lib2_file.library_id, other_lib_id);
    record_exclusion(
        &store,
        lib2_file.file_id,
        loser,
        lib1_id,
        1,
        &lib2_path.display().to_string(),
        (1, 1),
    );

    let moved = store
        .with_writer(Db::Library, |conn| {
            let tx = crate::write_tx(conn)?;
            let n = move_media_batch_in_tx(&tx, survivor, loser)?;
            tx.commit()?;
            Ok(n)
        })
        .unwrap();
    assert_eq!(moved, 2);
    let excluded = excluded_entries(&store, survivor, lib1_id);
    assert_eq!(excluded.len(), 2);
}

#[test]
fn review_9cc_reverse_merge_pending_file_does_not_fallback_to_snapshot() {
    let (_dir, store, _lib_id, loser, survivor, root) = setup_two_media();
    let path = root.join("pending.mkv");
    std::fs::write(&path, b"v").unwrap();
    let file = publish_fixture_file(
        &store,
        &FixtureFile {
            media_id: survivor,
            path: path.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    // Leave pending_path_registration_reviews pointing at survivor while downgrading
    // the authoritative library_files row to 'pending'.
    store
        .with_writer(Db::Library, |conn| {
            let tx = crate::write_tx(conn)?;
            tx.execute(
                "UPDATE library_files SET publication_state = 'pending' WHERE file_id = ?1",
                [file.file_id.to_string()],
            )?;
            record_units_in_tx(
                &tx,
                file.file_id,
                loser,
                file.library_id,
                1,
                &path.display().to_string(),
                &[(1, 1)],
                true,
            )?;
            tx.commit()?;
            Ok(())
        })
        .unwrap();

    store
        .with_writer(Db::Library, |conn| {
            let tx = crate::write_tx(conn)?;
            assert_eq!(move_media_batch_in_tx(&tx, survivor, loser)?, 1);
            tx.commit()?;
            Ok(())
        })
        .unwrap();
    assert_eq!(excluded_entries(&store, survivor, file.library_id).len(), 1);
}

#[test]
fn review_9cc_reverse_merge_deleted_file_uses_snapshot_only_for_survivor() {
    let (_dir, store, _lib_id, loser, survivor, root) = setup_two_media();
    let p_survivor = root.join("deleted-survivor.mkv");
    let p_other = root.join("deleted-other.mkv");
    std::fs::write(&p_survivor, b"v").unwrap();
    std::fs::write(&p_other, b"v").unwrap();
    let other = MediaId::new();
    store
        .insert_media(&Media {
            id: other,
            kind: MediaKind::Tv,
            title: "Other".into(),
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

    let f_surv = publish_fixture_file(
        &store,
        &FixtureFile {
            media_id: survivor,
            path: p_survivor.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let f_other = publish_fixture_file(
        &store,
        &FixtureFile {
            media_id: other,
            path: p_other.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    record_exclusion(
        &store,
        f_surv.file_id,
        loser,
        f_surv.library_id,
        1,
        &p_survivor.display().to_string(),
        (1, 1),
    );
    record_exclusion(
        &store,
        f_other.file_id,
        loser,
        f_other.library_id,
        1,
        &p_other.display().to_string(),
        (1, 1),
    );
    // Delete both ledger rows and physical files; only pending_path_registration_reviews remain.
    store
        .delete_files(f_surv.library_id, &[f_surv.file_id, f_other.file_id])
        .unwrap();
    std::fs::remove_file(&p_survivor).unwrap();
    std::fs::remove_file(&p_other).unwrap();

    store
        .with_writer(Db::Library, |conn| {
            let tx = crate::write_tx(conn)?;
            assert_eq!(move_media_batch_in_tx(&tx, survivor, loser)?, 2);
            tx.commit()?;
            Ok(())
        })
        .unwrap();
    let excluded = excluded_entries(&store, survivor, f_surv.library_id);
    assert_eq!(excluded.len(), 1);
    let expected_key = store.recorded_path_key(&p_other.display().to_string());
    assert!(excluded.contains(&((Some(1), Some(1)), expected_key)));
}

#[test]
fn review_9cc_reverse_merge_cross_batch_reconciles_all_rows() {
    let (_dir, store, lib_id, loser, survivor, root) = setup_two_media();
    let mut paths = Vec::new();
    for i in 1..=70u32 {
        let path = root.join(format!("S01E{i:02}.mkv"));
        std::fs::write(&path, b"v").unwrap();
        let file = publish_fixture_file(
            &store,
            &FixtureFile {
                media_id: survivor,
                path: path.display().to_string(),
                season: Some(1),
                episode: Some(i),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(file.library_id, lib_id);
        let unit = UnitKey::new(1, i as i32);
        record_exclusion(
            &store,
            file.file_id,
            loser,
            lib_id,
            1,
            &path.display().to_string(),
            (unit.season, unit.episode),
        );
        paths.push(path);
    }
    let first = store
        .with_writer(Db::Library, |conn| {
            let tx = crate::write_tx(conn)?;
            let n = move_media_batch_in_tx(&tx, survivor, loser)?;
            tx.commit()?;
            Ok(n)
        })
        .unwrap();
    let second = store
        .with_writer(Db::Library, |conn| {
            let tx = crate::write_tx(conn)?;
            let n = move_media_batch_in_tx(&tx, survivor, loser)?;
            tx.commit()?;
            Ok(n)
        })
        .unwrap();
    assert_eq!((first, second), (64, 6));
    assert!(excluded_entries(&store, survivor, lib_id).is_empty());
    assert!(excluded_entries(&store, loser, lib_id).is_empty());
}
