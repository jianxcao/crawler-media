use super::*;
use api::probe_manager::AutoFingerprintAdmission;
use api::probe_manager::clock::FakeClock;
use api::probe_manager::policy::{ProbeRequestOrigin, ProbeRequestResult};

fn fixture_with_missing_fingerprints() -> (Fixture, store::ProbeStageKey, domain::FileCoverage) {
    let fixture = Fixture::new();
    let file = fixture.file(1);
    fixture.cache(&file, Some(2_400_000));
    let store = fixture.state.store();
    store
        .set_library_intro_settings(&fixture.library, true, true)
        .unwrap();
    store
        .save_raw_scrape_settings(
            r#"{"fingerprint_sampling_mode":"full_window","fingerprint_duration_secs":180}"#,
        )
        .unwrap();
    let key = store::ProbeStageKey {
        ledger_id: file.file_id.to_string(),
        context_key: api::fingerprint_job::fingerprint_cache_key_with_profile(
            &file.version.source_version,
            180,
            Some(2_400_000),
            &api::fingerprint_job::profile_for_source(None),
        ),
        stage: store::ProbeStage::Intro,
    };
    let row = store.file_coverage_by_id(file.file_id).unwrap().unwrap();
    (fixture, key, row)
}

fn record_intro_failure(store: &store::Store, key: &store::ProbeStageKey, now: i64) {
    assert!(store.claim_probe_stage(key, "intro-fixture", now).unwrap());
    assert!(
        store
            .finish_probe_stage(
                key,
                "intro-fixture",
                &store::ProbeStageCompletion::Failed {
                    error_kind: "fixture".into(),
                    error: "capture unavailable".into(),
                },
                now,
            )
            .unwrap()
    );
}

#[test]
fn both_automatic_probe_paths_wait_for_failed_intro() {
    let (fixture, key, row) = fixture_with_missing_fingerprints();
    let store = fixture.state.store();
    let probe = &fixture.state.probe;
    let clock = Arc::new(FakeClock::new(1_000_000));
    probe.set_clock(clock.clone());

    let mut now = 1_000_000;
    for delay in [60_000, 300_000, 900_000, 3_600_000] {
        record_intro_failure(&store, &key, now);
        let deadline = now + delay;
        clock.set(deadline - 1);
        assert_eq!(
            probe.enqueue_auto_fingerprint_for_file(&row).unwrap(),
            AutoFingerprintAdmission::Deferred
        );
        assert_eq!(
            probe
                .request_probe(&row, ProbeRequestOrigin::Detail)
                .unwrap(),
            ProbeRequestResult::Waiting {
                next_retry_at_ms: deadline
            }
        );
        assert_eq!(store.fingerprint_queue_counts().unwrap().total_pending, 0);
        now = deadline;
    }
    record_intro_failure(&store, &key, now);
    let outro_key = store::ProbeStageKey {
        stage: store::ProbeStage::Outro,
        ..key
    };
    let mut outro_now = 1_000_000;
    for delay in [60_000, 300_000, 900_000, 3_600_000] {
        record_intro_failure(&store, &outro_key, outro_now);
        outro_now += delay;
    }
    record_intro_failure(&store, &outro_key, outro_now);
    clock.set(now.max(outro_now) + 24 * 60 * 60 * 1000);
    assert_eq!(
        probe.enqueue_auto_fingerprint_for_file(&row).unwrap(),
        AutoFingerprintAdmission::Ineligible
    );
    assert_eq!(
        probe
            .request_probe(&row, ProbeRequestOrigin::Detail)
            .unwrap(),
        ProbeRequestResult::Exhausted
    );
    assert_eq!(store.fingerprint_queue_counts().unwrap().total_pending, 0);
    assert!(matches!(
        probe
            .request_probe(&row, ProbeRequestOrigin::ManualRetry)
            .unwrap(),
        ProbeRequestResult::Queued { .. }
    ));
}

#[test]
fn automatic_fingerprint_can_queue_once_at_intro_retry_deadline() {
    let (fixture, key, row) = fixture_with_missing_fingerprints();
    let store = fixture.state.store();
    let probe = &fixture.state.probe;
    let clock = Arc::new(FakeClock::new(1_060_000));
    probe.set_clock(clock);
    record_intro_failure(&store, &key, 1_000_000);

    assert_eq!(
        probe.enqueue_auto_fingerprint_for_file(&row).unwrap(),
        AutoFingerprintAdmission::Queued
    );
    assert_eq!(
        probe.enqueue_auto_fingerprint_for_file(&row).unwrap(),
        AutoFingerprintAdmission::Covered
    );
    assert_eq!(store.fingerprint_queue_counts().unwrap().total_pending, 1);
}

