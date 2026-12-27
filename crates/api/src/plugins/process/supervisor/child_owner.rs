//! Process-group ownership and flock-holding guardian for child-process plugins.
//!
//! On macOS there is no `PR_SET_PDEATHSIG`. We spawn a tiny `crawler-media` guardian
//! process carrying a duplicated `DirectoryLease` flock FD and a control pipe from
//! the parent. If the parent exits, crashes, or drops the pipe, the guardian kills
//! the plugin's entire process group before exiting and releasing the flock.

use std::process::Stdio;
use std::time::Duration;

use tokio::process::{Child, ChildStderr, ChildStdout, Command};

use super::super::directory_lease::DirectoryLease;
use super::super::env::build_child_env;
use super::super::{ProcessError, ProcessPluginSpec};

#[cfg(target_os = "macos")]
pub(super) const GUARDIAN_FLAG: &str = "--cm-internal-process-owner";

#[cfg(target_os = "macos")]
fn set_cloexec(fd: std::os::unix::io::RawFd, enabled: bool) -> std::io::Result<()> {
    let flags = if enabled { libc::FD_CLOEXEC } else { 0 };
    // SAFETY: fcntl(F_SETFD) only changes the close-on-exec flag on an open fd owned by this process.
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, flags) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Entrypoint invoked from `crawler-media`'s plain `fn main()` before Tokio starts.
#[cfg(target_os = "macos")]
pub fn run_guardian(args: &[String]) -> ! {
    use std::fs::File;
    use std::os::unix::io::FromRawFd;
    use std::os::unix::process::CommandExt;
    use std::time::Instant;

    if args.len() != 4 {
        eprintln!("invalid process owner guardian arguments");
        std::process::exit(2);
    }
    let Ok(ctl_fd) = args[0].parse::<std::os::unix::io::RawFd>() else {
        eprintln!("invalid guardian ctl_fd");
        std::process::exit(2);
    };
    let Ok(lease_fd) = args[1].parse::<std::os::unix::io::RawFd>() else {
        eprintln!("invalid guardian lease_fd");
        std::process::exit(2);
    };
    let Ok(grace_ms) = args[2].parse::<u64>() else {
        eprintln!("invalid guardian grace_ms");
        std::process::exit(2);
    };
    let plugin_bin = &args[3];

    if let Err(err) = set_cloexec(ctl_fd, true).and_then(|()| set_cloexec(lease_fd, true)) {
        eprintln!("failed to mark guardian fds close-on-exec: {err}");
        std::process::exit(2);
    }
    // SAFETY: parent cleared FD_CLOEXEC specifically for this guardian process to inherit both fds.
    let lease_file = unsafe { File::from_raw_fd(lease_fd) };
    let ctl_file = unsafe { File::from_raw_fd(ctl_fd) };

    let mut cmd = std::process::Command::new(plugin_bin);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .process_group(0);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            eprintln!("guardian failed to spawn plugin `{plugin_bin}`: {err}");
            drop(ctl_file);
            drop(lease_file);
            std::process::exit(127);
        }
    };
    let pgid = -(child.id() as libc::pid_t);
    let mut pfd = libc::pollfd {
        fd: ctl_fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let mut exit_code = 1;
    let mut natural_exit = false;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = status.code().unwrap_or(1);
                natural_exit = true;
                break;
            }
            Ok(None) => {}
            Err(_) => break,
        }
        // SAFETY: polling valid open fd `ctl_fd` with initialized `pollfd`.
        let rc = unsafe { libc::poll(&mut pfd, 1, 25) };
        if rc > 0 && (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            break;
        }
    }
    if !natural_exit {
        // SAFETY: signals the plugin's own dedicated process group created via `process_group(0)`.
        let _ = unsafe { libc::kill(pgid, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_millis(grace_ms);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    exit_code = status.code().unwrap_or(1);
                    break;
                }
                Ok(None) => {}
                Err(_) => break,
            }
            if Instant::now() >= deadline {
                // SAFETY: escalates termination to the plugin's dedicated process group.
                let _ = unsafe { libc::kill(pgid, libc::SIGKILL) };
                if let Ok(status) = child.wait() {
                    exit_code = status.code().unwrap_or(1);
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    // SAFETY: ensure no stray child in the plugin's process group outlives the directory flock.
    let _ = unsafe { libc::kill(pgid, libc::SIGKILL) };
    drop(ctl_file);
    drop(lease_file);
    std::process::exit(exit_code);
}

#[cfg(not(target_os = "macos"))]
pub fn run_guardian(_args: &[String]) -> ! {
    eprintln!("process owner guardian is only used on macOS");
    std::process::exit(2);
}

#[cfg(target_os = "macos")]
fn resolve_guardian_exe() -> Result<std::path::PathBuf, ProcessError> {
    if let Some(custom) = std::env::var_os("CM_PROCESS_OWNER_BIN") {
        let path = std::path::PathBuf::from(custom);
        if path.is_file() {
            return Ok(path);
        }
    }
    let current = std::env::current_exe()
        .map_err(|e| ProcessError::Io(format!("locate current executable: {e}")))?;
    if current.file_stem().and_then(|s| s.to_str()) == Some("crawler-media") {
        return Ok(current);
    }
    for ancestor in current.ancestors().skip(1).take(6) {
        let candidate = ancestor.join("crawler-media");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(ProcessError::Io(
        "process owner guardian binary `crawler-media` not found".into(),
    ))
}

#[cfg(target_os = "macos")]
pub(super) struct OwnedChild {
    child: Child,
    ctl_write: Option<std::fs::File>,
}

#[cfg(not(target_os = "macos"))]
pub(super) struct OwnedChild {
    child: Child,
}

impl OwnedChild {
    #[cfg(target_os = "macos")]
    pub(super) fn spawn(
        spec: &ProcessPluginSpec,
        libraries_json: &str,
        dir_lock: &DirectoryLease,
    ) -> Result<Self, ProcessError> {
        use std::os::unix::io::{AsRawFd, FromRawFd};

        let guardian = resolve_guardian_exe()?;
        let lease_dup = dir_lock.try_clone_for_owner()?;
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: valid 2-element fd array passed to POSIX pipe(2).
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(ProcessError::Io(format!(
                "create guardian control pipe: {}",
                std::io::Error::last_os_error()
            )));
        }
        // SAFETY: fds returned by successful pipe(2) are freshly owned open descriptors.
        let ctl_read = unsafe { std::fs::File::from_raw_fd(fds[0]) };
        let ctl_write = unsafe { std::fs::File::from_raw_fd(fds[1]) };
        set_cloexec(ctl_read.as_raw_fd(), true)
            .and_then(|()| set_cloexec(ctl_write.as_raw_fd(), true))
            .map_err(|e| ProcessError::Io(format!("set FD_CLOEXEC on guardian pipe: {e}")))?;

        let ctl_r_raw = ctl_read.as_raw_fd();
        let lease_raw = lease_dup.as_raw_fd();
        let grace_ms = spec
            .graceful_shutdown_timeout
            .as_millis()
            .clamp(1, u64::MAX as u128) as u64;

        let mut cmd = Command::new(&guardian);
        cmd.arg(GUARDIAN_FLAG)
            .arg(ctl_r_raw.to_string())
            .arg(lease_raw.to_string())
            .arg(grace_ms.to_string())
            .arg(&spec.binary_path);
        cmd.env_clear();
        for (k, v) in build_child_env(spec, libraries_json) {
            cmd.env(k, v);
        }
        cmd.current_dir(&spec.plugin_data_dir);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        // Intentionally do NOT set kill_on_drop(true): closing `ctl_write` tells the
        // guardian to terminate the plugin's process group cleanly before releasing flock.
        // SAFETY: runs between fork and exec; only async-signal-safe `fcntl` is called.
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(ctl_r_raw, libc::F_SETFD, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::fcntl(lease_raw, libc::F_SETFD, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd
            .spawn()
            .map_err(|e| ProcessError::Io(format!("spawn guardian failed: {e}")))?;
        drop(ctl_read);
        drop(lease_dup);
        Ok(Self {
            child,
            ctl_write: Some(ctl_write),
        })
    }

    #[cfg(not(target_os = "macos"))]
    pub(super) fn spawn(
        spec: &ProcessPluginSpec,
        libraries_json: &str,
        _dir_lock: &DirectoryLease,
    ) -> Result<Self, ProcessError> {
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
        let child = cmd
            .spawn()
            .map_err(|e| ProcessError::Io(format!("spawn failed: {e}")))?;
        Ok(Self { child })
    }

    pub(super) fn id(&self) -> Option<u32> {
        self.child.id()
    }

    pub(super) fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    pub(super) fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    pub(super) fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }

    #[cfg(target_os = "macos")]
    pub(super) async fn terminate(&mut self, grace: Duration) -> Option<i32> {
        drop(self.ctl_write.take());
        let wait_budget = grace.saturating_add(Duration::from_millis(500));
        match tokio::time::timeout(wait_budget, self.child.wait()).await {
            Ok(Ok(status)) => status.code(),
            _ => {
                let _ = self.child.kill().await;
                self.child.wait().await.ok().and_then(|s| s.code())
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub(super) async fn terminate(&mut self, grace: Duration) -> Option<i32> {
        #[cfg(unix)]
        if let Some(raw_pid) = self.child.id() {
            // SAFETY: Sending SIGTERM to our own live child process PID.
            unsafe {
                libc::kill(raw_pid as libc::pid_t, libc::SIGTERM);
            }
        }
        match tokio::time::timeout(grace, self.child.wait()).await {
            Ok(Ok(status)) => status.code(),
            _ => {
                let _ = self.child.kill().await;
                self.child.wait().await.ok().and_then(|s| s.code())
            }
        }
    }
}
