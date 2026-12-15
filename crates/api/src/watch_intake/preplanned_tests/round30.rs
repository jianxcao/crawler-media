use super::*;
use std::fs;
use std::os::unix::fs::symlink;

const NAME: &str = "The.Matrix.1999.2160p.BluRay.mkv";
const BYTES: &[u8] = b"verified Watch source bytes";

fn in_root_alias(root: &std::path::Path) -> PathBuf {
    let physical = root.join("real");
    fs::create_dir_all(&physical).unwrap();
    symlink(physical, root.join("alias")).unwrap();
    root.join("alias")
}

#[test]
fn round30_watch_reuses_in_root_directory_alias() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, intake, root) = intake_fixture(tmp.path());
    in_root_alias(&root);
    let input = intake.join("alias").join(NAME);
    fs::create_dir_all(input.parent().unwrap()).unwrap();
    fs::write(&input, BYTES).unwrap();

    run(&state).unwrap();
    let physical = root.join("real").join(NAME);
    assert_eq!(fs::read(&physical).unwrap(), BYTES);
    let store = state.store.as_ref();
    let rows = store.list_file_coverage().unwrap();
    assert_eq!(rows.len(), 1);
    let receipt = rows[0].file.file_id;
    assert_eq!(completed_watch_event_count(store), 1);
    drop(state);

    let (state, _, _) = intake_fixture(tmp.path());
    run(&state).expect("the same in-root directory must replay the published Watch receipt");
    let store = state.store.as_ref();
    let rows = store.list_file_coverage().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].file.file_id, receipt);
    assert_eq!(rows[0].file.path, physical);
    assert_eq!(rows[0].file.publication, domain::FilePublication::Published);
    assert_eq!(completed_watch_event_count(store), 1);
    assert_eq!(fs::read(&input).unwrap(), BYTES);
}

#[test]
fn round30_watch_recovers_placed_hook_destination_through_in_root_alias() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, intake, root) = intake_fixture(tmp.path());
    let alias = in_root_alias(&root).join(NAME);
    let physical = root.join("real").join(NAME);
    let input = intake.join(NAME);
    fs::write(&input, BYTES).unwrap();
    let store = state.store.as_ref();
    store
        .with_writer(store::Db::Library, |db| {
            db.execute_batch(
                "CREATE TEMP TRIGGER interrupt_watch_alias_publication
                   BEFORE UPDATE ON library_files
                   WHEN NEW.publication_state = 'published'
                   BEGIN SELECT RAISE(ABORT, 'test interrupted alias publication'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    let plan = prepare_intake_with_rename(&state, |_| alias.clone())
        .unwrap()
        .unwrap();
    let error = run_prepared_intake(&state, plan).unwrap_err();
    assert!(
        error.contains("test interrupted alias publication"),
        "{error}"
    );
    assert_eq!(fs::read(&physical).unwrap(), BYTES);
    let rows = store.list_file_coverage().unwrap();
    assert_eq!(rows.len(), 1);
    let reserved = rows[0].file.file_id;
    assert_eq!(rows[0].file.publication, domain::FilePublication::Pending);
    assert_eq!(completed_watch_event_count(store), 0);
    drop(state);

    let (state, _, _) = intake_fixture(tmp.path());
    run(&state).expect("the same in-root directory must recover the Watch placement");
    let store = state.store.as_ref();
    let file = store.file_coverage_by_id(reserved).unwrap().unwrap().file;
    assert_eq!(file.path, physical);
    assert_eq!(file.publication, domain::FilePublication::Published);
    assert_eq!(store.list_file_coverage().unwrap().len(), 1);
    assert_eq!(completed_watch_event_count(store), 1);
    assert_eq!(fs::read(&input).unwrap(), BYTES);
}

#[test]
fn round30_watch_replay_keeps_its_destination_after_a_same_root_alias_update() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, intake, root) = intake_fixture(tmp.path());
    let alias = in_root_alias(&root);
    let physical = root.join("real").join(NAME);
    let input = intake.join("alias").join(NAME);
    fs::create_dir_all(input.parent().unwrap()).unwrap();
    fs::write(&input, BYTES).unwrap();
    run(&state).unwrap();
    let id = state.store.as_ref().list_file_coverage().unwrap()[0]
        .file
        .file_id;
    drop(state);

    let new_directory = root.join("updated");
    fs::create_dir_all(&new_directory).unwrap();
    let existing = new_directory.join(NAME);
    fs::write(&existing, b"existing file in another directory").unwrap();
    fs::remove_file(alias.as_path()).unwrap();
    symlink(&new_directory, alias).unwrap();

    let (state, _, _) = intake_fixture(tmp.path());
    run(&state).unwrap();
    let store = state.store.as_ref();
    let rows = store.list_file_coverage().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].file.file_id, id);
    assert_eq!(rows[0].file.path, physical);
    assert_eq!(completed_watch_event_count(store), 1);
    assert_eq!(fs::read(&physical).unwrap(), BYTES);
    assert_eq!(
        fs::read(&existing).unwrap(),
        b"existing file in another directory"
    );
}

#[test]
fn round30_watch_deduplicates_aliases_to_the_same_in_root_destination() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, intake, root) = intake_fixture(tmp.path());
    in_root_alias(&root);
    let physical_dir = root.join("real");
    symlink(&physical_dir, root.join("another-alias")).unwrap();
    let first = intake.join("alias").join(NAME);
    let second = intake.join("another-alias").join(NAME);
    for (path, bytes) in [
        (&first, BYTES),
        (&second, b"second Watch source".as_slice()),
    ] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    let error = run(&state).unwrap_err();
    assert!(error.contains("Watch intake 同批次目标重复"), "{error}");
    let store = state.store.as_ref();
    let rows = store.list_file_coverage().unwrap();
    assert_eq!(rows.len(), 1);
    let physical = physical_dir.join(NAME);
    assert_eq!(rows[0].file.path, physical);
    assert_eq!(rows[0].file.publication, domain::FilePublication::Published);
    assert_eq!(completed_watch_event_count(store), 1);
    let placed = fs::read(physical).unwrap();
    assert!(placed == BYTES || placed == b"second Watch source");
    assert_eq!(fs::read(first).unwrap(), BYTES);
    assert_eq!(fs::read(second).unwrap(), b"second Watch source");
}

#[test]
fn round30_watch_accepts_an_aliased_library_root_and_creates_missing_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, intake, _) = intake_fixture(tmp.path());
    let root = tmp.path().join("new-library-root");
    in_root_alias(&root);
    let configured = tmp.path().join("configured-root");
    symlink(&root, &configured).unwrap();
    let store = state.store.as_ref();
    let movie = store.default_library(MediaKind::Movie).unwrap().unwrap();
    let updated = store
        .update_library(&movie.id, None, Some(&[configured.to_str().unwrap()]), None)
        .unwrap();
    assert_eq!(updated.root_paths, vec![configured.clone()]);
    let input = intake.join("alias").join("new").join("nested").join(NAME);
    fs::create_dir_all(input.parent().unwrap()).unwrap();
    fs::write(&input, BYTES).unwrap();
    let planned_relative = PathBuf::from("real").join("new").join("nested").join(NAME);

    run(&state).unwrap();
    run(&state).unwrap();
    let rows = store.list_file_coverage().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].file.path, configured.join(&planned_relative));
    assert_eq!(rows[0].file.publication, domain::FilePublication::Published);
    assert_eq!(completed_watch_event_count(store), 1);
    assert_eq!(fs::read(root.join(planned_relative)).unwrap(), BYTES);
    assert_eq!(fs::read(input).unwrap(), BYTES);
}
