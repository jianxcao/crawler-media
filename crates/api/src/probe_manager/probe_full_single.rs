//! Single-side full-window capture helpers when only Intro or only Outro is eligible.
use std::path::Path;
use std::time::Instant;

use super::super::stages::FingerprintRunOutcome;
use super::super::{ProbeManager, ProbeUnit, single_episode, single_season};
use super::{map_stage_store_error, precheck_capture_stages, publish_captured_fingerprints};

#[allow(clippy::too_many_arguments)]
pub(super) async fn capture_outro_only_and_store(
    mgr: &ProbeManager,
    unit: &ProbeUnit,
    fp_path: &Path,
    duration_secs: u32,
    media_duration_ms: Option<i64>,
    source_version: String,
    cached: Option<store::FingerprintCacheEntry>,
    allow_cache_reuse: bool,
    capture_source: Option<marker::CaptureSourceFacts>,
    require_complete_markers: bool,
    reuse_intro: Option<marker::CapturedFingerprint>,
    control: &marker::WorkControl,
    job_id: &str,
    ledger_id: &str,
) -> FingerprintRunOutcome {
    let has_usable_intro = reuse_intro.is_some();
    let profile_key = crate::fingerprint_job::capture_profile_key(
        &crate::fingerprint_job::profile_for_source(capture_source.as_ref()),
    );
    let (mut outro, outro_cache_hit, outro_elapsed_ms, outro_error, cache_key) =
        match crate::fingerprint_job::FingerprintCaptureOutcome::capture_outro_only(
            fp_path,
            &source_version,
            duration_secs,
            media_duration_ms,
            cached,
            allow_cache_reuse,
            std::sync::Arc::new(
                crate::fingerprint_job::capture_measurement::CaptureMeasurement {
                    engine: mgr.capture_engine.clone(),
                    timings: mgr.timings.clone(),
                    job_id: unit.job_id.clone(),
                },
            ),
            control,
            capture_source.clone(),
        )
        .await
        {
            Ok(res) => res,
            Err(crate::fingerprint_job::FingerprintCaptureError::ReadWaitStopped) => {
                return FingerprintRunOutcome::Retry;
            }
            Err(crate::fingerprint_job::FingerprintCaptureError::Cancelled { message }) => {
                return FingerprintRunOutcome::Cancelled { reason: message };
            }
            Err(error) => {
                return record_outro_only_failure(
                    mgr,
                    unit,
                    job_id,
                    ledger_id,
                    &source_version,
                    duration_secs,
                    media_duration_ms,
                    capture_source.as_ref(),
                    require_complete_markers,
                    has_usable_intro,
                    error,
                );
            }
        };
    if matches!(
        outro_error,
        Some(crate::fingerprint_job::FingerprintCaptureError::ReadWaitStopped)
    ) {
        return FingerprintRunOutcome::Retry;
    }
    if let Some(captured) = outro.as_mut() {
        if !outro_cache_hit {
            captured.metrics.captured_job_id = unit.job_id.clone();
        }
        if let Err(outcome) = publish_outro_sample(
            mgr,
            unit,
            ledger_id,
            job_id,
            &source_version,
            &profile_key,
            &cache_key,
            duration_secs,
            media_duration_ms,
            reuse_intro.as_ref(),
            captured,
            outro_elapsed_ms,
        ) {
            return outcome;
        }
    }
    finalize_outro_only_capture(
        mgr,
        unit,
        ledger_id,
        job_id,
        &cache_key,
        duration_secs,
        media_duration_ms,
        capture_source.as_ref(),
        require_complete_markers,
        has_usable_intro,
        outro_cache_hit,
        outro_elapsed_ms,
        outro_error,
    )
}

