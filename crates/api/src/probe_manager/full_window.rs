//! Shared per-kind full-window evidence selection and validation.
//!
//! Used by admission (`policy.rs`), execution (`probe.rs`), handoff
//! (`analysis.rs`), and analysis input assembly (`analysis/inputs.rs`) so all
//! four phases agree on exact windows, profiles, source facts, and reuse rules.

use crate::fingerprint_job::{
    adaptive, cache_entry_matches, capture_profile_key, expected_outro_window,
    fingerprint_cache_key_with_profile, profile_for_source, reusable_capture,
};
use marker::{CaptureSourceFacts, CapturedFingerprint, EpisodeEvidence, SampleWindow, SegmentKind};
use store::{
    FingerprintCacheEntry, FingerprintSampleQuery, Store, StoreError, StoredFingerprintSample,
};

#[derive(Clone, Debug)]
pub(in crate::probe_manager) enum FullWindowSource {
    Cache {
        file_id: String,
        capture: CapturedFingerprint,
        cache_key: String,
    },
    Sample {
        sample: StoredFingerprintSample,
        capture: CapturedFingerprint,
    },
}

impl FullWindowSource {
    pub(in crate::probe_manager) fn guard_id(&self) -> String {
        match self {
            Self::Cache { file_id, .. } => format!("cache:{file_id}"),
            Self::Sample { sample, .. } => format!("sample:{}", sample.sample_id),
        }
    }

    pub(in crate::probe_manager) fn capture(&self) -> &CapturedFingerprint {
        match self {
            Self::Cache { capture, .. } | Self::Sample { capture, .. } => capture,
        }
    }

