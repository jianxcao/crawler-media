//! Shared SSRF URL validation, DNS resolution pinning, redirect-origin
//! normalization, and capped exponential poll backoff helpers for channel drivers.

use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::time::Duration;

use net_guard::TargetPolicy;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

use crate::notifications::default_image::validate_channel_base_url;

/// `ureq` resolver that resolves hostnames once and validates every returned
/// `SocketAddr` against SSRF rules before returning them to the connector.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GuardedResolver {
    pub(crate) self_listen: Option<SocketAddr>,
    pub(crate) allow_private: bool,
}

impl Resolver for GuardedResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let addrs = DefaultResolver::default().resolve(uri, config, timeout)?;
        for addr in &addrs {
            validate_ip_addr(addr.ip(), addr.port(), self.self_listen, self.allow_private)
                .map_err(|msg| {
                    ureq::Error::Io(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        msg,
                    ))
                })?;
        }
        Ok(addrs)
    }
}

/// Returns `true` when `err` represents an SSRF policy denial emitted by [`GuardedResolver`].
pub(super) fn is_ssrf_blocked_error(err: &ureq::Error) -> bool {
    matches!(err, ureq::Error::Io(io_err) if io_err.kind() == std::io::ErrorKind::PermissionDenied)
}

/// Builds a `ureq::Agent` pinned to [`GuardedResolver`] so DNS rebinding cannot
/// bypass SSRF checks between validation and TCP connect.
pub(crate) fn build_guarded_agent(
    config: ureq::config::Config,
    self_listen: Option<SocketAddr>,
    allow_private: bool,
) -> ureq::Agent {
    ureq::Agent::with_parts(
        config,
        DefaultConnector::default(),
        GuardedResolver {
            self_listen,
            allow_private,
        },
    )
}

const POLL_BACKOFF_FLOOR_SECS: u64 = 1;
const POLL_BACKOFF_CAP_SECS: u64 = 30;

/// Computes capped exponential backoff with a 1-second floor (`1, 2, 4, 8, 16, 30...`).
pub(super) fn next_poll_backoff(consecutive_errors: u32) -> Duration {
    let shift = consecutive_errors.min(5);
    let secs = POLL_BACKOFF_FLOOR_SECS
        .saturating_mul(1u64 << shift)
        .min(POLL_BACKOFF_CAP_SECS);
    Duration::from_secs(secs)
}

/// Validates a configured channel base URL: checks scheme, host/SSRF policy, and
/// rejects userinfo, query parameters, and fragments.
pub(super) fn validate_base_url_strict(
    raw: &str,
    self_listen: Option<SocketAddr>,
    allow_private: bool,
    allowed_schemes: &[&str],
) -> Result<url::Url, String> {
    let parsed = validate_channel_base_url(raw, self_listen, allow_private)?;
    if !allowed_schemes.contains(&parsed.scheme()) {
        return Err(format!("unsupported scheme '{}'", parsed.scheme()));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("URL must not contain userinfo".to_string());
    }
    if parsed.query().is_some() {
        return Err("URL must not contain query parameters".to_string());
    }
    if parsed.fragment().is_some() {
        return Err("URL must not contain a fragment".to_string());
    }
    Ok(parsed)
}

/// Returns `true` when `raw` points to a public (non-private/non-loopback/non-local) endpoint.
pub(super) fn is_public_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw.trim()) else {
        return true;
    };
    let Some(host_raw) = parsed.host_str() else {
        return true;
    };
    let host_clean = host_raw.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = host_clean.parse::<IpAddr>() {
        return net_guard::is_global_unicast(ip);
    }
    let lower = host_clean.trim_end_matches('.').to_ascii_lowercase();
    !(lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
        || !lower.contains('.'))
}

/// Normalizes a server-supplied `redirect_host` to `https://<host>[:port]`,
/// rejecting userinfo, path, query, fragment, and (when `base_url` is public)
/// any private/loopback/metadata DNS resolution or IP literal.
pub(super) fn normalize_redirect_origin(
    raw_host: &str,
    base_url: &str,
    self_listen: Option<SocketAddr>,
) -> Result<String, String> {
    let trimmed = raw_host.trim();
    if trimmed.is_empty() {
        return Err("redirect_host must not be empty".to_string());
    }
    if trimmed.contains("://")
        || trimmed.contains('@')
        || trimmed.contains('/')
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.chars().any(char::is_whitespace)
    {
        return Err("redirect_host must be a bare host[:port]".to_string());
    }
    let allow_private = !is_public_url(base_url);
    let candidate = format!("https://{trimmed}");
    let parsed = validate_base_url_strict(&candidate, self_listen, allow_private, &["https"])?;
    if !matches!(parsed.path(), "" | "/") {
        return Err("redirect_host must not include a path".to_string());
    }
    let _ = validate_resolved_ips_sync(&parsed, self_listen, allow_private)?;
    Ok(parsed.origin().ascii_serialization())
}