#[allow(clippy::too_many_arguments)]
fn record_outro_only_failure(
    mgr: &ProbeManager,
    unit: &ProbeUnit,
    job_id: &str,
    ledger_id: &str,
    source_version: &str,
    duration_secs: u32,
    media_duration_ms: Option<i64>,
    capture_source: Option<&marker::CaptureSourceFacts>,
    require_complete_markers: bool,
    has_usable_intro: bool,
    error: crate::fingerprint_job::FingerprintCaptureError,
) -> FingerprintRunOutcome {
    let now = mgr.clock.lock().now_ms();
    let intro_disp = if has_usable_intro {
        super::super::stages::CaptureDisposition::Reused
    } else {
        super::super::stages::CaptureDisposition::Skipped
    };
    let outro_target = super::super::stages::full_window_retry_target(
        mgr,
        unit,
        job_id,
        marker::SegmentKind::Outro,
        duration_secs,
        media_duration_ms,
        capture_source,
    );
    if let Err(store_error) = super::super::stages::record_fingerprint_stages(
        mgr,
        ledger_id,
        job_id,
        &crate::fingerprint_job::fingerprint_cache_key_with_profile(
            source_version,
            duration_secs,
            media_duration_ms,
            &crate::fingerprint_job::profile_for_source(capture_source),
        ),
        intro_disp,
        super::super::stages::CaptureDisposition::Captured,
        Some(&error),
        outro_target.as_ref(),
        now,
    ) {
        return map_stage_store_error(ledger_id, store_error, false);
    }
    super::super::stages::capture_outcome(
        unit,
        Some(error),
        require_complete_markers,
        has_usable_intro,
    )
}

