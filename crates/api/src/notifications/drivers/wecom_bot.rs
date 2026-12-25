//! Built-in Enterprise WeChat Smart Bot long-connection (`wecom_bot`) driver.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use domain::{
    ChannelBindingMode, ChannelCapabilities, ChannelFieldKind, ChannelFieldSpec,
    ChannelKindDescriptor, NotificationChannelId,
};
use parking_lot::Mutex;
use serde_json::{Map, Value};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::url_guard::validate_base_url_strict;
use super::wecom_bot_gateway::{BotSession, run_gateway_loop, send_one_shot, send_via_session};
pub use super::wecom_bot_protocol::DEFAULT_WS_URL;
use super::wecom_bot_protocol::{DEFAULT_ACK_TIMEOUT, DEFAULT_HEARTBEAT_INTERVAL, parse_target};
use crate::notifications::driver::{
    BoxFuture, ChannelAccountRuntime, ChannelConfigError, ChannelDriver, DeliveryOutcome,
    InboundContext, OutboundTarget, PosterImage, RenderedOutbound, SendContext,
};

#[derive(Clone)]
pub(super) struct WecomBotConfig {
    pub(super) bot_id: String,
    pub(super) bot_secret: String,
    pub(super) default_chat_id: Option<String>,
    pub(super) ws_url: String,
}

impl WecomBotConfig {
    fn from_value(value: &Value) -> Result<Self, DeliveryOutcome> {
        let get_str = |k: &str| {
            value
                .get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let bot_id = get_str("bot_id").ok_or_else(|| DeliveryOutcome::Permanent {
            reason: "wecom_bot bot_id is missing".to_string(),
            auth_invalid: true,
        })?;
        let bot_secret = get_str("bot_secret").ok_or_else(|| DeliveryOutcome::Permanent {
            reason: "wecom_bot bot_secret is missing".to_string(),
            auth_invalid: true,
        })?;
        Ok(Self {
            bot_id,
            bot_secret,
            default_chat_id: get_str("default_chat_id"),
            ws_url: get_str("ws_url").unwrap_or_else(|| DEFAULT_WS_URL.to_string()),
        })
    }
}

pub struct WecomBotDriver {
    sessions: Arc<Mutex<HashMap<NotificationChannelId, (u64, Arc<BotSession>)>>>,
    next_session_id: AtomicU64,
    ack_timeout: Duration,
    heartbeat_interval: Duration,
}

impl Default for WecomBotDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl WecomBotDriver {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            next_session_id: AtomicU64::new(1),
            ack_timeout: DEFAULT_ACK_TIMEOUT,
            heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
        }
    }

    /// Creates a driver with a custom outbound ACK timeout (useful for tests).
    pub fn with_ack_timeout(ack_timeout: Duration) -> Self {
        Self {
            ack_timeout,
            ..Self::new()
        }
    }

    /// Creates a driver with a custom ping heartbeat interval (useful for tests).
    #[allow(dead_code)]
    pub fn with_heartbeat_interval(heartbeat_interval: Duration) -> Self {
        Self {
            heartbeat_interval,
            ..Self::new()
        }
    }
}

