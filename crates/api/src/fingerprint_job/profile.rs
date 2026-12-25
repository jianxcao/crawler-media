use super::capture_profile_key;
pub use library::capture_source;
pub use marker::capture_profile::profile_for_source;

pub(crate) fn source_for_file_selected(
    store: &crate::Store,
    file: &domain::LibraryFile,
    selected: Option<u32>,
) -> Option<marker::CaptureSourceFacts> {
    try_source_for_file_selected(store, file, selected)
        .ok()
        .flatten()
}

pub(crate) fn try_source_for_file_selected(
    store: &crate::Store,
    file: &domain::LibraryFile,
    selected: Option<u32>,
) -> Result<Option<marker::CaptureSourceFacts>, store::StoreError> {
    store.library_read_snapshot(|db| try_source_for_connection(db, file, selected))?
}

pub(crate) fn source_for_connection(
    db: &store::LibraryConnection<'_>,
    file: &domain::LibraryFile,
    selected: Option<u32>,
) -> Option<marker::CaptureSourceFacts> {
    try_source_for_connection(db, file, selected).ok().flatten()
}

pub(crate) fn try_source_for_connection(
    db: &store::LibraryConnection<'_>,
    file: &domain::LibraryFile,
    selected: Option<u32>,
) -> Result<Option<marker::CaptureSourceFacts>, store::StoreError> {
    let id = file.file_id.to_string();
    let Some(version) = db.get_media_info_cache_version(&id)? else {
        return Ok(None);
    };
    if version.source_version != file.version.source_version {
        return Ok(None);
    }
    let Some(tracks) = db.get_file_meta(&id)? else {
        return Ok(None);
    };
    Ok(capture_source(&tracks, selected).ok())
}

pub(crate) fn key_for_file(
    store: &crate::Store,
    file: &domain::LibraryFile,
    seconds: u32,
    duration: Option<i64>,
) -> String {
    key_for_file_selected(store, file, seconds, duration, None)
}

pub(crate) fn key_for_file_selected(
    store: &crate::Store,
    file: &domain::LibraryFile,
    seconds: u32,
    duration: Option<i64>,
    selected: Option<u32>,
) -> String {
    super::fingerprint_cache_key_with_profile(
        &file.version.source_version,
        seconds,
        duration,
        &profile_for_source(source_for_file_selected(store, file, selected).as_ref()),
    )
}

pub(crate) fn outro_expected(duration_ms: Option<i64>, window_secs: u32) -> bool {
    duration_ms
        .filter(|duration| *duration > 0)
        .is_some_and(|duration| duration / 1000 > i64::from(window_secs.saturating_add(30)))
}

pub(crate) fn expected_outro_window(
    duration_ms: Option<i64>,
    window_secs: u32,
) -> Option<marker::SampleWindow> {
    if !outro_expected(duration_ms, window_secs) {
        return None;
    }
    let duration_ms = duration_ms?;
    let start_ms = duration_ms - i64::from(window_secs) * 1000;
    Some(marker::SampleWindow::new(start_ms, duration_ms))
}

