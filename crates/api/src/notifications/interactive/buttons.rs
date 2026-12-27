//! Stage-scoped opaque callback tokens for Telegram/interactive inline buttons.

use uuid::Uuid;

pub(super) const EXPIRED_BUTTON_REPLY: &str = "这个按钮已过期，请使用最新消息中的按钮。";
pub(super) const MAX_CALLBACK_BYTES: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ParsedCallback<'a> {
    Select { token: &'a str, index: usize },
    ActionSubscribe { token: &'a str },
    ActionDownload { token: &'a str },
    Download { token: &'a str, index: usize },
}

pub(super) fn mint_token() -> String {
    Uuid::new_v4().simple().to_string()
}

pub(super) fn select_callback(token: &str, index: usize) -> String {
    let data = format!("sel:{token}:{index}");
    debug_assert!(!data.is_empty() && data.len() <= MAX_CALLBACK_BYTES);
    data
}

pub(super) fn action_subscribe_callback(token: &str) -> String {
    let data = format!("act:{token}:sub");
    debug_assert!(!data.is_empty() && data.len() <= MAX_CALLBACK_BYTES);
    data
}

pub(super) fn action_download_callback(token: &str) -> String {
    let data = format!("act:{token}:dl");
    debug_assert!(!data.is_empty() && data.len() <= MAX_CALLBACK_BYTES);
    data
}

pub(super) fn download_callback(token: &str, index: usize) -> String {
    let data = format!("dl:{token}:{index}");
    debug_assert!(!data.is_empty() && data.len() <= MAX_CALLBACK_BYTES);
    data
}

fn is_valid_token(token: &str) -> bool {
    !token.is_empty() && token.len() <= 36 && token.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Strictly parse only the current token-scoped callback format.
/// Legacy tokenless values (`sel:1`, `act:sub`, `act:dl`, `dl:1`) return `None`.
pub(super) fn parse_callback(data: &str) -> Option<ParsedCallback<'_>> {
    if data.is_empty() || data.len() > MAX_CALLBACK_BYTES {
        return None;
    }
    let mut parts = data.split(':');
    let kind = parts.next()?;
    let token = parts.next()?;
    let arg = parts.next()?;
    if parts.next().is_some() || !is_valid_token(token) {
        return None;
    }
    match kind {
        "sel" => {
            let index = arg.parse::<usize>().ok()?;
            (index > 0).then_some(ParsedCallback::Select { token, index })
        }
        "act" => match arg {
            "sub" => Some(ParsedCallback::ActionSubscribe { token }),
            "dl" => Some(ParsedCallback::ActionDownload { token }),
            _ => None,
        },
        "dl" => {
            let index = arg.parse::<usize>().ok()?;
            (index > 0).then_some(ParsedCallback::Download { token, index })
        }
        _ => None,
    }
}
