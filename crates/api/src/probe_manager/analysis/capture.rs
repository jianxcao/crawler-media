use super::super::stages::FingerprintRunOutcome;
use super::*;
use crate::fingerprint_job::{AdaptiveCaptureContext, CapturePolicy, EpisodeCaptureRequest};

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(in crate::probe_manager) struct CapturePlan {
    pub searches: Vec<super::intro_search::KindSearch>,
    pub selected_samples: Vec<String>,
    pub policy: marker::SamplingPolicy,
    pub sampling_mode: String,
    /// Original `marker_refresh` job ID that owns this capture plan, inherited
    /// across retry jobs so reference episodes retain their explicit audio track.
    #[serde(default)]
    pub refresh_job_id: Option<String>,
}

enum CaptureAbort {
    Deferred,
    Exhausted,
    OwnershipLost,
    ReadWaitStopped,
    StoreFailed {
        message: String,
    },
    Cancelled(String),
    BudgetExhausted(String),
    SamplingLimit(String),
    CaptureFailed {
        failure: Box<marker::CaptureFailure>,
        kind: marker::SegmentKind,
        usable_intro: bool,
    },
    Other(String),
}

impl From<String> for CaptureAbort {
    fn from(error: String) -> Self {
        Self::Other(error)
    }
}

impl From<&str> for CaptureAbort {
    fn from(error: &str) -> Self {
        Self::Other(error.to_string())
    }
}

fn from_adaptive_error(
    error: crate::fingerprint_job::adaptive::capture::AdaptiveCaptureError,
    kind: marker::SegmentKind,
) -> CaptureAbort {
    use crate::fingerprint_job::adaptive::capture::AdaptiveCaptureError as E;
    match error {
        E::ReadWaitStopped => CaptureAbort::ReadWaitStopped,
        E::StoreReadFailed { busy: true, .. } => CaptureAbort::ReadWaitStopped,
        E::StoreReadFailed {
            busy: false,
            message,
        } => CaptureAbort::StoreFailed { message },
        E::Cancelled { message } => CaptureAbort::Cancelled(message),
        E::BudgetExhausted(msg) => CaptureAbort::BudgetExhausted(msg),
        E::SamplingLimit(msg) => CaptureAbort::SamplingLimit(msg),
        E::CaptureFailed(failure) => CaptureAbort::CaptureFailed {
            failure,
            kind,
            usable_intro: false,
        },
        E::Other(msg) => CaptureAbort::Other(msg),
    }
}

enum CaptureCompletion {
    Captured,
    ConfirmedSilent,
}

pub(in crate::probe_manager) async fn capture_target(
    manager: &ProbeManager,
    unit: &ProbeUnit,
    plan: &CapturePlan,
    control: &marker::WorkControl,
) -> FingerprintRunOutcome {
    match capture(manager, unit, plan, control).await {
        Ok(CaptureCompletion::Captured) => FingerprintRunOutcome::Complete,
        Ok(CaptureCompletion::ConfirmedSilent) => FingerprintRunOutcome::NotApplicable {
            reason: "no_audio_track".into(),
        },
        Err(CaptureAbort::Deferred) => FingerprintRunOutcome::Cancelled {
            reason: "capture_stage_deferred: retry backoff active".into(),
        },
        Err(CaptureAbort::Exhausted) => FingerprintRunOutcome::Cancelled {
            reason: "capture_stage_exhausted: retry budget exhausted".into(),
        },
        Err(CaptureAbort::OwnershipLost) => FingerprintRunOutcome::Cancelled {
            reason: "capture stage ownership lost".into(),
        },
        Err(CaptureAbort::ReadWaitStopped) => FingerprintRunOutcome::Retry,
        Err(CaptureAbort::StoreFailed { message }) => FingerprintRunOutcome::Failed {
            error_kind: "store_error".into(),
            error: message,
        },
        Err(CaptureAbort::Cancelled(reason)) => FingerprintRunOutcome::Cancelled { reason },
        Err(CaptureAbort::BudgetExhausted(error) | CaptureAbort::SamplingLimit(error)) => {
            FingerprintRunOutcome::Partial {
                error_kind: "sampling_limit".into(),
                error,
            }
        }
        Err(CaptureAbort::CaptureFailed {
            failure,
            kind,
            usable_intro,
        }) => {
            let error_kind = adaptive_failure_kind(&failure.kind).into();
            let error = format!("Capture failed: {failure}");
            if kind == marker::SegmentKind::Outro && usable_intro {
                FingerprintRunOutcome::Partial { error_kind, error }
            } else {
                FingerprintRunOutcome::Failed { error_kind, error }
            }
        }
        Err(CaptureAbort::Other(error)) if error.contains("unit_time_mapping_unsupported") => {
            FingerprintRunOutcome::Failed {
                error_kind: "unit_time_mapping_unsupported".into(),
                error,
            }
        }
        Err(CaptureAbort::Other(error)) => FingerprintRunOutcome::Partial {
            error_kind: "network".into(),
            error,
        },
    }
}

