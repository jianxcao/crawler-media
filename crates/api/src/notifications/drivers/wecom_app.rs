//! Built-in Enterprise WeChat (`wecom_app`) self-built application notification driver.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use domain::{
    ChannelBindingMode, ChannelCapabilities, ChannelKindDescriptor, NotificationChannelId,
    redact_notification_text,
};
use parking_lot::Mutex;
use serde_json::Value;
use tokio::sync::Notify;

use super::telegram_http::SEND_TIMEOUT;
pub use super::wecom_app_config::DEFAULT_API_BASE_URL;
pub(super) use super::wecom_app_config::WecomAppConfig;
use super::wecom_app_config::{
    redact_config as redact_wecom_config, validate_and_normalize_config as validate_wecom_config,
    wecom_app_fields,
};
use super::wecom_app_http::{
    MediaUploadResult, SendAttempt, WECOM_MAX_TEXT_BYTES, build_mpnews_payload, build_text_payload,
    build_wecom_agent, fetch_access_token_sync, format_text_for_send, send_message_json_sync,
    split_message_utf8, upload_image_sync,
};
use super::wecom_app_menu::{MenuSyncResult, create_menu_sync};
use crate::blocking_budget::{BlockingBudget, BlockingError};
use crate::notifications::driver::{
    BoxFuture, ChannelAccountRuntime, ChannelConfigError, ChannelDriver, DeliveryOutcome,
    InboundContext, OutboundTarget, PosterImage, RenderedOutbound, SendContext,
};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const TOKEN_REFRESH_MARGIN_SECS: u64 = 120;
const SEND_BUDGET_DEADLINE: Duration = Duration::from_secs(20);

struct TokenEntry {
    fingerprint: [u8; 20],
    token: String,
    expires_at: Instant,
}

struct TokenState {
    cached: Option<TokenEntry>,
    refreshing: bool,
}

struct ChannelTokenSlot {
    state: Mutex<TokenState>,
    notify: Notify,
}

impl ChannelTokenSlot {
    fn new() -> Self {
        Self {
            state: Mutex::new(TokenState {
                cached: None,
                refreshing: false,
            }),
            notify: Notify::new(),
        }
    }

    fn invalidate_if_matches(&self, failed_token: &str) {
        let mut state = self.state.lock();
        if state
            .cached
            .as_ref()
            .is_some_and(|e| e.token == failed_token)
        {
            state.cached = None;
        }
    }
}

struct RefreshGuard<'a> {
    slot: &'a ChannelTokenSlot,
    finished: bool,
}

impl Drop for RefreshGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            {
                let mut state = self.slot.state.lock();
                state.refreshing = false;
            }
            self.slot.notify.notify_waiters();
        }
    }
}

pub struct WecomAppDriver {
    token_slots: Mutex<HashMap<NotificationChannelId, Arc<ChannelTokenSlot>>>,
}

impl Default for WecomAppDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl WecomAppDriver {
    pub fn new() -> Self {
        Self {
            token_slots: Mutex::new(HashMap::new()),
        }
    }

    fn token_slot(&self, channel_id: NotificationChannelId) -> Arc<ChannelTokenSlot> {
        let now = Instant::now();
        let mut slots = self.token_slots.lock();
        slots.retain(|id, slot| {
            if *id == channel_id {
                return true;
            }
            if Arc::strong_count(slot) > 1 {
                return true;
            }
            let state = slot.state.lock();
            state.refreshing
                || state
                    .cached
                    .as_ref()
                    .is_some_and(|entry| now < entry.expires_at)
        });
        slots
            .entry(channel_id)
            .or_insert_with(|| Arc::new(ChannelTokenSlot::new()))
            .clone()
    }

    async fn send_with_slot(
        slot: Arc<ChannelTokenSlot>,
        ctx: &SendContext,
        account: &ChannelAccountRuntime,
        target: &OutboundTarget,
        msg: &RenderedOutbound,
    ) -> DeliveryOutcome {
        let cfg = match WecomAppConfig::from_value(&account.config) {
            Ok(c) => c,
            Err(outcome) => return outcome,
        };
        let target_chat = target.chat_id.trim();
        let to_user = if target_chat.is_empty() {
            cfg.to_user.clone()
        } else {
            target_chat.to_string()
        };
        let http_work = &ctx.http_work;
        let self_listen = ctx.self_listen;
        let mut token = match get_or_refresh_token(&slot, http_work, &cfg, self_listen).await {
            Ok(t) => t,
            Err(outcome) => return outcome,
        };
        let mut refreshed_once = false;
        if let Some(photo) = msg.poster.as_ref() {
            match send_mpnews_flow(
                &slot,
                http_work,
                &cfg,
                self_listen,
                &to_user,
                &msg.title,
                &msg.body,
                msg.deep_link.as_deref(),
                photo,
                &mut token,
                &mut refreshed_once,
            )
            .await
            {
                Some(outcome) => return outcome,
                None => {
                    tracing::warn!(
                        channel_id = %account.id,
                        "wecom_app poster upload failed; falling back to text delivery"
                    );
                }
            }
        }
        send_text_flow(
            &slot,
            http_work,
            &cfg,
            self_listen,
            &to_user,
            &msg.title,
            &msg.body,
            msg.deep_link.as_deref(),
            &mut token,
            &mut refreshed_once,
        )
        .await
    }
}

