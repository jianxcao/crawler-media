use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::path::Path;
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicUsize, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

#[cfg(unix)]
use marker::http_test_hooks::{
    PendingTcpHandshake, PendingTcpHandshakeRelease, set_tcp_connect_hook_for_test,
};
use marker::http_test_hooks::{dns_pool_stats_for_test, set_dns_lookup_hook_for_test};
use marker::{CaptureFailureKind, CaptureRequest, CaptureSourceFacts, SampleWindow, WorkControl};

use super::{BlockMode, ControlledServer};

struct Gate {
    mu: Mutex<bool>,
    cv: Condvar,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            mu: Mutex::new(false),
            cv: Condvar::new(),
        })
    }

    fn wait(&self, max: Duration) {
        let released = self.mu.lock().unwrap();
        if !*released {
            let _ = self
                .cv
                .wait_timeout_while(released, max, |done| !*done)
                .unwrap();
        }
    }

    fn release(&self) {
        let mut released = self.mu.lock().unwrap();
        *released = true;
        self.cv.notify_all();
    }
}

struct HookResetGuard;

impl Drop for HookResetGuard {
    fn drop(&mut self) {
        set_dns_lookup_hook_for_test(None);
        #[cfg(unix)]
        set_tcp_connect_hook_for_test(None);
    }
}

fn capture_with_deadline(
    path: &Path,
    source: &CaptureSourceFacts,
    control: &WorkControl,
    deadline_ms: u64,
) -> Result<marker::CapturedFingerprint, Box<marker::CaptureFailure>> {
    marker::fingerprint::capture::capture_from_source(
        &CaptureRequest {
            path: path.to_path_buf(),
            window: SampleWindow::new(500, 5_000),
            audio_stream_index: Some(0),
            process_deadline_ms: deadline_ms,
        },
        source,
        control,
        std::ffi::OsStr::new("ffmpeg"),
    )
    .map_err(Box::new)
}

pub(super) fn run_cancel_during_dns_and_bounded_pool(source: &CaptureSourceFacts) {
    let _reset = HookResetGuard;
    let dir = tempfile::tempdir().unwrap();
    assert_blocked_dns_cancel_releases_permit(dir.path(), source);
    assert_repeated_slow_dns_cancel_stays_bounded(dir.path(), source);
}

fn assert_blocked_dns_cancel_releases_permit(dir: &Path, source: &CaptureSourceFacts) {
    marker::media_read::configure_remote_reads(1, Duration::from_millis(500));
    let strm = dir.join("slow-dns.strm");
    std::fs::write(&strm, "http://slow-dns.test:9/video.mkv\n").unwrap();

    let (seen_tx, seen_rx) = mpsc::channel::<String>();
    let gate = Gate::new();
    let gate_hook = Arc::clone(&gate);
    let single_calls = Arc::new(AtomicUsize::new(0));
    let single_calls_hook = Arc::clone(&single_calls);

    set_dns_lookup_hook_for_test(Some(Arc::new(move |host_port: &str| {
        if host_port.starts_with("slow-dns.test:") {
            single_calls_hook.fetch_add(1, Ordering::SeqCst);
            let _ = seen_tx.send(host_port.to_string());
            gate_hook.wait(Duration::from_secs(5));
        }
        Ok(vec![])
    })));

    let control = WorkControl::default();
    let (ctrl_run, strm_run, src_run) = (control.clone(), strm.clone(), source.clone());
    let worker =
        std::thread::spawn(move || capture_with_deadline(&strm_run, &src_run, &ctrl_run, 1_800));

    let seen = seen_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("DNS hook must observe slow-dns.test lookup");
    assert_eq!(seen, "slow-dns.test:9");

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

    let err = worker.join().unwrap().unwrap_err();
    let cancel_elapsed = cancel_at.elapsed();
    assert_eq!(err.kind, CaptureFailureKind::Cancelled, "{err:?}");
    assert!(
        cancel_elapsed < Duration::from_millis(500),
        "DNS cancel must return promptly before DNS release: {cancel_elapsed:?}"
    );
    assert_eq!(single_calls.load(Ordering::SeqCst), 1);

    let waiter_elapsed = permit_rx
        .recv_timeout(Duration::from_millis(1_100))
        .expect("queued remote reader must acquire permit after cooldown while DNS is still stuck");
    waiter.join().unwrap();
    assert!(
        waiter_elapsed >= Duration::from_millis(400),
        "{waiter_elapsed:?}"
    );
    assert!(
        waiter_elapsed < Duration::from_millis(1_100),
        "{waiter_elapsed:?}"
    );
    gate.release();
}

