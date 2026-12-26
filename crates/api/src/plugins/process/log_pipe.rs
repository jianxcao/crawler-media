//! Bounded, rotated log capture for child process plugin stdout/stderr.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::Mutex;

const MAX_LINE_BYTES: usize = 16 * 1024;
const MAX_LOG_FILE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_ROTATED_FILES: usize = 3;
const READ_CHUNK_BYTES: usize = 4096;
const TRUNCATION_SUFFIX: &str = "...[truncated]";

pub(crate) fn plugin_log_file(log_dir: &Path, plugin_id: &str) -> PathBuf {
    log_dir.join("plugins").join(format!("{plugin_id}.log"))
}

pub(crate) fn spawn_log_pipe<R>(
    mut reader: R,
    log_dir: PathBuf,
    plugin_id: String,
    stream_name: &'static str,
    write_lock: Arc<Mutex<()>>,
) -> tokio::task::JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut chunk = [0u8; READ_CHUNK_BYTES];
        let mut line_buf: Vec<u8> = Vec::with_capacity(1024);
        let mut overflow = false;

        loop {
            match reader.read(&mut chunk).await {
                Ok(0) => {
                    if !line_buf.is_empty() || overflow {
                        flush_line(
                            &log_dir,
                            &plugin_id,
                            stream_name,
                            &mut line_buf,
                            overflow,
                            &write_lock,
                        )
                        .await;
                    }
                    break;
                }
                Ok(n) => {
                    for &byte in &chunk[..n] {
                        if byte == b'\n' {
                            flush_line(
                                &log_dir,
                                &plugin_id,
                                stream_name,
                                &mut line_buf,
                                overflow,
                                &write_lock,
                            )
                            .await;
                            overflow = false;
                        } else if !overflow {
                            if line_buf.len() < MAX_LINE_BYTES {
                                line_buf.push(byte);
                            } else {
                                overflow = true;
                            }
                        }
                    }
                }
                Err(err) => {
                    tracing::debug!(plugin_id = %plugin_id, stream = stream_name, error = %err, "log pipe closed");
                    if !line_buf.is_empty() || overflow {
                        flush_line(
                            &log_dir,
                            &plugin_id,
                            stream_name,
                            &mut line_buf,
                            overflow,
                            &write_lock,
                        )
                        .await;
                    }
                    break;
                }
            }
        }
    })
}

async fn flush_line(
    log_dir: &Path,
    plugin_id: &str,
    stream_name: &'static str,
    line_buf: &mut Vec<u8>,
    overflow: bool,
    write_lock: &Arc<Mutex<()>>,
) {
    if line_buf.last() == Some(&b'\r') {
        line_buf.pop();
    }
    let body = String::from_utf8_lossy(line_buf);
    if body.is_empty() && !overflow {
        line_buf.clear();
        return;
    }
    let suffix = if overflow { TRUNCATION_SUFFIX } else { "" };
    let entry = if stream_name == "stdout" {
        format!("{body}{suffix}\n")
    } else {
        format!("[{stream_name}] {body}{suffix}\n")
    };
    line_buf.clear();

    let dir = log_dir.to_path_buf();
    let pid = plugin_id.to_string();
    let _guard = write_lock.lock().await;
    let _ = tokio::task::spawn_blocking(move || append_rotated(&dir, &pid, &entry)).await;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn oversized_line_without_newline_truncates_and_concurrent_streams_rotate_safely() {
        let dir = tempfile::tempdir_in("/tmp").expect("tempdir");
        let log_dir = dir.path().to_path_buf();
        let pid = "cm.logtest".to_string();
        let lock = Arc::new(Mutex::new(()));

        let (mut tx_out, rx_out) = tokio::io::duplex(128 * 1024);
        let (mut tx_err, rx_err) = tokio::io::duplex(128 * 1024);
        let t1 = spawn_log_pipe(rx_out, log_dir.clone(), pid.clone(), "stdout", lock.clone());
        let t2 = spawn_log_pipe(rx_err, log_dir.clone(), pid.clone(), "stderr", lock);

        let huge = vec![b'A'; 64 * 1024];
        tokio::io::AsyncWriteExt::write_all(&mut tx_out, &huge)
            .await
            .expect("write huge");
        tokio::io::AsyncWriteExt::write_all(&mut tx_out, b"\nafter\n")
            .await
            .expect("write tail");
        tokio::io::AsyncWriteExt::write_all(&mut tx_err, b"errline\n")
            .await
            .expect("write err");
        drop(tx_out);
        drop(tx_err);
        t1.await.expect("t1");
        t2.await.expect("t2");

        let lines = read_recent_logs(&log_dir, &pid, 20).expect("read logs");
        assert!(lines.len() >= 3, "expected 3 lines, got {lines:?}");
        let big_line = lines
            .iter()
            .find(|l| l.contains("AAAA"))
            .expect("truncated huge line");
        assert!(
            big_line.contains("[truncated]"),
            "oversized line must be marked [truncated], len={}",
            big_line.len()
        );
        assert!(
            big_line.len() <= MAX_LINE_BYTES + 128,
            "oversized line exceeded bound: {}",
            big_line.len()
        );
        assert!(
            lines.iter().any(|l| l == "after"),
            "stdout line should not have timestamp or [stdout] prefix, got {lines:?}"
        );
        assert!(
            lines.iter().all(|l| !l.contains("[stdout]")),
            "no line should contain [stdout] prefix, got {lines:?}"
        );
        assert!(
            lines.iter().any(|l| l == "[stderr] errline"),
            "stderr line should keep [stderr] prefix without timestamp, got {lines:?}"
        );
    }

    #[tokio::test]
    async fn empty_stdout_lines_are_skipped() {
        let dir = tempfile::tempdir_in("/tmp").expect("tempdir");
        let log_dir = dir.path().to_path_buf();
        let pid = "cm.logempty".to_string();
        let lock = Arc::new(Mutex::new(()));

        let (mut tx_out, rx_out) = tokio::io::duplex(4096);
        let t1 = spawn_log_pipe(rx_out, log_dir.clone(), pid.clone(), "stdout", lock);
        tokio::io::AsyncWriteExt::write_all(&mut tx_out, b"\n\r\nhello\n\n")
            .await
            .expect("write");
        drop(tx_out);
        t1.await.expect("t1");

        let lines = read_recent_logs(&log_dir, &pid, 20).expect("read logs");
        assert_eq!(lines, vec!["hello".to_string()]);
    }
}
