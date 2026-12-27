//! Background child-process runner loop, file lock, and signal handling for `ProcessSupervisor`.

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tokio::process::{Child, Command};

use super::super::directory_lease::try_claim_directory;
use super::super::env::build_child_env;
use super::super::log_pipe::spawn_log_pipe;
use super::super::uds_client::check_health;
use super::super::{ProcessError, ProcessPluginSpec, ProcessPluginState, sha256_file_hex};
use super::{
    BACKOFF_SCHEDULE_SECS, CRASH_WINDOW, FileIdentity, HEALTH_POLL_INTERVAL, HEALTH_RPC_TIMEOUT,
    MAX_CONSECUTIVE_HEALTH_FAILS, ManagedProcess,
};

pub(super) fn prepare_private_dir(path: &Path) -> Result<(), ProcessError> {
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

fn build_command(spec: &ProcessPluginSpec, libraries_json: &str) -> Result<Command, ProcessError> {
    let mut cmd = Command::new(&spec.binary_path);
    cmd.env_clear();
    for (k, v) in build_child_env(spec, libraries_json) {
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

async fn wait_for_lease_loss(lost: &Option<Arc<tokio::sync::Notify>>) {
    if let Some(n) = lost.as_ref() {
        n.notified().await;
    } else {
        std::future::pending::<()>().await;
    }
}

fn is_fatal_preflight_error(err: &ProcessError) -> bool {
    matches!(
        err,
        ProcessError::BinaryDigestMismatch { .. }
            | ProcessError::BinaryMissing(_)
            | ProcessError::TrustRequired(_)
            | ProcessError::ReadOnlyInstance
            | ProcessError::NotRunning(_)
    )
}

async fn acquire_directory_lease_or_wait(
    managed: &ManagedProcess,
) -> Option<super::super::directory_lease::DirectoryLease> {
    match try_claim_directory(&managed.spec.host_data_dir, &managed.spec.plugin_id) {
        Ok(Some(lease)) => Some(lease),
        Ok(None) => {
            managed.set_status(|s| {
                s.state = ProcessPluginState::Backoff;
                s.last_error = Some("plugin data dir locked by another instance".into());
            });
            let lost = managed.owner.lost_notify();
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(200)) => {},
                _ = managed.restart_notify.notified() => {},
                _ = wait_for_lease_loss(&lost) => {},
            }
            None
        }
        Err(err) => {
            managed.set_status(|s| {
                s.state = ProcessPluginState::Backoff;
                s.last_error = Some(err.to_string());
            });
            let lost = managed.owner.lost_notify();
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(200)) => {},
                _ = managed.restart_notify.notified() => {},
                _ = wait_for_lease_loss(&lost) => {},
            }
            None
        }
    }
}

async fn run_preflight_step(
    managed: &ManagedProcess,
    crash_times: &mut VecDeque<Instant>,
    backoff_idx: &mut usize,
) -> Result<Option<String>, ()> {
    let bin_path = managed.spec.binary_path.clone();
    let expected_sha = managed.spec.binary_sha256.clone();
    let data_dir = managed.spec.plugin_data_dir.clone();
    let preflight = Arc::clone(&managed.preflight);
    let preflight_res = tokio::task::spawn_blocking(move || {
        verify_and_prepare_binary(&bin_path, &expected_sha)?;
        let fresh_libraries_json = preflight()?;
        prepare_private_dir(&data_dir)?;
        Ok::<String, ProcessError>(fresh_libraries_json)
    })
    .await
    .unwrap_or_else(|e| Err(ProcessError::Io(format!("preflight join failed: {e}"))));
    let fresh_libraries_json = match preflight_res {
        Ok(json) => json,
        Err(err) => {
            let fatal = is_fatal_preflight_error(&err);
            managed.set_status(|s| {
                s.last_error = Some(err.to_string());
                s.pid = None;
                s.state = if fatal {
                    ProcessPluginState::Degraded
                } else {
                    ProcessPluginState::Backoff
                };
            });
            managed.ready_notify.notify_waiters();
            if fatal {
                tracing::error!(
                    plugin_id = %managed.spec.plugin_id,
                    error = %err,
                    "进程插件重启前校验失败，停止重试"
                );
                return Err(());
            }
            if !record_crash_or_degrade(managed, crash_times, backoff_idx).await {
                return Err(());
            }
            return Ok(None);
        }
    };
    Ok(Some(fresh_libraries_json))
}

fn spawn_child_with_pipes(
    managed: &ManagedProcess,
    libraries_json: &str,
) -> Result<
    (
        Child,
        Option<tokio::task::JoinHandle<()>>,
        Option<tokio::task::JoinHandle<()>>,
    ),
    ProcessError,
> {
    let mut child = build_command(&managed.spec, libraries_json).and_then(|mut c| {
        c.spawn()
            .map_err(|e| ProcessError::Io(format!("spawn failed: {e}")))
    })?;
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
    Ok((child, stdout_task, stderr_task))
}