impl ChannelDriver for WecomBotDriver {
    fn descriptor(&self) -> ChannelKindDescriptor {
        ChannelKindDescriptor {
            kind: "wecom_bot".to_string(),
            display_name: "企业微信 · 智能机器人".to_string(),
            description: "通过企业微信智能机器人长连接收发 Markdown 与海报消息（免公网回调）"
                .to_string(),
            capabilities: ChannelCapabilities {
                outbound: true,
                inbound: true,
                photo: true,
                interactive_buttons: false,
                binding_mode: ChannelBindingMode::FormWithPairing,
            },
            fields: wecom_bot_fields(),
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
        let bot_id = required_trimmed_str(obj, "bot_id")?;
        let bot_secret = resolve_secret(obj, existing, "bot_secret").ok_or_else(|| {
            ChannelConfigError::MissingField {
                field: "bot_secret".to_string(),
            }
        })?;
        let default_chat_id = optional_trimmed_str(obj, "default_chat_id");
        let ws_url = normalize_ws_url(obj)?;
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
        out.insert("bot_id".to_string(), Value::String(bot_id));
        out.insert("bot_secret".to_string(), Value::String(bot_secret));
        if let Some(chat_id) = default_chat_id {
            out.insert("default_chat_id".to_string(), Value::String(chat_id));
        }
        out.insert("ws_url".to_string(), Value::String(ws_url));
        out.insert(
            "use_default_image".to_string(),
            Value::Bool(use_default_image),
        );
        Ok(Value::Object(out))
    }

    fn redact_config(&self, config: &Value) -> Value {
        let mut out = config.as_object().cloned().unwrap_or_else(Map::new);
        let present = out
            .remove("bot_secret")
            .and_then(|v| v.as_str().map(|s| !s.trim().is_empty()))
            .unwrap_or(false);
        out.insert("has_bot_secret".to_string(), Value::Bool(present));
        Value::Object(out)
    }

    fn send<'a>(
        &'a self,
        _ctx: &'a SendContext,
        account: &'a ChannelAccountRuntime,
        target: &'a OutboundTarget,
        msg: &'a RenderedOutbound,
    ) -> BoxFuture<'a, DeliveryOutcome> {
        let cfg_res = WecomBotConfig::from_value(&account.config);
        let session = self
            .sessions
            .lock()
            .get(&account.id)
            .map(|(_, s)| s.clone());
        let channel_id = account.id;
        let target_chat = target.chat_id.trim().to_string();
        let title = msg.title.clone();
        let body = msg.body.clone();
        let deep_link = msg.deep_link.clone();
        let poster = msg.poster.clone();

        Box::pin(async move {
            let cfg = match cfg_res {
                Ok(c) => c,
                Err(outcome) => return outcome,
            };
            let Some(session) = session else {
                return DeliveryOutcome::Retryable {
                    retry_after_ms: Some(1_000),
                    reason: "wecom_bot connection is not ready".to_string(),
                };
            };
            let Some((chat_id, chat_type)) =
                session.resolve_target(&target_chat, cfg.default_chat_id.as_deref())
            else {
                return DeliveryOutcome::Permanent {
                    reason: "wecom_bot target chat_id is missing".to_string(),
                    auth_invalid: false,
                };
            };
            send_via_session(
                &session,
                channel_id,
                &chat_id,
                chat_type,
                &title,
                &body,
                deep_link.as_deref(),
                poster.as_ref(),
            )
            .await
        })
    }

    fn requires_persistent_connection(&self) -> bool {
        true
    }

    fn test_connection<'a>(
        &'a self,
        ctx: &'a SendContext,
        account: &'a ChannelAccountRuntime,
        target: &'a OutboundTarget,
        poster: Option<&'a PosterImage>,
    ) -> BoxFuture<'a, DeliveryOutcome> {
        let cfg_res = WecomBotConfig::from_value(&account.config);
        let active_session = self
            .sessions
            .lock()
            .get(&account.id)
            .map(|(_, s)| s.clone())
            .filter(|s| s.is_connected());
        let channel_id = account.id;
        let target_chat = target.chat_id.trim().to_string();
        let self_listen = ctx.self_listen;
        let ack_timeout = self.ack_timeout;
        let heartbeat_interval = self.heartbeat_interval;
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

        Box::pin(async move {
            let cfg = match cfg_res {
                Ok(c) => c,
                Err(outcome) => return outcome,
            };
            if let Some(session) = active_session {
                let Some((chat_id, chat_type)) =
                    session.resolve_target(&target_chat, cfg.default_chat_id.as_deref())
                else {
                    return DeliveryOutcome::Permanent {
                        reason: "wecom_bot target chat_id is missing".to_string(),
                        auth_invalid: false,
                    };
                };
                return send_via_session(
                    &session,
                    channel_id,
                    &chat_id,
                    chat_type,
                    &msg.title,
                    &msg.body,
                    msg.deep_link.as_deref(),
                    msg.poster.as_ref(),
                )
                .await;
            }
            let Some(resolved_target) = parse_target(&target_chat)
                .or_else(|| cfg.default_chat_id.as_deref().and_then(parse_target))
            else {
                return DeliveryOutcome::Permanent {
                    reason: "wecom_bot target chat_id is missing".to_string(),
                    auth_invalid: false,
                };
            };
            send_one_shot(
                &cfg,
                self_listen,
                ack_timeout,
                heartbeat_interval,
                channel_id,
                resolved_target,
                &msg,
            )
            .await
        })
    }

    fn spawn_inbound(
        &self,
        ctx: InboundContext,
        account: ChannelAccountRuntime,
        cancel: CancellationToken,
    ) -> Option<JoinHandle<()>> {
        let cfg = match WecomBotConfig::from_value(&account.config) {
            Ok(c) => c,
            Err(err) => {
                tracing::warn!(channel_id = %account.id, error = ?err, "wecom_bot invalid config; not starting gateway");
                return None;
            }
        };
        let channel_id = account.id;
        let interactive_enabled = account.interactive_enabled;
        let session_id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        let session = Arc::new(BotSession::new(
            cfg.bot_secret.clone(),
            self.ack_timeout,
            self.heartbeat_interval,
        ));
        self.sessions
            .lock()
            .insert(channel_id, (session_id, session.clone()));
        let sessions = self.sessions.clone();

        Some(tokio::spawn(async move {
            run_gateway_loop(ctx, channel_id, cfg, session, interactive_enabled, cancel).await;
            let mut map = sessions.lock();
            if map
                .get(&channel_id)
                .is_some_and(|(id, _)| *id == session_id)
            {
                map.remove(&channel_id);
            }
        }))
    }
}

