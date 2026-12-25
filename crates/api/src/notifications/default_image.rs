//! Global default notification image settings, local upload storage,
//! WebP-to-JPEG normalization, and `net-guard` SSRF URL validation.

use std::collections::HashMap;
use std::io::Cursor;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use domain::{DefaultNotificationImageMode, NotificationSettings};
use image::codecs::jpeg::JpegEncoder;
use image::{ImageEncoder, ImageReader, Limits};
use net_guard::{GuardedMethod, GuardedRequest, NetGuardClient, NetGuardLimits, TargetPolicy};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::driver::PosterImage;
use super::hub::NotificationError;
use crate::Store;

pub const SETTINGS_KEY: &str = "notification.default_image";
pub const DEFAULT_IMAGE_MAX_UPLOAD_BYTES: usize = 5 * 1024 * 1024;
pub const REMOTE_IMAGE_MAX_BYTES: usize = 10 * 1024 * 1024;
pub const DEFAULT_IMAGE_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const DEFAULT_IMAGE_CACHE_MAX_ENTRIES: usize = 4;
const MAX_DECODE_DIMENSION: u32 = 4096;
const MAX_DECODE_ALLOC_BYTES: u64 = 64 * 1024 * 1024;
const URL_CONFIG_FIELDS: [&str; 5] = ["url", "api_base_url", "ws_url", "base_url", "cdn_base_url"];
pub const BUILTIN_BANNER_BYTES: &[u8] =
    include_bytes!("../../assets/notification-default-banner.jpg");
const ASSET_DIR_NAME: &str = "notification-assets";
const UPLOAD_BASENAME: &str = "default-image";

/// Short-lived in-memory cache for fetched remote default notification images.
#[derive(Default)]
pub struct DefaultImageCache {
    entries: Mutex<HashMap<String, (Instant, PosterImage)>>,
}

impl DefaultImageCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, url: &str) -> Option<PosterImage> {
        let now = Instant::now();
        let mut guard = self.entries.lock();
        guard.retain(|_, (at, _)| now.saturating_duration_since(*at) < DEFAULT_IMAGE_CACHE_TTL);
        guard.get(url).map(|(_, img)| img.clone())
    }

    pub fn insert(&self, url: String, img: PosterImage) {
        let now = Instant::now();
        let mut guard = self.entries.lock();
        guard.retain(|_, (at, _)| now.saturating_duration_since(*at) < DEFAULT_IMAGE_CACHE_TTL);
        if guard.len() >= DEFAULT_IMAGE_CACHE_MAX_ENTRIES
            && !guard.contains_key(&url)
            && let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest);
        }
        guard.insert(url, (now, img));
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DefaultImageError {
    #[error("uploaded image must not be empty")]
    Empty,
    #[error("uploaded image exceeds maximum size of {max} bytes")]
    TooLarge { max: usize },
    #[error("unsupported image format; only JPEG and PNG are allowed")]
    UnsupportedFormat,
    #[error("invalid default image URL: {0}")]
    InvalidUrl(String),
    #[error("store error: {0}")]
    Store(#[from] store::StoreError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct StoredNotificationSettings {
    default_image_mode: DefaultNotificationImageMode,
    default_image_url: Option<String>,
}

pub trait DefaultImageFetcher: Send + Sync {
    fn fetch(
        &self,
        url: &url::Url,
        self_listen: Option<SocketAddr>,
    ) -> Result<(Vec<u8>, String), String>;
}

pub struct NetGuardDefaultImageFetcher;

impl DefaultImageFetcher for NetGuardDefaultImageFetcher {
    fn fetch(
        &self,
        url: &url::Url,
        self_listen: Option<SocketAddr>,
    ) -> Result<(Vec<u8>, String), String> {
        let limits = NetGuardLimits {
            max_response_bytes: REMOTE_IMAGE_MAX_BYTES as u64,
            resolve_timeout: Duration::from_secs(5),
            connect_timeout: Duration::from_secs(8),
            global_timeout: Duration::from_secs(15),
            ..NetGuardLimits::default()
        };
        let mut policy = TargetPolicy::production().with_limits(limits);
        if let Some(listen) = self_listen {
            policy = policy.with_blocked_self(listen);
        }
        let resp = NetGuardClient::new()
            .execute(
                GuardedRequest {
                    method: GuardedMethod::Get,
                    url: url.to_string(),
                    headers: Vec::new(),
                    body: None,
                    proxy: None,
                    max_response_bytes: Some(REMOTE_IMAGE_MAX_BYTES as u64),
                },
                &policy,
                None,
            )
            .map_err(|err| err.to_string())?;
        if !resp.is_success() {
            return Err(format!(
                "remote default image returned HTTP {}",
                resp.status
            ));
        }
        let content_type = resp
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        Ok((resp.body, content_type))
    }
}

pub fn asset_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(ASSET_DIR_NAME)
}

