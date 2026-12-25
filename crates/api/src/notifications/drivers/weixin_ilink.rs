//! Built-in Personal WeChat iLink (`weixin_ilink`) driver.

use std::time::Duration;

use domain::{
    ChannelBindingMode, ChannelCapabilities, ChannelFieldKind, ChannelFieldSpec,
    ChannelKindDescriptor, NotificationChannelId, NotificationChannelStatus,
};
use serde_json::{Map, Value, json};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::url_guard::{next_poll_backoff, validate_base_url_strict};
pub use super::weixin_ilink_protocol::{
    ACTIVATION_PROMPT, DEFAULT_BASE_URL, DEFAULT_CDN_BASE_URL, DEFAULT_POLL_TIMEOUT,
};
use super::weixin_ilink_protocol::{PollUpdatesOutcome, get_updates_sync, send_outbound_sync};
use crate::blocking_budget::BlockingError;
use crate::notifications::driver::{
    BoxFuture, ChannelAccountRuntime, ChannelConfigError, ChannelDriver, DeliveryOutcome,
    InboundContext, OutboundTarget, RenderedOutbound, SendContext,
};

const SEND_BUDGET_DEADLINE: Duration = Duration::from_secs(20);

#[derive(Clone)]
struct WeixinIlinkConfig {
    base_url: String,
    cdn_base_url: String,
    bot_token: String,
    bot_id: String,
    bound_user_id: Option<String>,
}

impl WeixinIlinkConfig {
    fn from_value(value: &Value) -> Result<Self, DeliveryOutcome> {
        let bot_token = value
            .get("bot_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| DeliveryOutcome::Permanent {
                reason: "weixin_ilink bot_token is missing".to_string(),
                auth_invalid: true,
            })?;
        let base_url = value
            .get("base_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.trim_end_matches('/').to_string())
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        let cdn_base_url = value
            .get("cdn_base_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.trim_end_matches('/').to_string())
            .unwrap_or_else(|| DEFAULT_CDN_BASE_URL.to_string());
        let bot_id = value
            .get("bot_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        let bound_user_id = value
            .get("bound_user_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Ok(Self {
            base_url,
            cdn_base_url,
            bot_token,
            bot_id,
            bound_user_id,
        })
    }
}

pub struct WeixinIlinkDriver {
    poll_timeout: Duration,
}

impl Default for WeixinIlinkDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl WeixinIlinkDriver {
    pub fn new() -> Self {
        Self {
            poll_timeout: DEFAULT_POLL_TIMEOUT,
        }
    }

    pub fn with_poll_timeout(poll_timeout: Duration) -> Self {
        Self { poll_timeout }
    }
}

impl ChannelDriver for WeixinIlinkDriver {
    fn descriptor(&self) -> ChannelKindDescriptor {
        ChannelKindDescriptor {
            kind: "weixin_ilink".to_string(),
            display_name: "个人微信 · iLink 扫码".to_string(),
            description: "通过个人微信 iLink 协议扫码绑定，直连国内网关收发图文通知".to_string(),
            capabilities: ChannelCapabilities {
                outbound: true,
                inbound: true,
                photo: true,
                interactive_buttons: false,
                binding_mode: ChannelBindingMode::QrFlow,
            },
            fields: weixin_ilink_fields(),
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
        let bot_token = resolve_secret(obj, existing, "bot_token").ok_or_else(|| {
            ChannelConfigError::MissingField {
                field: "bot_token".to_string(),
            }
        })?;
        let base_url = normalize_http_url(obj, existing, "base_url", DEFAULT_BASE_URL)?;
        let cdn_base_url = normalize_http_url(obj, existing, "cdn_base_url", DEFAULT_CDN_BASE_URL)?;
        let bot_id = optional_trimmed_with_existing(obj, existing, "bot_id");
        let bound_user_id = optional_trimmed_with_existing(obj, existing, "bound_user_id");
        let use_default_image = obj
            .get("use_default_image")
            .and_then(Value::as_bool)
            .or_else(|| {
                existing
                    .and_then(|ex| ex.get("use_default_image"))
                    .and_then(Value::as_bool)
            })
            .unwrap_or(true);

        let mut out = Map::new();
        out.insert("base_url".to_string(), Value::String(base_url));
        out.insert("cdn_base_url".to_string(), Value::String(cdn_base_url));
        out.insert("bot_token".to_string(), Value::String(bot_token));
        if let Some(id) = bot_id {
            out.insert("bot_id".to_string(), Value::String(id));
        }
        if let Some(uid) = bound_user_id {
            out.insert("bound_user_id".to_string(), Value::String(uid));
        }
        out.insert(
            "use_default_image".to_string(),
            Value::Bool(use_default_image),
        );
        Ok(Value::Object(out))
    }

    fn redact_config(&self, config: &Value) -> Value {
        let mut out = config.as_object().cloned().unwrap_or_else(Map::new);
        let present = out
            .remove("bot_token")
            .and_then(|v| v.as_str().map(|s| !s.trim().is_empty()))
            .unwrap_or(false);
        out.insert("has_bot_token".to_string(), Value::Bool(present));
        Value::Object(out)
    }

    fn requires_persistent_connection(&self) -> bool {
        true
    }

    fn send<'a>(
        &'a self,
        ctx: &'a SendContext,
        account: &'a ChannelAccountRuntime,
        target: &'a OutboundTarget,
        msg: &'a RenderedOutbound,
    ) -> BoxFuture<'a, DeliveryOutcome> {
        let cfg_res = WeixinIlinkConfig::from_value(&account.config);
        let context_token = account
            .state
            .get("context_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let to_user_id = target.chat_id.trim().to_string();
        let self_listen = ctx.self_listen;
        let http_work = ctx.http_work.clone();
        let title = msg.title.clone();
        let body = msg.body.clone();
        let deep_link = msg.deep_link.clone();
        let poster = msg.poster.clone();

        Box::pin(async move {
            let cfg = match cfg_res {
                Ok(c) => c,
                Err(outcome) => return outcome,
            };
            let Some(context_token) = context_token else {
                return DeliveryOutcome::Permanent {
                    auth_invalid: false,
                    reason: ACTIVATION_PROMPT.to_string(),
                };
            };
            let resolved_to = if !to_user_id.is_empty() {
                to_user_id
            } else if let Some(bound) = cfg.bound_user_id.clone() {
                bound
            } else {
                return DeliveryOutcome::Permanent {
                    auth_invalid: false,
                    reason: "weixin_ilink target chat_id is missing".to_string(),
                };
            };
            match http_work
                .run(SEND_BUDGET_DEADLINE, move || {
                    send_outbound_sync(
                        &cfg.base_url,
                        &cfg.cdn_base_url,
                        self_listen,
                        &cfg.bot_token,
                        &cfg.bot_id,
                        &resolved_to,
                        &context_token,
                        &title,
                        &body,
                        deep_link.as_deref(),
                        poster.as_ref(),
                    )
                })
                .await
            {
                Ok(outcome) => outcome,
                Err(BlockingError::Busy) => DeliveryOutcome::Retryable {
                    retry_after_ms: Some(1_000),
                    reason: "weixin_ilink worker busy".to_string(),
                },
                Err(BlockingError::Timeout) => DeliveryOutcome::Unknown {
                    reason: "weixin_ilink send timed out".to_string(),
                },
                Err(err) => DeliveryOutcome::Retryable {
                    retry_after_ms: None,
                    reason: domain::redact_notification_text(&err.to_string()),
                },
            }
        })
    }

