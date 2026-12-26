use store::{ProbeStage, ProbeStageCompletion, ProbeStageKey};

use super::ProbeManager;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CaptureDisposition {
    Captured,
    Reused,
    Skipped,
}

pub(super) fn full_window_retry_target(
    mgr: &ProbeManager,
    unit: &super::ProbeUnit,
    job_id: &str,
    kind: marker::SegmentKind,
    duration_secs: u32,
    media_duration_ms: Option<i64>,
    capture_source: Option<&marker::CaptureSourceFacts>,
) -> Option<store::ProbeRetryTarget> {
    let selected_audio_index = mgr.selected_audio_for_unit(unit);
    if capture_source.is_none() && selected_audio_index.is_none() {
        return None;
    }
    let window =
        super::full_window::expected_window_for_kind(kind, media_duration_ms, duration_secs)?;
    let source_profile_key = crate::fingerprint_job::capture_profile_key(
        &crate::fingerprint_job::profile_for_source(capture_source),
    );
    let ledger_id = unit.row.file.file_id.to_string();
    let sampling_plan_json = mgr
        .store
        .probe_unit_sampling_plan_json(job_id, &ledger_id)
        .ok()
        .flatten()
        .unwrap_or_else(|| {
            let default_policy = marker::SamplingPolicy::default();
            let plan = super::analysis::CapturePlan {
                searches: vec![],
                selected_samples: vec![],
                policy: marker::SamplingPolicy {
                    full_window_duration_secs: duration_secs,
                    max_windows_per_kind: 2,
                    ..default_policy
                },
                sampling_mode: "full_window".into(),
                refresh_job_id: None,
            };
            serde_json::to_string(&plan).unwrap_or_else(|_| "{}".into())
        });
    Some(store::ProbeRetryTarget {
        window_start_ms: window.start_ms,
        window_end_ms: window.end_ms,
        source_profile_key,
        sampling_mode: "full_window".into(),
        phase: "full_window".into(),
        sampling_plan_json,
        origin_job_id: (job_id != "direct").then(|| job_id.to_owned()),
        prior_attempts: 0,
        selected_audio_index,
    })
}

pub(super) fn log_fingerprint_publication(
    unit: &super::ProbeUnit,
    ledger_id: &str,
    fp_path: &std::path::Path,
    source_version: &str,
    outcome: &crate::fingerprint_job::FingerprintCaptureOutcome,
    started: std::time::Instant,
) {
    tracing::info!(
        ledger_id,
        media_id = %unit.row.file.media_id,
        season = ?super::single_season(&unit.row),
        episode = ?super::single_episode(&unit.row),
        path = %fp_path.display(),
        source_version,
        cache_key = outcome.cache.cache_key,
        intro_cache_hit = outcome.intro_cache_hit,
        outro_cache_hit = outcome.outro_cache_hit,
        intro_words = outcome.cache.intro.words.len(),
        outro_words = outcome.cache.outro.as_ref().map(|capture| capture.words.len()).unwrap_or_default(),
        intro_elapsed_ms = outcome.intro_elapsed_ms,
        outro_elapsed_ms = outcome.outro_elapsed_ms,
        media_duration_ms = ?outcome.cache.media_duration_ms,
        refresh_id = ?unit.marker_refresh_id,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "【声纹】版本化指纹缓存已持久化"
    );
}

pub(super) fn log_fingerprint_outcome(
    unit: &super::ProbeUnit,
    started_at: std::time::Instant,
    outcome: &FingerprintRunOutcome,
) {
    let job_id = unit.job_id.clone();
    match outcome {
        FingerprintRunOutcome::Complete => {
            tracing::info!(
                job_id = ?job_id,
                media_id = %unit.row.file.media_id,
                ledger_id = %unit.row.file.file_id,
                elapsed_ms = started_at.elapsed().as_millis() as u64,
                "【声纹】低优先级声纹处理完成"
            );
        }
        FingerprintRunOutcome::NotApplicable { reason } => {
            tracing::info!(
                job_id = ?job_id,
                media_id = %unit.row.file.media_id,
                ledger_id = %unit.row.file.file_id,
                reason = %reason,
                elapsed_ms = started_at.elapsed().as_millis() as u64,
                "【声纹】媒体文件确认无音轨，跳过声纹采集与分析"
            );
        }
        FingerprintRunOutcome::Partial { .. } => {
            tracing::info!(
                job_id = ?job_id,
                media_id = %unit.row.file.media_id,
                ledger_id = %unit.row.file.file_id,
                elapsed_ms = started_at.elapsed().as_millis() as u64,
                "【声纹】低优先级声纹部分处理完成（片头就绪，片尾待重试）"
            );
        }
        FingerprintRunOutcome::Failed { error, .. } => {
            tracing::info!(
                job_id = ?job_id,
                media_id = %unit.row.file.media_id,
                ledger_id = %unit.row.file.file_id,
                error = %error,
                elapsed_ms = started_at.elapsed().as_millis() as u64,
                "【声纹】后台声纹处理失败；已提取的媒体信息仍保留"
            );
        }
        FingerprintRunOutcome::Uncertain { reason } => {
            tracing::info!(reason, file_id = %unit.row.file.file_id, "声纹候选未决，保留当前版本标记，等待新证据或显式刷新");
        }
        FingerprintRunOutcome::Retry => {
            tracing::warn!(job_id = ?job_id, "声纹写入繁忙，保留持久单元等待重试");
        }
        FingerprintRunOutcome::Cancelled { reason } => {
            tracing::info!(
                job_id = ?job_id,
                media_id = %unit.row.file.media_id,
                ledger_id = %unit.row.file.file_id,
                reason = %reason,
                "【声纹】声纹处理已取消"
            );
        }
    }
}

