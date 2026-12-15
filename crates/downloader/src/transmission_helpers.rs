use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use crate::{DownloaderError, PathMap, TaskFileEntry, apply_maps};

#[derive(Deserialize)]
pub(super) struct RpcResponse {
    pub(super) result: String,
    #[serde(default)]
    pub(super) arguments: Value,
}

pub(super) fn base64_basic(user: &str, pass: &str) -> String {
    encode(format!("{user}:{pass}").as_bytes())
}

pub(super) fn encode(input: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let a = chunk[0];
        let b = chunk.get(1).copied().unwrap_or(0);
        let c = chunk.get(2).copied().unwrap_or(0);
        out.push(T[(a >> 2) as usize] as char);
        out.push(T[(((a & 3) << 4) | (b >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(T[(((b & 15) << 2) | (c >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(T[(c & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub(super) fn is_transmission_post_send_err(err: &ureq::Error) -> bool {
    match err {
        ureq::Error::Io(io_err) => matches!(
            io_err.kind(),
            std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::TimedOut
        ),
        ureq::Error::Timeout(_) => true,
        ureq::Error::StatusCode(code) => matches!(code, 502 | 504),
        _ => false,
    }
}

pub(super) fn extract_item_files(item: &Value, path_maps: &[PathMap], files: &mut Vec<PathBuf>) {
    let dir = item
        .get("downloadDir")
        .and_then(Value::as_str)
        .unwrap_or("");
    if let Some(listed) = item.get("files").and_then(Value::as_array) {
        let file_stats = item.get("fileStats").and_then(Value::as_array);
        for (i, file) in listed.iter().enumerate() {
            let bytes_completed = file
                .get("bytesCompleted")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let length = file.get("length").and_then(Value::as_u64).unwrap_or(0);
            let wanted = file_stats
                .and_then(|stats| stats.get(i))
                .and_then(|stat| stat.get("wanted"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if !wanted || (length > 0 && bytes_completed < length) {
                continue;
            }
            let name = file.get("name").and_then(Value::as_str).unwrap_or("");
            if !name.is_empty() {
                files.push(apply_maps(&Path::new(dir).join(name), path_maps));
            }
        }
    }
}

/// Extract host-mapped file paths that have verifiable write evidence on disk
/// from a Transmission `torrent-get` row (`files` + `fileStats`).
///
/// - Skips files deterministically unselected (`wanted == false`) with zero bytes written.
/// - Preserves wanted files with written bytes (including partial downloads) or zero-length wanted files.
/// - Fails closed (requiring manual verification) on missing `files`/`fileStats`, mismatched
///   array lengths, missing required fields, unselected files with written bytes, or positive-length
///   wanted files with zero written bytes.
pub(super) fn evidenced_task_files(
    item: &Value,
    maps: &[PathMap],
) -> Result<Vec<TaskFileEntry>, DownloaderError> {
    let save_path = item
        .get("downloadDir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(listed) = item.get("files").and_then(Value::as_array) else {
        return Err(DownloaderError::Message(
            "Transmission torrent-get missing `files`; requires manual verification".into(),
        ));
    };
    let Some(stats) = item.get("fileStats").and_then(Value::as_array) else {
        return Err(DownloaderError::Message(
            "Transmission torrent-get missing `fileStats`; requires manual verification".into(),
        ));
    };
    if listed.len() != stats.len() {
        return Err(DownloaderError::Message(format!(
            "Transmission `files` ({}) and `fileStats` ({}) length mismatch; requires manual verification",
            listed.len(),
            stats.len()
        )));
    }
    let total_size = item.get("totalSize").and_then(Value::as_u64).unwrap_or(0);
    if listed.is_empty() {
        if total_size > 0 {
            return Err(DownloaderError::Message(
                "Transmission task file list is empty; requires manual verification".into(),
            ));
        }
        return Ok(Vec::new());
    }

    let mut out = Vec::with_capacity(listed.len());
    let mut file_sum: u64 = 0;
    for (idx, (file, stat)) in listed.iter().zip(stats.iter()).enumerate() {
        let Some(name) = file
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Err(DownloaderError::Message(format!(
                "Transmission file[{idx}] missing `name`; requires manual verification"
            )));
        };
        let Some(length) = file.get("length").and_then(Value::as_u64) else {
            return Err(DownloaderError::Message(format!(
                "Transmission file `{name}` missing `length`; requires manual verification"
            )));
        };
        file_sum = file_sum.saturating_add(length);
        let Some(wanted) = stat.get("wanted").and_then(Value::as_bool) else {
            return Err(DownloaderError::Message(format!(
                "Transmission fileStats `{name}` missing `wanted`; requires manual verification"
            )));
        };
        let f_bytes = file.get("bytesCompleted").and_then(Value::as_u64);
        let s_bytes = stat.get("bytesCompleted").and_then(Value::as_u64);
        if let (Some(fb), Some(sb)) = (f_bytes, s_bytes)
            && fb != sb
        {
            return Err(DownloaderError::Message(format!(
                "Transmission file `{name}` bytesCompleted disagrees between `files` ({fb}) and `fileStats` ({sb}); requires manual verification"
            )));
        }
        let Some(bytes_completed) = f_bytes.or(s_bytes) else {
            return Err(DownloaderError::Message(format!(
                "Transmission file `{name}` missing `bytesCompleted`; requires manual verification"
            )));
        };
        if bytes_completed > length {
            return Err(DownloaderError::Message(format!(
                "Transmission file `{name}` bytesCompleted ({bytes_completed}) exceeds length ({length}); requires manual verification"
            )));
        }
        if !wanted {
            if bytes_completed > 0 {
                return Err(DownloaderError::Message(format!(
                    "Transmission deselected file `{name}` has written bytes ({bytes_completed}); requires manual verification"
                )));
            }
            continue;
        }
        if length > 0 && bytes_completed == 0 {
            return Err(DownloaderError::Message(format!(
                "Transmission selected file `{name}` has zero written bytes; requires manual verification"
            )));
        }
        out.push(TaskFileEntry {
            path: apply_maps(&Path::new(save_path).join(name), maps),
            length,
            complete: bytes_completed == length,
        });
    }

    if out.is_empty() && (total_size > 0 || file_sum > 0) {
        return Err(DownloaderError::Message(
            "Transmission task has no evidenced files; requires manual verification".into(),
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn evidenced_task_files_handles_partial_and_rejects_unverifiable_cases() {
        let maps = vec![PathMap::new("/tr/dl", PathBuf::from("/host/tr"))];

        // Partial wanted file + unwanted unwritten file -> keeps partial, skips unwanted.
        let ok_item = json!({
            "downloadDir": "/tr/dl",
            "totalSize": 8192,
            "files": [
                { "name": "pack/A.mkv", "length": 4096, "bytesCompleted": 512 },
                { "name": "pack/B.mkv", "length": 4096, "bytesCompleted": 0 }
            ],
            "fileStats": [
                { "wanted": true, "bytesCompleted": 512 },
                { "wanted": false, "bytesCompleted": 0 }
            ]
        });
        assert_eq!(
            evidenced_task_files(&ok_item, &maps).unwrap(),
            vec![TaskFileEntry {
                path: PathBuf::from("/host/tr/pack/A.mkv"),
                length: 4096,
                complete: false,
            }]
        );

        // Missing fileStats -> Err.
        let missing_stats = json!({
            "downloadDir": "/tr/dl",
            "totalSize": 4096,
            "files": [{ "name": "A.mkv", "length": 4096, "bytesCompleted": 4096 }]
        });
        assert!(evidenced_task_files(&missing_stats, &maps).is_err());

        // Mismatched lengths -> Err.
        let mismatch = json!({
            "downloadDir": "/tr/dl",
            "totalSize": 4096,
            "files": [{ "name": "A.mkv", "length": 4096, "bytesCompleted": 4096 }],
            "fileStats": []
        });
        assert!(evidenced_task_files(&mismatch, &maps).is_err());

        // Unwanted with written bytes -> Err.
        let unwanted_written = json!({
            "downloadDir": "/tr/dl",
            "totalSize": 4096,
            "files": [{ "name": "B.mkv", "length": 4096, "bytesCompleted": 128 }],
            "fileStats": [{ "wanted": false, "bytesCompleted": 128 }]
        });
        assert!(evidenced_task_files(&unwanted_written, &maps).is_err());

        // Positive-length wanted with zero written bytes -> Err.
        let wanted_unwritten = json!({
            "downloadDir": "/tr/dl",
            "totalSize": 4096,
            "files": [{ "name": "A.mkv", "length": 4096, "bytesCompleted": 0 }],
            "fileStats": [{ "wanted": true, "bytesCompleted": 0 }]
        });
        assert!(evidenced_task_files(&wanted_unwritten, &maps).is_err());
    }
}
