use super::*;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

fn build_ffmpeg_aac_mkv(path: &Path, duration_secs: u32) {
    ff(
        &[
            "-f",
            "lavfi",
            "-i",
            &format!("color=c=black:s=16x16:r=1:d={duration_secs}"),
            "-f",
            "lavfi",
            "-i",
            &format!("anoisesrc=seed=42:sample_rate=44100:duration={duration_secs}"),
            "-ac",
            "2",
            "-c:v",
            "libx264",
            "-g",
            "1",
            "-c:a",
            "aac",
        ],
        path,
    );
}

#[derive(Clone, Copy)]
enum RangeServerBehavior {
    Capped {
        max_chunk: u64,
    },
    TruncateAfter {
        declared_max_chunk: u64,
        actual_send: u64,
    },
    BlockSecondChunk {
        max_chunk: u64,
    },
    Fixed200 {
        send_content_length: bool,
        truncate_after: Option<u64>,
        block_after: Option<u64>,
    },
}

struct CappedServer {
    port: u16,
    requests: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for CappedServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn spawn_capped_range_server(
    mkv: PathBuf,
    file_size: u64,
    behavior: RangeServerBehavior,
    second_chunk_arrived: Option<mpsc::Sender<()>>,
    release_second_chunk: Option<Arc<AtomicBool>>,
) -> CappedServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let req_srv = requests.clone();
    let stop_srv = stop.clone();
    let handle = std::thread::spawn(move || {
        while !stop_srv.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let mkv_c = mkv.clone();
            let req_c = req_srv.clone();
            let stop_c = stop_srv.clone();
            let arrived_c = second_chunk_arrived.clone();
            let release_c = release_second_chunk.clone();
            std::thread::spawn(move || {
                let _ = stream.set_nonblocking(false);
                let mut req = [0u8; 4096];
                let Ok(n) = stream.read(&mut req) else { return };
                let header = String::from_utf8_lossy(&req[..n]);
                let (mut start, mut req_end, mut is_range) = (0u64, file_size - 1, false);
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
                            req_end = e.min(file_size - 1);
                        }
                        is_range = true;
                    }
                }
                if let RangeServerBehavior::Fixed200 {
                    send_content_length,
                    truncate_after,
                    block_after,
                } = behavior
                {
                    let is_redirect_probe = is_range && start == 0 && req_end == 0;
                    if !is_redirect_probe {
                        req_c.fetch_add(1, Ordering::AcqRel);
                    }
                    let resp = if send_content_length {
                        format!(
                            "HTTP/1.1 200 OK\r\nAccept-Ranges: none\r\nContent-Length: {file_size}\r\nConnection: close\r\n\r\n"
                        )
                    } else {
                        "HTTP/1.1 200 OK\r\nAccept-Ranges: none\r\nConnection: close\r\n\r\n"
                            .to_string()
                    };
                    if stream.write_all(resp.as_bytes()).is_err() || is_redirect_probe {
                        return;
                    }
                    let Ok(mut f) = std::fs::File::open(&mkv_c) else {
                        return;
                    };
                    let limit = truncate_after.unwrap_or(file_size).min(file_size);
                    let (mut sent, mut buf) = (0u64, [0u8; 16_384]);
                    let mut blocked = false;
                    while sent < limit {
                        if !blocked
                            && let Some(at) = block_after
                            && sent >= at
                        {
                            blocked = true;
                            if let Some(tx) = arrived_c.as_ref() {
                                let _ = tx.send(());
                            }
                            let started = Instant::now();
                            while started.elapsed() < Duration::from_secs(3)
                                && !stop_c.load(Ordering::Acquire)
                                && !release_c
                                    .as_ref()
                                    .is_some_and(|flag| flag.load(Ordering::Acquire))
                            {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                        }
                        let want = ((limit - sent) as usize).min(buf.len());
                        let Ok(r) = f.read(&mut buf[..want]) else {
                            break;
                        };
                        if r == 0 || stream.write_all(&buf[..r]).is_err() {
                            break;
                        }
                        sent += r as u64;
                    }
                    return;
                }
                if start >= file_size {
                    let _ = stream.write_all(
                        b"HTTP/1.1 416 Range Not Satisfiable\r\nConnection: close\r\n\r\n",
                    );
                    return;
                }
                let is_open_cluster_req = is_range && start > 0 && req_end == file_size - 1;
                if is_open_cluster_req {
                    let count = req_c.fetch_add(1, Ordering::AcqRel) + 1;
                    if let RangeServerBehavior::BlockSecondChunk { .. } = behavior
                        && count >= 2
                    {
                        if let Some(tx) = arrived_c {
                            let _ = tx.send(());
                        }
                        let started = Instant::now();
                        while started.elapsed() < Duration::from_secs(3)
                            && !stop_c.load(Ordering::Acquire)
                            && !release_c
                                .as_ref()
                                .is_some_and(|flag| flag.load(Ordering::Acquire))
                        {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                    }
                }
                let (end, actual_cap) = match behavior {
                    RangeServerBehavior::Capped { max_chunk }
                    | RangeServerBehavior::BlockSecondChunk { max_chunk } => {
                        let capped = req_end.min(start.saturating_add(max_chunk - 1));
                        (capped, capped - start + 1)
                    }
                    RangeServerBehavior::TruncateAfter {
                        declared_max_chunk,
                        actual_send,
                    } => {
                        let capped = req_end.min(start.saturating_add(declared_max_chunk - 1));
                        let declared_len = capped - start + 1;
                        let send_len = if start > 0 {
                            declared_len.min(actual_send)
                        } else {
                            declared_len
                        };
                        (capped, send_len)
                    }
                    RangeServerBehavior::Fixed200 { .. } => unreachable!(),
                };
                let declared_len = end - start + 1;
                let resp = if is_range {
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{file_size}\r\nContent-Length: {declared_len}\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {declared_len}\r\nConnection: close\r\n\r\n"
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
                let (mut rem, mut buf) = (actual_cap, [0u8; 16_384]);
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
    CappedServer {
        port,
        requests,
        stop,
        handle: Some(handle),
    }
}

#[test]
fn remote_ffmpeg_aac_with_codec_delay_preserves_contiguous_preroll() {
    let dir = tempfile::tempdir().unwrap();
    let mkv = dir.path().join("ffmpeg-aac-44100.mkv");
    build_ffmpeg_aac_mkv(&mkv, 12);
    let file_size = std::fs::metadata(&mkv).unwrap().len();
    let (port, _sent, _ranges, stop, server) = spawn_range_server(mkv.clone(), file_size);
    let strm = dir.path().join("ffmpeg-aac-44100.strm");
    std::fs::write(&strm, format!("http://127.0.0.1:{port}/aac.mkv\n")).unwrap();

    for (start_ms, end_ms, expected_samples) in [
        (883, 8_500, Some(121_872u64)),
        (976, 8_500, Some(120_384u64)),
        (1_092, 8_500, Some(118_528u64)),
        (1_093, 8_500, Some(118_512u64)),
    ] {
        let local = capture(&mkv, start_ms, end_ms);
        let remote = capture(&strm, start_ms, end_ms);
        assert_eq!(
            remote.metrics.sample_count, expected_samples,
            "start_ms={start_ms}: sample count mismatch (local={:?})",
            local.metrics.sample_count
        );
        assert_eq!(
            remote.metrics.sample_count, local.metrics.sample_count,
            "start_ms={start_ms}: remote sample count must match local"
        );
        assert_eq!(
            remote.metrics.pcm_sha256, local.metrics.pcm_sha256,
            "start_ms={start_ms}: remote PCM digest must match local\nlocal={:?}\nremote={:?}",
            local.metrics.quantized_mapping, remote.metrics.quantized_mapping,
        );
        assert!(
            marker::boundary::evidence::complete_pcm(&remote),
            "start_ms={start_ms}: remote must have complete_pcm"
        );
        assert_eq!(remote.window, local.window);
    }

    stop.store(true, Ordering::Release);
    let _ = server.join();
}

#[test]
fn remote_continues_capped_http_206_across_headers_and_clusters() {
    let dir = tempfile::tempdir().unwrap();
    let mkv = dir.path().join("capped-206.mkv");
    build_ffmpeg_aac_mkv(&mkv, 12);
    let file_size = std::fs::metadata(&mkv).unwrap().len();
    assert!(
        file_size > 130_000,
        "fixture must span multiple 64 KiB ranges: {file_size}"
    );
    let local = capture(&mkv, 1_000, 8_500);
    assert_eq!(local.metrics.sample_count, Some(120_000));
    let source = local.metrics.source_facts.as_ref().unwrap();

    // 1) 64 KiB cap (splits open cluster stream across multiple 206 responses) and
    // 2) 1024 B cap (splits inside EBML header elements and mid-audio blocks).
    for (label, cap) in [("64k", 64 * 1024u64), ("1k", 1024u64)] {
        let srv = spawn_capped_range_server(
            mkv.clone(),
            file_size,
            RangeServerBehavior::Capped { max_chunk: cap },
            None,
            None,
        );
        let strm = dir.path().join(format!("capped-{label}.strm"));
        std::fs::write(&strm, format!("http://127.0.0.1:{}/capped.mkv\n", srv.port)).unwrap();
        let remote = marker::fingerprint::capture::capture_from_source(
            &CaptureRequest {
                path: strm,
                window: SampleWindow::new(1_000, 8_500),
                audio_stream_index: Some(source.audio_stream_index),
                process_deadline_ms: 15_000,
            },
            source,
            &marker::WorkControl::default(),
            std::ffi::OsStr::new("ffmpeg"),
        )
        .unwrap_or_else(|e| panic!("{label} cap failed: {e:?}"));
        assert_eq!(remote.metrics.sample_count, Some(120_000));
        assert_eq!(remote.metrics.pcm_sha256, local.metrics.pcm_sha256);
        assert!(marker::boundary::evidence::complete_pcm(&remote));
        assert!(
            srv.requests.load(Ordering::Acquire) >= 2,
            "{label}: expected multi-chunk continuation"
        );
    }

    // 3) True premature truncation (body ends before declared Content-Range end) must fail.
    let trunc_srv = spawn_capped_range_server(
        mkv.clone(),
        file_size,
        RangeServerBehavior::TruncateAfter {
            declared_max_chunk: 64 * 1024,
            actual_send: 8 * 1024,
        },
        None,
        None,
    );
    let trunc_strm = dir.path().join("capped-trunc.strm");
    std::fs::write(
        &trunc_strm,
        format!("http://127.0.0.1:{}/trunc.mkv\n", trunc_srv.port),
    )
    .unwrap();
    let trunc_err = marker::fingerprint::capture::capture_from_source(
        &CaptureRequest {
            path: trunc_strm,
            window: SampleWindow::new(1_000, 8_500),
            audio_stream_index: Some(source.audio_stream_index),
            process_deadline_ms: 15_000,
        },
        source,
        &marker::WorkControl::default(),
        std::ffi::OsStr::new("ffmpeg"),
    )
    .unwrap_err();
    assert_eq!(trunc_err.kind, marker::CaptureFailureKind::Decode);

    // 4) True EOF under 64 KiB cap matches local short capture cleanly.
    let short_mkv = dir.path().join("short-capped.mkv");
    build_ffmpeg_aac_mkv(&short_mkv, 6);
    let short_size = std::fs::metadata(&short_mkv).unwrap().len();
    let short_local = capture(&short_mkv, 1_000, 8_500);
    let short_source = short_local.metrics.source_facts.as_ref().unwrap();
    let short_srv = spawn_capped_range_server(
        short_mkv,
        short_size,
        RangeServerBehavior::Capped {
            max_chunk: 16 * 1024,
        },
        None,
        None,
    );
    let short_strm = dir.path().join("short-capped.strm");
    std::fs::write(
        &short_strm,
        format!("http://127.0.0.1:{}/short.mkv\n", short_srv.port),
    )
    .unwrap();
    let short_remote = marker::fingerprint::capture::capture_from_source(
        &CaptureRequest {
            path: short_strm,
            window: SampleWindow::new(1_000, 8_500),
            audio_stream_index: Some(short_source.audio_stream_index),
            process_deadline_ms: 15_000,
        },
        short_source,
        &marker::WorkControl::default(),
        std::ffi::OsStr::new("ffmpeg"),
    )
    .unwrap();
    assert_eq!(
        short_remote.metrics.sample_count,
        short_local.metrics.sample_count
    );
    assert_eq!(
        short_remote.metrics.pcm_sha256,
        short_local.metrics.pcm_sha256
    );
    assert!(!marker::boundary::evidence::complete_pcm(&short_remote));

    // 5) Cancellation while awaiting the 2nd chunk exits promptly with Cancelled.
    let (tx, rx) = mpsc::channel();
    let release = Arc::new(AtomicBool::new(false));
    let cancel_srv = spawn_capped_range_server(
        mkv.clone(),
        file_size,
        RangeServerBehavior::BlockSecondChunk {
            max_chunk: 32 * 1024,
        },
        Some(tx),
        Some(release.clone()),
    );
    let cancel_strm = dir.path().join("capped-cancel.strm");
    std::fs::write(
        &cancel_strm,
        format!("http://127.0.0.1:{}/cancel.mkv\n", cancel_srv.port),
    )
    .unwrap();
    let control = marker::WorkControl::default();
    let cancel_ctl = control.clone();
    let cancel_thread = std::thread::spawn(move || {
        rx.recv_timeout(Duration::from_secs(5))
            .expect("second range chunk must arrive");
        cancel_ctl.cancel();
    });
    let started = Instant::now();
    let cancel_err = marker::fingerprint::capture::capture_from_source(
        &CaptureRequest {
            path: cancel_strm,
            window: SampleWindow::new(1_000, 8_500),
            audio_stream_index: Some(source.audio_stream_index),
            process_deadline_ms: 15_000,
        },
        source,
        &control,
        std::ffi::OsStr::new("ffmpeg"),
    )
    .unwrap_err();
    let elapsed = started.elapsed();
    release.store(true, Ordering::Release);
    cancel_thread.join().unwrap();
    assert_eq!(cancel_err.kind, marker::CaptureFailureKind::Cancelled);
    assert!(
        elapsed < Duration::from_secs(2),
        "cancellation during 2nd chunk must exit before server releases: {elapsed:?}"
    );
}

fn fixture_aac_delay_2112() -> PathBuf {
    // Generated reproducibly on macOS via:
    // ffmpeg -y -hide_banner -v error \
    //   -f lavfi -i color=c=black:s=16x16:r=1:d=10 \
    //   -f lavfi -i anoisesrc=seed=42:sample_rate=48000:duration=10 \
    //   -ac 2 -c:v libx264 -g 1 -c:a aac_at -b:a 128k \
    //   crates/marker/tests/fixtures/aac-lc-delay-2112.mkv
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/aac-lc-delay-2112.mkv")
}

#[test]
fn remote_aac_codec_delay_2112_preroll_matches_local_across_starts_and_lacing() {
    let dir = tempfile::tempdir().unwrap();
    let mkv = fixture_aac_delay_2112();
    let file_size = std::fs::metadata(&mkv).unwrap().len();
    let (port, _sent, _ranges, stop, server) = spawn_range_server(mkv.clone(), file_size);
    let strm = dir.path().join("aac-2112.strm");
    std::fs::write(&strm, format!("http://127.0.0.1:{port}/aac2112.mkv\n")).unwrap();

    // Required exact assertion for 48 kHz 2112-sample CodecDelay fixture on [511, 8000) ms:
    let local = capture(&mkv, 511, 8_000);
    let remote = capture(&strm, 511, 8_000);
    assert_eq!(local.metrics.sample_count, Some(119_824));
    assert_eq!(remote.metrics.sample_count, local.metrics.sample_count);
    assert!(local.metrics.pcm_sha256.is_some());
    assert_eq!(remote.metrics.pcm_sha256, local.metrics.pcm_sha256);
    assert!(marker::boundary::evidence::complete_pcm(&remote));

    // Additional start boundaries covering straddling and non-straddling blocks:
    for start_ms in [533i64, 554, 1_000] {
        let loc = capture(&mkv, start_ms, 8_000);
        let rem = capture(&strm, start_ms, 8_000);
        assert_eq!(
            rem.metrics.sample_count, loc.metrics.sample_count,
            "start_ms={start_ms}: sample count mismatch"
        );
        assert!(loc.metrics.pcm_sha256.is_some());
        assert_eq!(
            rem.metrics.pcm_sha256, loc.metrics.pcm_sha256,
            "start_ms={start_ms}: remote PCM digest must match local"
        );
        assert!(marker::boundary::evidence::complete_pcm(&rem));
    }

    stop.store(true, Ordering::Release);
    let _ = server.join();
}

fn spawn_over_budget_200_mkv_server(header_prefix: Vec<u8>) -> CappedServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let req_srv = requests.clone();
    let stop_srv = stop.clone();
    let handle = std::thread::spawn(move || {
        let zeros = vec![0u8; 64 * 1024];
        while !stop_srv.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let hdr = header_prefix.clone();
            let req_c = req_srv.clone();
            let stop_c = stop_srv.clone();
            let z = zeros.clone();
            std::thread::spawn(move || {
                let _ = stream.set_nonblocking(false);
                let mut req = [0u8; 4096];
                let Ok(n) = stream.read(&mut req) else {
                    return;
                };
                let header = String::from_utf8_lossy(&req[..n]);
                let is_redirect_probe = header.contains("Range: bytes=0-0\r\n")
                    || header.contains("range: bytes=0-0\r\n");
                if !is_redirect_probe {
                    req_c.fetch_add(1, Ordering::AcqRel);
                }
                let resp = "HTTP/1.1 200 OK\r\nAccept-Ranges: none\r\nConnection: close\r\n\r\n";
                if stream.write_all(resp.as_bytes()).is_err()
                    || is_redirect_probe
                    || stream.write_all(&hdr).is_err()
                {
                    return;
                }
                // Void element (ID=0xEC) with size = 600 MiB (exceeds 512 MiB scan budget).
                let void_sz: u64 = 600 * 1024 * 1024;
                let mut void_hdr = vec![0xECu8];
                let enc_sz = (void_sz | (1u64 << 56)).to_be_bytes();
                void_hdr.extend_from_slice(&enc_sz);
                if stream.write_all(&void_hdr).is_err() {
                    return;
                }
                let mut rem = void_sz;
                while rem > 0 && !stop_c.load(Ordering::Acquire) {
                    let want = (rem as usize).min(z.len());
                    if stream.write_all(&z[..want]).is_err() {
                        break;
                    }
                    rem -= want as u64;
                }
            });
        }
    });
    CappedServer {
        port,
        requests,
        stop,
        handle: Some(handle),
    }
}

#[test]
fn remote_http_200_accept_ranges_none_uses_bounded_sequential_stream() {
    let dir = tempfile::tempdir().unwrap();
    let mkv = dir.path().join("fixed-200-44100.mkv");
    build_ffmpeg_aac_mkv(&mkv, 12);
    let file_size = std::fs::metadata(&mkv).unwrap().len();
    let local = capture(&mkv, 1_000, 8_000);
    assert_eq!(local.metrics.sample_count, Some(112_000));
    assert!(local.metrics.pcm_sha256.is_some());
    let source = local.metrics.source_facts.as_ref().unwrap();

    // 1) Fixed 200 OK + Accept-Ranges: none (both WITH and WITHOUT Content-Length) must succeed
    //    in a single HTTP download with bit-exact 112,000 samples & matching PCM SHA-256.
    for send_cl in [true, false] {
        let srv = spawn_capped_range_server(
            mkv.clone(),
            file_size,
            RangeServerBehavior::Fixed200 {
                send_content_length: send_cl,
                truncate_after: None,
                block_after: None,
            },
            None,
            None,
        );
        let strm = dir.path().join(format!("fixed200-cl-{send_cl}.strm"));
        std::fs::write(&strm, format!("http://127.0.0.1:{}/seq.mkv\n", srv.port)).unwrap();
        let remote = marker::fingerprint::capture::capture_from_source(
            &CaptureRequest {
                path: strm,
                window: SampleWindow::new(1_000, 8_000),
                audio_stream_index: Some(source.audio_stream_index),
                process_deadline_ms: 15_000,
            },
            source,
            &marker::WorkControl::default(),
            std::ffi::OsStr::new("ffmpeg"),
        )
        .unwrap_or_else(|e| panic!("Fixed200(cl={send_cl}) failed: {e:?}"));
        assert_eq!(remote.metrics.sample_count, Some(112_000));
        assert_eq!(remote.metrics.pcm_sha256, local.metrics.pcm_sha256);
        assert!(marker::boundary::evidence::complete_pcm(&remote));
        assert_eq!(
            srv.requests.load(Ordering::Acquire),
            1,
            "Fixed200(cl={send_cl}) must NOT issue a second full-file download"
        );
    }

    // 2) Truncated HTTP 200 body before window end must fail with Decode.
    let trunc_srv = spawn_capped_range_server(
        mkv.clone(),
        file_size,
        RangeServerBehavior::Fixed200 {
            send_content_length: true,
            truncate_after: Some(file_size / 3),
            block_after: None,
        },
        None,
        None,
    );
    let trunc_strm = dir.path().join("fixed200-trunc.strm");
    std::fs::write(
        &trunc_strm,
        format!("http://127.0.0.1:{}/trunc.mkv\n", trunc_srv.port),
    )
    .unwrap();
    let trunc_err = marker::fingerprint::capture::capture_from_source(
        &CaptureRequest {
            path: trunc_strm,
            window: SampleWindow::new(1_000, 8_000),
            audio_stream_index: Some(source.audio_stream_index),
            process_deadline_ms: 15_000,
        },
        source,
        &marker::WorkControl::default(),
        std::ffi::OsStr::new("ffmpeg"),
    )
    .unwrap_err();
    assert_eq!(trunc_err.kind, marker::CaptureFailureKind::Decode);
    assert_eq!(trunc_srv.requests.load(Ordering::Acquire), 1);

    // 3) Cancellation mid-200 stream exits promptly with Cancelled.
    let (tx, rx) = mpsc::channel();
    let release = Arc::new(AtomicBool::new(false));
    let cancel_srv = spawn_capped_range_server(
        mkv.clone(),
        file_size,
        RangeServerBehavior::Fixed200 {
            send_content_length: true,
            truncate_after: None,
            block_after: Some(32 * 1024),
        },
        Some(tx),
        Some(release.clone()),
    );
    let cancel_strm = dir.path().join("fixed200-cancel.strm");
    std::fs::write(
        &cancel_strm,
        format!("http://127.0.0.1:{}/cancel.mkv\n", cancel_srv.port),
    )
    .unwrap();
    let ctl = marker::WorkControl::default();
    let ctl_c = ctl.clone();
    let ct = std::thread::spawn(move || {
        rx.recv_timeout(Duration::from_secs(5))
            .expect("200 stream must reach block point");
        ctl_c.cancel();
    });
    let started = Instant::now();
    let cancel_err = marker::fingerprint::capture::capture_from_source(
        &CaptureRequest {
            path: cancel_strm,
            window: SampleWindow::new(1_000, 8_000),
            audio_stream_index: Some(source.audio_stream_index),
            process_deadline_ms: 15_000,
        },
        source,
        &ctl,
        std::ffi::OsStr::new("ffmpeg"),
    )
    .unwrap_err();
    let elapsed = started.elapsed();
    release.store(true, Ordering::Release);
    ct.join().unwrap();
    assert_eq!(cancel_err.kind, marker::CaptureFailureKind::Cancelled);
    assert!(elapsed < Duration::from_secs(2));
    assert_eq!(cancel_srv.requests.load(Ordering::Acquire), 1);

    // 4) Target beyond 512 MiB sequential scan budget fails cleanly without second request.
    let raw_mkv = std::fs::read(&mkv).unwrap();
    // Slice EBML + Segment + Info + Tracks right before the first Cluster ID (0x1F 0x43 0xB6 0x75).
    let first_cluster = raw_mkv
        .windows(4)
        .position(|w| w == [0x1F, 0x43, 0xB6, 0x75])
        .expect("Cluster ID in fixture");
    let mut header_prefix = raw_mkv[..first_cluster].to_vec();
    // Rewrite Segment size to unknown (0x01FFFFFFFFFFFFFF) so 600 MiB Void stays inside Segment.
    let seg_pos = header_prefix
        .windows(4)
        .position(|w| w == [0x18, 0x53, 0x80, 0x67])
        .expect("Segment ID");
    let sz_first = header_prefix[seg_pos + 4];
    let sz_len = sz_first.leading_zeros() as usize + 1;
    for b in &mut header_prefix[seg_pos + 4..seg_pos + 4 + sz_len] {
        *b = 0xFF;
    }
    header_prefix[seg_pos + 4] = 0xFF >> (sz_len - 1);
    let over_srv = spawn_over_budget_200_mkv_server(header_prefix);
    let over_strm = dir.path().join("fixed200-over.strm");
    std::fs::write(
        &over_strm,
        format!("http://127.0.0.1:{}/over.mkv\n", over_srv.port),
    )
    .unwrap();
    let over_err = marker::fingerprint::capture::capture_from_source(
        &CaptureRequest {
            path: over_strm,
            window: SampleWindow::new(1_000, 8_000),
            audio_stream_index: Some(source.audio_stream_index),
            process_deadline_ms: 15_000,
        },
        source,
        &marker::WorkControl::default(),
        std::ffi::OsStr::new("ffmpeg"),
    )
    .unwrap_err();
    assert_eq!(over_err.kind, marker::CaptureFailureKind::Decode);
    assert!(
        over_err.message.contains("scan exceeded limit"),
        "expected 512 MiB scan limit failure, got: {}",
        over_err.message
    );
    assert_eq!(over_srv.requests.load(Ordering::Acquire), 1);
}
