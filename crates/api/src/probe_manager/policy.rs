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

pub(super) struct ProbeNeed {
    pub kind: MediaKind,
    pub fingerprint_enabled: bool,
    pub metadata_valid: bool,
    pub intro_missing: bool,
    pub outro_missing: bool,
    pub media_duration_ms: Option<i64>,
    pub source_version: String,
    pub sample_duration_secs: u32,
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
    let file = &row.file;
    let ledger_id = file.file_id.to_string();
    let kind = store
        .get_media(file.media_id)
        .ok()
        .flatten()
        .map(|media| media.kind)
        .unwrap_or(MediaKind::Movie);
    let path = file.path.as_path();
    let fingerprint_enabled = is_fingerprint_enabled_for_path(store, path, kind)
        && super::require_single_unit(row).is_ok();
    let sample_duration_secs = store
        .get_scrape_config()
        .ok()
        .map(|config| {
            if config.effective.fingerprint_sampling_mode == "adaptive" {
                marker::SamplingPolicy::default().full_window_duration_secs
            } else {
                config.effective.fingerprint_duration_secs
            }
        })
        .unwrap_or(180);
    let cached_meta = store
        .get_media_info_cache_version(&ledger_id)
        .ok()
        .flatten();
    let metadata_valid = has_current_metadata(cached_meta.as_ref(), &source_version);
    let media_duration_ms = cached_meta.and_then(|version| version.format_duration_ms);
    let outro_expected = media_duration_ms
        .filter(|duration| *duration > 0)
        .is_some_and(|duration| {
            duration / 1000 > i64::from(sample_duration_secs.saturating_add(30))
        });
    let expected_key =
        crate::fingerprint_job::key_for_file(store, file, sample_duration_secs, media_duration_ms);
    let cached = store.get_fingerprint_cache(&ledger_id).ok().flatten();
    let intro_missing = fingerprint_enabled
        && cached
            .as_ref()
            .is_none_or(|entry| entry.cache_key != expected_key || entry.intro.words.is_empty());
    let outro_missing = fingerprint_enabled
        && outro_expected
        && cached.as_ref().is_none_or(|entry| {
            entry.cache_key != expected_key
                || entry
                    .outro
                    .as_ref()
                    .is_none_or(|capture| capture.words.is_empty())
        });
    let retry = retry_gate(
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
    );
    ProbeNeed {
        kind,
        fingerprint_enabled,
        metadata_valid,
        intro_missing,
        outro_missing,
        media_duration_ms,
        source_version,
        sample_duration_secs,
        context_key: expected_key,
        retry,
    }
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
    if !fingerprint_enabled || !outro_missing || intro_missing {
        return ProbeRequestResult::Complete;
    }
    let key = store::ProbeStageKey {
        ledger_id: ledger_id.to_string(),
        context_key: context_key.to_string(),
        stage: store::ProbeStage::Outro,
    };
    failed_stage_gate(store, &key, now_ms)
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
    failed_stage_gate(store, &key, now_ms)
}

fn failed_stage_gate(store: &Store, key: &store::ProbeStageKey, now_ms: i64) -> ProbeRequestResult {
    let Ok(Some(stage)) = store.get_probe_stage(key) else {
        return ProbeRequestResult::Complete;
    };
    if stage.status != store::ProbeStageStatus::Failed {
        return ProbeRequestResult::Complete;
    }
    if stage.failure_count >= 5 {
        return ProbeRequestResult::Exhausted;
    }
    match stage.next_retry_at_ms {
        Some(next_retry_at_ms) if next_retry_at_ms > now_ms => {
            ProbeRequestResult::Waiting { next_retry_at_ms }
        }
        _ => ProbeRequestResult::Complete,
    }
}

fn matching_library(store: &Store, path: &Path, kind: MediaKind) -> Option<store::Library> {
    let owner = store.library_owning_key(path, kind).ok().flatten()?;
    store.get_library(&owner).ok().flatten()
}
