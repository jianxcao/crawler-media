use std::path::PathBuf;

use domain::Torrent;
use serde::Deserialize;

use crate::{Downloader, DownloaderError, PathMap, agent_for_url};

mod auth;
mod boost_ops;
mod collection;
mod downloader;
mod selection;
mod storage;
mod submission_disk;

#[derive(Clone, PartialEq, Eq)]
pub struct QbitConfig {
    pub url: String,
    pub username: String,
    pub password: String,
    /// Native qBittorrent v5.2+ WebUI API key (`Authorization: Bearer <key>`).
    /// When non-empty, skips `/api/v2/auth/login` cookie authentication.
    pub api_key: Option<String>,
    pub category: Option<String>,
    /// Save-path prefix mappings (container path -> host path).
    pub path_maps: Vec<PathMap>,
}

/// 手写 `Debug`：`password` 与 `api_key` 是下载器凭证，绝不能进日志。
///
/// 之前这里是 `#[derive(Debug)]`，任何一句 `debug!(?config)` 都会把 qBittorrent
/// 口令打进日志与前端"系统日志"。其余字段保留原样，便于诊断。
impl std::fmt::Debug for QbitConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QbitConfig")
            .field("url", &self.url)
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("category", &self.category)
            .field("path_maps", &self.path_maps)
            .finish()
    }
}

#[cfg(test)]
mod debug_tests {
    use super::QbitConfig;

    #[test]
    fn debug_never_prints_the_password() {
        let config = QbitConfig {
            url: "http://127.0.0.1:8080".into(),
            username: "admin".into(),
            password: "qbit-password-secret".into(),
            api_key: Some("qbt_api_key_secret".into()),
            category: Some("movies".into()),
            path_maps: Vec::new(),
        };
        let rendered = format!("{config:?}");
        assert!(
            !rendered.contains("qbit-password-secret"),
            "Debug 不得输出 password: {rendered}"
        );
        assert!(
            !rendered.contains("qbt_api_key_secret"),
            "Debug 不得输出 api_key: {rendered}"
        );
        assert!(rendered.contains("<redacted>"), "{rendered}");
        assert!(rendered.contains("127.0.0.1:8080"), "{rendered}");
        assert!(rendered.contains("admin"), "{rendered}");
    }
}

pub struct QbitDownloader {
    config: QbitConfig,
    /// Session cookie; refreshed by [`Self::relogin`] when the SID expires (D-H1).
    cookie: parking_lot::Mutex<String>,
    /// Coordinates concurrent re-logins without holding a lock across HTTP I/O.
    login_gate: auth::LoginGate,
}

fn read_body(response: ureq::http::Response<ureq::Body>) -> Result<String, DownloaderError> {
    response
        .into_body()
        .read_to_string()
        .map_err(|err| DownloaderError::Message(err.to_string()))
}

fn http_err(err: ureq::Error) -> DownloaderError {
    DownloaderError::Message(err.to_string())
}

fn join(base: &str, path: &str) -> String {
    format!("{}{path}", base.trim_end_matches('/'))
}

fn form_enc(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[derive(Deserialize)]
struct TorrentInfo {
    hash: String,
    progress: f64,
    save_path: String,
    #[serde(default)]
    download_path: String,
    #[serde(default)]
    content_path: String,
    #[serde(default)]
    tags: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    uploaded: u64,
    /// Lifecycle string (`downloading`, `stalledDL`, `pausedDL`, `error`, …).
    #[serde(default)]
    state: String,
    #[serde(default)]
    downloaded: u64,
    #[serde(default)]
    dlspeed: u64,
    #[serde(default)]
    upspeed: u64,
    #[serde(default)]
    ratio: f64,
    #[serde(default)]
    seeding_time: u64,
    #[serde(default)]
    added_on: i64,
    #[serde(default)]
    completion_on: i64,
    #[serde(default)]
    last_activity: i64,
}

#[derive(Debug, PartialEq, Eq)]
enum ExistingHealth {
    Usable,
    Paused,
    Broken,
}

/// G-M2: classify an existing task's qBittorrent state (v4 `paused*`, v5 `stopped*`).
fn existing_task_health(state: &str, progress: f64) -> ExistingHealth {
    match state {
        "error" | "missingFiles" => ExistingHealth::Broken,
        "pausedDL" | "stoppedDL" if progress < 1.0 => ExistingHealth::Paused,
        _ => ExistingHealth::Usable,
    }
}

#[cfg(test)]
mod existing_health_tests {
    use super::{ExistingHealth, existing_task_health};

    #[test]
    fn maps_qbit_states() {
        assert_eq!(existing_task_health("error", 0.2), ExistingHealth::Broken);
        assert_eq!(
            existing_task_health("missingFiles", 1.0),
            ExistingHealth::Broken
        );
        assert_eq!(
            existing_task_health("pausedDL", 0.5),
            ExistingHealth::Paused
        );
        assert_eq!(
            existing_task_health("stoppedDL", 0.5),
            ExistingHealth::Paused
        );
        assert_eq!(
            existing_task_health("pausedUP", 1.0),
            ExistingHealth::Usable
        );
        assert_eq!(
            existing_task_health("downloading", 0.1),
            ExistingHealth::Usable
        );
    }
}

#[derive(Deserialize)]
struct TorrentFile {
    #[serde(default)]
    index: Option<usize>,
    name: String,
    progress: f64,
    #[serde(default)]
    size: u64,
    /// 0 = do not download (F-1 selective files).
    #[serde(default = "default_priority")]
    priority: i64,
    #[serde(default)]
    piece_range: Option<[i64; 2]>,
}

fn default_priority() -> i64 {
    1
}

/// Pick our marker out of a client's comma-separated tag list.
///
/// Only the constant [`crate::TASK_TAG`] is our marker. Per-torrent identity is
/// carried by `crawler-media-owned-*` tags (reported separately); every other
/// tag — including `crawler-media-<hash>` spellings a client may still hold —
/// yields "" so a foreign or stale-tagged torrent is never claimed as ours.
fn our_tag(tags: &str) -> String {
    if tags
        .split(',')
        .map(str::trim)
        .any(|item| item == crate::TASK_TAG)
    {
        return crate::TASK_TAG.to_string();
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::our_tag;

    #[test]
    fn our_tag_recognizes_the_constant_tag() {
        assert_eq!(our_tag("crawler-media"), "crawler-media");
    }

    #[test]
    fn our_tag_ignores_per_torrent_spellings() {
        // A `crawler-media-<hash>` tag from an older build is not our marker, and
        // neither is the generic prefix on its own.
        assert_eq!(our_tag("other,crawler-media-0000000000000001"), "");
        assert_eq!(our_tag("crawler-media-"), "");
        assert_eq!(
            our_tag("crawler-media,crawler-media-owned-abcd"),
            "crawler-media"
        );
    }

    #[test]
    fn our_tag_ignores_foreign_and_empty_lists() {
        assert_eq!(our_tag(""), "");
        assert_eq!(our_tag("other,boost"), "");
        assert_eq!(our_tag("  other  ,  boost  "), "");
    }
}