fn assert_repeated_slow_dns_cancel_stays_bounded(dir: &Path, source: &CaptureSourceFacts) {
    marker::media_read::configure_remote_reads(1, Duration::from_millis(0));
    let flood_gate = Gate::new();
    let flood_gate_hook = Arc::clone(&flood_gate);
    let (flood_tx, flood_rx) = mpsc::channel::<()>();
    set_dns_lookup_hook_for_test(Some(Arc::new(move |_host_port: &str| {
        let _ = flood_tx.send(());
        flood_gate_hook.wait(Duration::from_secs(5));
        Ok(vec![])
    })));

    for i in 0..10 {
        let strm_i = dir.join(format!("flood-{i}.strm"));
        std::fs::write(&strm_i, format!("http://flood-{i}.test:9/v.mkv\n")).unwrap();
        let ctrl = WorkControl::default();
        let (ctrl_c, src_c) = (ctrl.clone(), source.clone());
        let h = std::thread::spawn(move || capture_with_deadline(&strm_i, &src_c, &ctrl_c, 1_800));
        if i < 4 {
            let _ = flood_rx.recv_timeout(Duration::from_secs(1));
        } else {
            std::thread::sleep(Duration::from_millis(30));
        }
        let t_cancel = Instant::now();
        ctrl.cancel();
        let res = h.join().unwrap().unwrap_err();
        assert_eq!(res.kind, CaptureFailureKind::Cancelled, "{res:?}");
        assert!(t_cancel.elapsed() < Duration::from_millis(500));
    }

    let stats = dns_pool_stats_for_test();
    assert!(stats.spawned_workers <= stats.max_workers, "{stats:?}");
    assert!(stats.active_lookups <= stats.max_workers, "{stats:?}");
    assert!(stats.queued_jobs <= stats.queue_cap, "{stats:?}");
    flood_gate.release();
}

pub(super) fn run_dns_controls(mkv: &Path, source: &CaptureSourceFacts) {
    let _reset = HookResetGuard;
    marker::media_read::configure_remote_reads(1, Duration::from_millis(0));
    let dir = tempfile::tempdir().unwrap();

    let srv_ok = ControlledServer::start(mkv.to_path_buf(), BlockMode::None, None, None);
    let redir_srv = ControlledServer::start(
        mkv.to_path_buf(),
        BlockMode::None,
        Some("http://slow2-dns.test:9/target.mkv".to_string()),
        None,
    );
    let timeout_gate = Gate::new();
    let slow2_gate = Gate::new();
    let timeout_calls = Arc::new(AtomicUsize::new(0));
    let (slow2_tx, slow2_rx) = mpsc::channel::<String>();

    install_dns_controls_hook(
        srv_ok.port,
        redir_srv.port,
        Arc::clone(&timeout_gate),
        Arc::clone(&timeout_calls),
        Arc::clone(&slow2_gate),
        slow2_tx,
    );

    assert_dns_ok_and_not_found(dir.path(), srv_ok.port, source);
    assert_dns_pure_timeout(dir.path(), source, &timeout_gate, &timeout_calls);
    assert_dns_redirect_second_host_cancel(
        dir.path(),
        redir_srv.port,
        source,
        &slow2_rx,
        &slow2_gate,
    );
}

