use std::path::PathBuf;
use std::time::Instant;

use domain::MediaKind;

use super::{ProbeManager, ProbeUnit, single_episode, single_season};
use crate::scrape_store::ScrapeStoreExt;

#[path = "probe_full_dual.rs"]
mod full_dual;
#[path = "probe_full_single.rs"]
mod full_single;

pub(super) struct FingerprintWork {
    pub(super) unit: ProbeUnit,
    pub(super) media_duration_ms: Option<i64>,
    pub(super) source_version: String,
    pub(super) duration_secs: u32,
    pub(super) start_job: bool,
}

#[allow(clippy::large_enum_variant)]
pub(super) enum MetadataOutcome {
    Complete,
    Fingerprint(FingerprintWork),
    Failed,
    Retry,
}

/// Finish mandatory media information before scheduling optional fingerprint work.
pub(super) async fn probe_metadata(
    mgr: &ProbeManager,
    unit: &ProbeUnit,
    control: &library::WorkControl,
) -> MetadataOutcome {
    let started_at = Instant::now();
    let job_id = unit.job_id.clone();
    tracing::info!(
        job_id = ?job_id,
        media_id = %unit.row.file.media_id,
        season = ?single_season(&unit.row),
        episode = ?single_episode(&unit.row),
        ledger_id = %unit.row.file.file_id,
        path = %unit.row.file.path.display(),
        "【媒体信息】高优先级探测开始"
    );
    let outcome = probe_metadata_inner(mgr, unit, control).await;
    mgr.metadata_completed.notify_waiters();
    tracing::info!(
        job_id = ?job_id,
        media_id = %unit.row.file.media_id,
        season = ?single_season(&unit.row),
        episode = ?single_episode(&unit.row),
        ledger_id = %unit.row.file.file_id,
        path = %unit.row.file.path.display(),
        result = match &outcome {
            MetadataOutcome::Complete => "complete",
            MetadataOutcome::Fingerprint(_) => "fingerprint_ready",
            MetadataOutcome::Failed => "failed",
            MetadataOutcome::Retry => "retry",
        },
        elapsed_ms = started_at.elapsed().as_millis() as u64,
        "【媒体信息】高优先级探测结束"
    );
    outcome
}

async fn probe_metadata_inner(
    mgr: &ProbeManager,
    unit: &ProbeUnit,
    control: &library::WorkControl,
) -> MetadataOutcome {
    let path = PathBuf::from(&unit.row.file.path);
    let source_path = path.clone();
    let source_version = match mgr
        .dispatch_work
        .run_to_completion(move || crate::fingerprint_job::current_source_version(&source_path))
        .await
    {
        Ok(version) => version,
        Err(error) => {
            tracing::error!(%error, "媒体信息源版本读取失败");
            return MetadataOutcome::Retry;
        }
    };
    let media_duration_ms =
        match super::tracks::probe_tracks_and_store(mgr, unit, &source_version, control).await {
            Ok(duration_ms) => duration_ms,
            Err(
                super::tracks::TrackProbeError::Failed
                | super::tracks::TrackProbeError::FailedWithReason(_),
            ) => return MetadataOutcome::Failed,
            Err(super::tracks::TrackProbeError::Retry) => return MetadataOutcome::Retry,
        };
    if unit.kind != MediaKind::Tv {
        return MetadataOutcome::Complete;
    }
    if super::require_single_unit(&unit.row).is_err() {
        tracing::info!(
            media_id = %unit.row.file.media_id,
            ledger_id = %unit.row.file.file_id,
            path = %path.display(),
            units = unit.row.units.len(),
            "【媒体探测】合并剧集文件已完成媒体信息阶段，跳过分集声纹与标记阶段"
        );
        return MetadataOutcome::Complete;
    }
    let should_fingerprint = if unit.force_fingerprint {
        true
    } else if let Some(job_id) = unit.job_id.clone() {
        mgr.store_access()
            .read_async(move |store| store.get_probe_job(&job_id))
            .await
            .ok()
            .and_then(Result::ok)
            .flatten()
            .is_some_and(|job| matches!(job.kind.as_str(), "marker_refresh" | "fingerprint_probe"))
    } else {
        false
    };
    if !should_fingerprint {
        // Pure metadata jobs (`force_fingerprint: false`, e.g. Playback and manual
        // media-info refresh) always complete at the metadata stage.
        return MetadataOutcome::Complete;
    }
    let library_id = unit.row.file.library_id.to_string();
    let explicit_refresh = unit.is_explicit_marker_detection();
    let duration = mgr
        .store_access()
        .read_async(move |store| {
            fingerprint_duration_for_store(store, &library_id, MediaKind::Tv, explicit_refresh)
        })
        .await;
    let duration = match duration {
        Ok(Ok(duration)) => duration,
        Ok(Err(error)) => {
            tracing::warn!(%error, "声纹配置读取失败，保留探测失败结果供重试");
            return MetadataOutcome::Retry;
        }
        Err(error) => {
            tracing::warn!(?error, "声纹配置读取繁忙，保留探测失败结果供重试");
            return MetadataOutcome::Retry;
        }
    };
    let Some(duration_secs) = duration else {
        tracing::info!(
            media_id = %unit.row.file.media_id,
            path = %path.display(),
            forced = unit.force_fingerprint,
            "【声纹】媒体库未启用声纹比对或文件不属于可识别媒体库，跳过声纹生成"
        );
        return MetadataOutcome::Complete;
    };
    MetadataOutcome::Fingerprint(FingerprintWork {
        unit: ProbeUnit {
            force_fingerprint: true,
            ..unit.clone()
        },
        media_duration_ms,
        source_version,
        duration_secs,
        start_job: false,
    })
}

