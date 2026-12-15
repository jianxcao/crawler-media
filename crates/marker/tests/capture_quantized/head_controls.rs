use super::*;

#[test]
fn head_exception_requires_every_current_source_and_clock_fact() {
    let dir = tempfile::tempdir().unwrap();
    let payloads = container::payloads_seconds(dir.path(), 32);
    let path = dir.path().join("head.mka");
    container::write(&path, &payloads, false, 0, |_| 0);
    let captured = capture(&path, 0, 30_000);
    type Mutation = fn(&mut marker::CapturedFingerprint);
    let cases: &[(&str, Mutation)] = &[
        ("missing source", |c| c.metrics.source_facts = None),
        ("unknown format start", |c| {
            c.metrics
                .source_facts
                .as_mut()
                .unwrap()
                .format_start_time_us = None
        }),
        ("nonzero format start", |c| {
            c.metrics
                .source_facts
                .as_mut()
                .unwrap()
                .format_start_time_us = Some(1)
        }),
        ("unknown stream start", |c| {
            c.metrics.source_facts.as_mut().unwrap().stream_start_pts = None
        }),
        ("nonzero stream start", |c| {
            c.metrics.source_facts.as_mut().unwrap().stream_start_pts = Some(1)
        }),
        ("wrong stream", |c| c.metrics.audio_stream_index = Some(1)),
        ("wrong codec", |c| {
            c.metrics.source_facts.as_mut().unwrap().codec_name = Some("opus".into())
        }),
        ("unknown clock", |c| {
            c.metrics.source_facts.as_mut().unwrap().stream_time_base = None
        }),
        ("invalid", |c| {
            c.metrics.pcm_timeline = PcmTimeline::Invalid("leading loss".into())
        }),
        ("unknown", |c| c.metrics.pcm_timeline = PcmTimeline::Unknown),
        ("missing proof", |c| c.metrics.quantized_mapping = None),
        ("wide proof", |c| {
            let p = c.metrics.quantized_mapping.as_mut().unwrap();
            p.origin_min_us = -2000;
            p.origin_max_us = 2000;
        }),
        ("origin after zero", |c| {
            let p = c.metrics.quantized_mapping.as_mut().unwrap();
            p.origin_min_us = 1;
            p.origin_max_us = 999;
        }),
        ("wrong proof version", |c| {
            c.metrics.quantized_mapping.as_mut().unwrap().proof_version = 0
        }),
        ("wrong mapping version", |c| {
            c.metrics.time_mapping_version = 3
        }),
    ];
    for (label, change) in cases {
        let mut changed = captured.clone();
        change(&mut changed);
        assert_rejected(&changed, 0., label);
    }
}

#[test]
fn sub_tick_negative_head_origin_within_one_tick_covers_physical_zero_while_deeper_shift_is_rejected()
 {
    let dir = tempfile::tempdir().unwrap();
    let payloads = container::payloads_seconds(dir.path(), 32);
    let path = dir.path().join("head_subtick.mka");
    container::write(&path, &payloads, false, 0, |_| 0);
    let captured = capture(&path, 0, 30_000);

    // Real-world Matroska 1ms quantization on 44.1kHz AAC can place the proven
    // origin interval slightly below 0 within a single source tick (e.g. -497..-124us).
    let mut sub_tick = captured.clone();
    let p = sub_tick.metrics.quantized_mapping.as_mut().unwrap();
    p.origin_min_us = -497;
    p.origin_max_us = -124;
    assert!(
        marker::boundary::evidence::complete_pcm(&sub_tick),
        "sub-tick negative head origin covers t=0 with zero leading gap"
    );
    assert!(
        marker::boundary::evidence::capture_origin_covers_request_start(&sub_tick),
        "sub-tick negative head origin covers requested start_ms=0"
    );
    assert!(
        marker::boundary::evidence::complete_guards(
            &sub_tick,
            marker::boundary::Interval {
                start_ms: 0,
                end_ms: 20_000,
            },
            marker::SegmentKind::Intro,
            Some(32_000),
            &marker::boundary::BoundaryPolicy::default(),
        ),
        "physical head intro must pass guards under sub-tick negative origin"
    );

    // A deeper shift reaching -source_tick_us (-1000us) or beyond must remain rejected.
    let mut at_tick = captured.clone();
    let p = at_tick.metrics.quantized_mapping.as_mut().unwrap();
    p.origin_min_us = -1500;
    p.origin_max_us = -1000;
    assert_rejected(&at_tick, 0., "origin at or below -source_tick_us");
}

