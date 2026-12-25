//! Built-in `jianxcao/notify` channel driver.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use domain::{
    ChannelBindingMode, ChannelCapabilities, ChannelFieldKind, ChannelFieldSpec,
    ChannelKindDescriptor, redact_notification_text,
};
use serde_json::{Map, Value, json};

use super::url_guard::{build_guarded_agent, validate_base_url_strict};
use crate::NotifyTransport;
use crate::blocking_budget::BlockingError;
use crate::http::notify::notify_transport::HttpNotifyTransport;
use crate::notifications::driver::{
    BoxFuture, ChannelAccountRuntime, ChannelConfigError, ChannelDriver, DeliveryOutcome,
    OutboundTarget, RenderedOutbound, SendContext,
};

pub(crate) fn build_notify_agent(
    config: ureq::config::Config,
    self_listen: Option<SocketAddr>,
) -> ureq::Agent {
    build_guarded_agent(config, self_listen, true)
}

pub fn http_transport() -> HttpNotifyTransport {
    HttpNotifyTransport
}

pub struct NotifyDriver {
    transport: Arc<dyn NotifyTransport>,
}

impl NotifyDriver {
    pub fn new(transport: Arc<dyn NotifyTransport>) -> Self {
        Self { transport }
    }
}

impl ChannelDriver for NotifyDriver {
    fn descriptor(&self) -> ChannelKindDescriptor {
        ChannelKindDescriptor {
            kind: "notify".to_string(),
            display_name: "Notify 服务".to_string(),
            description: "兼容 jianxcao/notify 推送协议（POST /api/v1/notify/{app_id}）"
                .to_string(),
            capabilities: ChannelCapabilities {
                outbound: true,
                inbound: false,
                photo: false,
                interactive_buttons: false,
                binding_mode: ChannelBindingMode::Form,
            },
            fields: vec![
                ChannelFieldSpec {
                    key: "url".to_string(),
                    label: "服务地址".to_string(),
                    secret: false,
                    required: true,
                    placeholder: Some("https://notify.example.com/system_alerts".to_string()),
                    help: Some("完整 Notify 地址（末尾路径为 app_id）".to_string()),
                    kind: ChannelFieldKind::Text,
                    options: Vec::new(),
                },
                ChannelFieldSpec {
                    key: "token".to_string(),
                    label: "Bearer Token".to_string(),
                    secret: true,
                    required: true,
                    placeholder: None,
                    help: Some("编辑时留空保留已保存的令牌".to_string()),
                    kind: ChannelFieldKind::Password,
                    options: Vec::new(),
                },
            ],
        }
    }

    fn validate_and_normalize_config(
        &self,
        raw: &Value,
        existing: Option<&Value>,
    ) -> Result<Value, ChannelConfigError> {
        let obj = raw
            .as_object()
            .ok_or_else(|| ChannelConfigError::Other("config must be a JSON object".into()))?;
        let raw_url = obj
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ChannelConfigError::MissingField {
                field: "url".to_string(),
            })?;
        let parsed = validate_base_url_strict(raw_url, None, true, &["http", "https"]).map_err(
            |message| ChannelConfigError::Invalid {
                field: "url".to_string(),
                message,
            },
        )?;
        let normalized_path = parsed.path().trim_end_matches('/');
        let app_id = normalized_path
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ChannelConfigError::Invalid {
                field: "url".to_string(),
                message: "URL must include a non-empty app_id path segment".to_string(),
            })?;
        let _ = app_id;
        let url = parsed.as_str().trim_end_matches('/').to_string();
        let token = obj
            .get("token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                existing
                    .and_then(|ex| ex.get("token"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .ok_or_else(|| ChannelConfigError::MissingField {
                field: "token".to_string(),
            })?;
        Ok(json!({
            "url": url,
            "token": token,
        }))
    }

    fn redact_config(&self, config: &Value) -> Value {
        let mut out = config.as_object().cloned().unwrap_or_else(Map::new);
        let has_token = out
            .remove("token")
            .and_then(|v| v.as_str().map(|s| !s.is_empty()))
            .unwrap_or(false);
        out.insert("has_token".to_string(), Value::Bool(has_token));
        if let Some(raw_url) = out.get("url").and_then(Value::as_str)
            && let Ok(parsed) = url::Url::parse(raw_url.trim())
            && (!parsed.username().is_empty() || parsed.password().is_some())
        {
            out.insert(
                "url".to_string(),
                Value::String(domain::mask_proxy_url(raw_url.trim())),
            );
        }
        Value::Object(out)
    }

    fn send<'a>(
        &'a self,
        ctx: &'a SendContext,
        account: &'a ChannelAccountRuntime,
        _target: &'a OutboundTarget,
        msg: &'a RenderedOutbound,
    ) -> BoxFuture<'a, DeliveryOutcome> {
        let transport = self.transport.clone();
        let http_work = ctx.http_work.clone();
        let url = account
            .config
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let token = account
            .config
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let title = msg.title.clone();
        let body = msg.body.clone();
        let self_listen = ctx.self_listen;
        Box::pin(async move {
            if url.is_empty() || token.is_empty() {
                return DeliveryOutcome::Permanent {
                    reason: "notify url or token is missing".to_string(),
                    auth_invalid: true,
                };
            }
            let result = http_work
                .run(Duration::from_secs(10), move || {
                    transport.send_with_self_listen(&url, &token, &title, &body, self_listen)
                })
                .await;
            match result {
                Ok(Ok(())) => DeliveryOutcome::Delivered,
                Ok(Err(err)) => classify_notify_error(&err),
                Err(BlockingError::Busy) => DeliveryOutcome::Retryable {
                    retry_after_ms: Some(1_000),
                    reason: "notify worker busy".to_string(),
                },
                Err(BlockingError::Timeout) => DeliveryOutcome::Unknown {
                    reason: "notify request timed out".to_string(),
                },
                Err(err) => DeliveryOutcome::Retryable {
                    retry_after_ms: None,
                    reason: redact_notification_text(&err.to_string()),
                },
            }
        })
    }
}

