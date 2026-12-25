//! UTF-16 message sizing, splitting, formatting, and multipart helpers for Telegram Bot API.

use serde_json::{Value, json};

use crate::notifications::driver::{OutboundButton, PosterImage};

pub const TELEGRAM_MAX_MESSAGE_UTF16: usize = 4096;
pub const TELEGRAM_MAX_CAPTION_UTF16: usize = 1024;

/// Counts UTF-16 code units, matching Telegram Bot API message/caption limits.
pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Splits text into chunks each fitting within `max_utf16` UTF-16 code units.
///
/// Prefers paragraph breaks (`\n\n`), then line breaks (`\n`), and finally hard
/// character boundaries. Never splits a UTF-8 sequence or UTF-16 surrogate pair.
pub fn split_message_utf16(text: &str, max_utf16: usize) -> Vec<String> {
    if text.is_empty() || max_utf16 == 0 {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut remaining = text.trim_start_matches('\n');

    while !remaining.is_empty() {
        if utf16_len(remaining) <= max_utf16 {
            if !remaining.trim().is_empty() {
                chunks.push(remaining.to_string());
            }
            break;
        }
        let hard_end = utf16_prefix_byte_end(remaining, max_utf16);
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

fn utf16_prefix_byte_end(s: &str, max_utf16: usize) -> usize {
    let mut units = 0usize;
    let mut end = 0usize;
    for (idx, ch) in s.char_indices() {
        let ch_units = ch.len_utf16();
        if units + ch_units > max_utf16 {
            if idx == 0 {
                // Guarantee progress even if max_utf16 == 1 and first char is a surrogate pair.
                return ch.len_utf8();
            }
            return idx;
        }
        units += ch_units;
        end = idx + ch.len_utf8();
    }
    end
}

/// Formats a notification title, body, and optional deep link as plain text.
pub fn format_outbound_text(title: &str, body: &str, deep_link: Option<&str>) -> String {
    let mut parts = Vec::with_capacity(3);
    let title = title.trim();
    if !title.is_empty() {
        parts.push(title);
    }
    let body = body.trim();
    if !body.is_empty() {
        parts.push(body);
    }
    if let Some(link) = deep_link.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(link);
    }
    parts.join("\n\n")
}

/// Builds Telegram `reply_markup` JSON for inline keyboard buttons.
pub fn build_inline_keyboard_json(buttons: &[Vec<OutboundButton>]) -> Option<Value> {
    let rows: Vec<Vec<Value>> = buttons
        .iter()
        .filter(|row| !row.is_empty())
        .map(|row| {
            row.iter()
                .map(|btn| {
                    json!({
                        "text": btn.label,
                        "callback_data": btn.callback_data,
                    })
                })
                .collect()
        })
        .collect();
    if rows.is_empty() {
        None
    } else {
        Some(json!({ "inline_keyboard": rows }))
    }
}

/// Builds an RFC 7578 `multipart/form-data` payload for Telegram `sendPhoto`.
///
/// Returns `(content_type_header, body_bytes)`.
pub fn build_multipart_photo(
    chat_id: &str,
    thread_id: Option<&str>,
    caption: &str,
    photo: &PosterImage,
    reply_markup_json: Option<&str>,
) -> (String, Vec<u8>) {
    let boundary = format!("----cmtg{}", uuid::Uuid::new_v4().simple());
    let mut body = Vec::with_capacity(photo.bytes.len() + caption.len() + 512);

    push_text_part(&mut body, &boundary, "chat_id", chat_id);
    if let Some(tid) = thread_id.map(str::trim).filter(|s| !s.is_empty()) {
        push_text_part(&mut body, &boundary, "message_thread_id", tid);
    }
    if !caption.is_empty() {
        push_text_part(&mut body, &boundary, "caption", caption);
    }
    if let Some(markup) = reply_markup_json.filter(|s| !s.is_empty()) {
        push_text_part(&mut body, &boundary, "reply_markup", markup);
    }

    let safe_filename = sanitize_header_token(&photo.filename, "poster.jpg");
    let safe_content_type = sanitize_header_value(&photo.content_type, "application/octet-stream");
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"photo\"; filename=\"{safe_filename}\"\r\n\
             Content-Type: {safe_content_type}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(&photo.bytes);
    body.extend_from_slice(b"\r\n");
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    (format!("multipart/form-data; boundary={boundary}"), body)
}

fn push_text_part(buf: &mut Vec<u8>, boundary: &str, name: &str, value: &str) {
    buf.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    buf.extend_from_slice(
        format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
    );
    buf.extend_from_slice(value.as_bytes());
    buf.extend_from_slice(b"\r\n");
}

fn sanitize_header_token(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|ch| !matches!(ch, '\r' | '\n' | '"' | '\\'))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn sanitize_header_value(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|ch| !matches!(ch, '\r' | '\n'))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_outbound_text_joins_non_empty_sections() {
        assert_eq!(
            format_outbound_text("Title", "Body", Some("/media/1")),
            "Title\n\nBody\n\n/media/1"
        );
        assert_eq!(format_outbound_text("Title", "", None), "Title");
        assert_eq!(format_outbound_text("", "  Body  ", Some("  ")), "Body");
    }

    #[test]
    fn split_message_utf16_handles_surrogate_edge_without_looping() {
        assert!(split_message_utf16("", 10).is_empty());
        assert!(split_message_utf16("hello", 0).is_empty());
        assert_eq!(split_message_utf16("a🎬b", 1), vec!["a", "🎬", "b"]);
    }

    #[test]
    fn split_message_utf16_trims_leading_newlines_and_skips_blank_chunks() {
        assert_eq!(split_message_utf16("\n\nhello", 10), vec!["hello"]);
        assert_eq!(split_message_utf16("aaaa\n\nbbbb", 5), vec!["aaaa", "bbbb"]);
        assert_eq!(
            split_message_utf16("aaaa\n\n\n\nbbbb", 6),
            vec!["aaaa", "bbbb"]
        );
        assert!(split_message_utf16("\n\n  \n\n", 10).is_empty());
    }

    #[test]
    fn inline_keyboard_skips_empty_rows() {
        assert!(build_inline_keyboard_json(&[]).is_none());
        assert!(build_inline_keyboard_json(&[vec![]]).is_none());
        let val = build_inline_keyboard_json(&[
            vec![],
            vec![OutboundButton {
                label: "Open".into(),
                callback_data: "open:1".into(),
            }],
        ])
        .unwrap();
        assert_eq!(
            val,
            json!({"inline_keyboard": [[{"text": "Open", "callback_data": "open:1"}]]})
        );
    }
}
