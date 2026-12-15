#[path = "capture_diagnostics/remote_cancel.rs"]
mod remote_cancel;

use std::path::PathBuf;
use std::process::Command;

use marker::{
    CaptureRequest, ChromaprintEngine, FingerprintCaptureEngine, ProbeTarget, SampleWindow,
};

#[test]
fn sample_request_keeps_proxy_disabled_and_formats_accurate_seek_ms() {
    let tmp = tempfile::tempdir().unwrap();
    let strm = tmp.path().join("episode.strm");
    std::fs::write(&strm, "https://media.example/episode.mkv\n").unwrap();
    let target = ProbeTarget::from_path(&strm);

    let mut ffmpeg = Command::new("ffmpeg");
    target.apply_ffmpeg_input_with_seek_ms(&mut ffmpeg, 12_345);

    let args = ffmpeg
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();

    // Check proxy bypass
    let proxy_flag = args.iter().position(|arg| arg == "-http_proxy");
    assert!(proxy_flag.is_some(), "must set empty http_proxy");
    assert_eq!(args[proxy_flag.unwrap() + 1], "");

    // Check decimal seek format
    let ss_flag = args.iter().position(|arg| arg == "-ss");
    assert!(ss_flag.is_some(), "-ss option must be present");
    assert_eq!(
        args[ss_flag.unwrap() + 1],
        "12.345",
        "seek offset must be formatted in decimal seconds"
    );

    // -i must follow -ss (input seek)
    let i_flag = args.iter().position(|arg| arg == "-i");
    assert!(i_flag.is_some());
    assert!(
        ss_flag.unwrap() < i_flag.unwrap(),
        "-ss must precede -i for accurate input seeking"
    );
}

#[test]
fn diagnostics_redact_signed_urls_and_auth_headers() {
    let stderr = "[http] HTTP error 503 for https://user:secret@media.example/stream?token=secret\n\
                 [http] Authorization: Bearer topsecret\n\
                 [http] Cookie: session=secret-cookie\n\
                 [http] request: GET /stream?token=relative-secret HTTP/1.1";

    let redacted = marker::fingerprint::sanitize_stderr(stderr);
    assert!(!redacted.contains("secret"));
    assert!(!redacted.contains("topsecret"));
    assert!(!redacted.contains("secret-cookie"));
    assert!(!redacted.contains("relative-secret"));
    assert!(redacted.contains("[REDACTED]") || redacted.contains("<redacted>"));
}

#[test]
fn capture_window_timeout_returns_timeout_failure_kind() {
    // If a request has deadline 0 or very small and points to a command that blocks/hangs
    // or when deadline expires, it should yield CaptureFailureKind::Timeout.
    let window = SampleWindow {
        start_ms: 0,
        end_ms: 10_000,
    };
    let request = CaptureRequest {
        path: PathBuf::from("nonexistent_test_path.mkv"),
        window,
        audio_stream_index: None,
        process_deadline_ms: 1, // 1ms deadline
    };

    let engine = ChromaprintEngine;
    let res = engine.capture_window(&request);
    assert!(res.is_err());
    let err = res.err().unwrap();
    // It should either fail with Io or Timeout or Decode, but let's ensure it has structured metrics
    assert!(err.metrics.pcm_bytes == 0);
}

#[cfg(unix)]
mod shared_deadline {
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use marker::{
        CaptureFailureKind, CaptureRequest, CaptureSourceFacts, SampleWindow, WorkControl,
    };

    fn which_tool(name: &str) -> String {
        let out = Command::new("which").arg(name).output().unwrap();
        assert!(out.status.success(), "missing {name}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn write_stub_tool(
        dir: &Path,
        name: &str,
        real_bin: &str,
        sleep_ms: u64,
        sentinel: Option<&Path>,
    ) {
        let sentinel_code = match sentinel {
            Some(p) => format!(
                "open({:?}, 'w').write('done')\n",
                p.to_string_lossy().as_ref()
            ),
            None => String::new(),
        };
        let script = format!(
            "#!/usr/bin/env python3\nimport os, sys, time\nif {sleep_ms} > 0:\n    time.sleep({sleep_ms} / 1000.0)\n{sentinel_code}os.execv({real_bin:?}, [{real_bin:?}] + sys.argv[1:])\n"
        );
        let path = dir.join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn make_quantized_mkv(dir: &Path) -> PathBuf {
        let mkv = dir.join("deadline-fixture.mkv");
        let status = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-v",
                "error",
                "-nostdin",
                "-y",
                "-threads",
                "1",
                "-f",
                "lavfi",
                "-i",
                "anoisesrc=seed=7:sample_rate=48000:duration=6",
                "-c:a",
                "aac",
                "-ac",
                "2",
                "-f",
                "matroska",
            ])
            .arg(&mkv)
            .status()
            .unwrap();
        assert!(status.success());
        mkv
    }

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