pub(crate) fn cache_entry_matches(
    entry: &store::FingerprintCacheEntry,
    expected_key: &str,
    sample_duration_secs: u32,
) -> bool {
    entry.cache_key == expected_key
        && entry.algorithm_version == marker::FINGERPRINT_ALGORITHM_VERSION
        && entry.sample_duration_secs == sample_duration_secs
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CaptureValidationError {
    WindowMismatch,
    EmptyWords,
    MissingExpectedSource,
    MissingSourceFacts,
    SourceMismatch,
    AudioStreamMismatch,
    ProfileKeyMismatch,
    TimeMappingVersionMismatch,
    TimelineNotContiguous,
    InvalidPcmCoverage,
    MissingQuantizedMapping,
    QuantizedOriginOutOfBounds,
    MissingContiguousStart,
    StartSkewOutOfBounds,
}

impl std::fmt::Display for CaptureValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let detail = match self {
            Self::WindowMismatch => "captured window does not match expected window",
            Self::EmptyWords => "captured fingerprint words are empty",
            Self::MissingExpectedSource => "expected capture source facts are missing",
            Self::MissingSourceFacts => "captured source facts are missing",
            Self::SourceMismatch => "captured source facts do not match expected source",
            Self::AudioStreamMismatch => "captured audio stream index does not match source",
            Self::ProfileKeyMismatch => "captured profile key does not match expected profile",
            Self::TimeMappingVersionMismatch => {
                "captured time mapping version does not match source profile"
            }
            Self::TimelineNotContiguous => "captured pcm timeline is not contiguous",
            Self::InvalidPcmCoverage => "captured pcm coverage is invalid",
            Self::MissingQuantizedMapping => "v4 quantized mapping is missing",
            Self::QuantizedOriginOutOfBounds => {
                "v4 quantized origin bounds do not cover requested start"
            }
            Self::MissingContiguousStart => "contiguous pcm start timestamp is missing",
            Self::StartSkewOutOfBounds => "contiguous pcm start skew exceeds tolerance",
        };
        write!(f, "insufficient_evidence: {detail}")
    }
}

pub(crate) fn validate_capture(
    capture: &marker::CapturedFingerprint,
    profile_key: &str,
    window: &marker::SampleWindow,
    expected_source: Option<&marker::CaptureSourceFacts>,
) -> Result<(), CaptureValidationError> {
    if capture.window != *window {
        return Err(CaptureValidationError::WindowMismatch);
    }
    if capture.words.is_empty() {
        return Err(CaptureValidationError::EmptyWords);
    }
    let Some(expected) = expected_source else {
        return Err(CaptureValidationError::MissingExpectedSource);
    };
    let Some(source) = capture.metrics.source_facts.as_ref() else {
        return Err(CaptureValidationError::MissingSourceFacts);
    };
    if source != expected {
        return Err(CaptureValidationError::SourceMismatch);
    }
    if capture.metrics.audio_stream_index != Some(source.audio_stream_index) {
        return Err(CaptureValidationError::AudioStreamMismatch);
    }
    let profile = profile_for_source(Some(source));
    if capture_profile_key(&profile) != profile_key {
        return Err(CaptureValidationError::ProfileKeyMismatch);
    }
    if capture.metrics.time_mapping_version != profile.time_mapping_version {
        return Err(CaptureValidationError::TimeMappingVersionMismatch);
    }
    if capture.metrics.pcm_timeline != marker::PcmTimeline::Contiguous {
        return Err(CaptureValidationError::TimelineNotContiguous);
    }
    if capture.metrics.time_mapping_version == 4 {
        if marker::boundary::evidence::candidate_pcm_coverage(capture).is_none() {
            return Err(CaptureValidationError::InvalidPcmCoverage);
        }
        let Some(mapping) = capture.metrics.quantized_mapping.as_ref() else {
            return Err(CaptureValidationError::MissingQuantizedMapping);
        };
        let requested_us = i128::from(capture.window.start_ms) * 1000;
        if i128::from(mapping.origin_min_us) > requested_us
            || i128::from(mapping.origin_max_us) < requested_us
        {
            return Err(CaptureValidationError::QuantizedOriginOutOfBounds);
        }
        return Ok(());
    }
    let Some(start) = capture.metrics.contiguous_pcm_start_ms else {
        return Err(CaptureValidationError::MissingContiguousStart);
    };
    if start < capture.window.start_ms
        || start - capture.window.start_ms > marker::boundary::evidence::MAX_START_PACKET_SKEW_MS
    {
        return Err(CaptureValidationError::StartSkewOutOfBounds);
    }
    Ok(())
}

