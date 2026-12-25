//! R19: combined roots+locale changes and root passes that own rows with no file.

use std::path::{Path, PathBuf};

use domain::MediaKind;
use store::Store;
use store::library_operations::LibraryReconfiguration;

mod conflicts {
    use super::*;

    fn library(store: &Store, root: &Path, name: &str) -> store::Library {
        std::fs::create_dir_all(root).unwrap();
        store
            .create_library(
                MediaKind::Movie,
                name,
                &[root.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap()
    }

    fn request(
        store: &Store,
        library: &str,
        root: &Path,
        operation: &str,
    ) -> LibraryReconfiguration {
        LibraryReconfiguration {
            operation_id: operation.into(),
            library_id: library.parse().unwrap(),
            expected_revision: store.library_config_revision(library).unwrap(),
            root_paths: Some(vec![root.into()]),
            display_locale: None,
        }
    }

    #[test]
    fn conflicting_root_is_rejected_before_freeze() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let store = Store::open(temp.path().join("data")).unwrap();
        let a = library(&store, &temp.path().join("a"), "A");
        let b = library(&store, &temp.path().join("b"), "B");
        let revision = store.library_config_revision(&a.id).unwrap();
        let prepared = request(&store, &a.id, &b.root_paths[0], "root-conflict")
            .prepare()
            .unwrap();

        let result = store.begin_library_reconfiguration_prepared(&prepared, 1_000);

        assert!(
            matches!(result, Err(store::StoreError::Conflict(_))),
            "{result:?}"
        );
        assert_eq!(store.library_lifecycle_state(&a.id).unwrap(), "ready");
        assert_eq!(store.library_config_revision(&a.id).unwrap(), revision);
        assert!(store.active_library_operation(&a.id).unwrap().is_none());
        assert_eq!(
            store.get_library(&b.id).unwrap().unwrap().root_paths,
            b.root_paths
        );
    }

    #[test]
    fn pending_and_failed_roots_reserve_keys_across_all_writes_and_restart() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let data = temp.path().join("data");
        let store = Store::open(&data).unwrap();
        let a = library(&store, &temp.path().join("a"), "A");
        let b = library(&store, &temp.path().join("b"), "B");
        let target = temp.path().join("target");
        std::fs::create_dir_all(&target).unwrap();
        store
            .begin_library_reconfiguration(&request(&store, &a.id, &target, "reserved"), 1)
            .unwrap();
        assert_reservation(&store, &b.id, &target);
        assert!(
            store
                .fail_library_operation_if_owned("reserved", "interrupted", 2)
                .unwrap()
        );
        assert_reservation(&store, &b.id, &target);
        drop(store);
        let store = Store::open(&data).unwrap();
        assert_reservation(&store, &b.id, &target);
        assert_eq!(
            store
                .advance_library_operation("reserved", 3, 100)
                .unwrap()
                .state,
            "succeeded"
        );
        // The old root is released only after its owner has committed the replacement.
        library(&store, &a.root_paths[0], "Released");
    }

    fn assert_reservation(store: &Store, other: &str, target: &Path) {
        let name = store.get_library(other).unwrap().unwrap().name;
        let roots = [target.to_str().unwrap()];
        assert!(matches!(
            store.create_library(MediaKind::Movie, "Rejected", &roots, "everyone", true, &[]),
            Err(store::StoreError::Conflict(_))
        ));
        assert!(
            !store
                .list_libraries()
                .unwrap()
                .iter()
                .any(|library| library.name == "Rejected")
        );
        assert!(matches!(
            store.insert_library_root(MediaKind::Movie, roots[0]),
            Err(store::StoreError::Conflict(_))
        ));
        assert!(matches!(
            store.update_library_full(other, Some("Rejected"), Some(&roots), None, None, None),
            Err(store::StoreError::Conflict(_))
        ));
        assert_eq!(store.get_library(other).unwrap().unwrap().name, name);
        let result =
            store.begin_library_reconfiguration(&request(store, other, target, "loser"), 3);
        assert!(
            matches!(result, Err(store::StoreError::Conflict(_))),
            "{result:?}"
        );
        assert_eq!(store.library_lifecycle_state(other).unwrap(), "ready");
    }

    struct RendezvousState {
        arrived: usize,
        aborted: bool,
    }

    struct BoundedRendezvous {
        parties: usize,
        state: std::sync::Mutex<RendezvousState>,
        changed: std::sync::Condvar,
    }

