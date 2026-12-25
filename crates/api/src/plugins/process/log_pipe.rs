//! Bounded, rotated log capture for child process plugin stdout/stderr.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};

const MAX_LINE_BYTES: usize = 8 * 1024;
const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;
const MAX_ROTATED_FILES: usize = 3;

pub(crate) fn plugin_log_file(log_dir: &Path, plugin_id: &str) -> PathBuf {
    log_dir.join("plugins").join(format!("{plugin_id}.log"))
}

pub(crate) fn spawn_log_pipe<R>(
    reader: R,
    log_dir: PathBuf,
    plugin_id: String,
    stream_name: &'static str,
) -> tokio::task::JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let truncated = truncate_line(&line, MAX_LINE_BYTES);
            let ts = store::unix_now_ms().unwrap_or(0);
            let entry = format!("{ts} [{stream_name}] {truncated}\n");
            let dir = log_dir.clone();
            let pid = plugin_id.clone();
            let _ = tokio::task::spawn_blocking(move || append_rotated(&dir, &pid, &entry)).await;
        }
    })
}

fn truncate_line(line: &str, max_bytes: usize) -> &str {
    if line.len() <= max_bytes {
        return line;
    }
    let mut end = max_bytes;
    while !line.is_char_boundary(end) && end > 0 {
        end -= 1;
    }
    &line[..end]
}

fn append_rotated(log_dir: &Path, plugin_id: &str, entry: &str) -> std::io::Result<()> {
    let dir = log_dir.join("plugins");
    fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }
    let path = dir.join(format!("{plugin_id}.log"));
    let cur_len = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    if cur_len.saturating_add(entry.len() as u64) > MAX_LOG_FILE_BYTES {
        rotate_files(&dir, plugin_id)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    file.write_all(entry.as_bytes())
}

fn rotate_files(dir: &Path, plugin_id: &str) -> std::io::Result<()> {
    let oldest = dir.join(format!("{plugin_id}.log.{MAX_ROTATED_FILES}"));
    if oldest.exists() {
        let _ = fs::remove_file(&oldest);
    }
    for idx in (1..MAX_ROTATED_FILES).rev() {
        let src = dir.join(format!("{plugin_id}.log.{idx}"));
        let dst = dir.join(format!("{plugin_id}.log.{}", idx + 1));
        if src.exists() {
            let _ = fs::rename(src, dst);
        }
    }
    let active = dir.join(format!("{plugin_id}.log"));
    if active.exists() {
        let _ = fs::rename(active, dir.join(format!("{plugin_id}.log.1")));
    }
    Ok(())
}

pub(crate) fn read_recent_logs(
    log_dir: &Path,
    plugin_id: &str,
    tail_lines: usize,
) -> Result<Vec<String>, std::io::Error> {
    let path = plugin_log_file(log_dir, plugin_id);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(&path)?;
    let limit = tail_lines.clamp(1, 2000);
    let lines: Vec<String> = raw.lines().map(str::to_string).collect();
    let start = lines.len().saturating_sub(limit);
    Ok(lines[start..].to_vec())
}
