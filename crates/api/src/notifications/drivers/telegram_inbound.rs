//! Long-polling `getUpdates` inbound loop and update normalization for Telegram.

use std::net::SocketAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use domain::{NotificationChannelId, NotificationChannelStatus};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::telegram::{DEFAULT_POLL_TIMEOUT_SECS, TelegramConfig};
use super::telegram_http::{
    LONG_POLL_TIMEOUT, SEND_TIMEOUT, build_telegram_agent, classify_ureq_error,
    extract_error_reason, extract_retry_after_ms, read_response_text, redact_with_token,
    sync_bot_commands_sync,
};
use super::url_guard::next_poll_backoff;
use crate::notifications::driver::{
    DeliveryOutcome, InboundCallback, InboundContext, InboundMessage,
};

const POLL_ERROR_BACKOFF: Duration = Duration::from_secs(1);

enum PollResult {
    Updates(Vec<Value>),
    AuthInvalid(String),
    Retry {
        after: Option<Duration>,
        reason: String,
    },
    Timeout,
}

pub(super) async fn run_inbound_loop(
    ctx: InboundContext,
    channel_id: NotificationChannelId,
    initial_state: Value,
    cfg: TelegramConfig,
    poll_timeout_secs: u64,
    cancel: CancellationToken,
) {
    let mut current_state = if initial_state.is_object() {
        initial_state
    } else {
        json!({})
    };
    let mut offset = current_state
        .get("update_offset")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let poll_global_timeout = if poll_timeout_secs == DEFAULT_POLL_TIMEOUT_SECS {
        LONG_POLL_TIMEOUT
    } else {
        Duration::from_secs(poll_timeout_secs.saturating_add(5))
    };
    let mut consecutive_errors: u32 = 0;

    let cmd_cfg = cfg.clone();
    let cmd_listen = ctx.self_listen;
    let cmd_task =
        tokio::task::spawn_blocking(move || sync_bot_commands_sync(&cmd_cfg, cmd_listen));
    match tokio::select! {
        _ = cancel.cancelled() => return,
        joined = cmd_task => joined,
    } {
        Ok(Ok(())) => {
            tracing::info!(channel_id = %channel_id, "telegram bot commands menu synced");
        }
        Ok(Err(reason)) => {
            tracing::warn!(channel_id = %channel_id, reason = %reason, "telegram setMyCommands failed; continuing inbound polling");
        }
        Err(err) => {
            tracing::warn!(channel_id = %channel_id, error = %err, "telegram setMyCommands task panicked; continuing inbound polling");
        }
    }

    loop {
        if cancel.is_cancelled() {
            break;
        }
        let poll_cfg = cfg.clone();
        let poll_listen = ctx.self_listen;
        let poll_task = tokio::task::spawn_blocking(move || {
            poll_updates_sync(
                &poll_cfg,
                poll_listen,
                offset,
                poll_timeout_secs,
                poll_global_timeout,
            )
        });
        let result = tokio::select! {
            _ = cancel.cancelled() => break,
            joined = poll_task => match joined {
                Ok(res) => res,
                Err(_) => break,
            }
        };
        if cancel.is_cancelled() {
            break;
        }
        match result {
            PollResult::Timeout => {
                consecutive_errors = 0;
                continue;
            }
            PollResult::AuthInvalid(reason) => {
                (ctx.on_status_change)(channel_id, NotificationChannelStatus::Stale, Some(reason));
                break;
            }
            PollResult::Retry { after, reason } => {
                let backoff = after
                    .unwrap_or_else(|| next_poll_backoff(consecutive_errors))
                    .max(POLL_ERROR_BACKOFF);
                consecutive_errors = consecutive_errors.saturating_add(1);
                tracing::warn!(channel_id = %channel_id, backoff_secs = backoff.as_secs(), reason = %reason, "telegram getUpdates failed; retrying");
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(backoff) => {}
                }
            }
            PollResult::Updates(updates) => {
                consecutive_errors = 0;
                if let Some(next_offset) =
                    dispatch_update_batch(&ctx, channel_id, &cfg, updates, &cancel).await
                    && !cancel.is_cancelled()
                    && next_offset > offset
                {
                    offset = next_offset;
                    if let Some(obj) = current_state.as_object_mut() {
                        obj.insert("update_offset".to_string(), Value::from(offset));
                    }
                    (ctx.on_state_update)(channel_id, current_state.clone());
                }
            }
        }
    }
}

