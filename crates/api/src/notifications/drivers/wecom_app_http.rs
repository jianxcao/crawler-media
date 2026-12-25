//! HTTP transport, multipart image upload, UTF-8 text chunking, and error classification
//! for the Enterprise WeChat (`wecom_app`) self-built application driver.

use std::io::ErrorKind;
use std::net::SocketAddr;
use std::time::Duration;

use domain::redact_notification_text;
use serde_json::{Value, json};

use super::telegram_http::{CONNECT_TIMEOUT, RESOLVE_TIMEOUT, SEND_TIMEOUT, parse_proxy};
use super::telegram_text::format_outbound_text;
use super::url_guard::build_guarded_agent;
use super::wecom_app::WecomAppConfig;
use crate::notifications::driver::{DeliveryOutcome, PosterImage};

pub(super) const WECOM_MAX_TEXT_BYTES: usize = 2048;
pub(super) const WECOM_MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const MAX_MPNEWS_TITLE_BYTES: usize = 128;
const MAX_MPNEWS_DIGEST_BYTES: usize = 512;
const MAX_RESPONSE_BYTES: u64 = 2 * 1024 * 1024;
const DEFAULT_EXPIRES_IN_SECS: u64 = 7200;

pub(super) enum MediaUploadResult {
    Uploaded(String),
    TokenExpired(String),
    Failed(String),
}

pub(super) enum SendAttempt {
    Outcome(DeliveryOutcome),
    TokenExpired(String),
}

pub(super) fn build_wecom_agent(
    cfg: &WecomAppConfig,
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

pub(super) fn fetch_access_token_sync(
    cfg: &WecomAppConfig,
    self_listen: Option<SocketAddr>,
) -> Result<(String, u64), DeliveryOutcome> {
    let agent = build_wecom_agent(cfg, SEND_TIMEOUT, self_listen).map_err(|reason| {
        DeliveryOutcome::Permanent {
            reason,
            auth_invalid: false,
        }
    })?;
    let mut url =
        url::Url::parse(&format!("{}/cgi-bin/gettoken", cfg.api_base_url)).map_err(|err| {
            DeliveryOutcome::Permanent {
                reason: redact_wecom(
                    &format!("invalid api_base_url: {err}"),
                    &cfg.app_secret,
                    None,
                ),
                auth_invalid: false,
            }
        })?;
    url.query_pairs_mut()
        .append_pair("corpid", &cfg.corp_id)
        .append_pair("corpsecret", &cfg.app_secret);

    let mut response = agent.get(url.as_str()).call().map_err(|err| {
        // gettoken is pre-dispatch and idempotent; never trap a transient timeout as Unknown.
        match classify_ureq_error(err, &cfg.app_secret, None) {
            DeliveryOutcome::Unknown { reason } => DeliveryOutcome::Retryable {
                retry_after_ms: None,
                reason,
            },
            other => other,
        }
    })?;
    let status = response.status().as_u16();
    let body_text = read_response_text(&mut response);
    if !(200..300).contains(&status) {
        return Err(classify_http_status(
            status,
            &body_text,
            &cfg.app_secret,
            None,
        ));
    }
    let val: Value =
        serde_json::from_str(&body_text).map_err(|err| DeliveryOutcome::Retryable {
            retry_after_ms: None,
            reason: redact_wecom(
                &format!("invalid gettoken JSON: {err}"),
                &cfg.app_secret,
                None,
            ),
        })?;
    let errcode = val.get("errcode").and_then(Value::as_i64).unwrap_or(0);
    if errcode != 0 {
        return Err(classify_wecom_errcode(errcode, &val, &cfg.app_secret, None));
    }
    let token = val
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| DeliveryOutcome::Permanent {
            reason: "wecom gettoken response missing access_token".to_string(),
            auth_invalid: true,
        })?;
    let expires_in = val
        .get("expires_in")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_EXPIRES_IN_SECS);
    Ok((token, expires_in))
}

