use crate::{
    FingerprintCancelScope, ProbeDispatchStage, ProbeJobUnitSpec, Store,
    probe_tasks::record_scan_metadata_ack,
};
use domain::{Media, MediaId, MediaKind};

fn seed_tv_season(dir: &std::path::Path, store: &Store) -> (MediaId, Vec<String>) {
    let root = dir.join("tv");
    std::fs::create_dir_all(&root).unwrap();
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
            title: "Round1Audit".into(),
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
    let files = (1..=3)
        .map(|ep| {
            let p = root.join(format!("S01E{ep:02}.mkv"));
            std::fs::write(&p, b"tv").unwrap();
            crate::test_support::publish_fixture_file(
                store,
                &crate::test_support::FixtureFile {
                    media_id,
                    path: p.display().to_string(),
                    season: Some(1),
                    episode: Some(ep),
                    ..Default::default()
                },
            )
            .unwrap()
            .file_id
            .to_string()
        })
        .collect();
    (media_id, files)
}

fn fp_spec(ledger_id: &str, reuse: bool) -> ProbeJobUnitSpec<'_> {
    ProbeJobUnitSpec {
        ledger_id,
        kind: "tv",
        force_fingerprint: true,
        reuse_fingerprint_cache: reuse,
        overwrite_markers: true,
        reuse_media_info_cache: true,
    }
}

#[test]
fn round1_audit_cancel_optional_library_work_preserves_acknowledged_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let (media, files) = seed_tv_season(dir.path(), &store);
    let file = &files[0];
    let lib_id = store
        .file_coverage_by_id(file.parse().unwrap())
        .unwrap()
        .unwrap()
        .file
        .library_id;
    store
        .set_library_intro_settings(&lib_id.to_string(), true, true)
        .unwrap();
    assert!(
        store
            .create_probe_job(
                "opt-refresh",
                "marker_refresh",
                &media.to_string(),
                Some(1),
                &format!("ledger:{file}"),
                &[fp_spec(file, false)],
            )
            .unwrap()
    );
    store
        .with_library_write(|db| record_scan_metadata_ack(db.library, file, Some("opt-refresh")))
        .unwrap();

    // Disabling library intro detection cancels the marker_refresh metadata unit;
    // because it carried scan_metadata_acknowledged, a replacement media_probe unit MUST remain.
    store
        .set_library_intro_settings(&lib_id.to_string(), false, false)
        .unwrap();
    let recovery = store
        .active_probe_unit_for_ledger(file)
        .unwrap()
        .expect("disabling optional intro settings must preserve acknowledged metadata work");
    assert_eq!(recovery.stage, ProbeDispatchStage::Metadata);
    assert!(!recovery.is_explicit_marker_detection());
    assert_ne!(recovery.job_id, "opt-refresh");

    // Verify it is not cancelled by subsequent fingerprint-only cancel.
    let _ = store
        .cancel_fingerprint_probe_work(
            &FingerprintCancelScope {
                file_id: Some(file.clone()),
                ..Default::default()
            },
            "manual_cancel",
        )
        .unwrap();
    assert!(store.active_probe_unit_for_ledger(file).unwrap().is_some());
}

