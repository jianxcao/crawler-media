//! Per-search pending window accounting and error handling for adaptive capture.

use super::{
    AdaptiveCaptureContext, CaptureAbort, CapturePlan, EpisodeCaptureRequest, ProbeManager,
    ProbeUnit, capture_kind, distinct_window_count, has_usable_intro, persist,
};

pub(super) struct ReservedWindow {
    pub(super) window: marker::SampleWindow,
    pub(super) phase: String,
    pub(super) window_limit: usize,
    pub(super) reserved: bool,
}

pub(super) fn reserve_pending_window(
    manager: &ProbeManager,
    unit: &ProbeUnit,
    request: &EpisodeCaptureRequest,
    captured_plan: &mut CapturePlan,
    index: usize,
    ledger_id: &str,
) -> Result<Option<ReservedWindow>, CaptureAbort> {
    let Some(window) = captured_plan.searches[index].pending.clone() else {
        return Ok(None);
    };
    let phase = captured_plan.searches[index]
        .pending_phase
        .clone()
        .unwrap_or_else(|| "scheduled_capture".into());
    let kind = captured_plan.searches[index].kind;
    let windows = manager
        .store
        .fingerprint_attempt_windows_for_target(
            &request.job_id,
            ledger_id,
            super::super::intro_search::name(kind),
        )
        .map_err(|e| e.to_string())?;
    let raw_attempts: Vec<_> = windows
        .into_iter()
        .map(|(start, end)| marker::SampleWindow::new(start, end))
        .collect();
    let window_limit = if kind == marker::SegmentKind::Outro {
        request.policy.max_windows_per_kind.min(2)
    } else {
        request.policy.max_windows_per_kind
    };
    let search = &mut captured_plan.searches[index];
    for w in &raw_attempts {
        search.record_consumed(w.clone());
        if crate::fingerprint_job::adaptive::valid_adaptive_window(
            w,
            kind,
            request.media_duration_ms,
        ) {
            search.record(w.clone());
        }
    }
    let window_counted =
        search.consumed_windows.contains(&window) || search.windows.contains(&window);
    let at_limit = distinct_window_count(&search.consumed_windows, &search.windows) >= window_limit;
    if !window_counted && at_limit {
        search.pending = None;
        search.pending_phase = None;
        search.terminal_reason = Some("sampling_limit: distinct window budget exhausted".into());
        persist(manager, unit, captured_plan)?;
        return Ok(None);
    }
    let reserved = !search.windows.contains(&window);
    search.record(window.clone());
    persist(manager, unit, captured_plan)?;
    Ok(Some(ReservedWindow {
        window,
        phase,
        window_limit,
        reserved,
    }))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_reserved_window(
    manager: &ProbeManager,
    unit: &ProbeUnit,
    context: &AdaptiveCaptureContext,
    request: &EpisodeCaptureRequest,
    captured_plan: &mut CapturePlan,
    index: usize,
    item: &ReservedWindow,
    stage_key: &str,
    selected_audio: Option<u32>,
) -> Result<Option<marker::EpisodeEvidence>, CaptureAbort> {
    match capture_kind(
        manager,
        context,
        request,
        captured_plan,
        index,
        &item.window,
        &item.phase,
        stage_key,
        selected_audio,
    )
    .await
    {
        Ok(sample) => Ok(Some(sample)),
        Err(CaptureAbort::Exhausted) => {
            let search = &mut captured_plan.searches[index];
            if item.reserved {
                search.windows.retain(|old| old != &item.window);
            }
            search.pending = None;
            search.pending_phase = None;
            search.terminal_reason = Some("sampling_limit: retry budget exhausted".into());
            persist(manager, unit, captured_plan)?;
            let more = captured_plan.searches[index + 1..]
                .iter()
                .any(|s| s.pending.is_some());
            if more || !captured_plan.selected_samples.is_empty() {
                Ok(None)
            } else {
                Err(CaptureAbort::Exhausted)
            }
        }
        Err(CaptureAbort::BudgetExhausted(error)) => {
            let search = &mut captured_plan.searches[index];
            if item.reserved {
                search.windows.retain(|old| old != &item.window);
            }
            search.pending = None;
            search.pending_phase = None;
            search.terminal_reason = Some(format!("sampling_limit: {error}"));
            persist(manager, unit, captured_plan)?;
            Ok(None)
        }
        Err(CaptureAbort::CaptureFailed { failure, kind, .. }) => {
            let usable_intro = kind == marker::SegmentKind::Outro
                && has_usable_intro(manager, request, captured_plan);
            Err(CaptureAbort::CaptureFailed {
                failure,
                kind,
                usable_intro,
            })
        }
        Err(error) => Err(error),
    }
}

pub(super) fn commit_captured_sample(
    manager: &ProbeManager,
    unit: &ProbeUnit,
    captured_plan: &mut CapturePlan,
    index: usize,
    item: &ReservedWindow,
    sample: marker::EpisodeEvidence,
) -> Result<(), CaptureAbort> {
    let search = &mut captured_plan.searches[index];
    // A cache hit has its own actual geometry. A request that did no physical
    // work does not consume an additional off-book or duplicate window slot.
    if item.reserved && sample.capture.window != item.window {
        search.windows.retain(|old| old != &item.window);
    }
    let sample_counted = search.consumed_windows.contains(&sample.capture.window)
        || search.windows.contains(&sample.capture.window);
    if !sample_counted
        && distinct_window_count(&search.consumed_windows, &search.windows) >= item.window_limit
    {
        search.pending = None;
        search.pending_phase = None;
        search.terminal_reason =
            Some("sampling_limit: actual cached geometry exceeds window budget".into());
        persist(manager, unit, captured_plan)?;
        return Ok(());
    }
    search.record(sample.capture.window.clone());
    search.pending = None;
    search.pending_phase = None;
    if !captured_plan.selected_samples.contains(&sample.sample_id) {
        captured_plan.selected_samples.push(sample.sample_id);
    }
    persist(manager, unit, captured_plan)?;
    Ok(())
}
