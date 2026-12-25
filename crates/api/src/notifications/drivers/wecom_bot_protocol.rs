//! Pure protocol builders, parsers, UTF-8 chunking, MD5, and error helpers
//! for the Enterprise WeChat Smart Bot long-connection (`wecom_bot`) driver.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use domain::{NotificationChannelId, redact_notification_text};
use serde_json::{Value, json};

use super::telegram_text::format_outbound_text;
use crate::notifications::driver::{DeliveryOutcome, InboundMessage};

pub const DEFAULT_WS_URL: &str = "wss://openws.work.weixin.qq.com";
pub const WECOM_BOT_MAX_MARKDOWN_BYTES: usize = 4000;
pub const WECOM_BOT_UPLOAD_CHUNK_BYTES: usize = 512 * 1024;
pub const WECOM_BOT_UPLOAD_CHUNK_ATTEMPTS: usize = 3;
pub const WECOM_BOT_MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
pub const DEFAULT_ACK_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
pub const SHUTDOWN_CLOSE_BUDGET: Duration = Duration::from_secs(5);
pub const RECONNECT_BACKOFF_SECS: &[u64] = &[1, 2, 5, 10, 30, 60];

pub(super) fn new_req_id(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4())
}

/// Parses `group:<id>`, `user:<id>`, or bare `<id>` into `(chatid, chat_type)`.
/// `chat_type = 1` for private chat, `chat_type = 2` for group chat.
pub(super) fn parse_target(raw: &str) -> Option<(String, u8)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(id) = trimmed.strip_prefix("group:") {
        let id = id.trim();
        return (!id.is_empty()).then(|| (id.to_string(), 2));
    }
    if let Some(id) = trimmed.strip_prefix("user:") {
        let id = id.trim();
        return (!id.is_empty()).then(|| (id.to_string(), 1));
    }
    Some((trimmed.to_string(), 1))
}

pub(super) fn format_markdown_for_send(title: &str, body: &str, deep_link: Option<&str>) -> String {
    format_outbound_text(title, body, deep_link)
}

