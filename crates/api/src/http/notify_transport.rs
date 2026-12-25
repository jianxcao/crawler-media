//! Notify HTTP transport seam.
//!
//! 生产实现使用显式 resolve/connect/global 超时的 `ureq::Agent`；trait 本身是
//! 同步 blocking 的，调用方必须放进 blocking 预算（`ApiState::http_work`），
//! 因此 async worker 不会被网络等待占用。测试可注入阻塞/观测实现。

use std::net::SocketAddr;
use std::time::Duration;

use serde_json::json;

/// 发送一条 notify 消息。实现必须能在 blocking 线程上安全执行。
pub trait NotifyTransport: Send + Sync {
    fn send(&self, base: &str, token: &str, title: &str, content: &str) -> Result<(), String>;

    fn send_with_self_listen(
        &self,
        base: &str,
        token: &str,
        title: &str,
        content: &str,
        _self_listen: Option<SocketAddr>,
    ) -> Result<(), String> {
        self.send(base, token, title, content)
    }
}

/// 生产实现：基于 `ureq::Agent` 发送 JSON POST 至 `{root}/api/v1/notify/{app_id}`。
pub struct HttpNotifyTransport;

impl HttpNotifyTransport {
    fn agent(self_listen: Option<SocketAddr>) -> ureq::Agent {
        let cfg = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .timeout_resolve(Some(Duration::from_secs(3)))
            .timeout_connect(Some(Duration::from_secs(4)))
            .timeout_global(Some(Duration::from_secs(8)))
            .build();
        crate::notifications::drivers::notify::build_notify_agent(cfg, self_listen)
    }
}

fn build_notify_endpoint(base: &str) -> Result<String, String> {
    let mut parsed =
        url::Url::parse(base.trim()).map_err(|err| format!("invalid notify url: {err}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("unsupported notify scheme '{}'", parsed.scheme()));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("notify url must not contain userinfo".to_string());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("notify url must not contain query or fragment".to_string());
    }
    let trimmed_path = parsed.path().trim_end_matches('/');
    let (prefix, app_id) = match trimmed_path.rsplit_once('/') {
        Some((p, id)) if !id.is_empty() => (p, id.to_string()),
        _ => return Err("notify url must include a non-empty app_id path segment".to_string()),
    };
    let new_path = format!("{prefix}/api/v1/notify/{app_id}");
    parsed.set_path(&new_path);
    Ok(parsed.to_string())
}

impl NotifyTransport for HttpNotifyTransport {
    fn send(&self, base: &str, token: &str, title: &str, content: &str) -> Result<(), String> {
        self.send_with_self_listen(base, token, title, content, None)
    }

    fn send_with_self_listen(
        &self,
        base: &str,
        token: &str,
        title: &str,
        content: &str,
        self_listen: Option<SocketAddr>,
    ) -> Result<(), String> {
        let url = build_notify_endpoint(base).map_err(|err| format!("invalid_url: {err}"))?;
        let payload = json!({
            "title": title,
            "content": content,
        });
        let _ = Self::agent(self_listen)
            .post(&url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .send(payload.to_string())
            .map_err(|err| match err {
                ureq::Error::Io(ref io_err)
                    if io_err.kind() == std::io::ErrorKind::PermissionDenied =>
                {
                    format!("ssrf_blocked: {err}")
                }
                other => other.to_string(),
            })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_notify_endpoint_normalizes_and_preserves_prefix() {
        assert_eq!(
            build_notify_endpoint("https://notify.example.com/system_alerts/").unwrap(),
            "https://notify.example.com/api/v1/notify/system_alerts"
        );
        assert_eq!(
            build_notify_endpoint("https://notify.example.com/app/app").unwrap(),
            "https://notify.example.com/app/api/v1/notify/app"
        );
        assert!(build_notify_endpoint("https://notify.example.com/").is_err());
        assert!(build_notify_endpoint("ws://notify.example.com/app").is_err());
        assert!(build_notify_endpoint("https://u:p@notify.example.com/app").is_err());
    }
}