fn adaptive_failure_kind(kind: &marker::CaptureFailureKind) -> &'static str {
    match kind {
        marker::CaptureFailureKind::Io => "network",
        marker::CaptureFailureKind::Timeout => "timeout",
        marker::CaptureFailureKind::EmptyAudio => "empty_audio",
        marker::CaptureFailureKind::InvalidWindow => "invalid_window",
        marker::CaptureFailureKind::Decode => "decode",
        marker::CaptureFailureKind::Cancelled => "cancelled",
    }
}

async fn capture(
    manager: &ProbeManager,
    unit: &ProbeUnit,
    plan: &CapturePlan,
    control: &marker::WorkControl,
) -> Result<CaptureCompletion, CaptureAbort> {
    let job_id = unit.job_id.clone().ok_or("capture job missing")?;
    let policy = plan.policy.clone();
    let season = super::super::require_episode_coordinates(&unit.row)
        .map_err(|e| e.to_string())?
        .0;
    let templates = models::load(
        manager,
        SeasonKey {
            media_id: unit.row.file.media_id,
            season,
        },
        &policy,
        None,
    )
    .map_err(|e| e.to_string())?;
    let duration = metadata_duration(manager, &unit.row).map_err(store_abort)?;
    let selected_audio = manager.selected_audio_for_unit(unit);
    let source = crate::fingerprint_job::try_source_for_file_selected(
        &manager.store,
        &unit.row.file,
        selected_audio,
    )
    .map_err(store_abort)?;
    let stage_key = crate::fingerprint_job::key_for_file_selected(
        &manager.store,
        &unit.row.file,
        policy.full_window_duration_secs,
        duration,
        source.as_ref().map(|s| s.audio_stream_index),
    );
    if source.is_none()
        && matches!(
            super::super::policy::audio_availability_for_file(
                &manager.store,
                &unit.row.file,
                selected_audio,
            )
            .map_err(store_abort)?,
            super::super::policy::AudioAvailability::ConfirmedSilent
        )
    {
        let mut stages = vec![store::ProbeStage::Intro];
        if crate::fingerprint_job::outro_expected(duration, policy.full_window_duration_secs) {
            stages.push(store::ProbeStage::Outro);
        }
        let now = manager.clock.lock().now_ms();
        super::super::stages::mark_stages_not_applicable(
            manager,
            &unit.row.file.file_id.to_string(),
            &job_id,
            &stage_key,
            &stages,
            "no_audio_track",
            "confirmed video with no audio tracks",
            now,
        )
        .map_err(store_abort)?;
        return Ok(CaptureCompletion::ConfirmedSilent);
    }
    let (gate, _leases) = super::super::progress::MetadataPriorityGate::for_rows(
        manager,
        std::slice::from_ref(unit),
    )?;
    let gate = gate.with_unit_control(unit.row.file.file_id.to_string(), control.clone());
    let context = AdaptiveCaptureContext {
        store: manager.store_access(),
        matcher: manager.fingerprint_engine.clone(),
        capture: Arc::new(
            crate::fingerprint_job::capture_measurement::CaptureMeasurement {
                engine: manager.capture_engine.clone(),
                timings: manager.timings.clone(),
                job_id: Some(job_id.clone()),
            },
        ),
        gate: Arc::new(gate),
        timings: Some(manager.timings.clone()),
    };
    let request = EpisodeCaptureRequest {
        job_id: job_id.clone(),
        row: unit.row.clone(),
        source_version: unit.row.file.version.source_version.clone(),
        media_duration_ms: duration,
        audio_stream_index: source.as_ref().map(|s| s.audio_stream_index),
        capture_profile_key: crate::fingerprint_job::capture_profile_key(
            &crate::fingerprint_job::profile_for_source(source.as_ref()),
        ),
        policy: policy.clone(),
        capture_policy: if unit.reuse_fingerprint_cache {
            CapturePolicy::ReuseValid
        } else {
            CapturePolicy::Recapture
        },
        templates,
        cost_summary: load_source_cost_summary(manager, unit.row.file.media_id, season),
    };
    capture_pending(
        manager,
        unit,
        plan,
        &context,
        &request,
        &stage_key,
        selected_audio,
    )
    .await
    .map(|()| CaptureCompletion::Captured)
}