pub(super) fn record_metadata_failure(
    store: &crate::Store,
    ledger_id: &str,
    source_version: &str,
    job_id: &str,
    error: &str,
    now_ms: i64,
) -> Result<(), crate::store::StoreError> {
    let key = ProbeStageKey {
        ledger_id: ledger_id.to_string(),
        context_key: source_version.to_string(),
        stage: ProbeStage::Metadata,
    };
    let completion = ProbeStageCompletion::Failed {
        error_kind: classify_fingerprint_error(error).to_string(),
        error: error.to_string(),
    };
    store.library_write(|db| {
        if db.claim_metadata_failure(&key, job_id, now_ms)? {
            let _ = db.finish_probe_stage(&key, job_id, &completion, now_ms)?;
        }
        Ok(())
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn record_fingerprint_stages(
    mgr: &ProbeManager,
    ledger_id: &str,
    job_id: &str,
    cache_key: &str,
    intro: CaptureDisposition,
    outro: CaptureDisposition,
    outro_error: Option<&crate::fingerprint_job::FingerprintCaptureError>,
    outro_retry_target: Option<&store::ProbeRetryTarget>,
    now_ms: i64,
) -> Result<(), crate::store::StoreError> {
    let record_intro = intro == CaptureDisposition::Captured;
    let record_outro = outro == CaptureDisposition::Captured || outro_error.is_some();
    if !record_intro && !record_outro {
        return Ok(());
    }
    let intro_key = ProbeStageKey {
        ledger_id: ledger_id.to_string(),
        context_key: cache_key.to_string(),
        stage: ProbeStage::Intro,
    };
    mgr.store.library_write(|store| {
        store.adopt_probe_context(ledger_id, cache_key)?;
        if record_intro {
            finish_capture_stage(
                store,
                &intro_key,
                job_id,
                &ProbeStageCompletion::Succeeded,
                None,
                now_ms,
            )?;
        }
        if !record_outro {
            return Ok(());
        }
        let outro_key = ProbeStageKey {
            ledger_id: ledger_id.to_string(),
            context_key: cache_key.to_string(),
            stage: ProbeStage::Outro,
        };
        let completion = match outro_error {
            Some(crate::fingerprint_job::FingerprintCaptureError::Cancelled { message }) => {
                ProbeStageCompletion::Cancelled {
                    reason: message.clone(),
                }
            }
            Some(error) => ProbeStageCompletion::Failed {
                error_kind: error.error_kind().to_string(),
                error: error.to_string(),
            },
            None => ProbeStageCompletion::Succeeded,
        };
        let target = matches!(completion, ProbeStageCompletion::Failed { .. })
            .then_some(outro_retry_target)
            .flatten();
        finish_capture_stage(store, &outro_key, job_id, &completion, target, now_ms)?;
        Ok(())
    })
}

pub(super) fn mark_stages_not_applicable(
    mgr: &ProbeManager,
    ledger_id: &str,
    job_id: &str,
    context_key: &str,
    stages: &[ProbeStage],
    error_kind: &str,
    error: &str,
    now_ms: i64,
) -> Result<(), store::StoreError> {
    let completion = ProbeStageCompletion::NotApplicable {
        error_kind: Some(error_kind.to_string()),
        error: Some(error.to_string()),
    };
    mgr.store.library_write(|db| {
        for &stage in stages {
            let key = ProbeStageKey {
                ledger_id: ledger_id.to_string(),
                context_key: context_key.to_string(),
                stage,
            };
            finish_capture_stage(db, &key, job_id, &completion, None, now_ms)?;
        }
        Ok(())
    })
}

pub(super) fn record_intro_failure(
    mgr: &ProbeManager,
    key: &ProbeStageKey,
    job_id: &str,
    error_kind: &str,
    error: &str,
    retry_target: Option<&store::ProbeRetryTarget>,
    now_ms: i64,
) -> Result<(), store::StoreError> {
    let intro_key = ProbeStageKey {
        ledger_id: key.ledger_id.clone(),
        context_key: key.context_key.clone(),
        stage: ProbeStage::Intro,
    };
    let completion = ProbeStageCompletion::Failed {
        error_kind: error_kind.to_string(),
        error: error.to_string(),
    };
    mgr.store.library_write(|store| {
        finish_capture_stage(store, &intro_key, job_id, &completion, retry_target, now_ms)
    })
}

fn finish_capture_stage(
    db: &store::LibraryConnection<'_>,
    key: &ProbeStageKey,
    job: &str,
    completion: &ProbeStageCompletion,
    retry_target: Option<&store::ProbeRetryTarget>,
    now: i64,
) -> Result<(), store::StoreError> {
    let claimed = if job == "direct" {
        if db.claim_probe_stage(key, job, now)? {
            store::CaptureStageClaim::Claimed
        } else {
            store::CaptureStageClaim::OwnershipLost
        }
    } else {
        db.claim_admitted_capture_stage(key, job, now)?
    };
    match claimed {
        store::CaptureStageClaim::Claimed => {}
        store::CaptureStageClaim::Deferred => {
            return Err(store::StoreError::Protected(
                "capture_stage_deferred: retry backoff active".into(),
            ));
        }
        store::CaptureStageClaim::Exhausted => {
            return Err(store::StoreError::Protected(
                "capture_stage_exhausted: retry budget exhausted".into(),
            ));
        }
        store::CaptureStageClaim::OwnershipLost => {
            return Err(store::StoreError::Protected(
                "capture stage ownership lost".into(),
            ));
        }
    }
    if !db.finish_probe_stage_with_target(key, job, completion, retry_target, None, now)? {
        return Err(store::StoreError::Protected(
            "capture stage ownership lost".into(),
        ));
    }
    Ok(())
}

pub(super) fn classify_fingerprint_error(error: &str) -> &'static str {
    if error.contains("403") {
        "http_403"
    } else if error.contains("404") {
        "http_404"
    } else if error.contains("empty") {
        "empty_audio"
    } else {
        "network"
    }
}

#[derive(Clone, Debug)]
pub enum FingerprintRunOutcome {
    Complete,
    NotApplicable { reason: String },
    Uncertain { reason: String },
    Retry,
    Partial { error_kind: String, error: String },
    Failed { error_kind: String, error: String },
    Cancelled { reason: String },
}

pub fn stage_completion_from_outcome(
    stage: ProbeStage,
    outcome: &FingerprintRunOutcome,
) -> Option<ProbeStageCompletion> {
    Some(match outcome {
        FingerprintRunOutcome::Retry | FingerprintRunOutcome::Uncertain { .. } => return None,
        FingerprintRunOutcome::Complete => ProbeStageCompletion::Succeeded,
        FingerprintRunOutcome::NotApplicable { reason } => ProbeStageCompletion::NotApplicable {
            error_kind: Some("no_audio_track".into()),
            error: Some(reason.clone()),
        },
        FingerprintRunOutcome::Cancelled { reason } => ProbeStageCompletion::Cancelled {
            reason: reason.clone(),
        },
        FingerprintRunOutcome::Failed { error_kind, error } => ProbeStageCompletion::Failed {
            error_kind: error_kind.clone(),
            error: error.clone(),
        },
        FingerprintRunOutcome::Partial { error_kind, error } => match stage {
            ProbeStage::Intro => ProbeStageCompletion::Succeeded,
            ProbeStage::Outro => ProbeStageCompletion::Failed {
                error_kind: error_kind.clone(),
                error: error.clone(),
            },
            ProbeStage::Metadata => ProbeStageCompletion::Succeeded,
        },
    })
}

/// Preserve partial intro captures while reporting the missing outro separately.
pub(super) fn capture_outcome(
    unit: &super::ProbeUnit,
    error: Option<crate::fingerprint_job::FingerprintCaptureError>,
    require_complete_markers: bool,
    has_usable_intro: bool,
) -> FingerprintRunOutcome {
    match error {
        Some(crate::fingerprint_job::FingerprintCaptureError::Cancelled { message }) => {
            let detail = if has_usable_intro {
                "【声纹】片尾采集已取消，保留已验证片头缓存且不增加失败次数"
            } else {
                "【声纹】片尾采集已取消且不增加失败次数"
            };
            tracing::info!(
                reason = %message,
                ledger_id = %unit.row.file.file_id,
                media_id = %unit.row.file.media_id,
                "{detail}"
            );
            FingerprintRunOutcome::Cancelled { reason: message }
        }
        Some(error) => {
            let error_kind = error.error_kind().to_string();
            let message = error.to_string();
            let detail = if has_usable_intro {
                "【声纹】片尾指纹暂不可用，保留片头缓存并允许下次只重试片尾"
            } else {
                "【声纹】片尾指纹暂不可用且当前无可用片头"
            };
            tracing::warn!(
                error = %message,
                error_kind = %error_kind,
                ledger_id = %unit.row.file.file_id,
                media_id = %unit.row.file.media_id,
                season = ?super::single_season(&unit.row),
                episode = ?super::single_episode(&unit.row),
                require_complete_markers,
                has_usable_intro,
                "{detail}"
            );
            if require_complete_markers || !has_usable_intro {
                FingerprintRunOutcome::Failed {
                    error_kind,
                    error: message,
                }
            } else {
                FingerprintRunOutcome::Partial {
                    error_kind,
                    error: message,
                }
            }
        }
        None => FingerprintRunOutcome::Complete,
    }
}
