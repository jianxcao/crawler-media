//! Reconcile structurally valid persisted adaptive plans against updated media durations.
use std::collections::HashSet;

use marker::{SampleWindow, SamplingPolicy, SegmentKind};
use store::StoreError;

use super::capture::CapturePlan;
use super::intro_search::KindSearch;
use super::plan_validation::{
    invalid, validate_adaptive_policy, validate_evidence_policy, validate_window,
};

pub(in crate::probe_manager) struct ReconciledPlan {
    pub plan: CapturePlan,
    pub changed: bool,
}

pub(in crate::probe_manager) fn reconcile_plan_for_duration(
    store: &store::Store,
    row: &domain::FileCoverage,
    encoded: &str,
    duration_ms: Option<i64>,
    origin_job_id: Option<&str>,
) -> Result<ReconciledPlan, StoreError> {
    let mut plan: CapturePlan = serde_json::from_str(encoded)?;
    validate_plan_structure(&plan)?;
    let needs_outro_reopen = duration_ms.filter(|d| *d > 0).is_some_and(|d| {
        crate::fingerprint_job::outro_expected(Some(d), plan.policy.full_window_duration_secs)
            && plan.searches.iter().any(|s| {
                s.kind == SegmentKind::Outro
                    && s.terminal_reason.as_deref() == Some("outro_not_expected_for_duration")
            })
    });
    let needs_new_outro = duration_ms.filter(|d| *d > 0).is_some_and(|d| {
        !plan.searches.is_empty()
            && crate::fingerprint_job::outro_expected(
                Some(d),
                plan.policy.full_window_duration_secs,
            )
            && !plan.searches.iter().any(|s| s.kind == SegmentKind::Outro)
    });
    let needs_outro_tail_shift = duration_ms.filter(|d| *d > 0).is_some_and(|d| {
        plan.searches
            .iter()
            .any(|s| full_tail_moved(s, d, &plan.policy))
    });
    if plan.sampling_mode == "full_window"
        || (!needs_outro_reopen
            && !needs_new_outro
            && !needs_outro_tail_shift
            && plan.validate(duration_ms).is_ok())
    {
        return Ok(ReconciledPlan {
            plan,
            changed: false,
        });
    }
    let Some(duration) = duration_ms.filter(|d| *d > 0) else {
        return Err(invalid("missing duration for adaptive plan reconciliation"));
    };
    let outro_samples =
        prune_invalid_selected_samples(store, &mut plan.selected_samples, duration)?;
    let outro_needed = crate::fingerprint_job::outro_expected(
        Some(duration),
        plan.policy.full_window_duration_secs,
    );
    let mut has_outro = false;
    let ledger_id = row.file.file_id.to_string();
    for search in &mut plan.searches {
        if let Some(prev_job) = origin_job_id {
            let prior_windows = store.fingerprint_attempt_windows_for_target(
                prev_job,
                &ledger_id,
                super::intro_search::name(search.kind),
            )?;
            for (start_ms, end_ms) in prior_windows {
                search.record_consumed(SampleWindow::new(start_ms, end_ms));
            }
        }
        match search.kind {
            SegmentKind::Intro => reconcile_intro_search(search, duration),
            SegmentKind::Outro => {
                has_outro = true;
                reconcile_outro_search(
                    row,
                    search,
                    &plan.policy,
                    duration,
                    outro_needed,
                    outro_samples,
                )?;
            }
        }
    }
    if outro_needed && !has_outro {
        let (window, phase) = plan_fresh_window(row, SegmentKind::Outro, duration, &plan.policy)?;
        plan.searches
            .push(KindSearch::new(SegmentKind::Outro, window, phase));
    }
    plan.validate(Some(duration))?;
    Ok(ReconciledPlan {
        plan,
        changed: true,
    })
}

fn validate_plan_structure(plan: &CapturePlan) -> Result<(), StoreError> {
    if plan.policy.full_window_duration_secs == 0 {
        return Err(invalid("empty initial window"));
    }
    validate_evidence_policy(&plan.policy)?;
    match plan.sampling_mode.as_str() {
        "full_window" => {
            return if plan.searches.is_empty() && plan.selected_samples.is_empty() {
                Ok(())
            } else {
                Err(invalid("adaptive state in full-window plan"))
            };
        }
        "adaptive" => {}
        _ => return Err(invalid("unsupported sampling mode")),
    }
    validate_adaptive_policy(&plan.policy)?;
    let mut kinds = HashSet::new();
    for search in &plan.searches {
        if !kinds.insert(search.kind) {
            return Err(invalid("duplicate kind"));
        }
        validate_search_structure(search, &plan.policy)?;
    }
    let unique = plan.selected_samples.iter().collect::<HashSet<_>>();
    if unique.len() != plan.selected_samples.len()
        || unique.iter().any(|id| id.is_empty())
        || plan.selected_samples.len() > plan.searches.len() * plan.policy.max_windows_per_kind
    {
        return Err(invalid("unbounded or duplicate selected samples"));
    }
    Ok(())
}

