//! Managed child-process plugin runtime (`runtime = "process"` over Unix Domain Socket).

pub mod action_consumer;
pub(crate) mod directory_lease;
pub(crate) mod env;
pub mod event_delivery;
pub mod lifecycle;
pub(crate) mod log_pipe;
pub mod preview;
pub(crate) mod supervisor;
pub(crate) mod uds_client;

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub use directory_lease::plugin_lock_path;
pub(crate) use log_pipe::read_recent_logs;
pub use supervisor::{ProcessPreflight, ProcessSupervisor, run_guardian};

#[derive(Debug, thiserror::Error)]
pub enum ProcessError {
    #[error("host instance is read-only; refusing to spawn process plugin")]
    ReadOnlyInstance,
    #[error("process plugin `{0}` requires active administrator trust grant")]
    TrustRequired(String),
    #[error("process binary missing at `{0}`")]
    BinaryMissing(String),
    #[error("process binary sha256 mismatch: expected {expected}, got {actual}")]
    BinaryDigestMismatch { expected: String, actual: String },
    #[error("process plugin `{0}` is not running")]
    NotRunning(String),
    #[error("process plugin `{0}` is not ready")]
    NotReady(String),
    #[error("process plugin I/O error: {0}")]
    Io(String),
    #[error("process plugin protocol error: {0}")]
    Protocol(String),
    #[error("process plugin request body exceeds limit")]
    PayloadTooLarge,
    #[error("process plugin request timed out")]
    Timeout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProcessPluginState {
    Stopped,
    Starting,
    Ready,
    Backoff,
    Degraded,
}

impl ProcessPluginState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Starting => "starting",
            Self::Ready => "ready",
            Self::Backoff => "backoff",
            Self::Degraded => "degraded",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessPluginStatusView {
    pub plugin_id: String,
    pub state: ProcessPluginState,
    pub pid: Option<u32>,
    pub platform: Option<String>,
    pub socket_path: Option<String>,
    pub restart_count: u32,
    pub last_exit_code: Option<i32>,
    pub last_error: Option<String>,
    pub active_jobs: u64,
    pub started_at: Option<i64>,
}

impl ProcessPluginStatusView {
    pub fn stopped(plugin_id: String) -> Self {
        Self {
            plugin_id,
            state: ProcessPluginState::Stopped,
            pid: None,
            platform: current_host_platform().map(str::to_string),
            socket_path: None,
            restart_count: 0,
            last_exit_code: None,
            last_error: None,
            active_jobs: 0,
            started_at: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ProcessPluginSpec {
    pub plugin_id: String,
    pub version: String,
    pub generation: i64,
    pub package_hash: String,
    pub binary_path: PathBuf,
    pub binary_sha256: String,
    pub platform: String,
    pub host_data_dir: PathBuf,
    pub plugin_data_dir: PathBuf,
    pub socket_path: PathBuf,
    pub config_json: String,
    pub libraries_json: String,
    pub writable_dirs_json: String,
    pub startup_timeout: Duration,
    pub graceful_shutdown_timeout: Duration,
    pub health_path: String,
    pub max_restart_attempts: u32,
    pub log_dir: PathBuf,
    pub log_level: String,
}

pub fn current_host_platform() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("linux-amd64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        ("macos", "aarch64") => Some("darwin-arm64"),
        _ => None,
    }
}

/// Deterministic short UDS path under `/tmp/cm-psock/<hash12>.sock`.
pub fn compute_socket_path(data_dir: &Path, plugin_id: &str) -> PathBuf {
    let canonical = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(canonical.to_string_lossy().as_bytes());
    hasher.update(b"\0");
    hasher.update(plugin_id.as_bytes());
    let digest = hasher.finalize();
    let mut hex12 = String::with_capacity(12);
    for byte in &digest[..6] {
        hex12.push_str(&format!("{byte:02x}"));
    }
    PathBuf::from("/tmp/cm-psock").join(format!("{hex12}.sock"))
}

pub fn plugin_data_dir(data_dir: &Path, plugin_id: &str) -> PathBuf {
    data_dir.join("plugins").join("data").join(plugin_id)
}

pub fn plugin_log_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("logs")
}

pub(crate) fn sha256_file_hex(path: &Path) -> Result<String, ProcessError> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)
        .map_err(|e| ProcessError::Io(format!("{}: {e}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| ProcessError::Io(format!("{}: {e}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let mut out = String::with_capacity(64);
    for byte in hasher.finalize() {
        out.push_str(&format!("{byte:02x}"));
    }
    Ok(out)
}
