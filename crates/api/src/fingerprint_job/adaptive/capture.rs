use std::time::SystemTime;

use marker::adaptive::{EpisodeEvidence, SegmentKind};
use marker::fingerprint::capture_types::{
    CaptureFailureKind, CaptureRequest, CapturedFingerprint, SampleWindow,
};
use store::{StoredFingerprintAttempt, StoredFingerprintSample};
use uuid::Uuid;

use super::cache::{
    CachedSampleOrigin, ReusableCapture, select_reusable_capture, stored_sample_to_evidence,
};
use super::types::{AdaptiveCaptureContext, EpisodeCaptureRequest};
use crate::fingerprint_job::episode_number;
use crate::fingerprint_job::source::{
    ensure_source_recorded, is_file_deleted, is_source_unavailable,
};

#[derive(Clone, Debug)]
pub(crate) enum AdaptiveCaptureError {
    ReadWaitStopped,
    StoreReadFailed { busy: bool, message: String },
    Cancelled { message: String },
    BudgetExhausted(String),
    SamplingLimit(String),
    CaptureFailed(Box<marker::CaptureFailure>),
    Other(String),
}

impl std::fmt::Display for AdaptiveCaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReadWaitStopped => f.write_str(marker::media_read::READ_WAIT_STOPPED),
            Self::StoreReadFailed { message, .. } | Self::Cancelled { message } => {
                f.write_str(message)
            }
            Self::BudgetExhausted(msg) | Self::SamplingLimit(msg) | Self::Other(msg) => {
                f.write_str(msg)
            }
            Self::CaptureFailed(failure) => write!(f, "Capture failed: {failure}"),
        }
    }
}

pub async fn capture_or_reuse_segment_sample(
    ctx: &AdaptiveCaptureContext,
    request: &EpisodeCaptureRequest,
    kind: SegmentKind,
    window: &SampleWindow,
    phase: &str,
    attempt_count: &mut usize,
    max_budget: usize,
) -> Result<EpisodeEvidence, String> {
    capture_sample(
        ctx,
        request,
        kind,
        window,
        attempt_count,
        CaptureOptions {
            phase: phase.into(),
            max_budget,
            max_window_ms: None,
        },
    )
    .await
    .map_err(|error| error.to_string())
}