#[test]
fn cancel_stops_automatically_queued_intro_retry() {
    let (fixture, key, row) = fixture_with_missing_fingerprints();
    let store = fixture.state.store();
    for ob in store.scan_probe_obligations(10).unwrap() {
        assert!(store.ack_scan_probe_obligation_if_current(&ob).unwrap());
    }
    let probe = &fixture.state.probe;
    let clock = Arc::new(FakeClock::new(1_060_000));
    probe.set_clock(clock.clone());
    record_intro_failure(&store, &key, 1_000_000);
    probe.pause_fingerprint();
    assert_eq!(
        probe.enqueue_auto_fingerprint_for_file(&row).unwrap(),
        AutoFingerprintAdmission::Queued
    );
    let app = router(fixture.state.clone());
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/probe/fingerprint/cancel",
                Some("management-secret"),
                json!({"file_id": row.file.file_id}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        assert_eq!(body["data"]["cancelled_units"], 1, "{body}");
        assert_eq!(store.fingerprint_queue_counts().unwrap().total_pending, 0);
        let response = app
            .oneshot(request(
                "POST",
                "/api/v1/probe/fingerprint/resume",
                Some("management-secret"),
                json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            probe.dispatch_due(1_060_001, 10).unwrap(),
            0,
            "cancelled retry resurrected"
        );
    });
}

#[test]
fn adaptive_outro_respects_backoff() {
    for auto in [false, true] {
        let (fixture, key, row) = fixture_with_missing_fingerprints();
        let store = fixture.state.store();
        store
            .save_raw_scrape_settings(
                r#"{"fingerprint_sampling_mode":"adaptive","fingerprint_duration_secs":180}"#,
            )
            .unwrap();
        let probe = &fixture.state.probe;
        probe.set_clock(Arc::new(FakeClock::new(1_059_999)));
        assert!(
            store
                .claim_probe_stage(&key, "intro-ok", 1_000_000)
                .unwrap()
        );
        assert!(
            store
                .finish_probe_stage(
                    &key,
                    "intro-ok",
                    &store::ProbeStageCompletion::Succeeded,
                    1_000_000,
                )
                .unwrap()
        );
        let outro = store::ProbeStageKey {
            stage: store::ProbeStage::Outro,
            ..key
        };
        record_intro_failure(&store, &outro, 1_000_000);
        assert_eq!(
            store
                .get_probe_stage(&outro)
                .unwrap()
                .unwrap()
                .next_retry_at_ms,
            Some(1_060_000)
        );
        if auto {
            assert_eq!(
                probe.enqueue_auto_fingerprint_for_file(&row).unwrap(),
                AutoFingerprintAdmission::Deferred
            );
        } else {
            assert_eq!(
                probe
                    .request_probe(&row, ProbeRequestOrigin::Detail)
                    .unwrap(),
                ProbeRequestResult::Waiting {
                    next_retry_at_ms: 1_060_000,
                }
            );
        }
        assert_eq!(store.fingerprint_queue_counts().unwrap().total_pending, 0);
    }
}

