use super::*;

#[test]
fn intro_only_observation_cannot_claim_a_later_complete_target_handoff() {
    let f = Fixture::new();
    let mut request = f.captured(1);
    request.sampling_mode = "adaptive".into();
    let head = model_bundle::capture(&f.store, &request.target.file, 1);
    let observed_head = f
        .store
        .prepare_probe_analysis(&request)
        .unwrap()
        .select_samples(std::slice::from_ref(&head.sample_id))
        .unwrap();
    let mut tail = head.clone();
    tail.sample_id = "later-tail".into();
    tail.kind = "outro".into();
    tail.window_start_ms = 1_020_000;
    tail.window_end_ms = 1_200_000;
    model_bundle::save(&f.store, &request.target.file, &tail);
    let tail_stage = ProbeStageKey {
        ledger_id: request.dispatch.ledger_id.clone(),
        context_key: request.capture_context_key.clone(),
        stage: ProbeStage::Outro,
    };
    f.store
        .claim_probe_stage(&tail_stage, &request.dispatch.job_id, 2)
        .unwrap();
    f.store
        .finish_probe_stage(
            &tail_stage,
            &request.dispatch.job_id,
            &ProbeStageCompletion::Succeeded,
            3,
        )
        .unwrap();
    request.required_kinds.push("outro".into());
    let ids = vec![head.sample_id.clone(), tail.sample_id.clone()];
    let complete = f
        .store
        .prepare_probe_analysis(&request)
        .unwrap()
        .select_samples(&ids)
        .unwrap();
    assert!(f.store.advance_probe_unit_to_analysis(&complete).unwrap());
    let pending = f
        .store
        .probe_analysis_participants(f.media, 1, None, 16)
        .unwrap();
    let stale = pending
        .iter()
        .filter(|p| p.observed_by(&observed_head, &[&head.sample_id]))
        .cloned()
        .collect::<Vec<_>>();
    assert!(
        f.store
            .claim_probe_analysis("stale-intro-only", &stale)
            .unwrap()
            .is_none(),
        "new tail handoff must remain pending for a complete observed input"
    );
    assert_eq!(
        f.store.probe_job_units(&request.dispatch.job_id).unwrap()[0].status,
        "queued"
    );
    let observed_complete = f
        .store
        .prepare_probe_analysis(&request)
        .unwrap()
        .select_samples(&ids)
        .unwrap();
    let current = pending
        .into_iter()
        .filter(|p| p.observed_by(&observed_complete, &[&head.sample_id, &tail.sample_id]))
        .collect::<Vec<_>>();
    assert!(
        f.store
            .claim_probe_analysis("current-complete", &current)
            .unwrap()
            .is_some()
    );
}
#[path = "../support/model_bundle.rs"]
#[allow(dead_code)]
mod model_bundle;

fn prior_recapture_and_trigger(
    f: &Fixture,
    deferred: bool,
) -> (
    store::ProbeAnalysisParticipant,
    store::ProbeAnalysisParticipant,
) {
    let library = f.store.default_library(MediaKind::Tv).unwrap().unwrap();
    let mut request = f.captured_with_policy(1, &library, false, true);
    request.sampling_mode = "adaptive".into();
    let mut sample = model_bundle::capture(&f.store, &request.target.file, 1);
    sample.captured_job_id = request.dispatch.job_id.clone();
    model_bundle::save(&f.store, &request.target.file, &sample);
    let previous = f.store.prepare_probe_analysis(&request).unwrap();
    let plan = serde_json::json!({
        "sampling_mode":"adaptive", "policy":marker::SamplingPolicy::default(),
        "selected_samples":[sample.sample_id],
        "searches":[{"kind":"intro","windows":[{"start_ms":0,"end_ms":180000}],
                     "deferred_for_siblings":deferred}]
    });
    let id = previous.dispatch();
    assert!(f.store.advance_probe_unit_to_analysis(&previous).unwrap());
    assert!(
        f.store
            .put_probe_sampling_plan(&id.job_id, &id.ledger_id, &plan.to_string())
            .unwrap()
    );
    assert!(
        f.store
            .put_probe_detection_outcome(
                &id.job_id,
                &id.ledger_id,
                r#"{"status":"uncertain","available_reference_key":"old"}"#,
            )
            .unwrap()
    );
    assert!(
        f.store
            .finish_probe_unit(&id.job_id, &id.ledger_id, true, None)
            .unwrap()
            .1
    );

    let mut second = f.captured(2);
    second.sampling_mode = "adaptive".into();
    model_bundle::capture(&f.store, &second.target.file, 2);
    let trigger = f.store.prepare_probe_analysis(&second).unwrap();
    assert!(f.store.advance_probe_unit_to_analysis(&trigger).unwrap());
    (previous, trigger)
}

