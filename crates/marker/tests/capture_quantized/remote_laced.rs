use super::*;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[path = "remote_laced_round11.rs"]
mod round11;

type RangeLog = Arc<Mutex<Vec<(u64, Option<u64>)>>>;

fn spawn_range_server(
    mkv: PathBuf,
    file_size: u64,
) -> (
    u16,
    Arc<AtomicU64>,
    RangeLog,
    Arc<AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let bytes_sent = Arc::new(AtomicU64::new(0));
    let ranges: RangeLog = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let sent_srv = bytes_sent.clone();
    let ranges_srv = ranges.clone();
    let stop_srv = stop.clone();
    let server = std::thread::spawn(move || {
        while !stop_srv.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            };
            let mkv_c = mkv.clone();
            let sent_c = sent_srv.clone();
            let ranges_c = ranges_srv.clone();
            std::thread::spawn(move || {
                let _ = stream.set_nonblocking(false);
                let mut req = [0u8; 4096];
                let Ok(n) = stream.read(&mut req) else { return };
                let header = String::from_utf8_lossy(&req[..n]);
                let (mut start, mut end, mut is_range, mut explicit_end) =
                    (0u64, file_size - 1, false, None);
                for line in header.lines() {
                    if let Some(val) = line
                        .strip_prefix("Range: bytes=")
                        .or_else(|| line.strip_prefix("range: bytes="))
                    {
                        let parts: Vec<&str> = val.trim().split('-').collect();
                        start = parts
                            .first()
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(0);
                        if let Some(e) = parts.get(1).and_then(|s| s.parse::<u64>().ok()) {
                            end = e.min(file_size - 1);
                            explicit_end = Some(end);
                        }
                        is_range = true;
                    }
                }
                if is_range {
                    ranges_c.lock().unwrap().push((start, explicit_end));
                }
                if start >= file_size {
                    let _ = stream.write_all(
                        b"HTTP/1.1 416 Range Not Satisfiable\r\nConnection: close\r\n\r\n",
                    );
                    return;
                }
                let len = end.saturating_sub(start) + 1;
                let resp = if is_range {
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{file_size}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
                    )
                };
                if stream.write_all(resp.as_bytes()).is_err() {
                    return;
                }
                let Ok(mut f) = std::fs::File::open(&mkv_c) else {
                    return;
                };
                if f.seek(SeekFrom::Start(start)).is_err() {
                    return;
                }
                let (mut rem, mut buf) = (len, [0u8; 65536]);
                while rem > 0 {
                    let want = (rem as usize).min(buf.len());
                    let Ok(r) = f.read(&mut buf[..want]) else {
                        break;
                    };
                    if r == 0 || stream.write_all(&buf[..r]).is_err() {
                        break;
                    }
                    sent_c.fetch_add(r as u64, Ordering::Relaxed);
                    rem -= r as u64;
                }
            });
        }
    });
    (port, bytes_sent, ranges, stop, server)
}

fn verify_remote_matches_local_laced(rate: u32, floor: bool) {
    let dir = tempfile::tempdir().unwrap();
    let payloads = container::payloads_at_rate(dir.path(), 24, rate);
    let mkv = dir.path().join(format!(
        "laced-{rate}-{}.mkv",
        if floor { "floor" } else { "nearest" }
    ));
    container::write_at_rate(&mkv, &payloads, floor, 0, |_| 0, rate);
    let file_size = std::fs::metadata(&mkv).unwrap().len();
    let (port, _sent, _ranges, stop, server) = spawn_range_server(mkv.clone(), file_size);
    let strm = dir.path().join("laced.strm");
    std::fs::write(&strm, format!("http://127.0.0.1:{port}/laced.mkv\n")).unwrap();

    let local = capture(&mkv, 2_000, 14_000);
    let remote = capture(&strm, 2_000, 14_000);
    stop.store(true, Ordering::Release);
    let _ = server.join();

    let lm = local.metrics.quantized_mapping.as_ref().unwrap();
    let rm = remote.metrics.quantized_mapping.as_ref().unwrap();
    assert_eq!(local.metrics.sample_count, Some(192_000));
    assert_eq!(remote.metrics.sample_count, Some(192_000));
    assert_eq!(
        rm.block_anchors, lm.block_anchors,
        "rate={rate} floor={floor}: remote must preserve original laced block anchor count"
    );
    assert!(
        rm.origin_min_us <= 2_000_000 && 2_000_000 <= rm.origin_max_us,
        "rate={rate} floor={floor}: remote origin [{}, {}] must bound 2_000_000 (local=[{}, {}])",
        rm.origin_min_us,
        rm.origin_max_us,
        lm.origin_min_us,
        lm.origin_max_us
    );
    assert!(
        marker::boundary::evidence::complete_pcm(&local),
        "rate={rate} floor={floor}: local complete_pcm must be true"
    );
    assert!(
        marker::boundary::evidence::complete_pcm(&remote),
        "rate={rate} floor={floor}: remote complete_pcm must be true (origin=[{}, {}])",
        rm.origin_min_us,
        rm.origin_max_us
    );
    assert_eq!(
        remote.metrics.pcm_sha256, local.metrics.pcm_sha256,
        "rate={rate} floor={floor}: remote PCM digest must match local"
    );
}