async fn dispatch_update_batch(
    ctx: &InboundContext,
    channel_id: NotificationChannelId,
    cfg: &TelegramConfig,
    updates: Vec<Value>,
    cancel: &CancellationToken,
) -> Option<i64> {
    let mut max_update_id: Option<i64> = None;
    for update in updates {
        if cancel.is_cancelled() {
            return None;
        }
        let update_id = update.get("update_id").and_then(Value::as_i64);
        if let Some((inbound, cb_id)) = parse_update(channel_id, &update) {
            (ctx.on_inbound)(inbound).await;
            if let Some(callback_query_id) = cb_id {
                let answer_cfg = cfg.clone();
                let answer_listen = ctx.self_listen;
                let answer_task = tokio::task::spawn_blocking(move || {
                    answer_callback_query_sync(&answer_cfg, answer_listen, &callback_query_id);
                });
                tokio::select! {
                    _ = cancel.cancelled() => return None,
                    _ = answer_task => {}
                }
            }
        }
        if let Some(uid) = update_id {
            max_update_id = Some(max_update_id.map_or(uid, |prev| prev.max(uid)));
        }
    }
    max_update_id.map(|last| last.saturating_add(1))
}

fn poll_updates_sync(
    cfg: &TelegramConfig,
    self_listen: Option<SocketAddr>,
    offset: i64,
    poll_timeout_secs: u64,
    global_timeout: Duration,
) -> PollResult {
    let agent = match build_telegram_agent(cfg, global_timeout, self_listen) {
        Ok(agent) => agent,
        Err(reason) => {
            return PollResult::Retry {
                after: None,
                reason,
            };
        }
    };
    let url = cfg.endpoint("getUpdates");
    let payload = json!({
        "timeout": poll_timeout_secs,
        "offset": offset,
        "allowed_updates": ["message", "callback_query"],
    });
    let resp = agent
        .post(&url)
        .header("Content-Type", "application/json")
        .send(payload.to_string());
    match resp {
        Ok(mut response) => {
            let status = response.status().as_u16();
            let body_text = read_response_text(&mut response);
            parse_poll_response(status, &body_text, &cfg.bot_token)
        }
        Err(err) => {
            let outcome = classify_ureq_error(err, &cfg.bot_token);
            match outcome {
                DeliveryOutcome::Unknown { .. } => PollResult::Timeout,
                DeliveryOutcome::Retryable { reason, .. } => PollResult::Retry {
                    after: None,
                    reason,
                },
                DeliveryOutcome::Permanent {
                    reason,
                    auth_invalid: true,
                } => PollResult::AuthInvalid(reason),
                DeliveryOutcome::Permanent { reason, .. } => PollResult::Retry {
                    after: None,
                    reason,
                },
                DeliveryOutcome::Delivered => PollResult::Timeout,
            }
        }
    }
}

fn parse_poll_response(status: u16, body_text: &str, bot_token: &str) -> PollResult {
    if status == 401 || status == 404 {
        return PollResult::AuthInvalid(extract_error_reason(status, body_text, bot_token));
    }
    if status == 429 {
        let after = extract_retry_after_ms(body_text).map(Duration::from_millis);
        return PollResult::Retry {
            after,
            reason: extract_error_reason(status, body_text, bot_token),
        };
    }
    if !(200..300).contains(&status) {
        return PollResult::Retry {
            after: None,
            reason: extract_error_reason(status, body_text, bot_token),
        };
    }
    let Ok(val) = serde_json::from_str::<Value>(body_text) else {
        return PollResult::Retry {
            after: None,
            reason: "invalid JSON from telegram getUpdates".to_string(),
        };
    };
    if val.get("ok").and_then(Value::as_bool) == Some(false) {
        let code = val.get("error_code").and_then(Value::as_u64).unwrap_or(500) as u16;
        if code == 401 || code == 404 {
            return PollResult::AuthInvalid(extract_error_reason(code, body_text, bot_token));
        }
        return PollResult::Retry {
            after: None,
            reason: extract_error_reason(code, body_text, bot_token),
        };
    }
    let updates = val
        .get("result")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    PollResult::Updates(updates)
}

