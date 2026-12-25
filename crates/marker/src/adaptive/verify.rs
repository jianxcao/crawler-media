use super::types::{
    EpisodeEvidence, SamplingPolicy, TemplateContext, TemplateModel, VerificationOutcome,
    VerifiedInterval,
};
use crate::fingerprint::FingerprintEngine;
use crate::types::CommonSegment;

/// Maximum template start offset (5s) that qualifies as a head-anchored intro
/// (e.g., platform bumper + OP song starting near 0s).
const MAX_HEAD_BUMPER_TEMPLATE_START_MS: i64 = 5_000;
/// Maximum leading platform-bumper duration (45s) that a cold open may split from the OP.
const MAX_SPLIT_BUMPER_PREFIX_MS: i64 = 45_000;
/// Minimum matched OP body duration (60s) required to accept a bumper-split intro suffix.
const MIN_SPLIT_INTRO_DURATION_MS: i64 = 60_000;
/// Minimum template coverage ratio (0.60) required to accept a bumper-split intro suffix.
const MIN_SPLIT_INTRO_COVERAGE: f64 = 0.60;

struct ReferenceMatch {
    sample_id: String,
    episode: u32,
    segment: CommonSegment,
    bumper_split: bool,
}

fn is_bumper_split_reference_suffix(
    kind: super::types::SegmentKind,
    tpl_start: i64,
    tpl_end: i64,
    reference_interval: crate::boundary::Interval,
    tolerance: u64,
) -> bool {
    if kind != super::types::SegmentKind::Intro
        || tpl_start > MAX_HEAD_BUMPER_TEMPLATE_START_MS
        || tpl_end <= tpl_start
        || reference_interval.end_ms.abs_diff(tpl_end) > tolerance
        || reference_interval.start_ms <= tpl_start
    {
        return false;
    }
    let prefix = reference_interval.start_ms - tpl_start;
    let matched_len = reference_interval.end_ms - reference_interval.start_ms;
    let coverage = matched_len as f64 / (tpl_end - tpl_start) as f64;
    prefix <= MAX_SPLIT_BUMPER_PREFIX_MS
        && matched_len >= MIN_SPLIT_INTRO_DURATION_MS
        && coverage >= MIN_SPLIT_INTRO_COVERAGE
}

/// Whether one template's failure is a *completed* comparison that found no candidate at all.
///
/// Only an empty engine result counts as a confirmed no-match. Comparisons that found segments
/// but could not align, score or support them stay inconclusive: they must fall back to the
/// full window instead of clearing existing markers, and their outcome must survive the
/// aggregation below even when another template reports an empty engine result.
fn template_confirms_no_match(reason: &str) -> bool {
    reason == "zero_engine_segments"
}

pub fn verify_template_window(
    engine: &dyn FingerprintEngine,
    target: &EpisodeEvidence,
    templates: &TemplateContext,
    policy: &SamplingPolicy,
) -> VerificationOutcome {
    verify_template_window_with_chapters(engine, target, templates, policy, &[])
}