fn validate_search_structure(
    search: &KindSearch,
    policy: &SamplingPolicy,
) -> Result<(), StoreError> {
    let limit = if search.kind == SegmentKind::Outro {
        policy.max_windows_per_kind.min(2)
    } else {
        policy.max_windows_per_kind
    };
    if search.windows.len() > limit
        || (search.pending.is_some() && search.terminal_reason.is_some())
        || (search.windows.is_empty()
            && search.pending.is_none()
            && search.terminal_reason.is_none())
    {
        return Err(invalid("contradictory search state"));
    }
    for (index, window) in search.windows.iter().enumerate() {
        validate_window_shape(window, search.kind)?;
        if search.windows[..index].contains(window) {
            return Err(invalid("duplicate window"));
        }
    }
    if let Some(window) = &search.pending {
        validate_window_shape(window, search.kind)?;
    }
    if let Some(phase) = search.pending_phase.as_deref()
        && (search.pending.is_none()
            || !matches!(
                phase,
                "fast_verify" | "full_window" | "fallback_full_window"
            ))
    {
        return Err(invalid("invalid pending capture phase"));
    }
    Ok(())
}

fn validate_window_shape(window: &SampleWindow, kind: SegmentKind) -> Result<(), StoreError> {
    if window.validate().is_err()
        || window.duration_ms() > 300_000
        || (kind == SegmentKind::Intro && window.end_ms > 600_000)
    {
        return Err(invalid("window outside bounded kind search"));
    }
    Ok(())
}

fn reconcile_intro_search(search: &mut KindSearch, duration: i64) {
    search
        .windows
        .retain(|w| validate_window(w, SegmentKind::Intro, Some(duration)).is_ok());
    if let Some(pending) = search.pending.clone()
        && validate_window(&pending, SegmentKind::Intro, Some(duration)).is_err()
    {
        let clamped_end = pending.end_ms.min(duration).min(600_000);
        if pending.start_ms < duration && clamped_end > pending.start_ms {
            let clamped = SampleWindow::new(pending.start_ms, clamped_end);
            search.pending = Some(clamped);
        } else {
            search.pending = None;
            search.pending_phase = None;
            search.terminal_reason = Some("window_outside_duration".into());
        }
    }
    if let Some(pending) = &search.pending
        && !search.windows.contains(pending)
        && !search.consumed_windows.contains(pending)
        && search.distinct_window_count() >= 3
    {
        search.pending = None;
        search.pending_phase = None;
        search.terminal_reason = Some("sampling_limit: distinct window budget exhausted".into());
    }
    if search.windows.is_empty() && search.pending.is_none() && search.terminal_reason.is_none() {
        search.terminal_reason = Some("window_outside_duration".into());
    }
}

pub(in crate::probe_manager) fn stage_segment_kind(
    stage: store::ProbeStage,
) -> Option<SegmentKind> {
    match stage {
        store::ProbeStage::Intro => Some(SegmentKind::Intro),
        store::ProbeStage::Outro => Some(SegmentKind::Outro),
        store::ProbeStage::Metadata => None,
    }
}

pub(in crate::probe_manager) fn reconciled_retry_target(
    base: &store::ProbeRetryTarget,
    stage: store::ProbeStage,
    plan: &CapturePlan,
    encoded_plan: &str,
) -> Option<store::ProbeRetryTarget> {
    let kind = stage_segment_kind(stage)?;
    let search = plan.searches.iter().find(|s| s.kind == kind)?;
    let pending = search.pending.as_ref()?;
    Some(store::ProbeRetryTarget {
        window_start_ms: pending.start_ms,
        window_end_ms: pending.end_ms,
        source_profile_key: base.source_profile_key.clone(),
        sampling_mode: plan.sampling_mode.clone(),
        phase: search
            .pending_phase
            .clone()
            .unwrap_or_else(|| base.phase.clone()),
        sampling_plan_json: encoded_plan.to_owned(),
        origin_job_id: base.origin_job_id.clone(),
        prior_attempts: base.prior_attempts,
        selected_audio_index: base.selected_audio_index,
    })
}

pub(in crate::probe_manager) fn is_budget_sampling_limit_reason(reason: &str) -> bool {
    reason.contains("sampling_limit")
        && (reason.contains("Attempt budget exhausted")
            || reason.contains("retry budget exhausted")
            || reason.contains("distinct window budget exhausted")
            || reason.contains("exceeds window budget")
            || reason.contains("attempt budget exhausted"))
}

#[derive(Clone, Copy)]
struct OutroSamplePrune {
    removed_any: bool,
    kept_any: bool,
}

fn full_tail_moved(search: &KindSearch, duration_ms: i64, policy: &SamplingPolicy) -> bool {
    if search.kind != SegmentKind::Outro
        || !matches!(
            search.pending_phase.as_deref(),
            Some("full_window" | "fallback_full_window")
        )
    {
        return false;
    }
    let expected = crate::fingerprint_job::expected_outro_window(
        Some(duration_ms),
        policy.full_window_duration_secs,
    );
    search
        .pending
        .as_ref()
        .is_some_and(|window| match expected.as_ref() {
            None => true,
            Some(exp) => window.end_ms != exp.end_ms || window.duration_ms() < exp.duration_ms(),
        })
}

