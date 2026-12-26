use super::*;

fn test_row() -> domain::FileCoverage {
    crate::probe_manager::test_support::coverage(
        domain::MediaId::new(),
        "/tmp/ep1.mkv",
        Some(1),
        Some(1),
    )
}

#[test]
fn duration_shift_preserves_fast_verify_and_intro() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store::Store::open(tmp.path().join("data")).unwrap();
    let row = test_row();
    let policy = marker::SamplingPolicy {
        full_window_duration_secs: 180,
        max_windows_per_kind: 3,
        ..marker::SamplingPolicy::default()
    };
    let verify_window = SampleWindow::new(2_250_000, 2_310_000);
    let plan = CapturePlan {
        searches: vec![
            KindSearch {
                kind: SegmentKind::Intro,
                windows: vec![SampleWindow::new(0, 180_000)],
                consumed_windows: vec![],
                prior_attempts: 1,
                pending: None,
                pending_phase: None,
                terminal_reason: None,
                deferred_for_siblings: false,
            },
            KindSearch {
                kind: SegmentKind::Outro,
                windows: vec![],
                consumed_windows: vec![],
                prior_attempts: 1,
                pending: Some(verify_window.clone()),
                pending_phase: Some("fast_verify".into()),
                terminal_reason: None,
                deferred_for_siblings: false,
            },
        ],
        selected_samples: vec![],
        policy,
        sampling_mode: "adaptive".into(),
        refresh_job_id: None,
    };
    let encoded = serde_json::to_string(&plan).unwrap();
    let reconciled =
        reconcile_plan_for_duration(&store, &row, &encoded, Some(2_500_000), None).unwrap();
    assert!(
        !reconciled.changed,
        "fast_verify inside tail guard must not move"
    );
    assert_eq!(
        reconciled.plan.searches[0].windows,
        vec![SampleWindow::new(0, 180_000)]
    );
    assert_eq!(reconciled.plan.searches[1].pending, Some(verify_window));
}

#[test]
fn reconcile_handles_shorten_no_outro_lengthen_and_corrupt_plans() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store::Store::open(tmp.path().join("data")).unwrap();
    let row = test_row();
    let policy = marker::SamplingPolicy {
        full_window_duration_secs: 180,
        max_windows_per_kind: 3,
        ..marker::SamplingPolicy::default()
    };
    let plan = CapturePlan {
        searches: vec![
            KindSearch {
                kind: SegmentKind::Intro,
                windows: vec![SampleWindow::new(0, 180_000)],
                consumed_windows: vec![],
                prior_attempts: 2,
                pending: Some(SampleWindow::new(120_000, 420_000)),
                pending_phase: Some("fallback_full_window".into()),
                terminal_reason: None,
                deferred_for_siblings: false,
            },
            KindSearch::new(
                SegmentKind::Outro,
                SampleWindow::new(2_220_000, 2_400_000),
                "full_window",
            ),
        ],
        selected_samples: vec![],
        policy,
        sampling_mode: "adaptive".into(),
        refresh_job_id: None,
    };
    let encoded = serde_json::to_string(&plan).unwrap();

    // Shortened 2400s -> 1800s: keeps valid intro target & prior_attempts, recomputes outro.
    let shorter =
        reconcile_plan_for_duration(&store, &row, &encoded, Some(1_800_000), None).unwrap();
    assert!(shorter.changed);
    let intro = shorter
        .plan
        .searches
        .iter()
        .find(|s| s.kind == SegmentKind::Intro)
        .unwrap();
    assert_eq!(intro.pending, Some(SampleWindow::new(120_000, 420_000)));
    assert_eq!(intro.prior_attempts, 2);
    let outro = shorter
        .plan
        .searches
        .iter()
        .find(|s| s.kind == SegmentKind::Outro)
        .unwrap();
    assert!(outro.pending.as_ref().unwrap().end_ms <= 1_800_000);
    assert!(outro.pending.as_ref().unwrap().start_ms >= 1_500_000);

    // Shortened to 190s (no outro expected): marks outro terminal cleanly.
    let no_outro =
        reconcile_plan_for_duration(&store, &row, &encoded, Some(190_000), None).unwrap();
    assert!(no_outro.changed);
    let outro = no_outro
        .plan
        .searches
        .iter()
        .find(|s| s.kind == SegmentKind::Outro)
        .unwrap();
    assert!(outro.pending.is_none());
    assert_eq!(
        outro.terminal_reason.as_deref(),
        Some("outro_not_expected_for_duration")
    );

    // Lengthened back to 2400s from 190s plan: reopens outro.
    let no_outro_json = serde_json::to_string(&no_outro.plan).unwrap();
    let longer =
        reconcile_plan_for_duration(&store, &row, &no_outro_json, Some(2_400_000), None).unwrap();
    assert!(longer.changed);
    let outro = longer
        .plan
        .searches
        .iter()
        .find(|s| s.kind == SegmentKind::Outro)
        .unwrap();
    assert!(outro.pending.as_ref().unwrap().end_ms <= 2_400_000);
    assert!(outro.pending.as_ref().unwrap().start_ms >= 2_100_000);

    // Corrupt JSON is rejected as invalid_capture_plan (not silently repaired).
    assert!(matches!(
        reconcile_plan_for_duration(&store, &row, "{bad", Some(1_800_000), None),
        Err(StoreError::Json(_))
    ));
}

