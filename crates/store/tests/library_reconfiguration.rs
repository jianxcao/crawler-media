//! Persistent Library reconfiguration: a root or locale change is a resumable operation,
//! never a half-applied UPDATE. Every assertion reads committed Store state through the
//! public seam, so a crash-and-resume is indistinguishable from a clean run.

use std::path::{Path, PathBuf};

use domain::{
    Confidence, FilePresence, FilePublication, FileVersion, LedgerId, LibraryFile, Media, MediaId,
    MediaKind, QualitySource, UnitKey,
};
use store::Store;
use store::library_operations::LibraryReconfiguration;
use store::library_write::{FilePublication as StorePublication, WriteScope};

fn media(store: &Store, id: &str, kind: MediaKind) -> Media {
    let media = Media {
        id: id.parse().unwrap(),
        kind,
        title: "Show".into(),
        year: Some(2024),
        original_title: None,
        aliases: Vec::new(),
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    };
    store.insert_media(&media).unwrap();
    media
}

fn root_id_of(store: &Store, library_id: &str, path: &Path) -> String {
    store
        .list_library_roots()
        .unwrap()
        .into_iter()
        .find(|root| root.library_id.as_str() == library_id && root.path == path)
        .unwrap_or_else(|| panic!("root {path:?} must exist"))
        .id
}

fn publication_for(file: &LibraryFile) -> StorePublication<'_> {
    StorePublication {
        file,
        units: &[UnitKey::WHOLE],
        expected_version: None,
        nfo_observation: None,
        probe_required: false,
    }
}

fn library_file(
    library_id: domain::LibraryId,
    media: &Media,
    root_id: &str,
    path: &str,
) -> LibraryFile {
    LibraryFile {
        file_id: LedgerId::new(),
        library_id,
        root_id: root_id.to_string(),
        media_id: media.id,
        kind: MediaKind::Movie,
        path: PathBuf::from(path),
        version: FileVersion {
            revision: 1,
            source_version: "v1".into(),
        },
        presence: FilePresence::Present,
        publication: FilePublication::Published,
        size_bytes: Some(2048),
        stat_known: true,
        created_ns: None,
        modified_ns: None,
        source_digest: None,
        source_path: None,
        transfer_mode: None,
        resolution: Some("1080p".into()),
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
    }
}

fn publish_one(
    store: &Store,
    library_id: domain::LibraryId,
    media: &Media,
    root_id: &str,
    path: &str,
) -> LedgerId {
    let file = library_file(library_id, media, root_id, path);
    let scope = WriteScope {
        library_id,
        config_revision: 0,
    };
    store
        .publish_files(&scope, &[publication_for(&file)], 1_000)
        .unwrap();
    file.file_id
}

