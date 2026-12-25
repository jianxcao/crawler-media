use super::*;
use store::library_write::{FilePublication, WriteScope};

fn publish_same_source(
    store: &api::Store,
    mut row: domain::FileCoverage,
    key: UnitKey,
    duration: i64,
) {
    let version = row.file.version.clone();
    row.file.duration_ms = Some(duration);
    store
        .publish_files(
            &WriteScope {
                library_id: row.file.library_id,
                config_revision: store
                    .library_config_revision(&row.file.library_id.to_string())
                    .unwrap(),
            },
            &[FilePublication {
                file: &row.file,
                units: &[key],
                expected_version: Some(&version),
                nfo_observation: None,
                probe_required: false,
            }],
            2000,
        )
        .unwrap();
}

fn record_finished(
    store: &api::Store,
    media: MediaId,
    season: u32,
    fid: LedgerId,
    ver: &domain::FileVersion,
) -> String {
    let job = record_terminal_outcome(store, media, Some(season), fid, ver, "verified");
    store.finish_probe_job(&job, true, None).unwrap();
    job
}

#[tokio::test]
async fn round29_target_diagnostics_do_not_follow_changed_coordinates() {
    for changed in [UnitKey::new(1, 2), UnitKey::new(2, 3)] {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), ControllableFingerprint::fast());
        let store = state.store();
        let app = api::router(state);
        let old_key = UnitKey::new(1, 1);
        let (lib, media, fid, _) = seed_item(
            &store,
            dir.path(),
            MediaKind::Tv,
            "Test",
            "Test.strm",
            old_key,
        );
        let row = || store.file_coverage_by_id(fid).unwrap().unwrap();
        let markers = format!("/api/v1/libraries/{lib}/items/{media}/markers");
        let season1 = format!("{markers}?season=1");
        let version = row().file.version;
        let old = record_finished(&store, media, 1, fid, &version);
        publish_same_source(&store, row(), old_key, 130_000);
        assert_eq!(
            get_markers(&app, &season1).await["episodes"][0]["detection"]["job_id"],
            old
        );
        publish_same_source(&store, row(), changed, 130_000);
        assert_eq!(row().file.version, version);
        let current = get_markers(&app, &format!("{markers}?season={}", changed.season)).await;
        assert_eq!(current["episodes"][0]["file_id"], fid.to_string());
        assert!(current["episodes"][0]["detection"].is_null(), "{current}");

        publish_same_source(&store, row(), old_key, 130_000);
        let returned = get_markers(&app, &season1).await;
        assert!(returned["episodes"][0]["detection"].is_null(), "{returned}");
        let history = store.probe_job_units(&old).unwrap();
        assert!(
            history[0]
                .detection_outcome_json
                .as_deref()
                .unwrap()
                .contains("verified")
        );
        let new = record_finished(&store, media, 1, fid, &version);
        assert_eq!(
            get_markers(&app, &season1).await["episodes"][0]["detection"]["job_id"],
            new
        );
    }
}

#[tokio::test]
async fn round29_target_diagnostics_do_not_follow_reclassified_media() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let store = state.store();
    let app = api::router(state);
    let (lib, media, fid, _) = seed_item(
        &store,
        dir.path(),
        MediaKind::Tv,
        "Before",
        "Test.strm",
        UnitKey::new(1, 1),
    );
    let mut other = store.get_media(media).unwrap().unwrap();
    other.id = MediaId::new();
    other.title = "After".into();
    store.insert_media(&other).unwrap();
    let version = store.get_file_version(fid).unwrap().unwrap();
    let old = record_finished(&store, media, 1, fid, &version);
    for target in [other.id, media] {
        store.rebind_scanned_ledger(fid, target).unwrap();
        assert_eq!(store.get_file_version(fid).unwrap(), Some(version.clone()));
        let current = get_markers(
            &app,
            &format!("/api/v1/libraries/{lib}/items/{target}/markers?season=1"),
        )
        .await;
        assert_eq!(current["episodes"][0]["file_id"], fid.to_string());
        assert!(current["episodes"][0]["detection"].is_null(), "{current}");
    }
    assert_eq!(
        store.get_probe_job(&old).unwrap().unwrap().status,
        "succeeded"
    );
    assert!(
        store.probe_job_units(&old).unwrap()[0]
            .detection_outcome_json
            .is_some()
    );
}
