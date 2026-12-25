use super::super::super::intro_search::{self, KindSearch};
use super::*;
use marker::{SegmentKind, matcher::EpisodeFingerprintDecision};

pub(super) fn reduce(
    decisions: Vec<EpisodeFingerprintDecision>,
    target_evidence: &[&marker::EpisodeEvidence],
    policy: &marker::SamplingPolicy,
) -> Vec<EpisodeFingerprintDecision> {
    let mut groups = std::collections::BTreeMap::<_, Vec<_>>::new();
    for decision in decisions {
        groups
            .entry((
                decision.ledger_id.clone(),
                intro_search::name(decision.kind),
            ))
            .or_default()
            .push(decision);
    }
    groups
        .into_values()
        .filter_map(|mut group| {
            group.sort_by(|a, b| {
                a.window
                    .start_ms
                    .cmp(&b.window.start_ms)
                    .then(a.sample_id.cmp(&b.sample_id))
            });
            let verified = group
                .iter()
                .filter_map(|d| match &d.decision {
                    FingerprintDecision::Verified(i) => Some((d, i)),
                    _ => None,
                })
                .collect::<Vec<_>>();
            if let Some((winner, _)) = verified.first() {
                let mut result = (*winner).clone();
                let tolerance = policy.max_reference_boundary_delta_ms.max(0) as u64;
                if verified.iter().enumerate().any(|(index, (_, interval))| {
                    verified[index + 1..].iter().any(|(_, other)| {
                        interval.start_ms.abs_diff(other.start_ms) > tolerance
                            || interval.end_ms.abs_diff(other.end_ms) > tolerance
                    })
                }) {
                    result.decision =
                        FingerprintDecision::Uncertain("conflicting_verified_windows".into());
                }
                return Some(result);
            }
            let mut result = group.last()?.clone();
            if result.kind == SegmentKind::Intro {
                let reasons = group
                    .iter()
                    .filter_map(|d| match &d.decision {
                        FingerprintDecision::Uncertain(r) => Some(r.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                result.decision = FingerprintDecision::Uncertain(format!(
                    "sampling_limit: independent Intro window is not whole search absence; {}",
                    reasons.join("; ")
                ));
            } else if let Some(selected) = group
                .iter()
                .find(|d| {
                    matches!(&d.decision, FingerprintDecision::Uncertain(reason)
                    if reason.contains("conflicting") || reason.contains("ambiguous"))
                })
                .or_else(|| {
                    group
                        .iter()
                        .find(|d| full_tail_no_match(d, target_evidence, policy))
                })
                .or_else(|| {
                    group
                        .iter()
                        .find(|d| matches!(d.decision, FingerprintDecision::Uncertain(_)))
                })
            {
                result = selected.clone();
            }
            Some(result)
        })
        .collect()
}

pub(super) fn request_next(
    manager: &ProbeManager,
    claim: &store::ProbeAnalysisClaim,
    decisions: &mut [EpisodeFingerprintDecision],
    target_evidence: &[&marker::EpisodeEvidence],
    inputs: &Inputs,
    policy: &marker::SamplingPolicy,
    stable_intro: bool,
) -> Result<bool, store::StoreError> {
    let mut requested = false;
    let claim_unit_exempt = claim.participants.iter().any(|p| {
        let job_id = &p.dispatch().job_id;
        let lid = &p.dispatch().ledger_id;
        manager.is_unit_paused_exempt(job_id, lid)
            || manager.was_unit_promoted(job_id, lid)
            || manager.job_has_unit_exemption_or_promotion(job_id)
    });
    // Validate every participant before any pending transition can launch IO.
    let plans = claim
        .participants
        .iter()
        .map(|participant| load_plan(manager, participant))
        .collect::<Result<Vec<_>, _>>()?;
    for (participant, loaded) in claim.participants.iter().zip(plans) {
        let Some((unit, mut plan)) = loaded else {
            continue;
        };
        let id = &participant.dispatch().ledger_id;
        let mut changed = false;
        let mut plan_updated = false;
        for decision in decisions.iter_mut().filter(|d| {
            &d.ledger_id == id && !matches!(d.decision, FingerprintDecision::Verified(_))
        }) {
            if full_tail_no_match(decision, target_evidence, policy) {
                continue;
            }
            let Some(search) = plan.searches.iter_mut().find(|s| s.kind == decision.kind) else {
                continue;
            };
            if search.pending.is_some() {
                continue;
            }
            if let Some(reason) = &search.terminal_reason {
                decision.decision = FingerprintDecision::Uncertain(reason.clone());
                continue;
            }
            let Some(evidence) = target_evidence
                .iter()
                .find(|e| e.sample_id == decision.sample_id)
            else {
                continue;
            };
            let was_deferred = search.deferred_for_siblings;
            let next = match next_window(
                manager,
                claim,
                search,
                decision,
                evidence,
                inputs,
                policy,
                stable_intro,
            ) {
                NextCapture::Stop => {
                    if was_deferred {
                        search.deferred_for_siblings = false;
                        plan_updated = true;
                    }
                    continue;
                }
                NextCapture::DeferredForSiblings => {
                    if !was_deferred {
                        search.deferred_for_siblings = true;
                        plan_updated = true;
                    }
                    continue;
                }
                NextCapture::Window(window) => Some(window),
                NextCapture::Exhausted => None,
            };
            search.deferred_for_siblings = false;
            if let Some(window) = next {
                search.pending = Some(window);
                search.pending_phase = Some("fallback_full_window".into());
                changed = true;
            } else {
                let reason = "sampling_limit: finite independent windows exhausted; seam context is not joined".to_string();
                search.terminal_reason = Some(reason.clone());
                decision.decision = FingerprintDecision::Uncertain(reason);
                plan_updated = true;
            }
        }
        if changed {
            request_participant_followup(manager, claim, participant, &plan, claim_unit_exempt)?;
            requested = true;
        } else if plan_updated
            && !manager.store.put_probe_sampling_plan(
                &unit.job_id,
                id,
                &serde_json::to_string(&plan)?,
            )?
        {
            return Err(store::StoreError::Protected(
                "terminal capture plan changed".into(),
            ));
        }
    }
    Ok(requested)
}

fn request_participant_followup(
    manager: &ProbeManager,
    claim: &store::ProbeAnalysisClaim,
    participant: &store::ProbeAnalysisParticipant,
    plan: &super::capture::CapturePlan,
    claim_unit_exempt: bool,
) -> Result<(), store::StoreError> {
    let id = &participant.dispatch().ledger_id;
    if !manager.store.request_probe_analysis_capture(
        claim,
        participant.dispatch(),
        &serde_json::to_string(plan)?,
    )? {
        return Err(store::StoreError::Protected(
            "pending capture claim changed".into(),
        ));
    }
    let job_id = &participant.dispatch().job_id;
    if manager.fingerprint_dispatch_paused()
        && !manager.is_job_paused_exempt(job_id)
        && (claim_unit_exempt || manager.job_has_unit_exemption_or_promotion(job_id))
    {
        manager.mark_unit_paused_exempt(
            job_id.clone(),
            id.clone(),
            crate::probe_manager::PauseQueueKind::Fingerprint,
        );
        manager.mark_unit_promoted(
            job_id.clone(),
            id.clone(),
            crate::probe_manager::PauseQueueKind::Fingerprint,
        );
        if !manager.should_defer_remote_dispatch(&participant.context().target.file.path) {
            manager.dispatch_promoted_unit(job_id, id, store::ProbeDispatchStage::Fingerprint);
        }
        manager.wake.notify_waiters();
    }
    Ok(())
}
fn load_plan(
    manager: &ProbeManager,
    participant: &store::ProbeAnalysisParticipant,
) -> Result<
    Option<(
        store::ProbeJobUnit,
        super::super::super::capture::CapturePlan,
    )>,
    store::StoreError,
> {
    let id = &participant.dispatch().ledger_id;
    let Some(unit) = manager.store.active_probe_unit_for_ledger(id)? else {
        return Ok(None);
    };
    if unit.job_id != participant.dispatch().job_id {
        return Err(store::StoreError::Protected(
            "capture plan ownership changed".into(),
        ));
    }
    let work = super::super::super::ProbeUnit {
        row: participant.context().target.clone(),
        kind: participant.context().target.file.kind,
        force_fingerprint: unit.force_fingerprint,
        reuse_fingerprint_cache: unit.reuse_fingerprint_cache,
        overwrite_markers: unit.overwrite_markers,
        reuse_media_info_cache: unit.reuse_media_info_cache,
        marker_refresh_id: None,
        job_id: Some(unit.job_id.clone()),
    };
    let Some(plan) = super::super::super::capture::CapturePlan::consume(
        manager,
        &work,
        unit.sampling_plan_json.as_deref().unwrap_or(""),
        super::super::super::metadata_duration(manager, &work.row)?,
    )?
    else {
        return Err(store::StoreError::Protected(
            "invalid capture plan participant finished; claim must be renewed".into(),
        ));
    };
    Ok(Some((unit, plan)))
}

enum NextCapture {
    Stop,
    DeferredForSiblings,
    Window(marker::SampleWindow),
    Exhausted,
}
fn next_window(
    manager: &ProbeManager,
    claim: &store::ProbeAnalysisClaim,
    search: &KindSearch,
    decision: &EpisodeFingerprintDecision,
    evidence: &marker::EpisodeEvidence,
    inputs: &Inputs,
    policy: &marker::SamplingPolicy,
    stable_intro: bool,
) -> NextCapture {
    if !intro_search::eligible(evidence) {
        return NextCapture::Stop;
    }
    if let FingerprintDecision::Uncertain(reason) = &decision.decision
        && (reason.contains("conflicting")
            || reason.contains("ambiguous")
            || reason.contains("unusable_reference"))
    {
        return NextCapture::Stop;
    }
    let next = if decision.kind == SegmentKind::Intro {
        let independent = inputs
            .evidence
            .iter()
            .filter(|e| {
                e.kind == SegmentKind::Intro
                    && intro_search::eligible(e)
                    && super::model_groups::geometry(e) == super::model_groups::geometry(evidence)
            })
            .map(|e| e.episode)
            .collect::<HashSet<_>>()
            .len();
        if independent < policy.seed_count && !stable_intro {
            return NextCapture::Stop;
        }
        if !stable_intro
            && !manager.fingerprint_dispatch_paused()
            && independent < policy.max_seed_count
            && let Some(first) = claim.participants.first()
            && manager
                .store
                .has_pending_initial_season_captures(
                    first.context().media_id,
                    first.context().season,
                )
                .unwrap_or(false)
        {
            return NextCapture::DeferredForSiblings;
        }
        search.next(evidence.duration_ms, policy.max_windows_per_kind)
    } else {
        outro_fallback(manager, claim, search, evidence, inputs, policy)
    };
    match next {
        Some(window) => NextCapture::Window(window),
        None => NextCapture::Exhausted,
    }
}

fn outro_fallback(
    manager: &ProbeManager,
    claim: &store::ProbeAnalysisClaim,
    search: &KindSearch,
    evidence: &marker::EpisodeEvidence,
    inputs: &Inputs,
    policy: &marker::SamplingPolicy,
) -> Option<marker::SampleWindow> {
    let duration = evidence.duration_ms?;
    let limit = policy.max_windows_per_kind.min(2);
    if search.distinct_window_count() >= limit {
        return None;
    }
    let descriptor = marker::EpisodeDescriptor {
        ledger_id: evidence.ledger_id.clone(),
        episode: evidence.episode,
        source_version: evidence.source_version.clone(),
        duration_ms: duration,
    };
    let decision = marker::adaptive::plan_episode_window(
        &descriptor,
        SegmentKind::Outro,
        &marker::TemplateContext::default(),
        policy,
        &Default::default(),
    );
    let window = match decision {
        marker::WindowDecision::Full { window, .. }
        | marker::WindowDecision::Verify { window, .. } => window,
    };
    if !search.windows.contains(&window) && !search.consumed_windows.contains(&window) {
        return Some(window);
    }
    let extended = marker::SampleWindow::new((duration - 300_000).max(0), duration);
    if extended.start_ms < window.start_ms
        && !search.windows.contains(&extended)
        && !search.consumed_windows.contains(&extended)
    {
        let (clipped, measurement) = crate::fingerprint_job::measurement::EvidenceMeasurement::new(
            manager.fingerprint_engine.clone(),
            policy,
        )
        .measure(|engine| has_left_clipped_outro_candidate(engine, evidence, inputs, policy));
        record_measurement(manager, claim, &measurement);
        if clipped {
            return Some(extended);
        }
    }
    None
}

fn has_left_clipped_outro_candidate(
    engine: &dyn marker::FingerprintEngine,
    evidence: &marker::EpisodeEvidence,
    inputs: &Inputs,
    policy: &marker::SamplingPolicy,
) -> bool {
    let eligible_peers = inputs
        .evidence
        .iter()
        .filter(|e| e.kind == SegmentKind::Outro && intro_search::eligible(e))
        .collect::<Vec<_>>();
    let independent = eligible_peers
        .iter()
        .map(|e| e.episode)
        .collect::<HashSet<_>>()
        .len();
    if independent < policy.seed_count {
        return false;
    }
    let min_secs = policy.min_match_duration_ms as f32 / 1000.0;
    let max_secs = policy.max_match_duration_ms as f32 / 1000.0;
    eligible_peers.into_iter().any(|peer| {
        if peer.episode == evidence.episode {
            return false;
        }
        let marker::PairFingerprintDecision::Candidates(segments) =
            engine.compare_evidence(evidence, peer, min_secs, max_secs)
        else {
            return false;
        };
        segments.iter().any(|seg| {
            let rel_start_ms = (seg.start1_sec * 1000.0).round() as i64;
            let rel_end_ms = (seg.end1_sec * 1000.0).round() as i64;
            marker::boundary::normalize_capture_interval(
                &evidence.capture,
                marker::boundary::Interval {
                    start_ms: rel_start_ms,
                    end_ms: rel_end_ms,
                },
            )
            .is_ok_and(|interval| {
                interval.start_ms - evidence.capture.window.start_ms < policy.boundary.min_guard_ms
            })
        })
    })
}

// Only native strict absence in the actual default tail may replace a narrow
// inconclusive result. The output merger still validates the old marker's coverage.
fn full_tail_no_match(
    decision: &EpisodeFingerprintDecision,
    target_evidence: &[&marker::EpisodeEvidence],
    policy: &marker::SamplingPolicy,
) -> bool {
    if decision.kind != SegmentKind::Outro
        || !matches!(decision.decision, FingerprintDecision::NoMatch)
    {
        return false;
    }
    target_evidence.iter().any(|evidence| {
        evidence.sample_id == decision.sample_id
            && evidence.ledger_id == decision.ledger_id
            && evidence.kind == SegmentKind::Outro
            && evidence.duration_ms.is_some_and(|duration| {
                let descriptor = marker::EpisodeDescriptor {
                    ledger_id: evidence.ledger_id.clone(),
                    episode: evidence.episode,
                    source_version: evidence.source_version.clone(),
                    duration_ms: duration,
                };
                duration > 0
                    && decision.window == evidence.capture.window
                    && decision.window
                        == marker::adaptive::planner::default_full_window(
                            &descriptor,
                            SegmentKind::Outro,
                            policy,
                        )
                    && intro_search::complete_or_clean_eof_pcm(&evidence.capture, Some(duration))
            })
    })
}