pub fn find_uploaded_image(data_dir: &Path) -> Option<(PathBuf, &'static str)> {
    let dir = asset_dir(data_dir);
    let jpg = dir.join(format!("{UPLOAD_BASENAME}.jpg"));
    if jpg.is_file() {
        return Some((jpg, "image/jpeg"));
    }
    let png = dir.join(format!("{UPLOAD_BASENAME}.png"));
    if png.is_file() {
        return Some((png, "image/png"));
    }
    None
}

pub fn load_settings(store: &Store) -> NotificationSettings {
    let stored = store
        .get_setting(SETTINGS_KEY)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<StoredNotificationSettings>(&raw).ok())
        .unwrap_or_default();
    let has_uploaded_image = find_uploaded_image(store.data_dir()).is_some();
    NotificationSettings {
        default_image_mode: stored.default_image_mode,
        default_image_url: stored.default_image_url,
        has_uploaded_image,
    }
}

pub fn save_settings(
    store: &Store,
    mode: DefaultNotificationImageMode,
    url: Option<String>,
    self_listen: Option<SocketAddr>,
) -> Result<NotificationSettings, DefaultImageError> {
    let normalized_url = match url.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        Some(raw) if mode == DefaultNotificationImageMode::Url => {
            let validated = validate_default_image_url(&raw, self_listen)
                .map_err(DefaultImageError::InvalidUrl)?;
            Some(validated.to_string())
        }
        Some(raw) => Some(raw),
        None => None,
    };
    if mode == DefaultNotificationImageMode::Url && normalized_url.is_none() {
        return Err(DefaultImageError::InvalidUrl("URL is required".into()));
    }
    let payload = StoredNotificationSettings {
        default_image_mode: mode,
        default_image_url: normalized_url.clone(),
    };
    let json = serde_json::to_string(&payload)
        .map_err(|err| DefaultImageError::InvalidUrl(err.to_string()))?;
    store.put_setting(SETTINGS_KEY, &json)?;
    Ok(NotificationSettings {
        default_image_mode: mode,
        default_image_url: normalized_url,
        has_uploaded_image: find_uploaded_image(store.data_dir()).is_some(),
    })
}