pub fn verify_template_window_with_chapters(
    engine: &dyn FingerprintEngine,
    target: &EpisodeEvidence,
    templates: &TemplateContext,
    policy: &SamplingPolicy,
    chapters: &[crate::boundary::Interval],
) -> VerificationOutcome {
    // Check if target words are empty or silent/constant
    if target.capture.words.is_empty() {
        return VerificationOutcome::NeedsFullWindow {
            reason: "empty_fingerprint".to_string(),
        };
    }
    if super::model::is_constant_or_silent(&target.capture.words) {
        return VerificationOutcome::NeedsFullWindow {
            reason: "constant_or_silent_fingerprint".to_string(),
        };
    }

    // Filter relevant models for this kind
    let matching_models: Vec<&TemplateModel> = templates
        .models
        .iter()
        .filter(|m| m.kind == target.kind && m.references.len() >= 2)
        .collect();

    if matching_models.is_empty() {
        return VerificationOutcome::NeedsFullWindow {
            reason: "no_valid_templates".to_string(),
        };
    }

    // Try matching against each template model, keeping every model's outcome so that one
    // template without candidates cannot overwrite another template's inconclusive result.
    let mut failure_reasons: Vec<String> = Vec::new();
    let mut all_templates_confirm_no_match = true;
    let mut verified_models = Vec::new();

    for model in matching_models {
        match verify_against_model(engine, target, model, templates, policy) {
            Ok(mut verified) => {
                let references: Vec<_> = model
                    .references
                    .iter()
                    .filter_map(|r| templates.references.get(&r.sample_id))
                    .collect();
                match crate::boundary::evidence::review_candidate(
                    engine,
                    target,
                    &references,
                    crate::boundary::Interval {
                        start_ms: verified.start_ms,
                        end_ms: verified.end_ms,
                    },
                    chapters,
                    policy,
                ) {
                    crate::boundary::BoundaryDecision::Verified(interval) => {
                        verified.start_ms = interval.start_ms;
                        verified.end_ms = interval.end_ms;
                        verified_models.push(verified);
                    }
                    crate::boundary::BoundaryDecision::Uncertain(reason) => {
                        all_templates_confirm_no_match = false;
                        failure_reasons.push(reason.to_string());
                    }
                }
            }
            Err(reason) => {
                if !template_confirms_no_match(&reason) {
                    all_templates_confirm_no_match = false;
                }
                failure_reasons.push(reason);
            }
        }
    }

    if !verified_models.is_empty() {
        return resolve_verified_models(verified_models, policy);
    }
    let reason = aggregate_failure_reasons(all_templates_confirm_no_match, &failure_reasons);

    let full_window_ms = (policy.full_window_duration_secs as i64) * 1000;
    let is_full_window = target.capture.window.duration_ms() >= full_window_ms
        || target
            .duration_ms
            .map(|dur| dur > 0 && target.capture.window.duration_ms() >= dur)
            .unwrap_or(false);

    let is_complete_pcm =
        crate::boundary::evidence::complete_eof_pcm(&target.capture, target.duration_ms);

    // "Successfully no match" may only be concluded when every applicable template completed
    // its comparison without candidates on a complete PCM full window.
    if all_templates_confirm_no_match && is_full_window && is_complete_pcm {
        VerificationOutcome::NoMatch { reason }
    } else {
        let reason = if is_complete_pcm {
            reason
        } else {
            format!("incomplete_pcm: {reason}")
        };
        VerificationOutcome::NeedsFullWindow { reason }
    }
}

fn resolve_verified_models(
    mut outcomes: Vec<VerifiedInterval>,
    policy: &SamplingPolicy,
) -> VerificationOutcome {
    let tolerance = policy.max_reference_boundary_delta_ms.max(0) as u64;
    for (index, interval) in outcomes.iter().enumerate() {
        if outcomes[index + 1..].iter().any(|other| {
            interval.start_ms.abs_diff(other.start_ms) > tolerance
                || interval.end_ms.abs_diff(other.end_ms) > tolerance
        }) {
            tracing::warn!(
                models = outcomes.len(),
                "有效片头片尾模型区间冲突，保持未决"
            );
            return VerificationOutcome::NeedsFullWindow {
                reason: "conflicting_verified_templates".into(),
            };
        }
    }
    outcomes.sort_by(|a, b| {
        b.supporting_episodes
            .cmp(&a.supporting_episodes)
            .then(a.score.total_cmp(&b.score))
            .then(b.coverage.total_cmp(&a.coverage))
            .then(a.start_ms.cmp(&b.start_ms))
            .then(a.end_ms.cmp(&b.end_ms))
    });
    // Called only for a nonempty list; avoid an unchecked unwrap nevertheless.
    match outcomes.into_iter().next() {
        Some(interval) => VerificationOutcome::Verified(interval),
        None => VerificationOutcome::NeedsFullWindow {
            reason: "no_verified_templates".into(),
        },
    }
}

/// Combine per-template failure reasons without discarding any template's outcome.
fn aggregate_failure_reasons(all_confirm_no_match: bool, reasons: &[String]) -> String {
    let Some(first) = reasons.first() else {
        return "no_template_matched".to_string();
    };

    if all_confirm_no_match {
        // Every template confirmed no match, so every reason is the same empty-engine result.
        return first.clone();
    }

    let mut unique: Vec<&str> = Vec::new();
    for reason in reasons {
        if !unique.contains(&reason.as_str()) {
            unique.push(reason.as_str());
        }
    }
    format!("template_results_disagree: {}", unique.join("; "))
}