#[test]
fn cancel_after_claim_preserves_newer_lease_and_survives_restart() {
    let (fixture, key, row) = fixture_with_missing_fingerprints();
    let store = fixture.state.store();
    let data_dir = fixture._tmp.path().join("data");
    for ob in store.scan_probe_obligations(10).unwrap() {
        assert!(store.ack_scan_probe_obligation_if_current(&ob).unwrap());
    }
    record_intro_failure(&store, &key, 1_000_000);
    let claimed = store
        .claim_due_probe_stages_for_queues(1_060_000, 600_000, 10, false, true, None)
        .unwrap();
    assert_eq!(claimed.len(), 1);
    let claimed_token = claimed[0].dispatch_claim_token.clone().unwrap();
    let lease_until = 1_060_000 + 600_000;
    assert!(
        store
            .library_write(|db| db.has_leased_due_probe_stage(
                &key,
                lease_until,
                claimed[0].retry_fingerprint,
                &claimed_token
            ))
            .unwrap()
    );
    // Cancel after claim: old lease must fail verification and retry must not resurrect.
    store.defer_auto_fingerprint(&row, 1_060_000).unwrap();
    let summary = store
        .cancel_fingerprint_probe_work(
            &store::FingerprintCancelScope {
                file_id: Some(row.file.file_id.to_string()),
                ..Default::default()
            },
            "manual_cancel",
        )
        .unwrap();
    assert_eq!(summary.cancelled_units, 1);
    assert!(
        !store
            .library_write(|db| db.has_leased_due_probe_stage(
                &key,
                lease_until,
                claimed[0].retry_fingerprint,
                &claimed_token
            ))
            .unwrap()
    );
    let stage = store.get_probe_stage(&key).unwrap().unwrap();
    assert_eq!(stage.status, store::ProbeStageStatus::Cancelled);
    assert_eq!(stage.failure_count, 1);
    assert_eq!(stage.next_retry_at_ms, None);

    // Reopen Store (restart recovery): cancelled retry remains retired.
    let reopened = store::Store::open(&data_dir).unwrap();
    assert!(
        reopened
            .claim_due_probe_stages(i64::MAX / 2, 600_000, 10)
            .unwrap()
            .is_empty()
    );
    // A newer lease recorded later must NOT be cleared by the stale lease check.
    record_intro_failure(&reopened, &key, 2_000_000);
    let newer = reopened
        .claim_due_probe_stages_for_queues(2_300_000, 600_000, 10, false, true, None)
        .unwrap();
    assert_eq!(newer.len(), 1);
    let newer_token = newer[0].dispatch_claim_token.clone().unwrap();
    let newer_lease = 2_300_000 + 600_000;
    assert!(
        !reopened
            .library_write(|db| db.has_leased_due_probe_stage(
                &key,
                lease_until,
                claimed[0].retry_fingerprint,
                &claimed_token
            ))
            .unwrap()
    );
    assert!(
        reopened
            .library_write(|db| db.has_leased_due_probe_stage(
                &key,
                newer_lease,
                newer[0].retry_fingerprint,
                &newer_token
            ))
            .unwrap()
    );
}

#[test]
fn cancel_scan_keeps_metadata_only_sibling_and_new_version_reset() {
    let fixture = Fixture::new();
    let store = fixture.state.store();
    store
        .set_library_intro_settings(&fixture.library, true, true)
        .unwrap();
    let first = fixture.file(1);
    let second = fixture.file(2);
    store
        .arm_scan_probe_obligation(&first.file_id.to_string(), 1_000, "publish")
        .unwrap();
    store
        .arm_scan_probe_obligation(&second.file_id.to_string(), 1_001, "publish")
        .unwrap();
    // First has missing metadata and a pending publish scan obligation.
    let ob_before = store
        .scan_probe_obligations(10)
        .unwrap()
        .into_iter()
        .find(|ob| ob.ledger_id == first.file_id)
        .unwrap();
    assert!(!ob_before.fingerprint_cancelled);

    let summary = store
        .cancel_fingerprint_probe_work(
            &store::FingerprintCancelScope {
                file_id: Some(first.file_id.to_string()),
                ..Default::default()
            },
            "manual_cancel",
        )
        .unwrap();
    assert_eq!(summary.cancelled_units, 0);
    let ob_after = store
        .scan_probe_obligations(10)
        .unwrap()
        .into_iter()
        .find(|ob| ob.ledger_id == first.file_id)
        .unwrap();
    assert!(ob_after.fingerprint_cancelled);
    // Sibling scan obligation must stay uncancelled.
    let ob_sibling = store
        .scan_probe_obligations(10)
        .unwrap()
        .into_iter()
        .find(|ob| ob.ledger_id == second.file_id)
        .unwrap();
    assert!(!ob_sibling.fingerprint_cancelled);

    // Stale pre-cancel snapshot cannot ack or authorize fingerprint.
    assert!(
        !store
            .library_write(|db| db.scan_probe_obligation_allows_fingerprint(&ob_before))
            .unwrap()
    );
    // Dispatching the cancelled scan queues pure metadata ONLY (no fingerprint handoff).
    // Clear sibling scan obligation first so dispatch_once targets only `first`.
    assert!(
        store
            .ack_scan_probe_obligation_if_current(&ob_sibling)
            .unwrap()
    );
    let acked = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(api::scan_probe_dispatch::dispatch_once(
            fixture.state.clone(),
        ))
        .unwrap();
    assert_eq!(acked, 1);
    assert!(store.scan_probe_obligations(10).unwrap().is_empty());
    let unit = store
        .active_probe_unit_for_ledger(&first.file_id.to_string())
        .unwrap()
        .unwrap();
    assert!(!unit.force_fingerprint);
    assert_eq!(unit.stage, store::ProbeDispatchStage::Metadata);

    // A new source version resets fingerprint_cancelled = 0 so scanning can fingerprint again.
    store
        .arm_scan_probe_obligation(&first.file_id.to_string(), 5_000, "manual_rescan")
        .unwrap();
    let rearmed = store
        .scan_probe_obligations(10)
        .unwrap()
        .into_iter()
        .find(|ob| ob.ledger_id == first.file_id)
        .unwrap();
    assert!(!rearmed.fingerprint_cancelled);
    assert!(
        store
            .library_write(|db| db.scan_probe_obligation_allows_fingerprint(&rearmed))
            .unwrap()
    );
}

