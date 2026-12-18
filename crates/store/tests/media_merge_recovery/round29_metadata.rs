use super::*;
use store::ScanProbeObligation;

fn obligation(store: &Store, file: &str) -> Option<ScanProbeObligation> {
    let file = file.parse().unwrap();
    store
        .scan_probe_obligations(100)
        .unwrap()
        .into_iter()
        .find(|ob| ob.ledger_id == file)
}

fn accepted_metadata(
    store: &Store,
    job: &str,
    kind: &str,
    media: MediaId,
    file: &str,
    running: bool,
) -> ScanProbeObligation {
    store
        .arm_scan_probe_obligation(file, 1000, "publish")
        .unwrap();
    let old = obligation(store, file).unwrap();
    enqueue(store, job, kind, media, file);
    if running {
        assert!(
            store
                .start_probe_unit(job, file, ProbeDispatchStage::Metadata)
                .unwrap()
        );
    }
    assert!(
        store
            .ack_scan_probe_obligation_for_work(
                &old,
                (kind == "media_probe").then_some(job),
                store::ScanProbeFingerprint::NotRequired
            )
            .unwrap()
    );
    assert!(obligation(store, file).is_none());
    old
}

fn complete_handoff(store: &Store, old: ScanProbeObligation, file: &str, media: MediaId) {
    assert_eq!(store.probe_job_units("old").unwrap()[0].status, "cancelled");
    let new = obligation(store, file).expect("cancelled metadata must leave durable work");
    assert_ne!(new, old);
    enqueue(store, "new", "media_probe", media, file);
    // Both the unqualified AlreadyRunning receipt and a Complete receipt can
    // arrive after the new target already has a job.
    assert!(
        !store
            .ack_scan_probe_obligation_for_work(
                &old,
                None,
                store::ScanProbeFingerprint::NotRequired
            )
            .unwrap()
    );
    assert!(!store.ack_scan_probe_obligation_if_current(&old).unwrap());
    assert!(
        store
            .ack_scan_probe_obligation_for_work(
                &new,
                Some("new"),
                store::ScanProbeFingerprint::NotRequired
            )
            .unwrap()
    );
    assert!(obligation(store, file).is_none());
    assert!(
        store
            .start_probe_unit("new", file, ProbeDispatchStage::Metadata)
            .unwrap()
    );
    assert!(!store.finish_probe_unit("old", file, true, None).unwrap().1);
    assert!(store.finish_probe_unit("new", file, true, None).unwrap().1);
}

#[test]
fn round29_metadata_handoff_reassignment_survives_reopen() {
    let f = setup_merge();
    let target = create_media(
        &f.store,
        "00000000-0000-0000-0000-0000000000a3",
        "Reclassified Show",
        MediaKind::Tv,
    )
    .id;
    let old = accepted_metadata(
        &f.store,
        "old",
        "media_probe",
        f.survivor,
        &f.loser_file,
        false,
    );
    let fid = f.loser_file.parse().unwrap();
    f.store
        .reassign_files(
            &store::library_write::ReassignFiles {
                files: vec![(fid, f.store.get_file_version(fid).unwrap().unwrap())],
                from: f.survivor,
                to: target,
                expected_media_revision: f.store.media_revision(f.survivor).unwrap().unwrap(),
            },
            1000,
        )
        .unwrap();
    drop(f.store);
    let reopened = Store::open(f.tmp.path()).unwrap();
    complete_handoff(&reopened, old, &f.loser_file, target);
}

#[test]
fn round29_metadata_handoff_merge_rearms_only_the_moved_job() {
    let f = setup_pending_merge();
    let unchanged = "00000000-0000-0000-0001-0000000000a1";
    let old = accepted_metadata(&f.store, "old", "media_probe", f.loser, &f.loser_file, true);
    accepted_metadata(
        &f.store,
        "keep",
        "media_probe",
        f.survivor,
        unchanged,
        false,
    );
    assert_eq!(
        f.store.advance_media_merge(&f.op, 1000).unwrap().state,
        "succeeded"
    );
    drop(f.store);
    let reopened = Store::open(f.tmp.path()).unwrap();
    assert!(reopened.is_probe_unit_active("keep", unchanged).unwrap());
    assert!(obligation(&reopened, unchanged).is_none());
    complete_handoff(&reopened, old, &f.loser_file, f.survivor);
}

#[test]
fn round29_metadata_handoff_coverage_cancels_marker_refresh_but_keeps_metadata_work() {
    let f = setup_merge();
    let old = accepted_metadata(
        &f.store,
        "old",
        "marker_refresh",
        f.survivor,
        &f.loser_file,
        false,
    );
    let row = f
        .store
        .file_coverage_by_id(f.loser_file.parse().unwrap())
        .unwrap()
        .unwrap();
    f.store
        .publish_files(
            &WriteScope {
                library_id: f.library,
                config_revision: 0,
            },
            &[FilePublication {
                file: &row.file,
                units: &[UnitKey::new(2, 3)],
                expected_version: Some(&row.file.version),
                nfo_observation: None,
                probe_required: false,
            }],
            1000,
        )
        .unwrap();
    drop(f.store);
    let reopened = Store::open(f.tmp.path()).unwrap();
    complete_handoff(&reopened, old, &f.loser_file, f.survivor);
}

