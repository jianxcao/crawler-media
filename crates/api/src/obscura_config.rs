use std::io::Read as _;
use std::time::Duration;

use crate::obscura_manager::{InstallError, OBSCURA_ASSETS, OBSCURA_VERSION};

/// Optional env override for the managed Obscura release tag (default: [`OBSCURA_VERSION`]).
pub const OBSCURA_VERSION_ENV: &str = "CRAWLER_MEDIA_OBSCURA_VERSION";

/// Optional 64-hex SHA-256 override for the platform Obscura release archive.
pub const OBSCURA_SHA256_ENV: &str = "CRAWLER_MEDIA_OBSCURA_SHA256";

const MAX_SHA256SUMS_BYTES: u64 = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedAsset {
    pub asset_name: String,
    pub expected_hash: Option<String>,
    pub expected_size: Option<u64>,
}

/// Validate and normalize an Obscura release tag (e.g. `"0.2.9"` -> `"v0.2.9"`).
/// Rejects empty strings, whitespace, path separators, and non-semver tags.
pub(crate) fn parse_obscura_version(raw: Option<&str>) -> String {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return OBSCURA_VERSION.to_string();
    };
    let normalized = if trimmed.starts_with('v') {
        trimmed.to_string()
    } else {
        format!("v{trimmed}")
    };
    if is_valid_release_tag(&normalized) {
        normalized
    } else {
        tracing::warn!(
            env = OBSCURA_VERSION_ENV,
            value = %trimmed,
            default = OBSCURA_VERSION,
            "Invalid Obscura version override; falling back to default"
        );
        OBSCURA_VERSION.to_string()
    }
}

fn is_valid_release_tag(tag: &str) -> bool {
    let Some(rest) = tag.strip_prefix('v') else {
        return false;
    };
    if rest.is_empty() || rest.len() > 64 || rest.contains("..") {
        return false;
    }
    let core = rest.split_once('-').map_or(rest, |(c, _)| c);
    let mut parts = core.split('.');
    let Some(maj) = parts.next() else {
        return false;
    };
    let Some(min) = parts.next() else {
        return false;
    };
    let Some(pat) = parts.next() else {
        return false;
    };
    if parts.next().is_some()
        || [maj, min, pat]
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    rest.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

pub(crate) fn parse_sha256_override(raw: Option<&str>) -> Result<Option<String>, InstallError> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(Some(trimmed.to_ascii_lowercase()))
    } else {
        Err(InstallError::InvalidArchive(format!(
            "{OBSCURA_SHA256_ENV} must be a 64-character hex SHA-256 digest"
        )))
    }
}

pub fn effective_obscura_version() -> String {
    let env_val = std::env::var(OBSCURA_VERSION_ENV).ok();
    parse_obscura_version(env_val.as_deref())
}

pub(crate) fn effective_obscura_sha256() -> Result<Option<String>, InstallError> {
    let env_val = std::env::var(OBSCURA_SHA256_ENV).ok();
    parse_sha256_override(env_val.as_deref())
}

fn is_version_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+')
}