#[test]
fn remote_xiph_laced_44100_floor_and_nearest_match_local_pcm_and_bounds() {
    verify_remote_matches_local_laced(44_100, true);
    verify_remote_matches_local_laced(44_100, false);
}

#[test]
fn remote_xiph_laced_48000_floor_and_nearest_match_local_pcm_and_bounds() {
    verify_remote_matches_local_laced(48_000, true);
    verify_remote_matches_local_laced(48_000, false);
}

#[test]
fn remote_skips_void_padding_before_first_cluster_without_downloading_padding() {
    let dir = tempfile::tempdir().unwrap();
    let payloads = container::payloads_at_rate(dir.path(), 24, 44_100);

    for padding_bytes in [64 * 1024usize, 256 * 1024usize] {
        let mkv = dir.path().join(format!("padded-{padding_bytes}.mkv"));
        let void_pad = container::void_element(padding_bytes);
        container::write_at_rate_with_pre_cluster_elements(
            &mkv,
            &payloads,
            true,
            0,
            |_| 0,
            44_100,
            &void_pad,
        );
        let file_size = std::fs::metadata(&mkv).unwrap().len();
        let (port, sent, ranges, stop, server) = spawn_range_server(mkv.clone(), file_size);
        let strm = dir.path().join(format!("padded-{padding_bytes}.strm"));
        std::fs::write(
            &strm,
            format!("http://127.0.0.1:{port}/padded-{padding_bytes}.mkv\n"),
        )
        .unwrap();

        let local = capture(&mkv, 2_000, 14_000);
        let remote = capture(&strm, 2_000, 14_000);

        assert_eq!(local.metrics.sample_count, Some(192_000));
        assert_eq!(remote.metrics.sample_count, Some(192_000));
        assert_eq!(remote.metrics.pcm_sha256, local.metrics.pcm_sha256);
        assert!(marker::boundary::evidence::complete_pcm(&local));
        assert!(marker::boundary::evidence::complete_pcm(&remote));

        if padding_bytes >= 256 * 1024 {
            // Measure pure quantized remote extraction (cached source_facts) and verify HTTP Range skipping.
            sent.store(0, Ordering::Relaxed);
            ranges.lock().unwrap().clear();
            let source = local.metrics.source_facts.as_ref().unwrap();
            let remote_fast = marker::fingerprint::capture::capture_from_source(
                &CaptureRequest {
                    path: strm.clone(),
                    window: SampleWindow::new(2_000, 14_000),
                    audio_stream_index: Some(0),
                    process_deadline_ms: 15_000,
                },
                source,
                &marker::WorkControl::default(),
                std::ffi::OsStr::new("ffmpeg"),
            )
            .unwrap();
            assert_eq!(remote_fast.metrics.sample_count, Some(192_000));
            assert_eq!(remote_fast.metrics.pcm_sha256, local.metrics.pcm_sha256);
            let observed_ranges = ranges.lock().unwrap().clone();
            let bytes_transferred = sent.load(Ordering::Relaxed);
            assert!(
                observed_ranges
                    .iter()
                    .all(|&(s, e)| s < 65_536 || s >= 256 * 1024 && e != Some(256 * 1024 - 1)),
                "HTTP Range requests must skip the 256 KiB Void body: {observed_ranges:?}"
            );
            assert!(
                bytes_transferred < file_size.saturating_sub(180_000),
                "256 KiB Void body must be skipped without downloading: sent={bytes_transferred}, file_size={file_size}, ranges={observed_ranges:?}"
            );
        }
        stop.store(true, Ordering::Release);
        let _ = server.join();
    }

    // Unknown-size top-level Void past initial 64 KiB head must fail with clear diagnostic.
    let bad_mkv = dir.path().join("unknown-void.mkv");
    let mut bad_pad = container::void_element(70 * 1024);
    // Append a second Void with unknown VINT size (0xFF) right after the 70 KiB Void.
    bad_pad.extend_from_slice(&[0xec, 0xff]);
    container::write_at_rate_with_pre_cluster_elements(
        &bad_mkv,
        &payloads,
        true,
        0,
        |_| 0,
        44_100,
        &bad_pad,
    );
    let bad_size = std::fs::metadata(&bad_mkv).unwrap().len();
    let (port, _sent, _ranges, stop, server) = spawn_range_server(bad_mkv.clone(), bad_size);
    let bad_strm = dir.path().join("unknown-void.strm");
    std::fs::write(&bad_strm, format!("http://127.0.0.1:{port}/bad.mkv\n")).unwrap();
    let err = marker::ChromaprintEngine
        .capture_window(&CaptureRequest {
            path: bad_strm,
            window: SampleWindow::new(2_000, 14_000),
            audio_stream_index: Some(0),
            process_deadline_ms: 15_000,
        })
        .unwrap_err();
    stop.store(true, Ordering::Release);
    let _ = server.join();
    assert!(
        err.message.contains("unknown") || err.message.contains("Cluster"),
        "expected clear diagnostic for unknown-size top-level element: {err:?}"
    );
}

