//! Managed child-process plugin supervisor (spawn, healthz, backoff, graceful stop).

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::http::Method;
use parking_lot::{Mutex, RwLock};
use tokio::process::{Child, Command};
use tokio::sync::Notify;

use super::env::build_child_env;
use super::log_pipe::spawn_log_pipe;
use super::uds_client::{check_health, send_json_request};
use super::{
    ProcessError, ProcessPluginSpec, ProcessPluginState, ProcessPluginStatusView, sha256_file_hex,
};

const HEALTH_POLL_INTERVAL: Duration = Duration::from_secs(10);
const HEALTH_RPC_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_CONSECUTIVE_HEALTH_FAILS: u32 = 3;
const BACKOFF_SCHEDULE_SECS: &[u64] = &[1, 2, 4, 8, 16, 30];
const CRASH_WINDOW: Duration = Duration::from_secs(300);

struct ManagedProcess {
    spec: ProcessPluginSpec,
    stop: Arc<AtomicBool>,
    restart_notify: Arc<Notify>,
    ready_notify: Arc<Notify>,
    state_notify: Arc<Notify>,
    status: Mutex<ProcessPluginStatusView>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl ManagedProcess {
    fn set_status(&self, f: impl FnOnce(&mut ProcessPluginStatusView)) {
        let mut guard = self.status.lock();
        f(&mut guard);
    }

    fn snapshot(&self) -> ProcessPluginStatusView {
        self.status.lock().clone()
    }
}

pub struct ProcessSupervisor {
    entries: RwLock<HashMap<String, Arc<ManagedProcess>>>,
    state_notify: Arc<Notify>,
}

impl Default for ProcessSupervisor {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessSupervisor {
    pub fn new() -> Self {
        Self::with_state_notify(Arc::new(Notify::new()))
    }

    pub fn with_state_notify(state_notify: Arc<Notify>) -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
            state_notify,
        }
    }

    pub fn status(&self, plugin_id: &str) -> ProcessPluginStatusView {
        let entry = self.entries.read().get(plugin_id).cloned();
        match entry {
            Some(proc) => proc.snapshot(),
            None => ProcessPluginStatusView::stopped(plugin_id.to_string()),
        }
    }

    pub(crate) fn socket_path_if_ready(&self, plugin_id: &str) -> Option<std::path::PathBuf> {
        let entry = self.entries.read().get(plugin_id).cloned()?;
        let snap = entry.snapshot();
        if snap.state == ProcessPluginState::Ready {
            Some(entry.spec.socket_path.clone())
        } else {
            None
        }
    }

    pub fn running_plugin_ids(&self) -> Vec<String> {
        self.entries.read().keys().cloned().collect()
    }

    pub async fn start_plugin(
        &self,
        spec: ProcessPluginSpec,
        instance_writable: bool,
        trust_verified: bool,
    ) -> Result<(), ProcessError> {
        if !instance_writable {
            return Err(ProcessError::ReadOnlyInstance);
        }
        if !trust_verified {
            return Err(ProcessError::TrustRequired(spec.plugin_id.clone()));
        }
        verify_and_prepare_binary(&spec.binary_path, &spec.binary_sha256)?;
        prepare_private_dir(Path::new("/tmp/cm-psock"))?;
        prepare_private_dir(&spec.plugin_data_dir)?;

        let pid = spec.plugin_id.clone();
        let _ = self.stop_plugin(&pid).await;

        let initial_status = ProcessPluginStatusView {
            plugin_id: pid.clone(),
            state: ProcessPluginState::Starting,
            pid: None,
            platform: Some(spec.platform.clone()),
            socket_path: Some(spec.socket_path.to_string_lossy().into_owned()),
            restart_count: 0,
            last_exit_code: None,
            last_error: None,
            active_jobs: 0,
            started_at: None,
        };
        let managed = Arc::new(ManagedProcess {
            spec,
            stop: Arc::new(AtomicBool::new(false)),
            restart_notify: Arc::new(Notify::new()),
            ready_notify: Arc::new(Notify::new()),
            state_notify: Arc::clone(&self.state_notify),
            status: Mutex::new(initial_status),
            task: Mutex::new(None),
        });
        let worker = Arc::clone(&managed);
        let handle = tokio::spawn(supervise_loop(worker));
        *managed.task.lock() = Some(handle);
        self.entries.write().insert(pid, managed);
        Ok(())
    }