fn classify_notify_error(raw: &str) -> DeliveryOutcome {
    let reason = redact_notification_text(raw);
    let lower = raw.to_ascii_lowercase();
    if let Some(status) = extract_http_status(&lower) {
        return match status {
            401 | 403 => DeliveryOutcome::Permanent {
                reason,
                auth_invalid: true,
            },
            400 | 404 | 422 => DeliveryOutcome::Permanent {
                reason,
                auth_invalid: false,
            },
            429 | 500..=599 => DeliveryOutcome::Retryable {
                retry_after_ms: None,
                reason,
            },
            _ => DeliveryOutcome::Retryable {
                retry_after_ms: None,
                reason,
            },
        };
    }
    if lower.contains("unauthorized") {
        return DeliveryOutcome::Permanent {
            reason,
            auth_invalid: true,
        };
    }
    if lower.starts_with("ssrf_blocked:")
        || lower.starts_with("invalid_url:")
        || lower.contains("permission denied")
        || lower.contains("is blocked")
    {
        return DeliveryOutcome::Permanent {
            reason,
            auth_invalid: false,
        };
    }
    if lower.contains("timed out") || lower.contains("timeout") || lower.contains("unexpected eof")
    {
        return DeliveryOutcome::Unknown { reason };
    }
    DeliveryOutcome::Retryable {
        retry_after_ms: None,
        reason,
    }
}

fn extract_http_status(lower: &str) -> Option<u16> {
    const MARKERS: [&str; 5] = [
        "http status: ",
        "status code: ",
        "status code ",
        "status: ",
        "status ",
    ];
    for marker in MARKERS {
        let mut search = lower;
        while let Some(pos) = search.find(marker) {
            let rest = &search[pos + marker.len()..];
            let trimmed = rest.trim_start();
            if trimmed.len() >= 3 && trimmed.as_bytes()[..3].iter().all(|b| b.is_ascii_digit()) {
                let boundary_ok = trimmed
                    .as_bytes()
                    .get(3)
                    .is_none_or(|b| !b.is_ascii_digit());
                if boundary_ok && let Ok(code) = trimmed[..3].parse::<u16>() {
                    return Some(code);
                }
            }
            search = rest;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_notify_error_matches_explicit_http_status_only() {
        assert!(matches!(
            classify_notify_error("connect tcp 127.0.0.1:4010 refused"),
            DeliveryOutcome::Retryable { .. }
        ));
        assert!(matches!(
            classify_notify_error("request id 94041 failed: connection reset"),
            DeliveryOutcome::Retryable { .. }
        ));
        assert!(matches!(
            classify_notify_error("http status: 401"),
            DeliveryOutcome::Permanent {
                auth_invalid: true,
                ..
            }
        ));
        assert!(matches!(
            classify_notify_error("http status: 403"),
            DeliveryOutcome::Permanent {
                auth_invalid: true,
                ..
            }
        ));
        assert!(matches!(
            classify_notify_error("http status: 404"),
            DeliveryOutcome::Permanent {
                auth_invalid: false,
                ..
            }
        ));
        assert!(matches!(
            classify_notify_error("http status: 429"),
            DeliveryOutcome::Retryable { .. }
        ));
        assert!(matches!(
            classify_notify_error("io error: read timed out"),
            DeliveryOutcome::Unknown { .. }
        ));
        assert!(matches!(
            classify_notify_error("ssrf_blocked: address 169.254.169.254 is blocked"),
            DeliveryOutcome::Permanent {
                auth_invalid: false,
                ..
            }
        ));
        assert!(matches!(
            classify_notify_error("invalid_url: unsupported notify scheme 'ws'"),
            DeliveryOutcome::Permanent {
                auth_invalid: false,
                ..
            }
        ));
    }

    #[test]
    fn notify_config_validation_normalizes_and_redacts_userinfo() {
        let driver = NotifyDriver::new(Arc::new(http_transport()));
        let ok = driver
            .validate_and_normalize_config(
                &json!({
                    "url": "https://notify.example.com/system_alerts///",
                    "token": "tok-1"
                }),
                None,
            )
            .expect("valid notify config");
        assert_eq!(ok["url"], "https://notify.example.com/system_alerts");

        for bad in [
            "ws://notify.example.com/app",
            "https://notify.example.com/",
            "https://notify.example.com",
            "https://u:p@notify.example.com/app",
            "https://notify.example.com/app?x=1",
            "https://notify.example.com/app#frag",
        ] {
            assert!(
                driver
                    .validate_and_normalize_config(&json!({"url": bad, "token": "t"}), None)
                    .is_err(),
                "expected invalid url: {bad}"
            );
        }

        let redacted = driver.redact_config(&json!({
            "url": "https://alice:SUPER_PW@notify.example.com/app",
            "token": "tok-1"
        }));
        assert!(!redacted.to_string().contains("SUPER_PW"));
        assert!(!redacted.to_string().contains("tok-1"));
        assert_eq!(redacted["has_token"], true);
    }
}