#[test]
fn real_leading_loss_interior_and_tail_guards_are_never_borrowed() {
    let dir = tempfile::tempdir().unwrap();
    let payloads = container::payloads_seconds(dir.path(), 32);
    let path = dir.path().join("head.mka");
    container::write(&path, &payloads, false, 0, |_| 0);
    let captured = capture(&path, 0, 30_000);
    assert_rejected(&capture(&path, 1_013, 30_000), 0., "interior source window");
    assert_rejected(
        &capture(&path, 0, 29_000),
        9.,
        "interior right edge cannot borrow EOF",
    );
    let mut missing_interior = captured.clone();
    missing_interior.window.start_ms = 1;
    assert_rejected(&missing_interior, 0., "shifted requested window");
    container::write(&path, &payloads[..1000], false, 5000, |_| 0);
    let leading = capture(&path, 0, 30_000);
    assert_ne!(
        leading
            .metrics
            .source_facts
            .as_ref()
            .unwrap()
            .stream_start_pts,
        Some(0)
    );
    assert_rejected(&leading, 0., "real leading loss");
    for direction in [-1, 1] {
        container::write(&path, &payloads, false, 0, |group| {
            if group >= 12 { direction * 8 } else { 0 }
        });
        let error = marker::ChromaprintEngine
            .capture_window(&CaptureRequest {
                path: path.clone(),
                window: SampleWindow::new(0, 30_000),
                audio_stream_index: None,
                process_deadline_ms: 30_000,
            })
            .unwrap_err();
        assert!(
            error.message.contains("source_block_clock_discontinuity"),
            "{error}"
        );
        assert!(error.metrics.quantized_mapping.is_none());
    }
}

#[test]
fn head_precision_never_expands_a_candidate_or_overrides_conflicting_chapters() {
    let dir = tempfile::tempdir().unwrap();
    let payloads = container::payloads_seconds(dir.path(), 32);
    let path = dir.path().join("head.mka");
    container::write(&path, &payloads, false, 0, |_| 0);
    let captured = capture(&path, 0, 30_000);
    let policy = SamplingPolicy::default();
    assert!(
        !marker::boundary::evidence::complete_guards(
            &captured,
            Interval {
                start_ms: 0,
                end_ms: 19_999
            },
            SegmentKind::Intro,
            Some(30_000),
            &policy.boundary,
        ),
        "the physical-head guard cannot cover an unmeasured candidate coordinate"
    );
    let evidence = episodes(std::iter::repeat_n(captured, 3));
    let interval = Interval {
        start_ms: 1,
        end_ms: 19_999,
    };
    let chapters = vec![interval, interval];
    let chapter_map = evidence
        .iter()
        .map(|e| (e.ledger_id.clone(), chapters.clone()))
        .collect();
    let reviewed = marker::matcher::verify_season_fingerprints_with(
        &Candidate(true, 0.),
        &evidence,
        &chapter_map,
        &policy,
    );
    assert!(
        reviewed
            .iter()
            .all(|outcome| matches!(outcome.decision, FingerprintDecision::Uncertain(_)))
    );
    let outcome = marker::adaptive::verify_template_window_with_chapters(
        &Candidate(true, 0.),
        &evidence[2],
        &templates(&evidence, interval),
        &policy,
        &chapters,
    );
    assert!(matches!(
        outcome,
        VerificationOutcome::NeedsFullWindow { .. }
    ));
}