fn verify_against_model(
    engine: &dyn FingerprintEngine,
    target: &EpisodeEvidence,
    model: &TemplateModel,
    templates: &TemplateContext,
    policy: &SamplingPolicy,
) -> Result<VerifiedInterval, String> {
    // We need matches against at least two independent reference episodes
    let (raw_segments_found, unusable_reference, ref_matches) =
        collect_reference_matches(engine, target, model, templates, policy);

    if raw_segments_found == 0 {
        return Err(if unusable_reference {
            "unusable_reference_fingerprint"
        } else {
            "zero_engine_segments"
        }
        .to_string());
    }

    let min_required_matches = 2;

    let independent_matched_episodes = count_unique_episodes(&ref_matches);
    if independent_matched_episodes < min_required_matches {
        return Err("insufficient_reference_matches".to_string());
    }

    // Find candidate target intervals for all matched references
    let candidates = build_candidates(target, ref_matches);

    // Build all maximal consensus clusters. Rather than greedy sequential inclusion which
    // depends on candidate ordering, examine all compatible cliques. For small candidate
    // counts we can enumerate the power set to guarantee finding the optimal consensus subset.
    let mut clusters = build_clusters(&candidates, policy);

    if clusters.is_empty() {
        return Err("insufficient_consensus_reference_matches".to_string());
    }

    sort_clusters_by_consensus(&mut clusters);

    let best_cluster = &clusters[0];
    let best_unique_episodes = count_cluster_episodes(best_cluster);
    if best_unique_episodes < min_required_matches {
        return Err("insufficient_consensus_reference_matches".to_string());
    }

    ensure_cluster_consensus_is_unambiguous(&clusters, best_cluster, policy)?;

    let target_start = best_cluster
        .iter()
        .map(|c| c.target_start)
        .min()
        .ok_or_else(|| "empty_consensus_cluster".to_string())?;
    let target_end = best_cluster
        .iter()
        .map(|c| c.target_end)
        .max()
        .ok_or_else(|| "empty_consensus_cluster".to_string())?;
    let matched_duration = target_end - target_start;

    // Check coverage against model expected duration
    let coverage = matched_duration as f64 / model.expected_duration_ms as f64;
    let bumper_split = best_cluster.iter().any(|c| c.bumper_split);

    validate_interval_evidence(
        target,
        model,
        policy,
        target_start,
        target_end,
        coverage,
        bumper_split,
    )?;

    Ok(VerifiedInterval {
        start_ms: target_start,
        end_ms: target_end,
        supporting_episodes: best_unique_episodes,
        score: average_score(best_cluster),
        coverage,
    })
}

fn count_unique_episodes(ref_matches: &[ReferenceMatch]) -> usize {
    ref_matches
        .iter()
        .map(|m| m.episode)
        .collect::<std::collections::HashSet<_>>()
        .len()
}

fn count_cluster_episodes(cluster: &[&MatchedCandidate]) -> usize {
    cluster
        .iter()
        .map(|c| c.episode)
        .collect::<std::collections::HashSet<_>>()
        .len()
}

fn is_usable_reference(target: &EpisodeEvidence, ref_ev: &EpisodeEvidence) -> bool {
    ref_ev.kind == target.kind
        && ref_ev.episode != target.episode
        && crate::boundary::evidence::candidate_pcm_coverage(&ref_ev.capture).is_some()
        && !super::model::is_constant_or_silent(&ref_ev.capture.words)
}