pub fn store_uploaded_image(data_dir: &Path, bytes: &[u8]) -> Result<PathBuf, DefaultImageError> {
    if bytes.is_empty() {
        return Err(DefaultImageError::Empty);
    }
    if bytes.len() > DEFAULT_IMAGE_MAX_UPLOAD_BYTES {
        return Err(DefaultImageError::TooLarge {
            max: DEFAULT_IMAGE_MAX_UPLOAD_BYTES,
        });
    }
    let (ext, other_ext) = match detect_image_content_type(bytes) {
        Some("image/jpeg") => ("jpg", "png"),
        Some("image/png") => ("png", "jpg"),
        _ => return Err(DefaultImageError::UnsupportedFormat),
    };
    let dir = asset_dir(data_dir);
    std::fs::create_dir_all(&dir)?;
    let target = dir.join(format!("{UPLOAD_BASENAME}.{ext}"));
    let tmp = dir.join(format!(
        ".{UPLOAD_BASENAME}.{}.{ext}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::write(&tmp, bytes)?;
    if let Err(err) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    let other = dir.join(format!("{UPLOAD_BASENAME}.{other_ext}"));
    if other.exists() {
        let _ = std::fs::remove_file(other);
    }
    Ok(target)
}

pub fn delete_uploaded_image(data_dir: &Path) -> Result<bool, DefaultImageError> {
    let dir = asset_dir(data_dir);
    let mut removed = false;
    for ext in ["jpg", "png"] {
        let path = dir.join(format!("{UPLOAD_BASENAME}.{ext}"));
        if path.exists() {
            std::fs::remove_file(path)?;
            removed = true;
        }
    }
    Ok(removed)
}

pub fn detect_image_content_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("image/png");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    None
}

pub fn normalize_poster_for_delivery(bytes: Vec<u8>, _content_type: &str) -> Option<PosterImage> {
    if bytes.is_empty() || bytes.len() > REMOTE_IMAGE_MAX_BYTES {
        return None;
    }
    match detect_image_content_type(&bytes) {
        Some("image/jpeg") => Some(PosterImage {
            bytes,
            content_type: "image/jpeg".to_string(),
            filename: "poster.jpg".to_string(),
        }),
        Some("image/png") => Some(PosterImage {
            bytes,
            content_type: "image/png".to_string(),
            filename: "poster.png".to_string(),
        }),
        _ => transcode_to_jpeg(&bytes),
    }
}

fn transcode_to_jpeg(bytes: &[u8]) -> Option<PosterImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_DIMENSION);
    limits.max_image_height = Some(MAX_DECODE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    reader.limits(limits);
    let decoded = reader.decode().ok()?;
    let rgb = decoded.to_rgb8();
    let mut out = Cursor::new(Vec::new());
    let encoder = JpegEncoder::new_with_quality(&mut out, 88);
    encoder
        .write_image(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .ok()?;
    let encoded = out.into_inner();
    if encoded.is_empty() || encoded.len() > REMOTE_IMAGE_MAX_BYTES {
        return None;
    }
    Some(PosterImage {
        bytes: encoded,
        content_type: "image/jpeg".to_string(),
        filename: "poster.jpg".to_string(),
    })
}

pub fn validate_default_image_url(
    raw: &str,
    self_listen: Option<SocketAddr>,
) -> Result<url::Url, String> {
    let mut policy = TargetPolicy::production();
    if let Some(listen) = self_listen {
        policy = policy.with_blocked_self(listen);
    }
    let target = policy.normalize_url(raw).map_err(|err| err.to_string())?;
    policy
        .validate_target(&target)
        .map_err(|err| err.to_string())?;
    if let Some(ip) = target.host_is_ip {
        policy
            .validate_socket_addr(&target, SocketAddr::new(ip, target.port))
            .map_err(|err| err.to_string())?;
    }
    Ok(target.url)
}

pub fn validate_channel_base_url(
    raw: &str,
    self_listen: Option<SocketAddr>,
    allow_private: bool,
) -> Result<url::Url, String> {
    let parsed = url::Url::parse(raw.trim()).map_err(|err| format!("invalid URL: {err}"))?;
    let scheme = parsed.scheme();
    if !matches!(scheme, "http" | "https" | "ws" | "wss") {
        return Err(format!("unsupported URL scheme '{scheme}'"));
    }
    let host_raw = parsed
        .host_str()
        .ok_or_else(|| "URL must include a host".to_string())?;
    let host_clean = host_raw.trim_start_matches('[').trim_end_matches(']');
    if net_guard::is_cloud_metadata_host(host_clean) {
        return Err(format!("cloud metadata host '{host_clean}' is blocked"));
    }
    let port = parsed
        .port_or_known_default()
        .unwrap_or(if matches!(scheme, "https" | "wss") {
            443
        } else {
            80
        });
    if let Ok(ip) = host_clean.parse::<IpAddr>() {
        validate_channel_ip(ip, port, self_listen, allow_private)?;
    } else {
        validate_channel_host(host_clean, port, self_listen, allow_private)?;
    }
    Ok(parsed)
}

pub fn validate_channel_proxy_url(
    raw: &str,
    self_listen: Option<SocketAddr>,
) -> Result<url::Url, String> {
    let parsed = url::Url::parse(raw.trim()).map_err(|err| format!("invalid URL: {err}"))?;
    let scheme = parsed.scheme();
    if !matches!(
        scheme,
        "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
    ) {
        return Err(format!("unsupported proxy URL scheme '{scheme}'"));
    }
    let host_raw = parsed
        .host_str()
        .ok_or_else(|| "proxy URL must include a host".to_string())?;
    let host_clean = host_raw.trim_start_matches('[').trim_end_matches(']');
    if net_guard::is_cloud_metadata_host(host_clean) {
        return Err(format!("cloud metadata host '{host_clean}' is blocked"));
    }
    let port = parsed.port_or_known_default().unwrap_or(match scheme {
        "https" => 443,
        "socks4" | "socks4a" | "socks5" | "socks5h" => 1080,
        _ => 80,
    });
    if let Ok(ip) = host_clean.parse::<IpAddr>() {
        validate_channel_ip(ip, port, self_listen, true)?;
    } else {
        validate_channel_host(host_clean, port, self_listen, true)?;
    }
    Ok(parsed)
}

pub(super) fn validate_config_urls(
    config: &Value,
    self_listen: Option<SocketAddr>,
) -> Result<(), NotificationError> {
    let Some(obj) = config.as_object() else {
        return Ok(());
    };
    for field in URL_CONFIG_FIELDS {
        if let Some(raw) = obj
            .get(field)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            validate_channel_base_url(raw, self_listen, true).map_err(|message| {
                NotificationError::InvalidUrl {
                    field: field.to_string(),
                    message,
                }
            })?;
        }
    }
    if let Some(raw) = obj
        .get("custom_proxy_url")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        validate_channel_proxy_url(raw, self_listen).map_err(|message| {
            NotificationError::InvalidUrl {
                field: "custom_proxy_url".to_string(),
                message,
            }
        })?;
    }
    Ok(())
}

