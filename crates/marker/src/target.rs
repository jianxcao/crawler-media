use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::RwLock;

static CUSTOM_PROBE_UA: RwLock<Option<String>> = RwLock::new(None);

pub fn set_custom_probe_ua(ua: Option<String>) {
    *CUSTOM_PROBE_UA
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = ua;
}

pub fn active_probe_ua() -> String {
    CUSTOM_PROBE_UA
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
        .unwrap_or_else(|| DEFAULT_PROBE_UA.to_string())
}

pub const DEFAULT_PROBE_UA: &str = "crawler-media/0.1.0";
const PROXY_ENV_VARS: [&str; 6] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeTarget {
    Local(PathBuf),
    Remote(String),
}

impl ProbeTarget {
    pub fn from_path(path: &Path) -> Self {
        if is_strm_path(path)
            && let Some(url) = read_strm_url(path)
        {
            return Self::Remote(url);
        }
        Self::Local(path.to_path_buf())
    }

    /// Apply this probe target as an input to ffprobe.
    pub fn apply_input(&self, cmd: &mut Command) {
        match self {
            Self::Local(path) => {
                cmd.arg(path);
            }
            Self::Remote(url) => {
                disable_proxy_environment(cmd);
                let ua = active_probe_ua();
                cmd.args([
                    "-user_agent",
                    &ua,
                    "-http_proxy",
                    "",
                    "-timeout",
                    "30000000",
                    "-analyzeduration",
                    "10000000",
                    "-probesize",
                    "10000000",
                ])
                .arg(crate::redirect::resolve_remote(url));
            }
        }
    }

    /// Apply this probe target as an input to ffprobe when stream facts are already known,
    /// using smaller remote probe buffers and resilient HTTP reconnect options.
    pub fn apply_ffprobe_input_known_stream(&self, cmd: &mut Command) {
        match self {
            Self::Local(path) => {
                cmd.arg(path);
            }
            Self::Remote(url) => {
                let resolved = crate::redirect::resolve_remote(url);
                apply_ffprobe_remote_known_stream(cmd, &resolved);
            }
        }
    }

    /// Controlled variant of `apply_ffprobe_input_known_stream` that resolves remote redirects
    /// under a shared capture deadline and cancellation signal, passing the resolved URL directly
    /// to `ffprobe` without triggering a second synchronous redirect lookup.
    pub(crate) fn apply_ffprobe_input_known_stream_controlled(
        &self,
        cmd: &mut Command,
        deadline_at: std::time::Instant,
        control: &crate::WorkControl,
    ) -> Result<(), crate::redirect::ResolveError> {
        match self {
            Self::Local(path) => {
                cmd.arg(path);
                Ok(())
            }
            Self::Remote(url) => {
                let resolved =
                    crate::redirect::resolve_remote_controlled(url, deadline_at, control)?;
                apply_ffprobe_remote_known_stream(cmd, &resolved);
                Ok(())
            }
        }
    }

    /// Apply this target as an ffmpeg input with fast input seeking.
    pub fn apply_ffmpeg_input_with_seek(&self, cmd: &mut Command, start_secs: u32) {
        self.apply_ffmpeg_input_with_seek_ms(cmd, (start_secs as i64) * 1000);
    }

    /// Apply this target as an ffmpeg input with decimal seek in milliseconds.
    pub fn apply_ffmpeg_input_with_seek_ms(&self, cmd: &mut Command, start_ms: i64) {
        self.apply_ffmpeg_input_seek_inner(cmd, start_ms, false, None);
    }

    /// Apply this target as an ffmpeg input when stream index/codec/start_time are already
    /// known from prior metadata probing, reducing remote HTTP pre-read overhead on seeks.
    pub fn apply_ffmpeg_input_known_stream_seek_ms(&self, cmd: &mut Command, start_ms: i64) {
        self.apply_ffmpeg_input_seek_inner(cmd, start_ms, true, None);
    }

    pub(crate) fn apply_ffmpeg_input_known_stream_seek_ms_controlled(
        &self,
        cmd: &mut Command,
        start_ms: i64,
        deadline_at: std::time::Instant,
        control: &crate::WorkControl,
    ) -> Result<(), crate::redirect::ResolveError> {
        let resolved = match self {
            Self::Local(_) => None,
            Self::Remote(url) => Some(crate::redirect::resolve_remote_controlled(
                url,
                deadline_at,
                control,
            )?),
        };
        self.apply_ffmpeg_input_seek_inner(cmd, start_ms, true, resolved);
        Ok(())
    }

