use std::collections::{HashMap, HashSet};

use domain::SiteId;
use net_guard::Origin;
use plugin_api::GuestRole;
use plugin_host::{
    ENDPOINT_WORLD, HOOK_WORLD, INDEXER_WORLD, Invocation, MAINTENANCE_WORLD, TASK_WORLD,
};
use plugin_package::PluginManifest;
use store::plugins::{PluginGrant, PluginVersionMetadata};

const CAPTURED_COOKIE_TTL: std::time::Duration = std::time::Duration::from_secs(600);
const CAPTURED_COOKIE_MAX_ENTRIES: usize = 1024;

#[derive(Clone)]
pub(crate) struct CapturedCookieRecord {
    pub site_id: SiteId,
    pub credential_epoch: String,
    pub origin: Origin,
    pub set_cookies: Vec<String>,
    pub merged_cookie: Option<String>,
}

impl std::fmt::Debug for CapturedCookieRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CapturedCookieRecord")
            .field("site_id", &self.site_id)
            .field("credential_epoch", &self.credential_epoch)
            .field("origin", &self.origin)
            .field("set_cookies_count", &self.set_cookies.len())
            .field("has_merged_cookie", &self.merged_cookie.is_some())
            .finish()
    }
}

pub(super) const MAX_LOG_MESSAGE_BYTES: usize = 4096;
pub(super) const MAX_LOG_FIELDS: usize = 16;
pub(super) const MAX_LOG_FIELD_BYTES: usize = 256;
pub(super) const MAX_LOG_WRITES_PER_INVOCATION: usize = 64;

pub(super) fn sanitize_log_text(input: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(input.len().min(max_bytes));
    for ch in input.chars() {
        match ch {
            '\r' => {
                if out.len() + 2 > max_bytes {
                    break;
                }
                out.push_str("\\r");
            }
            '\n' => {
                if out.len() + 2 > max_bytes {
                    break;
                }
                out.push_str("\\n");
            }
            '\t' => {
                if out.len() + 2 > max_bytes {
                    break;
                }
                out.push_str("\\t");
            }
            c if c.is_ascii_control() => {
                if out.len() + 4 > max_bytes {
                    break;
                }
                let b = c as u8;
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.push('\\');
                out.push('x');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
            }
            c => {
                if out.len() + c.len_utf8() > max_bytes {
                    break;
                }
                out.push(c);
            }
        }
    }
    out
}

pub(super) fn emit_plugin_log(
    plugin_id: &str,
    level: plugin_api::LogLevel,
    log_writes: &std::sync::atomic::AtomicUsize,
    message: &str,
    fields: &[(String, String)],
) -> Result<(), plugin_api::ApiError> {
    if log_writes.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        >= MAX_LOG_WRITES_PER_INVOCATION
    {
        return Err(super::api_err(
            plugin_api::ErrorCode::QuotaExceeded,
            "log write budget exceeded for invocation",
        ));
    }
    let (message, fields) = sanitize_log_entry(message, fields);
    match level {
        plugin_api::LogLevel::Debug => tracing::debug!(%plugin_id, ?fields, "{message}"),
        plugin_api::LogLevel::Info => tracing::info!(%plugin_id, ?fields, "{message}"),
        plugin_api::LogLevel::Warn => tracing::warn!(%plugin_id, ?fields, "{message}"),
        plugin_api::LogLevel::Error => tracing::error!(%plugin_id, ?fields, "{message}"),
    }
    Ok(())
}

pub(super) fn sanitize_log_entry(
    message: &str,
    fields: &[(String, String)],
) -> (String, Vec<(String, String)>) {
    let msg = sanitize_log_text(message, MAX_LOG_MESSAGE_BYTES);
    let sanitized_fields = fields
        .iter()
        .take(MAX_LOG_FIELDS)
        .map(|(k, v)| {
            (
                sanitize_log_text(k, MAX_LOG_FIELD_BYTES),
                sanitize_log_text(v, MAX_LOG_FIELD_BYTES),
            )
        })
        .collect();
    (msg, sanitized_fields)
}

struct StoredCapturedCookie {
    record: CapturedCookieRecord,
    created_at: std::time::Instant,
    seq: u64,
}

#[derive(Default)]
pub(super) struct CapturedCookieBook {
    next_seq: u64,
    entries: HashMap<String, StoredCapturedCookie>,
}

impl CapturedCookieBook {
    pub(super) fn record(&mut self, record: CapturedCookieRecord) -> String {
        let token = format!("http-cookie-{}", uuid::Uuid::new_v4().simple());
        let now = std::time::Instant::now();
        self.entries
            .retain(|_, v| now.saturating_duration_since(v.created_at) <= CAPTURED_COOKIE_TTL);
        while self.entries.len() >= CAPTURED_COOKIE_MAX_ENTRIES {
            let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, v)| (v.created_at, v.seq))
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.entries.remove(&oldest_key);
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.entries.insert(
            token.clone(),
            StoredCapturedCookie {
                record,
                created_at: now,
                seq,
            },
        );
        token
    }

    pub(super) fn take(&mut self, token: &str) -> Option<CapturedCookieRecord> {
        let now = std::time::Instant::now();
        self.entries
            .retain(|_, v| now.saturating_duration_since(v.created_at) <= CAPTURED_COOKIE_TTL);
        self.entries.remove(token).map(|entry| entry.record)
    }
}