/// Splits Markdown text into chunks each at most `max_bytes` UTF-8 bytes
/// without breaking multibyte characters. Prefers paragraph then line breaks.
pub(super) fn split_markdown_utf8(text: &str, max_bytes: usize) -> Vec<String> {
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
            hard_end = remaining.chars().next().map_or(0, char::len_utf8);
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

pub(super) fn build_subscribe_frame(bot_id: &str, secret: &str) -> (String, Value) {
    let req_id = new_req_id("aibot_subscribe");
    let frame = json!({
        "cmd": "aibot_subscribe",
        "headers": { "req_id": req_id },
        "body": {
            "bot_id": bot_id,
            "secret": secret,
        }
    });
    (req_id, frame)
}

pub(super) fn build_ping_frame() -> (String, Value) {
    let req_id = new_req_id("ping");
    let frame = json!({
        "cmd": "ping",
        "headers": { "req_id": req_id }
    });
    (req_id, frame)
}

pub(super) fn build_markdown_frame(chat_id: &str, chat_type: u8, content: &str) -> (String, Value) {
    let req_id = new_req_id("aibot_send_msg");
    let frame = json!({
        "cmd": "aibot_send_msg",
        "headers": { "req_id": req_id },
        "body": {
            "chatid": chat_id,
            "chat_type": chat_type,
            "msgtype": "markdown",
            "markdown": { "content": content }
        }
    });
    (req_id, frame)
}

pub(super) fn build_image_frame(chat_id: &str, chat_type: u8, media_id: &str) -> (String, Value) {
    let req_id = new_req_id("aibot_send_msg");
    let frame = json!({
        "cmd": "aibot_send_msg",
        "headers": { "req_id": req_id },
        "body": {
            "chatid": chat_id,
            "chat_type": chat_type,
            "msgtype": "image",
            "image": { "media_id": media_id }
        }
    });
    (req_id, frame)
}

pub(super) fn build_upload_init_frame(
    filename: &str,
    total_size: usize,
    total_chunks: usize,
    md5: &str,
) -> (String, Value) {
    let req_id = new_req_id("aibot_upload_media_init");
    let frame = json!({
        "cmd": "aibot_upload_media_init",
        "headers": { "req_id": req_id },
        "body": {
            "type": "image",
            "filename": filename,
            "total_size": total_size,
            "total_chunks": total_chunks,
            "md5": md5,
        }
    });
    (req_id, frame)
}

pub(super) fn build_upload_chunk_frame(
    upload_id: &str,
    chunk_index: usize,
    base64_data: &str,
) -> (String, Value) {
    let req_id = new_req_id("aibot_upload_media_chunk");
    let frame = json!({
        "cmd": "aibot_upload_media_chunk",
        "headers": { "req_id": req_id },
        "body": {
            "upload_id": upload_id,
            "chunk_index": chunk_index,
            "base64_data": base64_data,
        }
    });
    (req_id, frame)
}

pub(super) fn build_upload_finish_frame(upload_id: &str) -> (String, Value) {
    let req_id = new_req_id("aibot_upload_media_finish");
    let frame = json!({
        "cmd": "aibot_upload_media_finish",
        "headers": { "req_id": req_id },
        "body": { "upload_id": upload_id }
    });
    (req_id, frame)
}

pub(super) fn frame_req_id(frame: &Value) -> Option<&str> {
    frame
        .get("headers")
        .and_then(|h| h.get("req_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

pub(super) fn frame_errcode(frame: &Value) -> i64 {
    frame
        .get("errcode")
        .or_else(|| frame.get("body").and_then(|b| b.get("errcode")))
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

pub(super) fn frame_errmsg(frame: &Value) -> &str {
    frame
        .get("errmsg")
        .or_else(|| frame.get("body").and_then(|b| b.get("errmsg")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown error")
}

pub(super) fn frame_body_str(frame: &Value, key: &str) -> Option<String> {
    frame
        .get("body")
        .and_then(|b| b.get(key))
        .or_else(|| frame.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub(super) fn is_auth_invalid_errcode(code: i64) -> bool {
    matches!(code, 40001 | 40013 | 40014 | 42001 | 93004)
}

pub(super) fn classify_errcode(code: i64, frame: &Value, secret: &str) -> DeliveryOutcome {
    let reason = redact_wecom_bot(
        &format!("wecom_bot errcode {code}: {}", frame_errmsg(frame)),
        secret,
    );
    if is_auth_invalid_errcode(code) {
        return DeliveryOutcome::Permanent {
            reason,
            auth_invalid: true,
        };
    }
    if matches!(code, -1 | 45009 | 45011) {
        return DeliveryOutcome::Retryable {
            retry_after_ms: None,
            reason,
        };
    }
    DeliveryOutcome::Permanent {
        reason,
        auth_invalid: false,
    }
}

pub(super) fn redact_wecom_bot(raw: &str, secret: &str) -> String {
    let replaced = if secret.is_empty() {
        raw.to_string()
    } else {
        raw.replace(secret, "[REDACTED]")
    };
    redact_notification_text(&replaced)
}

pub(super) fn parse_inbound_message(
    channel_id: NotificationChannelId,
    frame: &Value,
) -> Option<(InboundMessage, (String, u8))> {
    let cmd = frame.get("cmd").and_then(Value::as_str).unwrap_or_default();
    let body = frame.get("body")?;
    let is_callback = cmd == "aibot_msg_callback"
        || (body.get("from").is_some()
            && (body.get("text").is_some() || body.get("msgid").is_some()));
    if !is_callback {
        return None;
    }
    let platform_user_id = body
        .get("from")
        .and_then(|f| f.get("userid"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();

    let raw_chatid = body
        .get("chatid")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let chat_type = resolve_inbound_chat_type(body, raw_chatid.is_some());
    let (target_id, chat_id) = if chat_type == 2 {
        let gid = raw_chatid.unwrap_or(&platform_user_id);
        (gid.to_string(), format!("group:{gid}"))
    } else {
        (platform_user_id.clone(), format!("user:{platform_user_id}"))
    };

    let message_id = body
        .get("msgid")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| frame_req_id(frame).map(str::to_string))
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let text = body
        .get("text")
        .and_then(|t| t.get("content"))
        .or_else(|| body.get("content"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let received_at_ms = body
        .get("create_time")
        .and_then(Value::as_i64)
        .map(|ts| {
            if ts < 10_000_000_000 {
                ts.saturating_mul(1000)
            } else {
                ts
            }
        })
        .unwrap_or_else(now_epoch_ms);

    let inbound = InboundMessage {
        channel_id,
        message_id,
        platform_user_id,
        chat_id,
        thread_id: None,
        display_name: None,
        text,
        callback: None,
        received_at_ms,
    };
    Some((inbound, (target_id, chat_type)))
}

fn resolve_inbound_chat_type(body: &Value, has_chatid: bool) -> u8 {
    if let Some(num) = body.get("chat_type").and_then(Value::as_u64) {
        return if num == 2 { 2 } else { 1 };
    }
    if let Some(kind) = body.get("chattype").and_then(Value::as_str) {
        return match kind.trim().to_ascii_lowercase().as_str() {
            "group" => 2,
            "single" | "private" => 1,
            _ if has_chatid => 2,
            _ => 1,
        };
    }
    if has_chatid { 2 } else { 1 }
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Computes lowercase hex RFC 1321 MD5 digest for chunked media upload init.
pub(super) fn md5_hex(data: &[u8]) -> String {
    const SHIFTS: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = data.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x6745_2301;
    let mut b0: u32 = 0xefcd_ab89;
    let mut c0: u32 = 0x98ba_dcfe;
    let mut d0: u32 = 0x1032_5476;

    for chunk in padded.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            let off = i * 4;
            *word =
                u32::from_le_bytes([chunk[off], chunk[off + 1], chunk[off + 2], chunk[off + 3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let temp = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(temp.rotate_left(SHIFTS[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut digest = [0u8; 16];
    digest[0..4].copy_from_slice(&a0.to_le_bytes());
    digest[4..8].copy_from_slice(&b0.to_le_bytes());
    digest[8..12].copy_from_slice(&c0.to_le_bytes());
    digest[12..16].copy_from_slice(&d0.to_le_bytes());
    let mut hex = String::with_capacity(32);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_matches_rfc1321_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"a"), "0cc175b9c0f1b6a831c399e269772661");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
        assert_eq!(
            md5_hex(b"abcdefghijklmnopqrstuvwxyz"),
            "c3fcd3d76192e4007dfb496cca67e13b"
        );
    }

    #[test]
    fn split_markdown_respects_utf8_byte_limit() {
        let input = format!("{}\n\n{}", "你".repeat(1200), "好".repeat(1200));
        let chunks = split_markdown_utf8(&input, WECOM_BOT_MAX_MARKDOWN_BYTES);
        assert_eq!(chunks.len(), 2);
        assert!(
            chunks
                .iter()
                .all(|c| c.len() <= WECOM_BOT_MAX_MARKDOWN_BYTES)
        );
    }

    #[test]
    fn split_markdown_trims_leading_newlines_and_skips_blank_chunks() {
        assert_eq!(split_markdown_utf8("\n\nhello", 10), vec!["hello"]);
        assert_eq!(split_markdown_utf8("aaaa\n\nbbbb", 5), vec!["aaaa", "bbbb"]);
        assert_eq!(
            split_markdown_utf8("aaaa\n\n\n\nbbbb", 6),
            vec!["aaaa", "bbbb"]
        );
        assert!(split_markdown_utf8("\n\n  \n\n", 10).is_empty());
    }

    #[test]
    fn parse_target_supports_prefixes() {
        assert_eq!(parse_target("group:ops"), Some(("ops".to_string(), 2)));
        assert_eq!(parse_target("user:alice"), Some(("alice".to_string(), 1)));
        assert_eq!(parse_target("bob"), Some(("bob".to_string(), 1)));
        assert_eq!(parse_target("  "), None);
    }
}