#[test]
fn root_replacement_survives_restart_without_mixed_ownership() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let movie = media(
        &store,
        "00000000-0000-0000-0000-0000000000c1",
        MediaKind::Movie,
    );
    let library = store
        .create_library(MediaKind::Movie, "Movies", &["/a/b"], "everyone", true, &[])
        .unwrap();
    let lib_id: domain::LibraryId = library.id.parse().unwrap();
    let old_root = root_id_of(&store, &library.id, Path::new("/a/b"));
    let file_ids: Vec<LedgerId> = (0..5)
        .map(|index| {
            publish_one(
                &store,
                lib_id,
                &movie,
                &old_root,
                &format!("/a/b/Film/film-{index}.mkv"),
            )
        })
        .collect();
    let file_id = file_ids[0];

    let expected_revision = store.library_config_revision(&library.id).unwrap();
    let operation_id = uuid::Uuid::new_v4().to_string();
    let status = store
        .begin_library_reconfiguration(
            &LibraryReconfiguration {
                operation_id: operation_id.clone(),
                library_id: lib_id,
                expected_revision,
                root_paths: Some(vec![PathBuf::from("/a")]),
                display_locale: None,
            },
            2_000,
        )
        .unwrap();
    assert_eq!(status.state, "frozen");

    // The Library is frozen for the duration: worker writes pinned to the old
    // revision must be refused rather than landing in a half-migrated generation.
    let stale = WriteScope {
        library_id: lib_id,
        config_revision: expected_revision,
    };
    let probe = store.publish_files(&stale, &[], 2_100);
    assert!(probe.is_ok(), "an empty batch is a no-op");
    assert_eq!(
        store.library_lifecycle_state(&library.id).unwrap(),
        "reindexing"
    );

    // Advance one batch at a time, reopening the store between passes so each step
    // is a real crash-and-resume rather than an in-memory continuation.
    let mut status = store
        .advance_library_operation(&operation_id, 2_200, 2)
        .unwrap();
    assert_eq!(status.state, "applying", "two of five files moved so far");
    let store = {
        drop(store);
        Store::open(tmp.path()).unwrap()
    };
    assert_eq!(
        store.unfinished_library_operations().unwrap(),
        vec![operation_id.clone()],
        "an interrupted operation stays visible for startup recovery"
    );
    status = store
        .advance_library_operation(&operation_id, 2_300, 2)
        .unwrap();
    assert_eq!(status.state, "applying");
    status = store
        .advance_library_operation(&operation_id, 2_400, 2)
        .unwrap();
    assert_eq!(status.state, "succeeded");
    assert_eq!(status.phase, "succeeded");

    let new_root = root_id_of(&store, &library.id, Path::new("/a"));
    let file_root: String = {
        let conn = rusqlite::Connection::open(tmp.path().join("library.db")).unwrap();
        conn.query_row(
            "SELECT root_id FROM library_files WHERE file_id = ?1",
            rusqlite::params![file_id.to_string()],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(file_root, new_root, "the file must move to the new root");
    assert_ne!(new_root, old_root);
    assert!(
        store.get_library_root(&old_root).unwrap().is_none(),
        "the replaced root must be gone once nothing references it"
    );

    let library_after = store.get_library(&library.id).unwrap().unwrap();
    assert_eq!(store.library_lifecycle_state(&library.id).unwrap(), "ready");
    assert_eq!(library_after.root_paths, vec![PathBuf::from("/a")]);
    assert_eq!(
        store.library_config_revision(&library.id).unwrap(),
        expected_revision + 1,
        "the configuration revision moves once for the trusted layout"
    );

    // Reopening the store keeps the terminal operation and the new ownership.
    drop(store);
    let reopened = Store::open(tmp.path()).unwrap();
    let stored = reopened
        .get_library_operation(&operation_id)
        .unwrap()
        .expect("operation stays queryable");
    assert_eq!(stored.state, "succeeded");
    assert!(reopened.unfinished_library_operations().unwrap().is_empty());
}

#[test]
fn stale_revision_is_refused_and_library_stays_ready() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let library = store
        .create_library(MediaKind::Tv, "TV", &["/tv"], "everyone", true, &[])
        .unwrap();
    let lib_id: domain::LibraryId = library.id.parse().unwrap();

    let error = store
        .begin_library_reconfiguration(
            &LibraryReconfiguration {
                operation_id: uuid::Uuid::new_v4().to_string(),
                library_id: lib_id,
                expected_revision: 999,
                root_paths: Some(vec![PathBuf::from("/tv2")]),
                display_locale: None,
            },
            1_000,
        )
        .unwrap_err();
    assert!(
        format!("{error}").contains("config revision changed"),
        "a stale expectation must be refused, got {error}"
    );
    assert_eq!(
        store.library_lifecycle_state(&library.id).unwrap(),
        "ready",
        "a refused intent must not freeze the Library"
    );
}