/// Validates a remote-server-supplied URL (e.g. `confirmed.baseurl` or `upload_full_url`).
/// Disallows private/loopback/metadata IPs whenever the configured `base_url` is public,
/// and verifies resolved DNS IPs before connecting.
pub(super) fn validate_remote_url(
    candidate: &str,
    base_url: &str,
    self_listen: Option<SocketAddr>,
    allow_query: bool,
) -> Result<url::Url, String> {
    let allow_private = !is_public_url(base_url);
    let parsed = validate_channel_base_url(candidate, self_listen, allow_private)?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("unsupported scheme '{}'", parsed.scheme()));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("remote URL must not contain userinfo".to_string());
    }
    if parsed.fragment().is_some() {
        return Err("remote URL must not contain a fragment".to_string());
    }
    if !allow_query && parsed.query().is_some() {
        return Err("remote URL must not contain query parameters".to_string());
    }
    let _ = validate_resolved_ips_sync(&parsed, self_listen, allow_private)?;
    Ok(parsed)
}

/// Synchronously resolves `parsed` and validates every returned IP against SSRF rules.
pub(super) fn validate_resolved_ips_sync(
    parsed: &url::Url,
    self_listen: Option<SocketAddr>,
    allow_private: bool,
) -> Result<Vec<SocketAddr>, String> {
    let (host, port) = extract_host_port(parsed)?;
    if let Ok(ip) = host.parse::<IpAddr>() {
        validate_ip_addr(ip, port, self_listen, allow_private)?;
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let addrs: Vec<SocketAddr> = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|err| format!("DNS resolution failed for '{host}': {err}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("DNS resolution returned no addresses for '{host}'"));
    }
    for addr in &addrs {
        validate_ip_addr(addr.ip(), addr.port(), self_listen, allow_private)?;
    }
    Ok(addrs)
}

/// Asynchronously resolves `parsed` and validates every returned IP against SSRF rules.
pub(super) async fn validate_resolved_ips_async(
    parsed: &url::Url,
    self_listen: Option<SocketAddr>,
    allow_private: bool,
) -> Result<Vec<SocketAddr>, String> {
    let (host, port) = extract_host_port(parsed)?;
    if let Ok(ip) = host.parse::<IpAddr>() {
        validate_ip_addr(ip, port, self_listen, allow_private)?;
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|err| format!("DNS resolution failed for '{host}': {err}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("DNS resolution returned no addresses for '{host}'"));
    }
    for addr in &addrs {
        validate_ip_addr(addr.ip(), addr.port(), self_listen, allow_private)?;
    }
    Ok(addrs)
}

fn extract_host_port(parsed: &url::Url) -> Result<(String, u16), String> {
    let host_raw = parsed
        .host_str()
        .ok_or_else(|| "URL must include a host".to_string())?;
    let host = host_raw
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let default_port = if matches!(parsed.scheme(), "https" | "wss") {
        443
    } else {
        80
    };
    let port = parsed.port_or_known_default().unwrap_or(default_port);
    Ok((host, port))
}

fn is_link_local(ip: IpAddr) -> bool {
    match net_guard::canonicalize_ip(ip) {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_unicast_link_local(),
    }
}

fn validate_ip_addr(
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_base_url_rejects_userinfo_query_and_fragment() {
        assert!(
            validate_base_url_strict(
                "https://user:pass@example.com/api",
                None,
                true,
                &["http", "https"]
            )
            .is_err()
        );
        assert!(
            validate_base_url_strict(
                "https://example.com/api?k=v",
                None,
                true,
                &["http", "https"]
            )
            .is_err()
        );
        assert!(
            validate_base_url_strict(
                "https://example.com/api#frag",
                None,
                true,
                &["http", "https"]
            )
            .is_err()
        );
        assert_eq!(
            validate_base_url_strict("https://example.com/api/", None, true, &["http", "https"])
                .unwrap()
                .as_str(),
            "https://example.com/api/"
        );
    }

    #[test]
    fn redirect_origin_normalizes_and_blocks_private_for_public_base() {
        let public_base = "https://ilinkai.weixin.qq.com";
        assert!(normalize_redirect_origin("127.0.0.1:8080", public_base, None).is_err());
        assert!(normalize_redirect_origin("10.0.0.1", public_base, None).is_err());
        assert!(normalize_redirect_origin("169.254.169.254", public_base, None).is_err());
        assert!(normalize_redirect_origin("user:pw@1.1.1.1", public_base, None).is_err());
        assert!(normalize_redirect_origin("1.1.1.1/path", public_base, None).is_err());
        assert!(normalize_redirect_origin("1.1.1.1?a=1", public_base, None).is_err());
        assert!(normalize_redirect_origin("1.1.1.1#frag", public_base, None).is_err());
        assert_eq!(
            normalize_redirect_origin("1.1.1.1:8443", public_base, None).unwrap(),
            "https://1.1.1.1:8443"
        );
        assert_eq!(
            normalize_redirect_origin("127.0.0.1:9000", "http://127.0.0.1:8080", None).unwrap(),
            "https://127.0.0.1:9000"
        );
    }

    #[test]
    fn validate_remote_url_blocks_private_when_base_is_public() {
        let public_base = "https://ilinkai.weixin.qq.com";
        assert!(validate_remote_url("http://127.0.0.1:8080/a", public_base, None, false).is_err());
        assert!(validate_remote_url("http://192.168.1.5/a", public_base, None, true).is_err());
        assert!(
            validate_remote_url("https://u:p@1.1.1.1/upload?x=1", public_base, None, true).is_err()
        );
        assert!(validate_remote_url("https://1.1.1.1/base?x=1", public_base, None, false).is_err());
        assert_eq!(
            validate_remote_url("https://1.1.1.1/upload?x=1", public_base, None, true)
                .unwrap()
                .as_str(),
            "https://1.1.1.1/upload?x=1"
        );
    }

    #[test]
    fn poll_backoff_floors_at_1s_and_caps_at_30s() {
        assert_eq!(next_poll_backoff(0), Duration::from_secs(1));
        assert_eq!(next_poll_backoff(1), Duration::from_secs(2));
        assert_eq!(next_poll_backoff(2), Duration::from_secs(4));
        assert_eq!(next_poll_backoff(3), Duration::from_secs(8));
        assert_eq!(next_poll_backoff(4), Duration::from_secs(16));
        assert_eq!(next_poll_backoff(5), Duration::from_secs(30));
        assert_eq!(next_poll_backoff(100), Duration::from_secs(30));
    }

    #[test]
    fn weixin_ilink_splitter_and_ureq_error_classification() {
        use super::super::weixin_ilink_protocol::{is_post_send_ambiguous, split_text_chars};

        assert_eq!(split_text_chars("\n\nhello", 10), vec!["hello"]);
        assert_eq!(split_text_chars("aaaa\n\nbbbb", 5), vec!["aaaa", "bbbb"]);
        assert_eq!(
            split_text_chars("aaaa\n\n\n\nbbbb", 6),
            vec!["aaaa", "bbbb"]
        );
        assert!(split_text_chars("\n\n  \n\n", 10).is_empty());

        assert!(!is_post_send_ambiguous(&ureq::Error::Timeout(
            ureq::Timeout::Resolve
        )));
        assert!(!is_post_send_ambiguous(&ureq::Error::Timeout(
            ureq::Timeout::Connect
        )));
        assert!(is_post_send_ambiguous(&ureq::Error::Timeout(
            ureq::Timeout::Global
        )));
        assert!(is_post_send_ambiguous(&ureq::Error::Io(
            std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "eof")
        )));
    }

    #[test]
    fn guarded_resolver_blocks_self_listen_metadata_link_local_and_private_when_disallowed() {
        use ureq::unversioned::resolver::Resolver;
        use ureq::unversioned::transport::NextTimeout;

        let config = ureq::config::Config::default();
        let timeout = NextTimeout {
            after: ureq::unversioned::transport::time::Duration::NotHappening,
            reason: ureq::Timeout::Resolve,
        };
        let self_listen: SocketAddr = "127.0.0.1:18765".parse().unwrap();

        let private_ok = GuardedResolver {
            self_listen: Some(self_listen),
            allow_private: true,
        };
        assert!(
            private_ok
                .resolve(&"http://127.0.0.1:7890/".parse().unwrap(), &config, timeout)
                .is_ok()
        );
        assert!(
            private_ok
                .resolve(&"http://10.0.0.5:8080/".parse().unwrap(), &config, timeout)
                .is_ok()
        );
        for blocked in [
            "http://127.0.0.1:18765/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[fe80::1]/",
            "http://0.0.0.0:8080/",
        ] {
            let err = private_ok
                .resolve(&blocked.parse().unwrap(), &config, timeout)
                .expect_err(&format!("expected {blocked} to be blocked"));
            assert!(
                matches!(err, ureq::Error::Io(ref io_err) if io_err.kind() == std::io::ErrorKind::PermissionDenied),
                "unexpected error for {blocked}: {err:?}"
            );
        }

        let public_only = GuardedResolver {
            self_listen: Some(self_listen),
            allow_private: false,
        };
        for blocked in [
            "http://127.0.0.1:7890/",
            "http://10.0.0.5/",
            "http://192.168.1.1/",
            "http://[::1]:8080/",
            "http://169.254.169.254/",
            "http://[fe80::1]/",
        ] {
            let err = public_only
                .resolve(&blocked.parse().unwrap(), &config, timeout)
                .expect_err(&format!("expected {blocked} to be blocked"));
            assert!(
                matches!(err, ureq::Error::Io(ref io_err) if io_err.kind() == std::io::ErrorKind::PermissionDenied),
                "unexpected error for {blocked}: {err:?}"
            );
        }
        assert!(
            public_only
                .resolve(&"https://1.1.1.1/".parse().unwrap(), &config, timeout)
                .is_ok()
        );
        assert!(!is_public_url("http://ilink-proxy:8080"));
        assert!(!is_public_url("http://qbittorrent:8080"));
        assert!(is_public_url("https://ilinkai.weixin.qq.com"));
        let blocked = ureq::Error::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "address is blocked",
        ));
        assert!(is_ssrf_blocked_error(&blocked));
        assert!(!is_ssrf_blocked_error(&ureq::Error::HostNotFound));
    }
}