fn load_source_cost_summary(
    manager: &ProbeManager,
    media_id: domain::MediaId,
    season: u32,
) -> marker::adaptive::SourceCostSummary {
    let Ok(attempts) = manager
        .store
        .list_season_fingerprint_attempts(media_id, season, 48)
    else {
        return Default::default();
    };
    observations_to_cost_summary(&attempts)
}

fn observations_to_cost_summary(
    attempts: &[store::StoredFingerprintAttempt],
) -> marker::adaptive::SourceCostSummary {
    let mut observations = Vec::with_capacity(attempts.len());
    for attempt in attempts {
        let succeeded = attempt.status == "succeeded";
        if !succeeded && attempt.status != "failed" {
            continue;
        }
        let window_duration_ms = (attempt.window_end_ms - attempt.window_start_ms).max(0);
        let parsed = serde_json::from_str::<marker::CaptureMetrics>(&attempt.metrics_json).ok();
        let fallback_elapsed = attempt
            .finished_at_ms
            .map(|fin| fin.saturating_sub(attempt.started_at_ms).max(0) as u64)
            .unwrap_or(0);
        let raw_elapsed = parsed
            .as_ref()
            .map(|m| m.elapsed_ms)
            .filter(|&e| e > 0)
            .unwrap_or(fallback_elapsed);
        let capture_process_ms = if succeeded {
            parsed.as_ref().and_then(|m| m.capture_process_ms)
        } else {
            None
        };
        let time_to_first_pcm_ms = if succeeded {
            parsed.as_ref().and_then(|m| m.time_to_first_pcm_ms)
        } else {
            None
        };
        observations.push(marker::adaptive::AttemptCostObservation {
            phase: attempt.phase.clone(),
            succeeded,
            window_duration_ms,
            elapsed_ms: raw_elapsed,
            capture_process_ms,
            time_to_first_pcm_ms,
            group_key: Some(format!(
                "{}:{}:{}",
                attempt.job_id, attempt.ledger_id, attempt.kind
            )),
        });
    }
    marker::adaptive::SourceCostSummary::from_observations(&observations)
}

#[path = "capture_pending.rs"]
mod pending;

async fn capture_pending(
    manager: &ProbeManager,
    unit: &ProbeUnit,
    plan: &CapturePlan,
    context: &AdaptiveCaptureContext,
    request: &EpisodeCaptureRequest,
    stage_key: &str,
    selected_audio: Option<u32>,
) -> Result<(), CaptureAbort> {
    let ledger_id = unit.row.file.file_id.to_string();
    let mut captured_plan = plan.clone();
    initialize_searches(unit, request, &mut captured_plan)?;
    for index in 0..captured_plan.searches.len() {
        let Some(item) = pending::reserve_pending_window(
            manager,
            unit,
            request,
            &mut captured_plan,
            index,
            &ledger_id,
        )?
        else {
            continue;
        };
        let Some(sample) = pending::execute_reserved_window(
            manager,
            unit,
            context,
            request,
            &mut captured_plan,
            index,
            &item,
            stage_key,
            selected_audio,
        )
        .await?
        else {
            continue;
        };
        pending::commit_captured_sample(manager, unit, &mut captured_plan, index, &item, sample)?;
    }
    if captured_plan.selected_samples.is_empty()
        && captured_plan
            .searches
            .iter()
            .all(|s| s.pending.is_none() && !s.deferred_for_siblings)
        && let Some(reason) = captured_plan
            .searches
            .iter()
            .filter_map(|s| s.terminal_reason.as_deref())
            .find(|reason| reason.starts_with("sampling_limit:"))
    {
        return Err(CaptureAbort::BudgetExhausted(reason.to_owned()));
    }
    Ok(())
}

