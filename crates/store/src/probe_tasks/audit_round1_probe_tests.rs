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

fn finish_deferred_unit(store: &Store, job: &str, file: &str, context: &str) {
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
    store
        .with_library_write(|db| {
            db.library.execute(
                "UPDATE probe_job_units SET stage='analysis',analysis_context_json=?3
                 WHERE job_id=?1 AND file_id=?2",
                rusqlite::params![job, file, context],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(
        store
            .put_probe_sampling_plan(job, file, &deferred_plan)
            .unwrap()
    );
    assert!(
        store
            .put_probe_detection_outcome(job, file, &outcome)
            .unwrap()
    );
    assert!(store.finish_probe_unit(job, file, true, None).unwrap().1);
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
    let ctx = serde_json::json!({ "context_key": "ctx-1" }).to_string();
    finish_deferred_unit(&store, "ep1-deferred", &files[0], &ctx);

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

#[path = "audit_round1_probe_tests/round31.rs"]
mod round31;

#[path = "audit_round1_metadata_tests.rs"]
mod audit_round1_metadata_tests;

fn seed_blocked_deferred(
    dir: &std::path::Path,
    store: &Store,
    reuse: bool,
) -> (MediaId, Vec<String>) {
    let (media, files) = seed_tv_season(dir, store);
    let lib_id = store
        .file_coverage_by_id(files[0].parse().unwrap())
        .unwrap()
        .unwrap()
        .file
        .library_id;
    // Library auto-detection is OFF!
    store
        .set_library_intro_settings(&lib_id.to_string(), false, false)
        .unwrap();

    // Ep1 is an explicit detection (overwrite_markers = true) deferred for Ep2.
    assert!(
        store
            .create_probe_job(
                "ep1-explicit-def",
                "fingerprint_probe",
                &media.to_string(),
                Some(1),
                &format!("ledger:{}", files[0]),
                &[fp_spec(&files[0], reuse)],
            )
            .unwrap()
    );
    let ctx = serde_json::json!({ "context_key": "ctx-exp" }).to_string();
    finish_deferred_unit(store, "ep1-explicit-def", &files[0], &ctx);

    // Ep2 is an active explicit recapture job -> blocks sweep initially.
    assert!(
        store
            .create_probe_job(
                "ep2-explicit-sib",
                "fingerprint_probe",
                &media.to_string(),
                Some(1),
                &format!("ledger:{}", files[1]),
                &[fp_spec(&files[1], false)],
            )
            .unwrap()
    );
    assert!(
        store
            .requeue_all_ready_deferred_seasons()
            .unwrap()
            .is_empty()
    );

    (media, files)
}

#[test]
fn round32_deferred_capture_policy() {
    for reuse in [false, true] {
        for reopen in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let data = dir.path().join("data");
            let mut store = Store::open(&data).unwrap();
            let (media, files) = seed_blocked_deferred(dir.path(), &store, reuse);
            if reopen {
                drop(store);
                store = Store::open(&data).unwrap();
                assert!(
                    store
                        .requeue_all_ready_deferred_seasons()
                        .unwrap()
                        .is_empty()
                );
            }
            store
                .cancel_fingerprint_probe_work(
                    &FingerprintCancelScope {
                        file_id: Some(files[1].clone()),
                        ..Default::default()
                    },
                    "manual_cancel",
                )
                .unwrap();
            assert_eq!(
                store.requeue_all_ready_deferred_seasons().unwrap(),
                [(media, 1)]
            );
            let active = store
                .active_probe_unit_for_ledger(&files[0])
                .unwrap()
                .unwrap();
            assert_ne!(active.job_id, "ep1-explicit-def");
            assert_eq!(active.stage, ProbeDispatchStage::Analysis);
            assert_eq!(active.reuse_fingerprint_cache, reuse, "reopen={reopen}");
            assert!(active.is_explicit_marker_detection());
            assert!(active.reuse_media_info_cache);
            assert!(
                store
                    .requeue_all_ready_deferred_seasons()
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(store.queued_analysis_unit_count().unwrap(), 1);
        }
    }
}

#[test]
fn round2_deferred_requeue_preserves_explicit_overwrite_in_auto_off_library_and_sweeps() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let (media, files) = seed_blocked_deferred(dir.path(), &store, false);

    // Admin cancels Ep2 via cancel_fingerprint_probe_work -> sweep MUST requeue Ep1 even in auto-off lib!
    store
        .cancel_fingerprint_probe_work(
            &FingerprintCancelScope {
                file_id: Some(files[1].clone()),
                ..Default::default()
            },
            "manual_cancel",
        )
        .unwrap();
    let woken = store.requeue_all_ready_deferred_seasons().unwrap();
    assert_eq!(woken, vec![(media, 1)]);
    let active = store
        .active_probe_unit_for_ledger(&files[0])
        .unwrap()
        .expect("explicit deferred unit must requeue in auto-off library");
    assert_eq!(active.stage, ProbeDispatchStage::Analysis);
    assert!(
        active.is_explicit_marker_detection(),
        "requeued unit must preserve overwrite_markers=true"
    );
    // Subsequent sweep must be empty (no spurious requeue or infinite loop).
    assert!(
        store
            .requeue_all_ready_deferred_seasons()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn round2_has_pending_initial_excludes_handoff_cancelled_and_same_job_captured_recapture() {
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

    // 1. Metadata-only unit with fingerprint_handoff_cancelled must NOT count as pending initial capture.
    assert!(
        store
            .create_probe_job(
                "meta-only-handoff",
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
    store
        .with_library_write(|db| {
            db.library.execute(
                "UPDATE probe_job_units SET error='fingerprint_handoff_cancelled:manual_cancel'
                 WHERE job_id='meta-only-handoff'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(
        !store.has_pending_initial_season_captures(media, 1).unwrap(),
        "fingerprint_handoff_cancelled metadata-only unit must not block season analysis"
    );

    // 2. Recapture job (reuse_fingerprint_cache=0) that ALREADY captured its initial intro sample
    //    for THIS job_id (e.g., now capturing fallback window 2) must NOT count as pending initial capture.
    let f1 = store
        .file_coverage_by_id(files[1].parse().unwrap())
        .unwrap()
        .unwrap()
        .file;
    assert!(
        store
            .create_probe_job(
                "recap-win2",
                "fingerprint_probe",
                &media.to_string(),
                Some(1),
                &format!("ledger:{}", files[1]),
                &[fp_spec(&files[1], false)],
            )
            .unwrap()
    );
    // Before this job has captured an intro sample, it DOES count as pending initial capture.
    assert!(store.has_pending_initial_season_captures(media, 1).unwrap());
    // Once this job records its initial intro sample (captured_job_id = 'recap-win2'),
    // fallback window 2 capture must NOT falsely trigger deferral!
    store
        .with_library_write(|db| {
            db.library.execute(
                "INSERT INTO fingerprint_samples (sample_id, file_id, source_version, capture_profile_key, kind, window_start_ms, window_end_ms, pcm_duration_ms, fingerprint_json, captured_job_id, captured_at_ms, metrics_json)
                 VALUES ('samp-recap', ?1, ?2, 'k', 'intro', 0, 180000, 180000, '{}', 'recap-win2', 100, '{}')",
                rusqlite::params![&files[1], &f1.version.source_version],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(
        !store.has_pending_initial_season_captures(media, 1).unwrap(),
        "recapture job with existing sample from same job_id must not falsely defer siblings"
    );
}

#[test]
fn round3_retired_deferred_unit_does_not_match_reader_sweep() {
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
                "ep1-retired-def",
                "fingerprint_probe",
                &media.to_string(),
                Some(1),
                &format!("ledger:{}", files[0]),
                &[fp_spec(&files[0], true)],
            )
            .unwrap()
    );
    let retired_ctx =
        serde_json::json!({ "context_key": "ctx-ret", "marker_target_retired": 1 }).to_string();
    finish_deferred_unit(&store, "ep1-retired-def", &files[0], &retired_ctx);

    // Reader sweep must skip retired deferred unit cleanly and return empty.
    assert!(
        store
            .requeue_all_ready_deferred_seasons()
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .active_probe_unit_for_ledger(&files[0])
            .unwrap()
            .is_none()
    );
}