impl ChannelDriver for WecomAppDriver {
    fn descriptor(&self) -> ChannelKindDescriptor {
        ChannelKindDescriptor {
            kind: "wecom_app".to_string(),
            display_name: "企业微信 · 自建应用".to_string(),
            description: "通过企业微信自建应用 API 推送文本或带海报图文卡片（可选加密回调入站）"
                .to_string(),
            capabilities: ChannelCapabilities {
                outbound: true,
                inbound: true,
                photo: true,
                interactive_buttons: false,
                binding_mode: ChannelBindingMode::FormWithPairing,
            },
            fields: wecom_app_fields(),
        }
    }

    fn validate_and_normalize_config(
        &self,
        raw: &Value,
        existing: Option<&Value>,
    ) -> Result<Value, ChannelConfigError> {
        validate_wecom_config(raw, existing)
    }

    fn redact_config(&self, config: &Value) -> Value {
        redact_wecom_config(config)
    }

    fn send<'a>(
        &'a self,
        ctx: &'a SendContext,
        account: &'a ChannelAccountRuntime,
        target: &'a OutboundTarget,
        msg: &'a RenderedOutbound,
    ) -> BoxFuture<'a, DeliveryOutcome> {
        let slot = self.token_slot(account.id);
        Box::pin(Self::send_with_slot(slot, ctx, account, target, msg))
    }

    fn spawn_inbound(
        &self,
        ctx: InboundContext,
        account: ChannelAccountRuntime,
        cancel: CancellationToken,
    ) -> Option<JoinHandle<()>> {
        if !account.interactive_enabled {
            return None;
        }
        let cfg = WecomAppConfig::from_value(&account.config).ok()?;
        let slot = self.token_slot(account.id);
        let channel_id = account.id;
        let self_listen = ctx.self_listen;
        Some(tokio::spawn(async move {
            sync_menu_with_slot(slot, channel_id, cfg, self_listen, cancel).await;
        }))
    }

    fn test_connection<'a>(
        &'a self,
        ctx: &'a SendContext,
        account: &'a ChannelAccountRuntime,
        target: &'a OutboundTarget,
        poster: Option<&'a PosterImage>,
    ) -> BoxFuture<'a, DeliveryOutcome> {
        let slot = Arc::new(ChannelTokenSlot::new());
        let msg = RenderedOutbound {
            event_id: format!("test-{}", uuid::Uuid::new_v4()),
            category: domain::NotificationCategory::Other,
            event_kind: "other.test".to_string(),
            severity: domain::NotificationSeverity::Info,
            title: "crawler-media 测试通知".to_string(),
            body: "通知配置已生效，后续将按已勾选分类发送消息。".to_string(),
            poster: poster.cloned(),
            deep_link: None,
            buttons: Vec::new(),
        };
        Box::pin(async move { Self::send_with_slot(slot, ctx, account, target, &msg).await })
    }
}