pub(super) fn filter_grants_for_manifest_invocation(
    plugin_id: &str,
    version: &PluginVersionMetadata,
    inv: &Invocation,
    grants: &mut Vec<PluginGrant>,
) {
    if version.manifest_json == "{}" {
        return;
    }
    let Ok(manifest) = serde_json::from_str::<PluginManifest>(&version.manifest_json) else {
        grants.clear();
        return;
    };
    if manifest.components.is_empty() {
        return;
    }
    let target_world = match inv.role {
        GuestRole::Filter | GuestRole::Gate | GuestRole::Notify => HOOK_WORLD,
        GuestRole::Task => TASK_WORLD,
        GuestRole::Endpoint => ENDPOINT_WORLD,
        GuestRole::Indexer => INDEXER_WORLD,
        GuestRole::Maintenance => MAINTENANCE_WORLD,
        GuestRole::Lifecycle => return,
    };
    let mut allowed = HashSet::new();
    match inv.provider_id.as_deref() {
        Some(pid) => {
            let world_comps: Vec<_> = manifest
                .components
                .iter()
                .filter(|c| c.world == target_world)
                .collect();
            let sub_matched: Vec<_> = match inv.role {
                GuestRole::Indexer => world_comps
                    .iter()
                    .copied()
                    .filter(|c| {
                        c.indexers.iter().any(|idx| {
                            idx.id == pid || format!("plugin:{plugin_id}/{}", idx.id) == pid
                        })
                    })
                    .collect(),
                GuestRole::Maintenance => world_comps
                    .iter()
                    .copied()
                    .filter(|c| {
                        c.maintenance
                            .iter()
                            .any(|m| m.id == pid || format!("plugin:{plugin_id}/{}", m.id) == pid)
                    })
                    .collect(),
                _ => Vec::new(),
            };
            let matched = if !sub_matched.is_empty() {
                sub_matched
            } else {
                world_comps.into_iter().filter(|c| c.id == pid).collect()
            };
            if let [only] = matched.as_slice() {
                allowed.extend(only.permissions.iter().cloned());
            }
        }
        None => {
            let world_comps: Vec<_> = manifest
                .components
                .iter()
                .filter(|c| c.world == target_world)
                .collect();
            if let [only] = world_comps.as_slice() {
                allowed.extend(only.permissions.iter().cloned());
            }
        }
    }
    grants.retain(|g| allowed.contains(&g.capability));
}

pub(super) fn load_manifest_http_limits(
    store: &store::Store,
    plugin_id: &str,
    package_hash: &str,
) -> (
    std::sync::Arc<Vec<plugin_package::HttpDestinationManifest>>,
    Option<u64>,
    Option<u64>,
) {
    let Ok(Some(ver)) = store.get_plugin_version(plugin_id, package_hash) else {
        return (std::sync::Arc::new(Vec::new()), None, None);
    };
    if ver.manifest_json == "{}" {
        return (std::sync::Arc::new(Vec::new()), None, None);
    }
    let Ok(manifest) = serde_json::from_str::<PluginManifest>(&ver.manifest_json) else {
        return (std::sync::Arc::new(Vec::new()), None, None);
    };
    let max_bytes = manifest.limits.as_ref().and_then(|l| l.response_bytes);
    let max_io_ms = manifest.limits.as_ref().and_then(|l| l.io_ms);
    (std::sync::Arc::new(manifest.http), max_bytes, max_io_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_log_entry_truncates_utf8_caps_fields_and_escapes_control_chars() {
        let long_msg = format!("{}你好世界", "中".repeat(1400));
        let mut fields = Vec::new();
        for i in 0..25 {
            fields.push((
                format!("k{i}\r\n\x1b{}", "键".repeat(100)),
                format!("v{i}\x00\x7f\t\x1b[31m{}", "值".repeat(100)),
            ));
        }
        let (msg, out_fields) = sanitize_log_entry(&long_msg, &fields);
        assert!(msg.len() <= MAX_LOG_MESSAGE_BYTES);
        assert!(msg.is_char_boundary(msg.len()));
        assert_eq!(out_fields.len(), MAX_LOG_FIELDS);
        for (k, v) in &out_fields {
            assert!(k.len() <= MAX_LOG_FIELD_BYTES);
            assert!(v.len() <= MAX_LOG_FIELD_BYTES);
            assert!(!k.chars().any(|c| c.is_ascii_control()));
            assert!(!v.chars().any(|c| c.is_ascii_control()));
            assert!(k.contains("\\r\\n\\x1b"), "{k}");
            assert!(v.contains("\\x00\\x7f\\t\\x1b[31m"), "{v}");
        }

        let (ctrl_msg, _) = sanitize_log_entry("line1\r\n\x1b[31mred\x00end", &[]);
        assert_eq!(ctrl_msg, "line1\\r\\n\\x1b[31mred\\x00end");
    }
}