pub(super) fn upload_image_sync(
    agent: &ureq::Agent,
    cfg: &WecomAppConfig,
    access_token: &str,
    poster: &PosterImage,
) -> MediaUploadResult {
    if poster.bytes.is_empty() || poster.bytes.len() > WECOM_MAX_IMAGE_BYTES {
        return MediaUploadResult::Failed("poster size out of WeCom 10 MiB limit".to_string());
    }
    if !is_supported_poster_format(poster) {
        return MediaUploadResult::Failed("poster format must be JPEG or PNG".to_string());
    }
    let url = match build_token_url(
        &cfg.api_base_url,
        "/cgi-bin/media/upload",
        access_token,
        &[("type", "image")],
    ) {
        Ok(u) => u,
        Err(reason) => return MediaUploadResult::Failed(reason),
    };
    let (content_type, body) = build_multipart_media(poster);
    let resp = agent
        .post(&url)
        .header("Content-Type", content_type)
        .send(body);
    let mut response = match resp {
        Ok(r) => r,
        Err(err) => {
            return MediaUploadResult::Failed(redact_wecom(
                &err.to_string(),
                &cfg.app_secret,
                Some(access_token),
            ));
        }
    };
    let status = response.status().as_u16();
    let body_text = read_response_text(&mut response);
    if !(200..300).contains(&status) {
        return MediaUploadResult::Failed(format!("media/upload HTTP {status}"));
    }
    let Ok(val) = serde_json::from_str::<Value>(&body_text) else {
        return MediaUploadResult::Failed("media/upload returned invalid JSON".to_string());
    };
    let errcode = val.get("errcode").and_then(Value::as_i64).unwrap_or(0);
    if is_token_expired_code(errcode) {
        return MediaUploadResult::TokenExpired(format_errcode_reason(
            errcode,
            &val,
            &cfg.app_secret,
            Some(access_token),
        ));
    }
    if errcode != 0 {
        return MediaUploadResult::Failed(format_errcode_reason(
            errcode,
            &val,
            &cfg.app_secret,
            Some(access_token),
        ));
    }
    match val
        .get("media_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(id) => MediaUploadResult::Uploaded(id.to_string()),
        None => MediaUploadResult::Failed("media/upload response missing media_id".to_string()),
    }
}

pub(super) fn send_message_json_sync(
    agent: &ureq::Agent,
    cfg: &WecomAppConfig,
    access_token: &str,
    payload: &Value,
) -> SendAttempt {
    let url = match build_token_url(
        &cfg.api_base_url,
        "/cgi-bin/message/send",
        access_token,
        &[],
    ) {
        Ok(u) => u,
        Err(reason) => {
            return SendAttempt::Outcome(DeliveryOutcome::Permanent {
                reason,
                auth_invalid: false,
            });
        }
    };
    let mut response = match agent
        .post(&url)
        .header("Content-Type", "application/json")
        .send(payload.to_string())
    {
        Ok(r) => r,
        Err(err) => {
            return SendAttempt::Outcome(classify_ureq_error(
                err,
                &cfg.app_secret,
                Some(access_token),
            ));
        }
    };
    let status = response.status().as_u16();
    let body_text = read_response_text(&mut response);
    if !(200..300).contains(&status) {
        return SendAttempt::Outcome(classify_http_status(
            status,
            &body_text,
            &cfg.app_secret,
            Some(access_token),
        ));
    }
    let val: Value = match serde_json::from_str(&body_text) {
        Ok(v) => v,
        Err(err) => {
            return SendAttempt::Outcome(DeliveryOutcome::Unknown {
                reason: redact_wecom(
                    &format!("invalid message/send JSON: {err}"),
                    &cfg.app_secret,
                    Some(access_token),
                ),
            });
        }
    };
    let errcode = val.get("errcode").and_then(Value::as_i64).unwrap_or(0);
    if is_token_expired_code(errcode) {
        return SendAttempt::TokenExpired(format_errcode_reason(
            errcode,
            &val,
            &cfg.app_secret,
            Some(access_token),
        ));
    }
    if errcode != 0 {
        return SendAttempt::Outcome(classify_wecom_errcode(
            errcode,
            &val,
            &cfg.app_secret,
            Some(access_token),
        ));
    }
    if let Some(reason) = find_invalid_recipient(&val) {
        return SendAttempt::Outcome(DeliveryOutcome::Permanent {
            reason,
            auth_invalid: false,
        });
    }
    SendAttempt::Outcome(DeliveryOutcome::Delivered)
}

pub(super) fn build_mpnews_payload(
    to_user: &str,
    agent_id: i64,
    title: &str,
    body: &str,
    deep_link: Option<&str>,
    thumb_media_id: &str,
) -> Value {
    let safe_title = truncate_utf8_bytes(title.trim(), MAX_MPNEWS_TITLE_BYTES);
    let display_title = if safe_title.is_empty() {
        "通知"
    } else {
        safe_title
    };
    let raw_body = format_outbound_text("", body, deep_link);
    let full_body = if raw_body.is_empty() {
        display_title.to_string()
    } else {
        raw_body
    };
    let digest = truncate_utf8_bytes(&full_body, MAX_MPNEWS_DIGEST_BYTES);
    let html_content = text_to_html(&full_body);
    let mut article = json!({
        "title": display_title,
        "thumb_media_id": thumb_media_id,
        "digest": digest,
        "content": html_content,
    });
    if let Some(link) = deep_link
        .map(str::trim)
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
    {
        article["content_source_url"] = Value::String(link.to_string());
    }
    json!({
        "touser": to_user,
        "msgtype": "mpnews",
        "agentid": agent_id,
        "mpnews": { "articles": [article] },
        "safe": 0,
    })
}

