use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use net_guard::{
    GuardedMethod, GuardedRequest, NetGuardClient, NetGuardError, Scheme, TargetPolicy,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use store::plugins::PluginLifecycle;

use super::PluginCatalogItemView;
use crate::management::ApiState;
use crate::plugins::types::PluginServiceError;

pub(super) const MAX_INDEX_BYTES: u64 = 2 * 1024 * 1024;
pub(super) const MAX_PACKAGE_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Deserialize)]
struct RawCatalogDocument {
    schema_version: Option<u32>,
    #[serde(default)]
    plugins: Vec<RawCatalogPlugin>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCatalogPlugin {
    id: String,
    name: String,
    version: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    authors: Vec<String>,
    #[serde(default)]
    license: String,
    package_url: String,
    sha256: String,
    #[serde(default)]
    capabilities: Vec<String>,
    #[serde(default)]
    homepage: Option<String>,
}

pub(super) struct ParsedCatalogEntry {
    pub semver: semver::Version,
    pub item: PluginCatalogItemView,
}

pub(super) struct DownloadedArtifacts {
    pub version: String,
    pub sha256: String,
    pub package_bytes: Vec<u8>,
}

#[derive(Clone, Copy)]
pub(super) enum UrlErrMode {
    Input,
    Catalog,
}

pub(super) fn download_repo_artifacts_sync(
    policy: &TargetPolicy,
    index_url: &str,
    plugin_id: &str,
    requested_version: Option<&str>,
    allow_loopback: bool,
) -> Result<DownloadedArtifacts, PluginServiceError> {
    let index_bytes = fetch_url_bounded_sync(
        policy,
        index_url,
        "application/json",
        MAX_INDEX_BYTES,
        "plugin.catalog_too_large",
    )?;
    let entries = parse_and_validate_catalog(&index_bytes, allow_loopback)?;
    let entry = select_catalog_entry(entries, plugin_id, requested_version)?;

    let package_bytes = fetch_url_bounded_sync(
        policy,
        &entry.item.package_url,
        "application/octet-stream",
        MAX_PACKAGE_BYTES,
        "plugin.package_too_large",
    )?;
    if sha256_hex(&package_bytes) != entry.item.sha256 {
        return Err(PluginServiceError::invalid(
            "plugin.invalid_package",
            "downloaded package sha256 mismatch",
        ));
    }

    Ok(DownloadedArtifacts {
        version: entry.item.version,
        sha256: entry.item.sha256,
        package_bytes,
    })
}

fn select_catalog_entry(
    entries: Vec<ParsedCatalogEntry>,
    plugin_id: &str,
    requested_version: Option<&str>,
) -> Result<ParsedCatalogEntry, PluginServiceError> {
    let matches: Vec<_> = entries
        .into_iter()
        .filter(|e| e.item.id == plugin_id)
        .collect();
    if matches.is_empty() {
        return Err(PluginServiceError::not_found(
            "plugin.missing",
            format!("plugin `{plugin_id}` not found in repository catalog"),
        ));
    }
    if let Some(ver) = requested_version {
        let parsed_req = semver::Version::parse(ver).ok();
        return matches
            .into_iter()
            .find(|e| e.item.version == ver || parsed_req.as_ref().is_some_and(|r| &e.semver == r))
            .ok_or_else(|| {
                PluginServiceError::not_found(
                    "plugin.version_missing",
                    format!("version `{ver}` of `{plugin_id}` not found"),
                )
            });
    }
    matches
        .into_iter()
        .max_by(|a, b| a.semver.cmp(&b.semver))
        .ok_or_else(|| PluginServiceError::not_found("plugin.missing", "no matching entry"))
}

pub(super) fn validate_remote_url(
    raw: &str,
    allow_test_loopback_http: bool,
    mode: UrlErrMode,
) -> Result<String, PluginServiceError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(url_err(mode, "URL must not be empty"));
    }
    let target = net_guard::normalize_url(trimmed, false)
        .map_err(|e| url_err(mode, format!("invalid URL `{trimmed}`: {e}")))?;
    match target.origin.scheme {
        Scheme::Https => {
            if !allow_test_loopback_http
                && target
                    .host_is_ip
                    .is_some_and(|ip| !net_guard::is_global_unicast(net_guard::canonicalize_ip(ip)))
            {
                return Err(url_err(mode, "non-public IP literal is not permitted"));
            }
        }
        Scheme::Http => {
            let ok = allow_test_loopback_http
                && target.host_is_ip.is_some_and(|ip| {
                    matches!(
                        net_guard::canonicalize_ip(ip),
                        IpAddr::V4(Ipv4Addr::LOCALHOST) | IpAddr::V6(Ipv6Addr::LOCALHOST)
                    )
                });
            if !ok {
                return Err(url_err(mode, "repository URLs must use https://"));
            }
        }
    }
    Ok(target.url.to_string())
}

pub(super) fn invalid_arg(msg: impl Into<String>) -> PluginServiceError {
    PluginServiceError::invalid("plugin.invalid_input", msg)
}

fn invalid_cat(msg: impl Into<String>) -> PluginServiceError {
    PluginServiceError::Unprocessable {
        code: "plugin.invalid_catalog",
        message: msg.into(),
    }
}

fn url_err(mode: UrlErrMode, msg: impl Into<String>) -> PluginServiceError {
    match mode {
        UrlErrMode::Input => invalid_arg(msg),
        UrlErrMode::Catalog => invalid_cat(msg),
    }
}

