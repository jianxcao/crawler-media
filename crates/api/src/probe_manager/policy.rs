use crate::scrape_store::ScrapeStoreExt;
use domain::MediaKind;
use std::path::Path;
use store::Store;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeRequestOrigin {
    Filesystem,
    Detail,
    Playback,
    BackgroundRetry,
    ManualRetry,
    ManualRefresh,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeRequestResult {
    Complete,
    Queued { job_id: String },
    AlreadyRunning,
    Waiting { next_retry_at_ms: i64 },
    Exhausted,
    Disabled,
    Cancelled,
}

/// Evaluates whether a library allows automatic intro/outro detection and fingerprinting.
pub fn is_fingerprint_enabled_for_path(store: &Store, path: &Path, kind: MediaKind) -> bool {
    if kind != MediaKind::Tv {
        return false;
    }
    matching_library(store, path, kind)
        .is_some_and(|library| library.detect_intros && library.enable_fingerprint)
}

/// Evaluates whether marker detection (the master switch) is enabled.
pub fn is_marker_detection_enabled_for_path(store: &Store, path: &Path, kind: MediaKind) -> bool {
    if kind != MediaKind::Tv {
        return false;
    }
    matching_library(store, path, kind).is_none_or(|library| library.detect_intros)
}

/// Direct HTTP requests can be frequent. Playback needs only a current
/// stream cache and the metadata retry gate, never fingerprint reads.
pub(super) fn assess_playback_metadata(
    store: &Store,
    row: &domain::FileCoverage,
    now_ms: i64,
    source_version: &str,
) -> (bool, ProbeRequestResult) {
    let ledger_id = row.file.file_id.to_string();
    let metadata_valid = has_current_metadata(
        store
            .get_media_info_cache_version(&ledger_id)
            .ok()
            .flatten()
            .as_ref(),
        source_version,
    );
    let retry = retry_gate(
        store,
        ProbeRequestOrigin::Playback,
        &ledger_id,
        source_version,
        "",
        metadata_valid,
        false,
        false,
        false,
        now_ms,
    );
    (metadata_valid, retry)
}

fn has_current_metadata(version: Option<&store::MediaInfoCacheVersion>, source: &str) -> bool {
    version.is_some_and(|version| {
        version.source_version == source
            && version
                .format_duration_ms
                .is_some_and(|duration| duration > 0)
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum AudioAvailability {
    Ready(marker::CaptureSourceFacts),
    ConfirmedSilent,
    TemporarilyUnavailable,
}

impl AudioAvailability {
    fn ready_source(&self) -> Option<marker::CaptureSourceFacts> {
        match self {
            Self::Ready(facts) => Some(facts.clone()),
            Self::ConfirmedSilent | Self::TemporarilyUnavailable => None,
        }
    }
}

pub(super) struct ProbeNeed {
    pub kind: MediaKind,
    pub fingerprint_enabled: bool,
    pub metadata_valid: bool,
    pub intro_missing: bool,
    pub outro_missing: bool,
    pub media_duration_ms: Option<i64>,
    pub source_version: String,
    pub sample_duration_secs: u32,
    pub sampling_mode: String,
    pub profile_key: String,
    pub expected_source: Option<marker::CaptureSourceFacts>,
    pub audio_availability: AudioAvailability,
    pub metadata_read_failed: bool,
    pub source_read_failed: bool,
    pub cache_read_failed: bool,
    pub sampling_config_read_failed: bool,
    /// The authoritative current probe context (FileVersion token, sample
    /// profile/algorithm, effective media duration).
    pub context_key: String,
    pub retry: ProbeRequestResult,
}

pub(super) fn assess_probe_need(
    store: &Store,
    row: &domain::FileCoverage,
    origin: ProbeRequestOrigin,
    now_ms: i64,
    source_version: String,
) -> ProbeNeed {
    assess_probe_need_selected(store, row, origin, now_ms, source_version, true, None)
}

pub(super) fn assess_probe_need_selected(
    store: &Store,
    row: &domain::FileCoverage,
    origin: ProbeRequestOrigin,
    now_ms: i64,
    source_version: String,
    fingerprint_allowed: bool,
    selected_audio: Option<u32>,
) -> ProbeNeed {
    let file = &row.file;
    let ledger_id = file.file_id.to_string();
    let kind = store
        .get_media(file.media_id)
        .ok()
        .flatten()
        .map(|media| media.kind)
        .unwrap_or(MediaKind::Movie);
    let path = file.path.as_path();
    let fingerprint_enabled = fingerprint_allowed
        && is_fingerprint_enabled_for_path(store, path, kind)
        && super::require_single_unit(row).is_ok();
    let (sampling_mode, sample_duration_secs, sampling_config_read_failed) =
        match sample_config(store) {
            Ok((mode, secs)) => (mode, secs, false),
            Err(error) => {
                tracing::warn!(%error, ledger_id, "读取采样配置失败，暂缓声纹探测与阶段退役");
                ("full_window".to_string(), 180, true)
            }
        };
    let (cached_meta, metadata_read_failed) = match store.get_media_info_cache_version(&ledger_id) {
        Ok(meta) => (meta, false),
        Err(error) => {
            tracing::warn!(%error, ledger_id, "读取媒体信息缓存版本失败，暂缓退役旧阶段");
            (None, true)
        }
    };
    let metadata_valid = has_current_metadata(cached_meta.as_ref(), &source_version);
    let media_duration_ms = cached_meta
        .as_ref()
        .and_then(|version| version.format_duration_ms);
    let (audio_availability, source_read_failed) = resolve_audio_availability(
        store,
        &ledger_id,
        cached_meta.as_ref(),
        &file.version.source_version,
        selected_audio,
    );
    let source_facts = audio_availability.ready_source();
    let profile = crate::fingerprint_job::profile_for_source(source_facts.as_ref());
    let profile_key = crate::fingerprint_job::capture_profile_key(&profile);
    let expected_key = crate::fingerprint_job::fingerprint_cache_key_with_profile(
        &file.version.source_version,
        sample_duration_secs,
        media_duration_ms,
        &profile,
    );
    let expected_outro =
        crate::fingerprint_job::expected_outro_window(media_duration_ms, sample_duration_secs);
    let (intro_missing, outro_missing, cache_read_failed) = resolve_capture_missing_stages(
        store,
        row,
        &ledger_id,
        sampling_config_read_failed,
        fingerprint_enabled,
        metadata_valid,
        &source_version,
        media_duration_ms,
        sample_duration_secs,
        &sampling_mode,
        &profile_key,
        &audio_availability,
        expected_outro,
    );
    let defer_for_capture =
        cache_read_failed || (sampling_config_read_failed && metadata_valid && fingerprint_enabled);
    let retry = if defer_for_capture {
        ProbeRequestResult::Waiting {
            next_retry_at_ms: now_ms,
        }
    } else {
        retry_gate(
            store,
            origin,
            &ledger_id,
            &source_version,
            &expected_key,
            metadata_valid,
            fingerprint_enabled,
            intro_missing,
            outro_missing,
            now_ms,
        )
    };
    ProbeNeed {
        kind,
        fingerprint_enabled,
        metadata_valid,
        intro_missing,
        outro_missing,
        media_duration_ms,
        source_version,
        sample_duration_secs,
        sampling_mode,
        profile_key,
        expected_source: source_facts,
        audio_availability,
        metadata_read_failed,
        source_read_failed,
        cache_read_failed,
        sampling_config_read_failed,
        context_key: expected_key,
        retry,
    }
}

pub(super) fn audio_availability_for_file(
    store: &Store,
    file: &domain::LibraryFile,
    selected_audio: Option<u32>,
) -> Result<AudioAvailability, store::StoreError> {
    let ledger_id = file.file_id.to_string();
    let Some(version) = store.get_media_info_cache_version(&ledger_id)? else {
        return Ok(AudioAvailability::TemporarilyUnavailable);
    };
    if version.source_version != file.version.source_version
        || !version.format_duration_ms.is_some_and(|d| d > 0)
    {
        return Ok(AudioAvailability::TemporarilyUnavailable);
    }
    let Some(tracks) = store.get_file_meta(&ledger_id)? else {
        return Ok(AudioAvailability::TemporarilyUnavailable);
    };
    if tracks.video.is_some() && tracks.audio.is_empty() {
        return Ok(AudioAvailability::ConfirmedSilent);
    }
    Ok(match library::capture_source(&tracks, selected_audio) {
        Ok(facts) => AudioAvailability::Ready(facts),
        Err(_) => AudioAvailability::TemporarilyUnavailable,
    })
}

fn resolve_audio_availability(
    store: &Store,
    ledger_id: &str,
    cached_meta: Option<&store::MediaInfoCacheVersion>,
    file_source_version: &str,
    selected_audio: Option<u32>,
) -> (AudioAvailability, bool) {
    if !cached_meta.is_some_and(|version| {
        version.source_version == file_source_version
            && version.format_duration_ms.is_some_and(|d| d > 0)
    }) {
        return (AudioAvailability::TemporarilyUnavailable, false);
    }
    match store.get_file_meta(ledger_id) {
        Ok(Some(tracks)) if tracks.video.is_some() && tracks.audio.is_empty() => {
            (AudioAvailability::ConfirmedSilent, false)
        }
        Ok(Some(tracks)) => match library::capture_source(&tracks, selected_audio) {
            Ok(facts) => (AudioAvailability::Ready(facts), false),
            Err(_) => (AudioAvailability::TemporarilyUnavailable, false),
        },
        Ok(None) => (AudioAvailability::TemporarilyUnavailable, false),
        Err(error) => {
            tracing::warn!(%error, ledger_id, "读取音轨元数据失败，保留待办阶段");
            (AudioAvailability::TemporarilyUnavailable, true)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_capture_missing_stages(
    store: &Store,
    row: &domain::FileCoverage,
    ledger_id: &str,
    sampling_config_read_failed: bool,
    fingerprint_enabled: bool,
    metadata_valid: bool,
    source_version: &str,
    media_duration_ms: Option<i64>,
    sample_duration_secs: u32,
    sampling_mode: &str,
    profile_key: &str,
    audio_availability: &AudioAvailability,
    expected_outro: Option<marker::SampleWindow>,
) -> (bool, bool, bool) {
    if matches!(audio_availability, AudioAvailability::ConfirmedSilent) {
        return (false, false, false);
    }
    let source_facts = match audio_availability {
        AudioAvailability::Ready(facts) => Some(facts),
        AudioAvailability::ConfirmedSilent | AudioAvailability::TemporarilyUnavailable => None,
    };
    let outro_present = expected_outro.is_some();
    if sampling_config_read_failed {
        // Placeholder sampling settings must never be used to read caches or claim coverage.
        return (
            fingerprint_enabled,
            fingerprint_enabled && outro_present,
            false,
        );
    }
    if fingerprint_enabled && metadata_valid {
        let expectation = CaptureExpectation {
            source_version,
            media_duration_ms,
            sample_duration_secs,
            sampling_mode,
            profile_key,
            expected_source: source_facts,
            expected_outro,
        };
        return match capture_missing_stages(store, row, &expectation) {
            Ok((intro, outro)) => (intro, outro, false),
            Err(error) => {
                tracing::warn!(%error, ledger_id, "读取指纹缓存失败，暂缓探测入队");
                (true, outro_present, true)
            }
        };
    }
    if fingerprint_enabled {
        // Isolate metadata repair from corrupt fingerprint caches while
        // preserving fingerprint intent for reassessment after metadata succeeds.
        (true, outro_present, false)
    } else {
        (false, false, false)
    }
}

pub(super) fn target_window_covered(
    store: &Store,
    row: &domain::FileCoverage,
    need: &ProbeNeed,
    stage: store::ProbeStage,
    target: &store::ProbeRetryTarget,
) -> Result<bool, store::StoreError> {
    let kind = match stage {
        store::ProbeStage::Intro => marker::SegmentKind::Intro,
        store::ProbeStage::Outro => marker::SegmentKind::Outro,
        store::ProbeStage::Metadata => return Ok(need.metadata_valid),
    };
    let Some(expected_source) = need.expected_source.as_ref() else {
        return Ok(false);
    };
    let window = marker::SampleWindow::new(target.window_start_ms, target.window_end_ms);
    if target.sampling_mode == "adaptive" {
        let request = crate::fingerprint_job::adaptive::EpisodeCaptureRequest {
            job_id: String::new(),
            row: row.clone(),
            source_version: need.source_version.clone(),
            media_duration_ms: need.media_duration_ms,
            audio_stream_index: Some(expected_source.audio_stream_index),
            capture_profile_key: need.profile_key.clone(),
            policy: marker::SamplingPolicy {
                full_window_duration_secs: need.sample_duration_secs,
                max_windows_per_kind: 3,
                ..marker::SamplingPolicy::default()
            },
            capture_policy: crate::fingerprint_job::adaptive::CapturePolicy::ReuseValid,
            templates: Default::default(),
            cost_summary: Default::default(),
        };
        return Ok(
            crate::fingerprint_job::adaptive::cache::select_reusable_capture(
                store,
                &request,
                kind,
                &window,
                Some(300_000),
                Some(expected_source),
            )?
            .is_some(),
        );
    }
    let ledger_id = row.file.file_id.to_string();
    let cached = store.get_fingerprint_cache(&ledger_id)?;
    let full_covered = cached
        .as_ref()
        .filter(|entry| {
            crate::fingerprint_job::cache_entry_matches(
                entry,
                &need.context_key,
                need.sample_duration_secs,
            )
        })
        .is_some_and(|entry| {
            let capture = match kind {
                marker::SegmentKind::Intro => Some(&entry.intro),
                marker::SegmentKind::Outro => entry.outro.as_ref(),
            };
            capture.is_some_and(|c| {
                c.window.start_ms <= window.start_ms
                    && c.window.end_ms >= window.end_ms
                    && crate::fingerprint_job::reusable_capture(
                        c,
                        &need.profile_key,
                        &c.window,
                        Some(expected_source),
                    )
            })
        });
    Ok(full_covered)
}

pub(super) fn sample_config(store: &Store) -> Result<(String, u32), store::StoreError> {
    store.get_scrape_config().map(|config| {
        let mode = config.effective.fingerprint_sampling_mode;
        let secs = if mode == "adaptive" {
            marker::SamplingPolicy::default().full_window_duration_secs
        } else {
            config.effective.fingerprint_duration_secs
        };
        (mode, secs)
    })
}

pub(super) struct CaptureExpectation<'a> {
    pub source_version: &'a str,
    pub media_duration_ms: Option<i64>,
    pub sample_duration_secs: u32,
    pub sampling_mode: &'a str,
    pub profile_key: &'a str,
    pub expected_source: Option<&'a marker::CaptureSourceFacts>,
    pub expected_outro: Option<marker::SampleWindow>,
}

pub(super) fn capture_missing_stages(
    store: &Store,
    row: &domain::FileCoverage,
    expected: &CaptureExpectation<'_>,
) -> Result<(bool, bool), store::StoreError> {
    let ledger_id = row.file.file_id.to_string();
    let outro_expected = expected.expected_outro.is_some();
    let adaptive = expected.sampling_mode == "adaptive";
    if !adaptive {
        let cached = store.get_fingerprint_cache(&ledger_id)?;
        let hits = super::full_window::resolve_for_capture(
            store,
            &ledger_id,
            expected.source_version,
            expected.sample_duration_secs,
            expected.media_duration_ms,
            expected.expected_source,
            cached.as_ref(),
            true,
            None,
        )?;
        return Ok((hits.intro.is_none(), outro_expected && hits.outro.is_none()));
    }
    adaptive_missing_stages(
        store,
        row,
        expected.source_version,
        expected.media_duration_ms,
        expected.sample_duration_secs,
        expected.expected_source,
        expected.profile_key,
        outro_expected,
    )
}

#[allow(clippy::too_many_arguments)]
fn adaptive_missing_stages(
    store: &Store,
    row: &domain::FileCoverage,
    source_version: &str,
    media_duration_ms: Option<i64>,
    sample_duration_secs: u32,
    expected_source: Option<&marker::CaptureSourceFacts>,
    capture_profile_key: &str,
    outro_expected: bool,
) -> Result<(bool, bool), store::StoreError> {
    let Ok((_, episode)) = super::require_episode_coordinates(row) else {
        return Ok((true, outro_expected));
    };
    let Some(duration_ms) = media_duration_ms.filter(|d| *d > 0) else {
        return Ok((true, outro_expected));
    };
    let policy = marker::SamplingPolicy {
        full_window_duration_secs: sample_duration_secs,
        max_windows_per_kind: 3,
        ..marker::SamplingPolicy::default()
    };
    let request = crate::fingerprint_job::adaptive::EpisodeCaptureRequest {
        job_id: String::new(),
        row: row.clone(),
        source_version: source_version.to_string(),
        media_duration_ms: Some(duration_ms),
        audio_stream_index: expected_source.map(|s| s.audio_stream_index),
        capture_profile_key: capture_profile_key.to_string(),
        policy: policy.clone(),
        capture_policy: crate::fingerprint_job::adaptive::CapturePolicy::ReuseValid,
        templates: Default::default(),
        cost_summary: Default::default(),
    };
    let descriptor = marker::adaptive::EpisodeDescriptor {
        ledger_id: row.file.file_id.to_string(),
        episode,
        source_version: source_version.to_string(),
        duration_ms,
    };
    let has_sample = |kind: marker::SegmentKind| -> Result<bool, store::StoreError> {
        let decision = marker::adaptive::plan_episode_window(
            &descriptor,
            kind,
            &request.templates,
            &policy,
            &request.cost_summary,
        );
        let window = match decision {
            marker::adaptive::WindowDecision::Full { window, .. }
            | marker::adaptive::WindowDecision::Verify { window, .. } => window,
        };
        Ok(
            crate::fingerprint_job::adaptive::cache::select_reusable_capture(
                store,
                &request,
                kind,
                &window,
                Some(300_000),
                expected_source,
            )?
            .is_some(),
        )
    };
    let intro_missing = !has_sample(marker::SegmentKind::Intro)?;
    let outro_missing = outro_expected && !has_sample(marker::SegmentKind::Outro)?;
    Ok((intro_missing, outro_missing))
}

#[allow(clippy::too_many_arguments)]
fn retry_gate(
    store: &Store,
    origin: ProbeRequestOrigin,
    ledger_id: &str,
    source_version: &str,
    context_key: &str,
    metadata_valid: bool,
    fingerprint_enabled: bool,
    intro_missing: bool,
    outro_missing: bool,
    now_ms: i64,
) -> ProbeRequestResult {
    match store.ledger_is_missing(ledger_id) {
        Ok(true) => return ProbeRequestResult::Cancelled,
        Ok(false) => {}
        Err(error) => {
            tracing::error!(%error, ledger_id, "读取探测源文件缺失标记失败，暂停入队");
            return ProbeRequestResult::Cancelled;
        }
    }
    if store
        .active_probe_unit_for_ledger(ledger_id)
        .ok()
        .flatten()
        .is_some()
    {
        return ProbeRequestResult::AlreadyRunning;
    }
    let manual = matches!(
        origin,
        ProbeRequestOrigin::ManualRetry | ProbeRequestOrigin::ManualRefresh
    );
    if manual {
        return ProbeRequestResult::Complete;
    }
    if !metadata_valid {
        return metadata_retry_gate(store, ledger_id, source_version, now_ms);
    }
    if !fingerprint_enabled {
        return ProbeRequestResult::Complete;
    }
    let gates = required_capture_stages(intro_missing, outro_missing).map(|stage| {
        let key = store::ProbeStageKey {
            ledger_id: ledger_id.to_string(),
            context_key: context_key.to_string(),
            stage,
        };
        failed_stage_gate_enum(store, &key, origin, now_ms)
    });
    match reduce_stage_gates(gates) {
        StageGate::Waiting(next_retry_at_ms) => ProbeRequestResult::Waiting { next_retry_at_ms },
        StageGate::Exhausted => ProbeRequestResult::Exhausted,
        StageGate::Runnable => ProbeRequestResult::Complete,
    }
}

pub(super) fn required_capture_stages(
    intro_missing: bool,
    outro_missing: bool,
) -> impl Iterator<Item = store::ProbeStage> {
    [
        (intro_missing, store::ProbeStage::Intro),
        (outro_missing, store::ProbeStage::Outro),
    ]
    .into_iter()
    .filter_map(|(needed, stage)| needed.then_some(stage))
}

pub(super) fn metadata_retry_gate(
    store: &Store,
    ledger_id: &str,
    source_version: &str,
    now_ms: i64,
) -> ProbeRequestResult {
    let key = store::ProbeStageKey {
        ledger_id: ledger_id.to_owned(),
        context_key: source_version.to_owned(),
        stage: store::ProbeStage::Metadata,
    };
    failed_stage_gate(store, &key, ProbeRequestOrigin::Detail, now_ms)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StageGate {
    Runnable,
    Waiting(i64),
    Exhausted,
}

pub(super) fn adaptive_attempts_exhausted(stage: &store::ProbeStageState) -> bool {
    if stage.error_kind.as_deref() == Some("sampling_limit") {
        return true;
    }
    if stage.key.stage == store::ProbeStage::Metadata {
        return false;
    }
    let Some(target) = stage.retry_target.as_ref() else {
        return false;
    };
    if target.sampling_mode != "adaptive" {
        return false;
    }
    let Ok(plan) = serde_json::from_str::<super::analysis::CapturePlan>(&target.sampling_plan_json)
    else {
        // Corrupt plans are terminated by the existing invalid_capture_plan path.
        return false;
    };
    let kind = match stage.key.stage {
        store::ProbeStage::Intro => marker::SegmentKind::Intro,
        store::ProbeStage::Outro => marker::SegmentKind::Outro,
        store::ProbeStage::Metadata => return false,
    };
    let search = plan.searches.iter().find(|s| s.kind == kind);
    let search_prior = search.map(|s| s.prior_attempts).unwrap_or(0);
    let search_budget_exhausted = search
        .and_then(|s| s.terminal_reason.as_deref())
        .is_some_and(super::analysis::is_budget_sampling_limit_reason);
    let window_limit = if kind == marker::SegmentKind::Outro {
        plan.policy.max_windows_per_kind.min(2)
    } else {
        plan.policy.max_windows_per_kind
    };
    let target_window = marker::SampleWindow::new(target.window_start_ms, target.window_end_ms);
    let window_budget_exhausted = search.is_some_and(|s| {
        let counted =
            s.consumed_windows.contains(&target_window) || s.windows.contains(&target_window);
        !counted && s.distinct_window_count() >= window_limit
    });
    search_budget_exhausted
        || window_budget_exhausted
        || target.prior_attempts.max(search_prior) >= plan.policy.max_attempts_per_kind
}

pub(super) fn capture_stage_gate(
    stage: &store::ProbeStageState,
    now_ms: i64,
    allow_due_target: bool,
) -> StageGate {
    if stage.status == store::ProbeStageStatus::NotApplicable
        && stage.error_kind.as_deref() == Some("sampling_limit")
    {
        return StageGate::Exhausted;
    }
    if stage.status != store::ProbeStageStatus::Failed {
        return StageGate::Runnable;
    }
    if stage.failure_count >= 5 || adaptive_attempts_exhausted(stage) {
        return StageGate::Exhausted;
    }
    if let Some(next_retry_at_ms) = stage.next_retry_at_ms
        && next_retry_at_ms > now_ms
    {
        return StageGate::Waiting(next_retry_at_ms);
    }
    if !allow_due_target && stage.retry_target.is_some() {
        return StageGate::Waiting(stage.next_retry_at_ms.unwrap_or(now_ms));
    }
    StageGate::Runnable
}

pub(super) fn runnable_capture_kinds(
    intro: Option<StageGate>,
    outro: Option<StageGate>,
) -> Vec<store::ProbeStage> {
    [
        (store::ProbeStage::Intro, intro),
        (store::ProbeStage::Outro, outro),
    ]
    .into_iter()
    .filter_map(|(stage, gate)| (gate == Some(StageGate::Runnable)).then_some(stage))
    .collect()
}

pub(super) fn reduce_stage_gates(gates: impl IntoIterator<Item = StageGate>) -> StageGate {
    let mut runnable = 0usize;
    let mut exhausted = 0usize;
    let mut waiting_until: Option<i64> = None;
    for gate in gates {
        match gate {
            StageGate::Waiting(ts) => {
                waiting_until = Some(waiting_until.map_or(ts, |prev| prev.max(ts)));
            }
            StageGate::Runnable => runnable += 1,
            StageGate::Exhausted => exhausted += 1,
        }
    }
    if let Some(ts) = waiting_until {
        StageGate::Waiting(ts)
    } else if runnable > 0 {
        StageGate::Runnable
    } else if exhausted > 0 {
        StageGate::Exhausted
    } else {
        StageGate::Runnable
    }
}

fn failed_stage_gate_enum(
    store: &Store,
    key: &store::ProbeStageKey,
    origin: ProbeRequestOrigin,
    now_ms: i64,
) -> StageGate {
    let Ok(Some(stage)) = store.get_probe_stage(key) else {
        return StageGate::Runnable;
    };
    let allow_due_target = origin == ProbeRequestOrigin::BackgroundRetry;
    capture_stage_gate(&stage, now_ms, allow_due_target)
}

fn failed_stage_gate(
    store: &Store,
    key: &store::ProbeStageKey,
    origin: ProbeRequestOrigin,
    now_ms: i64,
) -> ProbeRequestResult {
    match failed_stage_gate_enum(store, key, origin, now_ms) {
        StageGate::Exhausted => ProbeRequestResult::Exhausted,
        StageGate::Waiting(next_retry_at_ms) => ProbeRequestResult::Waiting { next_retry_at_ms },
        StageGate::Runnable => ProbeRequestResult::Complete,
    }
}

fn matching_library(store: &Store, path: &Path, kind: MediaKind) -> Option<store::Library> {
    let owner = store.library_owning_key(path, kind).ok().flatten()?;
    store.get_library(&owner).ok().flatten()
}