#[test]
fn reconcile_outro_replans_invalidated_tail_but_respects_budget_and_valid_windows() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store::Store::open(tmp.path().join("data")).unwrap();
    let row = test_row();
    let policy = marker::SamplingPolicy {
        full_window_duration_secs: 180,
        max_windows_per_kind: 3,
        max_attempts_per_kind: 4,
        ..marker::SamplingPolicy::default()
    };
    let mk = |outro_window: SampleWindow, prior_attempts: usize, terminal_reason: Option<&str>| {
        let plan = CapturePlan {
            searches: vec![
                KindSearch {
                    kind: SegmentKind::Intro,
                    windows: vec![SampleWindow::new(0, 180_000)],
                    consumed_windows: vec![],
                    prior_attempts: 0,
                    pending: Some(SampleWindow::new(120_000, 420_000)),
                    pending_phase: Some("fallback_full_window".into()),
                    terminal_reason: None,
                    deferred_for_siblings: false,
                },
                KindSearch {
                    kind: SegmentKind::Outro,
                    windows: vec![outro_window],
                    consumed_windows: vec![],
                    prior_attempts,
                    pending: None,
                    pending_phase: None,
                    terminal_reason: terminal_reason.map(str::to_owned),
                    deferred_for_siblings: false,
                },
            ],
            selected_samples: vec![],
            policy: policy.clone(),
            sampling_mode: "adaptive".into(),
            refresh_job_id: None,
        };
        serde_json::to_string(&plan).unwrap()
    };

    // Unchanged duration with valid outro: no change, no replan.
    let valid = mk(
        SampleWindow::new(2_220_000, 2_400_000),
        0,
        Some("sampling_limit: finite independent windows exhausted; seam context is not joined"),
    );
    assert!(
        !reconcile_plan_for_duration(&store, &row, &valid, Some(2_400_000), None)
            .unwrap()
            .changed
    );

    // Shortened 2400 -> 1800 with old finite-window reason: replans new tail, clears reason.
    let replanned =
        reconcile_plan_for_duration(&store, &row, &valid, Some(1_800_000), None).unwrap();
    assert!(replanned.changed);
    let outro = replanned
        .plan
        .searches
        .iter()
        .find(|s| s.kind == SegmentKind::Outro)
        .unwrap();
    assert_eq!(outro.pending, Some(SampleWindow::new(1_620_000, 1_800_000)));
    assert_eq!(outro.pending_phase.as_deref(), Some("full_window"));
    assert!(outro.terminal_reason.is_none());

    // Attempt budget already exhausted: must NOT revive outro.
    let exhausted = mk(SampleWindow::new(2_220_000, 2_400_000), 4, None);
    let kept =
        reconcile_plan_for_duration(&store, &row, &exhausted, Some(1_800_000), None).unwrap();
    let outro = kept
        .plan
        .searches
        .iter()
        .find(|s| s.kind == SegmentKind::Outro)
        .unwrap();
    assert!(outro.pending.is_none());
    assert!(
        outro
            .terminal_reason
            .as_deref()
            .is_some_and(is_budget_sampling_limit_reason)
    );
}

