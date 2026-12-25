use crate::mask_proxy_url;

const SECRET_KV_KEYS: &[&str] = &[
    "encoding_aes_key",
    "callback_token",
    "webhook_secret",
    "context_token",
    "client_secret",
    "refresh_token",
    "notify_token",
    "access_token",
    "torrent_pass",
    "webhook_key",
    "corp_secret",
    "corpsecret",
    "bot_secret",
    "app_secret",
    "secret_key",
    "bot_token",
    "downhash",
    "api_key",
    "passkey",
    "authkey",
    "password",
    "aes_key",
    "rsskey",
    "aeskey",
    "secret",
    "token",
    "sign",
    "key",
];

const URL_SCHEMES: &[&str] = &[
    "https://",
    "http://",
    "socks5h://",
    "socks5://",
    "socks4a://",
    "socks4://",
    "wss://",
    "ws://",
];

/// Redacts credentials, bot tokens, bearer tokens, secret query/kv/JSON pairs,
/// and proxy passwords (with or without URL scheme) from notification text.
pub fn redact_notification_text(input: &str) -> String {
    let step1 = redact_url_credentials(input);
    let step2 = redact_bare_credentials(&step1);
    let step3 = redact_telegram_bot_urls(&step2);
    let step4 = redact_basic_auth_headers(&step3);
    let step5 = redact_bearer_tokens(&step4);
    redact_kv_secrets(&step5)
}

fn is_url_boundary(b: u8) -> bool {
    b <= b' '
        || matches!(
            b,
            b'"' | b'\'' | b'<' | b'>' | b')' | b']' | b'}' | b',' | b';'
        )
}

fn is_bare_cred_boundary(b: u8) -> bool {
    is_url_boundary(b) || b == b'='
}

fn is_value_boundary(b: u8) -> bool {
    b <= b' '
        || matches!(
            b,
            b'&' | b'#' | b'"' | b'\'' | b',' | b';' | b')' | b']' | b'}'
        )
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn starts_with_ignore_ascii_case(haystack: &[u8], needle: &str) -> bool {
    let nb = needle.as_bytes();
    haystack.len() >= nb.len() && haystack[..nb.len()].eq_ignore_ascii_case(nb)
}

fn redact_url_credentials(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut copy_from = 0;

    while i < bytes.len() {
        let Some(scheme) = URL_SCHEMES
            .iter()
            .find(|scheme| starts_with_ignore_ascii_case(&bytes[i..], scheme))
        else {
            i += 1;
            continue;
        };

        if i > 0 && is_word_byte(bytes[i - 1]) {
            i += 1;
            continue;
        }

        let mut end = i + scheme.len();
        while end < bytes.len() && !is_url_boundary(bytes[end]) {
            end += 1;
        }
        let url = &input[i..end];
        let masked = mask_proxy_url(url);
        if masked != url {
            out.push_str(&input[copy_from..i]);
            out.push_str(&masked);
            copy_from = end;
        }
        i = end;
    }

    out.push_str(&input[copy_from..]);
    out
}

fn redact_bare_credentials(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut copy_from = 0;

    while i < bytes.len() {
        if is_bare_cred_boundary(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && !is_bare_cred_boundary(bytes[i]) {
            i += 1;
        }
        let token = &input[start..i];
        if should_mask_bare_credential(token) {
            let masked = mask_proxy_url(token);
            if masked != token {
                out.push_str(&input[copy_from..start]);
                out.push_str(&masked);
                copy_from = i;
            }
        }
    }

    out.push_str(&input[copy_from..]);
    out
}

fn should_mask_bare_credential(token: &str) -> bool {
    if token.contains("://")
        || !token.contains('@')
        || starts_with_ignore_ascii_case(token.as_bytes(), "mailto:")
    {
        return false;
    }
    let Some(authority) = token.split(['/', '?', '#']).next() else {
        return false;
    };
    let Some((userinfo, host)) = authority.rsplit_once('@') else {
        return false;
    };
    let Some((user, pass)) = userinfo.split_once(':') else {
        return false;
    };
    !user.is_empty() && !pass.is_empty() && pass != "***" && looks_like_host(host)
}

fn looks_like_host(host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    let valid_chars = host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'));
    valid_chars
        && (host.contains('.') || host.contains(':') || host.eq_ignore_ascii_case("localhost"))
}

fn redact_telegram_bot_urls(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut copy_from = 0;

    while i < bytes.len() {
        let scheme_len = if starts_with_ignore_ascii_case(&bytes[i..], "https://") {
            8
        } else if starts_with_ignore_ascii_case(&bytes[i..], "http://") {
            7
        } else {
            i += 1;
            continue;
        };

        if i > 0 && is_word_byte(bytes[i - 1]) {
            i += 1;
            continue;
        }

        let mut end = i + scheme_len;
        while end < bytes.len()
            && !is_url_boundary(bytes[end])
            && bytes[end] != b'?'
            && bytes[end] != b'#'
        {
            end += 1;
        }

        if let Some(rewritten) = redact_single_telegram_url(&input[i..end], scheme_len) {
            out.push_str(&input[copy_from..i]);
            out.push_str(&rewritten);
            copy_from = end;
        }
        i = end;
    }

    out.push_str(&input[copy_from..]);
    out
}

fn redact_single_telegram_url(url: &str, scheme_len: usize) -> Option<String> {
    let after_scheme = url.get(scheme_len..)?;
    let path_start = after_scheme.find('/')?;
    let authority = &after_scheme[..path_start];
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, rest)| rest);
    let host = host_port.split_once(':').map_or(host_port, |(h, _)| h);
    let is_telegram_host = host.eq_ignore_ascii_case("api.telegram.org");

    let path = &after_scheme[path_start..];
    let mut changed = false;
    let mut prev_seg = "";
    let mut rebuilt = String::with_capacity(url.len());
    rebuilt.push_str(&url[..scheme_len + path_start]);

    for seg in path.split('/') {
        if !seg.is_empty() || !rebuilt.ends_with('/') {
            if !rebuilt.ends_with('/') {
                rebuilt.push('/');
            }
            if is_telegram_bot_segment(seg, prev_seg, is_telegram_host) {
                rebuilt.push_str(&seg[..3]);
                rebuilt.push_str("[REDACTED]");
                changed = true;
            } else {
                rebuilt.push_str(seg);
            }
        }
        prev_seg = seg;
    }

    if path.ends_with('/') && !rebuilt.ends_with('/') {
        rebuilt.push('/');
    }

    changed.then_some(rebuilt)
}