    struct RendezvousGuard {
        rendezvous: std::sync::Arc<BoundedRendezvous>,
        armed: bool,
    }

    impl RendezvousGuard {
        fn disarm(&mut self) {
            self.armed = false;
        }
    }

    impl Drop for RendezvousGuard {
        fn drop(&mut self) {
            if self.armed {
                let mut guard = self
                    .rendezvous
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.aborted = true;
                self.rendezvous.changed.notify_all();
            }
        }
    }

    impl BoundedRendezvous {
        fn new(parties: usize) -> std::sync::Arc<Self> {
            std::sync::Arc::new(Self {
                parties,
                state: std::sync::Mutex::new(RendezvousState {
                    arrived: 0,
                    aborted: false,
                }),
                changed: std::sync::Condvar::new(),
            })
        }

        fn guard(self: &std::sync::Arc<Self>) -> RendezvousGuard {
            RendezvousGuard {
                rendezvous: self.clone(),
                armed: true,
            }
        }

        fn wait(&self) {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.aborted {
                drop(guard);
                panic!("rendezvous aborted");
            }
            guard.arrived += 1;
            if guard.arrived >= self.parties {
                self.changed.notify_all();
                return;
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while guard.arrived < self.parties && !guard.aborted {
                let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now())
                else {
                    guard.aborted = true;
                    self.changed.notify_all();
                    drop(guard);
                    panic!("rendezvous timed out");
                };
                let (next, timeout) = self
                    .changed
                    .wait_timeout(guard, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                guard = next;
                if timeout.timed_out() && guard.arrived < self.parties && !guard.aborted {
                    guard.aborted = true;
                    self.changed.notify_all();
                    drop(guard);
                    panic!("rendezvous timed out");
                }
            }
            if guard.aborted {
                drop(guard);
                panic!("rendezvous aborted");
            }
        }
    }

    #[test]
    fn concurrently_prepared_root_operations_have_one_owner() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let store = std::sync::Arc::new(Store::open(temp.path().join("data")).unwrap());
        let a = library(&store, &temp.path().join("a"), "A");
        let b = library(&store, &temp.path().join("b"), "B");
        let target = temp.path().join("target");
        let barrier = BoundedRendezvous::new(2);
        let threads = [a, b]
            .into_iter()
            .enumerate()
            .map(|(index, library)| {
                let prepared = request(&store, &library.id, &target, &format!("owner-{index}"))
                    .prepare()
                    .unwrap();
                let barrier = barrier.clone();
                let store = store.clone();
                std::thread::spawn(move || {
                    let mut guard = barrier.guard();
                    barrier.wait();
                    guard.disarm();
                    let result = store.begin_library_reconfiguration_prepared(&prepared, 1);
                    (library.id, result)
                })
            })
            .collect::<Vec<_>>();
        let results = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            results.iter().filter(|(_, result)| result.is_ok()).count(),
            1
        );
        let (loser, result) = results.iter().find(|(_, result)| result.is_err()).unwrap();
        assert!(matches!(result, Err(store::StoreError::Conflict(_))));
        assert_eq!(store.library_lifecycle_state(loser).unwrap(), "ready");
    }

    #[test]
    fn aliases_conflict_but_own_and_independent_nested_roots_are_allowed() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let store = Store::open(temp.path().join("data")).unwrap();
        let real = temp.path().join("real");
        let a = library(&store, &real, "A");
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let b = library(&store, &temp.path().join("b"), "B");
        assert!(matches!(
            store.begin_library_reconfiguration(
                &request(&store, &b.id, &alias, "alias-conflict"),
                1
            ),
            Err(store::StoreError::Conflict(_))
        ));
        store
            .begin_library_reconfiguration(&request(&store, &a.id, &alias, "own-alias"), 2)
            .unwrap();
        assert_eq!(
            store
                .advance_library_operation("own-alias", 3, 100)
                .unwrap()
                .state,
            "succeeded"
        );
        library(&store, &real.join("nested"), "Independent nested");
    }
}
mod retries {
    use super::*;
    use store::library_operations::RootOperationRetryError;