pub(super) fn build_text_payload(to_user: &str, agent_id: i64, chunk: &str) -> Value {
    json!({
        "touser": to_user,
        "msgtype": "text",
        "agentid": agent_id,
        "text": { "content": chunk },
        "safe": 0,
    })
}

/// Splits text into chunks each at most `max_bytes` UTF-8 bytes without breaking multibyte characters.
pub(super) fn split_message_utf8(text: &str, max_bytes: usize) -> Vec<String> {
    if text.is_empty() || max_bytes == 0 {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut remaining = text.trim_start_matches('\n');
    while !remaining.is_empty() {
        if remaining.len() <= max_bytes {
            if !remaining.trim().is_empty() {
                chunks.push(remaining.to_string());
            }
            break;
        }
        let mut hard_end = remaining.floor_char_boundary(max_bytes);
        if hard_end == 0 {
            hard_end = remaining
                .chars()
                .next()
                .map_or(remaining.len(), char::len_utf8);
        }
        let window = &remaining[..hard_end];
        let (chunk_end, next_start) = if let Some(pos) = window.rfind("\n\n")
            && pos > 0
        {
            (pos, pos + 2)
        } else if let Some(pos) = window.rfind('\n')
            && pos > 0
        {
            (pos, pos + 1)
        } else {
            (hard_end, hard_end)
        };
        let chunk = &remaining[..chunk_end];
        if !chunk.trim().is_empty() {
            chunks.push(chunk.to_string());
        }
        remaining = remaining[next_start..].trim_start_matches('\n');
    }
    chunks
}

pub(super) fn format_text_for_send(title: &str, body: &str, deep_link: Option<&str>) -> String {
    format_outbound_text(title, body, deep_link)
}

pub(super) fn is_token_expired_code(errcode: i64) -> bool {
    matches!(errcode, 40014 | 41001 | 42001)
}

fn find_invalid_recipient(val: &Value) -> Option<String> {
    const FIELDS: &[&str] = &[
        "invaliduser",
        "unlicenseduser",
        "invalidparty",
        "invalidtag",
    ];
    let mut details = Vec::new();
    for field in FIELDS {
        if let Some(s) = val
            .get(*field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            details.push(format!("{field}={s}"));
        }
    }
    if details.is_empty() {
        None
    } else {
        Some(format!("wecom rejected recipient: {}", details.join(", ")))
    }
}

fn classify_wecom_errcode(
    errcode: i64,
    val: &Value,
    app_secret: &str,
    access_token: Option<&str>,
) -> DeliveryOutcome {
    let reason = format_errcode_reason(errcode, val, app_secret, access_token);
    match errcode {
        -1 | 45009 | 45011 => DeliveryOutcome::Retryable {
            retry_after_ms: None,
            reason,
        },
        40001 | 40013 => DeliveryOutcome::Permanent {
            reason,
            auth_invalid: true,
        },
        40003 | 81013 => DeliveryOutcome::Permanent {
            reason,
            auth_invalid: false,
        },
        _ => DeliveryOutcome::Permanent {
            reason,
            auth_invalid: false,
        },
    }
}

fn classify_http_status(
    status: u16,
    body_text: &str,
    app_secret: &str,
    access_token: Option<&str>,
) -> DeliveryOutcome {
    let truncated_body = truncate_utf8_bytes(body_text, 512);
    let snippet = redact_wecom(
        &format!("wecom HTTP {status}: {truncated_body}"),
        app_secret,
        access_token,
    );
    match status {
        429 => DeliveryOutcome::Retryable {
            retry_after_ms: None,
            reason: snippet,
        },
        401 | 403 => DeliveryOutcome::Permanent {
            reason: snippet,
            auth_invalid: true,
        },
        400..=499 => DeliveryOutcome::Permanent {
            reason: snippet,
            auth_invalid: false,
        },
        _ => DeliveryOutcome::Retryable {
            retry_after_ms: None,
            reason: snippet,
        },
    }
}

fn classify_ureq_error(
    err: ureq::Error,
    app_secret: &str,
    access_token: Option<&str>,
) -> DeliveryOutcome {
    let reason = redact_wecom(&err.to_string(), app_secret, access_token);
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

pub(super) fn format_errcode_reason(
    errcode: i64,
    val: &Value,
    app_secret: &str,
    access_token: Option<&str>,
) -> String {
    let errmsg = val
        .get("errmsg")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown error");
    redact_wecom(
        &format!("wecom errcode {errcode}: {errmsg}"),
        app_secret,
        access_token,
    )
}

pub(super) fn redact_wecom(raw: &str, app_secret: &str, access_token: Option<&str>) -> String {
    let mut out = if app_secret.is_empty() {
        raw.to_string()
    } else {
        raw.replace(app_secret, "[REDACTED]")
    };
    if let Some(tok) = access_token.filter(|t| !t.is_empty()) {
        out = out.replace(tok, "[REDACTED]");
    }
    redact_notification_text(&out)
}

pub(super) fn build_token_url(
    base: &str,
    path: &str,
    access_token: &str,
    extra: &[(&str, &str)],
) -> Result<String, String> {
    let mut url =
        url::Url::parse(&format!("{base}{path}")).map_err(|err| format!("invalid URL: {err}"))?;
    {
        let mut qp = url.query_pairs_mut();
        qp.append_pair("access_token", access_token);
        for (k, v) in extra {
            qp.append_pair(k, v);
        }
    }
    Ok(url.to_string())
}

fn build_multipart_media(poster: &PosterImage) -> (String, Vec<u8>) {
    let boundary = format!("----cmwc{}", uuid::Uuid::new_v4().simple());
    let filename: String = poster
        .filename
        .chars()
        .filter(|ch| !matches!(ch, '\r' | '\n' | '"' | '\\'))
        .collect();
    let safe_filename = if filename.trim().is_empty() {
        "poster.jpg"
    } else {
        filename.trim()
    };
    let ct: String = poster
        .content_type
        .chars()
        .filter(|ch| !matches!(ch, '\r' | '\n'))
        .collect();
    let safe_ct = if ct.trim().is_empty() {
        "application/octet-stream"
    } else {
        ct.trim()
    };
    let mut body = Vec::with_capacity(poster.bytes.len() + 256);
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"media\"; filename=\"{safe_filename}\"\r\n\
             Content-Type: {safe_ct}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(&poster.bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

fn is_supported_poster_format(poster: &PosterImage) -> bool {
    let bytes = &poster.bytes;
    let is_jpeg = bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF;
    let is_png = bytes.len() >= 8 && bytes[..8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    is_jpeg || is_png
}

pub(super) fn read_response_text(response: &mut ureq::http::Response<ureq::Body>) -> String {
    response
        .body_mut()
        .with_config()
        .limit(MAX_RESPONSE_BYTES)
        .read_to_string()
        .unwrap_or_default()
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    &s[..s.floor_char_boundary(max_bytes)]
}

fn text_to_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 32);
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\n' => out.push_str("<br/>"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_message_utf8_trims_leading_newlines_and_skips_blank_chunks() {
        assert_eq!(split_message_utf8("\n\nhello", 10), vec!["hello"]);
        assert_eq!(split_message_utf8("aaaa\n\nbbbb", 5), vec!["aaaa", "bbbb"]);
        assert_eq!(
            split_message_utf8("aaaa\n\n\n\nbbbb", 6),
            vec!["aaaa", "bbbb"]
        );
        assert!(split_message_utf8("\n\n  \n\n", 10).is_empty());
    }

    #[test]
    fn classify_ureq_permission_denied_is_permanent_and_direct_disables_proxy() {
        let err = ureq::Error::Io(std::io::Error::new(
            ErrorKind::PermissionDenied,
            "169.254.169.254 is blocked",
        ));
        assert!(matches!(
            classify_ureq_error(err, "sec", None),
            DeliveryOutcome::Permanent {
                auth_invalid: false,
                ..
            }
        ));
        let cfg = WecomAppConfig {
            corp_id: "c".into(),
            agent_id: 1,
            app_secret: "s".into(),
            to_user: "@all".into(),
            api_base_url: "https://qyapi.weixin.qq.com".into(),
            proxy_mode: "direct".into(),
            custom_proxy_url: None,
        };
        let agent = build_wecom_agent(&cfg, Duration::from_secs(5), None).unwrap();
        assert!(agent.config().proxy().is_none());
    }
}