fn wecom_bot_fields() -> Vec<ChannelFieldSpec> {
    vec![
        ChannelFieldSpec {
            key: "bot_id".to_string(),
            label: "机器人 Bot ID".to_string(),
            secret: false,
            required: true,
            placeholder: Some("aibxxxxxxxx".to_string()),
            help: Some("企业微信智能机器人管理后台获取的 Bot ID".to_string()),
            kind: ChannelFieldKind::Text,
            options: Vec::new(),
        },
        ChannelFieldSpec {
            key: "bot_secret".to_string(),
            label: "机器人 Secret".to_string(),
            secret: true,
            required: true,
            placeholder: None,
            help: Some("编辑时留空保留已保存的 Secret".to_string()),
            kind: ChannelFieldKind::Password,
            options: Vec::new(),
        },
        ChannelFieldSpec {
            key: "default_chat_id".to_string(),
            label: "默认会话目标（可选）".to_string(),
            secret: false,
            required: false,
            placeholder: Some("user:userid 或 group:chatid".to_string()),
            help: Some("支持 user:<id> 或 group:<id>；也可通过配对绑定自动记录".to_string()),
            kind: ChannelFieldKind::Text,
            options: Vec::new(),
        },
        ChannelFieldSpec {
            key: "ws_url".to_string(),
            label: "WebSocket 地址".to_string(),
            secret: false,
            required: false,
            placeholder: Some(DEFAULT_WS_URL.to_string()),
            help: Some("默认连接企业微信官方长连接网关".to_string()),
            kind: ChannelFieldKind::Text,
            options: Vec::new(),
        },
        ChannelFieldSpec {
            key: "use_default_image".to_string(),
            label: "无海报时使用默认封面".to_string(),
            secret: false,
            required: false,
            placeholder: None,
            help: Some("关闭后无媒体海报的通知将以纯 Markdown 发送".to_string()),
            kind: ChannelFieldKind::Bool,
            options: Vec::new(),
        },
    ]
}

fn required_trimmed_str(obj: &Map<String, Value>, key: &str) -> Result<String, ChannelConfigError> {
    optional_trimmed_str(obj, key).ok_or_else(|| ChannelConfigError::MissingField {
        field: key.to_string(),
    })
}

fn optional_trimmed_str(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn resolve_secret(obj: &Map<String, Value>, existing: Option<&Value>, key: &str) -> Option<String> {
    optional_trimmed_str(obj, key).or_else(|| {
        existing
            .and_then(|ex| ex.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    })
}

fn normalize_ws_url(obj: &Map<String, Value>) -> Result<String, ChannelConfigError> {
    let raw = optional_trimmed_str(obj, "ws_url").unwrap_or_else(|| DEFAULT_WS_URL.to_string());
    let parsed = validate_base_url_strict(&raw, None, true, &["ws", "wss"]).map_err(|message| {
        ChannelConfigError::Invalid {
            field: "ws_url".to_string(),
            message,
        }
    })?;
    Ok(parsed.to_string().trim_end_matches('/').to_string())
}