#[test]
fn remote_xiph_laced_gap_and_overlap_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let payloads = container::payloads_at_rate(dir.path(), 24, 44_100);
    for (name, delta) in [("gap", 50i64), ("overlap", -50i64)] {
        let mkv = dir.path().join(format!("corrupt-{name}.mkv"));
        container::write_at_rate(
            &mkv,
            &payloads,
            true,
            0,
            |group| if group >= 30 { delta } else { 0 },
            44_100,
        );
        let file_size = std::fs::metadata(&mkv).unwrap().len();
        let (port, _sent, _ranges, stop, server) = spawn_range_server(mkv, file_size);
        let strm = dir.path().join(format!("corrupt-{name}.strm"));
        std::fs::write(&strm, format!("http://127.0.0.1:{port}/{name}.mkv\n")).unwrap();
        let err = marker::ChromaprintEngine
            .capture_window(&CaptureRequest {
                path: strm,
                window: SampleWindow::new(2_000, 14_000),
                audio_stream_index: None,
                process_deadline_ms: 30_000,
            })
            .unwrap_err();
        stop.store(true, Ordering::Release);
        let _ = server.join();
        assert_eq!(
            err.kind,
            marker::CaptureFailureKind::Decode,
            "{name} must fail with Decode: {err:?}"
        );
    }

    // Truncated remote Matroska file is also rejected cleanly.
    let full = dir.path().join("trunc-src.mkv");
    container::write_at_rate(&full, &payloads, true, 0, |_| 0, 44_100);
    let raw = std::fs::read(&full).unwrap();
    let trunc = dir.path().join("trunc.mkv");
    std::fs::write(&trunc, &raw[..raw.len() / 4]).unwrap();
    let file_size = std::fs::metadata(&trunc).unwrap().len();
    let (port, _sent, _ranges, stop, server) = spawn_range_server(trunc, file_size);
    let strm = dir.path().join("trunc.strm");
    std::fs::write(&strm, format!("http://127.0.0.1:{port}/trunc.mkv\n")).unwrap();
    let err = marker::ChromaprintEngine
        .capture_window(&CaptureRequest {
            path: strm,
            window: SampleWindow::new(2_000, 14_000),
            audio_stream_index: None,
            process_deadline_ms: 30_000,
        })
        .unwrap_err();
    stop.store(true, Ordering::Release);
    let _ = server.join();
    assert_eq!(err.kind, marker::CaptureFailureKind::Decode);
}