    fn spawn_inbound(
        &self,
        ctx: InboundContext,
        account: ChannelAccountRuntime,
        cancel: CancellationToken,
    ) -> Option<JoinHandle<()>> {
        let cfg = match WeixinIlinkConfig::from_value(&account.config) {
            Ok(c) => c,
            Err(err) => {
                tracing::warn!(channel_id = %account.id, error = ?err, "weixin_ilink invalid config; not starting poller");
                return None;
            }
        };
        let poll_timeout = self.poll_timeout;
        let interactive_enabled = account.interactive_enabled;
        let channel_id = account.id;
        let initial_state = account.state;

        Some(tokio::spawn(async move {
            run_getupdates_loop(
                ctx,
                channel_id,
                initial_state,
                cfg,
                interactive_enabled,
                poll_timeout,
                cancel,
            )
            .await;
        }))
    }
}

async fn run_getupdates_loop(
    ctx: InboundContext,
    channel_id: NotificationChannelId,
    initial_state: Value,
    cfg: WeixinIlinkConfig,
    interactive_enabled: bool,
    poll_timeout: Duration,
    cancel: CancellationToken,
) {
    let mut current_state = if initial_state.is_object() {
        initial_state
    } else {
        json!({})
    };
    let mut cursor = current_state
        .get("sync_buf")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut consecutive_errors: u32 = 0;

    loop {
        if cancel.is_cancelled() {
            break;
        }
        let req_base = cfg.base_url.clone();
        let req_token = cfg.bot_token.clone();
        let req_cursor = cursor.clone();
        let req_listen = ctx.self_listen;
        let outcome = tokio::select! {
            _ = cancel.cancelled() => break,
            joined = tokio::task::spawn_blocking(move || {
                get_updates_sync(&req_base, &req_token, &req_cursor, poll_timeout, req_listen)
            }) => match joined {
                Ok(res) => res,
                Err(_) => break,
            }
        };
        if cancel.is_cancelled() {
            break;
        }

        match outcome {
            PollUpdatesOutcome::Timeout => {
                consecutive_errors = 0;
                continue;
            }
            PollUpdatesOutcome::Stale(reason) => {
                (ctx.on_status_change)(channel_id, NotificationChannelStatus::Stale, Some(reason));
                break;
            }
            PollUpdatesOutcome::Retry(reason) => {
                let backoff = next_poll_backoff(consecutive_errors);
                consecutive_errors = consecutive_errors.saturating_add(1);
                tracing::warn!(channel_id = %channel_id, backoff_secs = backoff.as_secs(), reason = %reason, "weixin_ilink getupdates failed; retrying");
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(backoff) => {}
                }
            }
            PollUpdatesOutcome::Batch {
                messages,
                next_cursor,
            } => {
                consecutive_errors = 0;
                for mut item in messages {
                    if cancel.is_cancelled() {
                        break;
                    }
                    // Context token poisoning guard: only accept context_token when bound_user_id
                    // is configured and matches the sender. Persist BEFORE on_inbound so an
                    // immediate reply has the fresh token available.
                    let allowed_for_context = cfg
                        .bound_user_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .is_some_and(|bound| item.from_user_id == bound);
                    if allowed_for_context
                        && let Some(tok) = item.context_token
                        && let Some(obj) = current_state.as_object_mut()
                        && obj.get("context_token").and_then(Value::as_str) != Some(tok.as_str())
                    {
                        obj.insert("context_token".to_string(), Value::String(tok));
                        (ctx.on_state_update)(channel_id, current_state.clone());
                    }
                    if interactive_enabled {
                        item.inbound.channel_id = channel_id;
                        (ctx.on_inbound)(item.inbound).await;
                    }
                }

                // Crash-safe cursor commit: persist sync_buf ONLY after full batch dispatch
                // and ONLY if cancellation was not requested.
                if cancel.is_cancelled() {
                    break;
                }
                if let Some(buf) = next_cursor
                    && buf != cursor
                    && let Some(obj) = current_state.as_object_mut()
                {
                    cursor = buf.clone();
                    obj.insert("sync_buf".to_string(), Value::String(buf));
                    (ctx.on_state_update)(channel_id, current_state.clone());
                }
            }
        }
    }
}