    pub async fn wait_ready(&self, plugin_id: &str, timeout: Duration) -> Result<(), ProcessError> {
        let entry = self
            .entries
            .read()
            .get(plugin_id)
            .cloned()
            .ok_or_else(|| ProcessError::NotRunning(plugin_id.to_string()))?;
        let deadline = Instant::now() + timeout;
        loop {
            let snap = entry.snapshot();
            match snap.state {
                ProcessPluginState::Ready => return Ok(()),
                ProcessPluginState::Degraded | ProcessPluginState::Stopped => {
                    return Err(ProcessError::NotReady(
                        snap.last_error
                            .unwrap_or_else(|| snap.state.as_str().to_string()),
                    ));
                }
                ProcessPluginState::Starting | ProcessPluginState::Backoff => {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(ProcessError::Timeout);
                    }
                    let notified = entry.ready_notify.notified();
                    let _ =
                        tokio::time::timeout(rem.min(Duration::from_millis(100)), notified).await;
                }
            }
        }
    }

    pub async fn stop_plugin(&self, plugin_id: &str) -> Result<(), ProcessError> {
        let entry = self.entries.write().remove(plugin_id);
        let Some(managed) = entry else {
            return Ok(());
        };
        managed.stop.store(true, Ordering::SeqCst);
        managed.restart_notify.notify_waiters();
        managed.ready_notify.notify_waiters();
        // Wake action_consumer immediately so it aborts any open SSE UDS stream before SIGTERM waits.
        self.state_notify.notify_waiters();
        tokio::task::yield_now().await;
        let handle = managed.task.lock().take();
        if let Some(h) = handle {
            let _ = h.await;
        }
        let _ = fs::remove_file(&managed.spec.socket_path);
        managed.set_status(|s| {
            s.state = ProcessPluginState::Stopped;
            s.pid = None;
            s.active_jobs = 0;
        });
        Ok(())
    }

    pub async fn stop_all(&self) {
        let ids: Vec<String> = self.entries.read().keys().cloned().collect();
        for id in ids {
            let _ = self.stop_plugin(&id).await;
        }
    }

    pub async fn restart_plugin(&self, plugin_id: &str) -> Result<(), ProcessError> {
        let entry = self
            .entries
            .read()
            .get(plugin_id)
            .cloned()
            .ok_or_else(|| ProcessError::NotRunning(plugin_id.to_string()))?;
        verify_and_prepare_binary(&entry.spec.binary_path, &entry.spec.binary_sha256)?;
        entry.restart_notify.notify_waiters();
        Ok(())
    }

    pub(crate) async fn push_config(
        &self,
        plugin_id: &str,
        config_json: &str,
    ) -> Result<(), ProcessError> {
        let sock = self
            .socket_path_if_ready(plugin_id)
            .ok_or_else(|| ProcessError::NotReady(plugin_id.to_string()))?;
        let (status, _) = send_json_request(
            &sock,
            Method::POST,
            "/config",
            Some(config_json.as_bytes()),
            HEALTH_RPC_TIMEOUT,
        )
        .await?;
        if !status.is_success() {
            return Err(ProcessError::Protocol(format!(
                "POST /config returned HTTP {}",
                status.as_u16()
            )));
        }
        Ok(())
    }

    pub(crate) async fn push_event(
        &self,
        plugin_id: &str,
        event_json: &[u8],
    ) -> Result<(), ProcessError> {
        let sock = self
            .socket_path_if_ready(plugin_id)
            .ok_or_else(|| ProcessError::NotReady(plugin_id.to_string()))?;
        let (status, _) = send_json_request(
            &sock,
            Method::POST,
            "/events",
            Some(event_json),
            Duration::from_secs(5),
        )
        .await?;
        if !status.is_success() {
            return Err(ProcessError::Protocol(format!(
                "POST /events returned HTTP {}",
                status.as_u16()
            )));
        }
        Ok(())
    }
}