#[test]
fn remote_48000_interior_windows_preserve_terminal_packet_and_complete_pcm() {
    let dir = tempfile::tempdir().unwrap();
    let payloads = container::payloads_at_rate(dir.path(), 24, 48_000);
    for (floor, start_ms, end_ms, expected_samples) in [
        (false, 1_013, 9_963, 143_200u64),
        (true, 1_013, 9_280, 132_272u64),
    ] {
        let mkv = dir.path().join(format!("tail-{floor}-{end_ms}.mkv"));
        container::write_at_rate(&mkv, &payloads, floor, 0, |_| 0, 48_000);
        let file_size = std::fs::metadata(&mkv).unwrap().len();
        let (port, _sent, _ranges, stop, server) = spawn_range_server(mkv.clone(), file_size);
        let strm = dir.path().join(format!("tail-{floor}-{end_ms}.strm"));
        std::fs::write(&strm, format!("http://127.0.0.1:{port}/tail.mkv\n")).unwrap();

        let local = capture(&mkv, start_ms, end_ms);
        let remote = capture(&strm, start_ms, end_ms);
        stop.store(true, Ordering::Release);
        let _ = server.join();

        assert_eq!(local.metrics.sample_count, Some(expected_samples));
        assert_eq!(remote.metrics.sample_count, local.metrics.sample_count);
        assert_eq!(remote.metrics.pcm_sha256, local.metrics.pcm_sha256);
        assert!(marker::boundary::evidence::complete_pcm(&remote));
    }
}

#[test]
fn remote_locates_info_and_tracks_past_initial_64kib_void_padding() {
    let dir = tempfile::tempdir().unwrap();
    let payloads = container::payloads_at_rate(dir.path(), 24, 44_100);
    let pad = container::void_element(96 * 1024);

    for (name, before_info, between_info_and_tracks) in [
        ("before-info", pad.as_slice(), &[][..]),
        ("between-info-tracks", &[][..], pad.as_slice()),
    ] {
        let mkv = dir.path().join(format!("pad-{name}.mkv"));
        container::write_at_rate_with_layout(
            &mkv,
            &payloads,
            true,
            0,
            |_| 0,
            44_100,
            container::MkvLayout {
                before_info,
                between_info_and_tracks,
                before_cluster: &[],
                split_at_group: None,
                between_clusters: &[],
            },
        );
        let file_size = std::fs::metadata(&mkv).unwrap().len();
        let (port, sent, ranges, stop, server) = spawn_range_server(mkv.clone(), file_size);
        let strm = dir.path().join(format!("pad-{name}.strm"));
        std::fs::write(&strm, format!("http://127.0.0.1:{port}/{name}.mkv\n")).unwrap();

        let local = capture(&mkv, 2_000, 14_000);
        let remote = capture(&strm, 2_000, 14_000);
        assert_eq!(local.metrics.sample_count, Some(192_000));
        assert_eq!(remote.metrics.sample_count, Some(192_000));
        assert_eq!(remote.metrics.pcm_sha256, local.metrics.pcm_sha256);
        assert!(marker::boundary::evidence::complete_pcm(&remote));

        // Verify Range log skips the 96 KiB Void body on pure quantized capture.
        sent.store(0, Ordering::Relaxed);
        ranges.lock().unwrap().clear();
        let source = local.metrics.source_facts.as_ref().unwrap();
        let fast = marker::fingerprint::capture::capture_from_source(
            &CaptureRequest {
                path: strm,
                window: SampleWindow::new(2_000, 14_000),
                audio_stream_index: Some(0),
                process_deadline_ms: 15_000,
            },
            source,
            &marker::WorkControl::default(),
            std::ffi::OsStr::new("ffmpeg"),
        )
        .unwrap();
        stop.store(true, Ordering::Release);
        let _ = server.join();
        assert_eq!(fast.metrics.pcm_sha256, local.metrics.pcm_sha256);
        let transferred = sent.load(Ordering::Relaxed);
        assert!(
            transferred < file_size.saturating_sub(25_000),
            "{name}: 96 KiB Void body should be skipped: sent={transferred}, file_size={file_size}, ranges={:?}",
            ranges.lock().unwrap()
        );
    }
}