pub(super) async fn supervise_loop(managed: Arc<ManagedProcess>) -> Result<(), String> {
    let mut crash_times: VecDeque<Instant> = VecDeque::new();
    let mut backoff_idx: usize = 0;

    while !managed.stop.load(Ordering::SeqCst) && managed.owner.is_current() {
        let Some(_dir_lock) = acquire_directory_lease_or_wait(&managed).await else {
            continue;
        };
        if managed.stop.load(Ordering::SeqCst) || !managed.owner.is_current() {
            break;
        }
        let fresh_libraries_json =
            match run_preflight_step(&managed, &mut crash_times, &mut backoff_idx).await {
                Ok(Some(json)) => json,
                Ok(None) => continue,
                Err(()) => break,
            };
        if managed.stop.load(Ordering::SeqCst) || !managed.owner.is_current() {
            break;
        }
        remove_socket_if_owned(&managed);
        if fs::symlink_metadata(&managed.spec.socket_path).is_ok() {
            let _ = fs::remove_file(&managed.spec.socket_path);
        }
        managed.ready_spawn_id.store(0, Ordering::Release);
        managed.set_status(|s| {
            s.state = ProcessPluginState::Starting;
            s.pid = None;
        });
        let (mut child, stdout_task, stderr_task) =
            match spawn_child_with_pipes(&managed, &fresh_libraries_json) {
                Ok(parts) => parts,
                Err(err) => {
                    managed.set_status(|s| {
                        s.last_error = Some(err.to_string());
                        s.state = ProcessPluginState::Backoff;
                    });
                    managed.ready_notify.notify_waiters();
                    if !record_crash_or_degrade(&managed, &mut crash_times, &mut backoff_idx).await
                    {
                        break;
                    }
                    continue;
                }
            };
        // Re-check owner immediately after spawn so a lost owner kills right away.
        let exit_code = if managed.stop.load(Ordering::SeqCst) || !managed.owner.is_current() {
            terminate_child(&mut child, managed.spec.graceful_shutdown_timeout).await
        } else {
            run_child_lifecycle(&managed, &mut child).await
        };
        managed.ready_spawn_id.store(0, Ordering::Release);
        if let Some(t) = stdout_task {
            let _ = tokio::time::timeout(Duration::from_secs(1), t).await;
        }
        if let Some(t) = stderr_task {
            let _ = tokio::time::timeout(Duration::from_secs(1), t).await;
        }
        remove_socket_if_owned(&managed);
        managed.set_status(|s| {
            s.pid = None;
            s.last_exit_code = exit_code;
            s.active_jobs = 0;
        });
        if managed.stop.load(Ordering::SeqCst) || !managed.owner.is_current() {
            break;
        }
        if !record_crash_or_degrade(&managed, &mut crash_times, &mut backoff_idx).await {
            break;
        }
    }

    if managed.stop.load(Ordering::SeqCst) || !managed.owner.is_current() {
        managed.set_status(|s| {
            s.state = ProcessPluginState::Stopped;
            s.pid = None;
        });
    }
    managed.ready_notify.notify_waiters();
    Ok(())
}

fn current_file_identity(path: &Path) -> Option<FileIdentity> {
    let meta = fs::symlink_metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(FileIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

pub(super) fn remove_socket_if_owned(managed: &ManagedProcess) {
    let recorded = managed.socket_identity.lock().take();
    let Some(expected) = recorded else {
        return;
    };
    if current_file_identity(&managed.spec.socket_path) == Some(expected) {
        let _ = fs::remove_file(&managed.spec.socket_path);
    }
}

async fn run_child_lifecycle(managed: &ManagedProcess, child: &mut Child) -> Option<i32> {
    let start_deadline = Instant::now() + managed.spec.startup_timeout;
    let spawn_id = super::NEXT_SPAWN_ID.fetch_add(1, Ordering::Relaxed);
    let mut ready = false;
    let mut consecutive_fails = 0u32;
    let lost = managed.owner.lost_notify();

    loop {
        if managed.stop.load(Ordering::SeqCst) || !managed.owner.is_current() {
            return terminate_child(child, managed.spec.graceful_shutdown_timeout).await;
        }
        if let Ok(Some(status)) = child.try_wait() {
            return status.code();
        }
        let check_timeout = if ready {
            HEALTH_RPC_TIMEOUT
        } else {
            let remaining = start_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                managed.set_status(|s| {
                    s.last_error = Some("startup timeout: health check did not become ok".into())
                });
                return terminate_child(child, managed.spec.graceful_shutdown_timeout).await;
            }
            remaining.min(HEALTH_RPC_TIMEOUT)
        };
        if managed.socket_identity.lock().is_none()
            && let Some(ident) = current_file_identity(&managed.spec.socket_path)
        {
            *managed.socket_identity.lock() = Some(ident);
        }
        let health = check_health(
            &managed.spec.socket_path,
            &managed.spec.health_path,
            check_timeout,
        )
        .await;
        if managed.socket_identity.lock().is_none()
            && let Some(ident) = current_file_identity(&managed.spec.socket_path)
        {
            *managed.socket_identity.lock() = Some(ident);
        }
        if managed.stop.load(Ordering::SeqCst) || !managed.owner.is_current() {
            return terminate_child(child, managed.spec.graceful_shutdown_timeout).await;
        }
        match health {
            Ok(snap) => {
                consecutive_fails = 0;
                if !ready {
                    if managed.stop.load(Ordering::SeqCst) || !managed.owner.is_current() {
                        return terminate_child(child, managed.spec.graceful_shutdown_timeout)
                            .await;
                    }
                    ready = true;
                    managed.ready_spawn_id.store(spawn_id, Ordering::Release);
                    managed.set_status(|s| {
                        s.state = ProcessPluginState::Ready;
                        s.active_jobs = snap.active_jobs;
                        s.last_error = None;
                    });
                    managed.ready_notify.notify_waiters();
                    managed.state_notify.notify_waiters();
                    managed.events_notify.notify_waiters();
                } else {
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
                        managed.ready_spawn_id.store(0, Ordering::Release);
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
            _ = wait_for_lease_loss(&lost) => {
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
    if managed.stop.load(Ordering::SeqCst) || !managed.owner.is_current() {
        return false;
    }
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

    let lost = managed.owner.lost_notify();
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_secs(delay_secs)) => {},
        _ = managed.restart_notify.notified() => {},
        _ = wait_for_lease_loss(&lost) => {},
    }
    !managed.stop.load(Ordering::SeqCst) && managed.owner.is_current()
}