fn is_telegram_bot_segment(seg: &str, prev_seg: &str, is_telegram_host: bool) -> bool {
    if seg.len() <= 3 || !starts_with_ignore_ascii_case(seg.as_bytes(), "bot") {
        return false;
    }
    let token = &seg[3..];
    if is_telegram_host || token.contains(':') || token.as_bytes()[0].is_ascii_digit() {
        return true;
    }
    prev_seg.eq_ignore_ascii_case("file")
        && token
            .bytes()
            .any(|b| b.is_ascii_digit() || b.is_ascii_uppercase() || b == b'_' || b == b'-')
}

/// Scans a possibly quoted secret value starting at `start`.
/// Returns `(inner_start, inner_end, next_pos)` so surrounding quotes are preserved.
fn scan_secret_value(bytes: &[u8], start: usize) -> Option<(usize, usize, usize)> {
    if start >= bytes.len() {
        return None;
    }
    if bytes[start] == b'\\' && bytes.get(start + 1) == Some(&b'"') {
        let inner = start + 2;
        let mut j = inner;
        while j < bytes.len() {
            if bytes[j] == b'\\' {
                if bytes.get(j + 1) == Some(&b'"') {
                    return Some((inner, j, j + 2));
                }
                j = (j + 2).min(bytes.len());
                continue;
            }
            j += 1;
        }
        return Some((inner, bytes.len(), bytes.len()));
    }
    if matches!(bytes[start], b'"' | b'\'') {
        let quote = bytes[start];
        let inner = start + 1;
        let mut j = inner;
        while j < bytes.len() {
            if bytes[j] == b'\\' && j + 1 < bytes.len() {
                j += 2;
                continue;
            }
            if bytes[j] == quote {
                return Some((inner, j, j + 1));
            }
            j += 1;
        }
        return Some((inner, bytes.len(), bytes.len()));
    }
    let mut j = start;
    while j < bytes.len() && !is_value_boundary(bytes[j]) {
        j += 1;
    }
    (j > start).then_some((start, j, j))
}

