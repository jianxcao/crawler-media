use super::tests::EmptyFetcher;
use super::*;
use downloader::MemoryDownloader;
use indexer::RegistrySnapshot;
use std::sync::Arc;

#[cfg(unix)]
#[path = "preplanned_tests/round30.rs"]
mod round30;

impl crate::catalog::Catalog for EmptyFetcher {
    fn search_movie(&self, _: &str) -> Result<Vec<media::CatalogHit>, String> {
        Ok(vec![])
    }
    fn search_tv(&self, _: &str) -> Result<Vec<media::CatalogHit>, String> {
        Ok(vec![])
    }
    fn popular_movie(&self) -> Result<Vec<media::CatalogHit>, String> {
        Ok(vec![])
    }
    fn popular_tv(&self) -> Result<Vec<media::CatalogHit>, String> {
        Ok(vec![])
    }
    fn details(&self, _: MediaKind, _: &str) -> Result<Option<Media>, String> {
        Ok(None)
    }
}

fn intake_fixture(path: &std::path::Path) -> (ApiState, PathBuf, PathBuf) {
    let intake = path.join("intake");
    std::fs::create_dir_all(&intake).unwrap();
    let store = crate::Store::open(path.join("data")).unwrap();
    store.set_watch_intake(intake.to_str().unwrap()).unwrap();
    let default_root = store
        .default_library(MediaKind::Movie)
        .unwrap()
        .unwrap()
        .root_paths[0]
        .clone();
    let state = ApiState::new(
        store,
        "test-token".into(),
        RegistrySnapshot::builtin().unwrap(),
        Arc::new(EmptyFetcher),
        Arc::new(MemoryDownloader::new(path.join("stage"))),
    )
    .unwrap()
    .with_catalog(Arc::new(EmptyFetcher));
    (state, intake, default_root)
}

#[test]
fn intake_leaves_unplanned_arrivals_and_replaced_sources_for_the_next_round() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, intake, root) = intake_fixture(tmp.path());
    let existing = "The.Matrix.1999.2160p.BluRay.mkv";
    let replaced = "The.Prestige.2006.2160p.BluRay.mkv";
    let late = "Inception.2010.2160p.BluRay.mkv";
    let parked = intake.join("foo.mkv");
    let late_park = intake.join("bar.mkv");
    std::fs::write(intake.join(existing), b"unchanged source").unwrap();
    std::fs::write(intake.join(replaced), b"original source").unwrap();
    std::fs::write(&parked, b"unknown title").unwrap();
    let prepared = prepare_intake(&state).unwrap().unwrap();
    std::fs::write(intake.join(replaced), b"replacement source is longer").unwrap();
    std::fs::write(intake.join(late), b"new arrival").unwrap();
    std::fs::write(&late_park, b"late unknown title").unwrap();

    run_prepared_intake(&state, prepared).unwrap();

    assert!(root.join(existing).is_file());
    assert!(
        !root.join(replaced).exists(),
        "old source decision was reused"
    );
    assert!(!root.join(late).exists(), "unplanned source was moved");
    let store = state.store.as_ref();
    assert!(
        store
            .get_unidentified(parked.to_str().unwrap())
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .get_unidentified(late_park.to_str().unwrap())
            .unwrap()
            .is_none()
    );
    assert_eq!(store.list_file_coverage().unwrap().len(), 1);
    run(&state).unwrap();
    assert_eq!(
        std::fs::read(root.join(replaced)).unwrap(),
        b"replacement source is longer"
    );
    assert_eq!(std::fs::read(root.join(late)).unwrap(), b"new arrival");
    assert!(
        store
            .get_unidentified(late_park.to_str().unwrap())
            .unwrap()
            .is_some()
    );
    assert_eq!(store.list_file_coverage().unwrap().len(), 3);
}

#[test]
fn intake_rejects_one_other_library_target_without_skipping_its_sibling() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, intake, root) = intake_fixture(tmp.path());
    let good = "The.Matrix.1999.2160p.BluRay.mkv";
    let rejected = "nested/The.Prestige.2006.2160p.BluRay.mkv";
    std::fs::create_dir_all(intake.join("nested")).unwrap();
    std::fs::create_dir_all(root.join("nested")).unwrap();
    state
        .store
        .as_ref()
        .create_library(
            MediaKind::Movie,
            "Nested",
            &[root.join("nested").to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap();
    std::fs::write(intake.join(good), b"good").unwrap();
    std::fs::write(intake.join(rejected), b"other Library").unwrap();

    let error = run(&state).unwrap_err();

    assert!(!root.join(rejected).exists());
    assert!(
        root.join(good).is_file(),
        "a rejected path blocked an unrelated file"
    );
    let rows = state.store.as_ref().list_file_coverage().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].file.path, root.join(good));
    assert!(error.contains("Watch intake 目标路径越出所属 Library 根目录"));
}