fn answer_callback_query_sync(
    cfg: &TelegramConfig,
    self_listen: Option<SocketAddr>,
    callback_query_id: &str,
) {
    let agent = match build_telegram_agent(cfg, SEND_TIMEOUT, self_listen) {
        Ok(agent) => agent,
        Err(reason) => {
            tracing::debug!(reason = %reason, "telegram answerCallbackQuery skipped due to proxy error");
            return;
        }
    };
    let url = cfg.endpoint("answerCallbackQuery");
    let payload = json!({ "callback_query_id": callback_query_id });
    if let Err(err) = agent
        .post(&url)
        .header("Content-Type", "application/json")
        .send(payload.to_string())
    {
        let reason = redact_with_token(&err.to_string(), &cfg.bot_token);
        tracing::debug!(reason = %reason, "telegram answerCallbackQuery failed");
    }
}

fn parse_update(
    channel_id: NotificationChannelId,
    update: &Value,
) -> Option<(InboundMessage, Option<String>)> {
    if let Some(msg) = update.get("message") {
        let text = msg.get("text").and_then(Value::as_str)?.to_string();
        let chat_id = json_id_to_string(msg.get("chat")?.get("id")?)?;
        let from = msg.get("from");
        let platform_user_id = from
            .and_then(|f| f.get("id"))
            .and_then(json_id_to_string)
            .unwrap_or_else(|| chat_id.clone());
        let message_id = msg
            .get("message_id")
            .and_then(json_id_to_string)
            .unwrap_or_else(|| update_id_fallback(update));
        let thread_id = msg.get("message_thread_id").and_then(json_id_to_string);
        let display_name = from.and_then(extract_display_name);
        let received_at_ms = msg
            .get("date")
            .and_then(Value::as_i64)
            .map(|s| s.saturating_mul(1000))
            .unwrap_or_else(now_unix_ms);
        return Some((
            InboundMessage {
                channel_id,
                message_id,
                platform_user_id,
                chat_id,
                thread_id,
                display_name,
                text: Some(text),
                callback: None,
                received_at_ms,
            },
            None,
        ));
    }

    if let Some(cb) = update.get("callback_query") {
        let callback_id = cb.get("id").and_then(Value::as_str)?.to_string();
        let data = cb.get("data").and_then(Value::as_str)?.to_string();
        let from = cb.get("from");
        let platform_user_id = from.and_then(|f| f.get("id")).and_then(json_id_to_string)?;
        let msg = cb.get("message");
        let chat_id = msg
            .and_then(|m| m.get("chat"))
            .and_then(|c| c.get("id"))
            .and_then(json_id_to_string)
            .unwrap_or_else(|| platform_user_id.clone());
        let message_id = format!("cb:{callback_id}");
        let thread_id = msg
            .and_then(|m| m.get("message_thread_id"))
            .and_then(json_id_to_string);
        let display_name = from.and_then(extract_display_name);
        let received_at_ms = msg
            .and_then(|m| m.get("date"))
            .and_then(Value::as_i64)
            .map(|s| s.saturating_mul(1000))
            .unwrap_or_else(now_unix_ms);
        return Some((
            InboundMessage {
                channel_id,
                message_id,
                platform_user_id,
                chat_id,
                thread_id,
                display_name,
                text: None,
                callback: Some(InboundCallback {
                    callback_id: callback_id.clone(),
                    data,
                }),
                received_at_ms,
            },
            Some(callback_id),
        ));
    }

    None
}

fn json_id_to_string(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    if let Some(n) = v.as_i64() {
        return Some(n.to_string());
    }
    v.as_u64().map(|n| n.to_string())
}

fn update_id_fallback(update: &Value) -> String {
    update
        .get("update_id")
        .and_then(Value::as_i64)
        .map(|id| id.to_string())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
}

fn extract_display_name(from: &Value) -> Option<String> {
    if let Some(username) = from
        .get("username")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(username.to_string());
    }
    let first = from
        .get("first_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let last = from
        .get("last_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let combined = format!("{first} {last}").trim().to_string();
    (!combined.is_empty()).then_some(combined)
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