pub(crate) async fn capture_bounded_sample(
    ctx: &AdaptiveCaptureContext,
    request: &EpisodeCaptureRequest,
    kind: SegmentKind,
    window: &SampleWindow,
    phase: &str,
    attempt_count: &mut usize,
) -> Result<EpisodeEvidence, AdaptiveCaptureError> {
    if window.validate().is_err() || window.duration_ms() > 300_000 {
        return Err(AdaptiveCaptureError::SamplingLimit(
            "sampling_limit: capture exceeds independent window bound".into(),
        ));
    }
    capture_sample(
        ctx,
        request,
        kind,
        window,
        attempt_count,
        CaptureOptions {
            phase: phase.into(),
            max_budget: request.policy.max_attempts_per_kind,
            max_window_ms: Some(300_000),
        },
    )
    .await
}
struct CaptureOptions {
    phase: String,
    max_budget: usize,
    max_window_ms: Option<i64>,
}
async fn capture_sample(
    ctx: &AdaptiveCaptureContext,
    request: &EpisodeCaptureRequest,
    kind: SegmentKind,
    window: &SampleWindow,
    attempt_count: &mut usize,
    options: CaptureOptions,
) -> Result<EpisodeEvidence, AdaptiveCaptureError> {
    let max_budget = options.max_budget;
    let max_window_ms = options.max_window_ms;
    ctx.store
        .source_available_async(&request.row)
        .await
        .map_err(classify_source_error)?;
    if let Some(cached) =
        try_reuse_or_publish_cache(ctx, request, kind, window, max_window_ms).await?
    {
        if let Some(timings) = &ctx.timings {
            match kind {
                SegmentKind::Intro => timings.record_intro_cache_hit(Some(&request.job_id)),
                SegmentKind::Outro => timings.record_outro_cache_hit(Some(&request.job_id)),
            }
        }
        tracing::info!(job_id = %request.job_id, file_id = %request.row.file.file_id, ?kind,
            "复用有效声纹缓存");
        return Ok(cached);
    }
    if *attempt_count >= max_budget {
        return Err(AdaptiveCaptureError::BudgetExhausted(format!(
            "Attempt budget exhausted ({}/{max_budget})",
            attempt_count
        )));
    }
    let mut attempt = new_attempt(request, kind, window, options.phase);
    ctx.gate.wait_before_capture().await;
    let availability = ctx.store.source_available_async(&request.row).await;
    if let Err(error) = availability {
        return finish_error(ctx, request, &mut attempt, classify_source_error(error)).await;
    }
    let result = run_capture_attempt(ctx, request, window, &mut attempt).await?;
    if matches!(&result, Err(error) if error.message == marker::media_read::READ_WAIT_STOPPED) {
        return Err(AdaptiveCaptureError::ReadWaitStopped);
    }
    *attempt_count += 1;
    // Recheck even when FFmpeg returned an error: a deletion is cancellation, not a retry.
    let availability = ctx.store.source_available_async(&request.row).await;
    if let Err(error) = availability {
        return finish_error(ctx, request, &mut attempt, classify_source_error(error)).await;
    }
    match result {
        Ok(captured) => finish_capture(ctx, request, kind, attempt, captured).await,
        Err(error) => {
            attempt.error_kind = Some(capture_error_kind(&error.kind).into());
            attempt.metrics_json = serde_json::to_string(&error.metrics).unwrap_or_default();
            let typed = if error.kind == CaptureFailureKind::Cancelled {
                AdaptiveCaptureError::Cancelled {
                    message: error.message,
                }
            } else {
                AdaptiveCaptureError::CaptureFailed(Box::new(error))
            };
            finish_error(ctx, request, &mut attempt, typed).await
        }
    }
}

fn classify_source_error(error: String) -> AdaptiveCaptureError {
    if is_file_deleted(&error) || is_source_unavailable(&error) {
        AdaptiveCaptureError::Cancelled { message: error }
    } else {
        AdaptiveCaptureError::Other(error)
    }
}

fn store_read_error(error: store::StoreError) -> AdaptiveCaptureError {
    let busy = crate::probe_manager::store_access::is_busy(&error);
    AdaptiveCaptureError::StoreReadFailed {
        busy,
        message: error.to_string(),
    }
}

async fn try_reuse_or_publish_cache(
    ctx: &AdaptiveCaptureContext,
    request: &EpisodeCaptureRequest,
    kind: SegmentKind,
    window: &SampleWindow,
    max_window_ms: Option<i64>,
) -> Result<Option<EpisodeEvidence>, AdaptiveCaptureError> {
    for _ in 0..3 {
        let read_request = request.clone();
        let read_window = window.clone();
        let lookup = ctx
            .store
            .read_async(
                move |store| -> Result<
                    Option<(ReusableCapture, marker::CaptureSourceFacts)>,
                    AdaptiveCaptureError,
                > {
                    ensure_source_recorded(store, &read_request.row)
                        .map_err(classify_source_error)?;
                    let active = store
                        .fingerprint_source_active(
                            &read_request.job_id,
                            &read_request.row.file.file_id.to_string(),
                        )
                        .map_err(store_read_error)?;
                    if !active {
                        return Err(AdaptiveCaptureError::Cancelled {
                            message: "file_deleted: probe source cancelled".to_string(),
                        });
                    }
                    let Some(expected_source) =
                        crate::fingerprint_job::try_source_for_file_selected(
                            store,
                            &read_request.row.file,
                            read_request.audio_stream_index,
                        )
                        .map_err(store_read_error)?
                    else {
                        return Ok(None);
                    };
                    let found = select_reusable_capture(
                        store,
                        &read_request,
                        kind,
                        &read_window,
                        max_window_ms,
                        Some(&expected_source),
                    )
                    .map_err(store_read_error)?;
                    Ok(found.map(|hit| (hit, expected_source)))
                },
            )
            .await
            .map_err(store_read_error)??;
        let Some((found, expected_source)) = lookup else {
            return Ok(None);
        };
        match found {
            ReusableCapture::Sample(sample) => return Ok(Some(sample)),
            ReusableCapture::Full {
                raw,
                capture,
                captured_at_ms,
                cache_key,
            } => {
                if let Some(published) = publish_reused_full_capture(
                    ctx,
                    request,
                    kind,
                    window,
                    max_window_ms,
                    expected_source,
                    raw,
                    capture,
                    captured_at_ms,
                    cache_key,
                )
                .await?
                {
                    return Ok(Some(published));
                }
            }
        }
    }
    Err(AdaptiveCaptureError::StoreReadFailed {
        busy: true,
        message: "cached fingerprint sample publication conflicted repeatedly".into(),
    })
}

