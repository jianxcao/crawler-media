use domain::MediaKind;
use rusqlite::Connection;
use store::Store;

#[test]
fn opening_after_a_failed_default_root_insert_retries_the_whole_new_kind() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    drop(Store::open(&data).unwrap());
    let db = Connection::open(data.join("library.db")).unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         DELETE FROM library_roots WHERE library_id IN
             (SELECT library_id FROM libraries WHERE kind='tv');
         DELETE FROM libraries WHERE kind='tv';
         CREATE TRIGGER fail_seed_root BEFORE INSERT ON library_roots
         WHEN (SELECT kind FROM libraries WHERE library_id=NEW.library_id)='tv'
         BEGIN SELECT RAISE(ABORT, 'injected root failure'); END;",
    )
    .unwrap();

    assert!(Store::open(&data).is_err());
    let partial_libraries: i64 = db
        .query_row("SELECT count(*) FROM libraries WHERE kind='tv'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        partial_libraries, 0,
        "a rejected default root must roll back its Library"
    );

    db.execute_batch("DROP TRIGGER fail_seed_root;").unwrap();
    let store = Store::open(&data).unwrap();
    let library = store.default_library(MediaKind::Tv).unwrap().unwrap();
    assert_eq!(library.root_paths, vec![data.join("library/tv")]);
    let before = store.list_library_roots().unwrap();
    drop(store);
    assert_eq!(
        Store::open(&data).unwrap().list_library_roots().unwrap(),
        before
    );
}

#[test]
fn reopening_uses_a_real_filter_and_preserves_an_existing_selection() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let first = store.list_filters().unwrap().remove(0).id;
    store.delete_setting("default_filter_id").unwrap();
    drop(store);
    let store = Store::open(dir.path()).unwrap();
    assert_eq!(store.get_setting("default_filter_id").unwrap(), Some(first.to_string()));
    let chosen = domain::FilterId::new();
    store.insert_filter(&domain::Filter::new(chosen, "my filter", vec![])).unwrap();
    store.put_setting("default_filter_id", &chosen.to_string()).unwrap();
    drop(store);
    let store = Store::open(dir.path()).unwrap();
    assert_eq!(store.get_setting("default_filter_id").unwrap(), Some(chosen.to_string()));
    store.put_setting("default_filter_id", &domain::FilterId::new().to_string()).unwrap();
    drop(store);
    let store = Store::open(dir.path()).unwrap();
    let repaired = store.get_setting("default_filter_id").unwrap().unwrap();
    assert!(store.list_filters().unwrap().iter().any(|filter| filter.id.to_string()==repaired));
    assert_eq!(store.list_filters().unwrap().len(), 2);
}

#[test]
fn default_filter_and_setting_roll_back_together_on_startup_failure() {
    let dir = tempfile::tempdir().unwrap();
    drop(Store::open(dir.path()).unwrap());
    let db = Connection::open(dir.path().join("app.db")).unwrap();
    db.execute_batch("DELETE FROM filters; DELETE FROM settings WHERE key='default_filter_id';
        CREATE TRIGGER fail_filter_setting BEFORE INSERT ON settings WHEN NEW.key='default_filter_id'
        BEGIN SELECT RAISE(ABORT,'injected setting failure'); END;").unwrap();
    assert!(Store::open(dir.path()).is_err());
    let count: i64 = db.query_row("SELECT count(*) FROM filters",[],|r|r.get(0)).unwrap();
    assert_eq!(count,0,"failed startup committed an unreferenced Filter");
    db.execute_batch("DROP TRIGGER fail_filter_setting").unwrap();
    let store = Store::open(dir.path()).unwrap();
    let filters = store.list_filters().unwrap();
    assert_eq!(filters.len(), 1);
    assert_eq!(store.get_setting("default_filter_id").unwrap(),Some(filters[0].id.to_string()));
}

#[test]
fn pre_claim_revision_library_layout_is_rejected_without_modification() {
    let dir = tempfile::tempdir().unwrap();
    drop(Store::open(dir.path()).unwrap());
    let db = Connection::open(dir.path().join("library.db")).unwrap();
    db.pragma_update(None, "user_version", 8).unwrap();
    assert!(matches!(Store::open(dir.path()), Err(store::StoreError::LayoutMismatch(_))));
    assert_eq!(db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0)).unwrap(),8);
}