#[test]
fn round32_deferred_owner_survives_sibling_reconciliation_while_waiting() {
    for deferred in [false, true] {
        let f = Fixture::new();
        let (previous, trigger) = prior_recapture_and_trigger(&f, deferred);
        let blocker = f.captured(3).dispatch;
        let file = &previous.dispatch().ledger_id;
        assert!(
            f.store
                .has_pending_initial_season_captures(f.media, 1)
                .unwrap()
        );
        assert!(
            f.store
                .refresh_probe_analysis_targets(&store::ProbeAnalysisReconcile {
                    trigger,
                    expected_cursor: None,
                    reference_key: "new".into(),
                    candidates: vec![previous.clone()],
                    next_cursor: None,
                })
                .unwrap()
        );
        if deferred {
            assert!(
                f.store
                    .active_probe_unit_for_ledger(file)
                    .unwrap()
                    .is_none(),
                "ordinary reconciliation consumed the pending plan ahead of E03"
            );
            f.store
                .cancel_probe_unit(&blocker.job_id, &blocker.ledger_id, "cancelled")
                .unwrap();
            assert_eq!(
                f.store.requeue_all_ready_deferred_seasons().unwrap(),
                [(f.media, 1)]
            );
        }
        let next = f.store.active_probe_unit_for_ledger(file).unwrap().unwrap();
        assert_eq!(next.stage, ProbeDispatchStage::Analysis);
        assert_eq!(next.reuse_fingerprint_cache, !deferred);
        assert_eq!(next.is_explicit_marker_detection(), deferred);
    }
}

fn cancel_while_reconciling(f: &Fixture, trigger: &store::ProbeAnalysisParticipant) -> String {
    let cursor =
        serde_json::to_string(&store::ProbeAnalysisCursor(16, "lib".into(), "f".into())).unwrap();
    assert!(
        f.store
            .refresh_probe_analysis_targets(&store::ProbeAnalysisReconcile {
                trigger: trigger.clone(),
                expected_cursor: None,
                reference_key: "new".into(),
                candidates: vec![],
                next_cursor: Some(cursor.clone()),
            })
            .unwrap()
    );
    let id = trigger.dispatch();
    f.store
        .cancel_probe_unit(&id.job_id, &id.ledger_id, "cancelled")
        .unwrap();
    cursor
}