    fn apply_ffmpeg_input_seek_inner(
        &self,
        cmd: &mut Command,
        start_ms: i64,
        known_stream: bool,
        resolved: Option<String>,
    ) {
        let seek_str = if start_ms > 0 {
            if start_ms % 1000 == 0 {
                format!("{}", start_ms / 1000)
            } else {
                format!("{:.3}", start_ms as f64 / 1000.0)
            }
        } else {
            String::new()
        };

        match self {
            Self::Local(path) => {
                if start_ms > 0 {
                    cmd.args(["-ss", &seek_str]);
                }
                cmd.arg("-i").arg(path);
            }
            Self::Remote(url) => {
                disable_proxy_environment(cmd);
                let ua = active_probe_ua();
                let (analyze_us, probe_bytes) = if known_stream && start_ms > 0 {
                    ("2000000", "2000000")
                } else {
                    ("10000000", "10000000")
                };
                cmd.args([
                    "-user_agent",
                    &ua,
                    "-http_proxy",
                    "",
                    "-timeout",
                    "30000000",
                    "-reconnect",
                    "1",
                    "-reconnect_streamed",
                    "1",
                    "-reconnect_on_network_error",
                    "1",
                    "-reconnect_at_eof",
                    "1",
                    "-reconnect_on_http_error",
                    "403,429,5xx",
                    "-reconnect_delay_max",
                    "5",
                    "-analyzeduration",
                    analyze_us,
                    "-probesize",
                    probe_bytes,
                ]);
                if start_ms > 0 {
                    cmd.args(["-ss", &seek_str]);
                }
                cmd.arg("-i")
                    .arg(resolved.unwrap_or_else(|| crate::redirect::resolve_remote(url)));
            }
        }
    }

    /// Apply this target as an ffmpeg input. Input options must precede `-i`.
    pub fn apply_ffmpeg_input(&self, cmd: &mut Command) {
        self.apply_ffmpeg_input_with_seek(cmd, 0);
    }

    /// Drop any cached redirect for a remote target after an upstream read failure.
    pub fn invalidate_redirect(&self) {
        if let Self::Remote(url) = self {
            crate::redirect::invalidate_remote(url);
        }
    }
}

pub(crate) fn is_strm_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("strm"))
}

fn disable_proxy_environment(command: &mut Command) {
    for variable in PROXY_ENV_VARS {
        command.env_remove(variable);
    }
}

fn apply_ffprobe_remote_known_stream(cmd: &mut Command, resolved_url: &str) {
    disable_proxy_environment(cmd);
    let ua = active_probe_ua();
    cmd.args([
        "-user_agent",
        &ua,
        "-http_proxy",
        "",
        "-timeout",
        "30000000",
        "-reconnect",
        "1",
        "-reconnect_streamed",
        "1",
        "-reconnect_on_network_error",
        "1",
        "-reconnect_at_eof",
        "1",
        "-reconnect_on_http_error",
        "403,429,5xx",
        "-reconnect_delay_max",
        "5",
        "-analyzeduration",
        "2000000",
        "-probesize",
        "2000000",
    ])
    .arg(resolved_url);
}

pub const MAX_STRM_PARSE_BYTES: usize = 65_536;

pub fn read_strm_url(path: &Path) -> Option<String> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut handle = file.take((MAX_STRM_PARSE_BYTES + 1) as u64);
    let mut buf = Vec::new();
    handle.read_to_end(&mut buf).ok()?;
    parse_strm_url(&buf)
}

/// Select the first HTTP(S) URL just as playback and probe do.
pub fn parse_strm_url(buf: &[u8]) -> Option<String> {
    if buf.len() > MAX_STRM_PARSE_BYTES {
        return None;
    }
    let content = std::str::from_utf8(buf).ok()?;
    content
        .lines()
        .map(|line| line.trim().trim_start_matches('\u{feff}').trim())
        .find_map(|line| {
            if line.is_empty() {
                return None;
            }
            if let Some(prefix) = line.get(..7)
                && prefix.eq_ignore_ascii_case("http://")
            {
                return Some(format!("http://{}", &line[7..]));
            }
            if let Some(prefix) = line.get(..8)
                && prefix.eq_ignore_ascii_case("https://")
            {
                return Some(format!("https://{}", &line[8..]));
            }
            None
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_strm_url_handles_utf8_bom_and_uppercase_scheme() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let strm = dir.path().join("ep1.strm");
        std::fs::write(&strm, "\u{feff}HTTPS://nas.example/video.mkv\n").unwrap();
        assert_eq!(
            read_strm_url(&strm).as_deref(),
            Some("https://nas.example/video.mkv")
        );
    }
}
