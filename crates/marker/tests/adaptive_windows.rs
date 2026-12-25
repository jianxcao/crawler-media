use marker::adaptive::AttemptCostObservation;
use marker::{
    EpisodeDescriptor, SamplingPolicy, SegmentKind, SourceCostSummary, TemplateContext,
    TemplateModel, TemplateReference, WindowDecision, plan_episode_window,
};

#[test]
fn outro_prediction_uses_target_duration() {
    // Model member episodes had duration 1_000_000 ms, outro from end: [100_000, 10_000] (i.e. length 90_000ms)
    // Target episode has duration 1_500_000 ms.
    // Prediction must place outro around 1_400_000 to 1_490_000, NOT 900_000!
    let policy = SamplingPolicy::default();
    let template = TemplateModel {
        model_id: "outro-90-0".to_string(),
        version: 1,
        kind: SegmentKind::Outro,
        references: vec![
            TemplateReference {
                sample_id: "s1".to_string(),
                ledger_id: "l1".to_string(),
                episode: 1,
                source_version: "v1".to_string(),
                match_interval_ms: (900_000, 990_000),
                match_from_end_ms: Some((100_000, 10_000)),
            },
            TemplateReference {
                sample_id: "s2".to_string(),
                ledger_id: "l2".to_string(),
                episode: 2,
                source_version: "v1".to_string(),
                match_interval_ms: (900_000, 990_000),
                match_from_end_ms: Some((100_000, 10_000)),
            },
        ],
        expected_duration_ms: 90_000,
        is_stable: true,
    };

    let mut context = TemplateContext::default();
    context.models.push(template);

    let target = EpisodeDescriptor {
        ledger_id: "l-target".to_string(),
        episode: 3,
        source_version: "v1".to_string(),
        duration_ms: 1_500_000,
    };

    let cost = SourceCostSummary::default();
    let decision = plan_episode_window(&target, SegmentKind::Outro, &context, &policy, &cost);

    match decision {
        WindowDecision::Verify { window, .. } => {
            // Predicted start: 1_500_000 - 100_000 - 10_000 (margin) = 1_390_000
            // Predicted end: 1_500_000 - 10_000 + 10_000 (margin) = 1_500_000
            assert!(
                window.start_ms >= 1_380_000 && window.start_ms <= 1_400_000,
                "Start should be relative to target duration (around 1_390_000), got {}",
                window.start_ms
            );
            assert_eq!(window.end_ms, 1_500_000);
        }
        WindowDecision::Full { reason, .. } => {
            panic!("Expected WindowDecision::Verify, got Full: {reason}");
        }
    }
}

#[test]
fn close_candidates_share_one_contiguous_window() {
    let policy = SamplingPolicy::default();
    // Two template candidates close to each other: [30_000, 60_000] and [50_000, 90_000]
    let template1 = TemplateModel {
        model_id: "intro-30-0".to_string(),
        version: 1,
        kind: SegmentKind::Intro,
        references: vec![
            TemplateReference {
                sample_id: "s1".to_string(),
                ledger_id: "l1".to_string(),
                episode: 1,
                source_version: "v1".to_string(),
                match_interval_ms: (30_000, 60_000),
                match_from_end_ms: None,
            },
            TemplateReference {
                sample_id: "s2".to_string(),
                ledger_id: "l2".to_string(),
                episode: 2,
                source_version: "v1".to_string(),
                match_interval_ms: (30_000, 60_000),
                match_from_end_ms: None,
            },
        ],
        expected_duration_ms: 30_000,
        is_stable: true,
    };
    let template2 = TemplateModel {
        model_id: "intro-40-1".to_string(),
        version: 1,
        kind: SegmentKind::Intro,
        references: vec![
            TemplateReference {
                sample_id: "s3".to_string(),
                ledger_id: "l3".to_string(),
                episode: 3,
                source_version: "v1".to_string(),
                match_interval_ms: (50_000, 90_000),
                match_from_end_ms: None,
            },
            TemplateReference {
                sample_id: "s4".to_string(),
                ledger_id: "l4".to_string(),
                episode: 4,
                source_version: "v1".to_string(),
                match_interval_ms: (50_000, 90_000),
                match_from_end_ms: None,
            },
        ],
        expected_duration_ms: 40_000,
        is_stable: true,
    };

    let mut context = TemplateContext::default();
    context.models.push(template1);
    context.models.push(template2);

    let target = EpisodeDescriptor {
        ledger_id: "l-target".to_string(),
        episode: 5,
        source_version: "v1".to_string(),
        duration_ms: 1_200_000,
    };

    let cost = SourceCostSummary::default();
    let decision = plan_episode_window(&target, SegmentKind::Intro, &context, &policy, &cost);

    match decision {
        WindowDecision::Verify { window, model_ids } => {
            // Context margin is 10s.
            // min_start = 30_000 - 10_000 = 20_000
            // max_end = 90_000 + 10_000 = 100_000
            assert_eq!(window.start_ms, 20_000);
            assert_eq!(window.end_ms, 100_000);
            assert_eq!(model_ids.len(), 2);
        }
        WindowDecision::Full { reason, .. } => {
            panic!("Expected WindowDecision::Verify, got Full: {reason}");
        }
    }
}

