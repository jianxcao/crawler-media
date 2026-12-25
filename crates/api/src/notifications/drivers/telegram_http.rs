//! Outbound HTTP client, multipart/JSON sending, and error classification for Telegram.

use std::io::ErrorKind;
use std::net::SocketAddr;
use std::time::Duration;

use domain::redact_notification_text;
use serde_json::{Map, Value, json};

use super::telegram::TelegramConfig;
use super::telegram_text::{
    TELEGRAM_MAX_CAPTION_UTF16, TELEGRAM_MAX_MESSAGE_UTF16, build_multipart_photo,
    format_outbound_text, split_message_utf16, utf16_len,
};
use super::url_guard::build_guarded_agent;
use crate::notifications::driver::{DeliveryOutcome, PosterImage};

pub(super) const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
pub(super) const SEND_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const LONG_POLL_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RETRY_AFTER_SECS: u64 = 60;
const MAX_RESPONSE_BYTES: u64 = 2 * 1024 * 1024;

pub(super) fn parse_proxy(raw: &str) -> Result<ureq::Proxy, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("proxy URL must not be empty".to_string());
    }
    let remote_dns = if let Some(stripped) = trimmed.strip_prefix("socks5://") {
        format!("socks5h://{stripped}")
    } else {
        trimmed.to_string()
    };
    let parsed = url::Url::parse(&remote_dns)
        .map_err(|err| redact_notification_text(&format!("invalid proxy URL: {err}")))?;
    if !matches!(
        parsed.scheme(),
        "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
    ) {
        return Err(redact_notification_text(&format!(
            "unsupported proxy scheme '{}'",
            parsed.scheme()
        )));
    }
    ureq::Proxy::new(&remote_dns)
        .map_err(|err| redact_notification_text(&format!("invalid proxy URL: {err}")))
}

pub(super) fn build_telegram_agent(
    cfg: &TelegramConfig,
    global_timeout: Duration,
    self_listen: Option<SocketAddr>,
) -> Result<ureq::Agent, String> {
    let mut builder = ureq::Agent::config_builder()
        .max_redirects(0)
        .user_agent(crate::user_agent::active_user_agent())
        .timeout_resolve(Some(RESOLVE_TIMEOUT))
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(global_timeout))
        .http_status_as_error(false);

    let proxy_url = match cfg.proxy_mode.as_str() {
        "custom" => cfg.custom_proxy_url.clone(),
        "direct" => None,
        _ => crate::http_agent::current_proxy(),
    };
    if let Some(raw) = proxy_url.filter(|u| !u.trim().is_empty()) {
        let proxy = parse_proxy(&raw)?;
        builder = builder.proxy(Some(proxy));
    } else {
        builder = builder.proxy(None);
    }
    Ok(build_guarded_agent(builder.build(), self_listen, true))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn send_sync(
    cfg: &TelegramConfig,
    self_listen: Option<SocketAddr>,
    chat_id: &str,
    thread_id: Option<&str>,
    title: &str,
    body: &str,
    deep_link: Option<&str>,
    poster: Option<&PosterImage>,
    reply_markup: Option<&Value>,
) -> DeliveryOutcome {
    let full_text = format_outbound_text(title, body, deep_link);
    let agent = match build_telegram_agent(cfg, SEND_TIMEOUT, self_listen) {
        Ok(agent) => agent,
        Err(reason) => {
            return DeliveryOutcome::Permanent {
                reason,
                auth_invalid: false,
            };
        }
    };
    let reply_markup_str = reply_markup.map(Value::to_string);

    if let Some(photo) = poster
        && utf16_len(&full_text) <= TELEGRAM_MAX_CAPTION_UTF16
    {
        match send_photo(
            &agent,
            cfg,
            chat_id,
            thread_id,
            &full_text,
            photo,
            reply_markup_str.as_deref(),
        ) {
            PhotoSendResult::Outcome(DeliveryOutcome::Delivered) => {
                return DeliveryOutcome::Delivered;
            }
            PhotoSendResult::FallbackText(reason) => {
                tracing::warn!(
                    reason = %reason,
                    "telegram sendPhoto rejected with HTTP 400; falling back to sendMessage"
                );
            }
            PhotoSendResult::Outcome(other) => return other,
        }
    }

    send_text_chunks(&agent, cfg, chat_id, thread_id, &full_text, reply_markup)
}

enum PhotoSendResult {
    Outcome(DeliveryOutcome),
    FallbackText(String),
}