/// Compare the target against every reference of one model and keep only the segments whose
/// coordinates in the reference episode align with this model's template interval.
fn collect_reference_matches(
    engine: &dyn FingerprintEngine,
    target: &EpisodeEvidence,
    model: &TemplateModel,
    templates: &TemplateContext,
    policy: &SamplingPolicy,
) -> (usize, bool, Vec<ReferenceMatch>) {
    let mut ref_matches: Vec<ReferenceMatch> = Vec::new();
    let mut raw_segments_found = 0;
    let mut unusable_reference = false;
    let mut completed_episodes = std::collections::HashSet::new();

    for r in &model.references {
        if r.episode == target.episode {
            continue; // Skip comparing against same episode
        }
        let Some(ref_ev) = templates.references.get(&r.sample_id) else {
            unusable_reference = true;
            continue;
        };
        if !is_usable_reference(target, ref_ev) {
            unusable_reference = true;
            tracing::debug!(sample_id = r.sample_id, "拒绝静音或常量参考指纹");
            continue;
        }

        let comparison = engine.compare_evidence(
            target,
            ref_ev,
            (policy.min_match_duration_ms as f32) / 1000.0,
            (policy.max_match_duration_ms as f32) / 1000.0,
        );

        let segs = match comparison {
            crate::PairFingerprintDecision::Candidates(segments) if !segments.is_empty() => {
                segments
            }
            crate::PairFingerprintDecision::NoMatch => Vec::new(),
            _ => {
                unusable_reference = true;
                continue;
            }
        };
        // Bounded reference context may support a candidate, but cannot establish
        // definitive absence in a whole window with missing PCM.
        if segs.is_empty()
            && !crate::boundary::evidence::complete_eof_pcm(&ref_ev.capture, ref_ev.duration_ms)
        {
            unusable_reference = true;
            continue;
        }
        raw_segments_found += segs.len();
        completed_episodes.insert(ref_ev.episode);

        let (tpl_start, tpl_end) = r.match_interval_ms;
        for s in segs {
            if !crate::candidate_quality::acceptable_segment(
                &s,
                policy.min_match_duration_ms as f32 / 1000.0,
                policy.max_match_duration_ms as f32 / 1000.0,
                policy.max_score,
            ) {
                tracing::debug!(
                    sample_id = r.sample_id,
                    score = s.score,
                    "验证拒绝低质量或无效区间候选"
                );
                continue;
            }

            // Verify coordinates in the reference episode match the template interval
            let Ok(reference_interval) = crate::boundary::normalize_capture_interval(
                &ref_ev.capture,
                crate::boundary::Interval {
                    start_ms: (s.start2_sec * 1000.0).round() as i64,
                    end_ms: (s.end2_sec * 1000.0).round() as i64,
                },
            ) else {
                continue;
            };

            let start_delta = reference_interval.start_ms.abs_diff(tpl_start);
            let end_delta = reference_interval.end_ms.abs_diff(tpl_end);

            // Match must align with the template's reference interval within boundary tolerance,
            // or align cleanly with the OP suffix of a head-anchored bumper+OP intro template.
            let Ok(tolerance) = u64::try_from(policy.max_reference_boundary_delta_ms) else {
                continue;
            };
            let exact_alignment = start_delta <= tolerance && end_delta <= tolerance;
            let bumper_split = !exact_alignment
                && is_bumper_split_reference_suffix(
                    target.kind,
                    tpl_start,
                    tpl_end,
                    reference_interval,
                    tolerance,
                );
            if !exact_alignment && !bumper_split {
                continue;
            }

            ref_matches.push(ReferenceMatch {
                sample_id: r.sample_id.clone(),
                episode: r.episode,
                segment: s,
                bumper_split,
            });
        }
    }

    (
        raw_segments_found,
        unusable_reference || completed_episodes.len() < 2,
        ref_matches,
    )
}

struct MatchedCandidate {
    sample_id: String,
    episode: u32,
    target_start: i64,
    target_end: i64,
    score: f64,
    bumper_split: bool,
}

fn build_candidates(
    target: &EpisodeEvidence,
    ref_matches: Vec<ReferenceMatch>,
) -> Vec<MatchedCandidate> {
    // Repeated file versions cannot affect cluster enumeration or its size cutoff.
    let mut seen = std::collections::BTreeSet::new();
    ref_matches
        .into_iter()
        .filter_map(|m| {
            let interval = crate::boundary::normalize_capture_interval(
                &target.capture,
                crate::boundary::Interval {
                    start_ms: (m.segment.start1_sec * 1000.0).round() as i64,
                    end_ms: (m.segment.end1_sec * 1000.0).round() as i64,
                },
            )
            .ok()?;
            let (s_start, s_end) = (interval.start_ms, interval.end_ms);
            seen.insert((m.episode, s_start, s_end, m.segment.score.to_bits()))
                .then_some(MatchedCandidate {
                    sample_id: m.sample_id,
                    episode: m.episode,
                    target_start: s_start,
                    target_end: s_end,
                    score: m.segment.score,
                    bumper_split: m.bumper_split,
                })
        })
        .collect()
}

fn build_clusters<'a>(
    candidates: &'a [MatchedCandidate],
    policy: &SamplingPolicy,
) -> Vec<Vec<&'a MatchedCandidate>> {
    let mut clusters: Vec<Vec<&MatchedCandidate>> = Vec::new();
    let n = candidates.len();

    if n <= 12 {
        for mask in 1..(1usize << n) {
            let subset: Vec<&MatchedCandidate> = (0..n)
                .filter(|k| (mask & (1 << k)) != 0)
                .map(|k| &candidates[k])
                .collect();
            let (Some(min_start), Some(max_start), Some(min_end), Some(max_end)) = (
                subset.iter().map(|c| c.target_start).min(),
                subset.iter().map(|c| c.target_start).max(),
                subset.iter().map(|c| c.target_end).min(),
                subset.iter().map(|c| c.target_end).max(),
            ) else {
                continue;
            };
            if max_start - min_start <= policy.max_reference_boundary_delta_ms
                && max_end - min_end <= policy.max_reference_boundary_delta_ms
            {
                let mut sorted_sub = subset;
                sorted_sub.sort_by(|a, b| a.sample_id.cmp(&b.sample_id));
                clusters.push(sorted_sub);
            }
        }
    } else {
        for i in 0..candidates.len() {
            let mut cluster = vec![&candidates[i]];
            for (j, candidate) in candidates.iter().enumerate() {
                if i == j {
                    continue;
                }
                let matches_all = cluster.iter().all(|c| {
                    (c.target_start - candidate.target_start).abs()
                        <= policy.max_reference_boundary_delta_ms
                        && (c.target_end - candidate.target_end).abs()
                            <= policy.max_reference_boundary_delta_ms
                });
                if matches_all {
                    cluster.push(candidate);
                }
            }
            cluster.sort_by(|a, b| a.sample_id.cmp(&b.sample_id));
            clusters.push(cluster);
        }
    }

    clusters
}