#[test]
fn round1_audit_has_pending_initial_season_captures_handles_multi_unit_force_and_recapture() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let (media, files) = seed_tv_season(dir.path(), &store);
    let lib_id = store
        .file_coverage_by_id(files[0].parse().unwrap())
        .unwrap()
        .unwrap()
        .file
        .library_id;

    // 1. Multi-unit file must NOT block single-episode initial captures.
    store
        .set_library_intro_settings(&lib_id.to_string(), true, true)
        .unwrap();
    store
        .with_library_write(|db| {
            db.library.execute(
                "INSERT INTO library_file_units (file_id, library_id, media_id, season, episode)
                 VALUES (?1, ?2, ?3, 1, 99)",
                rusqlite::params![&files[0], lib_id.to_string(), media.to_string()],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(
        store
            .create_probe_job(
                "multi-unit-job",
                "media_probe",
                &media.to_string(),
                Some(1),
                &format!("ledger:{}", files[0]),
                &[ProbeJobUnitSpec {
                    ledger_id: &files[0],
                    kind: "tv",
                    force_fingerprint: false,
                    reuse_fingerprint_cache: true,
                    overwrite_markers: false,
                    reuse_media_info_cache: true,
                }],
            )
            .unwrap()
    );
    assert!(
        !store.has_pending_initial_season_captures(media, 1).unwrap(),
        "multi-unit file must not hold back single-episode season analysis"
    );

    // 2. Manual force_fingerprint in an auto-off library MUST count as pending initial capture.
    store
        .set_library_intro_settings(&lib_id.to_string(), false, false)
        .unwrap();
    assert!(
        store
            .create_probe_job(
                "force-off-lib-job",
                "marker_refresh",
                &media.to_string(),
                Some(1),
                &format!("ledger:{}", files[1]),
                &[fp_spec(&files[1], true)],
            )
            .unwrap()
    );
    assert!(
        store.has_pending_initial_season_captures(media, 1).unwrap(),
        "manual force_fingerprint batch must count even when auto-detect is off"
    );

    // 3. Recapture (reuse_fingerprint_cache = false) MUST count even when an intro sample exists.
    let f2 = store
        .file_coverage_by_id(files[2].parse().unwrap())
        .unwrap()
        .unwrap()
        .file;
    store
        .with_library_write(|db| {
            db.library.execute(
                "UPDATE probe_job_units SET status='succeeded' WHERE job_id='force-off-lib-job'",
                [],
            )?;
            db.library.execute(
                "UPDATE probe_jobs SET status='succeeded' WHERE id='force-off-lib-job'",
                [],
            )?;
            db.library.execute(
                "INSERT INTO fingerprint_samples (sample_id, file_id, source_version, capture_profile_key, kind, window_start_ms, window_end_ms, pcm_duration_ms, fingerprint_json, captured_job_id, captured_at_ms, metrics_json)
                 VALUES ('samp-1', ?1, ?2, 'k', 'intro', 0, 180000, 180000, '{}', 'force-off-lib-job', 100, '{}')",
                rusqlite::params![&files[2], &f2.version.source_version],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(!store.has_pending_initial_season_captures(media, 1).unwrap());
    assert!(
        store
            .create_probe_job(
                "recapture-job",
                "marker_refresh",
                &media.to_string(),
                Some(1),
                &format!("ledger:{}", files[2]),
                &[fp_spec(&files[2], false)],
            )
            .unwrap()
    );
    assert!(
        store.has_pending_initial_season_captures(media, 1).unwrap(),
        "recapture with reuse_fingerprint_cache=0 must count as pending initial capture"
    );
}

#[test]
fn round1_audit_requeue_deferred_season_analysis_unblocks_after_sibling_failure() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let (media, files) = seed_tv_season(dir.path(), &store);
    let lib_id = store
        .file_coverage_by_id(files[0].parse().unwrap())
        .unwrap()
        .unwrap()
        .file
        .library_id;
    store
        .set_library_intro_settings(&lib_id.to_string(), true, true)
        .unwrap();

    assert!(
        store
            .create_probe_job(
                "ep1-deferred",
                "fingerprint_probe",
                &media.to_string(),
                Some(1),
                &format!("ledger:{}", files[0]),
                &[fp_spec(&files[0], true)],
            )
            .unwrap()
    );
    let deferred_plan = serde_json::json!({
        "sampling_mode": "adaptive",
        "selected_samples": ["s1"],
        "policy": marker::SamplingPolicy::default(),
        "searches": [{
            "kind": "intro",
            "windows": [{"start_ms": 0, "end_ms": 180000}],
            "pending": null,
            "pending_phase": null,
            "terminal_reason": null,
            "deferred_for_siblings": true
        }]
    })
    .to_string();
    let outcome = serde_json::json!({ "status": "uncertain" }).to_string();
    let ctx = serde_json::json!({ "context_key": "ctx-1" }).to_string();
    store
        .with_library_write(|db| {
            db.library.execute(
                "UPDATE probe_job_units
                 SET stage='analysis', status='succeeded',
                     sampling_plan_json=?2, detection_outcome_json=?3, analysis_context_json=?4
                 WHERE job_id='ep1-deferred' AND file_id=?1",
                rusqlite::params![&files[0], &deferred_plan, &outcome, &ctx],
            )?;
            db.library.execute(
                "UPDATE probe_jobs SET status='succeeded' WHERE id='ep1-deferred'",
                [],
            )?;
            Ok(())
        })
        .unwrap();

    assert!(
        store
            .create_probe_job(
                "ep2-pending",
                "fingerprint_probe",
                &media.to_string(),
                Some(1),
                &format!("ledger:{}", files[1]),
                &[fp_spec(&files[1], true)],
            )
            .unwrap()
    );
    assert_eq!(store.requeue_deferred_season_analysis(media, 1).unwrap(), 0);

    store
        .with_library_write(|db| {
            db.library.execute(
                "UPDATE probe_job_units SET status='failed', error='decode_err' WHERE job_id='ep2-pending'",
                [],
            )?;
            db.library.execute(
                "UPDATE probe_jobs SET status='failed' WHERE id='ep2-pending'",
                [],
            )?;
            Ok(())
        })
        .unwrap();

    assert_eq!(store.requeue_deferred_season_analysis(media, 1).unwrap(), 1);
    let active = store
        .active_probe_unit_for_ledger(&files[0])
        .unwrap()
        .expect("deferred ep1 must be requeued directly into analysis");
    assert_eq!(active.stage, ProbeDispatchStage::Analysis);
    assert!(
        !active
            .sampling_plan_json
            .as_deref()
            .unwrap_or("")
            .contains("deferred_for_siblings"),
        "requeued plan must clear deferred_for_siblings to avoid loops"
    );
    assert_eq!(store.requeue_deferred_season_analysis(media, 1).unwrap(), 0);
}
