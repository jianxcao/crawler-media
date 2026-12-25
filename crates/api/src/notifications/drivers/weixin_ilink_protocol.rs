//! Direct-connect HTTP protocol helpers, AES-128-ECB media encryption,
//! UTF-8 chunking, and inbound parsing for Personal WeChat iLink (`weixin_ilink`).

use std::net::SocketAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use domain::{NotificationChannelId, redact_notification_text};
use serde_json::{Value, json};

use super::telegram_http::{CONNECT_TIMEOUT, RESOLVE_TIMEOUT, SEND_TIMEOUT, read_response_text};
use super::telegram_text::format_outbound_text;
use super::url_guard::{build_guarded_agent, is_public_url};
use super::weixin_ilink_media::{UploadImageOutcome, upload_image_to_cdn};
use crate::notifications::driver::{DeliveryOutcome, InboundMessage, PosterImage};

pub const DEFAULT_BASE_URL: &str = "https://ilinkai.weixin.qq.com";
pub const DEFAULT_CDN_BASE_URL: &str = "https://novac2c.cdn.weixin.qq.com/c2c";
pub const ILINK_APP_ID: &str = "bot";
pub const CHANNEL_VERSION: &str = "1.0.2";
pub const BOT_AGENT: &str = "crawler-media/1.0.2";
pub const STALE_TOKEN_ERRCODE: i64 = -14;
pub const MAX_MESSAGE_CHARS: usize = 3800;
pub const DEFAULT_POLL_TIMEOUT: Duration = Duration::from_secs(10);
pub const ACTIVATION_PROMPT: &str =
    "微信已绑定，请先在手机微信向机器人发送任意一条消息激活会话后，即可接收主动通知";

const QR_BOT_TYPE: &str = "3";
const MAX_LOCAL_TOKENS: usize = 10;

pub(super) struct ParsedInbound {
    pub(super) inbound: InboundMessage,
    pub(super) from_user_id: String,
    pub(super) context_token: Option<String>,
}

pub(super) enum PollUpdatesOutcome {
    Batch {
        messages: Vec<ParsedInbound>,
        next_cursor: Option<String>,
    },
    Timeout,
    Stale(String),
    Retry(String),
}

pub(super) enum QrPollOutcome {
    Payload(Value),
    Wait,
    Retry(String),
}

/// Builds a direct `ureq::Agent` with NO proxy (domestic WeChat gateway must never
/// be routed through system/overseas proxy), no redirect following, and `http_status_as_error(false)`.
pub(super) fn build_direct_agent(
    global_timeout: Duration,
    self_listen: Option<SocketAddr>,
    allow_private: bool,
) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .user_agent(BOT_AGENT)
        .timeout_resolve(Some(RESOLVE_TIMEOUT))
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(global_timeout))
        .http_status_as_error(false)
        .build();
    build_guarded_agent(config, self_listen, allow_private)
}

pub(super) fn build_no_redirect_direct_agent(
    global_timeout: Duration,
    self_listen: Option<SocketAddr>,
    allow_private: bool,
) -> ureq::Agent {
    build_direct_agent(global_timeout, self_listen, allow_private)
}

pub(super) fn encode_client_version(version: &str) -> u32 {
    let mut parts = version
        .split('.')
        .map(|s| s.parse::<u32>().unwrap_or(0) & 0xFF);
    let major = parts.next().unwrap_or(0);
    let minor = parts.next().unwrap_or(0);
    let patch = parts.next().unwrap_or(0);
    (major << 16) | (minor << 8) | patch
}

pub(super) fn random_wechat_uin() -> String {
    let b = uuid::Uuid::new_v4().into_bytes();
    let uin = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    BASE64_STD.encode(uin.to_string().as_bytes())
}

pub(super) fn build_base_info() -> Value {
    json!({
        "channel_version": CHANNEL_VERSION,
        "bot_agent": BOT_AGENT,
    })
}

pub(super) fn with_base_info(mut body: Value) -> Value {
    if let Some(obj) = body.as_object_mut() {
        obj.insert("base_info".to_string(), build_base_info());
    }
    body
}

pub(super) fn ilink_headers(
    bot_token: Option<&str>,
    include_auth_type: bool,
) -> Vec<(String, String)> {
    let mut headers = vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        ("iLink-App-Id".to_string(), ILINK_APP_ID.to_string()),
        (
            "iLink-App-ClientVersion".to_string(),
            encode_client_version(CHANNEL_VERSION).to_string(),
        ),
        ("X-WECHAT-UIN".to_string(), random_wechat_uin()),
    ];
    if include_auth_type {
        headers.push((
            "AuthorizationType".to_string(),
            "ilink_bot_token".to_string(),
        ));
    }
    if let Some(token) = bot_token.map(str::trim).filter(|s| !s.is_empty()) {
        headers.push(("Authorization".to_string(), format!("Bearer {token}")));
    }
    headers
}