#[test]
fn intake_remembers_published_destination_when_the_rename_hook_changes() {
    for verified_copy in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let (state, intake, root) = intake_fixture(tmp.path());
        let name = "The.Matrix.1999.2160p.BluRay.mkv";
        let source = intake.join(name);
        let original = root.join("original-hook").join(name);
        let different = root.join("updated-hook").join(name);
        std::fs::write(&source, b"source bytes").unwrap();
        let first = prepare_intake_with_rename(&state, |_| original.clone())
            .unwrap()
            .unwrap();
        if verified_copy {
            // Let Watch record the plan, then place a complete copy as a
            // cross-filesystem transfer would. The ordinary retry path must
            // prove the whole copy rather than treating it as a hardlink.
            let reserved = reserve_for_test(&state, first);
            reserved
                .start_placement(state.store.as_ref(), &original)
                .unwrap();
            std::fs::create_dir_all(original.parent().unwrap()).unwrap();
            library::transfer_file(&source, &original, library::TransferMode::Copy).unwrap();
            assert_ne!(
                library::current_source_version(&original),
                library::current_source_version(&source),
            );
            let retry =
                prepare_intake_with_rename(&state, |_| panic!("Watch intent should be reused"))
                    .unwrap()
                    .unwrap();
            run_prepared_intake(&state, retry).unwrap();
        } else {
            run_prepared_intake(&state, first).unwrap();
        }
        let store = state.store.as_ref();
        let file = store
            .file_coverage_by_path(original.to_str().unwrap())
            .unwrap()
            .unwrap()
            .file;
        let renamed = root.join(format!("renamed-{name}"));
        store
            .rename_file_within_root(file.file_id, &file.version, &original, &renamed)
            .unwrap();
        assert_eq!(
            store.get_file_version(file.file_id).unwrap(),
            Some(file.version.clone())
        );
        drop(state);

        let (state, _, _) = intake_fixture(tmp.path());
        let mut new_hook_calls = 0;
        let second = prepare_intake_with_rename(&state, |_| {
            new_hook_calls += 1;
            different.clone()
        })
        .unwrap()
        .unwrap();
        run_prepared_intake(&state, second).unwrap();

        assert!(
            !different.exists(),
            "a confirmed Watch source was imported again under a different name"
        );
        assert_eq!(new_hook_calls, 0);
        assert_eq!(std::fs::read(&renamed).unwrap(), b"source bytes");
        assert!(!original.exists());
        let rows = state.store.as_ref().list_file_coverage().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].file.file_id, file.file_id);
        let events = state
            .store
            .as_ref()
            .list_outbox_events(
                store::plugin_events::OutboxDb::Library,
                &store::plugin_events::OutboxEventFilter {
                    event_kind: Some("transfer.completed".into()),
                    ..Default::default()
                },
                None,
                Some(10),
            )
            .unwrap();
        assert_eq!(
            events.items.len(),
            1,
            "reuse emitted another transfer event"
        );
    }
}

#[test]
fn intake_does_not_reinterpret_a_stale_published_receipt_as_a_new_placement() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, intake, root) = intake_fixture(tmp.path());
    let name = "The.Matrix.1999.2160p.BluRay.mkv";
    let source = intake.join(name);
    let original = root.join("original-hook").join(name);
    let different = root.join("updated-hook").join(name);
    std::fs::write(&source, b"source bytes").unwrap();
    let first = prepare_intake_with_rename(&state, |_| original.clone())
        .unwrap()
        .unwrap();
    run_prepared_intake(&state, first).unwrap();
    std::fs::remove_file(&original).unwrap();
    std::fs::write(&original, b"different on-disk bytes").unwrap();

    let second = prepare_intake_with_rename(&state, |_| different.clone())
        .unwrap()
        .unwrap();
    let result = run_prepared_intake(&state, second);
    assert!(
        !different.exists(),
        "unverified receipt fell back to another placement"
    );
    assert!(
        result.is_err(),
        "a stale destination was treated as a verified success"
    );
    assert_eq!(
        std::fs::read(&original).unwrap(),
        b"different on-disk bytes"
    );
    assert_eq!(state.store.as_ref().list_file_coverage().unwrap().len(), 1);
}