#[test]
fn remote_continues_past_mid_stream_tags_and_cues_between_clusters() {
    let dir = tempfile::tempdir().unwrap();
    let payloads = container::payloads_at_rate(dir.path(), 24, 44_100);
    // ~9s at 44.1kHz is ~388 packets; groups alternate 3/5/8 (avg 5.33), so group ~72 is ~9s.
    let mid_tags = container::tags_element(256);
    let mid_cues = container::empty_cues_element();

    for (name, between) in [("tags", mid_tags.as_slice()), ("cues", mid_cues.as_slice())] {
        let mkv = dir.path().join(format!("mid-{name}.mkv"));
        container::write_at_rate_with_layout(
            &mkv,
            &payloads,
            true,
            0,
            |_| 0,
            44_100,
            container::MkvLayout {
                before_info: &[],
                between_info_and_tracks: &[],
                before_cluster: &[],
                split_at_group: Some(72),
                between_clusters: between,
            },
        );
        let file_size = std::fs::metadata(&mkv).unwrap().len();
        let (port, _sent, _ranges, stop, server) = spawn_range_server(mkv.clone(), file_size);
        let strm = dir.path().join(format!("mid-{name}.strm"));
        std::fs::write(&strm, format!("http://127.0.0.1:{port}/mid-{name}.mkv\n")).unwrap();

        let local = capture(&mkv, 2_000, 14_000);
        let remote = capture(&strm, 2_000, 14_000);
        stop.store(true, Ordering::Release);
        let _ = server.join();

        assert_eq!(local.metrics.sample_count, Some(192_000));
        assert_eq!(remote.metrics.sample_count, local.metrics.sample_count);
        assert_eq!(remote.metrics.pcm_sha256, local.metrics.pcm_sha256);
        assert!(marker::boundary::evidence::complete_pcm(&remote));
    }

    // Control: file truly ending after 9s (single cluster + trailing Tags) reports only actual coverage.
    let short_payloads = container::payloads_at_rate(dir.path(), 9, 44_100);
    let short_mkv = dir.path().join("short-end-tags.mkv");
    container::write_at_rate(&short_mkv, &short_payloads, true, 0, |_| 0, 44_100);
    let file_size = std::fs::metadata(&short_mkv).unwrap().len();
    let (port, _sent, _ranges, stop, server) = spawn_range_server(short_mkv.clone(), file_size);
    let short_strm = dir.path().join("short-end-tags.strm");
    std::fs::write(&short_strm, format!("http://127.0.0.1:{port}/short.mkv\n")).unwrap();
    let short_local = capture(&short_mkv, 2_000, 14_000);
    let short_remote = capture(&short_strm, 2_000, 14_000);
    stop.store(true, Ordering::Release);
    let _ = server.join();
    assert_eq!(
        short_remote.metrics.sample_count,
        short_local.metrics.sample_count
    );
    assert!(!marker::boundary::evidence::complete_pcm(&short_remote));
}