#[test]
fn large_prediction_skips_fast_path() {
    let policy = SamplingPolicy::default();
    // A huge template: [10_000, 175_000] in a 180_000 full window
    let template = TemplateModel {
        model_id: "intro-165-0".to_string(),
        version: 1,
        kind: SegmentKind::Intro,
        references: vec![
            TemplateReference {
                sample_id: "s1".to_string(),
                ledger_id: "l1".to_string(),
                episode: 1,
                source_version: "v1".to_string(),
                match_interval_ms: (10_000, 175_000),
                match_from_end_ms: None,
            },
            TemplateReference {
                sample_id: "s2".to_string(),
                ledger_id: "l2".to_string(),
                episode: 2,
                source_version: "v1".to_string(),
                match_interval_ms: (10_000, 175_000),
                match_from_end_ms: None,
            },
        ],
        expected_duration_ms: 165_000,
        is_stable: true,
    };

    let mut context = TemplateContext::default();
    context.models.push(template);

    let target = EpisodeDescriptor {
        ledger_id: "l-target".to_string(),
        episode: 3,
        source_version: "v1".to_string(),
        duration_ms: 1_200_000,
    };

    let cost = SourceCostSummary::default();
    let decision = plan_episode_window(&target, SegmentKind::Intro, &context, &policy, &cost);

    match decision {
        WindowDecision::Full { reason, .. } => {
            assert!(
                reason.contains("window_saving_below_threshold")
                    || reason.contains("cost_saving_below_threshold"),
                "Expected saving below threshold, got: {reason}"
            );
        }
        WindowDecision::Verify { window, .. } => {
            panic!(
                "Expected Full window for large prediction, got Verify: {:?}",
                window
            );
        }
    }
}

#[test]
fn late_intro_prediction_keeps_its_bounded_context_despite_initial_cost() {
    for (start, end) in [(330_000, 410_000), (300_000, 540_000)] {
        let templates = TemplateContext {
            models: vec![TemplateModel {
                model_id: "late".into(),
                version: 1,
                kind: SegmentKind::Intro,
                references: (1..=3)
                    .map(|episode| TemplateReference {
                        sample_id: format!("s{episode}"),
                        ledger_id: format!("l{episode}"),
                        episode,
                        source_version: "v1".into(),
                        match_interval_ms: (start, end),
                        match_from_end_ms: None,
                    })
                    .collect(),
                expected_duration_ms: end - start,
                is_stable: true,
            }],
            ..Default::default()
        };
        for duration_ms in [0, 2_400_000] {
            let target = EpisodeDescriptor {
                ledger_id: "next".into(),
                episode: 4,
                source_version: "v1".into(),
                duration_ms,
            };
            for measured_samples in [0, 3] {
                let cost = SourceCostSummary {
                    measured_samples,
                    ..Default::default()
                };
                match plan_episode_window(
                    &target,
                    SegmentKind::Intro,
                    &templates,
                    &SamplingPolicy::default(),
                    &cost,
                ) {
                    WindowDecision::Verify { window, .. } => assert_eq!(
                        (window.start_ms, window.end_ms),
                        (start - 10_000, end + 10_000)
                    ),
                    other => panic!("late model must predict relevant bounded window: {other:?}"),
                }
            }
        }
    }
}