#[test]
fn intake_does_not_adopt_an_unrecorded_destination_even_for_the_same_inode() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, intake, root) = intake_fixture(tmp.path());
    let name = "The.Matrix.1999.2160p.BluRay.mkv";
    let source = intake.join(name);
    let unrecorded = root.join(name);
    std::fs::write(&source, b"source bytes").unwrap();
    std::fs::hard_link(&source, &unrecorded).unwrap();
    let prepared = prepare_intake_with_rename(&state, |_| unrecorded.clone())
        .unwrap()
        .unwrap();

    assert!(run_prepared_intake(&state, prepared).is_err());
    assert_eq!(std::fs::read(&unrecorded).unwrap(), b"source bytes");
    assert!(
        state
            .store
            .as_ref()
            .list_file_coverage()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn intake_recovers_a_proven_link_at_the_plain_default_destination() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, intake, root) = intake_fixture(tmp.path());
    let name = "The.Matrix.1999.2160p.BluRay.mkv";
    let source = intake.join(name);
    let already_placed = root.join(name);
    std::fs::write(&source, b"source bytes").unwrap();
    std::fs::hard_link(&source, &already_placed).unwrap();

    run(&state).unwrap();
    let rows = state.store.as_ref().list_file_coverage().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].file.path, already_placed);
}