/// Sort clusters: first by unique supporting episodes count (descending), then by average score (ascending).
fn sort_clusters_by_consensus(clusters: &mut [Vec<&MatchedCandidate>]) {
    clusters.sort_by(|c1, c2| {
        let ep1 = count_cluster_episodes(c1);
        let ep2 = count_cluster_episodes(c2);
        let len_cmp = ep2.cmp(&ep1);
        if len_cmp != std::cmp::Ordering::Equal {
            return len_cmp;
        }
        average_score(c1)
            .partial_cmp(&average_score(c2))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
}

/// Reject an ambiguous tie between equally sized, equally scored clusters that disagree on
/// the matched interval.
fn ensure_cluster_consensus_is_unambiguous(
    clusters: &[Vec<&MatchedCandidate>],
    best_cluster: &[&MatchedCandidate],
    policy: &SamplingPolicy,
) -> Result<(), String> {
    let best_avg = average_score(best_cluster);
    let best_episodes = count_cluster_episodes(best_cluster);
    for other in &clusters[1..] {
        if count_cluster_episodes(other) != best_episodes {
            break;
        }
        if (best_avg - average_score(other)).abs() > 1e-6 {
            continue;
        }
        let (Some(start1), Some(end1), Some(start2), Some(end2)) = (
            best_cluster.iter().map(|c| c.target_start).min(),
            best_cluster.iter().map(|c| c.target_end).max(),
            other.iter().map(|c| c.target_start).min(),
            other.iter().map(|c| c.target_end).max(),
        ) else {
            continue;
        };
        if (start1 - start2).abs() > policy.max_reference_boundary_delta_ms
            || (end1 - end2).abs() > policy.max_reference_boundary_delta_ms
        {
            return Err("ambiguous_consensus_clusters_tie".to_string());
        }
    }
    Ok(())
}

fn average_score(cluster: &[&MatchedCandidate]) -> f64 {
    let mut scores = std::collections::BTreeMap::<u32, f64>::new();
    for candidate in cluster {
        scores
            .entry(candidate.episode)
            .and_modify(|score| *score = score.min(candidate.score))
            .or_insert(candidate.score);
    }
    scores.values().sum::<f64>() / scores.len() as f64
}

/// Check coverage, template edge anchors and guard evidence around the matched interval.
///
/// Guard evidence uses the actual decoded PCM boundaries instead of the requested window end
/// to prevent truncated audio attacks. If PCM coverage is unknown (None), guard evidence
/// cannot be reliably verified.
fn validate_interval_evidence(
    target: &EpisodeEvidence,
    model: &TemplateModel,
    policy: &SamplingPolicy,
    target_start: i64,
    target_end: i64,
    coverage: f64,
    bumper_split: bool,
) -> Result<(), String> {
    let matched_duration = target_end - target_start;
    let min_coverage = if bumper_split
        && target.kind == super::types::SegmentKind::Intro
        && matched_duration >= MIN_SPLIT_INTRO_DURATION_MS
    {
        MIN_SPLIT_INTRO_COVERAGE.min(policy.min_reference_coverage)
    } else {
        policy.min_reference_coverage
    };
    if coverage < min_coverage {
        return Err(format!(
            "coverage_below_threshold: {coverage:.2} < {min_coverage:.2}"
        ));
    }

    // Check template edge anchors
    let anchor_ms = policy
        .template_edge_anchor_ms
        .min(model.expected_duration_ms / 2);
    if matched_duration < anchor_ms * 2 {
        return Err("matched_duration_shorter_than_edge_anchors".to_string());
    }

    if !crate::boundary::evidence::complete_guards(
        &target.capture,
        crate::boundary::Interval {
            start_ms: target_start,
            end_ms: target_end,
        },
        target.kind,
        target.duration_ms,
        &policy.boundary,
    ) {
        return Err("window_edge_boundary_context_incomplete".to_string());
    }

    Ok(())
}