fn mixed_position_templates() -> TemplateContext {
    TemplateContext {
        models: vec![TemplateModel {
            model_id: "mixed".into(),
            version: 1,
            kind: SegmentKind::Intro,
            references: [
                (1, 330_000, 410_000),
                (2, 30_000, 110_000),
                (3, 180_000, 260_000),
            ]
            .into_iter()
            .map(|(episode, start, end)| TemplateReference {
                sample_id: format!("sample-{episode}"),
                ledger_id: format!("ledger-{episode}"),
                episode,
                source_version: "current".into(),
                match_interval_ms: (start, end),
                match_from_end_ms: None,
            })
            .collect(),
            expected_duration_ms: 80_000,
            is_stable: true,
        }],
        ..Default::default()
    }
}
#[test]
fn mixed_position_reference_predicts_only_its_own_current_source_window() {
    let mut templates = mixed_position_templates();
    let mut unrelated = templates.models[0].clone();
    unrelated.model_id = "unrelated".into();
    for reference in &mut unrelated.references {
        reference.ledger_id = format!("other-{}", reference.ledger_id);
        reference.match_interval_ms = (30_000, 110_000);
    }
    templates.models.push(unrelated);
    for (episode, expected) in [
        (1, (320_000, 420_000)),
        (2, (20_000, 120_000)),
        (3, (170_000, 270_000)),
    ] {
        let target = EpisodeDescriptor {
            ledger_id: format!("ledger-{episode}"),
            episode,
            source_version: "current".into(),
            duration_ms: 2_400_000,
        };
        match plan_episode_window(
            &target,
            SegmentKind::Intro,
            &templates,
            &SamplingPolicy::default(),
            &Default::default(),
        ) {
            WindowDecision::Verify { window, model_ids } => {
                assert_eq!((window.start_ms, window.end_ms), expected);
                assert_eq!(model_ids, vec!["mixed"]);
            }
            other => panic!("current reference must select its own bounded position: {other:?}"),
        }
    }
}
#[test]
fn same_episode_other_ledger_or_old_source_has_no_reference_shortcut() {
    let templates = mixed_position_templates();
    for (ledger_id, source_version, episode) in [
        ("ledger-1", "replacement", 1),
        ("alternate-file", "current", 1),
        ("new-file", "current", 4),
    ] {
        let target = EpisodeDescriptor {
            ledger_id: ledger_id.into(),
            episode,
            source_version: source_version.into(),
            duration_ms: 2_400_000,
        };
        assert!(
            matches!(plan_episode_window(&target, SegmentKind::Intro, &templates,
            &SamplingPolicy::default(), &Default::default()), WindowDecision::Full { window, .. }
                if (window.start_ms, window.end_ms) == (0, 180_000))
        );
    }
}
#[test]
fn own_reference_prediction_keeps_duration_and_capture_bounds() {
    let mut templates = mixed_position_templates();
    let target = EpisodeDescriptor {
        ledger_id: "ledger-1".into(),
        episode: 1,
        source_version: "current".into(),
        duration_ms: 415_000,
    };
    assert!(
        matches!(plan_episode_window(&target, SegmentKind::Intro, &templates,
        &SamplingPolicy::default(), &Default::default()), WindowDecision::Verify { window, .. }
            if (window.start_ms, window.end_ms) == (320_000, 415_000))
    );
    templates.models[0].references[0].match_interval_ms = (0, 410_000);
    assert!(matches!(
        plan_episode_window(
            &target,
            SegmentKind::Intro,
            &templates,
            &SamplingPolicy::default(),
            &Default::default()
        ),
        WindowDecision::Full { .. }
    ));
}