#[test]
fn intake_recovers_a_default_hardlink_after_admission_is_interrupted() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, intake, root) = intake_fixture(tmp.path());
    let name = "The.Matrix.1999.2160p.BluRay.mkv";
    let source = intake.join(name);
    let destination = root.join(name);
    std::fs::write(&source, b"already hardlinked at the default target").unwrap();
    std::fs::hard_link(&source, &destination).unwrap();
    state
        .store
        .as_ref()
        .with_writer(store::Db::Library, |db| {
            db.execute_batch(
                "CREATE TEMP TRIGGER fail_watch_native_split_admission
                   BEFORE UPDATE OF source_version ON library_files
                   WHEN OLD.source_version LIKE 'watch-intake-pending:planned:%'
                    AND NEW.source_version LIKE 'watch-intake-pending:started:%'
                   BEGIN SELECT RAISE(ABORT, 'test interrupted hardlink admission'); END;
                 CREATE TEMP TRIGGER fail_watch_native_publication
                   BEFORE UPDATE ON library_files
                   WHEN NEW.publication_state = 'published'
                   BEGIN SELECT RAISE(ABORT, 'test interrupted hardlink admission'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    let error = run(&state).unwrap_err();
    assert!(
        error.contains("test interrupted hardlink admission"),
        "{error}"
    );
    let pending = state
        .store
        .as_ref()
        .file_coverage_by_path(destination.to_str().unwrap())
        .unwrap()
        .unwrap()
        .file;
    assert_eq!(pending.publication, domain::FilePublication::Pending);
    drop(state);

    let (state, _, _) = intake_fixture(tmp.path());
    run(&state).expect("the proven default hardlink must remain recoverable after interruption");
    let rows = state.store.as_ref().list_file_coverage().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].file.file_id, pending.file_id);
    assert_eq!(rows[0].file.path, destination);
    assert_eq!(rows[0].file.publication, domain::FilePublication::Published);
    assert_eq!(
        std::fs::read(&source).unwrap(),
        std::fs::read(&destination).unwrap()
    );
}

#[test]
fn intake_recovers_hook_placement_after_publication_failed() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, intake, root) = intake_fixture(tmp.path());
    let name = "The.Matrix.1999.2160p.BluRay.mkv";
    let source = intake.join(name);
    let destination = root.join("from-hook").join(name);
    std::fs::write(&source, b"original intake bytes").unwrap();
    state
        .store
        .as_ref()
        .with_writer(store::Db::Library, |db| {
            db.execute_batch(
                "CREATE TEMP TRIGGER reject_watch_test_publish_insert BEFORE INSERT ON library_files
                   WHEN NEW.publication_state = 'published'
                   BEGIN SELECT RAISE(ABORT, 'test interrupted Watch publication'); END;
                 CREATE TEMP TRIGGER reject_watch_test_publish_update BEFORE UPDATE ON library_files
                   WHEN NEW.publication_state = 'published'
                   BEGIN SELECT RAISE(ABORT, 'test interrupted Watch publication'); END;",
            )?;
            Ok(())
        })
        .unwrap();

    let prepared = prepare_intake_with_rename(&state, |_| destination.clone())
        .unwrap()
        .unwrap();
    let error = run_prepared_intake(&state, prepared).unwrap_err();
    assert!(
        error.contains("test interrupted Watch publication"),
        "{error}"
    );
    assert_eq!(
        std::fs::read(&destination).unwrap(),
        b"original intake bytes"
    );
    assert_eq!(std::fs::read(&source).unwrap(), b"original intake bytes");
    drop(state);

    // Reopen after losing the in-memory outcome. Generic Library verification
    // must recover normal Transfers without taking ownership of a Watch intent.
    let (state, _, _) = intake_fixture(tmp.path());
    let store = state.store.as_ref();
    let before = store
        .file_coverage_by_path(destination.to_str().unwrap())
        .unwrap()
        .unwrap();
    let library_id = before.file.library_id;
    let normal_dest = root.join("The.Matrix.1999.1080p.BluRay.mkv");
    let normal_source = tmp.path().join("completed-download.mkv");
    std::fs::write(&normal_source, b"ordinary downloaded file").unwrap();
    let mut normal = before.clone();
    normal.file.file_id = domain::LedgerId::new();
    normal.file.path = normal_dest.clone();
    normal.file.presence = domain::FilePresence::Present;
    normal.file.version.source_version = library::MISSING_SOURCE_VERSION.into();
    normal.path_key = store.recorded_path_key(normal_dest.to_str().unwrap());
    store
        .reserve_transfer(
            &store::library_write::WriteScope {
                library_id,
                config_revision: store
                    .library_config_revision(&library_id.to_string())
                    .unwrap(),
            },
            &normal,
            &normal_source,
            library::TransferMode::Hardlink,
            0,
        )
        .unwrap();
    library::transfer_file(
        &normal_source,
        &normal_dest,
        library::TransferMode::Hardlink,
    )
    .unwrap();

    crate::library_presence::verify(&state, &library_id.to_string()).unwrap();
    let recovered = store
        .file_coverage_by_id(normal.file.file_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        recovered.file.publication,
        domain::FilePublication::Published
    );
    assert_eq!(recovered.file.source_path.as_ref(), Some(&normal_source));
    let watch = store
        .file_coverage_by_id(before.file.file_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        watch.file.publication,
        domain::FilePublication::Pending,
        "Library Verify wrongly published a Watch reservation as an ordinary Transfer"
    );
    assert_eq!(watch.file.version, before.file.version);
    assert_eq!(completed_watch_event_count(store), 0);

    let mut hook_calls = 0;
    let prepared = prepare_intake_with_rename(&state, |_| {
        hook_calls += 1;
        destination.clone()
    })
    .unwrap()
    .unwrap();
    run_prepared_intake(&state, prepared).expect("the interrupted placement must be recoverable");
    assert_eq!(hook_calls, 0);
    let published = store
        .file_coverage_by_id(before.file.file_id)
        .unwrap()
        .unwrap();
    assert_eq!(published.file.path, destination);
    assert_eq!(
        published.file.publication,
        domain::FilePublication::Published
    );
    assert_eq!(completed_watch_event_count(store), 1);
}

fn completed_watch_event_count(store: &crate::Store) -> usize {
    store
        .list_outbox_events(
            store::plugin_events::OutboxDb::Library,
            &store::plugin_events::OutboxEventFilter {
                event_kind: Some("transfer.completed".into()),
                ..Default::default()
            },
            None,
            Some(10),
        )
        .unwrap()
        .items
        .len()
}