    fn fixture() -> (tempfile::TempDir, Store, store::Library) {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let store = Store::open(temp.path().join("data")).unwrap();
        let root = temp.path().join("a");
        std::fs::create_dir_all(&root).unwrap();
        let library = store
            .create_library(
                MediaKind::Movie,
                "A",
                &[root.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        (temp, store, library)
    }

    fn begin_failed(store: &Store, library: &store::Library) {
        store
            .begin_library_reconfiguration(
                &LibraryReconfiguration {
                    operation_id: "correctable".into(),
                    library_id: library.id.parse().unwrap(),
                    expected_revision: 0,
                    root_paths: Some(library.root_paths.clone()),
                    display_locale: Some("en-US".into()),
                },
                1,
            )
            .unwrap();
        assert!(
            store
                .fail_library_operation_if_owned("correctable", "interrupted", 2)
                .unwrap()
        );
    }

    fn stored_plan(temp: &tempfile::TempDir) -> (String, Option<String>) {
        rusqlite::Connection::open(temp.path().join("data/library.db"))
            .unwrap()
            .query_row(
                "SELECT plan_json,cursor_json FROM library_operations WHERE operation_id='correctable'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    }

    #[test]
    fn failed_conflicting_first_batch_can_replace_its_roots_and_finish_same_operation() {
        let (temp, store, a) = fixture();
        let b = store
            .create_library(
                MediaKind::Movie,
                "B",
                &[temp.path().join("b").to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        begin_failed(&store, &a);
        // Reproduce an operation accepted before root admission became transactional.
        let (json, _) = stored_plan(&temp);
        let mut plan: serde_json::Value = serde_json::from_str(&json).unwrap();
        plan["roots"] =
            serde_json::json!([{"display_path":b.root_paths[0], "path_key":b.root_paths[0]}]);
        let db = rusqlite::Connection::open(temp.path().join("data/library.db")).unwrap();
        db.execute("UPDATE library_operations SET plan_json=?1,state='frozen' WHERE operation_id='correctable'", [plan.to_string()]).unwrap();
        assert!(matches!(
            store.advance_library_operation("correctable", 3, 100),
            Err(store::StoreError::Conflict(_))
        ));
        assert!(
            store
                .library_operation_view("correctable")
                .unwrap()
                .unwrap()
                .cursor
                .is_none()
        );
        // B's committed ownership wins over the historical conflicting plan from A.
        store
            .begin_library_reconfiguration(
                &LibraryReconfiguration {
                    operation_id: "retaining-owner".into(),
                    library_id: b.id.parse().unwrap(),
                    expected_revision: 0,
                    root_paths: Some(b.root_paths.clone()),
                    display_locale: None,
                },
                4,
            )
            .unwrap();
        assert_eq!(
            store
                .advance_library_operation("retaining-owner", 5, 100)
                .unwrap()
                .state,
            "succeeded"
        );
        let roots =
            store::PreparedLibraryRoots::observe(&[a.root_paths[0].to_str().unwrap()]).unwrap();
        let view = store
            .replace_failed_roots_operation("correctable", 1, &roots, 6)
            .unwrap();
        assert_eq!(view.operation_id, "correctable");
        assert_eq!(view.state, "failed");
        assert_eq!(store.library_config_revision(&a.id).unwrap(), 1);
        assert_eq!(
            store
                .advance_library_operation("correctable", 7, 100)
                .unwrap()
                .state,
            "succeeded"
        );
        assert_eq!(store.library_lifecycle_state(&a.id).unwrap(), "ready");
        assert_eq!(
            store.get_library(&a.id).unwrap().unwrap().root_paths,
            a.root_paths
        );
        assert_eq!(
            store::library_query::details::library_display_locale(&store, a.id.parse().unwrap())
                .unwrap()
                .as_deref(),
            Some("en-US")
        );
    }

    #[test]
    fn rejected_replacement_preserves_plan_cursor_and_library_revision() {
        let (temp, store, a) = fixture();
        store
            .insert_unidentified(
                a.root_paths[0].join("unknown.mkv").display().to_string(),
                domain::Confidence::Low,
            )
            .unwrap();
        begin_failed(&store, &a);
        let covered =
            store::PreparedLibraryRoots::observe(&[a.root_paths[0].to_str().unwrap()]).unwrap();
        let outside = temp.path().join("outside");
        let uncovered = store::PreparedLibraryRoots::observe(&[outside.to_str().unwrap()]).unwrap();
        let before = stored_plan(&temp);
        assert!(matches!(
            store.replace_failed_roots_operation("correctable", 0, &covered, 3),
            Err(RootOperationRetryError::NotOwner)
        ));
        assert!(matches!(
            store.replace_failed_roots_operation("correctable", 1, &uncovered, 3),
            Err(RootOperationRetryError::Store(store::StoreError::Invalid(
                _
            )))
        ));
        assert_eq!(stored_plan(&temp), before);
        let db = rusqlite::Connection::open(temp.path().join("data/library.db")).unwrap();
        db.execute(
            "UPDATE library_operations SET cursor_json='{}' WHERE operation_id='correctable'",
            [],
        )
        .unwrap();
        let before = stored_plan(&temp);
        assert!(matches!(
            store.replace_failed_roots_operation("correctable", 1, &covered, 3),
            Err(RootOperationRetryError::NotReplannable)
        ));
        assert_eq!(stored_plan(&temp), before);
        assert_eq!(store.library_config_revision(&a.id).unwrap(), 1);
        // The persisted cursor still supports an ordinary retry.
        assert_eq!(
            store
                .advance_library_operation("correctable", 4, 100)
                .unwrap()
                .state,
            "succeeded"
        );
    }

    #[test]
    fn corrupt_reserved_plan_refuses_new_root_without_mutating_requesting_library() {
        let (temp, store, a) = fixture();
        begin_failed(&store, &a);
        let b = store
            .create_library(
                MediaKind::Movie,
                "B",
                &[temp.path().join("b").to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        let db = rusqlite::Connection::open(temp.path().join("data/library.db")).unwrap();
        db.execute(
            "UPDATE library_operations SET plan_json=?1 WHERE operation_id='correctable'",
            [r#"{"roots":"invalid root list"}"#],
        )
        .unwrap();
        let result = store.begin_library_reconfiguration(
            &LibraryReconfiguration {
                operation_id: "corrupt-reservation".into(),
                library_id: b.id.parse().unwrap(),
                expected_revision: 0,
                root_paths: Some(vec![temp.path().join("free")]),
                display_locale: None,
            },
            3,
        );
        assert!(
            matches!(result, Err(store::StoreError::Invalid(message)) if message.contains("correctable") && message.contains("plan"))
        );
        assert_eq!(store.library_lifecycle_state(&b.id).unwrap(), "ready");
        assert_eq!(store.library_config_revision(&b.id).unwrap(), 0);
        assert!(store.active_library_operation(&b.id).unwrap().is_none());
    }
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

/// R19: one PATCH that changes both roots and locale commits both; the locale is never
/// silently dropped because a roots branch ran. Empty roots are refused before freezing.
#[test]
fn roots_and_locale_commit_together() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let library = store
        .create_library(MediaKind::Tv, "TV", &["/tv"], "everyone", true, &[])
        .unwrap();
    let lib_id: domain::LibraryId = library.id.parse().unwrap();
    let requested_roots = vec![PathBuf::from("/tv"), PathBuf::from("/tv2")];

    let expected_revision = store.library_config_revision(&library.id).unwrap();
    let refused = store.begin_library_reconfiguration(
        &LibraryReconfiguration {
            operation_id: uuid::Uuid::new_v4().to_string(),
            library_id: lib_id,
            expected_revision,
            root_paths: Some(Vec::new()),
            display_locale: Some("en-US".into()),
        },
        1_000,
    );
    assert!(refused.is_err());
    assert_eq!(store.library_lifecycle_state(&library.id).unwrap(), "ready");

    let operation_id = uuid::Uuid::new_v4().to_string();
    store
        .begin_library_reconfiguration(
            &LibraryReconfiguration {
                operation_id: operation_id.clone(),
                library_id: lib_id,
                expected_revision,
                root_paths: Some(requested_roots.clone()),
                display_locale: Some("en-US".into()),
            },
            2_000,
        )
        .unwrap();
    let mut status = store
        .advance_library_operation(&operation_id, 2_100, 100)
        .unwrap();
    for step in 0..10 {
        if status.state == "succeeded" {
            break;
        }
        status = store
            .advance_library_operation(&operation_id, 2_200 + step, 100)
            .unwrap();
    }
    assert_eq!(status.state, "succeeded");
    let finished = store.get_library(&library.id).unwrap().unwrap();
    let finished_roots: Vec<PathBuf> = finished.root_paths.clone();
    assert_eq!(finished_roots, requested_roots);
    let finished_locale: String = rusqlite::Connection::open(tmp.path().join("library.db"))
        .unwrap()
        .query_row(
            "SELECT display_locale FROM libraries WHERE library_id = ?1",
            rusqlite::params![library.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(finished_locale, "en-US");
}

/// R19: an unidentified row with no file under it still moves to its new root.
#[test]
fn unidentified_rows_without_files_move_to_the_new_root() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let library = store
        .create_library(MediaKind::Tv, "TV", &["/tv"], "everyone", true, &[])
        .unwrap();
    let lib_id: domain::LibraryId = library.id.parse().unwrap();
    let old_root = root_id_of(&store, &library.id, Path::new("/tv"));
    let db = rusqlite::Connection::open(tmp.path().join("library.db")).unwrap();
    for path in ["/tv/anime/Unknown A", "/tv/anime/Unknown B", "/tv/Other"] {
        db.execute(
            "INSERT INTO unidentified (library_id, root_id, path, path_key, confidence, unidentified_id)
             VALUES (?1, ?2, ?3, ?3, 'low', ?3)",
            rusqlite::params![library.id, old_root, path],
        )
        .unwrap();
    }
    let operation_id = uuid::Uuid::new_v4().to_string();
    let requested = vec![PathBuf::from("/tv"), PathBuf::from("/tv/anime")];
    store
        .begin_library_reconfiguration(
            &LibraryReconfiguration {
                operation_id: operation_id.clone(),
                library_id: lib_id,
                expected_revision: store.library_config_revision(&library.id).unwrap(),
                root_paths: Some(requested),
                display_locale: None,
            },
            1_000,
        )
        .unwrap();
    let mut state = String::new();
    for step in 0..20 {
        state = store
            .advance_library_operation(&operation_id, 1_100 + step, 1)
            .unwrap()
            .state;
        if state == "succeeded" {
            break;
        }
    }
    assert_eq!(state, "succeeded");
    let anime = root_id_of(&store, &library.id, Path::new("/tv/anime"));
    let owner = |path: &str| -> String {
        db.query_row(
            "SELECT root_id FROM unidentified WHERE path = ?1",
            rusqlite::params![path],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(owner("/tv/anime/Unknown A"), anime);
    assert_eq!(owner("/tv/anime/Unknown B"), anime);
    assert_eq!(owner("/tv/Other"), old_root);
}

/// R19: a failed root batch rolls back, and retrying the same operation finishes it.
#[test]
fn failed_root_batch_retries_the_same_operation_to_success() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let library = store
        .create_library(MediaKind::Tv, "TV", &["/tv"], "everyone", true, &[])
        .unwrap();
    let lib_id: domain::LibraryId = library.id.parse().unwrap();
    let old_root = root_id_of(&store, &library.id, Path::new("/tv"));
    let db = rusqlite::Connection::open(tmp.path().join("library.db")).unwrap();
    db.execute(
        "INSERT INTO unidentified (library_id, root_id, path, path_key, confidence, unidentified_id)
         VALUES (?1, ?2, '/tv/anime/X', '/tv/anime/X', 'low', 'fixture-x')",
        rusqlite::params![library.id, old_root],
    )
    .unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_move BEFORE UPDATE OF root_id ON unidentified
         BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    )
    .unwrap();
    let operation_id = uuid::Uuid::new_v4().to_string();
    store
        .begin_library_reconfiguration(
            &LibraryReconfiguration {
                operation_id: operation_id.clone(),
                library_id: lib_id,
                expected_revision: store.library_config_revision(&library.id).unwrap(),
                root_paths: Some(vec![PathBuf::from("/tv"), PathBuf::from("/tv/anime")]),
                display_locale: Some("en-US".into()),
            },
            1_000,
        )
        .unwrap();
    assert!(
        store
            .advance_library_operation(&operation_id, 1_100, 10)
            .is_err()
    );
    assert_eq!(
        store.library_lifecycle_state(&library.id).unwrap(),
        "reindexing"
    );
    let locale_after_failure: String = db
        .query_row(
            "SELECT display_locale FROM libraries WHERE library_id = ?1",
            rusqlite::params![library.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_ne!(
        locale_after_failure, "en-US",
        "nothing of the failed batch commits"
    );

    db.execute_batch("DROP TRIGGER fail_move;").unwrap();
    let status = store
        .advance_library_operation(&operation_id, 1_200, 10)
        .unwrap();
    assert_eq!(status.state, "succeeded");
    assert_eq!(store.library_lifecycle_state(&library.id).unwrap(), "ready");
    let owner: String = db
        .query_row(
            "SELECT root_id FROM unidentified WHERE path = '/tv/anime/X'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        owner,
        root_id_of(&store, &library.id, Path::new("/tv/anime"))
    );
}

/// C08: a reconfiguration spelled through a symlink is compared on canonical keys and
/// component boundaries: the legal alias is accepted, rows move to the alias' nested
/// root, and the sibling `anime-x` is not mistaken for `anime`.
#[test]
fn symlinked_reconfiguration_compares_canonical_keys() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("real");
    std::fs::create_dir_all(real.join("anime")).unwrap();
    std::fs::create_dir_all(real.join("anime-x")).unwrap();
    let alias = tmp.path().join("alias");
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let data = tmp.path().join("data");
    let store = Store::open(&data).unwrap();
    let real_key = std::fs::canonicalize(&real).unwrap();
    let library = store
        .create_library(
            MediaKind::Tv,
            "TV",
            &[real_key.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let lib_id: domain::LibraryId = library.id.parse().unwrap();
    let old_root = root_id_of(&store, &library.id, &real_key);
    let db = rusqlite::Connection::open(data.join("library.db")).unwrap();
    let nested = format!("{}/anime/Unknown", real_key.display());
    let sibling = format!("{}/anime-x/Unknown", real_key.display());
    for path in [&nested, &sibling] {
        db.execute(
            "INSERT INTO unidentified (library_id, root_id, path, path_key, confidence, unidentified_id)
             VALUES (?1, ?2, ?3, ?3, 'low', ?3)",
            rusqlite::params![library.id, old_root, path],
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
                root_paths: Some(vec![alias.clone(), alias.join("anime")]),
                display_locale: None,
            },
            1_000,
        )
        .expect("a symlinked spelling of the covering root is legal");
    let mut state = String::new();
    for step in 0..20 {
        state = store
            .advance_library_operation(&operation_id, 1_100 + step, 1)
            .unwrap()
            .state;
        if state == "succeeded" {
            break;
        }
    }
    assert_eq!(state, "succeeded");
    let anime_root = root_id_of(&store, &library.id, &alias.join("anime"));
    let alias_root = root_id_of(&store, &library.id, &alias);
    let owner = |path: &str| -> String {
        db.query_row(
            "SELECT root_id FROM unidentified WHERE path = ?1",
            [path],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(owner(&nested), anime_root);
    assert_eq!(owner(&sibling), alias_root);
}

fn root_snapshot(store: &Store) -> Vec<(String, String, bool, i32, i64)> {
    store
        .list_library_roots()
        .unwrap()
        .into_iter()
        .map(|root| {
            (
                root.library_id.clone(),
                root.path.display().to_string(),
                root.is_default,
                root.sort_order,
                store.library_config_revision(&root.library_id).unwrap(),
            )
        })
        .collect()
}

/// F09: replacing the built-in root survives reopen. Seeding must not put it back.
#[test]
fn replaced_builtin_root_survives_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let store = Store::open(&data).unwrap();
    let movies = store
        .list_libraries()
        .unwrap()
        .into_iter()
        .find(|library| library.kind == MediaKind::Movie)
        .unwrap();
    let builtin = movies.root_paths[0].clone();
    let replacement = tmp.path().join("custom-movies");
    std::fs::create_dir_all(&replacement).unwrap();
    let revision = store.library_config_revision(&movies.id).unwrap();
    let operation = uuid::Uuid::new_v4().to_string();
    store
        .begin_library_reconfiguration(
            &LibraryReconfiguration {
                operation_id: operation.clone(),
                library_id: movies.id.parse().unwrap(),
                expected_revision: revision,
                root_paths: Some(vec![replacement.clone()]),
                display_locale: None,
            },
            1,
        )
        .unwrap();
    assert_eq!(
        store
            .advance_library_operation(&operation, 100, 2)
            .unwrap()
            .state,
        "succeeded"
    );
    let before = root_snapshot(&store);
    assert!(
        !before
            .iter()
            .any(|root| root.1 == builtin.display().to_string()),
        "the built-in root is gone before reopen"
    );
    drop(store);
    let reopened = Store::open(&data).unwrap();
    assert_eq!(root_snapshot(&reopened), before);
}
