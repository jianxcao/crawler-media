use store::Store;

#[test]
fn open_creates_four_sqlite_files() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    for name in ["app.db", "cache.db", "library.db", "subscribe.db"] {
        assert!(tmp.path().join(name).is_file(), "{name} should exist");
    }
    assert!(
        !tmp.path().join("catalog.db").exists(),
        "catalog.db should not exist"
    );
    let versions = store.schema_versions();
    assert_eq!(
        versions.iter().find(|(n, _)| *n == "app").unwrap().1,
        store::schema::layout::APP_USER_VERSION,
        "app schema version should match the current layout"
    );
    assert_eq!(
        versions.iter().find(|(n, _)| *n == "cache").unwrap().1,
        1,
        "cache schema version should be 1"
    );
    assert_eq!(
        versions.iter().find(|(n, _)| *n == "library").unwrap().1,
        store::schema::layout::LIBRARY_USER_VERSION,
        "library schema version should match the current layout"
    );
    assert_eq!(
        versions.iter().find(|(n, _)| *n == "subscribe").unwrap().1,
        store::schema::layout::SUBSCRIBE_USER_VERSION,
        "subscribe schema version should match the current definition"
    );
}