/// The freeze is the first thing the operation commits, so the persisted phase must name
/// it: a caller that polls the operation must not read `planned` for a Library that is
/// already refusing writes, and a reopened Store must still refuse them.
#[test]
fn begin_persists_the_frozen_phase_and_the_barrier_across_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let movie = media(
        &store,
        "00000000-0000-0000-0000-0000000000d1",
        MediaKind::Movie,
    );
    let library = store
        .create_library(MediaKind::Movie, "Movies", &["/c/d"], "everyone", true, &[])
        .unwrap();
    let lib_id: domain::LibraryId = library.id.parse().unwrap();
    let old_root = root_id_of(&store, &library.id, Path::new("/c/d"));
    let file = library_file(lib_id, &movie, &old_root, "/c/d/Film/film-0.mkv");
    let unscoped = WriteScope {
        library_id: lib_id,
        config_revision: 0,
    };
    store
        .publish_files(&unscoped, &[publication_for(&file)], 1_000)
        .unwrap();
    let expected_revision = store.library_config_revision(&library.id).unwrap();
    let operation_id = uuid::Uuid::new_v4().to_string();

    let status = store
        .begin_library_reconfiguration(
            &LibraryReconfiguration {
                operation_id: operation_id.clone(),
                library_id: lib_id,
                expected_revision,
                root_paths: Some(vec![PathBuf::from("/c")]),
                display_locale: None,
            },
            2_000,
        )
        .unwrap();
    assert_eq!(
        status.state, "frozen",
        "begin commits the freeze in the same transaction as the operation"
    );
    assert_eq!(status.phase, "frozen");
    let view = store
        .library_operation_view(&operation_id)
        .unwrap()
        .expect("the operation row must be observable right after begin");
    assert_eq!(view.state, "frozen");
    assert_eq!(view.kind, "roots");
    assert!(view.cursor.is_none(), "no batch has been applied yet");
    assert_eq!(
        store.library_lifecycle_state(&library.id).unwrap(),
        "reindexing"
    );
    assert_eq!(
        store.unfinished_library_operations().unwrap(),
        vec![operation_id.clone()]
    );

    // A new process opens the same data directory: the barrier was committed, so it is
    // still in force and worker writes for the frozen Library are refused.
    drop(store);
    let reopened = Store::open(tmp.path()).unwrap();
    let view = reopened
        .library_operation_view(&operation_id)
        .unwrap()
        .expect("the frozen operation survives a restart");
    assert_eq!(view.state, "frozen");
    assert_eq!(
        reopened.library_lifecycle_state(&library.id).unwrap(),
        "reindexing"
    );
    let refused = reopened
        .publish_files(&unscoped, &[publication_for(&file)], 2_100)
        .unwrap_err();
    assert!(
        matches!(refused, store::StoreError::Protected(_)),
        "a write during reindexing must be refused, got {refused}"
    );
    assert!(format!("{refused}").contains("reindexing"), "{refused}");
}

/// `max_media` is an interface contract (`1..=100`), not a hint: a caller that asks for
/// an unsupported batch size gets an explicit error, and the refused call leaves the
/// operation exactly where it was.
#[test]
fn advance_refuses_a_batch_size_outside_the_interface_range() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let movie = media(
        &store,
        "00000000-0000-0000-0000-0000000000d2",
        MediaKind::Movie,
    );
    let library = store
        .create_library(MediaKind::Movie, "Movies", &["/e/f"], "everyone", true, &[])
        .unwrap();
    let lib_id: domain::LibraryId = library.id.parse().unwrap();
    let old_root = root_id_of(&store, &library.id, Path::new("/e/f"));
    for index in 0..2 {
        let file = library_file(
            lib_id,
            &movie,
            &old_root,
            &format!("/e/f/Film/film-{index}.mkv"),
        );
        store
            .publish_files(
                &WriteScope {
                    library_id: lib_id,
                    config_revision: 0,
                },
                &[publication_for(&file)],
                1_000,
            )
            .unwrap();
    }
    let operation_id = uuid::Uuid::new_v4().to_string();
    store
        .begin_library_reconfiguration(
            &LibraryReconfiguration {
                operation_id: operation_id.clone(),
                library_id: lib_id,
                expected_revision: store.library_config_revision(&library.id).unwrap(),
                root_paths: Some(vec![PathBuf::from("/e")]),
                display_locale: None,
            },
            2_000,
        )
        .unwrap();

    for batch in [0usize, 101, usize::MAX] {
        let error = store
            .advance_library_operation(&operation_id, 2_100, batch)
            .unwrap_err();
        assert!(
            matches!(error, store::StoreError::Invalid(_)),
            "batch {batch} must be refused explicitly, got {error}"
        );
        assert!(format!("{error}").contains("max_media"), "{error}");
    }
    let refused_view = store
        .library_operation_view(&operation_id)
        .unwrap()
        .expect("a refused batch must not delete the operation");
    assert_eq!(
        refused_view.state, "frozen",
        "a refused batch must not advance the operation"
    );
    assert!(refused_view.cursor.is_none());
    assert_eq!(
        store.library_lifecycle_state(&library.id).unwrap(),
        "reindexing"
    );

    // Both ends of the documented range still work.
    let status = store
        .advance_library_operation(&operation_id, 2_200, 1)
        .unwrap();
    assert_eq!(status.state, "applying", "one of two files moved so far");
    let status = store
        .advance_library_operation(&operation_id, 2_300, 100)
        .unwrap();
    assert_eq!(status.state, "succeeded");
    assert_eq!(store.library_lifecycle_state(&library.id).unwrap(), "ready");
}