#[test]
fn remote_falls_back_to_first_cluster_when_window_precedes_earliest_cue() {
    let dir = tempfile::tempdir().unwrap();
    let payloads = container::payloads_at_rate(dir.path(), 24, 44_100);

    for (name, void_before_cluster1) in [("no-void", 0usize), ("void-96k", 96 * 1024usize)] {
        let mkv = dir.path().join(format!("late-cue-{name}.mkv"));
        let c2_ts = container::write_with_cluster2_only_cues(
            &mkv,
            &payloads,
            44_100,
            72,
            void_before_cluster1,
        );
        assert_eq!(c2_ts, 8_916, "Cluster 2 should start at 8,916 ms");

        let file_size = std::fs::metadata(&mkv).unwrap().len();
        let (port, sent, ranges, stop, server) = spawn_range_server(mkv.clone(), file_size);
        let strm = dir.path().join(format!("late-cue-{name}.strm"));
        std::fs::write(&strm, format!("http://127.0.0.1:{port}/{name}.mkv\n")).unwrap();

        // 1) Window [2000, 14000) precedes earliest Cue (8,916 ms): must read from Cluster 1.
        let local_early = capture(&mkv, 2_000, 14_000);
        let remote_early = capture(&strm, 2_000, 14_000);
        assert_eq!(local_early.metrics.sample_count, Some(192_000));
        assert_eq!(remote_early.metrics.sample_count, Some(192_000));
        assert_eq!(
            remote_early.metrics.pcm_sha256,
            local_early.metrics.pcm_sha256
        );
        assert!(marker::boundary::evidence::complete_pcm(&remote_early));

        // 2) Window [10000, 18000) after Cue (8,916 ms): still uses Cue cleanly.
        let local_late = capture(&mkv, 10_000, 18_000);
        let remote_late = capture(&strm, 10_000, 18_000);
        assert_eq!(
            remote_late.metrics.sample_count,
            local_late.metrics.sample_count
        );
        assert_eq!(
            remote_late.metrics.pcm_sha256,
            local_late.metrics.pcm_sha256
        );
        assert!(marker::boundary::evidence::complete_pcm(&remote_late));

        // 3) With 96 KiB Void before Cluster 1, pure quantized capture skips the Void body.
        if void_before_cluster1 > 0 {
            sent.store(0, Ordering::Relaxed);
            ranges.lock().unwrap().clear();
            let source = local_early.metrics.source_facts.as_ref().unwrap();
            let fast = marker::fingerprint::capture::capture_from_source(
                &CaptureRequest {
                    path: strm,
                    window: SampleWindow::new(2_000, 14_000),
                    audio_stream_index: Some(0),
                    process_deadline_ms: 15_000,
                },
                source,
                &marker::WorkControl::default(),
                std::ffi::OsStr::new("ffmpeg"),
            )
            .unwrap();
            assert_eq!(fast.metrics.sample_count, Some(192_000));
            assert_eq!(fast.metrics.pcm_sha256, local_early.metrics.pcm_sha256);
            let transferred = sent.load(Ordering::Relaxed);
            assert!(
                transferred < file_size.saturating_sub(25_000),
                "{name}: 96 KiB Void before Cluster 1 should be skipped: sent={transferred}, file_size={file_size}, ranges={:?}",
                ranges.lock().unwrap()
            );
        }

        stop.store(true, Ordering::Release);
        let _ = server.join();
    }
}

#[derive(Clone, Copy)]
enum Head416Mode {
    ExactTotal,
    UnknownTotalExact416,
    UnknownTotalMissing416Range,
    UnknownTotalMismatch416,
    Initial416ZeroRead,
}

fn spawn_head_416_server(
    mkv: PathBuf,
    file_size: u64,
    mode: Head416Mode,
) -> (u16, RangeLog, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let ranges: RangeLog = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let ranges_srv = ranges.clone();
    let stop_srv = stop.clone();
    let server = std::thread::spawn(move || {
        while !stop_srv.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            };
            let mkv_c = mkv.clone();
            let ranges_c = ranges_srv.clone();
            std::thread::spawn(move || {
                let _ = stream.set_nonblocking(false);
                let mut req = [0u8; 4096];
                let Ok(n) = stream.read(&mut req) else { return };
                let header = String::from_utf8_lossy(&req[..n]);
                let (mut start, mut req_end) = (0u64, file_size.saturating_sub(1));
                let mut explicit_end = None;
                for line in header.lines() {
                    if let Some(val) = line
                        .strip_prefix("Range: bytes=")
                        .or_else(|| line.strip_prefix("range: bytes="))
                    {
                        let parts: Vec<&str> = val.trim().split('-').collect();
                        start = parts
                            .first()
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(0);
                        if let Some(e) = parts.get(1).and_then(|s| s.parse::<u64>().ok()) {
                            req_end = e;
                            explicit_end = Some(e);
                        }
                    }
                }
                ranges_c.lock().unwrap().push((start, explicit_end));
                if matches!(mode, Head416Mode::Initial416ZeroRead) {
                    let _ = stream.write_all(
                        b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */0\r\nConnection: close\r\n\r\n",
                    );
                    return;
                }
                if start >= file_size {
                    let resp = match mode {
                        Head416Mode::ExactTotal | Head416Mode::UnknownTotalExact416 => format!(
                            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{file_size}\r\nConnection: close\r\n\r\n"
                        ),
                        Head416Mode::UnknownTotalMissing416Range => {
                            "HTTP/1.1 416 Range Not Satisfiable\r\nConnection: close\r\n\r\n"
                                .to_string()
                        }
                        Head416Mode::UnknownTotalMismatch416 => format!(
                            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{}\r\nConnection: close\r\n\r\n",
                            file_size + 100
                        ),
                        Head416Mode::Initial416ZeroRead => unreachable!(),
                    };
                    let _ = stream.write_all(resp.as_bytes());
                    return;
                }
                let end = req_end.min(file_size - 1);
                let len = end - start + 1;
                let total_label = match mode {
                    Head416Mode::ExactTotal => file_size.to_string(),
                    _ => "*".to_string(),
                };
                let resp = format!(
                    "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{total_label}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
                );
                if stream.write_all(resp.as_bytes()).is_err() {
                    return;
                }
                let Ok(mut f) = std::fs::File::open(&mkv_c) else {
                    return;
                };
                if f.seek(SeekFrom::Start(start)).is_err() {
                    return;
                }
                let mut buf = vec![0u8; len as usize];
                if f.read_exact(&mut buf).is_ok() {
                    let _ = stream.write_all(&buf);
                }
            });
        }
    });
    (port, ranges, stop, server)
}