fn send_photo(
    agent: &ureq::Agent,
    cfg: &TelegramConfig,
    chat_id: &str,
    thread_id: Option<&str>,
    caption: &str,
    photo: &PosterImage,
    reply_markup_json: Option<&str>,
) -> PhotoSendResult {
    let (content_type, body) =
        build_multipart_photo(chat_id, thread_id, caption, photo, reply_markup_json);
    let url = cfg.endpoint("sendPhoto");
    let resp = agent
        .post(&url)
        .header("Content-Type", content_type)
        .send(body);
    match resp {
        Ok(mut response) => {
            let status = response.status().as_u16();
            let body_text = read_response_text(&mut response);
            let is_bad_request = status == 400
                || ((200..300).contains(&status)
                    && serde_json::from_str::<Value>(&body_text)
                        .ok()
                        .is_some_and(|v| {
                            v.get("ok").and_then(Value::as_bool) == Some(false)
                                && v.get("error_code").and_then(Value::as_u64) == Some(400)
                        }));
            if is_bad_request {
                return PhotoSendResult::FallbackText(extract_error_reason(
                    400,
                    &body_text,
                    &cfg.bot_token,
                ));
            }
            PhotoSendResult::Outcome(classify_http_response(status, &body_text, &cfg.bot_token))
        }
        Err(err) => PhotoSendResult::Outcome(classify_ureq_error(err, &cfg.bot_token)),
    }
}

fn send_text_chunks(
    agent: &ureq::Agent,
    cfg: &TelegramConfig,
    chat_id: &str,
    thread_id: Option<&str>,
    full_text: &str,
    reply_markup: Option<&Value>,
) -> DeliveryOutcome {
    let chunks = split_message_utf16(full_text, TELEGRAM_MAX_MESSAGE_UTF16);
    if chunks.is_empty() {
        return DeliveryOutcome::Permanent {
            reason: "telegram message text is empty".to_string(),
            auth_invalid: false,
        };
    }
    let url = cfg.endpoint("sendMessage");
    let total = chunks.len();
    for (idx, chunk) in chunks.into_iter().enumerate() {
        let mut payload = Map::new();
        payload.insert("chat_id".to_string(), Value::String(chat_id.to_string()));
        payload.insert("text".to_string(), Value::String(chunk));
        if let Some(tid) = thread_id {
            let val = tid
                .parse::<i64>()
                .map(Value::from)
                .unwrap_or_else(|_| Value::String(tid.to_string()));
            payload.insert("message_thread_id".to_string(), val);
        }
        if idx + 1 == total
            && let Some(markup) = reply_markup
        {
            payload.insert("reply_markup".to_string(), markup.clone());
        }
        let outcome = post_json_for_outcome(agent, &url, &Value::Object(payload), &cfg.bot_token);
        match outcome {
            DeliveryOutcome::Delivered => {}
            DeliveryOutcome::Permanent {
                reason,
                auth_invalid: true,
            } => {
                return DeliveryOutcome::Permanent {
                    reason,
                    auth_invalid: true,
                };
            }
            other if idx > 0 => {
                let reason = match other {
                    DeliveryOutcome::Retryable { reason, .. }
                    | DeliveryOutcome::Permanent { reason, .. }
                    | DeliveryOutcome::Unknown { reason } => reason,
                    DeliveryOutcome::Delivered => unreachable!(),
                };
                return DeliveryOutcome::Unknown {
                    reason: format!(
                        "chunk {}/{total} failed after prior chunks delivered: {reason}",
                        idx + 1
                    ),
                };
            }
            other => return other,
        }
    }
    DeliveryOutcome::Delivered
}

fn post_json_for_outcome(
    agent: &ureq::Agent,
    url: &str,
    payload: &Value,
    bot_token: &str,
) -> DeliveryOutcome {
    match agent
        .post(url)
        .header("Content-Type", "application/json")
        .send(payload.to_string())
    {
        Ok(mut response) => {
            let status = response.status().as_u16();
            let body_text = read_response_text(&mut response);
            classify_http_response(status, &body_text, bot_token)
        }
        Err(err) => classify_ureq_error(err, bot_token),
    }
}

pub(super) fn read_response_text(response: &mut ureq::http::Response<ureq::Body>) -> String {
    response
        .body_mut()
        .with_config()
        .limit(MAX_RESPONSE_BYTES)
        .read_to_string()
        .unwrap_or_default()
}

pub(super) fn redact_with_token(raw: &str, bot_token: &str) -> String {
    let scrubbed = if bot_token.is_empty() {
        raw.to_string()
    } else {
        raw.replace(bot_token, "[REDACTED]")
    };
    redact_notification_text(&scrubbed)
}

pub(super) fn extract_error_reason(status: u16, body_text: &str, bot_token: &str) -> String {
    let desc = serde_json::from_str::<Value>(body_text)
        .ok()
        .and_then(|v| {
            v.get("description")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .filter(|s| !s.trim().is_empty());
    let raw = match desc {
        Some(d) => format!("telegram HTTP {status}: {d}"),
        None => format!("telegram HTTP {status}"),
    };
    redact_with_token(&raw, bot_token)
}

pub(super) fn extract_retry_after_ms(body_text: &str) -> Option<u64> {
    let parsed = serde_json::from_str::<Value>(body_text).ok()?;
    let secs = parsed
        .get("parameters")
        .and_then(|p| p.get("retry_after"))
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.ceil() as u64)))?;
    Some(secs.min(MAX_RETRY_AFTER_SECS) * 1000)
}