fn is_link_local(ip: IpAddr) -> bool {
    match net_guard::canonicalize_ip(ip) {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_unicast_link_local(),
    }
}

fn validate_channel_ip(
    ip: IpAddr,
    port: u16,
    self_listen: Option<SocketAddr>,
    allow_private: bool,
) -> Result<(), String> {
    if net_guard::is_cloud_metadata_ip(ip) || is_link_local(ip) {
        return Err(format!("link-local/metadata address '{ip}' is blocked"));
    }
    if net_guard::has_unspecified_or_zero_ip(ip) {
        return Err(format!("unspecified address '{ip}' is blocked"));
    }
    if let Some(listen) = self_listen {
        let policy = TargetPolicy::production().with_blocked_self(listen);
        if policy.is_self_blocked(SocketAddr::new(ip, port)) {
            return Err(format!("self-listen address '{ip}:{port}' is blocked"));
        }
    }
    if !allow_private && !net_guard::is_global_unicast(ip) {
        return Err(format!("non-public address '{ip}' is blocked"));
    }
    Ok(())
}

fn validate_channel_host(
    host: &str,
    port: u16,
    self_listen: Option<SocketAddr>,
    allow_private: bool,
) -> Result<(), String> {
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    let is_localhost = lower == "localhost" || lower.ends_with(".localhost");
    if let Some(listen) = self_listen
        && port == listen.port()
    {
        if is_localhost && (listen.ip().is_loopback() || listen.ip().is_unspecified()) {
            return Err(format!("self-listen host '{host}:{port}' is blocked"));
        }
        if lower == listen.ip().to_string() {
            return Err(format!("self-listen host '{host}:{port}' is blocked"));
        }
    }
    if !allow_private {
        if is_localhost || lower.ends_with(".local") || lower.ends_with(".internal") {
            return Err(format!("non-public host '{host}' is blocked"));
        }
        let ip_probe_v4: Option<Ipv4Addr> = lower.parse().ok();
        let ip_probe_v6: Option<Ipv6Addr> = lower.parse().ok();
        if ip_probe_v4.is_some() || ip_probe_v6.is_some() {
            return Ok(());
        }
    }
    Ok(())
}