pub(super) async fn probe_fingerprint_detailed(
    mgr: &ProbeManager,
    work: &FingerprintWork,
    control: &marker::WorkControl,
) -> super::stages::FingerprintRunOutcome {
    let unit = &work.unit;
    let started_at = Instant::now();
    let job_id = unit.job_id.clone();
    tracing::info!(
        job_id = ?job_id,
        media_id = %unit.row.file.media_id,
        season = ?single_season(&unit.row),
        episode = ?single_episode(&unit.row),
        ledger_id = %unit.row.file.file_id,
        path = %unit.row.file.path.display(),
        marker_refresh = unit.marker_refresh_id.is_some(),
        refresh_id = ?unit.marker_refresh_id,
        "【声纹】媒体信息已写库，进入低优先级声纹队列"
    );
    // Check if adaptive sampling mode is enabled for TV episodes
    if let Err(error) = super::require_single_unit(&unit.row) {
        return super::stages::FingerprintRunOutcome::Failed {
            error_kind: "unit_time_mapping_unsupported".into(),
            error: error.to_string(),
        };
    }
    let plan = match super::analysis::prepare_plan(mgr, work) {
        Ok(plan) => plan,
        Err(error @ (store::StoreError::Json(_) | store::StoreError::Invalid(_))) => {
            let reason = format!("invalid_capture_plan: {error}");
            tracing::error!(%error,job_id=?unit.job_id,"持久采集计划无效，终止单元");
            if let Some(job_id) = unit.job_id.as_deref() {
                let ledger_id = unit.row.file.file_id.to_string();
                let now = mgr.clock.lock().now_ms();
                if let Err(store_error) = mgr.store.library_write(|db| {
                    db.fail_probe_stage_for_unit_or_lease(
                        job_id,
                        &ledger_id,
                        "invalid_capture_plan",
                        &reason,
                        now,
                    )
                }) {
                    if super::store_access::is_busy(&store_error) {
                        return super::stages::FingerprintRunOutcome::Retry;
                    }
                    tracing::warn!(%store_error, job_id, ledger_id, "终止无效采集计划关联阶段失败");
                }
            }
            return super::stages::FingerprintRunOutcome::Failed {
                error_kind: "invalid_capture_plan".into(),
                error: reason,
            };
        }
        Err(error) => {
            tracing::warn!(%error,"无法持久化采集策略，保留单元");
            return super::stages::FingerprintRunOutcome::Retry;
        }
    };

    if plan.sampling_mode == "adaptive" && unit.kind == MediaKind::Tv {
        return super::analysis::capture_target(mgr, unit, &plan, control).await;
    }

    let path = PathBuf::from(&unit.row.file.path);
    let outcome = probe_fingerprint_and_store_detailed(
        mgr,
        unit,
        path,
        plan.policy.full_window_duration_secs,
        work.media_duration_ms,
        work.source_version.clone(),
        unit.marker_refresh_id.is_some(),
        unit.reuse_fingerprint_cache,
        control,
    )
    .await;

    super::stages::log_fingerprint_outcome(unit, started_at, &outcome);
    outcome
}

pub(super) fn fingerprint_duration_for_store(
    store: &crate::Store,
    library_id: &str,
    kind: MediaKind,
    explicit_refresh: bool,
) -> Result<Option<u32>, store::StoreError> {
    let configured = store.get_library(library_id)?.is_some_and(|library| {
        explicit_refresh || (library.detect_intros && library.enable_fingerprint)
    });
    let available = store.library_accepts_work(library_id)?;
    let enabled = kind == MediaKind::Tv && configured && available;
    if !enabled {
        return Ok(None);
    }
    Ok(Some(
        store
            .get_scrape_config()?
            .effective
            .fingerprint_duration_secs,
    ))
}