#[test]
fn library_verify_does_not_adopt_a_file_at_an_unstarted_watch_destination() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, intake, root) = intake_fixture(tmp.path());
    let name = "The.Matrix.1999.2160p.BluRay.mkv";
    let dest = root.join(name);
    std::fs::write(intake.join(name), b"planned Watch file").unwrap();
    let prepared = prepare_intake_with_rename(&state, |_| dest.clone())
        .unwrap()
        .unwrap();
    reserve_for_test(&state, prepared);
    std::fs::write(&dest, b"unrelated local file").unwrap();
    let store = state.store.as_ref();
    let planned = store
        .file_coverage_by_path(dest.to_str().unwrap())
        .unwrap()
        .unwrap();
    crate::library_presence::verify(&state, &planned.file.library_id.to_string()).unwrap();
    let after = store
        .file_coverage_by_id(planned.file.file_id)
        .unwrap()
        .unwrap();
    assert_eq!(after.file.publication, domain::FilePublication::Pending);
    assert_eq!(after.file.version, planned.file.version);
    assert_eq!(std::fs::read(&dest).unwrap(), b"unrelated local file");
}

#[test]
fn intake_refuses_replacement_even_after_library_advances_its_version() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, intake, root) = intake_fixture(tmp.path());
    let name = "The.Matrix.1999.2160p.BluRay.mkv";
    let source = intake.join(name);
    let original = root.join("from-hook").join(name);
    let alternate = root.join("updated-hook").join(name);
    std::fs::write(&source, b"original bytes retained in intake").unwrap();
    let prepared = prepare_intake_with_rename(&state, |_| original.clone())
        .unwrap()
        .unwrap();
    run_prepared_intake(&state, prepared).unwrap();
    let store = state.store.as_ref();
    let file = store
        .file_coverage_by_path(original.to_str().unwrap())
        .unwrap()
        .unwrap()
        .file;
    // Replacing a destination atomically keeps the old intake source intact.
    let replacement = tmp.path().join("replacement.mkv");
    std::fs::write(&replacement, b"unrelated new content in the Library").unwrap();
    std::fs::rename(&replacement, &original).unwrap();
    let observed = library::observe_source(&original).unwrap();
    let version = store
        .replace_file_source(
            &store::library_write::WriteScope {
                library_id: file.library_id,
                config_revision: store
                    .library_config_revision(&file.library_id.to_string())
                    .unwrap(),
            },
            file.file_id,
            &file.version,
            &observed,
            1_000,
        )
        .unwrap();
    assert_ne!(version, file.version);

    let prepared = prepare_intake_with_rename(&state, |_| alternate.clone())
        .unwrap()
        .unwrap();
    assert!(
        run_prepared_intake(&state, prepared).is_err(),
        "a re-observed replacement is not the successful receipt for the old intake source",
    );
    assert!(!alternate.exists());
    assert_eq!(
        std::fs::read(&source).unwrap(),
        b"original bytes retained in intake",
    );
    assert_eq!(
        std::fs::read(&original).unwrap(),
        b"unrelated new content in the Library",
    );
}

fn reserve_for_test(state: &ApiState, prepared: PreparedIntake) -> receipt::VerifiedIntake {
    let control = library::WorkControl::default();
    verify_intake_destinations(
        state.store.as_ref(),
        &prepared.movie_library.id,
        None,
        prepared.candidates,
        &control,
        None,
    )
    .unwrap()
}

#[test]
fn intake_does_not_publish_a_different_copy_at_a_pending_destination() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, intake, root) = intake_fixture(tmp.path());
    let name = "The.Matrix.1999.2160p.BluRay.mkv";
    let dest = root.join(name);
    std::fs::write(intake.join(name), b"correct bytes").unwrap();
    let prepared = prepare_intake_with_rename(&state, |_| dest.clone())
        .unwrap()
        .unwrap();
    let reserved = reserve_for_test(&state, prepared);
    reserved
        .start_placement(state.store.as_ref(), &dest)
        .unwrap();
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(&dest, b"changed bytes").unwrap();

    let prepared = prepare_intake_with_rename(&state, |_| panic!("Watch intent should be reused"))
        .unwrap()
        .unwrap();
    assert!(run_prepared_intake(&state, prepared).is_err());
    assert_eq!(std::fs::read(&dest).unwrap(), b"changed bytes");
    let row = state
        .store
        .as_ref()
        .file_coverage_by_path(dest.to_str().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(row.file.publication, domain::FilePublication::Pending);
}