fn reconcile_outro_search(
    row: &domain::FileCoverage,
    search: &mut KindSearch,
    policy: &SamplingPolicy,
    duration: i64,
    outro_needed: bool,
    outro_samples: OutroSamplePrune,
) -> Result<(), StoreError> {
    if !outro_needed {
        search.windows.clear();
        search.pending = None;
        search.pending_phase = None;
        search.terminal_reason = Some("outro_not_expected_for_duration".into());
        return Ok(());
    }
    let had_windows = !search.windows.is_empty();
    for existing in search.windows.clone() {
        search.record_consumed(existing);
    }
    search
        .windows
        .retain(|w| validate_window(w, SegmentKind::Outro, Some(duration)).is_ok());
    let pending_valid = search.pending.as_ref().is_some_and(|w| {
        validate_window(w, SegmentKind::Outro, Some(duration)).is_ok()
            && !full_tail_moved(search, duration, policy)
    });
    let reopened = search.terminal_reason.as_deref() == Some("outro_not_expected_for_duration");
    let all_prior_invalidated = (had_windows || outro_samples.removed_any)
        && search.windows.is_empty()
        && !outro_samples.kept_any;
    let terminated_by_budget = search
        .terminal_reason
        .as_deref()
        .is_some_and(is_budget_sampling_limit_reason);
    let attempts_exhausted = search.prior_attempts >= policy.max_attempts_per_kind;
    if ((!pending_valid && search.pending.is_some())
        || reopened
        || (all_prior_invalidated && search.pending.is_none()))
        && !terminated_by_budget
        && !attempts_exhausted
    {
        let (window, phase) = plan_fresh_window(row, SegmentKind::Outro, duration, policy)?;
        let limit = policy.max_windows_per_kind.min(2);
        if search.windows.contains(&window)
            || search.consumed_windows.contains(&window)
            || search.distinct_window_count() < limit
        {
            search.pending = Some(window);
            search.pending_phase = Some(phase.to_string());
            search.terminal_reason = None;
        } else {
            search.pending = None;
            search.pending_phase = None;
            search.terminal_reason =
                Some("sampling_limit: distinct window budget exhausted".into());
        }
    }
    if search.windows.is_empty() && search.pending.is_none() && search.terminal_reason.is_none() {
        search.terminal_reason = Some(if attempts_exhausted {
            "sampling_limit: attempt budget exhausted".into()
        } else {
            "window_outside_duration".into()
        });
    }
    Ok(())
}

fn plan_fresh_window(
    row: &domain::FileCoverage,
    kind: SegmentKind,
    duration_ms: i64,
    policy: &SamplingPolicy,
) -> Result<(SampleWindow, &'static str), StoreError> {
    let (_, episode) =
        super::super::require_episode_coordinates(row).map_err(|e| invalid(&e.to_string()))?;
    let descriptor = marker::adaptive::EpisodeDescriptor {
        ledger_id: row.file.file_id.to_string(),
        episode,
        source_version: row.file.version.source_version.clone(),
        duration_ms,
    };
    let decision = marker::adaptive::plan_episode_window(
        &descriptor,
        kind,
        &Default::default(),
        policy,
        &Default::default(),
    );
    Ok(match decision {
        marker::adaptive::WindowDecision::Full { window, .. } => (window, "full_window"),
        marker::adaptive::WindowDecision::Verify { window, .. } => (window, "fast_verify"),
    })
}

fn prune_invalid_selected_samples(
    store: &store::Store,
    selected_samples: &mut Vec<String>,
    duration: i64,
) -> Result<OutroSamplePrune, StoreError> {
    let mut kept = Vec::with_capacity(selected_samples.len());
    let mut removed_any = false;
    let mut kept_any = false;
    for sample_id in selected_samples.iter() {
        let Some(sample) = store.fingerprint_sample_by_id(sample_id)? else {
            kept.push(sample_id.clone());
            continue;
        };
        let kind = if sample.kind == "outro" {
            SegmentKind::Outro
        } else {
            SegmentKind::Intro
        };
        let window = SampleWindow::new(sample.window_start_ms, sample.window_end_ms);
        if validate_window(&window, kind, Some(duration)).is_ok() {
            if kind == SegmentKind::Outro {
                kept_any = true;
            }
            kept.push(sample_id.clone());
        } else if kind == SegmentKind::Outro {
            removed_any = true;
        }
    }
    *selected_samples = kept;
    Ok(OutroSamplePrune {
        removed_any,
        kept_any,
    })
}

#[cfg(test)]
mod tests {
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
            reconcile_plan_for_duration(&store, &row, &no_outro_json, Some(2_400_000), None)
                .unwrap();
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
        let mk =
            |outro_window: SampleWindow, prior_attempts: usize, terminal_reason: Option<&str>| {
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
            Some(
                "sampling_limit: finite independent windows exhausted; seam context is not joined",
            ),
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
        let grown =
            reconcile_plan_for_duration(&store, &row, &encoded, Some(1_800_000), None).unwrap();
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
}
