//! Narrow AAC-LC/Matroska path: one source demux owns both the proof and bytes.
mod ebml;
mod ledger;
mod matroska_headers;
mod matroska_remote;
mod pcm;
mod remote_http;
use super::{
    CaptureFailure, CaptureFailureKind, CaptureMetrics, CaptureRequest, CaptureSourceFacts,
    CapturedFingerprint,
};
use std::{
    process::Command,
    time::{Duration, Instant},
};

const MAX_PROOF_BYTES: usize = 64 * 1024 * 1024;
const PROOF_ENTRIES: &str = "packet=stream_index,pts,pos,size,data:packet_side_data=side_data_type,skip_samples,discard_padding:frame=stream_index,pts,pkt_pos,pkt_size,nb_samples:stream=index,codec_name,profile,sample_rate,channels,time_base,extradata,initial_padding:format=format_name,start_time";

fn preroll_ms(rate: u32) -> i64 {
    (3 * 1024 * 1000i64 + i64::from(rate) - 1) / i64::from(rate)
}

pub(super) fn remaining_ms(
    deadline_at: Instant,
    control: &crate::WorkControl,
) -> Result<u64, String> {
    if control.is_cancelled() {
        return Err("capture cancelled".into());
    }
    let rem = deadline_at.saturating_duration_since(Instant::now());
    let ms = u64::try_from(rem.as_millis()).unwrap_or(u64::MAX);
    if ms == 0 {
        return Err("capture deadline exceeded".into());
    }
    Ok(ms)
}

#[allow(clippy::too_many_arguments)]
fn probe_packets(
    target: &crate::ProbeTarget,
    request: &CaptureRequest,
    source: &CaptureSourceFacts,
    rate: u32,
    preroll_ms: i64,
    bounds_us: (i64, i64),
    deadline_at: Instant,
    control: &crate::WorkControl,
) -> Result<(Vec<u8>, ledger::PrepareOptions), String> {
    let (start_us, end_us) = bounds_us;
    // Allow two AAC-LC access units plus container clock precision past `end_us`
    // so both remote Cluster extraction and direct FFprobe include the terminal
    // packet spanning the requested right edge under 1ms Matroska quantization
    // and optional 1-frame CodecDelay. `pcm::decode` trims back to `request.window`.
    let tail_margin_us = (2 * 1024 * 1_000_000i64 + i64::from(rate) - 1) / i64::from(rate) + 2_000;
    let probe_end_us = end_us.saturating_add(tail_margin_us);
    if let crate::ProbeTarget::Remote(url) = target
        && request.window.start_ms > preroll_ms
    {
        return probe_remote_window_packets(
            target,
            url,
            source,
            (start_us, probe_end_us),
            deadline_at,
            control,
        );
    }
    probe_direct_packets(
        target,
        request,
        source,
        preroll_ms,
        (start_us, probe_end_us),
        deadline_at,
        control,
    )
}

fn probe_remote_window_packets(
    target: &crate::ProbeTarget,
    url: &str,
    source: &CaptureSourceFacts,
    bounds_us: (i64, i64),
    deadline_at: Instant,
    control: &crate::WorkControl,
) -> Result<(Vec<u8>, ledger::PrepareOptions), String> {
    let slice =
        matroska_remote::extract_remote_window(url, source, bounds_us, deadline_at, control)
            .inspect_err(|msg| {
                if !control.is_cancelled() && !msg.contains("deadline exceeded") {
                    target.invalidate_redirect();
                }
            })?;
    let _ = remaining_ms(deadline_at, control)?;
    let mut probe_cmd = Command::new("ffprobe");
    probe_cmd.args([
        "-v",
        "error",
        "-threads",
        "1",
        "-show_packets",
        "-show_frames",
        "-show_streams",
        "-show_format",
        "-show_data",
        "-show_entries",
        PROOF_ENTRIES,
        "-of",
        "json=compact=1",
        "pipe:0",
    ]);
    let output = super::bounded_output::output_with_input_until(
        &mut probe_cmd,
        deadline_at,
        control,
        Some(slice.local_mkv),
        MAX_PROOF_BYTES,
    )?;
    if !output.status.success() || !output.stderr.is_empty() {
        return Err("source demux/decode failed".into());
    }
    Ok((
        output.stdout,
        ledger::PrepareOptions {
            expected_stream_index: 0,
            check_format_start_time: false,
            pos_map: Some(slice.pos_map),
        },
    ))
}