pub(crate) fn reusable_capture(
    capture: &marker::CapturedFingerprint,
    profile_key: &str,
    window: &marker::SampleWindow,
    expected_source: Option<&marker::CaptureSourceFacts>,
) -> bool {
    validate_capture(capture, profile_key, window, expected_source).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> marker::CaptureSourceFacts {
        marker::CaptureSourceFacts {
            audio_stream_index: 0,
            format_start_time_us: Some(0),
            stream_start_pts: Some(0),
            stream_time_base: Some("1/16000".into()),
            codec_name: Some("aac".into()),
            native_sample_rate: Some(48_000),
            audio_channels: Some(2),
            provenance: "fixture".into(),
        }
    }

    fn base_capture(
        window: marker::SampleWindow,
        src: &marker::CaptureSourceFacts,
    ) -> marker::CapturedFingerprint {
        let start = window.start_ms;
        marker::CapturedFingerprint {
            pcm_duration_ms: Some(window.duration_ms()),
            window,
            words: (1..=100).collect(),
            metrics: marker::CaptureMetrics {
                time_mapping_version: 3,
                pcm_frame_ms: 20,
                ffmpeg_exit_code: Some(0),
                audio_stream_index: Some(src.audio_stream_index),
                source_facts: Some(src.clone()),
                pcm_timeline: marker::PcmTimeline::Contiguous,
                contiguous_pcm_start_ms: Some(start),
                ..Default::default()
            },
        }
    }

    #[test]
    fn validate_capture_checks_expected_source_skew_bounds_and_v4_quantized_bounds() {
        let src = source();
        let profile_key = capture_profile_key(&profile_for_source(Some(&src)));
        let window = marker::SampleWindow::new(0, 180_000);
        let mut cap = base_capture(window.clone(), &src);

        // Expected source must come from request, never self-attested.
        assert_eq!(
            validate_capture(&cap, &profile_key, &window, None),
            Err(CaptureValidationError::MissingExpectedSource)
        );
        // Exact MAX_START_PACKET_SKEW_MS passes; +1ms fails.
        let skew = marker::boundary::evidence::MAX_START_PACKET_SKEW_MS;
        cap.metrics.contiguous_pcm_start_ms = Some(skew);
        assert!(validate_capture(&cap, &profile_key, &window, Some(&src)).is_ok());
        cap.metrics.contiguous_pcm_start_ms = Some(skew + 1);
        assert_eq!(
            validate_capture(&cap, &profile_key, &window, Some(&src)),
            Err(CaptureValidationError::StartSkewOutOfBounds)
        );

        // v4 valid quantized bounds pass; out-of-bounds rejected.
        let mut v4_src = src.clone();
        v4_src.stream_time_base = Some("1/1000".into());
        assert_eq!(profile_for_source(Some(&v4_src)).time_mapping_version, 4);
        let v4_key = capture_profile_key(&profile_for_source(Some(&v4_src)));
        let mut v4_cap = base_capture(window.clone(), &v4_src);
        v4_cap.metrics.time_mapping_version = 4;
        v4_cap.metrics.sample_count = Some(16_000 * 180);
        v4_cap.metrics.pcm_bytes = 16_000 * 180 * 2;
        v4_cap.metrics.quantized_mapping = Some(marker::QuantizedPcmMapping {
            origin_min_us: -100,
            origin_max_us: 100,
            native_sample_rate: 48_000,
            source_tick_us: 1_000,
            packet_count: 100,
            block_anchors: 10,
            decoded_native_samples: 102_400,
            codec_native_samples: 102_400,
            encoded_payload_sha256: "a".repeat(64),
            proof_version: 1,
        });
        assert!(validate_capture(&v4_cap, &v4_key, &window, Some(&v4_src)).is_ok());
        v4_cap
            .metrics
            .quantized_mapping
            .as_mut()
            .unwrap()
            .origin_min_us = 100;
        assert_eq!(
            validate_capture(&v4_cap, &v4_key, &window, Some(&v4_src)),
            Err(CaptureValidationError::QuantizedOriginOutOfBounds)
        );

        // Short file needs no outro.
        assert!(!outro_expected(Some(120_000), 180));
        assert!(expected_outro_window(Some(120_000), 180).is_none());
    }
}