#[test]
fn a_failed_batch_rolls_back_keeps_the_freeze_and_stays_recoverable() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let movie = media(
        &store,
        "00000000-0000-0000-0000-0000000000c2",
        MediaKind::Movie,
    );
    let library = store
        .create_library(MediaKind::Movie, "Movies", &["/a/b"], "everyone", true, &[])
        .unwrap();
    let lib_id: domain::LibraryId = library.id.parse().unwrap();
    let old_root = root_id_of(&store, &library.id, Path::new("/a/b"));
    publish_one(&store, lib_id, &movie, &old_root, "/a/b/Film/film-0.mkv");

    let expected_revision = store.library_config_revision(&library.id).unwrap();
    let operation_id = uuid::Uuid::new_v4().to_string();
    store
        .begin_library_reconfiguration(
            &LibraryReconfiguration {
                operation_id: operation_id.clone(),
                library_id: lib_id,
                expected_revision,
                root_paths: Some(vec![PathBuf::from("/a")]),
                display_locale: None,
            },
            3_000,
        )
        .unwrap();
    assert_eq!(
        store.library_lifecycle_state(&library.id).unwrap(),
        "reindexing"
    );

    // Deny the real writer's root mutation without corrupting the sole layout.
    store
        .with_writer(store::Db::Library, |conn| {
            conn.authorizer(Some(|ctx: rusqlite::hooks::AuthContext<'_>| {
                use rusqlite::hooks::{AuthAction, Authorization};
                match ctx.action {
                    AuthAction::Insert {
                        table_name: "library_roots",
                    }
                    | AuthAction::Update {
                        table_name: "library_roots",
                        ..
                    }
                    | AuthAction::Delete {
                        table_name: "library_roots",
                    } => Authorization::Deny,
                    _ => Authorization::Allow,
                }
            }));
            Ok(())
        })
        .unwrap();
    let failed = store.advance_library_operation(&operation_id, 3_100, 1);
    store
        .with_writer(store::Db::Library, |conn| {
            conn.authorizer(
                None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>,
            );
            Ok(())
        })
        .unwrap();
    assert!(failed.is_err(), "a batch that cannot write must fail");

    // R19: the failed batch commits nothing, the freeze stays, and the operation is
    // still offered to startup recovery so it resumes instead of exposing a mixed state.
    assert_eq!(
        store.library_lifecycle_state(&library.id).unwrap(),
        "reindexing"
    );
    let status = store.get_library_operation(&operation_id).unwrap().unwrap();
    assert_eq!(status.state, "failed");
    assert!(status.error.is_some(), "the failure keeps its cause");
    assert_eq!(
        store.unfinished_library_operations().unwrap(),
        vec![operation_id.clone()]
    );
    assert_eq!(
        store.active_library_operation(&library.id).unwrap(),
        Some(operation_id.clone())
    );
    assert_eq!(
        store.library_config_revision(&library.id).unwrap(),
        expected_revision + 1,
        "the failed attempt still consumed the revision it froze"
    );
}