pub(crate) fn version_matches_expected(reported: &str, expected: &str) -> bool {
    let bare = expected.trim_start_matches('v');
    if bare.is_empty() {
        return false;
    }
    let bytes = reported.as_bytes();
    let mut offset = 0;
    while let Some(rel) = reported[offset..].find(bare) {
        let start = offset + rel;
        let end = start + bare.len();
        let token_start = if start > 0 && matches!(bytes[start - 1], b'v' | b'V') {
            start - 1
        } else {
            start
        };
        let left_ok = token_start == 0 || !is_version_token_char(bytes[token_start - 1]);
        let right_ok = end == bytes.len() || !is_version_token_char(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        offset = start + reported[start..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

pub(crate) fn resolve_target_asset(
    os: &str,
    arch: &str,
    version: &str,
    sha256_override: Option<&str>,
    custom_assets: Option<&'static [(&'static str, &'static str, &'static str, &'static str, u64)]>,
) -> Result<ResolvedAsset, InstallError> {
    let parsed_override = parse_sha256_override(sha256_override)?;
    if let Some(assets) = custom_assets {
        let (_, _, name, hash, size) = assets
            .iter()
            .find(|(o, a, _, _, _)| *o == os && *a == arch)
            .copied()
            .ok_or_else(|| InstallError::Unsupported {
                os: os.into(),
                arch: arch.into(),
            })?;
        return Ok(ResolvedAsset {
            asset_name: name.to_string(),
            expected_hash: Some(hash.to_ascii_lowercase()),
            expected_size: Some(size),
        });
    }

    let pinned = OBSCURA_ASSETS
        .iter()
        .find(|(o, a, _, _, _)| *o == os && *a == arch)
        .copied()
        .ok_or_else(|| InstallError::Unsupported {
            os: os.into(),
            arch: arch.into(),
        })?;

    if let Some(hex) = parsed_override {
        return Ok(ResolvedAsset {
            asset_name: pinned.2.to_string(),
            expected_hash: Some(hex),
            expected_size: None,
        });
    }

    if version == OBSCURA_VERSION {
        Ok(ResolvedAsset {
            asset_name: pinned.2.to_string(),
            expected_hash: Some(pinned.3.to_ascii_lowercase()),
            expected_size: Some(pinned.4),
        })
    } else {
        Ok(ResolvedAsset {
            asset_name: pinned.2.to_string(),
            expected_hash: None,
            expected_size: None,
        })
    }
}

pub(crate) fn parse_sha256sums_entry(text: &str, asset_name: &str) -> Option<String> {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(name) = parts.next() else {
            continue;
        };
        let clean = name.trim_start_matches('*').trim_start_matches("./");
        if clean == asset_name && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

pub(crate) fn fetch_release_sha256(
    base_url: &str,
    asset_name: &str,
) -> Result<String, InstallError> {
    let url = format!("{}/SHA256SUMS", base_url.trim_end_matches('/'));
    tracing::info!(%url, asset = asset_name, "Fetching Obscura release SHA256SUMS");
    let agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .new_agent();
    let response = agent
        .get(&url)
        .call()
        .map_err(|e| InstallError::Download(format!("fetch SHA256SUMS: {e}")))?;
    let mut text = String::new();
    response
        .into_body()
        .into_reader()
        .take(MAX_SHA256SUMS_BYTES)
        .read_to_string(&mut text)?;
    parse_sha256sums_entry(&text, asset_name).ok_or_else(|| {
        InstallError::InvalidArchive(format!("SHA256SUMS has no valid entry for {asset_name}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_parsing_defaults_normalizes_and_rejects_invalid_tags() {
        assert_eq!(parse_obscura_version(None), OBSCURA_VERSION);
        assert_eq!(parse_obscura_version(Some("  ")), OBSCURA_VERSION);
        assert_eq!(parse_obscura_version(Some("0.2.9")), "v0.2.9");
        assert_eq!(parse_obscura_version(Some("v0.3.0-rc.1")), "v0.3.0-rc.1");
        assert_eq!(parse_obscura_version(Some("../evil")), OBSCURA_VERSION);
        assert_eq!(parse_obscura_version(Some("v0.2.8/foo")), OBSCURA_VERSION);
        assert_eq!(parse_obscura_version(Some("latest")), OBSCURA_VERSION);
    }

    #[test]
    fn resolve_target_asset_uses_pinned_default_or_custom_override() {
        let def = resolve_target_asset("macos", "aarch64", OBSCURA_VERSION, None, None).unwrap();
        assert_eq!(def.asset_name, "obscura-aarch64-macos.tar.gz");
        assert!(def.expected_hash.is_some());
        assert!(def.expected_size.is_some());

        let custom = resolve_target_asset("macos", "aarch64", "v0.2.9", None, None).unwrap();
        assert_eq!(custom.asset_name, "obscura-aarch64-macos.tar.gz");
        assert_eq!(custom.expected_hash, None);
        assert_eq!(custom.expected_size, None);

        let hex = "a".repeat(64);
        let pinned_custom =
            resolve_target_asset("macos", "aarch64", "v0.2.9", Some(&hex), None).unwrap();
        assert_eq!(pinned_custom.expected_hash.as_deref(), Some(hex.as_str()));
        assert_eq!(pinned_custom.expected_size, None);
    }

    #[test]
    fn parse_sha256sums_and_version_matches_expected() {
        let hex = "399c1359e164a15818af3fc7b4d6831b2ad1ee9b43151e60f30881db96b03736";
        let body = format!("{hex}  obscura-aarch64-macos.tar.gz\n");
        assert_eq!(
            parse_sha256sums_entry(&body, "obscura-aarch64-macos.tar.gz").as_deref(),
            Some(hex)
        );
        assert_eq!(parse_sha256sums_entry(&body, "other.tar.gz"), None);
        assert!(version_matches_expected("obscura 0.2.9", "v0.2.9"));
        assert!(!version_matches_expected("obscura 0.2.8", "v0.2.9"));
    }

    #[test]
    fn version_matches_expected_enforces_token_boundaries() {
        assert!(version_matches_expected("obscura 0.2.8", "v0.2.8"));
        assert!(version_matches_expected("obscura v0.2.8\n", "v0.2.8"));
        assert!(version_matches_expected("0.2.8", "v0.2.8"));
        assert!(version_matches_expected("Obscura/0.2.8", "v0.2.8"));
        assert!(!version_matches_expected("obscura 0.2.80", "v0.2.8"));
        assert!(!version_matches_expected("obscura 10.2.8", "v0.2.8"));
        assert!(!version_matches_expected("obscura 0.2.8-rc.1", "v0.2.8"));
        assert!(!version_matches_expected("obscura rev0.2.8", "v0.2.8"));
    }

    #[test]
    fn invalid_sha256_override_fails_closed() {
        let err = resolve_target_asset(
            "macos",
            "aarch64",
            OBSCURA_VERSION,
            Some("not-a-valid-hex-sha256"),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, InstallError::InvalidArchive(_)), "{err:?}");
        assert!(
            resolve_target_asset("macos", "aarch64", OBSCURA_VERSION, Some("   "), None).is_ok()
        );
    }
}