pub(super) fn redact_ilink(raw: &str, bot_token: &str) -> String {
    let scrubbed = if bot_token.is_empty() {
        raw.to_string()
    } else {
        raw.replace(bot_token, "[REDACTED]")
    };
    redact_notification_text(&scrubbed)
}

pub(super) fn extract_errcode(payload: &Value) -> Option<i64> {
    let ret = payload.get("ret").and_then(Value::as_i64);
    if let Some(code) = ret
        && code != 0
    {
        return Some(code);
    }
    let errcode = payload.get("errcode").and_then(Value::as_i64);
    if let Some(code) = errcode
        && code != 0
    {
        return Some(code);
    }
    ret.or(errcode)
}

pub(super) fn extract_errmsg(payload: &Value) -> &str {
    payload
        .get("errmsg")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown error")
}

pub(super) fn is_post_send_ambiguous(err: &ureq::Error) -> bool {
    match err {
        ureq::Error::Timeout(ureq::Timeout::Resolve | ureq::Timeout::Connect) => false,
        ureq::Error::Timeout(_) => true,
        ureq::Error::Io(io_err) => matches!(
            io_err.kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::UnexpectedEof
        ),
        ureq::Error::HostNotFound
        | ureq::Error::ConnectionFailed
        | ureq::Error::InvalidProxyUrl => false,
        _ => {
            let lower = err.to_string().to_ascii_lowercase();
            lower.contains("timed out")
                || lower.contains("timeout")
                || lower.contains("unexpected eof")
        }
    }
}

fn is_timeout_error(err: &ureq::Error) -> bool {
    match err {
        ureq::Error::Timeout(_) => true,
        ureq::Error::Io(io_err) => io_err.kind() == std::io::ErrorKind::TimedOut,
        _ => err.to_string().to_ascii_lowercase().contains("timed out"),
    }
}

pub(super) fn post_json(
    agent: &ureq::Agent,
    url: &str,
    body: Value,
    bot_token: Option<&str>,
    include_auth_type: bool,
) -> Result<(u16, String), ureq::Error> {
    let mut req = agent.post(url);
    for (k, v) in ilink_headers(bot_token, include_auth_type) {
        req = req.header(&k, &v);
    }
    let payload = with_base_info(body);
    let mut resp = req.send_json(&payload)?;
    let status = resp.status().as_u16();
    let text = read_response_text(&mut resp);
    Ok((status, text))
}