fn install_dns_controls_hook(
    ok_port: u16,
    redir_port: u16,
    timeout_gate: Arc<Gate>,
    timeout_calls: Arc<AtomicUsize>,
    slow2_gate: Arc<Gate>,
    slow2_tx: mpsc::Sender<String>,
) {
    set_dns_lookup_hook_for_test(Some(Arc::new(move |host_port: &str| {
        if host_port == format!("ok-dns.test:{ok_port}") {
            return Ok(vec![SocketAddr::new(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                ok_port,
            )]);
        }
        if host_port.starts_with("timeout-dns.test:") {
            timeout_calls.fetch_add(1, Ordering::SeqCst);
            timeout_gate.wait(Duration::from_secs(5));
            return Ok(vec![]);
        }
        if host_port == format!("redir1-dns.test:{redir_port}") {
            return Ok(vec![SocketAddr::new(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                redir_port,
            )]);
        }
        if host_port.starts_with("slow2-dns.test:") {
            let _ = slow2_tx.send(host_port.to_string());
            slow2_gate.wait(Duration::from_secs(5));
            return Ok(vec![]);
        }
        Ok(vec![])
    })));
}

fn assert_dns_ok_and_not_found(dir: &Path, ok_port: u16, source: &CaptureSourceFacts) {
    let strm_ok = dir.join("ok-dns.strm");
    std::fs::write(&strm_ok, format!("http://ok-dns.test:{ok_port}/v.mkv\n")).unwrap();
    let cap = capture_with_deadline(&strm_ok, source, &WorkControl::default(), 4_000)
        .expect("DNS success control must capture audio");
    assert_eq!(cap.metrics.time_mapping_version, 4);
    assert!(cap.metrics.sample_count.unwrap_or(0) > 0);

    let strm_missing = dir.join("missing-dns.strm");
    std::fs::write(&strm_missing, "http://missing-dns.test:9/v.mkv\n").unwrap();
    let err_missing =
        capture_with_deadline(&strm_missing, source, &WorkControl::default(), 4_000).unwrap_err();
    assert_eq!(
        err_missing.kind,
        CaptureFailureKind::Decode,
        "{err_missing:?}"
    );
    assert!(
        err_missing
            .message
            .to_ascii_lowercase()
            .contains("host not found"),
        "expected host not found detail, got: {}",
        err_missing.message
    );
}

fn assert_dns_pure_timeout(
    dir: &Path,
    source: &CaptureSourceFacts,
    timeout_gate: &Gate,
    timeout_calls: &AtomicUsize,
) {
    let strm_timeout = dir.join("timeout-dns.strm");
    std::fs::write(&strm_timeout, "http://timeout-dns.test:9/v.mkv\n").unwrap();
    let t0 = Instant::now();
    let err_timeout =
        capture_with_deadline(&strm_timeout, source, &WorkControl::default(), 250).unwrap_err();
    assert_eq!(
        err_timeout.kind,
        CaptureFailureKind::Timeout,
        "{err_timeout:?}"
    );
    assert!(t0.elapsed() < Duration::from_millis(800));
    assert_eq!(timeout_calls.load(Ordering::SeqCst), 1);
    timeout_gate.release();
}

fn assert_dns_redirect_second_host_cancel(
    dir: &Path,
    redir_port: u16,
    source: &CaptureSourceFacts,
    slow2_rx: &mpsc::Receiver<String>,
    slow2_gate: &Gate,
) {
    let strm_redir = dir.join("redir-slow2.strm");
    std::fs::write(
        &strm_redir,
        format!("http://redir1-dns.test:{redir_port}/start\n"),
    )
    .unwrap();
    let control = WorkControl::default();
    let (ctrl_run, src_run) = (control.clone(), source.clone());
    let h =
        std::thread::spawn(move || capture_with_deadline(&strm_redir, &src_run, &ctrl_run, 1_800));
    let seen2 = slow2_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("redirect must reach second hostname DNS lookup");
    assert_eq!(seen2, "slow2-dns.test:9");

    let t_cancel = Instant::now();
    control.cancel();
    let err_redir = h.join().unwrap().unwrap_err();
    assert_eq!(
        err_redir.kind,
        CaptureFailureKind::Cancelled,
        "{err_redir:?}"
    );
    assert!(t_cancel.elapsed() < Duration::from_millis(500));
    slow2_gate.release();
}