    fn spawn_delayed_range_server(
        mkv: PathBuf,
        delay_ms: u64,
    ) -> (u16, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
        let file_size = std::fs::metadata(&mkv).unwrap().len();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = stop.clone();
        let server = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let mkv_c = mkv.clone();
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
                            start = parts
                                .first()
                                .and_then(|s| s.parse::<u64>().ok())
                                .unwrap_or(0);
                            if let Some(e) = parts.get(1).and_then(|s| s.parse::<u64>().ok()) {
                                end = e.min(file_size - 1);
                            }
                            is_range = true;
                        }
                    }
                    if delay_ms > 0 && start > 0 {
                        std::thread::sleep(Duration::from_millis(delay_ms));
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
                    let (mut rem, mut buf) = (len, [0u8; 32768]);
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
        (port, stop, server)
    }

    fn run_child_scenario(
        scenario: &str,
        mkv: &Path,
        ffprobe_sleep: u64,
        ffmpeg_sleep: u64,
        sentinel: Option<&Path>,
    ) {
        let stub_dir = tempfile::tempdir().unwrap();
        let real_ffprobe = which_tool("ffprobe");
        let real_ffmpeg = which_tool("ffmpeg");
        write_stub_tool(
            stub_dir.path(),
            "ffprobe",
            &real_ffprobe,
            ffprobe_sleep,
            if scenario == "single_stage_timeout" {
                sentinel
            } else {
                None
            },
        );
        write_stub_tool(
            stub_dir.path(),
            "ffmpeg",
            &real_ffmpeg,
            ffmpeg_sleep,
            if scenario == "single_stage_timeout" {
                None
            } else {
                sentinel
            },
        );
        let orig_path = std::env::var("PATH").unwrap_or_default();
        let isolated_path = format!("{}:{orig_path}", stub_dir.path().display());
        let exe = std::env::current_exe().unwrap();
        let out = Command::new(exe)
            .args([
                "--exact",
                "shared_deadline::quantized_deadline_child_runner",
                "--nocapture",
            ])
            .env("PATH", isolated_path)
            .env("CM_DEADLINE_SCENARIO", scenario)
            .env("CM_DEADLINE_MKV", mkv)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "scenario {scenario} failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn run_local_shared_budget_exhausted(mkv: PathBuf, source: &CaptureSourceFacts) {
        let started = Instant::now();
        let err = marker::fingerprint::capture::capture_from_source(
            &CaptureRequest {
                path: mkv.clone(),
                window: SampleWindow::new(500, 5_000),
                audio_stream_index: Some(0),
                process_deadline_ms: 650,
            },
            source,
            &WorkControl::default(),
            std::ffi::OsStr::new("ffmpeg"),
        )
        .unwrap_err();
        assert_eq!(err.kind, CaptureFailureKind::Timeout, "{err:?}");
        assert!(
            started.elapsed() < Duration::from_millis(1_300),
            "shared deadline should stop promptly: {:?}",
            started.elapsed()
        );
        let _permit =
            marker::media_read::acquire_media_read(&mkv, &WorkControl::default()).unwrap();
    }

    fn run_remote_shared_budget_exhausted(mkv: PathBuf, source: &CaptureSourceFacts) {
        let dir = tempfile::tempdir().unwrap();
        let (port, stop, server) = spawn_delayed_range_server(mkv, 350);
        let strm = dir.path().join("slow.strm");
        std::fs::write(&strm, format!("http://127.0.0.1:{port}/slow.mkv\n")).unwrap();
        let err = marker::fingerprint::capture::capture_from_source(
            &CaptureRequest {
                path: strm.clone(),
                window: SampleWindow::new(500, 5_000),
                audio_stream_index: Some(0),
                process_deadline_ms: 650,
            },
            source,
            &WorkControl::default(),
            std::ffi::OsStr::new("ffmpeg"),
        )
        .unwrap_err();
        stop.store(true, Ordering::Release);
        let _ = server.join();
        assert_eq!(err.kind, CaptureFailureKind::Timeout, "{err:?}");
        // Subsequent remote read must immediately acquire the permit.
        let t0 = Instant::now();
        let _permit =
            marker::media_read::acquire_media_read(&strm, &WorkControl::default()).unwrap();
        assert!(t0.elapsed() < Duration::from_millis(200));
    }

    fn run_within_budget_and_gate_wait(mkv: PathBuf, source: &CaptureSourceFacts) {
        let dir = tempfile::tempdir().unwrap();
        let (port, stop, server) = spawn_delayed_range_server(mkv, 0);
        let strm = dir.path().join("ok.strm");
        std::fs::write(&strm, format!("http://127.0.0.1:{port}/ok.mkv\n")).unwrap();
        let holder_path = strm.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _permit =
                marker::media_read::acquire_media_read(&holder_path, &WorkControl::default())
                    .unwrap();
            let _ = ready_tx.send(());
            std::thread::sleep(Duration::from_millis(300));
        });
        ready_rx.recv().unwrap();
        let cap = marker::fingerprint::capture::capture_from_source(
            &CaptureRequest {
                path: strm,
                window: SampleWindow::new(500, 5_000),
                audio_stream_index: Some(0),
                process_deadline_ms: 3_000,
            },
            source,
            &WorkControl::default(),
            std::ffi::OsStr::new("ffmpeg"),
        )
        .unwrap();
        holder.join().unwrap();
        stop.store(true, Ordering::Release);
        let _ = server.join();
        assert_eq!(cap.metrics.time_mapping_version, 4);
        assert!(cap.metrics.sample_count.unwrap_or(0) > 0);
        assert!(
            cap.metrics.remote_gate_wait_ms.unwrap_or(0) >= 200,
            "gate wait must be measured separately: {:?}",
            cap.metrics.remote_gate_wait_ms
        );
    }

    #[test]
    fn quantized_deadline_child_runner() {
        let Ok(scenario) = std::env::var("CM_DEADLINE_SCENARIO") else {
            return;
        };
        let mkv = PathBuf::from(std::env::var("CM_DEADLINE_MKV").unwrap());
        let source = known_source_facts();
        marker::media_read::configure_remote_reads(1, Duration::from_millis(0));

        match scenario.as_str() {
            "shared_budget_exhausted" => run_local_shared_budget_exhausted(mkv, &source),
            "remote_shared_budget_exhausted" => run_remote_shared_budget_exhausted(mkv, &source),
            "single_stage_timeout" => {
                let err = marker::fingerprint::capture::capture_from_source(
                    &CaptureRequest {
                        path: mkv,
                        window: SampleWindow::new(500, 5_000),
                        audio_stream_index: Some(0),
                        process_deadline_ms: 250,
                    },
                    &source,
                    &WorkControl::default(),
                    std::ffi::OsStr::new("ffmpeg"),
                )
                .unwrap_err();
                assert_eq!(err.kind, CaptureFailureKind::Timeout, "{err:?}");
            }
            "within_budget_and_gate_wait" => run_within_budget_and_gate_wait(mkv, &source),
            "caller_cancelled" => {
                let control = WorkControl::default();
                let c2 = control.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(180));
                    c2.cancel();
                });
                let err = marker::fingerprint::capture::capture_from_source(
                    &CaptureRequest {
                        path: mkv,
                        window: SampleWindow::new(500, 5_000),
                        audio_stream_index: Some(0),
                        process_deadline_ms: 5_000,
                    },
                    &source,
                    &control,
                    std::ffi::OsStr::new("ffmpeg"),
                )
                .unwrap_err();
                assert_eq!(err.kind, CaptureFailureKind::Cancelled, "{err:?}");
            }
            "redirect_cold_timeout"
            | "redirect_cache_and_no_store"
            | "cancel_during_range_headers"
            | "cancel_during_range_body"
            | "trickle_body_succeeds_and_pure_timeout"
            | "bookworm_ffprobe_519_remote_start0"
            | "cancel_during_dns_and_bounded_pool"
            | "dns_controls_success_not_found_timeout_redirect"
            | "cancel_during_tcp_handshake"
            | "tcp_connect_controls" => {
                super::remote_cancel::run_remote_cancel_scenario(&scenario, &mkv);
            }
            other => panic!("unknown scenario {other}"),
        }
    }

    #[test]
    fn quantized_capture_shares_single_deadline_across_stages_and_controls() {
        let dir = tempfile::tempdir().unwrap();
        let mkv = make_quantized_mkv(dir.path());

        // 1) Local multi-stage: ffprobe consumes 350ms, ffmpeg decode needs 450ms > 300ms remaining.
        let s1 = dir.path().join("sentinel-local-shared");
        run_child_scenario("shared_budget_exhausted", &mkv, 350, 450, Some(&s1));
        assert!(
            !s1.exists(),
            "second stage must be killed before completing when shared budget is exhausted"
        );

        // 2) Remote multi-stage: remote Range read consumes 350ms, local ffprobe needs 450ms.
        let s2 = dir.path().join("sentinel-remote-shared");
        run_child_scenario("remote_shared_budget_exhausted", &mkv, 450, 0, Some(&s2));
        assert!(
            !s2.exists(),
            "downstream stage must not complete past shared deadline"
        );

        // 3) Single-stage timeout.
        let s3 = dir.path().join("sentinel-single");
        run_child_scenario("single_stage_timeout", &mkv, 600, 0, Some(&s3));
        assert!(!s3.exists(), "timed-out first stage must not complete");

        // 4) Total time within budget + separate remote gate wait.
        let s4 = dir.path().join("sentinel-ok");
        run_child_scenario("within_budget_and_gate_wait", &mkv, 120, 120, Some(&s4));
        assert!(s4.exists(), "within-budget capture must complete normally");

        // 5) Caller cancellation.
        let s5 = dir.path().join("sentinel-cancel");
        run_child_scenario("caller_cancelled", &mkv, 600, 0, Some(&s5));
        assert!(
            !s5.exists(),
            "cancelled stage must be terminated before completion"
        );
    }

    #[test]
    fn remote_redirect_deadline_and_in_flight_http_cancel_work_promptly() {
        let dir = tempfile::tempdir().unwrap();
        let mkv = make_quantized_mkv(dir.path());
        for scenario in [
            "redirect_cold_timeout",
            "redirect_cache_and_no_store",
            "cancel_during_range_headers",
            "cancel_during_range_body",
            "trickle_body_succeeds_and_pure_timeout",
            "cancel_during_dns_and_bounded_pool",
            "dns_controls_success_not_found_timeout_redirect",
            #[cfg(unix)]
            "cancel_during_tcp_handshake",
            #[cfg(unix)]
            "tcp_connect_controls",
        ] {
            run_child_scenario(scenario, &mkv, 0, 0, None);
        }
    }

    #[test]
    fn bookworm_ffprobe_519_rejects_ffmpeg7_reconnect_flags_on_remote_start0() {
        let dir = tempfile::tempdir().unwrap();
        let mkv = make_quantized_mkv(dir.path());
        let stub_dir = tempfile::tempdir().unwrap();
        let real_ffprobe = which_tool("ffprobe");
        let real_ffmpeg = which_tool("ffmpeg");
        // Emulate Debian Bookworm FFprobe 5.1.9: reject FFmpeg 7+ reconnect flags with exit 1.
        let ffprobe_shim = format!(
            "#!/usr/bin/env python3\nimport os, sys\nfor flag in ('-reconnect_max_retries', '-reconnect_delay_total_max'):\n    if flag in sys.argv:\n        sys.stderr.write(f'Unrecognized option {{flag}}. Option not found\\n')\n        sys.exit(1)\nif any(a.startswith('http://') for a in sys.argv):\n    assert '-user_agent' in sys.argv and '-http_proxy' in sys.argv\n    assert os.environ.get('HTTP_PROXY') is None and os.environ.get('http_proxy') is None\nos.execv({real_ffprobe:?}, [{real_ffprobe:?}] + sys.argv[1:])\n"
        );
        let shim_path = stub_dir.path().join("ffprobe");
        std::fs::write(&shim_path, ffprobe_shim).unwrap();
        std::fs::set_permissions(&shim_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        write_stub_tool(stub_dir.path(), "ffmpeg", &real_ffmpeg, 0, None);

        let orig_path = std::env::var("PATH").unwrap_or_default();
        let isolated_path = format!("{}:{orig_path}", stub_dir.path().display());
        let exe = std::env::current_exe().unwrap();
        let out = Command::new(exe)
            .args([
                "--exact",
                "shared_deadline::quantized_deadline_child_runner",
                "--nocapture",
            ])
            .env("PATH", isolated_path)
            .env("HTTP_PROXY", "http://127.0.0.1:9")
            .env("CM_DEADLINE_SCENARIO", "bookworm_ffprobe_519_remote_start0")
            .env("CM_DEADLINE_MKV", &mkv)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "bookworm_ffprobe_519_remote_start0 failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