#[test]
fn head_window_remote_redirect_honors_capture_deadline_cancel_and_slot_release() {
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().unwrap();
    let mkv = dir.path().join("head-redirect.mkv");
    ff(
        &[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100:duration=10",
            "-ac",
            "2",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
        ],
        &mkv,
    );
    let local = capture(&mkv, 0, 4_000);
    let source = local.metrics.source_facts.as_ref().unwrap().clone();
    let file_size = std::fs::metadata(&mkv).unwrap().len();

    // Target file server serving normal Range requests.
    let target_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target_port = target_listener.local_addr().unwrap().port();
    target_listener.set_nonblocking(true).unwrap();
    let stop_target = Arc::new(AtomicBool::new(false));
    let stop_t = stop_target.clone();
    let mkv_t = mkv.clone();
    let target_srv = std::thread::spawn(move || {
        while !stop_t.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = target_listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let mkv_c = mkv_t.clone();
            std::thread::spawn(move || {
                let _ = stream.set_nonblocking(false);
                let mut req = [0u8; 4096];
                let Ok(n) = stream.read(&mut req) else { return };
                let header = String::from_utf8_lossy(&req[..n]);
                let (mut start, mut end, mut is_range) = (0u64, file_size - 1, false);
                for line in header.lines() {
                    if let Some(val) = line
                        .strip_prefix("Range: bytes=")
                        .or_else(|| line.strip_prefix("range: bytes="))
                    {
                        let parts: Vec<&str> = val.trim().split('-').collect();
                        start = parts.first().and_then(|s| s.parse().ok()).unwrap_or(0);
                        if let Some(e) = parts.get(1).and_then(|s| s.parse::<u64>().ok()) {
                            end = e.min(file_size - 1);
                        }
                        is_range = true;
                    }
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
                let (mut rem, mut buf) = (len, [0u8; 16_384]);
                while rem > 0 {
                    let want = (rem as usize).min(buf.len());
                    let Ok(r) = f.read(&mut buf[..want]) else {
                        break;
                    };
                    if r == 0 || stream.write_all(&buf[..r]).is_err() {
                        break;
                    }
                    rem -= r as u64;
                }
            });
        }
    });

    // Redirector server that pauses on `/slow-*` for 1.25s and immediately 302s `/fast`.
    let redir_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let redir_port = redir_listener.local_addr().unwrap().port();
    redir_listener.set_nonblocking(true).unwrap();
    let stop_redir = Arc::new(AtomicBool::new(false));
    let stop_r = stop_redir.clone();
    let fast_hits = Arc::new(AtomicUsize::new(0));
    let fast_hits_r = fast_hits.clone();
    let (arrived_tx, arrived_rx) = mpsc::channel::<String>();
    let release_slow = Arc::new(AtomicBool::new(false));
    let release_r = release_slow.clone();
    let redir_srv = std::thread::spawn(move || {
        while !stop_r.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = redir_listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let tx = arrived_tx.clone();
            let rel = release_r.clone();
            let stop_c = stop_r.clone();
            let hits = fast_hits_r.clone();
            std::thread::spawn(move || {
                let _ = stream.set_nonblocking(false);
                let mut req = [0u8; 2048];
                let Ok(n) = stream.read(&mut req) else { return };
                let first_line = String::from_utf8_lossy(&req[..n])
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_string();
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                if path.starts_with("/slow-") {
                    let _ = tx.send(path.to_string());
                    let started = Instant::now();
                    while started.elapsed() < Duration::from_millis(1_250)
                        && !stop_c.load(Ordering::Acquire)
                        && !rel.load(Ordering::Acquire)
                    {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                } else {
                    hits.fetch_add(1, Ordering::AcqRel);
                }
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{target_port}/media.mkv\r\nCache-Control: max-age=60\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
            });
        }
    });

    // 1) Deadline 150 ms during cold-cache bytes=0-0 redirect must return Timeout before 1.25s.
    let timeout_strm = dir.path().join("slow-timeout.strm");
    std::fs::write(
        &timeout_strm,
        format!("http://127.0.0.1:{redir_port}/slow-timeout\n"),
    )
    .unwrap();
    let started = Instant::now();
    let timeout_err = marker::fingerprint::capture::capture_from_source(
        &CaptureRequest {
            path: timeout_strm,
            window: SampleWindow::new(0, 4_000),
            audio_stream_index: Some(0),
            process_deadline_ms: 150,
        },
        &source,
        &marker::WorkControl::default(),
        std::ffi::OsStr::new("ffmpeg"),
    )
    .unwrap_err();
    let timeout_elapsed = started.elapsed();
    let seen = arrived_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("redirect request must have arrived");
    assert_eq!(seen, "/slow-timeout");
    assert_eq!(timeout_err.kind, marker::CaptureFailureKind::Timeout);
    assert!(
        timeout_elapsed < Duration::from_millis(900),
        "head redirect timeout waited for server instead of deadline: {timeout_elapsed:?}"
    );

    // 2) Cancel 100 ms after request arrives must return Cancelled before 1.25s.
    let cancel_strm = dir.path().join("slow-cancel.strm");
    std::fs::write(
        &cancel_strm,
        format!("http://127.0.0.1:{redir_port}/slow-cancel\n"),
    )
    .unwrap();
    let control = marker::WorkControl::default();
    let cancel_ctl = control.clone();
    let cancel_driver = std::thread::spawn(move || {
        let seen = arrived_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("cancel redirect request must arrive");
        assert_eq!(seen, "/slow-cancel");
        std::thread::sleep(Duration::from_millis(100));
        cancel_ctl.cancel();
    });
    let started = Instant::now();
    let cancel_err = marker::fingerprint::capture::capture_from_source(
        &CaptureRequest {
            path: cancel_strm,
            window: SampleWindow::new(0, 4_000),
            audio_stream_index: Some(0),
            process_deadline_ms: 10_000,
        },
        &source,
        &control,
        std::ffi::OsStr::new("ffmpeg"),
    )
    .unwrap_err();
    let cancel_elapsed = started.elapsed();
    cancel_driver.join().unwrap();
    assert_eq!(cancel_err.kind, marker::CaptureFailureKind::Cancelled);
    assert!(
        cancel_elapsed < Duration::from_millis(900),
        "head redirect cancel waited for server instead of WorkControl: {cancel_elapsed:?}"
    );

    // 3) Remote read slot is released and cold-cache success + warm cache hit both work.
    let fast_strm = dir.path().join("fast.strm");
    std::fs::write(&fast_strm, format!("http://127.0.0.1:{redir_port}/fast\n")).unwrap();
    let cold_ok = marker::fingerprint::capture::capture_from_source(
        &CaptureRequest {
            path: fast_strm.clone(),
            window: SampleWindow::new(0, 4_000),
            audio_stream_index: Some(0),
            process_deadline_ms: 15_000,
        },
        &source,
        &marker::WorkControl::default(),
        std::ffi::OsStr::new("ffmpeg"),
    )
    .unwrap();
    assert_eq!(cold_ok.metrics.sample_count, local.metrics.sample_count);
    assert_eq!(cold_ok.metrics.pcm_sha256, local.metrics.pcm_sha256);
    assert_eq!(fast_hits.load(Ordering::Acquire), 1);

    let warm_ok = marker::fingerprint::capture::capture_from_source(
        &CaptureRequest {
            path: fast_strm,
            window: SampleWindow::new(0, 4_000),
            audio_stream_index: Some(0),
            process_deadline_ms: 15_000,
        },
        &source,
        &marker::WorkControl::default(),
        std::ffi::OsStr::new("ffmpeg"),
    )
    .unwrap();
    assert_eq!(warm_ok.metrics.pcm_sha256, local.metrics.pcm_sha256);
    assert_eq!(
        fast_hits.load(Ordering::Acquire),
        1,
        "warm redirect cache must avoid hitting redirector again"
    );

    release_slow.store(true, Ordering::Release);
    stop_redir.store(true, Ordering::Release);
    stop_target.store(true, Ordering::Release);
    let _ = redir_srv.join();
    let _ = target_srv.join();
}