#[cfg(unix)]
pub(super) fn run_cancel_during_tcp_handshake(source: &CaptureSourceFacts) {
    let _reset = HookResetGuard;
    marker::media_read::configure_remote_reads(1, Duration::from_millis(500));
    let dir = tempfile::tempdir().unwrap();
    let strm = dir.path().join("slow-tcp.strm");
    std::fs::write(&strm, "http://slow-tcp.test:9/video.mkv\n").unwrap();

    let target_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9);
    set_dns_lookup_hook_for_test(Some(Arc::new(move |host_port: &str| {
        if host_port == "slow-tcp.test:9" {
            return Ok(vec![target_addr]);
        }
        Ok(vec![])
    })));

    let (started_tx, started_rx) = mpsc::channel::<SocketAddr>();
    let (closed_tx, closed_rx) = mpsc::channel::<()>();
    let releases: Arc<Mutex<Vec<PendingTcpHandshakeRelease>>> = Arc::new(Mutex::new(Vec::new()));
    let releases_hook = Arc::clone(&releases);
    set_tcp_connect_hook_for_test(Some(Arc::new(move |addr: SocketAddr| {
        if addr != target_addr {
            return None;
        }
        let closed_tx = closed_tx.clone();
        let (pending, release) = PendingTcpHandshake::new(move || {
            let _ = closed_tx.send(());
        });
        releases_hook.lock().unwrap().push(release);
        let _ = started_tx.send(addr);
        Some(pending)
    })));

    let control = WorkControl::default();
    let (ctrl_run, strm_run, src_run) = (control.clone(), strm.clone(), source.clone());
    let worker =
        std::thread::spawn(move || capture_with_deadline(&strm_run, &src_run, &ctrl_run, 1_800));

    let seen_addr = started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("TCP hook must observe handshake start after instant DNS");
    assert_eq!(seen_addr, target_addr);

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

    let err = worker.join().unwrap().unwrap_err();
    let cancel_elapsed = cancel_at.elapsed();
    assert_eq!(err.kind, CaptureFailureKind::Cancelled, "{err:?}");
    assert!(
        cancel_elapsed < Duration::from_millis(500),
        "TCP cancel must return promptly before handshake release: {cancel_elapsed:?}"
    );
    closed_rx
        .recv_timeout(Duration::from_millis(500))
        .expect("pending handshake socket must close on cancel");
    let waiter_elapsed = permit_rx
        .recv_timeout(Duration::from_millis(1_100))
        .expect("queued remote reader must acquire permit after default interval");
    waiter.join().unwrap();
    assert!(
        waiter_elapsed >= Duration::from_millis(400),
        "{waiter_elapsed:?}"
    );
    assert!(
        waiter_elapsed < Duration::from_millis(1_100),
        "{waiter_elapsed:?}"
    );

    for mut rel in releases.lock().unwrap().drain(..) {
        rel.release();
    }
}

#[cfg(unix)]
pub(super) fn run_tcp_connect_controls(mkv: &Path, source: &CaptureSourceFacts) {
    let _reset = HookResetGuard;
    marker::media_read::configure_remote_reads(1, Duration::from_millis(0));
    let dir = tempfile::tempdir().unwrap();

    let srv_ok = ControlledServer::start(mkv.to_path_buf(), BlockMode::None, None, None);
    assert_tcp_success_control(dir.path(), srv_ok.port, source);
    assert_tcp_refused_fallback_control(dir.path(), srv_ok.port, source);
    assert_tcp_pure_timeout_control(dir.path(), source);
}

