use std::path::Path;
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;

use crate::obscura_manager::{DaemonHandle, DaemonLauncher, SpawnOptions};

pub type FakeIpDetector = Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Default)]
pub struct ProcessLauncher {
    fake_ip_detector: Option<FakeIpDetector>,
}

impl ProcessLauncher {
    pub fn with_fake_ip_detector(detector: FakeIpDetector) -> Self {
        Self {
            fake_ip_detector: Some(detector),
        }
    }
}

pub(crate) fn should_allow_private_network(
    env_val: Option<&str>,
    fake_ip_active: impl FnOnce() -> bool,
) -> bool {
    match env_val.map(str::trim) {
        Some(v) if v == "1" || v.eq_ignore_ascii_case("true") => true,
        Some(v) if v == "0" || v.eq_ignore_ascii_case("false") => false,
        _ => fake_ip_active(),
    }
}

pub struct ChildHandle(Mutex<Option<Child>>, u32);

impl DaemonHandle for ChildHandle {
    fn pid(&self) -> u32 {
        self.1
    }

    fn try_alive(&self) -> bool {
        let mut guard = self.0.lock();
        if let Some(child) = guard.as_mut() {
            matches!(child.try_wait(), Ok(None))
        } else {
            false
        }
    }

    fn kill(&self) {
        let mut guard = self.0.lock();
        if let Some(mut child) = guard.take() {
            terminate_group(&mut child, self.1);
        }
    }

    fn owns_port(&self, port: u16) -> Option<bool> {
        listener_owned_by_group(port, self.1)
    }
}

/// Linux: find the LISTEN socket inode for 127.0.0.1/::1 `port` in
/// /proc/net/tcp{,6}, then check whether any process in our process group
/// (pgid == daemon pid) holds that inode.
#[cfg(target_os = "linux")]
fn listener_owned_by_group(port: u16, pgid: u32) -> Option<bool> {
    use std::fs;
    let port_hex = format!("{port:04X}");
    let mut inodes = Vec::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(text) = fs::read_to_string(table) else {
            continue;
        };
        for line in text.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 10 || cols[3] != "0A" {
                continue;
            }
            if cols[1].rsplit(':').next() == Some(port_hex.as_str()) {
                inodes.push(format!("socket:[{}]", cols[9]));
            }
        }
    }
    if inodes.is_empty() {
        return None;
    }
    let procs = fs::read_dir("/proc").ok()?;
    for entry in procs.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // pgrp is the 3rd field after the parenthesised comm.
        let Some(after) = stat.rsplit_once(')').map(|(_, r)| r) else {
            continue;
        };
        let pgrp = after
            .split_whitespace()
            .nth(2)
            .and_then(|v| v.parse::<u32>().ok());
        if pgrp != Some(pgid) {
            continue;
        }
        let Ok(fds) = fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            if let Ok(link) = fs::read_link(fd.path())
                && inodes.iter().any(|i| link.as_os_str() == i.as_str())
            {
                return Some(true);
            }
        }
    }
    Some(false)
}

#[cfg(not(target_os = "linux"))]
fn listener_owned_by_group(_port: u16, _pgid: u32) -> Option<bool> {
    None
}

/// The daemon is spawned as its own process group leader, so signalling the
/// negative pid also reaches `obscura-worker` children. SIGTERM first, then
/// SIGKILL after a short grace period.
fn terminate_group(child: &mut Child, pid: u32) {
    #[cfg(unix)]
    {
        let pgid = -(pid as i32);
        // SAFETY: plain kill(2) on our own process group.
        unsafe { libc::kill(pgid, libc::SIGTERM) };
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                // Leader gone; make sure no worker in the group survives.
                // SAFETY: `pgid` is `-pid` where `pid` came from spawning our child with `process_group(0)`,
                // so `kill(pgid, SIGKILL)` targets only that child's process group.
                unsafe { libc::kill(pgid, libc::SIGKILL) };
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // SAFETY: same own child process group `pgid = -pid` after grace timeout.
        unsafe { libc::kill(pgid, libc::SIGKILL) };
    }
    #[cfg(not(unix))]
    let _ = pid;
    let _ = child.kill();
    let _ = child.wait();
}

impl Drop for ChildHandle {
    /// Dropping a handle (e.g. a lost start race) must never leave an orphan.
    fn drop(&mut self) {
        if let Some(mut child) = self.0.get_mut().take() {
            terminate_group(&mut child, self.1);
        }
    }
}

/// Env opt-in for `obscura serve --allow-private-network` (default off).
pub const ALLOW_PRIVATE_NETWORK_ENV: &str = "CRAWLER_MEDIA_OBSCURA_ALLOW_PRIVATE_NETWORK";

