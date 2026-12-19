use super::*;
use domain::{Media, MediaId, MediaKind};
use std::sync::Arc;

fn seed_tv_row(
    store: &crate::Store,
    root: &std::path::Path,
    ep: u32,
    with_meta: bool,
) -> domain::FileCoverage {
    let path = root.join(format!("S01E{ep:02}.mkv"));
    std::fs::write(&path, b"fixture").unwrap();
    let media_id = MediaId::new();
    store
        .insert_media(&Media {
            id: media_id,
            kind: MediaKind::Tv,
            title: format!("Ep {ep}"),
            year: None,
            original_title: None,
            aliases: vec![],
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();
    let row = super::super::test_support::publish(
        store,
        &super::super::test_support::coverage(media_id, path.to_str().unwrap(), Some(1), Some(ep)),
    );
    if with_meta {
        let actual_version = crate::fingerprint_job::current_source_version(&row.file.path);
        store
            .put_file_meta_versioned(
                &row.file.file_id.to_string(),
                &library::Tracks {
                    video: Some(library::VideoTrack::default()),
                    ..Default::default()
                },
                Some(&actual_version),
                Some(1_200_000),
            )
            .unwrap();
    }
    row
}

#[test]
fn enqueue_force_when_paused_supersedes_dormant_unit_even_with_stale_seen_and_fingerprint_overflow_blocks_jumping()
 {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let store = Arc::new(crate::Store::open(base.join("data")).unwrap());
    let root = base.join("tv");
    std::fs::create_dir_all(&root).unwrap();
    let lib = store
        .create_library(
            MediaKind::Tv,
            "TV",
            &[root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    store
        .set_library_intro_settings(&lib.id, true, true)
        .unwrap();

    let rows: Vec<_> = (1..=18)
        .map(|ep| seed_tv_row(&store, &root, ep, true))
        .collect();
    let manager = ProbeManager::new(store.clone()).unwrap();
    for row in &rows[..17] {
        assert!(matches!(
            manager
                .request_probe(row, policy::ProbeRequestOrigin::Detail)
                .unwrap(),
            policy::ProbeRequestResult::Queued { .. }
        ));
    }
    // Drain 1 slot from fingerprint_rx while row[16] remains in SQLite backlog.
    assert!(manager.take_fingerprint_for_test().is_some());
    // Live arrival row[17] must NOT jump into the freed slot ahead of row[16]!
    assert!(matches!(
        manager
            .request_probe(&rows[17], policy::ProbeRequestOrigin::Detail)
            .unwrap(),
        policy::ProbeRequestResult::Queued { .. }
    ));
    assert!(
        !manager.holds_dispatch_id(&rows[17].file.file_id.to_string()),
        "direct fingerprint admission must set fingerprint_overflowed and prevent line-jumping"
    );

    // Simulate fingerprint queue pause racing with seen still holding a dormant non-exempt job_id on rows[1].
    manager.publish_fingerprint_settings(crate::probe_settings::FingerprintProbeSettings {
        workers: 1,
        paused: true,
    });
    assert!(manager.holds_dispatch_id(&rows[1].file.file_id.to_string()));
    assert!(
        manager.enqueue_force(ProbeUnit {
            row: rows[1].clone(),
            kind: MediaKind::Tv,
            force_fingerprint: true,
            reuse_fingerprint_cache: false,
            overwrite_markers: false,
            reuse_media_info_cache: false,
            marker_refresh_id: None,
            job_id: None,
        }),
        "enqueue_force while paused must supersede dormant non-exempt unit even if seen still holds it"
    );
}

#[test]
fn playback_supersedes_paused_auto_fingerprint_at_metadata_stage() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let store = Arc::new(crate::Store::open(base.join("data")).unwrap());
    let root = base.join("tv");
    std::fs::create_dir_all(&root).unwrap();
    let lib = store
        .create_library(
            MediaKind::Tv,
            "TV",
            &[root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    store
        .set_library_intro_settings(&lib.id, true, true)
        .unwrap();

    let row = seed_tv_row(&store, &root, 1, false);
    let manager = ProbeManager::new(store.clone()).unwrap();
    manager.publish_fingerprint_settings(crate::probe_settings::FingerprintProbeSettings {
        workers: 1,
        paused: true,
    });

    assert_eq!(
        manager.enqueue_auto_fingerprint_for_file(&row).unwrap(),
        AutoFingerprintAdmission::Queued,
        "auto fingerprint without cached metadata should enqueue a paused fingerprint_probe at metadata stage"
    );
    let fp_unit = store
        .active_probe_unit_for_ledger(&row.file.file_id.to_string())
        .unwrap()
        .expect("active auto fingerprint unit");
    let fp_job = store.get_probe_job(&fp_unit.job_id).unwrap().unwrap();
    assert_eq!(fp_job.kind, "fingerprint_probe");
    assert_eq!(fp_unit.stage, store::ProbeDispatchStage::Metadata);
    assert_eq!(fp_unit.status, "queued");

    let playback = manager
        .request_probe(&row, policy::ProbeRequestOrigin::Playback)
        .unwrap();
    let playback_job_id = match playback {
        policy::ProbeRequestResult::Queued { job_id } => job_id,
        other => panic!("expected Playback to supersede dormant auto fingerprint, got {other:?}"),
    };
    assert_ne!(playback_job_id, fp_job.id);
    assert_eq!(
        store.get_probe_job(&fp_job.id).unwrap().unwrap().status,
        "cancelled"
    );
    assert_eq!(
        store.get_probe_job(&playback_job_id).unwrap().unwrap().kind,
        "media_probe"
    );
}

#[test]
fn pause_toggle_clears_only_own_queue_exemptions_in_memory() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let store = Arc::new(crate::Store::open(base.join("data")).unwrap());
    let manager = ProbeManager::new(store).unwrap();

    manager.mark_job_paused_exempt("meta-job".into(), PauseQueueKind::Metadata);
    manager.mark_unit_paused_exempt(
        "meta-job".into(),
        "meta-file".into(),
        PauseQueueKind::Metadata,
    );
    manager.mark_unit_promoted(
        "meta-job".into(),
        "meta-file".into(),
        PauseQueueKind::Metadata,
    );

    manager.mark_job_paused_exempt("fp-job".into(), PauseQueueKind::Fingerprint);
    manager.mark_unit_paused_exempt(
        "fp-job".into(),
        "fp-file".into(),
        PauseQueueKind::Fingerprint,
    );
    manager.mark_unit_promoted(
        "fp-job".into(),
        "fp-file".into(),
        PauseQueueKind::Fingerprint,
    );

    // Pausing fingerprint clears fingerprint exemptions while preserving metadata exemptions.
    manager.publish_fingerprint_settings(crate::probe_settings::FingerprintProbeSettings {
        workers: 1,
        paused: true,
    });
    assert!(manager.is_job_paused_exempt("meta-job"));
    assert!(manager.is_unit_paused_exempt("meta-job", "meta-file"));
    assert!(manager.was_unit_promoted("meta-job", "meta-file"));
    assert!(!manager.is_job_paused_exempt("fp-job"));
    assert!(!manager.is_unit_paused_exempt("fp-job", "fp-file"));
    assert!(!manager.was_unit_promoted("fp-job", "fp-file"));

    // Re-add fingerprint exemption, then pause metadata: fingerprint exemption must survive.
    manager.mark_job_paused_exempt("fp-job-2".into(), PauseQueueKind::Fingerprint);
    manager.pause_background();
    assert!(!manager.is_job_paused_exempt("meta-job"));
    assert!(!manager.is_unit_paused_exempt("meta-job", "meta-file"));
    assert!(!manager.was_unit_promoted("meta-job", "meta-file"));
    assert!(manager.is_job_paused_exempt("fp-job-2"));
}

#[test]
fn per_queue_pause_epochs_keep_metadata_resume_and_fingerprint_exemption_independent() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let store = Arc::new(crate::Store::open(base.join("data")).unwrap());
    let manager = ProbeManager::new_paused(store).unwrap();

    // Capturing metadata pause epoch and pausing fingerprint must NOT abort metadata resume.
    let meta_epoch = manager.pause_epoch();
    manager.publish_fingerprint_settings(crate::probe_settings::FingerprintProbeSettings {
        workers: 1,
        paused: true,
    });
    assert!(
        manager.resume_background_if_epoch(meta_epoch),
        "pausing fingerprint queue must not invalidate metadata resume epoch"
    );
    assert!(!manager.background_is_paused());

    // Capturing fingerprint pause epoch and pausing metadata must NOT drop explicit fingerprint exemption.
    let fp_epoch = manager.pause_epoch_for(PauseQueueKind::Fingerprint);
    manager.pause_background();
    assert!(
        manager.mark_explicit_if_current("fp-explicit-job", fp_epoch, PauseQueueKind::Fingerprint),
        "pausing metadata queue must not invalidate fingerprint pause epoch"
    );
    assert!(manager.is_job_paused_exempt("fp-explicit-job"));
}

#[test]
fn unpaused_detail_request_supersedes_paused_auto_fingerprint_at_metadata_stage() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let store = Arc::new(crate::Store::open(base.join("data")).unwrap());
    let root = base.join("tv");
    std::fs::create_dir_all(&root).unwrap();
    let lib = store
        .create_library(
            MediaKind::Tv,
            "TV",
            &[root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    store
        .set_library_intro_settings(&lib.id, true, true)
        .unwrap();

    let row = seed_tv_row(&store, &root, 2, false);
    let manager = ProbeManager::new(store.clone()).unwrap();
    manager.publish_fingerprint_settings(crate::probe_settings::FingerprintProbeSettings {
        workers: 1,
        paused: true,
    });
    assert_eq!(
        manager.enqueue_auto_fingerprint_for_file(&row).unwrap(),
        AutoFingerprintAdmission::Queued
    );
    let fp_unit = store
        .active_probe_unit_for_ledger(&row.file.file_id.to_string())
        .unwrap()
        .unwrap();
    assert_eq!(
        store.get_probe_job(&fp_unit.job_id).unwrap().unwrap().kind,
        "fingerprint_probe"
    );

    let detail = manager
        .request_probe(&row, policy::ProbeRequestOrigin::Detail)
        .unwrap();
    let media_job_id = match detail {
        policy::ProbeRequestResult::Queued { job_id } => job_id,
        other => panic!(
            "expected Detail on unpaused metadata queue to supersede paused auto fingerprint, got {other:?}"
        ),
    };
    assert_eq!(
        store
            .get_probe_job(&fp_unit.job_id)
            .unwrap()
            .unwrap()
            .status,
        "cancelled"
    );
    assert_eq!(
        store.get_probe_job(&media_job_id).unwrap().unwrap().kind,
        "media_probe"
    );
}