#[cfg(unix)]
fn assert_tcp_success_control(dir: &Path, ok_port: u16, source: &CaptureSourceFacts) {
    set_dns_lookup_hook_for_test(None);
    set_tcp_connect_hook_for_test(None);
    let strm = dir.join("tcp-ok.strm");
    std::fs::write(&strm, format!("http://127.0.0.1:{ok_port}/ok.mkv\n")).unwrap();
    let cap = capture_with_deadline(&strm, source, &WorkControl::default(), 4_000)
        .expect("normal non-blocking TCP connect must succeed");
    assert_eq!(cap.metrics.time_mapping_version, 4);
    assert!(cap.metrics.sample_count.unwrap_or(0) > 0);
}

#[cfg(unix)]
fn assert_tcp_refused_fallback_control(dir: &Path, ok_port: u16, source: &CaptureSourceFacts) {
    let refused_port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let refused_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), refused_port);
    let ok_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), ok_port);
    set_tcp_connect_hook_for_test(None);
    set_dns_lookup_hook_for_test(Some(Arc::new(move |host_port: &str| {
        if host_port == format!("fallback-tcp.test:{ok_port}") {
            return Ok(vec![refused_addr, ok_addr]);
        }
        Ok(vec![])
    })));
    let strm = dir.join("tcp-fallback.strm");
    std::fs::write(
        &strm,
        format!("http://fallback-tcp.test:{ok_port}/fb.mkv\n"),
    )
    .unwrap();
    let cap = capture_with_deadline(&strm, source, &WorkControl::default(), 4_000)
        .expect("TCP connect must fall back to second address after ECONNREFUSED");
    assert_eq!(cap.metrics.time_mapping_version, 4);
    assert!(cap.metrics.sample_count.unwrap_or(0) > 0);
}

#[cfg(unix)]
fn assert_tcp_pure_timeout_control(dir: &Path, source: &CaptureSourceFacts) {
    let slow_a = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9);
    let slow_b = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 10);
    set_dns_lookup_hook_for_test(Some(Arc::new(move |host_port: &str| {
        if host_port == "timeout-tcp.test:9" {
            return Ok(vec![slow_a, slow_b]);
        }
        Ok(vec![])
    })));
    let (closed_tx, closed_rx) = mpsc::channel::<()>();
    let releases: Arc<Mutex<Vec<PendingTcpHandshakeRelease>>> = Arc::new(Mutex::new(Vec::new()));
    let releases_hook = Arc::clone(&releases);
    set_tcp_connect_hook_for_test(Some(Arc::new(move |addr: SocketAddr| {
        if addr != slow_a && addr != slow_b {
            return None;
        }
        let closed_tx = closed_tx.clone();
        let (pending, release) = PendingTcpHandshake::new(move || {
            let _ = closed_tx.send(());
        });
        releases_hook.lock().unwrap().push(release);
        Some(pending)
    })));

    let strm = dir.join("tcp-timeout.strm");
    std::fs::write(&strm, "http://timeout-tcp.test:9/t.mkv\n").unwrap();
    let t0 = Instant::now();
    let err = capture_with_deadline(&strm, source, &WorkControl::default(), 250).unwrap_err();
    let elapsed = t0.elapsed();
    assert_eq!(err.kind, CaptureFailureKind::Timeout, "{err:?}");
    assert!(
        elapsed < Duration::from_millis(800),
        "TCP pure timeout must honor shared deadline across addresses: {elapsed:?}"
    );
    closed_rx
        .recv_timeout(Duration::from_millis(500))
        .expect("pending handshake socket must close on timeout");

    for mut rel in releases.lock().unwrap().drain(..) {
        rel.release();
    }
}