fn classify_http_response(status: u16, body_text: &str, bot_token: &str) -> DeliveryOutcome {
    if (200..300).contains(&status) {
        if let Ok(val) = serde_json::from_str::<Value>(body_text)
            && val.get("ok").and_then(Value::as_bool) == Some(false)
        {
            let err_code = val
                .get("error_code")
                .and_then(Value::as_u64)
                .unwrap_or(status as u64) as u16;
            return classify_http_error(err_code, body_text, bot_token);
        }
        return DeliveryOutcome::Delivered;
    }
    classify_http_error(status, body_text, bot_token)
}

fn classify_http_error(status: u16, body_text: &str, bot_token: &str) -> DeliveryOutcome {
    let reason = extract_error_reason(status, body_text, bot_token);
    match status {
        429 => DeliveryOutcome::Retryable {
            retry_after_ms: extract_retry_after_ms(body_text),
            reason,
        },
        401 | 404 => DeliveryOutcome::Permanent {
            reason,
            auth_invalid: true,
        },
        400 | 403 => DeliveryOutcome::Permanent {
            reason,
            auth_invalid: false,
        },
        _ => DeliveryOutcome::Retryable {
            retry_after_ms: None,
            reason,
        },
    }
}

pub(super) fn classify_ureq_error(err: ureq::Error, bot_token: &str) -> DeliveryOutcome {
    let reason = redact_with_token(&err.to_string(), bot_token);
    match err {
        ureq::Error::Timeout(ureq::Timeout::Resolve | ureq::Timeout::Connect) => {
            DeliveryOutcome::Retryable {
                retry_after_ms: None,
                reason,
            }
        }
        ureq::Error::Timeout(_) => DeliveryOutcome::Unknown { reason },
        ureq::Error::Io(io_err) => match io_err.kind() {
            ErrorKind::PermissionDenied => DeliveryOutcome::Permanent {
                reason,
                auth_invalid: false,
            },
            ErrorKind::TimedOut | ErrorKind::UnexpectedEof => DeliveryOutcome::Unknown { reason },
            _ => DeliveryOutcome::Retryable {
                retry_after_ms: None,
                reason,
            },
        },
        ureq::Error::HostNotFound
        | ureq::Error::ConnectionFailed
        | ureq::Error::InvalidProxyUrl => DeliveryOutcome::Retryable {
            retry_after_ms: None,
            reason,
        },
        _ => {
            let lower = reason.to_ascii_lowercase();
            if lower.contains("timed out")
                || lower.contains("timeout")
                || lower.contains("unexpected eof")
            {
                DeliveryOutcome::Unknown { reason }
            } else {
                DeliveryOutcome::Retryable {
                    retry_after_ms: None,
                    reason,
                }
            }
        }
    }
}

pub(super) fn default_telegram_commands_payload() -> Value {
    json!({
        "commands": [
            { "command": "subs", "description": "查看活跃订阅" },
            { "command": "jobs", "description": "查看最近任务" },
            { "command": "checkin", "description": "触发已启用站点签到" },
            { "command": "search", "description": "搜索影片并订阅或下载" },
            { "command": "help", "description": "查看帮助与交互说明" }
        ]
    })
}

pub(super) fn sync_bot_commands_sync(
    cfg: &TelegramConfig,
    self_listen: Option<SocketAddr>,
) -> Result<(), String> {
    let agent = build_telegram_agent(cfg, SEND_TIMEOUT, self_listen)?;
    let url = cfg.endpoint("setMyCommands");
    let payload = default_telegram_commands_payload();
    let mut response = agent
        .post(&url)
        .header("Content-Type", "application/json")
        .send(payload.to_string())
        .map_err(|err| redact_with_token(&format!("setMyCommands error: {err}"), &cfg.bot_token))?;
    let status = response.status().as_u16();
    let body_text = read_response_text(&mut response);
    if !(200..300).contains(&status) {
        return Err(extract_error_reason(status, &body_text, &cfg.bot_token));
    }
    let val: Value = serde_json::from_str(&body_text).map_err(|err| {
        redact_with_token(
            &format!("setMyCommands invalid JSON: {err}"),
            &cfg.bot_token,
        )
    })?;
    if val.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(())
    } else {
        Err(extract_error_reason(status, &body_text, &cfg.bot_token))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_ureq_permission_denied_is_permanent_and_direct_disables_proxy() {
        let err = ureq::Error::Io(std::io::Error::new(
            ErrorKind::PermissionDenied,
            "169.254.169.254 is blocked",
        ));
        assert!(matches!(
            classify_ureq_error(err, "123:tok"),
            DeliveryOutcome::Permanent {
                auth_invalid: false,
                ..
            }
        ));
        let cfg = TelegramConfig {
            api_base_url: "https://api.telegram.org".into(),
            bot_token: "123:tok".into(),
            proxy_mode: "direct".into(),
            custom_proxy_url: None,
        };
        let agent = build_telegram_agent(&cfg, Duration::from_secs(5), None).unwrap();
        assert!(agent.config().proxy().is_none());
    }
}