    pub(in crate::probe_manager) fn into_evidence(
        self,
        ledger_id: &str,
        episode: u32,
        source_version: &str,
        kind: SegmentKind,
        duration_ms: Option<i64>,
    ) -> EpisodeEvidence {
        match self {
            Self::Cache {
                capture, cache_key, ..
            } => EpisodeEvidence {
                sample_id: format!("{ledger_id}:{kind:?}"),
                ledger_id: ledger_id.to_owned(),
                episode,
                source_version: source_version.to_owned(),
                capture_profile_key: cache_key,
                kind,
                capture,
                duration_ms,
            },
            Self::Sample { sample, capture } => EpisodeEvidence {
                sample_id: sample.sample_id,
                ledger_id: sample.ledger_id,
                episode,
                source_version: sample.source_version,
                capture_profile_key: sample.capture_profile_key,
                kind,
                capture,
                duration_ms,
            },
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(in crate::probe_manager) struct FullWindowHits {
    pub intro: Option<FullWindowSource>,
    pub outro: Option<FullWindowSource>,
}

impl FullWindowHits {
    pub(in crate::probe_manager) fn guard_ids(&self) -> Vec<String> {
        let mut ids = Vec::new();
        for hit in [&self.intro, &self.outro].into_iter().flatten() {
            let id = hit.guard_id();
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids.sort();
        ids
    }
}

pub(in crate::probe_manager) fn expected_window_for_kind(
    kind: SegmentKind,
    media_duration_ms: Option<i64>,
    sample_duration_secs: u32,
) -> Option<SampleWindow> {
    match kind {
        SegmentKind::Intro => Some(SampleWindow::new(0, i64::from(sample_duration_secs) * 1000)),
        SegmentKind::Outro => expected_outro_window(media_duration_ms, sample_duration_secs),
    }
}

fn kind_name(kind: SegmentKind) -> &'static str {
    match kind {
        SegmentKind::Intro => "intro",
        SegmentKind::Outro => "outro",
    }
}

fn is_preferred_job(captured_job_id: Option<&str>, preferred_job_id: Option<&str>) -> bool {
    preferred_job_id
        .filter(|id| !id.is_empty())
        .is_some_and(|preferred| captured_job_id == Some(preferred))
}

#[allow(clippy::too_many_arguments)]
fn select_kind(
    file_id: &str,
    source_version: &str,
    sample_duration_secs: u32,
    media_duration_ms: Option<i64>,
    expected_source: Option<&CaptureSourceFacts>,
    profile_key: &str,
    expected_cache_key: &str,
    cache: Option<&FingerprintCacheEntry>,
    samples: &[StoredFingerprintSample],
    kind: SegmentKind,
    allow_cache_reuse: bool,
    preferred_job_id: Option<&str>,
) -> Option<FullWindowSource> {
    let source = expected_source?;
    let window = expected_window_for_kind(kind, media_duration_ms, sample_duration_secs)?;
    let kind_str = kind_name(kind);

    let mut same_job_sample = None;
    let mut any_sample = None;
    for sample in samples {
        if sample.source_version != source_version
            || sample.kind != kind_str
            || sample.capture_profile_key != profile_key
            || sample.window_start_ms != window.start_ms
            || sample.window_end_ms != window.end_ms
        {
            continue;
        }
        let capture =
            adaptive::stored_sample_to_evidence(sample, 0, kind, media_duration_ms).capture;
        if !reusable_capture(&capture, profile_key, &window, Some(source)) {
            continue;
        }
        let candidate = FullWindowSource::Sample {
            sample: sample.clone(),
            capture,
        };
        if is_preferred_job(Some(sample.captured_job_id.as_str()), preferred_job_id) {
            same_job_sample = Some(candidate);
            break;
        }
        if any_sample.is_none() {
            any_sample = Some(candidate);
        }
    }
    if same_job_sample.is_some() {
        return same_job_sample;
    }

    let valid_cache = cache
        .filter(|entry| cache_entry_matches(entry, expected_cache_key, sample_duration_secs))
        .and_then(|entry| {
            let capture = match kind {
                SegmentKind::Intro => &entry.intro,
                SegmentKind::Outro => entry.outro.as_ref()?,
            };
            reusable_capture(capture, profile_key, &window, Some(source)).then(|| {
                FullWindowSource::Cache {
                    file_id: file_id.to_owned(),
                    capture: capture.clone(),
                    cache_key: entry.cache_key.clone(),
                }
            })
        });
    if let Some(hit) = valid_cache.as_ref()
        && is_preferred_job(
            hit.capture().metrics.captured_job_id.as_deref(),
            preferred_job_id,
        )
    {
        return valid_cache;
    }
    if !allow_cache_reuse {
        return None;
    }
    any_sample.or(valid_cache)
}

#[allow(clippy::too_many_arguments)]
pub(in crate::probe_manager) fn select_from_records(
    file_id: &str,
    source_version: &str,
    sample_duration_secs: u32,
    media_duration_ms: Option<i64>,
    expected_source: Option<&CaptureSourceFacts>,
    cache: Option<&FingerprintCacheEntry>,
    samples: &[StoredFingerprintSample],
    allow_cache_reuse: bool,
    preferred_job_id: Option<&str>,
) -> FullWindowHits {
    let profile = profile_for_source(expected_source);
    let profile_key = capture_profile_key(&profile);
    let expected_cache_key = fingerprint_cache_key_with_profile(
        source_version,
        sample_duration_secs,
        media_duration_ms,
        &profile,
    );
    let pick = |kind| {
        select_kind(
            file_id,
            source_version,
            sample_duration_secs,
            media_duration_ms,
            expected_source,
            &profile_key,
            &expected_cache_key,
            cache,
            samples,
            kind,
            allow_cache_reuse,
            preferred_job_id,
        )
    };
    FullWindowHits {
        intro: pick(SegmentKind::Intro),
        outro: pick(SegmentKind::Outro),
    }
}

#[allow(clippy::too_many_arguments)]
pub(in crate::probe_manager) fn resolve_for_capture(
    store: &Store,
    ledger_id: &str,
    source_version: &str,
    sample_duration_secs: u32,
    media_duration_ms: Option<i64>,
    expected_source: Option<&CaptureSourceFacts>,
    cached: Option<&FingerprintCacheEntry>,
    allow_cache_reuse: bool,
    current_job_id: Option<&str>,
) -> Result<FullWindowHits, StoreError> {
    let profile_key = capture_profile_key(&profile_for_source(expected_source));
    let mut samples = Vec::new();
    if expected_source.is_some() {
        for kind in [SegmentKind::Intro, SegmentKind::Outro] {
            let Some(window) =
                expected_window_for_kind(kind, media_duration_ms, sample_duration_secs)
            else {
                continue;
            };
            let query = FingerprintSampleQuery {
                ledger_id: ledger_id.to_owned(),
                source_version: source_version.to_owned(),
                capture_profile_key: profile_key.clone(),
                kind: kind_name(kind).to_owned(),
                window_start_ms: window.start_ms,
                window_end_ms: window.end_ms,
                captured_job_id: None,
            };
            samples.extend(store.find_covering_fingerprint_samples(&query)?);
        }
        // Prefer most recent captures first when selecting among equally valid samples.
        samples.sort_by(|a, b| {
            b.captured_at_ms
                .cmp(&a.captured_at_ms)
                .then_with(|| b.sample_id.cmp(&a.sample_id))
        });
    }
    Ok(select_from_records(
        ledger_id,
        source_version,
        sample_duration_secs,
        media_duration_ms,
        expected_source,
        cached,
        &samples,
        allow_cache_reuse,
        current_job_id,
    ))
}
