use super::Interval;
use crate::CapturedFingerprint;

/// Proven first-sample bounds in normalized microseconds. Version four never
/// borrows an exact requested start when its source only has millisecond ticks.
pub(super) fn quantized_origin(capture: &CapturedFingerprint) -> Option<(i128, i128)> {
    let mapping = capture.metrics.quantized_mapping.as_ref()?;
    let source = capture.metrics.source_facts.as_ref()?;
    if capture.metrics.time_mapping_version != 4
        || !crate::capture_profile::quantized_aac(source)
        || capture.metrics.audio_stream_index != Some(source.audio_stream_index)
        || capture.metrics.pcm_timeline != crate::PcmTimeline::Contiguous
        || mapping.proof_version != 1
        || Some(mapping.native_sample_rate) != source.native_sample_rate
        || mapping.source_tick_us != 1000
        || mapping.block_anchors < 2
        || mapping.packet_count.checked_mul(1024) != Some(mapping.codec_native_samples)
        || mapping.decoded_native_samples > mapping.codec_native_samples
        || mapping.decoded_native_samples == 0
        || mapping.encoded_payload_sha256.len() != 64
        || mapping.origin_min_us > mapping.origin_max_us
        || mapping.origin_max_us.checked_sub(mapping.origin_min_us)?
            > i64::from(mapping.source_tick_us)
                .checked_mul(2)?
                .checked_add(1)?
        || capture.metrics.sample_count?.checked_mul(2)? != capture.metrics.pcm_bytes
    {
        return None;
    }
    Some((
        i128::from(mapping.origin_min_us),
        i128::from(mapping.origin_max_us),
    ))
}

/// A physical source head has no preceding content to guard. Its first guaranteed
/// integer millisecond still comes from the measured origin, never a tolerance.
pub(super) fn quantized_head_start(capture: &CapturedFingerprint) -> Option<i64> {
    let (min, max) = quantized_origin(capture)?;
    let source = capture.metrics.source_facts.as_ref()?;
    let tick = i128::from(capture.metrics.quantized_mapping.as_ref()?.source_tick_us);
    if capture.window.start_ms != 0
        || source.format_start_time_us != Some(0)
        || source.stream_start_pts != Some(0)
        || min > 0
        || max <= -tick
    {
        return None;
    }
    i64::try_from((max + 999).div_euclid(1000)).ok()
}

pub(super) fn quantized_coverage(capture: &CapturedFingerprint) -> Option<Interval> {
    let (min, max) = quantized_origin(capture)?;
    let count = i128::from(capture.metrics.sample_count?);
    Some(Interval {
        start_ms: i64::try_from((max + 999).div_euclid(1000))
            .ok()?
            .max(capture.window.start_ms),
        end_ms: i64::try_from((min * 16 + count * 1000).div_euclid(16_000))
            .ok()?
            .min(capture.window.end_ms),
    })
}

/// Whether a quantized capture covers its entire requested window within the
/// container's proven tick uncertainty (no leading loss and no premature truncation).
pub(super) fn quantized_covers_window(capture: &CapturedFingerprint) -> bool {
    if capture.window.validate().is_err() {
        return false;
    }
    let Some((min_us, max_us)) = quantized_origin(capture) else {
        return false;
    };
    let Some(sample_count) = capture.metrics.sample_count else {
        return false;
    };
    let start_covered = if capture.window.start_ms == 0 {
        quantized_head_start(capture).is_some()
    } else {
        let requested = i128::from(capture.window.start_ms) * 1000;
        min_us <= requested && requested <= max_us
    };
    if !start_covered {
        return false;
    }
    let Some(requested_samples) = u64::try_from(capture.window.duration_ms())
        .ok()
        .and_then(|ms| ms.checked_mul(16))
    else {
        return false;
    };
    let effective_end_origin_us = if capture.window.start_ms == 0 {
        max_us.max(0)
    } else {
        max_us
    };
    sample_count >= requested_samples
        && effective_end_origin_us * 16 + i128::from(sample_count) * 1000
            >= i128::from(capture.window.end_ms) * 16_000
}

/// Conservative intersection of every coordinate admitted by the measured
/// origin interval. Fine-clock producers retain their existing exact mapping.
pub fn normalize_capture_interval(
    capture: &CapturedFingerprint,
    relative: Interval,
) -> Result<Interval, String> {
    if capture.metrics.time_mapping_version != 4 {
        capture
            .window
            .validate()
            .map_err(|error| error.to_string())?;
        if relative.start_ms < 0 || relative.end_ms <= relative.start_ms {
            return Err("relative interval is outside the actual capture window".into());
        }
        let origin =
            super::evidence::valid_v3_origin(capture).ok_or("unproven or skewed capture origin")?;
        let skew = origin - capture.window.start_ms;
        let shifted = if skew > 0 {
            Interval {
                start_ms: relative
                    .start_ms
                    .checked_add(skew)
                    .ok_or("mapped start overflow")?,
                end_ms: relative
                    .end_ms
                    .checked_add(skew)
                    .ok_or("mapped end overflow")?,
            }
        } else {
            relative
        };
        return super::normalize_interval(&capture.window, shifted);
    }
    let _exact = super::normalize_interval(&capture.window, relative)?;
    let (min, max) = quantized_origin(capture).ok_or("missing quantized origin proof")?;
    let start = (max + i128::from(relative.start_ms) * 1000 + 999).div_euclid(1000);
    let end = (min + i128::from(relative.end_ms) * 1000).div_euclid(1000);
    let interval = Interval {
        start_ms: i64::try_from(start).map_err(|_| "mapped start overflow")?,
        end_ms: i64::try_from(end).map_err(|_| "mapped end overflow")?,
    };
    if interval.start_ms < 0
        || interval.end_ms <= interval.start_ms
        || interval.start_ms < capture.window.start_ms
        || interval.end_ms > capture.window.end_ms
    {
        return Err("quantized candidate outside actual window".into());
    }
    Ok(interval)
}