async fn get_or_refresh_token(
    slot: &ChannelTokenSlot,
    http_work: &Arc<BlockingBudget>,
    cfg: &WecomAppConfig,
    self_listen: Option<SocketAddr>,
) -> Result<String, DeliveryOutcome> {
    let fingerprint = cfg.token_fingerprint();
    loop {
        let notified = slot.notify.notified();
        tokio::pin!(notified);
        let wait = {
            let mut state = slot.state.lock();
            if let Some(entry) = state.cached.as_ref()
                && entry.fingerprint == fingerprint
                && Instant::now() < entry.expires_at
            {
                return Ok(entry.token.clone());
            }
            if !state.refreshing {
                state.refreshing = true;
                false
            } else {
                notified.as_mut().enable();
                true
            }
        };
        if wait {
            notified.await;
        } else {
            break;
        }
    }

    let mut guard = RefreshGuard {
        slot,
        finished: false,
    };
    let cfg_owned = cfg.clone();
    let res = http_work
        .run(SEND_BUDGET_DEADLINE, move || {
            fetch_access_token_sync(&cfg_owned, self_listen)
        })
        .await;
    let fetched = match res {
        Ok(Ok((token, expires_in))) => Ok((token, expires_in)),
        Ok(Err(outcome)) => Err(outcome),
        Err(BlockingError::Busy) => Err(DeliveryOutcome::Retryable {
            retry_after_ms: Some(1_000),
            reason: "wecom_app worker busy".to_string(),
        }),
        Err(BlockingError::Timeout) => Err(DeliveryOutcome::Retryable {
            retry_after_ms: None,
            reason: "wecom_app gettoken timed out".to_string(),
        }),
        Err(err) => Err(DeliveryOutcome::Retryable {
            retry_after_ms: None,
            reason: redact_notification_text(&err.to_string()),
        }),
    };
    match fetched {
        Ok((token, expires_in)) => {
            let ttl_secs = expires_in.saturating_sub(TOKEN_REFRESH_MARGIN_SECS);
            {
                let mut state = slot.state.lock();
                state.cached = (ttl_secs > 0).then(|| TokenEntry {
                    fingerprint,
                    token: token.clone(),
                    expires_at: Instant::now() + Duration::from_secs(ttl_secs),
                });
                state.refreshing = false;
            }
            guard.finished = true;
            slot.notify.notify_waiters();
            Ok(token)
        }
        Err(outcome) => {
            {
                let mut state = slot.state.lock();
                state.refreshing = false;
            }
            guard.finished = true;
            slot.notify.notify_waiters();
            Err(outcome)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_mpnews_flow(
    slot: &ChannelTokenSlot,
    http_work: &Arc<BlockingBudget>,
    cfg: &WecomAppConfig,
    self_listen: Option<SocketAddr>,
    to_user: &str,
    title: &str,
    body: &str,
    deep_link: Option<&str>,
    photo: &PosterImage,
    token: &mut String,
    refreshed_once: &mut bool,
) -> Option<DeliveryOutcome> {
    let media_id = loop {
        let cfg_owned = cfg.clone();
        let photo_owned = photo.clone();
        let tok = token.clone();
        let res = http_work
            .run(SEND_BUDGET_DEADLINE, move || {
                let agent = build_wecom_agent(&cfg_owned, SEND_TIMEOUT, self_listen)
                    .map_err(MediaUploadResult::Failed)?;
                Ok(upload_image_sync(&agent, &cfg_owned, &tok, &photo_owned))
            })
            .await;
        let upload_res = match res {
            Ok(Ok(r)) => r,
            Ok(Err(r)) => r,
            Err(err) => {
                tracing::warn!(error = %err, "wecom_app media upload scheduling failed");
                return None;
            }
        };
        match upload_res {
            MediaUploadResult::Uploaded(id) => break id,
            MediaUploadResult::TokenExpired(reason) if !*refreshed_once => {
                *refreshed_once = true;
                slot.invalidate_if_matches(token);
                match get_or_refresh_token(slot, http_work, cfg, self_listen).await {
                    Ok(new_tok) => *token = new_tok,
                    Err(outcome) => return Some(outcome),
                }
                tracing::debug!(reason = %reason, "wecom_app refreshed token after upload expiry");
            }
            MediaUploadResult::TokenExpired(reason) => {
                return Some(DeliveryOutcome::Permanent {
                    reason,
                    auth_invalid: true,
                });
            }
            MediaUploadResult::Failed(reason) => {
                tracing::warn!(reason = %reason, "wecom_app media upload failed");
                return None;
            }
        }
    };
    let payload = build_mpnews_payload(to_user, cfg.agent_id, title, body, deep_link, &media_id);
    Some(
        send_payload_with_refresh(
            slot,
            http_work,
            cfg,
            self_listen,
            &payload,
            token,
            refreshed_once,
        )
        .await,
    )
}

#[allow(clippy::too_many_arguments)]
async fn send_text_flow(
    slot: &ChannelTokenSlot,
    http_work: &Arc<BlockingBudget>,
    cfg: &WecomAppConfig,
    self_listen: Option<SocketAddr>,
    to_user: &str,
    title: &str,
    body: &str,
    deep_link: Option<&str>,
    token: &mut String,
    refreshed_once: &mut bool,
) -> DeliveryOutcome {
    let full_text = format_text_for_send(title, body, deep_link);
    let chunks = split_message_utf8(&full_text, WECOM_MAX_TEXT_BYTES);
    if chunks.is_empty() {
        return DeliveryOutcome::Permanent {
            reason: "wecom_app message text is empty".to_string(),
            auth_invalid: false,
        };
    }
    let total = chunks.len();
    for (idx, chunk) in chunks.into_iter().enumerate() {
        let payload = build_text_payload(to_user, cfg.agent_id, &chunk);
        let outcome = send_payload_with_refresh(
            slot,
            http_work,
            cfg,
            self_listen,
            &payload,
            token,
            refreshed_once,
        )
        .await;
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

async fn send_payload_with_refresh(
    slot: &ChannelTokenSlot,
    http_work: &Arc<BlockingBudget>,
    cfg: &WecomAppConfig,
    self_listen: Option<SocketAddr>,
    payload: &Value,
    token: &mut String,
    refreshed_once: &mut bool,
) -> DeliveryOutcome {
    loop {
        let cfg_owned = cfg.clone();
        let payload_owned = payload.clone();
        let tok = token.clone();
        let res = http_work
            .run(SEND_BUDGET_DEADLINE, move || {
                let agent = match build_wecom_agent(&cfg_owned, SEND_TIMEOUT, self_listen) {
                    Ok(a) => a,
                    Err(reason) => {
                        return SendAttempt::Outcome(DeliveryOutcome::Permanent {
                            reason,
                            auth_invalid: false,
                        });
                    }
                };
                send_message_json_sync(&agent, &cfg_owned, &tok, &payload_owned)
            })
            .await;
        let attempt = match res {
            Ok(a) => a,
            Err(BlockingError::Busy) => {
                return DeliveryOutcome::Retryable {
                    retry_after_ms: Some(1_000),
                    reason: "wecom_app worker busy".to_string(),
                };
            }
            Err(BlockingError::Timeout) => {
                return DeliveryOutcome::Unknown {
                    reason: "wecom_app request timed out".to_string(),
                };
            }
            Err(err) => {
                return DeliveryOutcome::Retryable {
                    retry_after_ms: None,
                    reason: redact_notification_text(&err.to_string()),
                };
            }
        };
        match attempt {
            SendAttempt::Outcome(outcome) => return outcome,
            SendAttempt::TokenExpired(reason) if !*refreshed_once => {
                *refreshed_once = true;
                slot.invalidate_if_matches(token);
                match get_or_refresh_token(slot, http_work, cfg, self_listen).await {
                    Ok(new_tok) => *token = new_tok,
                    Err(outcome) => return outcome,
                }
                tracing::debug!(reason = %reason, "wecom_app refreshed token after send expiry");
            }
            SendAttempt::TokenExpired(reason) => {
                return DeliveryOutcome::Permanent {
                    reason,
                    auth_invalid: true,
                };
            }
        }
    }
}

async fn sync_menu_with_slot(
    slot: Arc<ChannelTokenSlot>,
    channel_id: NotificationChannelId,
    cfg: WecomAppConfig,
    self_listen: Option<SocketAddr>,
    cancel: CancellationToken,
) {
    let http_work = Arc::new(BlockingBudget::new(2));
    let mut refreshed_once = false;
    loop {
        let token_res = tokio::select! {
            _ = cancel.cancelled() => return,
            res = get_or_refresh_token(&slot, &http_work, &cfg, self_listen) => res,
        };
        let token = match token_res {
            Ok(tok) => tok,
            Err(outcome) => {
                tracing::warn!(channel_id = %channel_id, outcome = ?outcome, "wecom_app menu sync skipped: token fetch failed");
                return;
            }
        };
        let cfg_owned = cfg.clone();
        let tok_owned = token.clone();
        let sync_task = tokio::task::spawn_blocking(move || {
            create_menu_sync(&cfg_owned, self_listen, &tok_owned)
        });
        let joined = tokio::select! {
            _ = cancel.cancelled() => return,
            res = sync_task => res,
        };
        match joined {
            Ok(MenuSyncResult::Synced) => {
                tracing::info!(channel_id = %channel_id, "wecom_app custom menu synced");
                return;
            }
            Ok(MenuSyncResult::TokenExpired(reason)) if !refreshed_once => {
                refreshed_once = true;
                slot.invalidate_if_matches(&token);
                tracing::debug!(channel_id = %channel_id, reason = %reason, "wecom_app retrying menu sync with fresh token");
            }
            Ok(MenuSyncResult::TokenExpired(reason)) | Ok(MenuSyncResult::Failed(reason)) => {
                tracing::warn!(channel_id = %channel_id, reason = %reason, "wecom_app menu sync failed");
                return;
            }
            Err(err) => {
                tracing::warn!(channel_id = %channel_id, error = %err, "wecom_app menu sync task panicked");
                return;
            }
        }
    }
}