#[test]
fn round32_deferred_owner_superseded_before_cancelled_cursor_cannot_revive() {
    let f = Fixture::new();
    let (previous, trigger) = prior_recapture_and_trigger(&f, true);
    let file = &previous.dispatch().ledger_id;
    let replacement = ProbeJobUnitSpec {
        ledger_id: file,
        kind: "tv",
        force_fingerprint: true,
        reuse_fingerprint_cache: true,
        overwrite_markers: false,
        reuse_media_info_cache: true,
    };
    assert!(
        f.store
            .create_probe_job(
                "replacement",
                "fingerprint_probe",
                &f.media.to_string(),
                Some(1),
                &format!("ledger:{file}"),
                &[replacement]
            )
            .unwrap()
    );
    f.store
        .cancel_probe_unit("replacement", file, "cancelled")
        .unwrap();
    cancel_while_reconciling(&f, &trigger);
    assert!(
        f.store
            .active_probe_unit_for_ledger(file)
            .unwrap()
            .is_none(),
        "cancelled cursor resurrected an older superseded plan"
    );
    assert!(
        f.store
            .requeue_all_ready_deferred_seasons()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn round32_deferred_owner_keeps_policy_when_inheriting_cancelled_cursor() {
    for deferred in [false, true] {
        let f = Fixture::new();
        let (previous, trigger) = prior_recapture_and_trigger(&f, deferred);
        let cursor = cancel_while_reconciling(&f, &trigger);
        let file = &previous.dispatch().ledger_id;
        let next = f.store.active_probe_unit_for_ledger(file).unwrap().unwrap();
        assert_eq!(next.reuse_fingerprint_cache, !deferred);
        assert_eq!(next.is_explicit_marker_detection(), deferred);
        let state = f
            .store
            .probe_analysis_refresh_state(&store::ProbeDispatchId {
                job_id: next.job_id,
                ledger_id: next.ledger_id,
                stage: next.stage,
            })
            .unwrap()
            .unwrap();
        assert_eq!(state.reconcile_after, Some(cursor));
        assert!(!state.reconcile_done);
        assert!(
            f.store
                .requeue_all_ready_deferred_seasons()
                .unwrap()
                .is_empty()
        );
    }
}

fn change_coverage_and_return(store: &Store, file: &domain::LibraryFile) {
    // Change the target and change it back, retaining bytes and the sample.
    let scope = store::library_write::WriteScope {
        library_id: file.library_id,
        config_revision: store
            .library_config_revision(&file.library_id.to_string())
            .unwrap(),
    };
    for episode in [3, 1] {
        store
            .publish_files(
                &scope,
                &[store::library_write::FilePublication {
                    file,
                    units: &[domain::UnitKey::new(1, episode)],
                    expected_version: Some(&file.version),
                    nfo_observation: None,
                    probe_required: false,
                }],
                1000,
            )
            .unwrap();
    }
}

#[test]
fn round29_adaptive_followups_require_current_history_and_a_reusable_plan() {
    for (retired, plan_mode) in [
        (true, Some("adaptive")),
        (false, None),
        (false, Some("full_window")),
        (false, Some("adaptive")),
    ] {
        let f = Fixture::new();
        let mut request = f.captured(1);
        request.sampling_mode = "adaptive".into();
        let sample = model_bundle::capture(&f.store, &request.target.file, 1);
        let selected = [sample.sample_id];
        let prepare = |request: &ProbeAnalysisRequest| {
            f.store
                .prepare_probe_analysis(request)
                .unwrap()
                .select_samples(&selected)
                .unwrap()
        };
        let previous = prepare(&request);
        if let Some(plan_mode) = plan_mode {
            let plan = serde_json::json!({
                "sampling_mode": plan_mode,
                "policy": marker::SamplingPolicy::default(),
                "searches": [{
                    "kind": "intro", "windows": [{"start_ms": 0, "end_ms": 180000}]
                }],
                "selected_samples": selected,
            });
            assert!(
                f.store
                    .put_probe_sampling_plan(
                        &request.dispatch.job_id,
                        &request.dispatch.ledger_id,
                        &plan.to_string(),
                    )
                    .unwrap()
            );
        }
        assert!(f.store.advance_probe_unit_to_analysis(&previous).unwrap());
        assert!(
            f.store
                .put_probe_detection_outcome(
                    &request.dispatch.job_id,
                    &request.dispatch.ledger_id,
                    r#"{"status":"partial","available_reference_key":"old"}"#,
                )
                .unwrap()
        );
        f.store
            .finish_probe_unit(
                &request.dispatch.job_id,
                &request.dispatch.ledger_id,
                true,
                None,
            )
            .unwrap();
        f.store
            .finish_probe_job(&request.dispatch.job_id, true, None)
            .unwrap();
        let file = &request.target.file;
        if retired {
            change_coverage_and_return(&f.store, file);
        }
        let current = ProbeAnalysisRequest {
            target: f.store.file_coverage_by_id(file.file_id).unwrap().unwrap(),
            // Off-writer season references observe samples, not a live stage.
            capture_context_key: String::new(),
            required_kinds: vec![],
            ..request.clone()
        };
        let candidate = prepare(&current);
        let mut trigger_request = f.captured(2);
        trigger_request.sampling_mode = "adaptive".into();
        let trigger_sample = model_bundle::capture(&f.store, &trigger_request.target.file, 2);
        let trigger = f
            .store
            .prepare_probe_analysis(&trigger_request)
            .unwrap()
            .select_samples(&[trigger_sample.sample_id])
            .unwrap();
        assert!(f.store.advance_probe_unit_to_analysis(&trigger).unwrap());
        assert!(
            f.store
                .refresh_probe_analysis_targets(&store::ProbeAnalysisReconcile {
                    trigger,
                    expected_cursor: None,
                    reference_key: "new".into(),
                    candidates: vec![candidate],
                    next_cursor: None,
                })
                .unwrap()
        );
        let followup = f
            .store
            .active_probe_unit_for_ledger(&request.dispatch.ledger_id)
            .unwrap();
        // Also exercise the reader used by both background candidate pickers.
        // After scheduling this refers to the new row; only the retired case
        // still has the original unit as its newest history.
        if retired {
            assert!(followup.is_none(), "retired outcome scheduled {followup:?}");
            assert!(
                f.store
                    .current_probe_analysis_outcome(&current.target.file)
                    .unwrap()
                    .is_none()
            );
        } else if plan_mode == Some("adaptive") {
            let followup = followup.expect("the current plan is reusable");
            assert_eq!(followup.stage, ProbeDispatchStage::Analysis);
            assert!(followup.sampling_plan_json.is_some());
        } else {
            let followup = followup.expect("current result is still eligible for ordinary capture");
            assert_eq!(followup.stage, ProbeDispatchStage::Fingerprint);
            assert!(followup.sampling_plan_json.is_none());
        }
    }
}

#[test]
fn selected_reference_identity_excludes_unused_alternate_samples() {
    let f = Fixture::new();
    let mut request = f.captured(1);
    request.sampling_mode = "adaptive".into();
    let sample = model_bundle::capture(&f.store, &request.target.file, 1);
    let selected = [sample.sample_id.clone()];
    let before = f
        .store
        .prepare_probe_analysis(&request)
        .unwrap()
        .select_samples(&selected)
        .unwrap();
    assert!(f.store.advance_probe_unit_to_analysis(&before).unwrap());
    let mut alternate = sample.clone();
    alternate.sample_id = "alternate-unused".into();
    alternate.window_end_ms = 100_000;
    alternate.pcm_duration_ms = Some(100_000);
    model_bundle::save(&f.store, &request.target.file, &alternate);
    let same = f
        .store
        .prepare_probe_analysis(&request)
        .unwrap()
        .select_samples(&selected)
        .unwrap();
    assert_eq!(before.context(), same.context());
    let pending = f
        .store
        .probe_analysis_participants(f.media, 1, None, 16)
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].context(),
        before.context(),
        "durable handoff must retain selected sample IDs"
    );
    let mut changed = sample;
    changed.fingerprint[0] += 1;
    model_bundle::save(&f.store, &request.target.file, &changed);
    let after = f
        .store
        .prepare_probe_analysis(&request)
        .unwrap()
        .select_samples(&selected)
        .unwrap();
    assert_ne!(before.context().context_key, after.context().context_key);
    assert!(
        f.store
            .prepare_probe_analysis(&request)
            .unwrap()
            .select_samples(&["absent".into()])
            .is_err()
    );
    drop(f.store);
    let reopened = Store::open(f.dir.path()).unwrap();
    let pending = reopened
        .probe_analysis_participants(f.media, 1, None, 16)
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].context(),
        after.context(),
        "restart must refresh the pinned payload without adding alternate samples"
    );
}