fn probe_direct_packets(
    target: &crate::ProbeTarget,
    request: &CaptureRequest,
    source: &CaptureSourceFacts,
    preroll_ms: i64,
    bounds_us: (i64, i64),
    deadline_at: Instant,
    control: &crate::WorkControl,
) -> Result<(Vec<u8>, ledger::PrepareOptions), String> {
    let (start_us, probe_end_us) = bounds_us;
    let _ = remaining_ms(deadline_at, control)?;
    let interval = if request.window.start_ms <= preroll_ms {
        format!("%{:.6}", probe_end_us as f64 / 1e6)
    } else {
        format!(
            "{:.6}%{:.6}",
            start_us as f64 / 1e6,
            probe_end_us as f64 / 1e6
        )
    };
    let mut command = Command::new("ffprobe");
    command.args([
        "-v",
        "error",
        "-threads",
        "1",
        "-select_streams",
        &source.audio_stream_index.to_string(),
        "-read_intervals",
        &interval,
        "-show_packets",
        "-show_frames",
        "-show_streams",
        "-show_format",
        "-show_data",
        "-show_entries",
        PROOF_ENTRIES,
        "-of",
        "json=compact=1",
    ]);
    target
        .apply_ffprobe_input_known_stream_controlled(&mut command, deadline_at, control)
        .map_err(|err| match err {
            crate::redirect::ResolveError::Cancelled => "capture cancelled".to_string(),
            crate::redirect::ResolveError::Timeout => "capture deadline exceeded".to_string(),
        })?;
    let output = super::bounded_output::output_with_input_until(
        &mut command,
        deadline_at,
        control,
        None,
        MAX_PROOF_BYTES,
    )?;
    if !output.status.success() || !output.stderr.is_empty() {
        target.invalidate_redirect();
        return Err("source demux/decode failed".into());
    }
    Ok((
        output.stdout,
        ledger::PrepareOptions {
            expected_stream_index: source.audio_stream_index,
            check_format_start_time: true,
            pos_map: None,
        },
    ))
}

pub(super) fn capture(
    request: &CaptureRequest,
    source: &CaptureSourceFacts,
    control: &crate::WorkControl,
    started: Instant,
) -> Result<CapturedFingerprint, CaptureFailure> {
    let gate_ms = started.elapsed().as_millis() as u64;
    let process_started = Instant::now();
    let fail = |message: String| CaptureFailure {
        kind: if control.is_cancelled() {
            CaptureFailureKind::Cancelled
        } else if message.contains("deadline exceeded") {
            CaptureFailureKind::Timeout
        } else {
            CaptureFailureKind::Decode
        },
        message: format!("unsupported_aac_packet_timing: {message}"),
        metrics: CaptureMetrics {
            source_facts: Some(source.clone()),
            time_mapping_version: 4,
            remote_gate_wait_ms: Some(gate_ms),
            capture_process_ms: Some(process_started.elapsed().as_millis() as u64),
            ..Default::default()
        },
    };
    let rate = source
        .native_sample_rate
        .filter(|rate| matches!(rate, 44_100 | 48_000))
        .ok_or_else(|| fail("unsupported native sample rate".into()))?;
    let preroll_ms = preroll_ms(rate);
    let origin = source
        .format_start_time_us
        .ok_or_else(|| fail("missing format origin".into()))?;
    let deadline = request.process_deadline_ms;
    if deadline == 0 {
        return Err(fail("finite capture deadline required".into()));
    }
    let deadline_at = process_started
        .checked_add(Duration::from_millis(deadline))
        .ok_or_else(|| fail("capture deadline overflow".into()))?;
    // Three AAC-LC frames admit one measured frame of overlap state plus a full
    // frame before the selected start. The ledger verifies the actual seek.
    let start_us = origin
        .checked_add(
            request
                .window
                .start_ms
                .saturating_sub(preroll_ms)
                .max(0)
                .checked_mul(1000)
                .ok_or_else(|| fail("seek overflow".into()))?,
        )
        .ok_or_else(|| fail("seek overflow".into()))?;
    // Include one AAC frame plus quantization tick past window.end_ms so
    // ffprobe -read_intervals never drops the boundary packet covering end_ms
    // across FFmpeg versions; pcm::decode trims output to the exact window.
    let tail_ms = (1024 * 1000i64 + i64::from(rate) - 1) / i64::from(rate) + 2;
    let end_us = origin
        .checked_add(
            request
                .window
                .end_ms
                .saturating_add(tail_ms)
                .checked_mul(1000)
                .ok_or_else(|| fail("end overflow".into()))?,
        )
        .ok_or_else(|| fail("end overflow".into()))?;
    let target = crate::ProbeTarget::from_path(&request.path);
    let (stdout, options) = probe_packets(
        &target,
        request,
        source,
        rate,
        preroll_ms,
        (start_us, end_us),
        deadline_at,
        control,
    )
    .map_err(fail)?;
    let _ = remaining_ms(deadline_at, control).map_err(fail)?;
    let proof = ledger::prepare(&stdout, source, options).map_err(fail)?;
    let _ = remaining_ms(deadline_at, control).map_err(fail)?;
    let mut captured = pcm::decode(request, source, proof, deadline_at, control).map_err(fail)?;
    captured.metrics.remote_gate_wait_ms = Some(gate_ms);
    captured.metrics.capture_process_ms = Some(process_started.elapsed().as_millis() as u64);
    captured.metrics.elapsed_ms = started.elapsed().as_millis() as u64;
    tracing::info!(
        audio_stream_index = source.audio_stream_index,
        start_ms = request.window.start_ms,
        end_ms = request.window.end_ms,
        elapsed_ms = captured.metrics.elapsed_ms,
        "【声纹】同次包证据与本地 AAC 解码完成"
    );
    Ok(captured)
}

#[cfg(test)]
mod tests {
    use super::MAX_PROOF_BYTES;

    #[test]
    fn proof_output_cap_covers_full_300s_bounded_packet_budget() {
        const {
            assert!(MAX_PROOF_BYTES >= 64 * 1024 * 1024);
        }
    }
}