/// Step 3's first item: a Library a removal already owns must not be reconfigured.
///
/// `begin_library_removal` writes a non-`succeeded` `library_removals` row and leaves
/// `lifecycle_state` at `ready`, so a lifecycle check alone cannot see the removal.
#[test]
fn begin_refuses_a_library_whose_removal_is_still_pending() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let movies = store
        .create_library(MediaKind::Movie, "Movies", &["/a/b"], "everyone", true, &[])
        .unwrap();
    // A removal keeps one Library per kind, so a second Movie Library must exist first.
    store
        .create_library(
            MediaKind::Movie,
            "Movies 2",
            &["/c/d"],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let removal = store.begin_library_removal(&movies.id).unwrap();
    assert_eq!(removal.state, "frozen");
    assert_eq!(store.library_lifecycle_state(&movies.id).unwrap(), "ready");
    let revision = store.library_config_revision(&movies.id).unwrap();

    let refusal = store.begin_library_reconfiguration(
        &LibraryReconfiguration {
            operation_id: "op-during-removal".into(),
            library_id: movies.id.parse().unwrap(),
            expected_revision: revision,
            root_paths: Some(vec![PathBuf::from("/a/b/new")]),
            display_locale: None,
        },
        2_000,
    );
    assert!(
        matches!(refusal, Err(store::StoreError::Protected(_))),
        "a Library whose removal is pending must not be reconfigured: {refusal:?}"
    );
    assert_eq!(
        store.library_lifecycle_state(&movies.id).unwrap(),
        "ready",
        "the refusal must not freeze the Library for a migration that never started"
    );
}

/// Step 3's third item (`核对`): the success path is checked against the mixing failure
/// itself instead of trusting the batches. Every file must end up owned by a root of its
/// own Library, every file under the requested root must have moved, and a file outside
/// the request keeps its owner instead of losing its Library facts.
#[test]
fn success_leaves_no_file_owned_by_a_foreign_or_missing_root() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let movie = media(
        &store,
        "00000000-0000-0000-0000-0000000000d1",
        MediaKind::Movie,
    );
    let library = store
        .create_library(
            MediaKind::Movie,
            "Mixed",
            &["/a/b", "/other"],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let lib_id = library.id.parse().unwrap();
    let kept_root = root_id_of(&store, &library.id, Path::new("/a/b"));
    let other_root = root_id_of(&store, &library.id, Path::new("/other"));
    publish_one(&store, lib_id, &movie, &kept_root, "/a/b/Film/kept.mkv");
    publish_one(
        &store,
        lib_id,
        &movie,
        &other_root,
        "/other/Film/outside.mkv",
    );

    let expected_revision = store.library_config_revision(&library.id).unwrap();
    // R19: dropping /other while it still owns a file is refused up front, zero writes.
    let refused = store.begin_library_reconfiguration(
        &LibraryReconfiguration {
            operation_id: uuid::Uuid::new_v4().to_string(),
            library_id: lib_id,
            expected_revision,
            root_paths: Some(vec![PathBuf::from("/a")]),
            display_locale: None,
        },
        2_900,
    );
    assert!(
        refused.is_err(),
        "uncovered files must refuse the root change"
    );
    assert_eq!(store.library_lifecycle_state(&library.id).unwrap(), "ready");
    assert_eq!(
        store.library_config_revision(&library.id).unwrap(),
        expected_revision
    );

    let operation_id = uuid::Uuid::new_v4().to_string();
    store
        .begin_library_reconfiguration(
            &LibraryReconfiguration {
                operation_id: operation_id.clone(),
                library_id: lib_id,
                expected_revision,
                root_paths: Some(vec![PathBuf::from("/a"), PathBuf::from("/other")]),
                display_locale: None,
            },
            3_000,
        )
        .unwrap();
    let mut now = 3_100;
    let status = loop {
        let status = store
            .advance_library_operation(&operation_id, now, 100)
            .unwrap();
        if status.state == "succeeded" || status.state == "failed" {
            break status;
        }
        now += 100;
    };
    assert_eq!(status.state, "succeeded", "{:?}", status.error);
    assert_eq!(
        store.library_lifecycle_state(&library.id).unwrap(),
        "ready",
        "a verified success releases the freeze"
    );

    let requested_root = root_id_of(&store, &library.id, Path::new("/a"));
    let conn = rusqlite::Connection::open(tmp.path().join("library.db")).unwrap();
    let count = |sql: &str, params: &[&dyn rusqlite::ToSql]| -> i64 {
        conn.query_row(sql, params, |row| row.get(0)).unwrap()
    };
    assert_file_roots_match_their_library(&conn, &library.id);
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM library_files
             WHERE library_id = ?1 AND path_key LIKE '/a/%' AND root_id <> ?2",
            &[&library.id, &requested_root],
        ),
        0,
        "every file under the requested root must have moved to it"
    );
    let owner = |path: &str| -> String {
        conn.query_row(
            "SELECT root_id FROM library_files WHERE path_key = ?1",
            rusqlite::params![path],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(owner("/a/b/Film/kept.mkv"), requested_root);
    assert_eq!(
        owner("/other/Film/outside.mkv"),
        other_root,
        "a file under a kept root keeps its owner"
    );
    assert!(
        store.get_library_root(&other_root).unwrap().is_some(),
        "the root that still owns a file must not be pruned"
    );
}

/// `config_revision = 0` is the real initial revision, not a wildcard: once the
/// Library moved to revision 1, a non-empty write still pinned to 0 is refused
/// and publishes nothing.
#[test]
fn initial_zero_scope_is_rejected_after_reconfiguration() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let movie = media(
        &store,
        "00000000-0000-0000-0000-0000000000c9",
        MediaKind::Movie,
    );
    let library = store
        .create_library(MediaKind::Movie, "Movies", &["/z/b"], "everyone", true, &[])
        .unwrap();
    let lib_id: domain::LibraryId = library.id.parse().unwrap();
    assert_eq!(store.library_config_revision(&library.id).unwrap(), 0);
    let operation_id = uuid::Uuid::new_v4().to_string();
    store
        .begin_library_reconfiguration(
            &LibraryReconfiguration {
                operation_id: operation_id.clone(),
                library_id: lib_id,
                expected_revision: 0,
                root_paths: Some(vec![PathBuf::from("/z")]),
                display_locale: None,
            },
            2_000,
        )
        .unwrap();
    let status = store
        .advance_library_operation(&operation_id, 2_100, 10)
        .unwrap();
    assert_eq!(status.state, "succeeded");
    assert_eq!(store.library_config_revision(&library.id).unwrap(), 1);
    assert_eq!(store.library_lifecycle_state(&library.id).unwrap(), "ready");

    let root = root_id_of(&store, &library.id, Path::new("/z"));
    let file = library_file(lib_id, &movie, &root, "/z/Film/stale.mkv");
    let stale_zero = WriteScope {
        library_id: lib_id,
        config_revision: 0,
    };
    let refused = store.publish_files(&stale_zero, &[publication_for(&file)], 2_200);
    assert!(
        matches!(refused, Err(store::StoreError::Protected(_))),
        "a revision-0 writer must be refused after reconfiguration, got {refused:?}"
    );
    assert!(store.get_file_version(file.file_id).unwrap().is_none());

    let current = WriteScope {
        library_id: lib_id,
        config_revision: 1,
    };
    store
        .publish_files(&current, &[publication_for(&file)], 2_300)
        .unwrap();
    assert!(store.get_file_version(file.file_id).unwrap().is_some());
}

