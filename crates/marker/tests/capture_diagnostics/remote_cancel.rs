#[path = "remote_cancel_net.rs"]
mod net;

use std::io::{Read, Seek, SeekFrom, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

use marker::{CaptureFailureKind, CaptureRequest, CaptureSourceFacts, SampleWindow, WorkControl};

fn known_source_facts() -> CaptureSourceFacts {
    CaptureSourceFacts {
        audio_stream_index: 0,
        format_start_time_us: Some(0),
        stream_start_pts: Some(0),
        stream_time_base: Some("1/1000".into()),
        codec_name: Some("aac".into()),
        native_sample_rate: Some(48_000),
        audio_channels: Some(2),
        provenance: "ffprobe_header_v2".into(),
    }
}

#[derive(Clone, Copy)]
enum BlockMode {
    None,
    BlockFirstProbeHeaders,
    BlockAfterProbeHeaders,
    BlockClusterBody,
    TrickleBody,
}

struct ControlledServer {
    port: u16,
    stop: Arc<AtomicBool>,
    requests: Arc<AtomicUsize>,
    seen_rx: mpsc::Receiver<String>,
    release_tx: mpsc::Sender<()>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[allow(clippy::too_many_arguments)]
fn handle_controlled_conn(
    mut stream: std::net::TcpStream,
    mkv_c: PathBuf,
    file_size: u64,
    mode: BlockMode,
    seen: mpsc::Sender<String>,
    rel: Arc<Mutex<mpsc::Receiver<()>>>,
    reqs: Arc<AtomicUsize>,
    redir: Option<String>,
    cache_control: Option<&'static str>,
) {
    let _ = stream.set_nonblocking(false);
    let mut req = [0u8; 4096];
    let Ok(n) = stream.read(&mut req) else { return };
    let header = String::from_utf8_lossy(&req[..n]).into_owned();
    let req_idx = reqs.fetch_add(1, Ordering::SeqCst);
    let range_hdr = header
        .lines()
        .find_map(|l| {
            l.strip_prefix("Range: ")
                .or_else(|| l.strip_prefix("range: "))
                .map(str::trim)
        })
        .unwrap_or("")
        .to_string();
    let is_probe = range_hdr == "bytes=0-0";

    if (matches!(mode, BlockMode::BlockFirstProbeHeaders) && is_probe)
        || (matches!(mode, BlockMode::BlockAfterProbeHeaders) && !is_probe)
    {
        let _ = seen.send(range_hdr.clone());
        let _ = rel
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_millis(2_000));
    }

    if let Some(target) = redir.as_deref() {
        let cc = cache_control
            .map(|v| format!("Cache-Control: {v}\r\n"))
            .unwrap_or_default();
        let resp = format!(
            "HTTP/1.1 302 Found\r\nLocation: {target}\r\n{cc}Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = stream.write_all(resp.as_bytes());
        return;
    }

    let (mut start, mut end, mut is_range) = (0u64, file_size - 1, false);
    if let Some(val) = range_hdr.strip_prefix("bytes=") {
        let parts: Vec<&str> = val.split('-').collect();
        start = parts
            .first()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        if let Some(e) = parts.get(1).and_then(|s| s.parse::<u64>().ok()) {
            end = e.min(file_size - 1);
        }
        is_range = true;
    }
    let len = end.saturating_sub(start) + 1;
    let cc = cache_control
        .map(|v| format!("Cache-Control: {v}\r\n"))
        .unwrap_or_default();
    let resp = if is_range {
        format!(
            "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{file_size}\r\n{cc}Content-Length: {len}\r\nConnection: close\r\n\r\n"
        )
    } else {
        format!(
            "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\n{cc}Content-Length: {len}\r\nConnection: close\r\n\r\n"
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
    let chunk_size = if matches!(mode, BlockMode::TrickleBody) {
        512
    } else {
        1024
    };
    let mut buf = vec![0u8; chunk_size];
    let mut rem = len;
    let mut sent_first = false;
    while rem > 0 {
        let want = (rem as usize).min(buf.len());
        let Ok(r) = f.read(&mut buf[..want]) else {
            break;
        };
        if r == 0 || stream.write_all(&buf[..r]).is_err() {
            break;
        }
        let _ = stream.flush();
        rem -= r as u64;
        if matches!(mode, BlockMode::BlockClusterBody)
            && !sent_first
            && !is_probe
            && req_idx >= 1
            && range_hdr.ends_with('-')
        {
            sent_first = true;
            let _ = seen.send(range_hdr.clone());
            let _ = rel
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_millis(2_000));
        } else if matches!(mode, BlockMode::TrickleBody) && !is_probe {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl ControlledServer {
    fn start(
        mkv: PathBuf,
        mode: BlockMode,
        redirect_to: Option<String>,
        cache_control: Option<&'static str>,
    ) -> Self {
        let file_size = std::fs::metadata(&mkv).unwrap().len();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = stop.clone();
        let requests = Arc::new(AtomicUsize::new(0));
        let reqs_srv = requests.clone();
        let (seen_tx, seen_rx) = mpsc::channel::<String>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let handle = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::Acquire) {
                let Ok((stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let mkv_c = mkv.clone();
                let seen = seen_tx.clone();
                let rel = release_rx.clone();
                let reqs = reqs_srv.clone();
                let redir = redirect_to.clone();
                std::thread::spawn(move || {
                    handle_controlled_conn(
                        stream,
                        mkv_c,
                        file_size,
                        mode,
                        seen,
                        rel,
                        reqs,
                        redir,
                        cache_control,
                    );
                });
            }
        });
        Self {
            port,
            stop,
            requests,
            seen_rx,
            release_tx,
            handle: Some(handle),
        }
    }

    fn release(&self) {
        let _ = self.release_tx.send(());
    }
}

impl Drop for ControlledServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.release_tx.send(());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

pub(super) fn run_remote_cancel_scenario(scenario: &str, mkv: &Path) {
    let source = known_source_facts();
    marker::media_read::configure_remote_reads(1, Duration::from_millis(0));
    match scenario {
        "redirect_cold_timeout" => run_redirect_cold_timeout(mkv, &source),
        "redirect_cache_and_no_store" => run_redirect_cache_and_no_store(mkv, &source),
        "cancel_during_range_headers" => {
            run_cancel_blocked(mkv, &source, BlockMode::BlockAfterProbeHeaders)
        }
        "cancel_during_range_body" => run_cancel_blocked(mkv, &source, BlockMode::BlockClusterBody),
        "trickle_body_succeeds_and_pure_timeout" => run_trickle_and_timeout(mkv, &source),
        "bookworm_ffprobe_519_remote_start0" => {
            run_bookworm_ffprobe_519_remote_start0(mkv, &source)
        }
        "cancel_during_dns_and_bounded_pool" => {
            net::run_cancel_during_dns_and_bounded_pool(&source)
        }
        "dns_controls_success_not_found_timeout_redirect" => net::run_dns_controls(mkv, &source),
        #[cfg(unix)]
        "cancel_during_tcp_handshake" => net::run_cancel_during_tcp_handshake(&source),
        #[cfg(unix)]
        "tcp_connect_controls" => net::run_tcp_connect_controls(mkv, &source),
        other => panic!("unknown remote_cancel scenario {other}"),
    }
}

fn run_bookworm_ffprobe_519_remote_start0(mkv: &Path, source: &CaptureSourceFacts) {
    let dir = tempfile::tempdir().unwrap();
    let srv = ControlledServer::start(mkv.to_path_buf(), BlockMode::None, None, None);
    let strm = dir.path().join("start0-bookworm.strm");
    std::fs::write(&strm, format!("http://127.0.0.1:{}/s0.mkv\n", srv.port)).unwrap();

    let local = marker::fingerprint::capture::capture_from_source(
        &CaptureRequest {
            path: mkv.to_path_buf(),
            window: SampleWindow::new(0, 4_500),
            audio_stream_index: Some(0),
            process_deadline_ms: 5_000,
        },
        source,
        &WorkControl::default(),
        std::ffi::OsStr::new("ffmpeg"),
    )
    .unwrap();
    let remote = marker::fingerprint::capture::capture_from_source(
        &CaptureRequest {
            path: strm.clone(),
            window: SampleWindow::new(0, 4_500),
            audio_stream_index: Some(0),
            process_deadline_ms: 5_000,
        },
        source,
        &WorkControl::default(),
        std::ffi::OsStr::new("ffmpeg"),
    )
    .unwrap();
    assert!(!remote.words.is_empty());
    assert_eq!(remote.metrics.sample_count, local.metrics.sample_count);
    assert_eq!(remote.metrics.pcm_sha256, local.metrics.pcm_sha256);

    // Caller cancellation on remote start=0 returns Cancelled promptly.
    let blocked = ControlledServer::start(
        mkv.to_path_buf(),
        BlockMode::BlockAfterProbeHeaders,
        None,
        None,
    );
    let strm_c = dir.path().join("start0-cancel.strm");
    std::fs::write(
        &strm_c,
        format!("http://127.0.0.1:{}/s0c.mkv\n", blocked.port),
    )
    .unwrap();
    let control = WorkControl::default();
    let c2 = control.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(120));
        c2.cancel();
    });
    let err = marker::fingerprint::capture::capture_from_source(
        &CaptureRequest {
            path: strm_c,
            window: SampleWindow::new(0, 4_500),
            audio_stream_index: Some(0),
            process_deadline_ms: 5_000,
        },
        source,
        &control,
        std::ffi::OsStr::new("ffmpeg"),
    )
    .unwrap_err();
    assert_eq!(err.kind, CaptureFailureKind::Cancelled, "{err:?}");
    blocked.release();
}

#[test]
fn non_quantized_capture_aborts_cold_redirect_before_spawn() {
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("file.mkv");
    std::fs::write(&media, b"fixture").unwrap();
    for expected in [CaptureFailureKind::Cancelled, CaptureFailureKind::Timeout] {
        let srv =
            ControlledServer::start(media.clone(), BlockMode::BlockFirstProbeHeaders, None, None);
        let strm = dir.path().join("cold.strm");
        std::fs::write(&strm, format!("http://127.0.0.1:{}/cold.mkv\n", srv.port)).unwrap();
        let control = WorkControl::default();
        let signal = control.clone();
        let cancel = expected == CaptureFailureKind::Cancelled;
        let program = dir.path().join("must-not-spawn");
        let worker = std::thread::spawn(move || {
            marker::fingerprint::capture::capture_from_source(
                &CaptureRequest {
                    path: strm,
                    window: SampleWindow::new(500, 5_000),
                    audio_stream_index: Some(0),
                    process_deadline_ms: if cancel { 5_000 } else { 250 },
                },
                &CaptureSourceFacts {
                    codec_name: Some("flac".into()),
                    ..known_source_facts()
                },
                &signal,
                program.as_os_str(),
            )
            .unwrap_err()
        });
        srv.seen_rx
            .recv_timeout(Duration::from_secs(4))
            .expect("redirect preflight");
        let blocked = Instant::now();
        if cancel {
            control.cancel();
        }
        let err = worker.join().unwrap();
        // A spawn attempt would instead surface as an IO failure for this missing program.
        assert_eq!(err.kind, expected, "{err:?}");
        assert!(
            blocked.elapsed() < Duration::from_secs(1),
            "waited for blocked redirect"
        );
        srv.release();
    }
}

#[cfg(unix)]
#[test]
fn non_quantized_capture_charges_redirect_and_wait_for_exit_to_one_deadline() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("ffmpeg");
    std::fs::write(&program, "#!/bin/sh\nexec 1>&-\nexec sleep 0.65\n").unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let srv = ControlledServer::start(
        program.clone(),
        BlockMode::BlockFirstProbeHeaders,
        None,
        None,
    );
    let strm = dir.path().join("slow.strm");
    std::fs::write(&strm, format!("http://127.0.0.1:{}/slow.mkv\n", srv.port)).unwrap();
    let worker = std::thread::spawn(move || {
        marker::fingerprint::capture::capture_from_source(
            &CaptureRequest {
                path: strm,
                window: SampleWindow::new(500, 5_000),
                audio_stream_index: Some(0),
                process_deadline_ms: 900,
            },
            &CaptureSourceFacts {
                codec_name: Some("flac".into()),
                ..known_source_facts()
            },
            &WorkControl::default(),
            program.as_os_str(),
        )
        .unwrap_err()
    });
    srv.seen_rx
        .recv_timeout(Duration::from_secs(4))
        .expect("redirect preflight");
    std::thread::sleep(Duration::from_millis(500));
    srv.release();
    let err = worker.join().unwrap();
    assert_eq!(err.kind, CaptureFailureKind::Timeout, "{err:?}");
}

fn run_redirect_cold_timeout(mkv: &Path, source: &CaptureSourceFacts) {
    let dir = tempfile::tempdir().unwrap();
    let srv = ControlledServer::start(
        mkv.to_path_buf(),
        BlockMode::BlockFirstProbeHeaders,
        None,
        None,
    );
    let strm = dir.path().join("cold-redirect.strm");
    std::fs::write(&strm, format!("http://127.0.0.1:{}/cold.mkv\n", srv.port)).unwrap();

    let strm_run = strm.clone();
    let src_run = source.clone();
    let t0 = Instant::now();
    let worker = std::thread::spawn(move || {
        marker::fingerprint::capture::capture_from_source(
            &CaptureRequest {
                path: strm_run,
                window: SampleWindow::new(500, 5_000),
                audio_stream_index: Some(0),
                process_deadline_ms: 150,
            },
            &src_run,
            &WorkControl::default(),
            std::ffi::OsStr::new("ffmpeg"),
        )
        .map_err(Box::new)
    });
    let seen = srv
        .seen_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("server must receive cold pre-resolve Range: bytes=0-0");
    assert_eq!(seen, "bytes=0-0");

    // Capture MUST time out BEFORE we release the server.
    let err = worker.join().unwrap().unwrap_err();
    let elapsed = t0.elapsed();
    assert_eq!(err.kind, CaptureFailureKind::Timeout, "{err:?}");
    assert!(
        elapsed < Duration::from_millis(600),
        "cold redirect timeout must stop promptly before server release: {elapsed:?}, metrics={:?}",
        err.metrics.capture_process_ms
    );
    assert_eq!(
        srv.requests.load(Ordering::SeqCst),
        1,
        "timed-out pre-resolve must not trigger a second source request in the same job"
    );
    srv.release();
}

fn run_redirect_cache_and_no_store(mkv: &Path, source: &CaptureSourceFacts) {
    let dir = tempfile::tempdir().unwrap();
    let media_srv = ControlledServer::start(mkv.to_path_buf(), BlockMode::None, None, None);
    let target_url = format!("http://127.0.0.1:{}/target.mkv", media_srv.port);

    // 1) Cacheable 302 redirect: second capture reuses cache without hitting redirector again.
    let redir_srv = ControlledServer::start(
        mkv.to_path_buf(),
        BlockMode::None,
        Some(target_url.clone()),
        Some("max-age=60"),
    );
    let strm_cached = dir.path().join("cached.strm");
    std::fs::write(
        &strm_cached,
        format!("http://127.0.0.1:{}/r302\n", redir_srv.port),
    )
    .unwrap();
    for _ in 0..2 {
        let cap = marker::fingerprint::capture::capture_from_source(
            &CaptureRequest {
                path: strm_cached.clone(),
                window: SampleWindow::new(500, 5_000),
                audio_stream_index: Some(0),
                process_deadline_ms: 4_000,
            },
            source,
            &WorkControl::default(),
            std::ffi::OsStr::new("ffmpeg"),
        )
        .unwrap();
        assert_eq!(cap.metrics.time_mapping_version, 4);
        assert!(cap.metrics.sample_count.unwrap_or(0) > 0);
    }
    assert_eq!(
        redir_srv.requests.load(Ordering::SeqCst),
        1,
        "second capture must hit redirect cache"
    );

    // 2) Cache-Control: no-store must NOT cache and must still honor capture deadline.
    let no_store_srv = ControlledServer::start(
        mkv.to_path_buf(),
        BlockMode::None,
        Some(target_url),
        Some("no-store"),
    );
    let strm_ns = dir.path().join("nostore.strm");
    std::fs::write(
        &strm_ns,
        format!("http://127.0.0.1:{}/ns\n", no_store_srv.port),
    )
    .unwrap();
    for _ in 0..2 {
        let cap = marker::fingerprint::capture::capture_from_source(
            &CaptureRequest {
                path: strm_ns.clone(),
                window: SampleWindow::new(500, 5_000),
                audio_stream_index: Some(0),
                process_deadline_ms: 4_000,
            },
            source,
            &WorkControl::default(),
            std::ffi::OsStr::new("ffmpeg"),
        )
        .unwrap();
        assert_eq!(cap.metrics.time_mapping_version, 4);
    }
    assert_eq!(
        no_store_srv.requests.load(Ordering::SeqCst),
        2,
        "no-store redirect must not be cached"
    );
}

fn run_cancel_blocked(mkv: &Path, source: &CaptureSourceFacts, mode: BlockMode) {
    let dir = tempfile::tempdir().unwrap();
    let srv = ControlledServer::start(mkv.to_path_buf(), mode, None, None);
    let strm = dir.path().join("cancel-http.strm");
    std::fs::write(&strm, format!("http://127.0.0.1:{}/video.mkv\n", srv.port)).unwrap();

    let control = WorkControl::default();
    let ctrl_run = control.clone();
    let strm_run = strm.clone();
    let src_run = source.clone();
    let worker = std::thread::spawn(move || {
        marker::fingerprint::capture::capture_from_source(
            &CaptureRequest {
                path: strm_run,
                window: SampleWindow::new(500, 5_000),
                audio_stream_index: Some(0),
                process_deadline_ms: 5_000,
            },
            &src_run,
            &ctrl_run,
            std::ffi::OsStr::new("ffmpeg"),
        )
        .map_err(Box::new)
    });

    // Wait until the blocked HTTP stage is active on the server.
    srv.seen_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("server must observe blocked HTTP stage");

    // Queue a second remote read waiting on the single remote permit, then cancel the first.
    let (permit_tx, permit_rx) = mpsc::channel();
    let strm_waiter = strm.clone();
    let waiter = std::thread::spawn(move || {
        let t0 = Instant::now();
        let _permit =
            marker::media_read::acquire_media_read(&strm_waiter, &WorkControl::default()).unwrap();
        let _ = permit_tx.send(t0.elapsed());
    });
    std::thread::sleep(Duration::from_millis(20));

    let cancel_at = Instant::now();
    control.cancel();

    // 1) Capture must exit Cancelled BEFORE releasing the server.
    let err = worker.join().unwrap().unwrap_err();
    let cancel_elapsed = cancel_at.elapsed();
    assert_eq!(err.kind, CaptureFailureKind::Cancelled, "{err:?}");
    assert!(
        cancel_elapsed < Duration::from_millis(500),
        "HTTP cancel must return promptly before server release: {cancel_elapsed:?}"
    );

    // 2) Queued second reader must acquire the permit BEFORE releasing the server.
    let waiter_elapsed = permit_rx
        .recv_timeout(Duration::from_millis(500))
        .expect("queued remote reader must acquire permit right after cancel");
    waiter.join().unwrap();
    assert!(waiter_elapsed < Duration::from_millis(600));

    // 3) Only now release the server.
    srv.release();
}

fn run_trickle_and_timeout(mkv: &Path, source: &CaptureSourceFacts) {
    let dir = tempfile::tempdir().unwrap();
    // Chunked/trickled normal server still succeeds completely.
    let trickle = ControlledServer::start(mkv.to_path_buf(), BlockMode::TrickleBody, None, None);
    let strm = dir.path().join("trickle.strm");
    std::fs::write(&strm, format!("http://127.0.0.1:{}/t.mkv\n", trickle.port)).unwrap();
    let cap = marker::fingerprint::capture::capture_from_source(
        &CaptureRequest {
            path: strm,
            window: SampleWindow::new(500, 5_000),
            audio_stream_index: Some(0),
            process_deadline_ms: 8_000,
        },
        source,
        &WorkControl::default(),
        std::ffi::OsStr::new("ffmpeg"),
    )
    .unwrap();
    assert_eq!(cap.metrics.time_mapping_version, 4);
    assert!(cap.metrics.sample_count.unwrap_or(0) > 0);

    // Pure timeout (no cancel) while blocked on body returns Timeout.
    let blocked =
        ControlledServer::start(mkv.to_path_buf(), BlockMode::BlockClusterBody, None, None);
    let strm2 = dir.path().join("timeout-body.strm");
    std::fs::write(&strm2, format!("http://127.0.0.1:{}/b.mkv\n", blocked.port)).unwrap();
    let t0 = Instant::now();
    let err = marker::fingerprint::capture::capture_from_source(
        &CaptureRequest {
            path: strm2,
            window: SampleWindow::new(500, 5_000),
            audio_stream_index: Some(0),
            process_deadline_ms: 250,
        },
        source,
        &WorkControl::default(),
        std::ffi::OsStr::new("ffmpeg"),
    )
    .unwrap_err();
    assert_eq!(err.kind, CaptureFailureKind::Timeout, "{err:?}");
    assert!(t0.elapsed() < Duration::from_millis(800));
    blocked.release();
}
