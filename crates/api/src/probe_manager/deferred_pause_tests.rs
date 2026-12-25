#[test]
fn round31_cancel_deferred_while_dispatch_paused_cannot_rearm_on_resume() {
    for cancel in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(data.path()).unwrap());
        let manager = ProbeManager::new_deferred(Arc::clone(&store)).unwrap();
        let media = MediaId::new();
        seed_probe_library(&store, &dir, media, MediaKind::Tv);
        let file = store::test_support::publish_fixture_file(
            &store,
            &store::test_support::FixtureFile {
                media_id: media,
                path: dir.path().join("S01E01.mkv").display().to_string(),
                season: Some(1),
                episode: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        let id = file.file_id.to_string();
        let job = "pause-waiting";
        let spec = store::ProbeJobUnitSpec {
            ledger_id: &id,
            kind: "tv",
            force_fingerprint: true,
            reuse_fingerprint_cache: true,
            overwrite_markers: false,
            reuse_media_info_cache: true,
        };
        assert!(
            store
                .create_probe_job(
                    job,
                    "fingerprint_probe",
                    &media.to_string(),
                    Some(1),
                    &format!("ledger:{id}"),
                    &[spec]
                )
                .unwrap()
        );
        assert!(
            store
                .start_probe_unit(job, &id, store::ProbeDispatchStage::Fingerprint)
                .unwrap()
        );
        record_sibling_sample(&store, job, &id, &file.version.source_version);
        let request = store::ProbeAnalysisRequest {
            dispatch: store::ProbeDispatchId {
                job_id: job.into(),
                ledger_id: id.clone(),
                stage: store::ProbeDispatchStage::Fingerprint,
            },
            target: store.file_coverage_by_id(file.file_id).unwrap().unwrap(),
            season: 1,
            sampling_mode: "adaptive".into(),
            analysis_policy_key: "policy".into(),
            analysis_policy_json: serde_json::to_string(&marker::SamplingPolicy::default())
                .unwrap(),
            capture_context_key: String::new(),
            required_kinds: vec![],
            selected_audio_index: None,
        };
        let participant = store.prepare_probe_analysis(&request).unwrap();
        assert!(store.advance_probe_unit_to_analysis(&participant).unwrap());
        assert!(
            store
                .put_probe_sampling_plan(
                    job,
                    &id,
                    r#"{"searches":[{"deferred_for_siblings":true}]}"#
                )
                .unwrap()
        );
        assert!(
            store
                .put_probe_detection_outcome(job, &id, r#"{"status":"uncertain"}"#)
                .unwrap()
        );
        store.finish_probe_unit(job, &id, true, None).unwrap();
        let publish = |paused| {
            manager.publish_fingerprint_settings(crate::probe_settings::FingerprintProbeSettings {
                workers: 1,
                paused,
            });
            manager.reconcile_fingerprint_dispatch_after_settings();
        };
        publish(true);
        manager.wake_ready_deferred_seasons();
        assert!(store.active_probe_unit_for_ledger(&id).unwrap().is_none());
        if cancel {
            let summary = store
                .cancel_fingerprint_probe_work(&Default::default(), "manual_cancel")
                .unwrap();
            manager.purge_cancelled_fingerprint(&summary, true);
        }
        publish(false);
        assert_eq!(
            store.active_probe_unit_for_ledger(&id).unwrap().is_none(),
            cancel
        );
    }
}

fn record_sibling_sample(store: &Store, job: &str, file: &str, version: &str) {
    let mut attempt = store::StoredFingerprintAttempt {
        attempt_id: "pause-attempt".into(),
        job_id: job.into(),
        ledger_id: file.into(),
        kind: "intro".into(),
        window_start_ms: 0,
        window_end_ms: 40_000,
        phase: "seed_capture".into(),
        started_at_ms: 1_000,
        finished_at_ms: None,
        status: "running".into(),
        error_kind: None,
        metrics_json: serde_json::to_string(&marker::CaptureMetrics::default()).unwrap(),
    };
    store.begin_fingerprint_attempt(&attempt).unwrap();
    attempt.status = "succeeded".into();
    attempt.finished_at_ms = Some(2_000);
    let sample = store::StoredFingerprintSample {
        sample_id: "pause-intro".into(),
        ledger_id: file.into(),
        source_version: version.into(),
        capture_profile_key: "pause-profile".into(),
        kind: "intro".into(),
        window_start_ms: 0,
        window_end_ms: 40_000,
        pcm_duration_ms: Some(40_000),
        fingerprint: vec![1, 2, 3],
        captured_job_id: job.into(),
        captured_at_ms: 2_000,
        metrics_json: serde_json::to_string(&marker::CaptureMetrics::default()).unwrap(),
    };
    store
        .complete_fingerprint_attempt(&attempt, Some(&sample))
        .unwrap();
}