fn has_usable_intro(
    manager: &ProbeManager,
    request: &EpisodeCaptureRequest,
    plan: &CapturePlan,
) -> bool {
    let ledger_id = request.row.file.file_id.to_string();
    let expected_source = crate::fingerprint_job::source_for_file_selected(
        &manager.store,
        &request.row.file,
        request.audio_stream_index,
    );
    let Some(expected_source) = expected_source else {
        return false;
    };
    plan.selected_samples.iter().any(|sample_id| {
        let Ok(Some(sample)) = manager.store.fingerprint_sample_by_id(sample_id) else {
            return false;
        };
        if sample.ledger_id != ledger_id
            || sample.kind != "intro"
            || sample.source_version != request.source_version
            || sample.capture_profile_key != request.capture_profile_key
        {
            return false;
        }
        let window = marker::SampleWindow::new(sample.window_start_ms, sample.window_end_ms);
        if !crate::fingerprint_job::adaptive::valid_adaptive_window(
            &window,
            marker::SegmentKind::Intro,
            request.media_duration_ms,
        ) {
            return false;
        }
        let capture = crate::fingerprint_job::adaptive::stored_sample_to_evidence(
            &sample,
            0,
            marker::SegmentKind::Intro,
            request.media_duration_ms,
        )
        .capture;
        crate::fingerprint_job::reusable_capture(
            &capture,
            &request.capture_profile_key,
            &window,
            Some(&expected_source),
        )
    })
}

fn distinct_window_count(
    raw_attempts: &[marker::SampleWindow],
    plan_windows: &[marker::SampleWindow],
) -> usize {
    raw_attempts
        .iter()
        .chain(plan_windows.iter())
        .map(|w| (w.start_ms, w.end_ms))
        .collect::<std::collections::HashSet<_>>()
        .len()
}

fn initialize_searches(
    unit: &ProbeUnit,
    request: &EpisodeCaptureRequest,
    plan: &mut CapturePlan,
) -> Result<(), String> {
    let duration = request.media_duration_ms;
    let policy = &request.policy;
    if plan.searches.is_empty() {
        for kind in [marker::SegmentKind::Intro, marker::SegmentKind::Outro] {
            if kind == marker::SegmentKind::Outro
                && !crate::fingerprint_job::outro_expected(
                    duration,
                    policy.full_window_duration_secs,
                )
            {
                continue;
            }
            let descriptor = marker::adaptive::EpisodeDescriptor {
                ledger_id: unit.row.file.file_id.to_string(),
                episode: super::super::require_episode_coordinates(&unit.row)
                    .map_err(|e| e.to_string())?
                    .1,
                source_version: request.source_version.clone(),
                duration_ms: duration.unwrap_or(0),
            };
            let decision = marker::adaptive::plan_episode_window(
                &descriptor,
                kind,
                &request.templates,
                &policy,
                &request.cost_summary,
            );
            let (window, phase) = match decision {
                marker::adaptive::WindowDecision::Full { window, .. } => (window, "full_window"),
                marker::adaptive::WindowDecision::Verify { window, .. } => (window, "fast_verify"),
            };
            plan.searches
                .push(super::intro_search::KindSearch::new(kind, window, phase));
        }
    }
    Ok(())
}