#[test]
fn round29_metadata_handoff_consumed_receipt_cannot_ack_the_next_assignment() {
    let f = setup_merge();
    let fid = f.loser_file.parse().unwrap();
    let target = create_media(
        &f.store,
        "00000000-0000-0000-0000-0000000000a3",
        "Other",
        MediaKind::Tv,
    )
    .id;
    accepted_metadata(
        &f.store,
        "old",
        "media_probe",
        f.survivor,
        &f.loser_file,
        false,
    );
    f.store.rebind_scanned_ledger(fid, target).unwrap();
    let previous = obligation(&f.store, &f.loser_file).unwrap();
    enqueue(&f.store, "middle", "media_probe", target, &f.loser_file);
    assert!(
        f.store
            .ack_scan_probe_obligation_for_work(
                &previous,
                Some("middle"),
                store::ScanProbeFingerprint::NotRequired
            )
            .unwrap()
    );
    f.store.rebind_scanned_ledger(fid, f.survivor).unwrap();
    let current = obligation(&f.store, &f.loser_file).unwrap();
    assert_ne!(
        previous.reason, current.reason,
        "the receipt must not rely on a wall-clock change"
    );
    enqueue(&f.store, "latest", "media_probe", f.survivor, &f.loser_file);
    assert!(
        !f.store
            .ack_scan_probe_obligation_for_work(
                &previous,
                None,
                store::ScanProbeFingerprint::NotRequired
            )
            .unwrap()
    );
    assert!(
        f.store
            .ack_scan_probe_obligation_for_work(
                &current,
                Some("latest"),
                store::ScanProbeFingerprint::NotRequired
            )
            .unwrap()
    );
}

#[test]
fn round29_metadata_handoff_does_not_restart_finished_metadata() {
    let f = setup_pending_merge();
    accepted_metadata(&f.store, "old", "media_probe", f.loser, &f.loser_file, true);
    assert!(
        f.store
            .finish_probe_unit("old", &f.loser_file, true, None)
            .unwrap()
            .1
    );
    assert_eq!(
        f.store.advance_media_merge(&f.op, 1000).unwrap().state,
        "succeeded"
    );
    assert!(obligation(&f.store, &f.loser_file).is_none());
}

#[test]
fn round29_metadata_handoff_source_replacement_keeps_unchanged_refresh_sibling() {
    let f = setup_merge();
    let store = &f.store;
    let sibling = "00000000-0000-0000-0001-0000000000a1";
    let publish = |row: &domain::FileCoverage, version: &domain::FileVersion| {
        store
            .publish_files(
                &WriteScope {
                    library_id: f.library,
                    config_revision: 0,
                },
                &[FilePublication {
                    file: &row.file,
                    units: &row.units,
                    expected_version: Some(version),
                    nfo_observation: None,
                    probe_required: false,
                }],
                2000,
            )
            .unwrap();
    };
    let mut unchanged = store
        .file_coverage_by_id(sibling.parse().unwrap())
        .unwrap()
        .unwrap();
    unchanged.file.tracks_version = 0;
    publish(&unchanged, &unchanged.file.version);
    let members = [f.loser_file.as_str(), sibling].map(|file| ProbeJobUnitSpec {
        ledger_id: file,
        kind: "tv",
        force_fingerprint: true,
        reuse_fingerprint_cache: false,
        overwrite_markers: true,
        reuse_media_info_cache: true,
    });
    assert!(
        store
            .create_probe_job(
                "old",
                "marker_refresh",
                &f.survivor.to_string(),
                Some(1),
                "season:1",
                &members,
            )
            .unwrap()
    );
    store
        .arm_scan_probe_obligation(sibling, 1000, "publish")
        .unwrap();
    let old = obligation(store, sibling).unwrap();
    assert!(
        store
            .ack_scan_probe_obligation_for_work(
                &old,
                None,
                store::ScanProbeFingerprint::NotRequired
            )
            .unwrap()
    );
    assert!(obligation(store, sibling).is_none());

    let mut row = store
        .file_coverage_by_id(f.loser_file.parse().unwrap())
        .unwrap()
        .unwrap();
    let version = row.file.version.clone();
    row.file.version.source_version = "replacement".into();
    publish(&row, &version);
    assert_eq!(
        store.get_probe_job("old").unwrap().unwrap().status,
        "cancelled"
    );
    assert!(!store.is_probe_unit_active("old", sibling).unwrap());
    assert!(obligation(store, &f.loser_file).is_none());
    let fresh = obligation(store, sibling)
        .expect("replacing another source must not strand unfinished metadata");
    assert_ne!(fresh, old);
    assert_eq!(
        store.get_file_version(unchanged.file.file_id).unwrap(),
        Some(unchanged.file.version)
    );
    assert!(!store.ack_scan_probe_obligation_if_current(&old).unwrap());
}