fn weixin_ilink_fields() -> Vec<ChannelFieldSpec> {
    vec![
        ChannelFieldSpec {
            key: "base_url".to_string(),
            label: "iLink 网关地址".to_string(),
            secret: false,
            required: false,
            placeholder: Some(DEFAULT_BASE_URL.to_string()),
            help: Some("国内直连地址，默认 https://ilinkai.weixin.qq.com".to_string()),
            kind: ChannelFieldKind::Text,
            options: Vec::new(),
        },
        ChannelFieldSpec {
            key: "bot_token".to_string(),
            label: "机器人 Token".to_string(),
            secret: true,
            required: true,
            placeholder: None,
            help: Some("扫码绑定后自动写入；编辑时留空保留原值".to_string()),
            kind: ChannelFieldKind::Password,
            options: Vec::new(),
        },
        ChannelFieldSpec {
            key: "bot_id".to_string(),
            label: "机器人 ID".to_string(),
            secret: false,
            required: false,
            placeholder: None,
            help: Some("扫码绑定后自动写入".to_string()),
            kind: ChannelFieldKind::Text,
            options: Vec::new(),
        },
        ChannelFieldSpec {
            key: "bound_user_id".to_string(),
            label: "绑定微信用户 ID".to_string(),
            secret: false,
            required: false,
            placeholder: None,
            help: Some("仅信任该用户的会话令牌，防止陌生人消息覆盖推送目标".to_string()),
            kind: ChannelFieldKind::Text,
            options: Vec::new(),
        },
        ChannelFieldSpec {
            key: "cdn_base_url".to_string(),
            label: "CDN 上传基址".to_string(),
            secret: false,
            required: false,
            placeholder: Some(DEFAULT_CDN_BASE_URL.to_string()),
            help: Some("加密图片上传地址，默认微信官方 CDN".to_string()),
            kind: ChannelFieldKind::Text,
            options: Vec::new(),
        },
        ChannelFieldSpec {
            key: "use_default_image".to_string(),
            label: "无海报时使用默认封面".to_string(),
            secret: false,
            required: false,
            placeholder: None,
            help: Some("关闭后无媒体海报的通知将以纯文本发送".to_string()),
            kind: ChannelFieldKind::Bool,
            options: Vec::new(),
        },
    ]
}

fn optional_trimmed(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn optional_trimmed_with_existing(
    obj: &Map<String, Value>,
    existing: Option<&Value>,
    key: &str,
) -> Option<String> {
    optional_trimmed(obj, key).or_else(|| {
        if obj.contains_key(key) {
            None
        } else {
            existing
                .and_then(|ex| ex.get(key))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        }
    })
}

fn resolve_secret(obj: &Map<String, Value>, existing: Option<&Value>, key: &str) -> Option<String> {
    optional_trimmed(obj, key).or_else(|| {
        existing
            .and_then(|ex| ex.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    })
}

fn normalize_http_url(
    obj: &Map<String, Value>,
    existing: Option<&Value>,
    field: &str,
    default_url: &str,
) -> Result<String, ChannelConfigError> {
    let raw = optional_trimmed_with_existing(obj, existing, field)
        .unwrap_or_else(|| default_url.to_string());
    let parsed =
        validate_base_url_strict(&raw, None, true, &["http", "https"]).map_err(|message| {
            ChannelConfigError::Invalid {
                field: field.to_string(),
                message,
            }
        })?;
    Ok(parsed.to_string().trim_end_matches('/').to_string())
}