fn persist(manager: &ProbeManager, unit: &ProbeUnit, plan: &CapturePlan) -> Result<(), String> {
    let job = unit.job_id.as_deref().ok_or("capture job missing")?;
    if !manager
        .store
        .put_probe_sampling_plan(
            job,
            &unit.row.file.file_id.to_string(),
            &serde_json::to_string(plan).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?
    {
        return Err("capture plan ownership lost".into());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn capture_kind(
    manager: &ProbeManager,
    context: &AdaptiveCaptureContext,
    request: &EpisodeCaptureRequest,
    plan: &CapturePlan,
    search_index: usize,
    window: &marker::SampleWindow,
    phase: &str,
    stage_key: &str,
    selected_audio: Option<u32>,
) -> Result<marker::EpisodeEvidence, CaptureAbort> {
    let search = &plan.searches[search_index];
    let job_id = &request.job_id;
    let kind = search.kind;
    let duration = request.media_duration_ms;
    let descriptor = marker::adaptive::EpisodeDescriptor {
        ledger_id: request.row.file.file_id.to_string(),
        episode: super::super::require_episode_coordinates(&request.row)
            .map_err(|e| e.to_string())?
            .1,
        source_version: request.source_version.clone(),
        duration_ms: duration.unwrap_or(0),
    };
    let key = store::ProbeStageKey {
        ledger_id: descriptor.ledger_id.clone(),
        context_key: stage_key.to_string(),
        stage: if kind == marker::SegmentKind::Intro {
            store::ProbeStage::Intro
        } else {
            store::ProbeStage::Outro
        },
    };
    let now = manager.clock.lock().now_ms();
    let claim = manager
        .store
        .library_write(|db| {
            db.adopt_probe_context(&descriptor.ledger_id, stage_key)?;
            db.claim_admitted_capture_stage(&key, job_id, now)
        })
        .map_err(|e| CaptureAbort::Other(e.to_string()))?;
    match claim {
        store::CaptureStageClaim::Claimed => {}
        store::CaptureStageClaim::Deferred => return Err(CaptureAbort::Deferred),
        store::CaptureStageClaim::Exhausted => return Err(CaptureAbort::Exhausted),
        store::CaptureStageClaim::OwnershipLost => return Err(CaptureAbort::OwnershipLost),
    }
    let mut attempts = manager
        .store
        .fingerprint_attempt_windows_for_target(
            job_id,
            &descriptor.ledger_id,
            super::intro_search::name(kind),
        )
        .map_err(|e| e.to_string())?
        .len()
        .saturating_add(search.prior_attempts);
    let result = crate::fingerprint_job::adaptive::capture::capture_bounded_sample(
        context,
        request,
        kind,
        window,
        phase,
        &mut attempts,
    )
    .await;
    if matches!(
        &result,
        Err(crate::fingerprint_job::adaptive::capture::AdaptiveCaptureError::ReadWaitStopped)
            | Err(
                crate::fingerprint_job::adaptive::capture::AdaptiveCaptureError::StoreReadFailed {
                    busy: true,
                    ..
                }
            )
    ) {
        return Err(CaptureAbort::ReadWaitStopped);
    }
    let (completion, retry_target) = adaptive_completion_and_target(
        request,
        plan,
        window,
        phase,
        attempts,
        selected_audio,
        &result,
    )?;
    let completed_window = result
        .as_ref()
        .ok()
        .map(|sample| (sample.capture.window.start_ms, sample.capture.window.end_ms));
    let now = manager.clock.lock().now_ms();
    let finished = manager
        .store
        .finish_probe_stage_with_target(
            &key,
            job_id,
            &completion,
            retry_target.as_ref(),
            completed_window,
            now,
        )
        .map_err(|e| e.to_string())?;
    if !finished && result.is_ok() {
        return Err(CaptureAbort::OwnershipLost);
    }
    result.map_err(|error| from_adaptive_error(error, kind))
}

fn adaptive_completion_and_target(
    request: &EpisodeCaptureRequest,
    plan: &CapturePlan,
    window: &marker::SampleWindow,
    phase: &str,
    attempts: usize,
    selected_audio: Option<u32>,
    result: &Result<
        marker::EpisodeEvidence,
        crate::fingerprint_job::adaptive::capture::AdaptiveCaptureError,
    >,
) -> Result<(store::ProbeStageCompletion, Option<store::ProbeRetryTarget>), CaptureAbort> {
    use crate::fingerprint_job::adaptive::capture::AdaptiveCaptureError as E;
    let completion = match result {
        Ok(_) => store::ProbeStageCompletion::Succeeded,
        Err(E::BudgetExhausted(msg)) => store::ProbeStageCompletion::NotApplicable {
            error_kind: Some("sampling_limit".into()),
            error: Some(msg.clone()),
        },
        Err(E::Cancelled { message }) => store::ProbeStageCompletion::Cancelled {
            reason: message.clone(),
        },
        Err(E::StoreReadFailed { message, .. }) => store::ProbeStageCompletion::Failed {
            error_kind: "store_error".into(),
            error: message.clone(),
        },
        Err(E::CaptureFailed(failure)) => store::ProbeStageCompletion::Failed {
            error_kind: adaptive_failure_kind(&failure.kind).into(),
            error: format!("Capture failed: {failure}"),
        },
        Err(error) => store::ProbeStageCompletion::Failed {
            error_kind: "network".into(),
            error: error.to_string(),
        },
    };
    let retry_target = if matches!(completion, store::ProbeStageCompletion::Failed { .. }) {
        let sampling_plan_json = serde_json::to_string(plan).map_err(|e| e.to_string())?;
        Some(store::ProbeRetryTarget {
            window_start_ms: window.start_ms,
            window_end_ms: window.end_ms,
            source_profile_key: request.capture_profile_key.clone(),
            sampling_mode: plan.sampling_mode.clone(),
            phase: phase.to_string(),
            sampling_plan_json,
            origin_job_id: Some(request.job_id.clone()),
            prior_attempts: attempts,
            selected_audio_index: selected_audio,
        })
    } else {
        None
    };
    Ok((completion, retry_target))
}

fn store_abort(error: store::StoreError) -> CaptureAbort {
    if super::super::store_access::is_busy(&error) {
        CaptureAbort::ReadWaitStopped
    } else {
        CaptureAbort::StoreFailed {
            message: error.to_string(),
        }
    }
}

#[cfg(test)]
#[path = "capture_tests.rs"]
mod tests;