pub(super) async fn probe_fingerprint_and_store_detailed(
    mgr: &ProbeManager,
    unit: &ProbeUnit,
    fp_path: PathBuf,
    duration_secs: u32,
    media_duration_ms: Option<i64>,
    source_version: String,
    require_complete_markers: bool,
    allow_cache_reuse: bool,
    control: &marker::WorkControl,
) -> super::stages::FingerprintRunOutcome {
    let ledger_id = unit.row.file.file_id.to_string();
    let started = Instant::now();
    let ctx = match full_dual::resolve_full_window_context(
        mgr,
        unit,
        &ledger_id,
        duration_secs,
        media_duration_ms,
        &source_version,
        allow_cache_reuse,
    ) {
        Ok(ctx) => ctx,
        Err(outcome) => return outcome,
    };
    let intro_hit = ctx.hits.intro.is_some();
    let outro_hit = ctx.outro_expected && ctx.hits.outro.is_some();
    let missing_stages: Vec<_> =
        super::policy::required_capture_stages(!intro_hit, ctx.outro_expected && !outro_hit)
            .collect();
    if missing_stages.is_empty() {
        return full_dual::finish_all_cached_full_window(
            mgr, unit, &ledger_id, &ctx, intro_hit, outro_hit,
        );
    }
    full_dual::dispatch_full_window_capture(
        mgr,
        unit,
        &fp_path,
        duration_secs,
        media_duration_ms,
        source_version,
        require_complete_markers,
        control,
        started,
        &ledger_id,
        ctx,
        intro_hit,
        outro_hit,
        &missing_stages,
    )
    .await
}

fn precheck_capture_stages(
    mgr: &ProbeManager,
    job_id: &str,
    ledger_id: &str,
    stage_key: &str,
    stages: &[store::ProbeStage],
) -> Result<Vec<store::ProbeStage>, super::stages::FingerprintRunOutcome> {
    let precheck_now = mgr.clock.lock().now_ms();
    let mut intro_gate = None;
    let mut outro_gate = None;
    let mut gates = Vec::with_capacity(stages.len());
    for &stage in stages {
        let gate = match mgr.store.capture_stage_block(
            job_id,
            ledger_id,
            stage_key,
            std::slice::from_ref(&stage),
            precheck_now,
        ) {
            Ok(None | Some(store::CaptureStageClaim::Claimed)) => {
                super::policy::StageGate::Runnable
            }
            Ok(Some(store::CaptureStageClaim::Deferred)) => {
                super::policy::StageGate::Waiting(precheck_now)
            }
            Ok(Some(store::CaptureStageClaim::Exhausted)) => super::policy::StageGate::Exhausted,
            Ok(Some(store::CaptureStageClaim::OwnershipLost)) => {
                return Err(super::stages::FingerprintRunOutcome::Cancelled {
                    reason: "capture stage ownership lost".into(),
                });
            }
            Err(error) => {
                tracing::warn!(%error, ledger_id, "声纹阶段准入预检失败，保留单元等待重试");
                return Err(super::stages::FingerprintRunOutcome::Retry);
            }
        };
        match stage {
            store::ProbeStage::Intro => intro_gate = Some(gate),
            store::ProbeStage::Outro => outro_gate = Some(gate),
            store::ProbeStage::Metadata => {}
        }
        gates.push(gate);
    }
    match super::policy::reduce_stage_gates(gates) {
        super::policy::StageGate::Waiting(_) => {
            Err(super::stages::FingerprintRunOutcome::Cancelled {
                reason: "capture_stage_deferred: retry backoff active".into(),
            })
        }
        super::policy::StageGate::Exhausted => {
            Err(super::stages::FingerprintRunOutcome::Cancelled {
                reason: "capture_stage_exhausted: retry budget exhausted".into(),
            })
        }
        super::policy::StageGate::Runnable => {
            let runnable = super::policy::runnable_capture_kinds(intro_gate, outro_gate);
            if runnable.is_empty() {
                Err(super::stages::FingerprintRunOutcome::Cancelled {
                    reason: "capture_stage_exhausted: retry budget exhausted".into(),
                })
            } else {
                Ok(runnable)
            }
        }
    }
}

fn map_stage_store_error(
    ledger_id: &str,
    error: store::StoreError,
    cancel_on_ownership_lost: bool,
) -> super::stages::FingerprintRunOutcome {
    let message = error.to_string();
    if message.contains("capture_stage_deferred")
        || message.contains("capture_stage_exhausted")
        || (cancel_on_ownership_lost && message.contains("capture stage ownership lost"))
    {
        tracing::info!(%error, ledger_id, "声纹阶段处于退避、已耗尽或归属已变，取消本次单元而不新增失败");
        return super::stages::FingerprintRunOutcome::Cancelled { reason: message };
    }
    tracing::warn!(%error, ledger_id, "声纹阶段状态未保存，保留单元等待重试");
    super::stages::FingerprintRunOutcome::Retry
}

