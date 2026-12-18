use std::sync::Arc;

use domain::{Media, MediaId, MediaKind};

use super::{ProbeManager, ProbeUnit};

#[test]
fn round1_audit_forced_item_refresh_transfers_scan_ack_and_respects_pause_epoch() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let root = dir.path().join("tv");
    std::fs::create_dir_all(&root).unwrap();
    let store = Arc::new(crate::Store::open(dir.path().join("data")).unwrap());
    store
        .create_library(
            MediaKind::Tv,
            "TV",
            &[root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let media_id = MediaId::new();
    store
        .insert_media(&Media {
            id: media_id,
            kind: MediaKind::Tv,
            title: "ItemRefreshAck".into(),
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
    let p = root.join("S01E01.mkv");
    std::fs::write(&p, b"tv-bytes").unwrap();
    let row = store::test_support::publish_fixture_file(
        &store,
        &store::test_support::FixtureFile {
            media_id,
            path: p.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let ledger_id = row.file_id.to_string();
    let cov = store.file_coverage_by_id(row.file_id).unwrap().unwrap();

    // Seed a dormant queued ordinary media_probe unit with scan_metadata_acknowledged = 1.
    store
        .create_probe_job(
            "dormant-scan",
            "media_probe",
            &media_id.to_string(),
            Some(1),
            &format!("ledger:{ledger_id}"),
            &[store::ProbeJobUnitSpec {
                ledger_id: &ledger_id,
                kind: "tv",
                force_fingerprint: false,
                reuse_fingerprint_cache: true,
                overwrite_markers: false,
                reuse_media_info_cache: true,
            }],
        )
        .unwrap();
    // Arm and acknowledge scan metadata obligation via the public store seam.
    store
        .arm_scan_probe_obligation(&ledger_id, 1000, "publish")
        .unwrap();
    let obligation = store
        .scan_probe_obligations(10)
        .unwrap()
        .into_iter()
        .find(|ob| ob.ledger_id == row.file_id)
        .expect("armed scan probe obligation should be listed");
    assert!(
        store
            .library_write(|db| db.ack_scan_probe_obligation_for_work(
                &obligation,
                Some("dormant-scan"),
                store::ScanProbeFingerprint::NotRequired
            ))
            .unwrap()
    );

    // Pause background + fingerprint dispatch so supersession runs during forced item refresh.
    let manager = ProbeManager::new_paused(store.clone()).unwrap();
    let unit = ProbeUnit {
        row: cov,
        kind: MediaKind::Tv,
        force_fingerprint: true,
        reuse_fingerprint_cache: false,
        overwrite_markers: true,
        reuse_media_info_cache: false,
        marker_refresh_id: None,
        job_id: None,
    };
    let queued = manager.enqueue_forced_item_refresh(vec![unit]).unwrap();
    assert_eq!(queued, 1);

    let active = store
        .active_probe_unit_for_ledger(&ledger_id)
        .unwrap()
        .expect("forced item refresh created active marker_refresh unit");
    assert_ne!(active.job_id, "dormant-scan");

    // Cancelling the marker_refresh unit MUST preserve an ordinary media_probe unit,
    // proving scan_metadata_acknowledged was transferred during persist_item_refresh_batches!
    let summary = store
        .cancel_fingerprint_probe_work(
            &store::FingerprintCancelScope {
                file_id: Some(ledger_id.clone()),
                ..Default::default()
            },
            "manual_cancel",
        )
        .unwrap();
    assert_eq!(summary.cancelled_units, 1);
    let recovery = store
        .active_probe_unit_for_ledger(&ledger_id)
        .unwrap()
        .expect("transferred scan_metadata_acknowledged must preserve replacement media_probe");
    assert_eq!(recovery.stage, store::ProbeDispatchStage::Metadata);
    assert!(!recovery.is_explicit_marker_detection());
}