fn prepare_private_dir(path: &Path) -> Result<(), ProcessError> {
    fs::create_dir_all(path)
        .map_err(|e| ProcessError::Io(format!("create {}: {e}", path.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|e| ProcessError::Io(format!("chmod 0700 {}: {e}", path.display())))?;
    }
    Ok(())
}

pub(crate) fn verify_and_prepare_binary(
    binary_path: &Path,
    expected_sha256: &str,
) -> Result<(), ProcessError> {
    if !binary_path.is_file() {
        return Err(ProcessError::BinaryMissing(
            binary_path.display().to_string(),
        ));
    }
    let actual = sha256_file_hex(binary_path)?;
    if actual != expected_sha256.to_ascii_lowercase() {
        return Err(ProcessError::BinaryDigestMismatch {
            expected: expected_sha256.to_string(),
            actual,
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Strip setuid/setgid and keep owner-only rwx.
        fs::set_permissions(binary_path, fs::Permissions::from_mode(0o700))
            .map_err(|e| ProcessError::Io(format!("chmod 0700 {}: {e}", binary_path.display())))?;
    }
    Ok(())
}

fn build_command(spec: &ProcessPluginSpec) -> Result<Command, ProcessError> {
    let mut cmd = Command::new(&spec.binary_path);
    cmd.env_clear();
    for (k, v) in build_child_env(spec) {
        cmd.env(k, v);
    }
    cmd.current_dir(&spec.plugin_data_dir);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.kill_on_drop(true);
    #[cfg(target_os = "linux")]
    {
        let parent_pid = std::process::id() as libc::pid_t;
        // SAFETY: `pre_exec` runs between `fork` and `exec` in the child; only
        // async-signal-safe libc calls (`prctl`, `getppid`, `_exit`) are made.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != parent_pid {
                    libc::_exit(1);
                }
                Ok(())
            });
        }
    }
    Ok(cmd)
}

async fn supervise_loop(managed: Arc<ManagedProcess>) {
    let mut crash_times: VecDeque<Instant> = VecDeque::new();
    let mut backoff_idx: usize = 0;

    while !managed.stop.load(Ordering::SeqCst) {
        let _ = fs::remove_file(&managed.spec.socket_path);
        managed.set_status(|s| {
            s.state = ProcessPluginState::Starting;
            s.pid = None;
        });

        let mut child = match build_command(&managed.spec).and_then(|mut c| {
            c.spawn()
                .map_err(|e| ProcessError::Io(format!("spawn failed: {e}")))
        }) {
            Ok(c) => c,
            Err(err) => {
                managed.set_status(|s| {
                    s.last_error = Some(err.to_string());
                    s.state = ProcessPluginState::Backoff;
                });
                managed.ready_notify.notify_waiters();
                if !record_crash_or_degrade(&managed, &mut crash_times, &mut backoff_idx).await {
                    break;
                }
                continue;
            }
        };

        let log_lock = Arc::new(tokio::sync::Mutex::new(()));
        let stdout_task = child.stdout.take().map(|out| {
            spawn_log_pipe(
                out,
                managed.spec.log_dir.clone(),
                managed.spec.plugin_id.clone(),
                "stdout",
                log_lock.clone(),
            )
        });
        let stderr_task = child.stderr.take().map(|err| {
            spawn_log_pipe(
                err,
                managed.spec.log_dir.clone(),
                managed.spec.plugin_id.clone(),
                "stderr",
                log_lock,
            )
        });

        managed.set_status(|s| {
            s.pid = child.id();
            s.started_at = Some(store::unix_now());
            s.last_error = None;
        });

        let exit_code = run_child_lifecycle(&managed, &mut child).await;
        if let Some(t) = stdout_task {
            let _ = tokio::time::timeout(Duration::from_secs(1), t).await;
        }
        if let Some(t) = stderr_task {
            let _ = tokio::time::timeout(Duration::from_secs(1), t).await;
        }
        let _ = fs::remove_file(&managed.spec.socket_path);

        managed.set_status(|s| {
            s.pid = None;
            s.last_exit_code = exit_code;
            s.active_jobs = 0;
        });

        if managed.stop.load(Ordering::SeqCst) {
            break;
        }
        if !record_crash_or_degrade(&managed, &mut crash_times, &mut backoff_idx).await {
            break;
        }
    }

    if managed.stop.load(Ordering::SeqCst) {
        managed.set_status(|s| {
            s.state = ProcessPluginState::Stopped;
            s.pid = None;
        });
    }
    managed.ready_notify.notify_waiters();
}