pub(crate) fn build_repo_http_policy(state: &ApiState, max_bytes: u64) -> TargetPolicy {
    let mut policy = match &state.plugin_http_policy_override {
        Some(p) => p.clone(),
        None => {
            let mut p = TargetPolicy::production().with_benchmark_fake_ip_domains(true);
            if let Some(self_addr) = state.self_listen {
                p = p.with_blocked_self(self_addr);
            }
            p
        }
    };
    policy.limits.max_response_bytes = policy.limits.max_response_bytes.max(max_bytes);
    policy
}

pub(super) fn fetch_url_bounded_sync(
    policy: &TargetPolicy,
    url: &str,
    accept: &str,
    max_bytes: u64,
    oversized_code: &'static str,
) -> Result<Vec<u8>, PluginServiceError> {
    let req = GuardedRequest {
        method: GuardedMethod::Get,
        url: url.to_string(),
        headers: vec![
            ("accept".into(), accept.into()),
            ("user-agent".into(), "crawler-media/1.0".into()),
        ],
        body: None,
        proxy: None,
        max_response_bytes: Some(max_bytes),
    };
    let resp = NetGuardClient::new()
        .execute(req, policy, None)
        .map_err(|e| map_net_guard_err(&e, oversized_code))?;
    if !resp.is_success() {
        return Err(PluginServiceError::Unprocessable {
            code: "plugin.repository_fetch_failed",
            message: format!("remote repository returned HTTP {}", resp.status),
        });
    }
    Ok(resp.body)
}

fn map_net_guard_err(err: &NetGuardError, oversized_code: &'static str) -> PluginServiceError {
    match err.cause() {
        NetGuardError::BodyTooLarge { limit } => PluginServiceError::PayloadTooLarge {
            code: oversized_code,
            message: format!("remote response exceeds {limit} byte limit"),
        },
        NetGuardError::InvalidUrl(msg) | NetGuardError::BlockedAddress(msg) => {
            invalid_arg(msg.clone())
        }
        NetGuardError::HttpsDowngradeBlocked => invalid_arg("https to http downgrade blocked"),
        other => PluginServiceError::Unprocessable {
            code: "plugin.repository_fetch_failed",
            message: other.to_string(),
        },
    }
}

pub(super) fn parse_and_validate_catalog(
    bytes: &[u8],
    allow_loopback: bool,
) -> Result<Vec<ParsedCatalogEntry>, PluginServiceError> {
    let doc: RawCatalogDocument =
        serde_json::from_slice(bytes).map_err(|e| invalid_cat(format!("invalid catalog: {e}")))?;
    if doc.schema_version != Some(1) {
        return Err(invalid_cat("catalog schema_version must be 1"));
    }
    doc.plugins
        .into_iter()
        .map(|raw| validate_catalog_entry(raw, allow_loopback))
        .collect()
}

fn validate_catalog_entry(
    raw: RawCatalogPlugin,
    allow_loopback: bool,
) -> Result<ParsedCatalogEntry, PluginServiceError> {
    let (id, name, version) = (
        raw.id.trim().to_string(),
        raw.name.trim().to_string(),
        raw.version.trim().to_string(),
    );
    if id.is_empty() || name.is_empty() {
        return Err(invalid_cat("catalog entry missing id or name"));
    }
    let semver = semver::Version::parse(&version)
        .map_err(|e| invalid_cat(format!("invalid version `{version}`: {e}")))?;
    let sha256 = raw.sha256.trim().to_ascii_lowercase();
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid_cat(format!("invalid sha256 digest for `{id}`")));
    }
    let package_url = validate_remote_url(&raw.package_url, allow_loopback, UrlErrMode::Catalog)?;
    let homepage = match raw
        .homepage
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
    {
        Some(h) => {
            let parsed = url::Url::parse(&h)
                .map_err(|e| invalid_cat(format!("invalid homepage URL for `{id}`: {e}")))?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(invalid_cat(format!(
                    "homepage URL for `{id}` must use http:// or https://"
                )));
            }
            Some(h)
        }
        None => None,
    };

    Ok(ParsedCatalogEntry {
        semver,
        item: PluginCatalogItemView {
            id,
            name,
            version,
            description: raw.description,
            authors: raw.authors,
            license: raw.license,
            package_url,
            sha256,
            capabilities: raw.capabilities,
            homepage,
            installed_version: None,
            lifecycle: None,
            update_available: false,
        },
    })
}

pub(super) fn merge_catalog_item(
    mut entry: ParsedCatalogEntry,
    installed: Option<&(Option<String>, PluginLifecycle)>,
) -> PluginCatalogItemView {
    if let Some((ver_opt, lc)) = installed {
        entry.item.installed_version = ver_opt.clone();
        entry.item.lifecycle = Some(*lc);
        entry.item.update_available = ver_opt
            .as_deref()
            .and_then(|v| semver::Version::parse(v).ok())
            .is_some_and(|cur| entry.semver > cur);
    }
    entry.item
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog_json(homepage: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "plugins": [{
                "id": "org.example.demo",
                "name": "Demo",
                "version": "1.0.0",
                "package_url": "https://plugins.example.com/demo.cmplugin",
                "sha256": "a".repeat(64),
                "homepage": homepage
            }]
        }))
        .unwrap()
    }

    #[test]
    fn catalog_homepage_rejects_non_http_schemes() {
        for bad in [
            "javascript:alert(1)",
            "data:text/html,hi",
            "file:///etc/passwd",
            "ftp://example.com",
        ] {
            assert!(
                parse_and_validate_catalog(&catalog_json(bad), false).is_err(),
                "expected rejection for homepage `{bad}`"
            );
        }
        for good in ["https://example.com/plugin", "http://example.com/plugin"] {
            let entries = parse_and_validate_catalog(&catalog_json(good), false).unwrap();
            assert_eq!(entries[0].item.homepage.as_deref(), Some(good));
        }
    }
}
