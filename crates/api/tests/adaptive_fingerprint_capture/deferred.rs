use super::*;
use store::{ProbeAnalysisRequest, ProbeDispatchId, ProbeDispatchStage, ProbeJobUnitSpec};

fn admit_fingerprint(store: &Store, req: &EpisodeCaptureRequest) {
    let file = req.row.file.file_id.to_string();
    let media = req.row.file.media_id;
    let job = &req.job_id;
    let spec = ProbeJobUnitSpec {
        ledger_id: &file,
        kind: "tv",
        force_fingerprint: true,
        reuse_fingerprint_cache: req.capture_policy == CapturePolicy::ReuseValid,
        overwrite_markers: true,
        reuse_media_info_cache: true,
    };
    assert!(
        store
            .create_probe_job(
                job,
                "fingerprint_probe",
                &media.to_string(),
                Some(1),
                &format!("ledger:{file}"),
                &[spec]
            )
            .unwrap()
    );
    assert!(
        store
            .start_probe_unit(job, &file, ProbeDispatchStage::Fingerprint)
            .unwrap()
    );
}

fn queue_deferred_fallback(
    store: &Store,
    req: &EpisodeCaptureRequest,
    head: &marker::EpisodeEvidence,
    next: &SampleWindow,
) -> String {
    let file = req.row.file.file_id.to_string();
    let media = req.row.file.media_id;
    let job = &req.job_id;
    let participant = store
        .prepare_probe_analysis(&ProbeAnalysisRequest {
            dispatch: ProbeDispatchId {
                job_id: job.clone(),
                ledger_id: file.clone(),
                stage: ProbeDispatchStage::Fingerprint,
            },
            target: store
                .file_coverage_by_id(req.row.file.file_id)
                .unwrap()
                .unwrap(),
            season: 1,
            sampling_mode: "adaptive".into(),
            analysis_policy_key: api::fingerprint_job::analysis_policy_key(&req.policy),
            analysis_policy_json: serde_json::to_string(&req.policy).unwrap(),
            capture_context_key: String::new(),
            required_kinds: vec![],
            selected_audio_index: None,
        })
        .unwrap()
        .select_samples(std::slice::from_ref(&head.sample_id))
        .unwrap();
    assert!(store.advance_probe_unit_to_analysis(&participant).unwrap());
    let plan = serde_json::json!({
        "sampling_mode":"adaptive", "policy":req.policy, "selected_samples":[head.sample_id],
        "searches":[{"kind":"intro","windows":[head.capture.window],"deferred_for_siblings":true}]
    });
    assert!(
        store
            .put_probe_sampling_plan(job, &file, &plan.to_string())
            .unwrap()
    );
    assert!(
        store
            .put_probe_detection_outcome(job, &file, r#"{"status":"uncertain"}"#)
            .unwrap()
    );
    assert!(store.finish_probe_unit(job, &file, true, None).unwrap().1);
    assert_eq!(
        store.requeue_all_ready_deferred_seasons().unwrap(),
        [(media, 1)]
    );
    let successor = store.active_probe_unit_for_ledger(&file).unwrap().unwrap();
    // Supply the planner's next window but leave policy selection to the real worker.
    let mut plan: serde_json::Value =
        serde_json::from_str(&successor.sampling_plan_json.unwrap()).unwrap();
    plan["searches"][0]["pending"] = serde_json::json!(next);
    plan["searches"][0]["pending_phase"] = serde_json::json!("fallback_full_window");
    let participants = store
        .probe_analysis_participants(media, 1, None, 1)
        .unwrap();
    let claim = store
        .claim_probe_analysis("fallback", &participants)
        .unwrap()
        .unwrap();
    assert!(
        store
            .request_probe_analysis_capture(&claim, participants[0].dispatch(), &plan.to_string())
            .unwrap()
    );
    successor.job_id
}

#[tokio::test]
async fn round32_deferred_recapture_requires_new_job_evidence() {
    use api::fingerprint_job::adaptive::capture_or_reuse_segment_sample;
    for policy in [CapturePolicy::ReuseValid, CapturePolicy::Recapture] {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let store = Arc::new(Store::open(&data).unwrap());
        let (ctx, mut req) = capture_fixture(&store);
        // Unknown duration: only Intro is applicable.
        req.media_duration_ms = None;
        let file = req.row.file.file_id.to_string();
        let tracks = store.get_file_meta(&file).unwrap().unwrap();
        store
            .put_file_meta_versioned(&file, &tracks, Some(&req.source_version), None)
            .unwrap();
        let next = SampleWindow::new(120_000, 420_000);
        let old = capture_or_reuse_segment_sample(
            &ctx,
            &EpisodeCaptureRequest {
                job_id: "previous".into(),
                ..req.clone()
            },
            marker::SegmentKind::Intro,
            &next,
            "fallback_full_window",
            &mut 0,
            4,
        )
        .await
        .unwrap();
        req.capture_policy = policy;
        admit_fingerprint(&store, &req);
        let head = capture_episode_adaptive(&ctx, &req)
            .await
            .unwrap()
            .intro_evidence
            .unwrap();
        let successor_job_id = queue_deferred_fallback(&store, &req, &head, &next);
        drop(ctx);
        drop(store);
        let state = build_probe_state(
            data,
            temp.path().join("stage"),
            Arc::new(MockEngine::new(0)),
        );
        wait_unit_idle(&state, &file).await;
        state.probe.shutdown_workers().await.unwrap();
        let unit = state
            .store()
            .probe_job_units(&successor_job_id)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(unit.status, "succeeded", "{:?}", unit.error);
        let plan: serde_json::Value =
            serde_json::from_str(&unit.sampling_plan_json.unwrap()).unwrap();
        assert_eq!(plan["selected_samples"][0], head.sample_id);
        let id = plan["selected_samples"][1].as_str().unwrap();
        let sample = state.store().fingerprint_sample_by_id(id).unwrap().unwrap();
        assert_eq!(
            (sample.window_start_ms, sample.window_end_ms),
            (120_000, 420_000)
        );
        if policy == CapturePolicy::ReuseValid {
            assert_eq!(sample.sample_id, old.sample_id);
            assert_eq!(sample.captured_job_id, "previous");
        } else {
            assert_eq!(sample.captured_job_id, successor_job_id);
            assert_ne!(sample.sample_id, old.sample_id);
        }
    }
}

#[tokio::test]
async fn round34_deferred_transfer_preserves_physical_attempt_limit() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let store = Arc::new(Store::open(&data).unwrap());
    let (ctx, mut req) = capture_fixture(&store);
    req.media_duration_ms = None;
    req.capture_policy = CapturePolicy::Recapture;
    let file = req.row.file.file_id.to_string();
    let tracks = store.get_file_meta(&file).unwrap().unwrap();
    store
        .put_file_meta_versioned(&file, &tracks, Some(&req.source_version), None)
        .unwrap();
    admit_fingerprint(&store, &req);
    for n in 0..3 {
        store
            .begin_fingerprint_attempt(&store::StoredFingerprintAttempt {
                attempt_id: format!("old-interrupted-{n}"),
                job_id: req.job_id.clone(),
                ledger_id: file.clone(),
                kind: "intro".into(),
                window_start_ms: 0,
                window_end_ms: 180_000,
                phase: "initial".into(),
                started_at_ms: n,
                finished_at_ms: Some(n),
                status: "interrupted".into(),
                error_kind: None,
                metrics_json: "{}".into(),
            })
            .unwrap();
    }
    let head = capture_episode_adaptive(&ctx, &req)
        .await
        .unwrap()
        .intro_evidence
        .unwrap();
    assert_eq!(
        store
            .list_fingerprint_attempts_for_job(&req.job_id)
            .unwrap()
            .len(),
        4
    );
    let next = SampleWindow::new(120_000, 420_000);
    let successor_job_id = queue_deferred_fallback(&store, &req, &head, &next);
    drop(ctx);
    drop(store);

    let state = build_probe_state(
        data,
        temp.path().join("stage"),
        Arc::new(MockEngine::new(0)),
    );
    wait_unit_idle(&state, &file).await;
    state.probe.shutdown_workers().await.unwrap();
    let attempts = state
        .store()
        .list_fingerprint_attempts_for_job(&successor_job_id)
        .unwrap();
    assert!(attempts.iter().all(|a| a.kind != "intro"), "{attempts:?}");
    let unit = state
        .store()
        .probe_job_units(&successor_job_id)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(unit.status, "succeeded", "{:?}", unit.error);
}