#[test]
fn remote_head_unknown_total_treats_exact_416_after_full_prefix_as_eof() {
    let dir = tempfile::tempdir().unwrap();
    let mkv = dir.path().join("short-aac.mkv");
    ff(
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=16x16:r=1:d=8",
            "-f",
            "lavfi",
            "-i",
            "anoisesrc=seed=42:sample_rate=44100:duration=8",
            "-ac",
            "2",
            "-c:v",
            "libx264",
            "-g",
            "1",
            "-c:a",
            "aac",
            "-b:a",
            "32k",
        ],
        &mkv,
    );
    let file_size = std::fs::metadata(&mkv).unwrap().len();
    assert!(
        file_size > 1_024 && file_size < 65_536,
        "fixture must fit inside initial 64 KiB head read (got {file_size} bytes)"
    );
    let local = capture(&mkv, 1_000, 7_000);
    let source = local.metrics.source_facts.as_ref().unwrap();
    assert_eq!(local.metrics.sample_count, Some(96_000));

    let run_mode = |name: &str, mode: Head416Mode| {
        let (port, ranges, stop, server) = spawn_head_416_server(mkv.clone(), file_size, mode);
        let strm = dir.path().join(format!("{name}.strm"));
        std::fs::write(&strm, format!("http://127.0.0.1:{port}/{name}.mkv\n")).unwrap();
        let res = marker::fingerprint::capture::capture_from_source(
            &CaptureRequest {
                path: strm,
                window: SampleWindow::new(1_000, 7_000),
                audio_stream_index: local.metrics.audio_stream_index,
                process_deadline_ms: 15_000,
            },
            source,
            &marker::WorkControl::default(),
            std::ffi::OsStr::new("ffmpeg"),
        );
        let seen = ranges.lock().unwrap().clone();
        stop.store(true, Ordering::Release);
        let _ = server.join();
        (res, seen)
    };

    let (exact_res, _) = run_mode("exact-total", Head416Mode::ExactTotal);
    let exact = exact_res.expect("206 with exact total must succeed");
    assert_eq!(exact.metrics.sample_count, Some(96_000));
    assert_eq!(exact.metrics.pcm_sha256, local.metrics.pcm_sha256);

    let (unknown_res, unknown_ranges) =
        run_mode("unknown-total-416", Head416Mode::UnknownTotalExact416);
    let unknown = unknown_res.expect("206 with '*' total followed by exact 416 must succeed");
    assert_eq!(unknown.metrics.sample_count, exact.metrics.sample_count);
    assert_eq!(unknown.metrics.pcm_sha256, exact.metrics.pcm_sha256);
    assert!(
        unknown_ranges.iter().any(|&(s, _)| s == file_size),
        "must have issued follow-up range at EOF offset {file_size}: {unknown_ranges:?}"
    );

    // Negative controls: invalid or premature 416 responses must still fail.
    for (name, mode) in [
        (
            "missing-416-range",
            Head416Mode::UnknownTotalMissing416Range,
        ),
        ("mismatch-416-total", Head416Mode::UnknownTotalMismatch416),
        ("initial-416-zero", Head416Mode::Initial416ZeroRead),
    ] {
        let (res, _) = run_mode(name, mode);
        assert!(
            res.is_err(),
            "control mode {name} must fail instead of returning Ok"
        );
    }
}