#[allow(clippy::too_many_arguments)]
async fn publish_reused_full_capture(
    ctx: &AdaptiveCaptureContext,
    request: &EpisodeCaptureRequest,
    kind: SegmentKind,
    window: &SampleWindow,
    max_window_ms: Option<i64>,
    expected_source: marker::CaptureSourceFacts,
    raw: store::FingerprintCacheRead,
    capture: CapturedFingerprint,
    captured_at_ms: i64,
    cache_key: String,
) -> Result<Option<EpisodeEvidence>, AdaptiveCaptureError> {
    let episode = episode_number(&request.row).map_err(AdaptiveCaptureError::Other)?;
    let (sample, fingerprint_json) =
        prepare_cached_sample(request, kind, capture, captured_at_ms, &cache_key)?;
    let inserted = ctx
        .store
        .write_async({
            let job_id = request.job_id.clone();
            let file = request.row.file.clone();
            let selected = request.audio_stream_index;
            let src = expected_source.clone();
            let raw = raw.clone();
            let s = sample.clone();
            let fp_json = fingerprint_json.clone();
            move |db| {
                db.insert_cached_sample_if_current(
                    &job_id, &file, selected, &src, &raw, &s, &fp_json,
                )
            }
        })
        .await
        .map_err(store_read_error)?;
    match inserted {
        store::CachedSampleInsert::Inserted => {
            return Ok(Some(stored_sample_to_evidence(
                &sample,
                episode,
                kind,
                request.media_duration_ms,
            )));
        }
        store::CachedSampleInsert::SourceChanged => {
            return Err(AdaptiveCaptureError::Cancelled {
                message: "file_deleted: cached capture source changed before commit".into(),
            });
        }
        store::CachedSampleInsert::CacheChanged => return Ok(None),
        store::CachedSampleInsert::Conflict => {}
    }
    resolve_cached_sample_conflict(
        ctx,
        request,
        kind,
        episode,
        window,
        max_window_ms,
        expected_source,
        raw,
        sample,
        fingerprint_json,
    )
    .await
}

fn prepare_cached_sample(
    request: &EpisodeCaptureRequest,
    kind: SegmentKind,
    capture: CapturedFingerprint,
    captured_at_ms: i64,
    cache_key: &str,
) -> Result<(StoredFingerprintSample, String), AdaptiveCaptureError> {
    let origin = match capture
        .metrics
        .captured_job_id
        .as_deref()
        .filter(|id| !id.is_empty())
    {
        Some(origin_job) => CachedSampleOrigin::Job(origin_job),
        None => CachedSampleOrigin::Cache { cache_key },
    };
    let metrics_json = serde_json::to_string(&capture.metrics)
        .map_err(|error| AdaptiveCaptureError::Other(error.to_string()))?;
    let fingerprint_json = serde_json::to_string(&capture.words)
        .map_err(|error| AdaptiveCaptureError::Other(error.to_string()))?;
    let sample = StoredFingerprintSample {
        sample_id: format!("samp-{}", Uuid::new_v4()),
        ledger_id: request.row.file.file_id.to_string(),
        source_version: request.source_version.clone(),
        capture_profile_key: request.capture_profile_key.clone(),
        kind: kind_name(kind).into(),
        window_start_ms: capture.window.start_ms,
        window_end_ms: capture.window.end_ms,
        pcm_duration_ms: capture.pcm_duration_ms,
        fingerprint: capture.words,
        captured_job_id: origin.encode(),
        captured_at_ms,
        metrics_json,
    };
    Ok((sample, fingerprint_json))
}