async fn run_child_lifecycle(managed: &ManagedProcess, child: &mut Child) -> Option<i32> {
    let start_deadline = Instant::now() + managed.spec.startup_timeout;
    let mut ready = false;
    let mut consecutive_fails = 0u32;

    loop {
        if managed.stop.load(Ordering::SeqCst) {
            return terminate_child(child, managed.spec.graceful_shutdown_timeout).await;
        }
        if let Ok(Some(status)) = child.try_wait() {
            return status.code();
        }
        let health = check_health(
            &managed.spec.socket_path,
            &managed.spec.health_path,
            HEALTH_RPC_TIMEOUT,
        )
        .await;
        match health {
            Ok(snap) => {
                consecutive_fails = 0;
                if !ready && snap.status == "ok" {
                    ready = true;
                    managed.set_status(|s| {
                        s.state = ProcessPluginState::Ready;
                        s.active_jobs = snap.active_jobs;
                        s.last_error = None;
                    });
                    managed.ready_notify.notify_waiters();
                    managed.state_notify.notify_waiters();
                } else if ready {
                    managed.set_status(|s| s.active_jobs = snap.active_jobs);
                }
            }
            Err(err) => {
                if !ready && Instant::now() >= start_deadline {
                    managed.set_status(|s| s.last_error = Some(format!("startup timeout: {err}")));
                    return terminate_child(child, managed.spec.graceful_shutdown_timeout).await;
                }
                if ready {
                    consecutive_fails += 1;
                    if consecutive_fails >= MAX_CONSECUTIVE_HEALTH_FAILS {
                        managed
                            .set_status(|s| s.last_error = Some(format!("health failed: {err}")));
                        return terminate_child(child, managed.spec.graceful_shutdown_timeout)
                            .await;
                    }
                }
            }
        }
        let sleep_dur = if ready {
            HEALTH_POLL_INTERVAL
        } else {
            Duration::from_millis(100)
        };
        tokio::select! {
            _ = tokio::time::sleep(sleep_dur) => {},
            _ = managed.restart_notify.notified() => {
                return terminate_child(child, managed.spec.graceful_shutdown_timeout).await;
            }
        }
    }
}

async fn terminate_child(child: &mut Child, grace: Duration) -> Option<i32> {
    #[cfg(unix)]
    if let Some(raw_pid) = child.id() {
        // SAFETY: Sending SIGTERM to our own live child process PID.
        unsafe {
            libc::kill(raw_pid as libc::pid_t, libc::SIGTERM);
        }
    }
    match tokio::time::timeout(grace, child.wait()).await {
        Ok(Ok(status)) => status.code(),
        _ => {
            let _ = child.kill().await;
            child.wait().await.ok().and_then(|s| s.code())
        }
    }
}

async fn record_crash_or_degrade(
    managed: &ManagedProcess,
    crash_times: &mut VecDeque<Instant>,
    backoff_idx: &mut usize,
) -> bool {
    let now = Instant::now();
    while crash_times
        .front()
        .is_some_and(|t| now.duration_since(*t) > CRASH_WINDOW)
    {
        crash_times.pop_front();
    }
    crash_times.push_back(now);
    managed.set_status(|s| s.restart_count = s.restart_count.saturating_add(1));

    let max_crashes = managed.spec.max_restart_attempts.max(1) as usize;
    if crash_times.len() >= max_crashes {
        managed.set_status(|s| {
            s.state = ProcessPluginState::Degraded;
            if s.last_error.is_none() {
                s.last_error = Some("too many restarts in 5 minutes".into());
            }
        });
        managed.ready_notify.notify_waiters();
        return false;
    }

    let delay_secs = BACKOFF_SCHEDULE_SECS[(*backoff_idx).min(BACKOFF_SCHEDULE_SECS.len() - 1)];
    *backoff_idx = (*backoff_idx + 1).min(BACKOFF_SCHEDULE_SECS.len() - 1);
    managed.set_status(|s| s.state = ProcessPluginState::Backoff);
    managed.ready_notify.notify_waiters();

    tokio::select! {
        _ = tokio::time::sleep(Duration::from_secs(delay_secs)) => {},
        _ = managed.restart_notify.notified() => {},
    }
    !managed.stop.load(Ordering::SeqCst)
}