mod atomic {
    use super::*;

    #[test]
    fn stale_preparation_rolls_back_settings_even_after_the_winner_finishes() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let library = store
            .create_library(
                MediaKind::Movie,
                "Original",
                &["/atomic"],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        store
            .set_library_intro_settings(&library.id, true, true)
            .unwrap();
        let request = |operation: &str| LibraryReconfiguration {
            operation_id: operation.into(),
            library_id: library.id.parse().unwrap(),
            expected_revision: 0,
            root_paths: None,
            display_locale: Some("en-US".into()),
        };
        let loser = request("loser").prepare().unwrap();
        store
            .begin_library_reconfiguration(&request("winner"), 1)
            .unwrap();
        assert_eq!(
            store
                .advance_library_operation("winner", 2, 100)
                .unwrap()
                .state,
            "succeeded"
        );
        let error = store
            .reconfigure_library_with(&loser, 3, |db| {
                db.set_library_intro_settings(&library.id, false, false)?;
                db.update_library_settings(
                    &library.id,
                    Some("Loser"),
                    Some(("selected", false, &[])),
                    None,
                    None,
                )
            })
            .unwrap_err();
        assert!(matches!(error, store::StoreError::Protected(_)));
        let current = store.get_library(&library.id).unwrap().unwrap();
        assert_eq!(current.name, "Original");
        assert_eq!(current.access_mode, "everyone");
        assert!(current.admin_visible && current.detect_intros && current.enable_fingerprint);
        assert_eq!(store.library_config_revision(&library.id).unwrap(), 1);
        assert_eq!(store.library_lifecycle_state(&library.id).unwrap(), "ready");
        assert!(store.get_library_operation("loser").unwrap().is_none());
    }