#[allow(clippy::too_many_arguments)]
async fn resolve_cached_sample_conflict(
    ctx: &AdaptiveCaptureContext,
    request: &EpisodeCaptureRequest,
    kind: SegmentKind,
    episode: u32,
    window: &SampleWindow,
    max_window_ms: Option<i64>,
    expected_source: marker::CaptureSourceFacts,
    raw: store::FingerprintCacheRead,
    sample: StoredFingerprintSample,
    fingerprint_json: String,
) -> Result<Option<EpisodeEvidence>, AdaptiveCaptureError> {
    let existing = ctx
        .store
        .read_async({
            let ledger_id = sample.ledger_id.clone();
            let source_version = sample.source_version.clone();
            let profile_key = sample.capture_profile_key.clone();
            let kind_str = sample.kind.clone();
            let start = sample.window_start_ms;
            let end = sample.window_end_ms;
            move |store| {
                store.find_exact_fingerprint_sample_read(
                    &ledger_id,
                    &source_version,
                    &profile_key,
                    &kind_str,
                    start,
                    end,
                )
            }
        })
        .await
        .map_err(store_read_error)?
        .map_err(store_read_error)?;
    let Some(existing_read) = existing else {
        return Ok(None);
    };
    if let Ok(winner) = existing_read.clone().decode() {
        let ev = stored_sample_to_evidence(&winner, episode, kind, request.media_duration_ms);
        let actual = &ev.capture.window;
        let bound = max_window_ms.unwrap_or(300_000).min(300_000);
        if super::valid_adaptive_window(actual, kind, request.media_duration_ms)
            && actual.start_ms <= window.start_ms
            && actual.end_ms >= window.end_ms
            && actual.end_ms - actual.start_ms <= bound
            && crate::fingerprint_job::reusable_capture(
                &ev.capture,
                &request.capture_profile_key,
                actual,
                Some(&expected_source),
            )
        {
            return Ok(Some(ev));
        }
    }
    let replaced = ctx
        .store
        .write_async({
            let job_id = request.job_id.clone();
            let file = request.row.file.clone();
            let selected = request.audio_stream_index;
            let src = expected_source;
            let s = sample.clone();
            move |db| {
                db.replace_invalid_cached_sample_if_current(
                    &job_id,
                    &file,
                    selected,
                    &src,
                    &raw,
                    &existing_read,
                    &s,
                    &fingerprint_json,
                )
            }
        })
        .await
        .map_err(store_read_error)?;
    match replaced {
        store::CachedSampleInsert::Inserted => Ok(Some(stored_sample_to_evidence(
            &sample,
            episode,
            kind,
            request.media_duration_ms,
        ))),
        store::CachedSampleInsert::SourceChanged => Err(AdaptiveCaptureError::Cancelled {
            message: "file_deleted: cached capture source changed before commit".into(),
        }),
        store::CachedSampleInsert::CacheChanged | store::CachedSampleInsert::Conflict => Ok(None),
    }
}