#[test]
fn intake_recovers_a_new_source_version_when_the_old_intent_never_started_placement() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, inbox, root) = intake_fixture(tmp.path());
    let name = "The.Matrix.1999.2160p.BluRay.mkv";
    let input = inbox.join(name);
    let dest = root.join(name);
    std::fs::write(&input, b"initial intake bytes").unwrap();
    let old = prepare_intake_with_rename(&state, |_| dest.clone())
        .unwrap()
        .unwrap();
    let old_reservation = reserve_for_test(&state, old);
    assert!(!dest.exists());
    let old = state
        .store
        .as_ref()
        .file_coverage_by_path(dest.to_str().unwrap())
        .unwrap()
        .unwrap()
        .file;
    assert_eq!(old.publication, domain::FilePublication::Pending);

    let replacement = tmp.path().join("version-two.mkv");
    std::fs::write(&replacement, b"latest file from the downloader").unwrap();
    std::fs::rename(&replacement, &input).unwrap();
    let next = prepare_intake_with_rename(&state, |_| dest.clone())
        .unwrap()
        .unwrap();
    run_prepared_intake(&state, next)
        .expect("an unused old reservation must not block the new input");
    assert_eq!(
        std::fs::read(&dest).unwrap(),
        b"latest file from the downloader"
    );
    assert_eq!(
        std::fs::read(&input).unwrap(),
        b"latest file from the downloader"
    );
    let store = state.store.as_ref();
    assert!(store.file_coverage_by_id(old.file_id).unwrap().is_none());
    assert!(
        old_reservation.start_placement(store, &dest).is_err(),
        "a late placement from the retired generation must lose the same CAS"
    );
    let published = store
        .file_coverage_by_path(dest.to_str().unwrap())
        .unwrap()
        .unwrap()
        .file;
    assert_eq!(published.publication, domain::FilePublication::Published);
}

#[test]
fn intake_keeps_a_started_intent_when_the_target_is_still_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, inbox, root) = intake_fixture(tmp.path());
    let name = "The.Matrix.1999.2160p.BluRay.mkv";
    let input = inbox.join(name);
    let dest = root.join(name);
    std::fs::write(&input, b"initial version").unwrap();
    let prepared = prepare_intake_with_rename(&state, |_| dest.clone())
        .unwrap()
        .unwrap();
    let reserved = reserve_for_test(&state, prepared);
    // Another worker may now be between starting publication and creating the
    // target. An absent destination must NOT let the replacement take over.
    reserved
        .start_placement(state.store.as_ref(), &dest)
        .unwrap();
    let before = state
        .store
        .as_ref()
        .file_coverage_by_path(dest.to_str().unwrap())
        .unwrap()
        .unwrap()
        .file;
    let replacement = tmp.path().join("new.mkv");
    std::fs::write(&replacement, b"new source generation").unwrap();
    std::fs::rename(&replacement, &input).unwrap();

    let next = prepare_intake_with_rename(&state, |_| dest.clone())
        .unwrap()
        .unwrap();
    assert!(run_prepared_intake(&state, next).is_err());
    assert!(!dest.exists());
    let after = state
        .store
        .as_ref()
        .file_coverage_by_path(dest.to_str().unwrap())
        .unwrap()
        .unwrap()
        .file;
    assert_eq!(after.file_id, before.file_id);
    assert_eq!(after.version, before.version);
    assert_eq!(after.publication, domain::FilePublication::Pending);
}

#[test]
fn intake_reservation_and_published_receipt_do_not_grant_downloader_source_authority() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, inbox, root) = intake_fixture(tmp.path());
    let name = "The.Matrix.1999.2160p.BluRay.mkv";
    let input = inbox.join(name);
    let dest = root.join(name);
    std::fs::write(&input, b"watch input is not a downloader source").unwrap();
    let prepared = prepare_intake_with_rename(&state, |_| dest.clone())
        .unwrap()
        .unwrap();
    reserve_for_test(&state, prepared);
    let store = state.store.as_ref();
    let row = || {
        store
            .file_coverage_by_path(dest.to_str().unwrap())
            .unwrap()
            .unwrap()
            .file
    };
    let pending = row();
    assert_eq!(pending.publication, domain::FilePublication::Pending);
    assert!(
        pending.source_path.is_none(),
        "a pending Watch plan cannot authorize retransfer"
    );

    let prepared = prepare_intake_with_rename(&state, |_| dest.clone())
        .unwrap()
        .unwrap();
    run_prepared_intake(&state, prepared).unwrap();
    let published = row();
    assert_eq!(published.publication, domain::FilePublication::Published);
    assert_eq!(published.file_id, pending.file_id);
    assert!(
        published.source_path.is_none(),
        "a Watch receipt is not a downloader source"
    );
}