#[test]
fn reconcile_creates_missing_outro_when_duration_grows_and_is_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store::Store::open(tmp.path().join("data")).unwrap();
    let row = test_row();
    let policy = marker::SamplingPolicy {
        full_window_duration_secs: 180,
        max_windows_per_kind: 3,
        max_attempts_per_kind: 4,
        ..marker::SamplingPolicy::default()
    };
    let short_plan = CapturePlan {
        searches: vec![KindSearch {
            kind: SegmentKind::Intro,
            windows: vec![SampleWindow::new(0, 180_000)],
            consumed_windows: vec![],
            prior_attempts: 1,
            pending: Some(SampleWindow::new(0, 180_000)),
            pending_phase: Some("full_window".into()),
            terminal_reason: None,
            deferred_for_siblings: false,
        }],
        selected_samples: vec![],
        policy: policy.clone(),
        sampling_mode: "adaptive".into(),
        refresh_job_id: None,
    };
    let encoded = serde_json::to_string(&short_plan).unwrap();

    // Still short (190s): no outro expected, unchanged.
    assert!(
        !reconcile_plan_for_duration(&store, &row, &encoded, Some(190_000), None)
            .unwrap()
            .changed
    );

    // Grown to 1800s: creates Outro search, preserves Intro & budget.
    let grown = reconcile_plan_for_duration(&store, &row, &encoded, Some(1_800_000), None).unwrap();
    assert!(grown.changed);
    assert_eq!(grown.plan.searches.len(), 2);
    let intro = grown
        .plan
        .searches
        .iter()
        .find(|s| s.kind == SegmentKind::Intro)
        .unwrap();
    assert_eq!(intro.prior_attempts, 1);
    let outro = grown
        .plan
        .searches
        .iter()
        .find(|s| s.kind == SegmentKind::Outro)
        .unwrap();
    assert_eq!(outro.pending, Some(SampleWindow::new(1_620_000, 1_800_000)));
    assert_eq!(outro.pending_phase.as_deref(), Some("full_window"));

    // Repeating reconciliation on the updated plan makes no further change.
    let grown_json = serde_json::to_string(&grown.plan).unwrap();
    assert!(
        !reconcile_plan_for_duration(&store, &row, &grown_json, Some(1_800_000), None)
            .unwrap()
            .changed
    );

    // Empty plan stays unchanged so full initialization runs.
    let empty_plan = CapturePlan {
        searches: vec![],
        selected_samples: vec![],
        policy,
        sampling_mode: "adaptive".into(),
        refresh_job_id: None,
    };
    let empty_json = serde_json::to_string(&empty_plan).unwrap();
    assert!(
        !reconcile_plan_for_duration(&store, &row, &empty_json, Some(1_800_000), None)
            .unwrap()
            .changed
    );
}

#[test]
fn intro_reconcile_counts_pruned_windows_toward_distinct_budget() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store::Store::open(tmp.path().join("data")).unwrap();
    let row = test_row();
    let policy = marker::SamplingPolicy {
        full_window_duration_secs: 180,
        max_windows_per_kind: 3,
        max_attempts_per_kind: 4,
        ..marker::SamplingPolicy::default()
    };
    let plan = CapturePlan {
        searches: vec![KindSearch {
            kind: SegmentKind::Intro,
            windows: vec![
                SampleWindow::new(0, 180_000),
                SampleWindow::new(120_000, 300_000),
                SampleWindow::new(250_000, 450_000),
            ],
            consumed_windows: vec![],
            prior_attempts: 3,
            pending: Some(SampleWindow::new(100_000, 280_000)),
            pending_phase: Some("fallback_full_window".into()),
            terminal_reason: None,
            deferred_for_siblings: false,
        }],
        selected_samples: vec![],
        policy,
        sampling_mode: "adaptive".into(),
        refresh_job_id: None,
    };
    let encoded = serde_json::to_string(&plan).unwrap();
    let reconciled =
        reconcile_plan_for_duration(&store, &row, &encoded, Some(350_000), None).unwrap();
    let intro = reconciled
        .plan
        .searches
        .iter()
        .find(|s| s.kind == SegmentKind::Intro)
        .unwrap();
    assert!(
        intro
            .consumed_windows
            .contains(&SampleWindow::new(250_000, 450_000)),
        "pruned intro window must be retained in consumed_windows"
    );
    assert!(intro.distinct_window_count() >= 3);
    assert!(
        intro.pending.is_none(),
        "4th distinct intro window must not remain pending"
    );
    assert!(
        intro
            .terminal_reason
            .as_deref()
            .is_some_and(|r| r.contains("distinct window budget exhausted")),
        "unexpected terminal_reason: {:?}",
        intro.terminal_reason
    );
}