#[test]
fn analysis_horizon_work_is_bounded_by_distinct_keys_not_season_backlog() {
    let f = Fixture::new();
    let first = f.store.prepare_probe_analysis(&f.captured(1)).unwrap();
    assert!(f.store.advance_probe_unit_to_analysis(&first).unwrap());
    let (small, before) = f.store.with_stats(store::stats::StatsScope::Library, || {
        f.store.pending_probe_analysis_keys(None, 16).unwrap()
    });
    for episode in 2..=128 {
        let participant = f
            .store
            .prepare_probe_analysis(&f.captured(episode))
            .unwrap();
        assert!(
            f.store
                .advance_probe_unit_to_analysis(&participant)
                .unwrap()
        );
    }
    let (large, after) = f.store.with_stats(store::stats::StatsScope::Library, || {
        f.store.pending_probe_analysis_keys(None, 16).unwrap()
    });
    assert_eq!(small, large);
    assert_eq!(large, vec![(f.media, 1)]);
    assert!(
        before.vm_steps > 0,
        "measure the real public SQLite operation"
    );
    assert!(
        after.vm_steps <= before.vm_steps + 100,
        "same-season backlog must not be scanned: {before:?} -> {after:?}"
    );
}

#[test]
fn cancellation_keeps_the_earliest_unfinished_reconciliation_obligation() {
    for same_reference in [true, false] {
        let f = Fixture::new();
        let first = f.store.prepare_probe_analysis(&f.captured(1)).unwrap();
        let second = f.store.prepare_probe_analysis(&f.captured(2)).unwrap();
        for participant in [&first, &second] {
            assert!(f.store.advance_probe_unit_to_analysis(participant).unwrap());
        }
        let later = serde_json::to_string(&store::ProbeAnalysisCursor(
            16,
            "library".into(),
            "file".into(),
        ))
        .unwrap();
        let earlier = serde_json::to_string(&store::ProbeAnalysisCursor(
            3,
            "library".into(),
            "file".into(),
        ))
        .unwrap();
        for (participant, reference, cursor) in [
            (&first, "old", later),
            (
                &second,
                if same_reference { "old" } else { "new" },
                earlier.clone(),
            ),
        ] {
            assert!(
                f.store
                    .refresh_probe_analysis_targets(&store::ProbeAnalysisReconcile {
                        trigger: participant.clone(),
                        expected_cursor: None,
                        reference_key: reference.into(),
                        candidates: vec![],
                        next_cursor: Some(cursor),
                    })
                    .unwrap()
            );
        }
        f.store
            .cancel_probe_unit(
                &first.dispatch().job_id,
                &first.dispatch().ledger_id,
                "removed",
            )
            .unwrap();
        let state = f
            .store
            .probe_analysis_refresh_state(second.dispatch())
            .unwrap()
            .unwrap();
        assert!(!state.reconcile_done);
        assert_eq!(
            state.reconcile_after,
            if same_reference { Some(earlier) } else { None }
        );
        assert_eq!(
            state.wanted_reference_key,
            if same_reference { "old" } else { "new" }
        );
    }
}
