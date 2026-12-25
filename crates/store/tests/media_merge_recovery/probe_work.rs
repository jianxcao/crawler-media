use super::{create_media, setup_merge, setup_pending_merge};
use domain::{MediaId, MediaKind, UnitKey};
use store::library_write::{FilePublication, WriteScope};
use store::{
    ProbeDispatchStage, ProbeJobUnitSpec, ProbeStage, ProbeStageCompletion, ProbeStageKey, Store,
};

#[path = "round29_metadata.rs"]
mod round29_metadata;

fn enqueue(store: &Store, job: &str, kind: &str, media: MediaId, file: &str) {
    let spec = ProbeJobUnitSpec {
        ledger_id: file,
        kind: "tv",
        force_fingerprint: true,
        reuse_fingerprint_cache: false,
        overwrite_markers: true,
        reuse_media_info_cache: true,
    };
    let scope = if kind == "marker_refresh" {
        format!("season:{media}:1")
    } else {
        format!("ledger:{file}")
    };
    assert!(
        store
            .create_probe_job(job, kind, &media.to_string(), Some(1), &scope, &[spec])
            .unwrap()
    );
}

fn claim(store: &Store, key: &ProbeStageKey, job: &str) {
    assert!(
        store
            .start_probe_unit(job, &key.ledger_id, ProbeDispatchStage::Fingerprint)
            .unwrap()
    );
    assert!(
        store
            .library_write(|db| db.claim_admitted_capture_stage(key, job, 1100))
            .unwrap()
            .is_claimed()
    );
}

#[test]
fn media_merge_retires_only_moved_files_and_releases_their_probe_stages() {
    for running in [false, true] {
        let f = setup_pending_merge();
        let store = &f.store;
        let unchanged = "00000000-0000-0000-0001-0000000000a1";
        enqueue(store, "keep", "fingerprint_probe", f.survivor, unchanged);
        enqueue(store, "old", "fingerprint_probe", f.loser, &f.loser_file);
        let key = ProbeStageKey {
            ledger_id: f.loser_file.clone(),
            context_key: "same-bytes".into(),
            stage: ProbeStage::Intro,
        };
        if running {
            claim(store, &key, "old");
        }
        assert_eq!(
            store.advance_media_merge(&f.op, 1200).unwrap().state,
            "succeeded"
        );
        assert!(store.is_probe_unit_active("keep", unchanged).unwrap());
        assert!(
            store.scan_probe_obligations(100).unwrap().is_empty(),
            "retiring capture-only work does not require another metadata probe"
        );
        let old = store.get_probe_job("old").unwrap().unwrap();
        assert_eq!(old.status, "cancelled");
        assert_eq!(old.completed, 1);
        assert_eq!(store.probe_job_units("old").unwrap()[0].status, "cancelled");
        enqueue(store, "new", "fingerprint_probe", f.survivor, &f.loser_file);
        claim(store, &key, "new");
        assert!(
            !store
                .finish_probe_stage(&key, "old", &ProbeStageCompletion::Succeeded, 1400)
                .unwrap()
        );
        assert_eq!(
            store
                .get_probe_stage(&key)
                .unwrap()
                .unwrap()
                .active_job_id
                .as_deref(),
            Some("new")
        );
    }
}

#[test]
fn reidentifying_a_running_file_retires_the_stage_as_well_as_the_job() {
    let f = setup_merge();
    let store = &f.store;
    let other = create_media(
        store,
        "00000000-0000-0000-0000-0000000000a3",
        "Other",
        MediaKind::Tv,
    );
    let id = f.loser_file.parse().unwrap();
    let key = ProbeStageKey {
        ledger_id: f.loser_file.clone(),
        context_key: "same-bytes".into(),
        stage: ProbeStage::Intro,
    };
    enqueue(store, "old", "fingerprint_probe", f.survivor, &f.loser_file);
    claim(store, &key, "old");
    store.rebind_scanned_ledger(id, other.id).unwrap();
    assert_eq!(
        store.get_probe_job("old").unwrap().unwrap().status,
        "cancelled"
    );
    enqueue(store, "new", "fingerprint_probe", other.id, &f.loser_file);
    claim(store, &key, "new");
    assert!(
        !store
            .finish_probe_stage(&key, "old", &ProbeStageCompletion::Succeeded, 1400)
            .unwrap()
    );
}

#[test]
fn republishing_a_new_episode_or_source_retires_old_season_work() {
    for (new_source, already_retired) in [(false, false), (true, false), (true, true)] {
        let f = setup_merge();
        let store = &f.store;
        let mut row = store
            .file_coverage_by_id(f.loser_file.parse().unwrap())
            .unwrap()
            .unwrap();
        let scope = WriteScope {
            library_id: f.library,
            config_revision: 0,
        };
        let sibling = "00000000-0000-0000-0001-0000000000a1";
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
                    &members
                )
                .unwrap()
        );
        let key = ProbeStageKey {
            ledger_id: sibling.into(),
            context_key: "sibling-capture".into(),
            stage: ProbeStage::Intro,
        };
        assert!(
            store
                .advance_probe_unit_to_fingerprint("old", sibling)
                .unwrap()
        );
        claim(store, &key, "old");
        let version = row.file.version.clone();
        let publish = |row: &domain::FileCoverage| {
            store
                .publish_files(
                    &scope,
                    &[FilePublication {
                        file: &row.file,
                        units: &row.units,
                        expected_version: Some(&version),
                        nfo_observation: None,
                        probe_required: false,
                    }],
                    2000,
                )
                .unwrap();
        };
        row.file.duration_ms = Some(130_000);
        publish(&row);
        assert!(store.is_probe_unit_active("old", &f.loser_file).unwrap());
        assert!(store.is_probe_unit_active("old", sibling).unwrap());
        if already_retired {
            store
                .cancel_probe_unit("old", &f.loser_file, "file_missing")
                .unwrap();
            assert!(store.is_probe_unit_active("old", sibling).unwrap());
        }
        if new_source {
            row.file.version.source_version = "new-bytes".into();
        } else {
            row.units = vec![UnitKey::new(2, 3)];
        }
        publish(&row);
        assert!(!store.is_probe_unit_active("old", &f.loser_file).unwrap());
        assert!(!store.is_probe_unit_active("old", sibling).unwrap());
        let job = store.get_probe_job("old").unwrap().unwrap();
        assert_eq!(job.status, "cancelled");
        assert_eq!(job.completed, 2);
        assert!(
            !store
                .finish_probe_stage(&key, "old", &ProbeStageCompletion::Succeeded, 2100)
                .unwrap()
        );
    }
}