fn redact_basic_auth_headers(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut copy_from = 0;

    while i < bytes.len() {
        let is_prefix_ok = i == 0 || !is_word_byte(bytes[i - 1]);
        if is_prefix_ok && starts_with_ignore_ascii_case(&bytes[i..], "authorization") {
            let mut pos = i + 13;
            while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
                pos += 1;
            }
            if bytes.get(pos) == Some(&b':') {
                pos += 1;
                while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
                    pos += 1;
                }
                if starts_with_ignore_ascii_case(&bytes[pos..], "basic") {
                    let mut ws_end = pos + 5;
                    while ws_end < bytes.len() && matches!(bytes[ws_end], b' ' | b'\t') {
                        ws_end += 1;
                    }
                    if ws_end > pos + 5
                        && let Some((val_start, val_end, next_pos)) =
                            scan_secret_value(bytes, ws_end)
                        && val_end > val_start
                    {
                        out.push_str(&input[copy_from..val_start]);
                        out.push_str("[REDACTED]");
                        copy_from = val_end;
                        i = next_pos;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }

    out.push_str(&input[copy_from..]);
    out
}

fn redact_bearer_tokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut copy_from = 0;

    while i < bytes.len() {
        let is_prefix_ok = i == 0 || !is_word_byte(bytes[i - 1]);
        if is_prefix_ok && starts_with_ignore_ascii_case(&bytes[i..], "bearer") {
            let mut ws_end = i + 6;
            while ws_end < bytes.len() && matches!(bytes[ws_end], b' ' | b'\t') {
                ws_end += 1;
            }
            if ws_end > i + 6
                && let Some((val_start, val_end, next_pos)) = scan_secret_value(bytes, ws_end)
                && val_end > val_start
            {
                out.push_str(&input[copy_from..val_start]);
                out.push_str("[REDACTED]");
                copy_from = val_end;
                i = next_pos;
                continue;
            }
        }
        i += 1;
    }

    out.push_str(&input[copy_from..]);
    out
}

fn match_kv_secret_value_start(bytes: &[u8], pos: usize) -> Option<usize> {
    let quote: Option<&[u8]> = if starts_with_ignore_ascii_case(&bytes[pos..], r#"\""#) {
        Some(br#"\""#)
    } else if matches!(bytes.get(pos), Some(b'"' | b'\'')) {
        Some(&bytes[pos..pos + 1])
    } else {
        None
    };

    if quote.is_none() && pos > 0 && is_word_byte(bytes[pos - 1]) {
        return None;
    }

    let key_start = pos + quote.map_or(0, |q| q.len());
    let key = SECRET_KV_KEYS
        .iter()
        .find(|k| starts_with_ignore_ascii_case(&bytes[key_start..], k))?;
    let mut sep_pos = key_start + key.len();

    if let Some(q) = quote {
        if bytes.get(sep_pos..sep_pos + q.len()) != Some(q) {
            return None;
        }
        sep_pos += q.len();
    }

    while sep_pos < bytes.len() && matches!(bytes[sep_pos], b' ' | b'\t') {
        sep_pos += 1;
    }
    let sep = *bytes.get(sep_pos)?;
    if sep != b'=' && sep != b':' {
        return None;
    }
    let mut val_start = sep_pos + 1;
    while val_start < bytes.len() && matches!(bytes[val_start], b' ' | b'\t') {
        val_start += 1;
    }
    Some(val_start)
}

fn redact_kv_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut copy_from = 0;

    while i < bytes.len() {
        if let Some(val_start) = match_kv_secret_value_start(bytes, i)
            && let Some((inner_start, inner_end, next_pos)) = scan_secret_value(bytes, val_start)
            && inner_end > inner_start
        {
            out.push_str(&input[copy_from..inner_start]);
            out.push_str("[REDACTED]");
            copy_from = inner_end;
            i = next_pos;
            continue;
        }
        i += 1;
    }

    out.push_str(&input[copy_from..]);
    out
}