#[test]
fn streaming_rate_uses_same_origin_process_time_and_isolates_pre_admission_wait() {
    let make_obs = |wait_ms: u64| {
        vec![
            AttemptCostObservation {
                phase: "full_window".into(),
                succeeded: true,
                window_duration_ms: 180_000,
                elapsed_ms: wait_ms + 610,
                capture_process_ms: Some(610),
                time_to_first_pcm_ms: Some(10),
                ..Default::default()
            };
            3
        ]
    };
    let no_wait = SourceCostSummary::from_observations(&make_obs(0));
    let long_wait = SourceCostSummary::from_observations(&make_obs(10_000));

    assert_eq!(no_wait.measured_samples, 3);
    assert_eq!(long_wait.measured_samples, 3);
    let r0 = no_wait.sample_ms_per_wall_ms.expect("no-wait rate");
    let r1 = long_wait.sample_ms_per_wall_ms.expect("long-wait rate");
    assert!((299.9..=300.1).contains(&r0), "expected 300.0, got {r0}");
    assert!((299.9..=300.1).contains(&r1), "expected 300.0, got {r1}");
    assert_eq!(no_wait.median_first_pcm_ms, Some(10));
    assert_eq!(long_wait.median_first_pcm_ms, Some(10));
    assert_eq!(no_wait.median_fixed_overhead_ms, Some(10));
    assert_eq!(long_wait.median_fixed_overhead_ms, Some(10_010));

    // Candidate 150s verify window ([0, 150s]) vs 180s full window, p = 0:
    // - 10s wait -> c_full = 10.61s, c_adaptive = 10.51s (> 0.90 * 10.61s) -> Full.
    // - 0ms wait -> c_full = 0.61s, c_adaptive = 0.51s (<= 0.90 * 0.61s) -> Verify.
    let templates = TemplateContext {
        models: vec![TemplateModel {
            model_id: "intro-130".into(),
            version: 1,
            kind: SegmentKind::Intro,
            references: (1..=3)
                .map(|ep| TemplateReference {
                    sample_id: format!("s{ep}"),
                    ledger_id: format!("l{ep}"),
                    episode: ep,
                    source_version: "v1".into(),
                    match_interval_ms: (10_000, 140_000),
                    match_from_end_ms: None,
                })
                .collect(),
            expected_duration_ms: 130_000,
            is_stable: true,
        }],
        ..Default::default()
    };
    let target = EpisodeDescriptor {
        ledger_id: "ep-next".into(),
        episode: 4,
        source_version: "v1".into(),
        duration_ms: 1_800_000,
    };
    let policy = SamplingPolicy::default();

    let d_wait = plan_episode_window(&target, SegmentKind::Intro, &templates, &policy, &long_wait);
    assert!(
        matches!(d_wait, WindowDecision::Full { ref reason, .. } if reason == "cost_saving_below_threshold"),
        "10s queue wait must choose full window, got {d_wait:?}"
    );
    let d_fast = plan_episode_window(&target, SegmentKind::Intro, &templates, &policy, &no_wait);
    assert!(
        matches!(d_fast, WindowDecision::Verify { ref window, .. } if window.duration_ms() == 150_000),
        "0ms wait must choose 150s verify window, got {d_fast:?}"
    );

    // Entries missing capture_process_ms or with zero process-first_pcm diff are skipped for rate,
    // while still contributing to fast_verify fallback counts.
    let incomplete = SourceCostSummary::from_observations(&[
        AttemptCostObservation {
            phase: "fast_verify".into(),
            succeeded: true,
            window_duration_ms: 100_000,
            elapsed_ms: 600,
            capture_process_ms: None,
            time_to_first_pcm_ms: Some(10),
            group_key: Some("j1:f1:intro".into()),
        },
        AttemptCostObservation {
            phase: "fallback_full_window".into(),
            succeeded: true,
            window_duration_ms: 180_000,
            elapsed_ms: 610,
            capture_process_ms: Some(10),
            time_to_first_pcm_ms: Some(10),
            group_key: Some("j1:f1:intro".into()),
        },
    ]);
    assert_eq!(incomplete.measured_samples, 0);
    assert!(incomplete.sample_ms_per_wall_ms.is_none());
    assert_eq!(incomplete.recent_fast_attempts, 1);
    assert_eq!(incomplete.recent_fallbacks, 1);
}