async fn run_capture_attempt(
    ctx: &AdaptiveCaptureContext,
    request: &EpisodeCaptureRequest,
    window: &SampleWindow,
    attempt: &mut StoredFingerprintAttempt,
) -> Result<Result<CapturedFingerprint, marker::CaptureFailure>, AdaptiveCaptureError> {
    let capture_req = CaptureRequest {
        path: request.row.file.path.clone(),
        window: window.clone(),
        audio_stream_index: request.audio_stream_index,
        process_deadline_ms: request.policy.process_deadline_ms,
    };
    let capture = ctx.capture.clone();
    let gate = ctx.gate.clone();
    let row = request.row.clone();
    let source_row = request.row.clone();
    let selected = request.audio_stream_index;
    let source = ctx
        .store
        .read_async(move |store| {
            crate::fingerprint_job::try_source_for_file_selected(store, &source_row.file, selected)
        })
        .await
        .map_err(store_read_error)?
        .map_err(store_read_error)?;
    let access = ctx.store.clone();
    let mut running = attempt.clone();
    let (result, started_at_ms, store_failure) = match tokio::task::spawn_blocking(move || {
        let control = gate.work_control(&row);
        if control.is_cancelled() {
            return Err(AdaptiveCaptureError::Cancelled {
                message: "Library work cancelled".to_string(),
            });
        }
        let mut store_failure = None;
        let result = capture.capture_window_after_metadata_controlled(
            &capture_req,
            source.as_ref(),
            &control,
            &mut || {
                running.started_at_ms = now_ms();
                access.store.begin_fingerprint_attempt(&running).map_err(|error| {
                    tracing::error!(%error, job_id = %running.job_id, "声纹采集开始状态写入失败");
                    let message = format!("Store error beginning attempt: {error}");
                    store_failure = Some(message.clone());
                    marker::CaptureFailure {
                        kind: CaptureFailureKind::Io,
                        message,
                        metrics: Default::default(),
                    }
                })
            },
        );
        Ok((result, running.started_at_ms, store_failure))
    })
    .await
    {
        Ok(result) => result?,
        Err(error) => {
            return Ok(Err(marker::CaptureFailure {
                kind: CaptureFailureKind::Io,
                message: format!("Capture task failed: {error}"),
                metrics: Default::default(),
            }));
        }
    };
    if let Some(error) = store_failure {
        return Err(AdaptiveCaptureError::Other(error));
    }
    attempt.started_at_ms = started_at_ms;
    Ok(result)
}

fn new_attempt(
    request: &EpisodeCaptureRequest,
    kind: SegmentKind,
    window: &SampleWindow,
    phase: String,
) -> StoredFingerprintAttempt {
    StoredFingerprintAttempt {
        attempt_id: format!("att-{}", Uuid::new_v4()),
        job_id: request.job_id.clone(),
        ledger_id: request.row.file.file_id.to_string(),
        kind: kind_name(kind).into(),
        window_start_ms: window.start_ms,
        window_end_ms: window.end_ms,
        phase,
        started_at_ms: now_ms(),
        finished_at_ms: None,
        status: "running".into(),
        error_kind: None,
        metrics_json: "{}".into(),
    }
}

async fn finish_error(
    ctx: &AdaptiveCaptureContext,
    request: &EpisodeCaptureRequest,
    attempt: &mut StoredFingerprintAttempt,
    error: AdaptiveCaptureError,
) -> Result<EpisodeEvidence, AdaptiveCaptureError> {
    attempt.finished_at_ms = Some(now_ms());
    let cancelled = matches!(&error, AdaptiveCaptureError::Cancelled { .. });
    attempt.status = if cancelled { "cancelled" } else { "failed" }.into();
    if cancelled && attempt.error_kind.is_none() {
        let reason = error.to_string();
        attempt.error_kind = Some(
            if is_file_deleted(&reason) || is_source_unavailable(&reason) {
                "file_deleted"
            } else {
                "cancelled"
            }
            .into(),
        );
    }
    let elapsed_ms = now_ms().saturating_sub(attempt.started_at_ms);
    let stored_attempt = attempt.clone();
    if let Err(store_error) = ctx
        .store
        .write_async(move |store| store.complete_fingerprint_attempt(&stored_attempt, None))
        .await
    {
        tracing::error!(%store_error, job_id = %request.job_id, "声纹采集结束状态写入失败");
    }
    if cancelled {
        tracing::info!(job_id = %request.job_id, file_id = %request.row.file.file_id,
            path = %request.row.file.path.display(), stage = %attempt.phase, elapsed_ms, reason = ?attempt.error_kind,
            "取消声纹采集");
    } else {
        tracing::error!(%error, job_id = %request.job_id, file_id = %request.row.file.file_id,
            path = %request.row.file.path.display(), stage = %attempt.phase, elapsed_ms, "声纹采集失败");
    }
    Err(error)
}