impl DaemonLauncher for ProcessLauncher {
    fn version(&self, binary: &Path) -> Option<String> {
        let out = Command::new(binary).arg("--version").output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn prepare_spawn(&self) -> SpawnOptions {
        // Obscura blocks loopback/RFC1918/198.18.0.0/15 targets by default (SSRF guard).
        // Honor explicit env override; when unset, auto-enable if configured sites
        // resolve through a Clash/Mihomo Fake-IP (198.18.0.0/15) DNS proxy.
        let env_val = std::env::var(ALLOW_PRIVATE_NETWORK_ENV).ok();
        let allow_private = should_allow_private_network(env_val.as_deref(), || {
            let detected = self.fake_ip_detector.as_ref().is_some_and(|f| f());
            if detected {
                tracing::info!(
                    "检测到站点域名经 Fake-IP (198.18.0.0/15) 解析，已为 Obscura 自动附加 --allow-private-network"
                );
            }
            detected
        });
        SpawnOptions {
            allow_private_network: allow_private,
        }
    }

    fn spawn(&self, binary: &Path, port: u16) -> Result<Box<dyn DaemonHandle>, String> {
        let options = self.prepare_spawn();
        self.spawn_with_options(binary, port, &options)
    }

    fn spawn_with_options(
        &self,
        binary: &Path,
        port: u16,
        options: &SpawnOptions,
    ) -> Result<Box<dyn DaemonHandle>, String> {
        let mut command = Command::new(binary);
        command
            .arg("serve")
            .arg("--host")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string());
        if options.allow_private_network {
            command.arg("--allow-private-network");
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Own process group so stop() can signal obscura-worker too.
            // No PR_SET_PDEATHSIG: it is tied to the spawning *thread*, and
            // the spawn runs on short-lived blocking-pool threads. Crash
            // cleanup relies on the pidfile reaper and shutdown() instead.
            command.process_group(0);
        }
        let child = command
            .spawn()
            .map_err(|e| format!("Failed to spawn Obscura daemon: {e}"))?;
        let pid = child.id();
        Ok(Box::new(ChildHandle(Mutex::new(Some(child)), pid)))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod port_owner_tests {
    use super::listener_owned_by_group;

    #[test]
    fn listener_ownership_is_resolved_by_process_group() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // SAFETY: getpgrp(2) has no preconditions.
        let own = unsafe { libc::getpgrp() } as u32;
        assert_eq!(listener_owned_by_group(port, own), Some(true));
        assert_eq!(
            listener_owned_by_group(port, own.wrapping_add(7_777_777)),
            Some(false)
        );
        drop(listener);
    }
}

#[cfg(all(test, unix))]
mod spawn_thread_tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn daemon_survives_the_exit_of_the_thread_that_spawned_it() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("obscura");
        fs::write(&fake, "#!/bin/sh\nexec sleep 30\n").unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        seal_executable(&fake);
        let path = fake.clone();
        let handle =
            std::thread::spawn(move || ProcessLauncher::default().spawn(&path, 1).unwrap())
                .join()
                .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            handle.try_alive(),
            "spawning thread exit must not kill the daemon"
        );
        handle.kill();
        assert!(!handle.try_alive());
    }

    #[test]
    fn allow_private_network_honors_explicit_env_and_auto_detects_fake_ip() {
        assert!(should_allow_private_network(Some("1"), || false));
        assert!(should_allow_private_network(Some("true"), || false));
        assert!(!should_allow_private_network(Some("0"), || true));
        assert!(!should_allow_private_network(Some("false"), || true));
        assert!(should_allow_private_network(None, || true));
        assert!(!should_allow_private_network(None, || false));
    }

    /// Re-create a freshly written test script from a child process before it is
    /// exec'd. A sibling test thread's fork can inherit this process's (CLOEXEC)
    /// write fd for the script inode until that child execs, making our exec fail
    /// with ETXTBSY. Rename-into-place does not help (the fd pins the inode); a
    /// copy made by `cp` gives a new inode this process never opened for writing.
    #[cfg(unix)]
    fn seal_executable(path: &std::path::Path) {
        let mut sealed = path.as_os_str().to_owned();
        sealed.push(".sealed");
        let status = std::process::Command::new("cp")
            .arg("-p")
            .arg(path)
            .arg(&sealed)
            .status()
            .expect("spawn cp to seal test executable");
        assert!(status.success(), "cp failed sealing {}", path.display());
        std::fs::rename(&sealed, path).expect("rename sealed test executable");
    }
}