fn publish_captured_fingerprints(
    mgr: &ProbeManager,
    unit: &ProbeUnit,
    ledger_id: &str,
    cache: &store::FingerprintCacheEntry,
) -> Result<(), super::stages::FingerprintRunOutcome> {
    let publication = cache.prepare().and_then(|prepared| {
        crate::fingerprint_job::source::observe_source_distinguishing_unavailable(&unit.row)
            .map_err(crate::store::StoreError::Missing)
            .and_then(|()| {
                let selected = mgr.selected_audio_for_unit(unit);
                let expected_profile = crate::fingerprint_job::capture_profile_key(
                    &crate::fingerprint_job::profile_for_source(
                        cache.intro.metrics.source_facts.as_ref(),
                    ),
                );
                mgr.store.library_write(|store| {
                    super::markers::validate_active_unit(store, unit)?;
                    let current_source = crate::fingerprint_job::source_for_connection(
                        store,
                        &unit.row.file,
                        selected,
                    );
                    let current_profile = crate::fingerprint_job::capture_profile_key(
                        &crate::fingerprint_job::profile_for_source(current_source.as_ref()),
                    );
                    if current_profile != expected_profile {
                        return Err(store::StoreError::Protected(
                            "capture source profile changed before commit".into(),
                        ));
                    }
                    super::markers::validate_publication_rows(
                        store,
                        std::slice::from_ref(&unit.row),
                    )
                    .and_then(|()| {
                        store.put_fingerprint_cache_checked(
                            ledger_id,
                            Some(&unit.row.file.version),
                            &prepared,
                        )
                    })
                })
            })
    });
    if let Err(error) = publication {
        if let crate::store::StoreError::Missing(reason) = &error {
            if crate::fingerprint_job::source::is_source_unavailable(reason) {
                mgr.cancel_unit_or_rearm_auto(unit, "source_unavailable");
                return Err(super::stages::FingerprintRunOutcome::Cancelled {
                    reason: "source_unavailable".into(),
                });
            }
            if crate::fingerprint_job::source::is_file_deleted(reason) {
                mgr.cancel_unit(unit, "file_deleted");
                return Err(super::stages::FingerprintRunOutcome::Cancelled {
                    reason: "file_deleted".into(),
                });
            }
        }
        tracing::error!(%error, ledger_id, "【声纹】版本化指纹缓存持久化失败");
        if super::store_access::is_busy(&error) {
            return Err(super::stages::FingerprintRunOutcome::Retry);
        }
        return Err(super::stages::FingerprintRunOutcome::Failed {
            error_kind: "store_error".into(),
            error: error.to_string(),
        });
    }
    Ok(())
}

/// Publish stream facts pinned to the queued version. `Ok(false)`: a rescan replaced it.
pub(super) fn publish_probe_tracks(
    store: &store::LibraryConnection<'_>,
    unit: &ProbeUnit,
    source_version: &str,
    tracks: &library::Tracks,
    duration_ms: Option<i64>,
    now_ms: i64,
) -> Result<bool, crate::store::StoreError> {
    let expected = unit.row.file.version.clone();
    if expected.source_version != source_version {
        tracing::warn!(
            ledger_id = %unit.row.file.file_id,
            queued = %expected.source_version,
            probed = %source_version,
            "探测结果的来源版本与入队版本不一致，拒绝发布"
        );
        return Ok(false);
    }
    let (resolution, codec, hdr) = match tracks.video.as_ref() {
        Some(video) => (video.resolution(), video.codec.clone(), video.hdr()),
        None => (None, None, None),
    };
    let details = store::files::FileDetails {
        source_revision: expected.revision,
        source_version: expected.source_version.clone(),
        tracks_version: store::library_write::probe::CURRENT_TRACKS_VERSION,
        video_json: tracks
            .video
            .as_ref()
            .and_then(|video| serde_json::to_string(video).ok()),
        audio_json: serde_json::to_string(&tracks.audio)?,
        subtitle_json: serde_json::to_string(&tracks.subtitles)?,
        chapters_json: None,
        fingerprint_json: None,
        outro_fingerprint_json: None,
        format_duration_ms: duration_ms,
    };
    let publication = store::library_write::probe::ProbePublication {
        expected: &expected,
        tracks_version: store::library_write::probe::CURRENT_TRACKS_VERSION,
        resolution: resolution.as_deref(),
        codec: codec.as_deref(),
        hdr: if tracks.video.is_some() {
            store::library_write::probe::Observed::Value(hdr.as_deref())
        } else {
            store::library_write::probe::Observed::NotObserved
        },
        duration_ms,
        details: Some(&details),
    };
    store.publish_probe_result_for_unit(unit.job_id.as_deref(), &unit.row, &publication, now_ms)
}