#[allow(clippy::too_many_arguments)]
fn finalize_outro_only_capture(
    mgr: &ProbeManager,
    unit: &ProbeUnit,
    ledger_id: &str,
    job_id: &str,
    cache_key: &str,
    duration_secs: u32,
    media_duration_ms: Option<i64>,
    capture_source: Option<&marker::CaptureSourceFacts>,
    require_complete_markers: bool,
    has_usable_intro: bool,
    outro_cache_hit: bool,
    outro_elapsed_ms: u64,
    outro_error: Option<crate::fingerprint_job::FingerprintCaptureError>,
) -> FingerprintRunOutcome {
    mgr.timings.record_fingerprint(
        unit.job_id.as_deref(),
        has_usable_intro,
        outro_cache_hit,
        0,
        outro_elapsed_ms,
    );
    let now = mgr.clock.lock().now_ms();
    let intro_disp = if has_usable_intro {
        super::super::stages::CaptureDisposition::Reused
    } else {
        super::super::stages::CaptureDisposition::Skipped
    };
    let outro_disp = if outro_cache_hit && outro_error.is_none() {
        super::super::stages::CaptureDisposition::Reused
    } else {
        super::super::stages::CaptureDisposition::Captured
    };
    let outro_target = outro_error.as_ref().and_then(|_| {
        super::super::stages::full_window_retry_target(
            mgr,
            unit,
            job_id,
            marker::SegmentKind::Outro,
            duration_secs,
            media_duration_ms,
            capture_source,
        )
    });
    if let Err(error) = super::super::stages::record_fingerprint_stages(
        mgr,
        ledger_id,
        job_id,
        cache_key,
        intro_disp,
        outro_disp,
        outro_error.as_ref(),
        outro_target.as_ref(),
        now,
    ) {
        return map_stage_store_error(ledger_id, error, false);
    }
    super::super::stages::capture_outcome(
        unit,
        outro_error,
        require_complete_markers,
        has_usable_intro,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn capture_intro_only_and_store(
    mgr: &ProbeManager,
    unit: &ProbeUnit,
    fp_path: &Path,
    duration_secs: u32,
    media_duration_ms: Option<i64>,
    source_version: String,
    cached: Option<store::FingerprintCacheEntry>,
    allow_cache_reuse: bool,
    capture_source: Option<marker::CaptureSourceFacts>,
    reuse_outro: Option<marker::CapturedFingerprint>,
    record_outro: bool,
    control: &marker::WorkControl,
    started: Instant,
    job_id: &str,
    ledger_id: &str,
    stage_key: &str,
) -> FingerprintRunOutcome {
    let source_for_target = capture_source.clone();
    let mut outcome = match crate::fingerprint_job::FingerprintCaptureOutcome::capture_intro_only(
        fp_path,
        &source_version,
        duration_secs,
        media_duration_ms,
        cached,
        allow_cache_reuse,
        std::sync::Arc::new(
            crate::fingerprint_job::capture_measurement::CaptureMeasurement {
                engine: mgr.capture_engine.clone(),
                timings: mgr.timings.clone(),
                job_id: unit.job_id.clone(),
            },
        ),
        control,
        capture_source,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            let intro_key = store::ProbeStageKey {
                ledger_id: ledger_id.to_string(),
                context_key: stage_key.to_string(),
                stage: store::ProbeStage::Intro,
            };
            let target = super::super::stages::full_window_retry_target(
                mgr,
                unit,
                job_id,
                marker::SegmentKind::Intro,
                duration_secs,
                media_duration_ms,
                source_for_target.as_ref(),
            );
            return settle_intro_failure(
                mgr,
                unit,
                fp_path,
                &intro_key,
                job_id,
                error,
                target.as_ref(),
                started,
            );
        }
    };
    if !outcome.intro_cache_hit {
        outcome.cache.intro.metrics.captured_job_id = unit.job_id.clone();
    }
    if outcome.cache.outro.is_none() {
        outcome.cache.outro = reuse_outro;
    }
    if let Err(outcome) = publish_captured_fingerprints(mgr, unit, ledger_id, &outcome.cache) {
        return outcome;
    }
    mgr.timings.record_fingerprint(
        unit.job_id.as_deref(),
        outcome.intro_cache_hit,
        record_outro,
        outcome.intro_elapsed_ms,
        0,
    );
    let now = mgr.clock.lock().now_ms();
    let intro_disp = if outcome.intro_cache_hit {
        super::super::stages::CaptureDisposition::Reused
    } else {
        super::super::stages::CaptureDisposition::Captured
    };
    let outro_disp = if record_outro {
        super::super::stages::CaptureDisposition::Reused
    } else {
        super::super::stages::CaptureDisposition::Skipped
    };
    if let Err(error) = super::super::stages::record_fingerprint_stages(
        mgr,
        ledger_id,
        job_id,
        &outcome.cache.cache_key,
        intro_disp,
        outro_disp,
        None,
        None,
        now,
    ) {
        return map_stage_store_error(ledger_id, error, false);
    }
    FingerprintRunOutcome::Complete
}

struct OutroPublication {
    prepared_cache: Option<store::PreparedFingerprintCache>,
    sample: store::StoredFingerprintSample,
    attempt: store::StoredFingerprintAttempt,
}

#[allow(clippy::too_many_arguments)]
fn prepare_outro_publication(
    mgr: &ProbeManager,
    ledger_id: &str,
    job_id: &str,
    source_version: &str,
    profile_key: &str,
    cache_key: &str,
    duration_secs: u32,
    media_duration_ms: Option<i64>,
    reuse_intro: Option<&marker::CapturedFingerprint>,
    captured: &marker::CapturedFingerprint,
    elapsed_ms: u64,
) -> Result<OutroPublication, FingerprintRunOutcome> {
    let prepared_cache = reuse_intro
        .map(|intro| {
            store::FingerprintCacheEntry {
                cache_key: cache_key.to_owned(),
                algorithm_version: marker::FINGERPRINT_ALGORITHM_VERSION,
                sample_duration_secs: duration_secs,
                media_duration_ms,
                intro: intro.clone(),
                outro: Some(captured.clone()),
            }
            .prepare()
        })
        .transpose()
        .map_err(|error| FingerprintRunOutcome::Failed {
            error_kind: "encode_error".into(),
            error: error.to_string(),
        })?;
    let mut metrics = captured.metrics.clone();
    if let Some(tail) = &mut metrics.ffmpeg_stderr_tail {
        *tail = marker::fingerprint::sanitize_stderr(tail);
    }
    let metrics_json =
        serde_json::to_string(&metrics).map_err(|error| FingerprintRunOutcome::Failed {
            error_kind: "encode_error".into(),
            error: error.to_string(),
        })?;
    let now = mgr.clock.lock().now_ms();
    let sample = store::StoredFingerprintSample {
        sample_id: format!("samp-{}", uuid::Uuid::new_v4()),
        ledger_id: ledger_id.to_owned(),
        source_version: source_version.to_owned(),
        capture_profile_key: profile_key.to_owned(),
        kind: "outro".to_owned(),
        window_start_ms: captured.window.start_ms,
        window_end_ms: captured.window.end_ms,
        pcm_duration_ms: captured.pcm_duration_ms,
        fingerprint: captured.words.clone(),
        captured_job_id: job_id.to_owned(),
        captured_at_ms: now,
        metrics_json: metrics_json.clone(),
    };
    let attempt = store::StoredFingerprintAttempt {
        attempt_id: format!("att-{}", uuid::Uuid::new_v4()),
        job_id: job_id.to_owned(),
        ledger_id: ledger_id.to_owned(),
        kind: "outro".to_owned(),
        window_start_ms: captured.window.start_ms,
        window_end_ms: captured.window.end_ms,
        phase: "full_window".to_owned(),
        started_at_ms: now.saturating_sub(elapsed_ms as i64),
        finished_at_ms: Some(now),
        status: "succeeded".to_owned(),
        error_kind: None,
        metrics_json,
    };
    Ok(OutroPublication {
        prepared_cache,
        sample,
        attempt,
    })
}

fn handle_outro_publish_error(
    mgr: &ProbeManager,
    unit: &ProbeUnit,
    ledger_id: &str,
    error: store::StoreError,
) -> FingerprintRunOutcome {
    if let store::StoreError::Missing(reason) = &error {
        if crate::fingerprint_job::source::is_source_unavailable(reason) {
            mgr.cancel_unit_or_rearm_auto(unit, "source_unavailable");
            return FingerprintRunOutcome::Cancelled {
                reason: "source_unavailable".into(),
            };
        }
        if crate::fingerprint_job::source::is_file_deleted(reason) {
            mgr.cancel_unit(unit, "file_deleted");
            return FingerprintRunOutcome::Cancelled {
                reason: "file_deleted".into(),
            };
        }
    }
    tracing::error!(%error, ledger_id, "【声纹】片尾单侧指纹样本持久化失败");
    if super::super::store_access::is_busy(&error) {
        return FingerprintRunOutcome::Retry;
    }
    FingerprintRunOutcome::Failed {
        error_kind: "store_error".into(),
        error: error.to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
fn publish_outro_sample(
    mgr: &ProbeManager,
    unit: &ProbeUnit,
    ledger_id: &str,
    job_id: &str,
    source_version: &str,
    profile_key: &str,
    cache_key: &str,
    duration_secs: u32,
    media_duration_ms: Option<i64>,
    reuse_intro: Option<&marker::CapturedFingerprint>,
    captured: &marker::CapturedFingerprint,
    elapsed_ms: u64,
) -> Result<(), FingerprintRunOutcome> {
    let payload = prepare_outro_publication(
        mgr,
        ledger_id,
        job_id,
        source_version,
        profile_key,
        cache_key,
        duration_secs,
        media_duration_ms,
        reuse_intro,
        captured,
        elapsed_ms,
    )?;
    let publication =
        crate::fingerprint_job::source::observe_source_distinguishing_unavailable(&unit.row)
            .map_err(store::StoreError::Missing)
            .and_then(|()| {
                let selected = mgr.selected_audio_for_unit(unit);
                let expected_profile = crate::fingerprint_job::capture_profile_key(
                    &crate::fingerprint_job::profile_for_source(
                        captured.metrics.source_facts.as_ref(),
                    ),
                );
                mgr.store.library_write(|db| {
                    super::super::markers::validate_active_unit(db, unit)?;
                    let current_source =
                        crate::fingerprint_job::source_for_connection(db, &unit.row.file, selected);
                    let current_profile = crate::fingerprint_job::capture_profile_key(
                        &crate::fingerprint_job::profile_for_source(current_source.as_ref()),
                    );
                    if current_profile != expected_profile {
                        return Err(store::StoreError::Protected(
                            "capture source profile changed before commit".into(),
                        ));
                    }
                    super::super::markers::validate_publication_rows(
                        db,
                        std::slice::from_ref(&unit.row),
                    )?;
                    let accepted = db.complete_fingerprint_attempt_for_source(
                        &payload.attempt,
                        &payload.sample,
                        &unit.row.file.path.to_string_lossy(),
                    )?;
                    if accepted {
                        if let Some(prepared) = &payload.prepared_cache {
                            db.put_fingerprint_cache_checked(
                                ledger_id,
                                Some(&unit.row.file.version),
                                prepared,
                            )?;
                        }
                        Ok(())
                    } else {
                        Err(store::StoreError::Missing(
                            "file_deleted: source removed before commit".into(),
                        ))
                    }
                })
            });
    publication.map_err(|error| handle_outro_publish_error(mgr, unit, ledger_id, error))
}

pub(super) fn merge_after_intro_failure(
    intro: FingerprintRunOutcome,
    outro: FingerprintRunOutcome,
) -> FingerprintRunOutcome {
    use FingerprintRunOutcome as Outcome;
    match outro {
        Outcome::Retry | Outcome::Cancelled { .. } => outro,
        Outcome::Complete
        | Outcome::NotApplicable { .. }
        | Outcome::Failed { .. }
        | Outcome::Partial { .. }
        | Outcome::Uncertain { .. } => intro,
    }
}

pub(super) fn persisted_exhausted_intro_failure(
    store: &store::Store,
    ledger_id: &str,
    stage_key: &str,
) -> Option<FingerprintRunOutcome> {
    let key = store::ProbeStageKey {
        ledger_id: ledger_id.to_owned(),
        context_key: stage_key.to_owned(),
        stage: store::ProbeStage::Intro,
    };
    let state = store.get_probe_stage(&key).ok().flatten()?;
    if state.status == store::ProbeStageStatus::Failed
        && state.failure_count >= 5
        && state.next_retry_at_ms.is_none()
    {
        Some(FingerprintRunOutcome::Failed {
            error_kind: state.error_kind.unwrap_or_else(|| "network".into()),
            error: state
                .error
                .unwrap_or_else(|| "intro retry budget exhausted".into()),
        })
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_dual_intro_failure(
    mgr: &ProbeManager,
    unit: &ProbeUnit,
    fp_path: &Path,
    intro_key: &store::ProbeStageKey,
    job_id: &str,
    duration_secs: u32,
    media_duration_ms: Option<i64>,
    source_version: String,
    capture_source: Option<marker::CaptureSourceFacts>,
    require_complete_markers: bool,
    outro_needed: bool,
    control: &marker::WorkControl,
    error: crate::fingerprint_job::FingerprintCaptureError,
    started: Instant,
) -> FingerprintRunOutcome {
    let target = super::super::stages::full_window_retry_target(
        mgr,
        unit,
        job_id,
        marker::SegmentKind::Intro,
        duration_secs,
        media_duration_ms,
        capture_source.as_ref(),
    );
    let intro_outcome = settle_intro_failure(
        mgr,
        unit,
        fp_path,
        intro_key,
        job_id,
        error,
        target.as_ref(),
        started,
    );
    if !matches!(intro_outcome, FingerprintRunOutcome::Failed { .. }) || !outro_needed {
        return intro_outcome;
    }
    let exhausted = match mgr.store.get_probe_stage(intro_key) {
        Ok(Some(state)) => {
            state.status == store::ProbeStageStatus::Failed
                && state.failure_count >= 5
                && state.next_retry_at_ms.is_none()
        }
        Ok(None) => false,
        Err(error) => {
            tracing::warn!(%error, ledger_id = %intro_key.ledger_id, "读取已提交片头阶段失败，暂不继续片尾");
            return intro_outcome;
        }
    };
    if !exhausted {
        return intro_outcome;
    }
    match can_continue_outro_after_intro_exhausted(
        mgr,
        unit,
        job_id,
        intro_key,
        capture_source.as_ref(),
    ) {
        Some(true) => {}
        Some(false) => return intro_outcome,
        None => return FingerprintRunOutcome::Retry,
    }
    let runnable = match precheck_capture_stages(
        mgr,
        job_id,
        &intro_key.ledger_id,
        &intro_key.context_key,
        &[store::ProbeStage::Outro],
    ) {
        Ok(runnable) => runnable,
        Err(FingerprintRunOutcome::Retry) => return FingerprintRunOutcome::Retry,
        Err(FingerprintRunOutcome::Cancelled { .. }) => return intro_outcome,
        Err(other) => return merge_after_intro_failure(intro_outcome, other),
    };
    if !runnable.contains(&store::ProbeStage::Outro) {
        return intro_outcome;
    }
    tracing::info!(
        job_id,
        ledger_id = %intro_key.ledger_id,
        "【声纹】全窗片头重试已耗尽，继续采集独立片尾"
    );
    let outro_outcome = capture_outro_only_and_store(
        mgr,
        unit,
        fp_path,
        duration_secs,
        media_duration_ms,
        source_version,
        None,
        false,
        capture_source,
        require_complete_markers,
        None,
        control,
        job_id,
        &intro_key.ledger_id,
    )
    .await;
    merge_after_intro_failure(intro_outcome, outro_outcome)
}

fn can_continue_outro_after_intro_exhausted(
    mgr: &ProbeManager,
    unit: &ProbeUnit,
    job_id: &str,
    intro_key: &store::ProbeStageKey,
    capture_source: Option<&marker::CaptureSourceFacts>,
) -> Option<bool> {
    if mgr.fingerprint_dispatch_paused()
        && !unit.is_explicit_marker_detection()
        && !mgr.is_dispatch_paused_exempt(job_id, &intro_key.ledger_id)
    {
        return Some(false);
    }
    if crate::fingerprint_job::source::observe_source_distinguishing_unavailable(&unit.row).is_err()
    {
        return Some(false);
    }
    let selected = mgr.selected_audio_for_unit(unit);
    let expected_profile = crate::fingerprint_job::capture_profile_key(
        &crate::fingerprint_job::profile_for_source(capture_source),
    );
    match mgr.store.library_read_snapshot(|db| {
        super::super::markers::validate_active_unit(db, unit)?;
        let current_source =
            crate::fingerprint_job::try_source_for_connection(db, &unit.row.file, selected)?;
        let current_profile = crate::fingerprint_job::capture_profile_key(
            &crate::fingerprint_job::profile_for_source(current_source.as_ref()),
        );
        Ok::<_, store::StoreError>(
            current_source.as_ref() == capture_source && current_profile == expected_profile,
        )
    }) {
        Ok(Ok(ok)) => Some(ok),
        Ok(Err(error)) | Err(error) if super::super::store_access::is_busy(&error) => None,
        Ok(Err(_)) | Err(_) => Some(false),
    }
}

#[allow(clippy::too_many_arguments)]
fn settle_intro_failure(
    mgr: &ProbeManager,
    unit: &ProbeUnit,
    fp_path: &Path,
    intro_key: &store::ProbeStageKey,
    job_id: &str,
    error: crate::fingerprint_job::FingerprintCaptureError,
    retry_target: Option<&store::ProbeRetryTarget>,
    started: Instant,
) -> FingerprintRunOutcome {
    match &error {
        crate::fingerprint_job::FingerprintCaptureError::ReadWaitStopped => {
            return FingerprintRunOutcome::Retry;
        }
        crate::fingerprint_job::FingerprintCaptureError::Cancelled { message } => {
            let now = mgr.clock.lock().now_ms();
            if let Err(store_error) = mgr.store.library_write(|db| {
                db.cancel_probe_stage_for_unit_or_lease(job_id, &intro_key.ledger_id, message, now)
            }) {
                tracing::warn!(%store_error, job_id, ledger_id = %intro_key.ledger_id, "取消租约阶段暂未写入，由任务终态事务收尾");
            }
            return FingerprintRunOutcome::Cancelled {
                reason: message.clone(),
            };
        }
        _ => {}
    }
    let error_kind = error.error_kind().to_string();
    let message = error.to_string();
    tracing::error!(
        error = %message,
        error_kind = %error_kind,
        ledger_id = intro_key.ledger_id,
        media_id = %unit.row.file.media_id,
        season = ?single_season(&unit.row),
        episode = ?single_episode(&unit.row),
        path = %fp_path.display(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "【声纹】音频指纹采集失败"
    );
    let now = mgr.clock.lock().now_ms();
    if let Err(store_error) = super::super::stages::record_intro_failure(
        mgr,
        intro_key,
        job_id,
        &error_kind,
        &message,
        retry_target,
        now,
    ) {
        return map_stage_store_error(&intro_key.ledger_id, store_error, true);
    }
    FingerprintRunOutcome::Failed {
        error_kind,
        error: message,
    }
}