#[test]
fn adaptive_backoff_covers_reusable_sample_short_episode_exhaustion_and_claim_race() {
    // 1. Short episode (duration <= 180 + 30s): Outro failure must NOT block Intro.
    let fixture = Fixture::new();
    let file = fixture.file(1);
    fixture.cache(&file, Some(200_000));
    let store = fixture.state.store();
    store
        .set_library_intro_settings(&fixture.library, true, true)
        .unwrap();
    store
        .save_raw_scrape_settings(
            r#"{"fingerprint_sampling_mode":"adaptive","fingerprint_duration_secs":180}"#,
        )
        .unwrap();
    let short_outro = store::ProbeStageKey {
        ledger_id: file.file_id.to_string(),
        context_key: api::fingerprint_job::fingerprint_cache_key_with_profile(
            &file.version.source_version,
            180,
            Some(200_000),
            &api::fingerprint_job::profile_for_source(None),
        ),
        stage: store::ProbeStage::Outro,
    };
    record_intro_failure(&store, &short_outro, 1_000_000);
    let clock = Arc::new(FakeClock::new(1_000_001));
    fixture.state.probe.set_clock(clock);
    let short_row = store.file_coverage_by_id(file.file_id).unwrap().unwrap();
    assert_eq!(
        fixture
            .state
            .probe
            .enqueue_auto_fingerprint_for_file(&short_row)
            .unwrap(),
        AutoFingerprintAdmission::Queued
    );

    // 2. Adaptive 60/300/900/3600s backoff + 5th exhaustion + claim race preserves failure_count.
    let (fixture, _, row) = fixture_with_missing_fingerprints();
    let store = fixture.state.store();
    let source_facts = marker::CaptureSourceFacts {
        audio_stream_index: 0,
        format_start_time_us: Some(0),
        stream_start_pts: Some(0),
        stream_time_base: Some("1/16000".into()),
        codec_name: Some("aac".into()),
        native_sample_rate: Some(48_000),
        audio_channels: Some(2),
        provenance: "fixture".into(),
    };
    store
        .put_file_meta_versioned(
            &row.file.file_id.to_string(),
            &library::Tracks {
                video: Some(library::VideoTrack::default()),
                audio: vec![library::AudioTrack {
                    capture_source: Some(source_facts.clone()),
                    stream_index: Some(0),
                    codec: Some("aac".into()),
                    channels: Some(2),
                    language: Some("eng".into()),
                    sample_rate: Some("48000".into()),
                    is_default: true,
                    ..Default::default()
                }],
                subtitles: vec![],
            },
            Some(&row.file.version.source_version),
            Some(2_400_000),
        )
        .unwrap();
    store
        .save_raw_scrape_settings(
            r#"{"fingerprint_sampling_mode":"adaptive","fingerprint_duration_secs":180}"#,
        )
        .unwrap();
    let clock = Arc::new(FakeClock::new(1_000_000));
    fixture.state.probe.set_clock(clock.clone());
    let profile = api::fingerprint_job::profile_for_source(Some(&source_facts));
    let profile_key = api::fingerprint_job::capture_profile_key(&profile);
    let context_key = api::fingerprint_job::fingerprint_cache_key_with_profile(
        &row.file.version.source_version,
        180,
        Some(2_400_000),
        &profile,
    );
    let outro = store::ProbeStageKey {
        ledger_id: row.file.file_id.to_string(),
        context_key,
        stage: store::ProbeStage::Outro,
    };
    // Insert a reusable intro sample with matching audio source, profile & window.
    let metrics_json = serde_json::to_string(&marker::CaptureMetrics {
        time_mapping_version: profile.time_mapping_version,
        audio_stream_index: Some(0),
        source_facts: Some(source_facts),
        pcm_timeline: marker::PcmTimeline::Contiguous,
        contiguous_pcm_start_ms: Some(0),
        ..Default::default()
    })
    .unwrap();
    let sample = store::StoredFingerprintSample {
        sample_id: "intro-sample-1".into(),
        ledger_id: row.file.file_id.to_string(),
        source_version: row.file.version.source_version.clone(),
        capture_profile_key: profile_key,
        kind: "intro".into(),
        window_start_ms: 0,
        window_end_ms: 180_000,
        pcm_duration_ms: Some(180_000),
        fingerprint: vec![1, 2, 3, 4],
        captured_job_id: "prior-job".into(),
        captured_at_ms: 999_000,
        metrics_json: metrics_json.clone(),
    };
    store
        .begin_fingerprint_attempt(&store::StoredFingerprintAttempt {
            attempt_id: "att-1".into(),
            job_id: "prior-job".into(),
            ledger_id: row.file.file_id.to_string(),
            kind: "intro".into(),
            window_start_ms: 0,
            window_end_ms: 180_000,
            phase: "full_window".into(),
            started_at_ms: 999_000,
            finished_at_ms: None,
            status: "running".into(),
            error_kind: None,
            metrics_json: "{}".into(),
        })
        .unwrap();
    store
        .complete_fingerprint_attempt(
            &store::StoredFingerprintAttempt {
                attempt_id: "att-1".into(),
                job_id: "prior-job".into(),
                ledger_id: row.file.file_id.to_string(),
                kind: "intro".into(),
                window_start_ms: 0,
                window_end_ms: 180_000,
                phase: "full_window".into(),
                started_at_ms: 999_000,
                finished_at_ms: Some(999_500),
                status: "succeeded".into(),
                error_kind: None,
                metrics_json,
            },
            Some(&sample),
        )
        .unwrap();

    let mut now = 1_000_000;
    for delay in [60_000, 300_000, 900_000, 3_600_000] {
        record_intro_failure(&store, &outro, now);
        let deadline = now + delay;
        clock.set(deadline - 1);
        assert_eq!(
            fixture
                .state
                .probe
                .enqueue_auto_fingerprint_for_file(&row)
                .unwrap(),
            AutoFingerprintAdmission::Deferred
        );
        assert_eq!(
            fixture
                .state
                .probe
                .request_probe(&row, ProbeRequestOrigin::Detail)
                .unwrap(),
            ProbeRequestResult::Waiting {
                next_retry_at_ms: deadline
            }
        );
        now = deadline;
    }
    record_intro_failure(&store, &outro, now);
    clock.set(now + 24 * 60 * 60 * 1000);
    assert_eq!(
        fixture
            .state
            .probe
            .enqueue_auto_fingerprint_for_file(&row)
            .unwrap(),
        AutoFingerprintAdmission::Ineligible
    );
    assert_eq!(
        fixture
            .state
            .probe
            .request_probe(&row, ProbeRequestOrigin::Detail)
            .unwrap(),
        ProbeRequestResult::Exhausted
    );
    // Race: an already-admitted non-explicit job attempting to claim an exhausted stage
    // gets Exhausted without bumping failure_count.
    let ledger = row.file.file_id.to_string();
    assert!(
        store
            .library_write(|db| {
                db.create_probe_job_at_stage(
                    "auto-race",
                    "fingerprint_probe",
                    &fixture.media.to_string(),
                    Some(1),
                    "race",
                    &[store::ProbeJobUnitSpec {
                        ledger_id: &ledger,
                        kind: "tv",
                        force_fingerprint: true,
                        reuse_fingerprint_cache: true,
                        overwrite_markers: false,
                        reuse_media_info_cache: true,
                    }],
                    store::ProbeDispatchStage::Fingerprint,
                )
            })
            .unwrap()
    );
    assert!(
        store
            .start_probe_unit("auto-race", &ledger, store::ProbeDispatchStage::Fingerprint)
            .unwrap()
    );
    assert_eq!(
        store
            .library_write(|db| db.claim_admitted_capture_stage(&outro, "auto-race", now))
            .unwrap(),
        store::CaptureStageClaim::Exhausted
    );
    assert_eq!(
        store
            .get_probe_stage(&outro)
            .unwrap()
            .unwrap()
            .failure_count,
        5
    );
}

#[path = "intro_backoff_review.rs"]
mod review;
