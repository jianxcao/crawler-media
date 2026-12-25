use marker::adaptive::{EpisodeEvidence, SegmentKind};
use marker::fingerprint::capture_types::{CaptureMetrics, CapturedFingerprint, SampleWindow};
use store::{FingerprintSampleQuery, Store, StoredFingerprintSample};

use super::types::{CapturePolicy, EpisodeCaptureRequest};
use crate::fingerprint_job::episode_number;

pub fn find_reusable_sample(
    store: &Store,
    request: &EpisodeCaptureRequest,
    kind: SegmentKind,
    window: &SampleWindow,
) -> Option<EpisodeEvidence> {
    find_reusable_sample_bounded(store, request, kind, window, None)
}

pub(crate) fn find_reusable_sample_bounded(
    store: &Store,
    request: &EpisodeCaptureRequest,
    kind: SegmentKind,
    window: &SampleWindow,
    max_window_ms: Option<i64>,
) -> Option<EpisodeEvidence> {
    let source = crate::fingerprint_job::source_for_file_selected(
        store,
        &request.row.file,
        request.audio_stream_index,
    )?;
    find_reusable_sample_bounded_with_source(
        store,
        request,
        kind,
        window,
        max_window_ms,
        Some(&source),
    )
    .ok()
    .flatten()
}

pub(crate) fn find_reusable_sample_bounded_with_source(
    store: &Store,
    request: &EpisodeCaptureRequest,
    kind: SegmentKind,
    window: &SampleWindow,
    max_window_ms: Option<i64>,
    expected_source: Option<&marker::CaptureSourceFacts>,
) -> Result<Option<EpisodeEvidence>, store::StoreError> {
    if request.capture_policy == CapturePolicy::Recapture && request.job_id.is_empty() {
        return Ok(None);
    }
    let Some(source) = expected_source else {
        return Ok(None);
    };
    let kind_str = match kind {
        SegmentKind::Intro => "intro",
        SegmentKind::Outro => "outro",
    };

    let query = FingerprintSampleQuery {
        ledger_id: request.row.file.file_id.to_string(),
        source_version: request.source_version.clone(),
        capture_profile_key: request.capture_profile_key.clone(),
        kind: kind_str.to_string(),
        window_start_ms: window.start_ms,
        window_end_ms: window.end_ms,
        captured_job_id: (request.capture_policy == CapturePolicy::Recapture)
            .then(|| request.job_id.clone()),
    };

    let mut samples = store.find_covering_fingerprint_samples(&query)?;
    if max_window_ms.is_some() {
        // A durable receipt from this job wins over unrelated global cache rows,
        // including a newer row with identical geometry after a process restart.
        samples.sort_by_key(|sample| {
            (
                sample.captured_job_id != request.job_id,
                sample.window_start_ms != window.start_ms || sample.window_end_ms != window.end_ms,
            )
        });
    }
    let Some(matched) = samples.into_iter().find(|s| {
        let capture = stored_sample_to_evidence(s, 0, kind, request.media_duration_ms).capture;
        // Reuse the actual enclosing window, never relabel its PCM as the requested subwindow.
        max_window_ms.is_none_or(|bound| s.window_end_ms - s.window_start_ms <= bound)
            && super::valid_adaptive_window(&capture.window, kind, request.media_duration_ms)
            && s.window_start_ms <= window.start_ms
            && s.window_end_ms >= window.end_ms
            && crate::fingerprint_job::reusable_capture(
                &capture,
                &request.capture_profile_key,
                &capture.window,
                Some(source),
            )
    }) else {
        return Ok(None);
    };

    let Some(episode) = episode_number(&request.row).ok() else {
        return Ok(None);
    };
    Ok(Some(stored_sample_to_evidence(
        &matched,
        episode,
        kind,
        request.media_duration_ms,
    )))
}

pub(crate) enum ReusableCapture {
    Sample(EpisodeEvidence),
    Full {
        raw: store::FingerprintCacheRead,
        capture: CapturedFingerprint,
        captured_at_ms: i64,
        cache_key: String,
    },
}

pub(crate) enum CachedSampleOrigin<'a> {
    Job(&'a str),
    Cache { cache_key: &'a str },
}

impl CachedSampleOrigin<'_> {
    pub(crate) fn encode(self) -> String {
        match self {
            Self::Job(job_id) => job_id.to_owned(),
            Self::Cache { cache_key } => format!("cache:{cache_key}"),
        }
    }
}

pub(crate) fn select_reusable_capture(
    store: &Store,
    request: &EpisodeCaptureRequest,
    kind: SegmentKind,
    window: &SampleWindow,
    max_window_ms: Option<i64>,
    expected_source: Option<&marker::CaptureSourceFacts>,
) -> Result<Option<ReusableCapture>, store::StoreError> {
    if let Some(sample) = find_reusable_sample_bounded_with_source(
        store,
        request,
        kind,
        window,
        max_window_ms,
        expected_source,
    )? {
        return Ok(Some(ReusableCapture::Sample(sample)));
    }
    if request.capture_policy == CapturePolicy::Recapture {
        return Ok(None);
    }
    let Some(source) = expected_source else {
        return Ok(None);
    };
    let Some(raw) = store.read_fingerprint_cache(&request.row.file.file_id.to_string())? else {
        return Ok(None);
    };
    let entry = raw.decode_ref()?;
    let profile = crate::fingerprint_job::profile_for_source(Some(source));
    let expected_key = crate::fingerprint_job::fingerprint_cache_key_with_profile(
        &request.source_version,
        request.policy.full_window_duration_secs,
        request.media_duration_ms,
        &profile,
    );
    if !crate::fingerprint_job::cache_entry_matches(
        &entry,
        &expected_key,
        request.policy.full_window_duration_secs,
    ) {
        return Ok(None);
    }
    let candidate = match kind {
        SegmentKind::Intro => &entry.intro,
        SegmentKind::Outro => match entry.outro.as_ref() {
            Some(c) => c,
            None => return Ok(None),
        },
    };
    let actual = &candidate.window;
    let bound = max_window_ms.unwrap_or(300_000).min(300_000);
    let covers = super::valid_adaptive_window(actual, kind, request.media_duration_ms)
        && actual.start_ms <= window.start_ms
        && actual.end_ms >= window.end_ms
        && actual.end_ms - actual.start_ms <= bound
        && crate::fingerprint_job::reusable_capture(
            candidate,
            &request.capture_profile_key,
            actual,
            Some(source),
        );
    if !covers {
        return Ok(None);
    }
    Ok(Some(ReusableCapture::Full {
        captured_at_ms: raw.captured_at_ms(),
        cache_key: entry.cache_key,
        capture: candidate.clone(),
        raw,
    }))
}

pub fn stored_sample_to_evidence(
    stored: &StoredFingerprintSample,
    episode: u32,
    kind: SegmentKind,
    duration_ms: Option<i64>,
) -> EpisodeEvidence {
    let metrics: CaptureMetrics = serde_json::from_str(&stored.metrics_json).unwrap_or_default();
    EpisodeEvidence {
        sample_id: stored.sample_id.clone(),
        ledger_id: stored.ledger_id.clone(),
        episode,
        source_version: stored.source_version.clone(),
        capture_profile_key: stored.capture_profile_key.clone(),
        kind,
        capture: CapturedFingerprint {
            window: SampleWindow {
                start_ms: stored.window_start_ms,
                end_ms: stored.window_end_ms,
            },
            words: stored.fingerprint.clone(),
            pcm_duration_ms: stored.pcm_duration_ms,
            metrics,
        },
        duration_ms,
    }
}