async fn finish_capture(
    ctx: &AdaptiveCaptureContext,
    request: &EpisodeCaptureRequest,
    kind: SegmentKind,
    mut attempt: StoredFingerprintAttempt,
    captured: CapturedFingerprint,
) -> Result<EpisodeEvidence, AdaptiveCaptureError> {
    let mut metrics = captured.metrics.clone();
    if let Some(tail) = &mut metrics.ffmpeg_stderr_tail {
        *tail = marker::fingerprint::sanitize_stderr(tail);
    }
    let metrics_json = serde_json::to_string(&metrics)
        .map_err(|error| AdaptiveCaptureError::Other(error.to_string()))?;
    let sample = StoredFingerprintSample {
        sample_id: format!("samp-{}", Uuid::new_v4()),
        ledger_id: request.row.file.file_id.to_string(),
        source_version: request.source_version.clone(),
        capture_profile_key: request.capture_profile_key.clone(),
        kind: kind_name(kind).into(),
        window_start_ms: captured.window.start_ms,
        window_end_ms: captured.window.end_ms,
        pcm_duration_ms: captured.pcm_duration_ms,
        fingerprint: captured.words,
        captured_job_id: request.job_id.clone(),
        captured_at_ms: now_ms(),
        metrics_json: metrics_json.clone(),
    };
    attempt.finished_at_ms = Some(sample.captured_at_ms);
    attempt.status = "succeeded".into();
    attempt.metrics_json = metrics_json;
    if let Err(error) = ctx.store.source_available_async(&request.row).await {
        return finish_error(ctx, request, &mut attempt, classify_source_error(error)).await;
    }
    let row = request.row.clone();
    let stored_attempt = attempt.clone();
    let stored_sample = sample.clone();
    let selected = request.audio_stream_index;
    let expected_profile_key = request.capture_profile_key.clone();
    let persisted = ctx
        .store
        .write_async(move |store| {
            crate::fingerprint_job::source::ensure_source_recorded_on(store, &row)
                .map_err(store::StoreError::Missing)?;
            let current_source =
                crate::fingerprint_job::source_for_connection(store, &row.file, selected);
            let current_profile_key = crate::fingerprint_job::capture_profile_key(
                &crate::fingerprint_job::profile_for_source(current_source.as_ref()),
            );
            if current_profile_key != expected_profile_key {
                return Err(store::StoreError::Protected(
                    "capture source profile changed before commit".into(),
                ));
            }
            let accepted = store.complete_fingerprint_attempt_for_source(
                &stored_attempt,
                &stored_sample,
                &row.file.path.to_string_lossy(),
            )?;
            if accepted {
                Ok(())
            } else {
                Err(store::StoreError::Missing(
                    "file_deleted: source removed before commit".into(),
                ))
            }
        })
        .await
        .map_err(|error| match error {
            store::StoreError::Missing(reason) if is_file_deleted(&reason) => {
                AdaptiveCaptureError::Cancelled { message: reason }
            }
            error => AdaptiveCaptureError::Other(error.to_string()),
        });
    if let Err(error) = persisted {
        return finish_error(ctx, request, &mut attempt, error).await;
    }
    tracing::info!(job_id = %request.job_id, file_id = %request.row.file.file_id, ?kind,
        stage = %attempt.phase, elapsed_ms = now_ms().saturating_sub(attempt.started_at_ms),
        "声纹采集成功并已写入数据库");
    Ok(stored_sample_to_evidence(
        &sample,
        episode_number(&request.row).map_err(AdaptiveCaptureError::Other)?,
        kind,
        request.media_duration_ms,
    ))
}

fn kind_name(kind: SegmentKind) -> &'static str {
    match kind {
        SegmentKind::Intro => "intro",
        SegmentKind::Outro => "outro",
    }
}

fn capture_error_kind(kind: &CaptureFailureKind) -> &'static str {
    match kind {
        CaptureFailureKind::Io => "io",
        CaptureFailureKind::Timeout => "timeout",
        CaptureFailureKind::EmptyAudio => "empty_audio",
        CaptureFailureKind::InvalidWindow => "invalid_window",
        CaptureFailureKind::Decode => "decode",
        CaptureFailureKind::Cancelled => "cancelled",
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}