/// Splits text into chunks each at most `max_chars` Unicode scalar values (UTF-8 safe).
pub(super) fn split_text_chars(text: &str, max_chars: usize) -> Vec<String> {
    if text.is_empty() || max_chars == 0 {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut remaining = text.trim_start_matches('\n');
    while !remaining.is_empty() {
        let count = remaining.chars().count();
        if count <= max_chars {
            if !remaining.trim().is_empty() {
                chunks.push(remaining.to_string());
            }
            break;
        }
        let hard_end = remaining
            .char_indices()
            .nth(max_chars)
            .map_or(remaining.len(), |(idx, _)| idx);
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

pub(super) fn get_updates_sync(
    base_url: &str,
    bot_token: &str,
    cursor: &str,
    poll_timeout: Duration,
    self_listen: Option<SocketAddr>,
) -> PollUpdatesOutcome {
    let global_timeout = poll_timeout.saturating_add(Duration::from_secs(5));
    let agent = build_direct_agent(global_timeout, self_listen, !is_public_url(base_url));
    let url = format!("{}/ilink/bot/getupdates", base_url.trim_end_matches('/'));
    let (status, text) = match post_json(
        &agent,
        &url,
        json!({ "get_updates_buf": cursor }),
        Some(bot_token),
        true,
    ) {
        Ok(res) => res,
        Err(err) if is_timeout_error(&err) => return PollUpdatesOutcome::Timeout,
        Err(err) => {
            return PollUpdatesOutcome::Retry(redact_ilink(
                &format!("getupdates transport error: {err}"),
                bot_token,
            ));
        }
    };
    if matches!(status, 401 | 403) {
        return PollUpdatesOutcome::Stale(redact_ilink(
            &format!("微信登录凭据已失效（HTTP {status}），请重新扫码绑定"),
            bot_token,
        ));
    }
    if !(200..300).contains(&status) {
        return PollUpdatesOutcome::Retry(redact_ilink(
            &format!("getupdates HTTP {status}: {}", truncate_str(&text, 200)),
            bot_token,
        ));
    }
    let Ok(payload) = serde_json::from_str::<Value>(&text) else {
        return PollUpdatesOutcome::Retry(redact_ilink("getupdates invalid JSON", bot_token));
    };
    if let Some(code) = extract_errcode(&payload)
        && code != 0
    {
        if code == STALE_TOKEN_ERRCODE {
            return PollUpdatesOutcome::Stale(redact_ilink(
                &format!(
                    "微信登录凭据已失效（errcode -14: {}），请重新扫码绑定",
                    extract_errmsg(&payload)
                ),
                bot_token,
            ));
        }
        return PollUpdatesOutcome::Retry(redact_ilink(
            &format!("getupdates errcode {code}: {}", extract_errmsg(&payload)),
            bot_token,
        ));
    }
    let next_cursor = payload
        .get("get_updates_buf")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let messages = parse_inbound_messages_from_payload(&payload);
    PollUpdatesOutcome::Batch {
        messages,
        next_cursor,
    }
}

fn parse_inbound_messages_from_payload(payload: &Value) -> Vec<ParsedInbound> {
    let Some(msgs) = payload.get("msgs").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut parsed = Vec::with_capacity(msgs.len());
    for raw in msgs {
        // message_type == 2 is a bot/self message; skip to avoid loops.
        if raw.get("message_type").and_then(Value::as_i64) == Some(2) {
            continue;
        }
        let Some(from_user_id) = raw
            .get("from_user_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            continue;
        };
        let context_token = raw
            .get("context_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let text = extract_item_text(raw.get("item_list"));
        let message_id = raw
            .get("message_id")
            .and_then(|v| {
                v.as_str()
                    .map(str::to_string)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let received_at_ms = raw
            .get("create_time_ms")
            .and_then(Value::as_i64)
            .or_else(|| {
                raw.get("create_time").and_then(Value::as_i64).map(|ts| {
                    if ts < 10_000_000_000 {
                        ts.saturating_mul(1000)
                    } else {
                        ts
                    }
                })
            })
            .unwrap_or_else(now_epoch_ms);
        let inbound = InboundMessage {
            channel_id: NotificationChannelId::new(), // overwritten by caller
            message_id,
            platform_user_id: from_user_id.clone(),
            chat_id: from_user_id.clone(),
            thread_id: None,
            display_name: None,
            text,
            callback: None,
            received_at_ms,
        };
        parsed.push(ParsedInbound {
            inbound,
            from_user_id,
            context_token,
        });
    }
    parsed
}

fn extract_item_text(item_list: Option<&Value>) -> Option<String> {
    let items = item_list?.as_array()?;
    let mut voice_fallback = None;
    for item in items {
        match item.get("type").and_then(Value::as_i64) {
            Some(1) => {
                if let Some(txt) = item
                    .get("text_item")
                    .and_then(|t| t.get("text"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(txt.to_string());
                }
            }
            Some(3) if voice_fallback.is_none() => {
                voice_fallback = item
                    .get("voice_item")
                    .and_then(|v| v.get("text"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
            _ => {}
        }
    }
    voice_fallback
}

#[allow(clippy::too_many_arguments)]
pub(super) fn send_outbound_sync(
    base_url: &str,
    cdn_base_url: &str,
    self_listen: Option<SocketAddr>,
    bot_token: &str,
    bot_id: &str,
    to_user_id: &str,
    context_token: &str,
    title: &str,
    body: &str,
    deep_link: Option<&str>,
    poster: Option<&PosterImage>,
) -> DeliveryOutcome {
    let agent = build_direct_agent(SEND_TIMEOUT, self_listen, !is_public_url(base_url));
    let full_text = format_outbound_text(title, body, deep_link);
    let mut already_sent_any = false;

    if let Some(image) = poster {
        match try_send_poster(
            &agent,
            base_url,
            cdn_base_url,
            self_listen,
            bot_token,
            bot_id,
            to_user_id,
            context_token,
            &image.bytes,
        ) {
            Some(DeliveryOutcome::Delivered) => already_sent_any = true,
            Some(other) => return other,
            None => {}
        }
    }

    send_text_chunks(
        &agent,
        base_url,
        bot_token,
        bot_id,
        to_user_id,
        context_token,
        &full_text,
        already_sent_any,
    )
}

#[allow(clippy::too_many_arguments)]
fn try_send_poster(
    agent: &ureq::Agent,
    base_url: &str,
    cdn_base_url: &str,
    self_listen: Option<SocketAddr>,
    bot_token: &str,
    bot_id: &str,
    to_user_id: &str,
    context_token: &str,
    image_bytes: &[u8],
) -> Option<DeliveryOutcome> {
    match upload_image_to_cdn(
        agent,
        base_url,
        cdn_base_url,
        self_listen,
        bot_token,
        to_user_id,
        image_bytes,
    ) {
        UploadImageOutcome::Uploaded {
            download_param,
            aes_key_hex,
            cipher_size,
        } => {
            let aes_key_b64 = BASE64_STD.encode(aes_key_hex.as_bytes());
            let item = json!({
                "type": 2,
                "image_item": {
                    "media": {
                        "encrypt_query_param": download_param,
                        "aes_key": aes_key_b64,
                        "encrypt_type": 1,
                    },
                    "mid_size": cipher_size,
                }
            });
            Some(send_message_item(
                agent,
                base_url,
                bot_token,
                bot_id,
                to_user_id,
                context_token,
                item,
            ))
        }
        UploadImageOutcome::Stale(reason) => Some(DeliveryOutcome::Permanent {
            reason,
            auth_invalid: true,
        }),
        UploadImageOutcome::Failed(reason) => {
            tracing::warn!(reason = %reason, "weixin_ilink image upload failed; falling back to text");
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn send_text_chunks(
    agent: &ureq::Agent,
    base_url: &str,
    bot_token: &str,
    bot_id: &str,
    to_user_id: &str,
    context_token: &str,
    full_text: &str,
    already_sent_any: bool,
) -> DeliveryOutcome {
    let chunks = split_text_chars(full_text, MAX_MESSAGE_CHARS);
    if chunks.is_empty() {
        return if already_sent_any {
            DeliveryOutcome::Delivered
        } else {
            DeliveryOutcome::Permanent {
                reason: "empty message content".to_string(),
                auth_invalid: false,
            }
        };
    }

    for (idx, chunk) in chunks.into_iter().enumerate() {
        let item = json!({
            "type": 1,
            "text_item": { "text": chunk }
        });
        let outcome = send_message_item(
            agent,
            base_url,
            bot_token,
            bot_id,
            to_user_id,
            context_token,
            item,
        );
        if outcome != DeliveryOutcome::Delivered {
            if (idx > 0 || already_sent_any)
                && !matches!(
                    outcome,
                    DeliveryOutcome::Permanent {
                        auth_invalid: true,
                        ..
                    }
                )
            {
                let reason = match outcome {
                    DeliveryOutcome::Retryable { reason, .. }
                    | DeliveryOutcome::Permanent { reason, .. }
                    | DeliveryOutcome::Unknown { reason } => reason,
                    DeliveryOutcome::Delivered => String::new(),
                };
                return DeliveryOutcome::Unknown {
                    reason: format!("partial multi-part send failed: {reason}"),
                };
            }
            return outcome;
        }
    }
    DeliveryOutcome::Delivered
}

fn send_message_item(
    agent: &ureq::Agent,
    base_url: &str,
    bot_token: &str,
    bot_id: &str,
    to_user_id: &str,
    context_token: &str,
    item: Value,
) -> DeliveryOutcome {
    let url = format!("{}/ilink/bot/sendmessage", base_url.trim_end_matches('/'));
    let payload = json!({
        "msg": {
            "from_user_id": bot_id,
            "to_user_id": to_user_id,
            "client_id": format!("cm-{}", uuid::Uuid::new_v4()),
            "message_type": 2,
            "message_state": 2,
            "context_token": context_token,
            "item_list": [item],
        }
    });
    let (status, text) = match post_json(agent, &url, payload, Some(bot_token), true) {
        Ok(res) => res,
        Err(err) if super::url_guard::is_ssrf_blocked_error(&err) => {
            return DeliveryOutcome::Permanent {
                reason: redact_ilink(&format!("sendmessage blocked by policy: {err}"), bot_token),
                auth_invalid: false,
            };
        }
        Err(err) if is_post_send_ambiguous(&err) => {
            return DeliveryOutcome::Unknown {
                reason: redact_ilink(&format!("sendmessage ambiguous error: {err}"), bot_token),
            };
        }
        Err(err) => {
            return DeliveryOutcome::Retryable {
                retry_after_ms: None,
                reason: redact_ilink(&format!("sendmessage transport error: {err}"), bot_token),
            };
        }
    };
    classify_send_response(status, &text, bot_token)
}

fn classify_send_response(status: u16, text: &str, bot_token: &str) -> DeliveryOutcome {
    if !(200..300).contains(&status) {
        let reason = redact_ilink(
            &format!("sendmessage HTTP {status}: {}", truncate_str(text, 200)),
            bot_token,
        );
        return if status == 401 || status == 403 {
            DeliveryOutcome::Permanent {
                reason,
                auth_invalid: true,
            }
        } else if status == 429 || status >= 500 {
            DeliveryOutcome::Retryable {
                retry_after_ms: None,
                reason,
            }
        } else {
            DeliveryOutcome::Permanent {
                reason,
                auth_invalid: false,
            }
        };
    }
    let Ok(val) = serde_json::from_str::<Value>(text) else {
        return DeliveryOutcome::Unknown {
            reason: redact_ilink("sendmessage returned non-JSON response", bot_token),
        };
    };
    if let Some(code) = extract_errcode(&val)
        && code != 0
    {
        let reason = redact_ilink(
            &format!("sendmessage errcode {code}: {}", extract_errmsg(&val)),
            bot_token,
        );
        return if code == STALE_TOKEN_ERRCODE {
            DeliveryOutcome::Permanent {
                reason,
                auth_invalid: true,
            }
        } else {
            DeliveryOutcome::Permanent {
                reason,
                auth_invalid: false,
            }
        };
    }
    DeliveryOutcome::Delivered
}

pub(super) fn fetch_qrcode_sync(
    base_url: &str,
    local_tokens: &[String],
    self_listen: Option<SocketAddr>,
) -> Result<(String, String), String> {
    let agent = build_direct_agent(SEND_TIMEOUT, self_listen, !is_public_url(base_url));
    let url = format!(
        "{}/ilink/bot/get_bot_qrcode?bot_type={QR_BOT_TYPE}",
        base_url.trim_end_matches('/')
    );
    let tokens: Vec<&str> = local_tokens
        .iter()
        .take(MAX_LOCAL_TOKENS)
        .map(String::as_str)
        .collect();
    let (status, text) = post_json(
        &agent,
        &url,
        json!({ "local_token_list": tokens }),
        None,
        true,
    )
    .map_err(|err| redact_notification_text(&format!("获取微信二维码失败: {err}")))?;
    if !(200..300).contains(&status) {
        return Err(redact_notification_text(&format!(
            "获取微信二维码失败 HTTP {status}: {}",
            truncate_str(&text, 200)
        )));
    }
    let val: Value =
        serde_json::from_str(&text).map_err(|err| format!("二维码响应 JSON 无效: {err}"))?;
    let qrcode = val
        .get("qrcode")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let qr_content = val
        .get("qrcode_img_content")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    match (qrcode, qr_content) {
        (Some(code), Some(content)) => Ok((code, content)),
        _ => Err("获取微信二维码失败: 服务端未返回二维码内容".to_string()),
    }
}

pub(super) fn poll_qr_status_sync(
    base_url: &str,
    qrcode: &str,
    verify_code: Option<&str>,
    poll_timeout: Duration,
    self_listen: Option<SocketAddr>,
    allow_private: bool,
) -> QrPollOutcome {
    let agent = build_direct_agent(
        poll_timeout.saturating_add(Duration::from_secs(5)),
        self_listen,
        allow_private,
    );
    let Ok(mut url) = url::Url::parse(&format!(
        "{}/ilink/bot/get_qrcode_status",
        base_url.trim_end_matches('/')
    )) else {
        return QrPollOutcome::Wait;
    };
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("qrcode", qrcode);
        if let Some(code) = verify_code.map(str::trim).filter(|s| !s.is_empty()) {
            pairs.append_pair("verify_code", code);
        }
    }
    let mut req = agent.get(url.as_str());
    for (k, v) in ilink_headers(None, false) {
        req = req.header(&k, &v);
    }
    let mut resp = match req.call() {
        Ok(r) => r,
        Err(err) if is_timeout_error(&err) => return QrPollOutcome::Wait,
        Err(err) => {
            return QrPollOutcome::Retry(redact_notification_text(&format!(
                "get_qrcode_status transport error: {err}"
            )));
        }
    };
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return QrPollOutcome::Retry(format!("get_qrcode_status HTTP {status}"));
    }
    let text = read_response_text(&mut resp);
    match serde_json::from_str::<Value>(&text) {
        Ok(val) => QrPollOutcome::Payload(val),
        Err(err) => QrPollOutcome::Retry(format!("get_qrcode_status invalid JSON: {err}")),
    }
}

fn truncate_str(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
