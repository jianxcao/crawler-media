//! Full-window dual-side fingerprint capture orchestration helpers.

use std::path::Path;
use std::time::Instant;

use super::super::stages::{CaptureDisposition as D, FingerprintRunOutcome};
use super::super::{ProbeManager, ProbeUnit};
use super::{
    full_single, map_stage_store_error, precheck_capture_stages, publish_captured_fingerprints,
};

pub(super) struct FullWindowContext {
    pub(super) capture_source: Option<marker::CaptureSourceFacts>,
    pub(super) outro_expected: bool,
    pub(super) stage_key: String,
    pub(super) job_id: String,
    pub(super) hits: super::super::full_window::FullWindowHits,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_full_window_context(
    mgr: &ProbeManager,
    unit: &ProbeUnit,
    ledger_id: &str,
    duration_secs: u32,
    media_duration_ms: Option<i64>,
    source_version: &str,
    allow_cache_reuse: bool,
) -> Result<FullWindowContext, FingerprintRunOutcome> {
    let cached = match mgr.store.get_fingerprint_cache(ledger_id) {
        Ok(cache) => cache,
        Err(error) if super::super::store_access::is_busy(&error) => {
            return Err(FingerprintRunOutcome::Retry);
        }
        Err(error) => {
            tracing::error!(%error, ledger_id, "【声纹】读取指纹缓存失败，回退到重新采集");
            None
        }
    };
    let capture_source = mgr.capture_source_for_unit(unit);
    let outro_expected = crate::fingerprint_job::outro_expected(media_duration_ms, duration_secs);
    let stage_key = crate::fingerprint_job::fingerprint_cache_key_with_profile(
        source_version,
        duration_secs,
        media_duration_ms,
        &crate::fingerprint_job::profile_for_source(capture_source.as_ref()),
    );
    let job_id = unit.job_id.clone().unwrap_or_else(|| "direct".to_string());
    let hits = match super::super::full_window::resolve_for_capture(
        &mgr.store,
        ledger_id,
        source_version,
        duration_secs,
        media_duration_ms,
        capture_source.as_ref(),
        cached.as_ref(),
        allow_cache_reuse,
        unit.job_id.as_deref(),
    ) {
        Ok(hits) => hits,
        Err(error) if super::super::store_access::is_busy(&error) => {
            return Err(FingerprintRunOutcome::Retry);
        }
        Err(error) => {
            tracing::error!(%error, ledger_id, "【声纹】读取全窗精确样本失败，回退到重新采集");
            super::super::full_window::FullWindowHits::default()
        }
    };
    Ok(FullWindowContext {
        capture_source,
        outro_expected,
        stage_key,
        job_id,
        hits,
    })
}

pub(super) fn finish_all_cached_full_window(
    mgr: &ProbeManager,
    unit: &ProbeUnit,
    ledger_id: &str,
    ctx: &FullWindowContext,
    intro_hit: bool,
    outro_hit: bool,
) -> FingerprintRunOutcome {
    mgr.timings
        .record_fingerprint(unit.job_id.as_deref(), intro_hit, outro_hit, 0, 0);
    let now = mgr.clock.lock().now_ms();
    let outro_disp = if ctx.outro_expected {
        D::Reused
    } else {
        D::Skipped
    };
    if let Err(error) = super::super::stages::record_fingerprint_stages(
        mgr,
        ledger_id,
        &ctx.job_id,
        &ctx.stage_key,
        D::Reused,
        outro_disp,
        None,
        None,
        now,
    ) {
        return map_stage_store_error(ledger_id, error, false);
    }
    FingerprintRunOutcome::Complete
}

fn maybe_finish_silent_full_window(
    mgr: &ProbeManager,
    unit: &ProbeUnit,
    ledger_id: &str,
    ctx: &FullWindowContext,
    missing_stages: &[store::ProbeStage],
) -> Option<FingerprintRunOutcome> {
    if ctx.capture_source.is_some() {
        return None;
    }
    let selected = mgr.selected_audio_for_unit(unit);
    match super::super::policy::audio_availability_for_file(&mgr.store, &unit.row.file, selected) {
        Ok(super::super::policy::AudioAvailability::ConfirmedSilent) => {
            let now = mgr.clock.lock().now_ms();
            if let Err(error) = super::super::stages::mark_stages_not_applicable(
                mgr,
                ledger_id,
                &ctx.job_id,
                &ctx.stage_key,
                missing_stages,
                "no_audio_track",
                "confirmed video with no audio tracks",
                now,
            ) {
                return Some(map_stage_store_error(ledger_id, error, false));
            }
            Some(FingerprintRunOutcome::NotApplicable {
                reason: "no_audio_track".into(),
            })
        }
        Err(error) => Some(map_stage_store_error(ledger_id, error, false)),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn dispatch_full_window_capture(
    mgr: &ProbeManager,
    unit: &ProbeUnit,
    fp_path: &Path,
    duration_secs: u32,
    media_duration_ms: Option<i64>,
    source_version: String,
    require_complete_markers: bool,
    control: &marker::WorkControl,
    started: Instant,
    ledger_id: &str,
    ctx: FullWindowContext,
    intro_hit: bool,
    outro_hit: bool,
    missing_stages: &[store::ProbeStage],
) -> FingerprintRunOutcome {
    if let Some(outcome) =
        maybe_finish_silent_full_window(mgr, unit, ledger_id, &ctx, missing_stages)
    {
        return outcome;
    }
    let runnable = match precheck_capture_stages(
        mgr,
        &ctx.job_id,
        ledger_id,
        &ctx.stage_key,
        missing_stages,
    ) {
        Ok(runnable) => runnable,
        Err(outcome) => return outcome,
    };
    let run_intro = !intro_hit && runnable.contains(&store::ProbeStage::Intro);
    let run_outro =
        ctx.outro_expected && !outro_hit && runnable.contains(&store::ProbeStage::Outro);
    if !run_intro && !run_outro {
        return FingerprintRunOutcome::Cancelled {
            reason: "capture_stage_exhausted: retry budget exhausted".into(),
        };
    }
    if run_outro && !run_intro {
        let reuse_intro = ctx.hits.intro.as_ref().map(|hit| hit.capture().clone());
        let exhausted_intro_failure = if reuse_intro.is_none() {
            full_single::persisted_exhausted_intro_failure(&mgr.store, ledger_id, &ctx.stage_key)
        } else {
            None
        };
        let outcome = full_single::capture_outro_only_and_store(
            mgr,
            unit,
            fp_path,
            duration_secs,
            media_duration_ms,
            source_version,
            None,
            false,
            ctx.capture_source,
            require_complete_markers,
            reuse_intro,
            control,
            &ctx.job_id,
            ledger_id,
        )
        .await;
        return match exhausted_intro_failure {
            Some(intro_outcome) => full_single::merge_after_intro_failure(intro_outcome, outcome),
            None => outcome,
        };
    }
    if run_intro && !run_outro && ctx.outro_expected {
        let reuse_outro = ctx.hits.outro.as_ref().map(|hit| hit.capture().clone());
        return full_single::capture_intro_only_and_store(
            mgr,
            unit,
            fp_path,
            duration_secs,
            media_duration_ms,
            source_version,
            None,
            false,
            ctx.capture_source,
            reuse_outro,
            outro_hit,
            control,
            started,
            &ctx.job_id,
            ledger_id,
            &ctx.stage_key,
        )
        .await;
    }
    capture_dual_and_store(
        mgr,
        unit,
        fp_path,
        duration_secs,
        media_duration_ms,
        source_version,
        require_complete_markers,
        control,
        started,
        ledger_id,
        ctx,
        outro_hit,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn capture_dual_and_store(
    mgr: &ProbeManager,
    unit: &ProbeUnit,
    fp_path: &Path,
    duration_secs: u32,
    media_duration_ms: Option<i64>,
    source_version: String,
    require_complete_markers: bool,
    control: &marker::WorkControl,
    started: Instant,
    ledger_id: &str,
    ctx: FullWindowContext,
    outro_hit: bool,
) -> FingerprintRunOutcome {
    let source_for_target = ctx.capture_source.clone();
    let outcome = match crate::fingerprint_job::capture_or_reuse_fingerprints_from_source(
        fp_path,
        &source_version,
        duration_secs,
        media_duration_ms,
        None,
        false,
        std::sync::Arc::new(
            crate::fingerprint_job::capture_measurement::CaptureMeasurement {
                engine: mgr.capture_engine.clone(),
                timings: mgr.timings.clone(),
                job_id: unit.job_id.clone(),
            },
        ),
        control,
        ctx.capture_source,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            let intro_key = store::ProbeStageKey {
                ledger_id: ledger_id.to_string(),
                context_key: ctx.stage_key,
                stage: store::ProbeStage::Intro,
            };
            return full_single::handle_dual_intro_failure(
                mgr,
                unit,
                fp_path,
                &intro_key,
                &ctx.job_id,
                duration_secs,
                media_duration_ms,
                source_version,
                source_for_target,
                require_complete_markers,
                ctx.outro_expected && !outro_hit,
                control,
                error,
                started,
            )
            .await;
        }
    };
    finalize_dual_capture(
        mgr,
        unit,
        fp_path,
        duration_secs,
        media_duration_ms,
        &source_version,
        require_complete_markers,
        started,
        ledger_id,
        &ctx.job_id,
        ctx.outro_expected,
        source_for_target.as_ref(),
        outcome,
    )
}

#[allow(clippy::too_many_arguments)]
fn finalize_dual_capture(
    mgr: &ProbeManager,
    unit: &ProbeUnit,
    fp_path: &Path,
    duration_secs: u32,
    media_duration_ms: Option<i64>,
    source_version: &str,
    require_complete_markers: bool,
    started: Instant,
    ledger_id: &str,
    job_id: &str,
    outro_expected: bool,
    source_for_target: Option<&marker::CaptureSourceFacts>,
    mut outcome: crate::fingerprint_job::FingerprintCaptureOutcome,
) -> FingerprintRunOutcome {
    if !outcome.intro_cache_hit {
        outcome.cache.intro.metrics.captured_job_id = unit.job_id.clone();
    }
    if !outcome.outro_cache_hit
        && let Some(tail) = &mut outcome.cache.outro
    {
        tail.metrics.captured_job_id = unit.job_id.clone();
    }
    if let Err(outcome) = publish_captured_fingerprints(mgr, unit, ledger_id, &outcome.cache) {
        return outcome;
    }
    if matches!(
        outcome.outro_error,
        Some(crate::fingerprint_job::FingerprintCaptureError::ReadWaitStopped)
    ) {
        return FingerprintRunOutcome::Retry;
    }
    super::super::stages::log_fingerprint_publication(
        unit,
        ledger_id,
        fp_path,
        source_version,
        &outcome,
        started,
    );
    mgr.timings.record_fingerprint(
        unit.job_id.as_deref(),
        outcome.intro_cache_hit,
        outcome.outro_cache_hit,
        outcome.intro_elapsed_ms,
        outcome.outro_elapsed_ms,
    );
    let now = mgr.clock.lock().now_ms();
    let intro_disp = if outcome.intro_cache_hit {
        D::Reused
    } else {
        D::Captured
    };
    let outro_disp = if !outro_expected {
        D::Skipped
    } else if outcome.outro_cache_hit && outcome.outro_error.is_none() {
        D::Reused
    } else {
        D::Captured
    };
    let outro_target = outcome.outro_error.as_ref().and_then(|_| {
        super::super::stages::full_window_retry_target(
            mgr,
            unit,
            job_id,
            marker::SegmentKind::Outro,
            duration_secs,
            media_duration_ms,
            source_for_target,
        )
    });
    if let Err(error) = super::super::stages::record_fingerprint_stages(
        mgr,
        ledger_id,
        job_id,
        &outcome.cache.cache_key,
        intro_disp,
        outro_disp,
        outcome.outro_error.as_ref(),
        outro_target.as_ref(),
        now,
    ) {
        return map_stage_store_error(ledger_id, error, false);
    }
    super::super::stages::capture_outcome(unit, outcome.outro_error, require_complete_markers, true)
}