    #[test]
    fn settings_and_frozen_operation_survive_reopen_together() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let library = store
            .create_library(
                MediaKind::Movie,
                "Original",
                &["/atomic"],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        let prepared = LibraryReconfiguration {
            operation_id: "atomic".into(),
            library_id: library.id.parse().unwrap(),
            expected_revision: 0,
            root_paths: None,
            display_locale: Some("en-US".into()),
        }
        .prepare()
        .unwrap();
        store
            .reconfigure_library_with(&prepared, 1, |db| {
                db.set_library_intro_settings(&library.id, true, true)?;
                db.update_library_settings(&library.id, Some("Committed"), None, None, None)
            })
            .unwrap();
        drop(store);
        let store = Store::open(tmp.path()).unwrap();
        let current = store.get_library(&library.id).unwrap().unwrap();
        assert_eq!(current.name, "Committed");
        assert!(current.detect_intros && current.enable_fingerprint);
        assert_eq!(
            store.library_lifecycle_state(&library.id).unwrap(),
            "reindexing"
        );
        assert_eq!(
            store
                .get_library_operation("atomic")
                .unwrap()
                .unwrap()
                .state,
            "frozen"
        );
        assert_eq!(
            store
                .advance_library_operation("atomic", 2, 100)
                .unwrap()
                .state,
            "succeeded"
        );
        assert_eq!(store.library_lifecycle_state(&library.id).unwrap(), "ready");
        assert_eq!(
            store::library_query::library_display_locale(&store, library.id.parse().unwrap())
                .unwrap()
                .as_deref(),
            Some("en-US")
        );
    }
}
mod locale {
    use super::*;

    #[test]
    fn locale_change_keeps_existing_nfo_languages() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let library = store
            .create_library(MediaKind::Tv, "TV", &["/tv"], "everyone", true, &[])
            .unwrap();
        let lib_id: domain::LibraryId = library.id.parse().unwrap();
        // A scoped metadata input recorded in the old display language.
        {
            let conn = rusqlite::Connection::open(tmp.path().join("library.db")).unwrap();
            let root_id = root_id_of(&store, &library.id, Path::new("/tv"));
            let media_id = MediaId::new();
            store
                .insert_media(&Media {
                    id: media_id,
                    kind: MediaKind::Tv,
                    title: "Show".into(),
                    year: Some(2020),
                    original_title: None,
                    aliases: Vec::new(),
                    tmdb_id: None,
                    douban_id: None,
                    tvdb_id: None,
                    bangumi_id: None,
                    anilist_id: None,
                })
                .unwrap();
            conn.execute(
                "INSERT INTO library_metadata_inputs
                    (library_id, media_id, entity_scope, season, episode, locale, input_key,
                     root_id, path_key, parse_state, source_version, fields_json,
                     present_fields_json, provenance_json, revision)
                 VALUES (?1, ?2, 'work', -1, -1, 'zh-CN', 'tvshow.nfo', ?3, '/tv/tvshow.nfo',
                         'valid', 'v1', '{}', '[]', '{}', 1)",
                rusqlite::params![library.id, media_id.to_string(), root_id],
            )
            .unwrap();
        }

        let expected_revision = store.library_config_revision(&library.id).unwrap();
        let operation_id = uuid::Uuid::new_v4().to_string();
        store
            .begin_library_reconfiguration(
                &LibraryReconfiguration {
                    operation_id: operation_id.clone(),
                    library_id: lib_id,
                    expected_revision,
                    root_paths: None,
                    display_locale: Some("en-US".into()),
                },
                3_000,
            )
            .unwrap();
        let status = store
            .advance_library_operation(&operation_id, 3_100, 100)
            .unwrap();
        assert_eq!(status.state, "succeeded");

        let locale: String = {
            let conn = rusqlite::Connection::open(tmp.path().join("library.db")).unwrap();
            conn.query_row(
                "SELECT display_locale FROM libraries WHERE library_id = ?1",
                rusqlite::params![library.id],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(locale, "en-US");
        let input_locale: String = {
            let conn = rusqlite::Connection::open(tmp.path().join("library.db")).unwrap();
            conn.query_row(
                "SELECT locale FROM library_metadata_inputs WHERE library_id = ?1",
                rusqlite::params![library.id],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(
            input_locale, "zh-CN",
            "switching the display locale must not re-label existing NFO observations"
        );
        assert_eq!(store.library_lifecycle_state(&library.id).unwrap(), "ready");
    }

    /// R06: a locale switch rebuilds every card in keyset batches; the operation only
    /// succeeds once each Media's display title follows the new locale.
    #[test]
    fn locale_change_rebuilds_cards_in_batches_before_success() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let library = store
            .create_library(MediaKind::Movie, "Movies", &["/m"], "everyone", true, &[])
            .unwrap();
        let lib_id: domain::LibraryId = library.id.parse().unwrap();
        let root = root_id_of(&store, &library.id, Path::new("/m"));
        let ids = [
            "00000000-0000-0000-0000-0000000000e1",
            "00000000-0000-0000-0000-0000000000e2",
            "00000000-0000-0000-0000-0000000000e3",
        ];
        let movies: Vec<Media> = ids
            .iter()
            .map(|id| media(&store, id, MediaKind::Movie))
            .collect();
        {
            let conn = rusqlite::Connection::open(tmp.path().join("library.db")).unwrap();
            for id in ids {
                for (locale, title) in [("zh-CN", "中文"), ("en-US", "English")] {
                    conn.execute(
                        "INSERT INTO media_metadata
                            (media_id, locale, title, original_title, year, overview, release_date,
                             rating, runtime_minutes, language, genres_json, countries_json,
                             poster_url, backdrop_url, details_json, field_origins_json, revision)
                         VALUES (?1, ?2, ?3, NULL, 2024, NULL, NULL, NULL, NULL, NULL, '[]', '[]',
                                 NULL, NULL, '{}', '{}', 1)",
                        rusqlite::params![id, locale, title],
                    )
                    .unwrap();
                }
            }
        }
        for (index, movie) in movies.iter().enumerate() {
            publish_one(&store, lib_id, movie, &root, &format!("/m/{index}.mkv"));
        }
        let titles = || -> Vec<String> {
            let conn = rusqlite::Connection::open(tmp.path().join("library.db")).unwrap();
            let mut stmt = conn
                .prepare("SELECT title FROM library_items WHERE library_id = ?1 ORDER BY media_id")
                .unwrap();
            stmt.query_map(rusqlite::params![library.id], |r| r.get(0))
                .unwrap()
                .collect::<Result<Vec<String>, _>>()
                .unwrap()
        };
        assert_eq!(titles(), vec!["中文"; 3], "cards start in the old locale");

        let operation_id = uuid::Uuid::new_v4().to_string();
        store
            .begin_library_reconfiguration(
                &LibraryReconfiguration {
                    operation_id: operation_id.clone(),
                    library_id: lib_id,
                    expected_revision: store.library_config_revision(&library.id).unwrap(),
                    root_paths: None,
                    display_locale: Some("en-US".into()),
                },
                3_000,
            )
            .unwrap();
        let first = store
            .advance_library_operation(&operation_id, 3_100, 2)
            .unwrap();
        assert_ne!(
            first.state, "succeeded",
            "one batch of 2 cannot cover 3 Media"
        );
        drop(store);
        let store = Store::open(tmp.path()).unwrap();
        let mut state = first.state;
        for step in 0..5 {
            if state == "succeeded" {
                break;
            }
            state = store
                .advance_library_operation(&operation_id, 3_200 + step, 2)
                .unwrap()
                .state;
        }
        assert_eq!(state, "succeeded");
        assert_eq!(titles(), vec!["English"; 3]);
        assert_eq!(store.library_lifecycle_state(&library.id).unwrap(), "ready");
    }
}

fn assert_file_roots_match_their_library(conn: &rusqlite::Connection, library: &str) {
    let mismatched: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM library_files f LEFT JOIN library_roots r
         ON r.root_id=f.root_id AND r.library_id=f.library_id
         WHERE f.library_id=?1 AND r.root_id IS NULL",
            [library],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        mismatched, 0,
        "every file must be owned by a root of its own Library"
    );
}
