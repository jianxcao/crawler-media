//! Built-in Telegram Bot notification and interactive long-polling driver.

use std::time::Duration;

use domain::{
    ChannelBindingMode, ChannelCapabilities, ChannelFieldKind, ChannelFieldOption,
    ChannelFieldSpec, ChannelKindDescriptor, redact_notification_text,
};
use serde_json::{Map, Value};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::telegram_http::{parse_proxy, send_sync};
use super::telegram_inbound::run_inbound_loop;
use super::telegram_text::build_inline_keyboard_json;
use super::url_guard::validate_base_url_strict;
use crate::blocking_budget::BlockingError;
use crate::notifications::driver::{
    BoxFuture, ChannelAccountRuntime, ChannelConfigError, ChannelDriver, DeliveryOutcome,
    InboundContext, OutboundTarget, RenderedOutbound, SendContext,
};

pub const DEFAULT_API_BASE_URL: &str = "https://api.telegram.org";
pub(super) const DEFAULT_POLL_TIMEOUT_SECS: u64 = 10;
const SEND_BUDGET_DEADLINE: Duration = Duration::from_secs(20);

pub struct TelegramDriver {
    poll_timeout_secs: u64,
}

impl Default for TelegramDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl TelegramDriver {
    pub fn new() -> Self {
        Self {
            poll_timeout_secs: DEFAULT_POLL_TIMEOUT_SECS,
        }
    }

    /// Creates a driver with a custom `getUpdates` long-poll timeout in seconds.
    pub fn with_poll_timeout(poll_timeout_secs: u64) -> Self {
        Self { poll_timeout_secs }
    }
}

#[derive(Clone)]
pub(super) struct TelegramConfig {
    pub(super) bot_token: String,
    pub(super) api_base_url: String,
    pub(super) proxy_mode: String,
    pub(super) custom_proxy_url: Option<String>,
}

impl TelegramConfig {
    fn from_value(value: &Value) -> Self {
        let get_str = |k: &str| {
            value
                .get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let api_base_url = get_str("api_base_url")
            .unwrap_or_else(|| DEFAULT_API_BASE_URL.to_string())
            .trim_end_matches('/')
            .to_string();
        Self {
            bot_token: get_str("bot_token").unwrap_or_default(),
            api_base_url,
            proxy_mode: get_str("proxy_mode")
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_else(|| "system".to_string()),
            custom_proxy_url: get_str("custom_proxy_url"),
        }
    }

    pub(super) fn endpoint(&self, method: &str) -> String {
        format!("{}/bot{}/{method}", self.api_base_url, self.bot_token)
    }
}

impl ChannelDriver for TelegramDriver {
    fn descriptor(&self) -> ChannelKindDescriptor {
        ChannelKindDescriptor {
            kind: "telegram".to_string(),
            display_name: "Telegram 机器人".to_string(),
            description: "通过 Telegram Bot API 发送文本/海报通知并支持按钮与长轮询交互"
                .to_string(),
            capabilities: ChannelCapabilities {
                outbound: true,
                inbound: true,
                photo: true,
                interactive_buttons: true,
                binding_mode: ChannelBindingMode::FormWithPairing,
            },
            fields: telegram_fields(),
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
        let api_base_url = normalize_api_base_url(obj)?;
        let proxy_mode = normalize_proxy_mode(obj)?;
        let custom_proxy_url = resolve_optional_secret(obj, existing, "custom_proxy_url");
        if proxy_mode == "custom" && custom_proxy_url.is_none() {
            return Err(ChannelConfigError::MissingField {
                field: "custom_proxy_url".to_string(),
            });
        }
        if let Some(ref proxy) = custom_proxy_url {
            parse_proxy(proxy).map_err(|message| ChannelConfigError::Invalid {
                field: "custom_proxy_url".to_string(),
                message,
            })?;
        }
        let chat_id = optional_trimmed_str(obj, "chat_id");
        let message_thread_id = normalize_thread_id(obj)?;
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
        out.insert("bot_token".to_string(), Value::String(bot_token));
        if let Some(cid) = chat_id {
            out.insert("chat_id".to_string(), Value::String(cid));
        }
        if let Some(tid) = message_thread_id {
            out.insert("message_thread_id".to_string(), Value::String(tid));
        }
        out.insert("api_base_url".to_string(), Value::String(api_base_url));
        out.insert("proxy_mode".to_string(), Value::String(proxy_mode));
        if let Some(proxy) = custom_proxy_url {
            out.insert("custom_proxy_url".to_string(), Value::String(proxy));
        }
        out.insert(
            "use_default_image".to_string(),
            Value::Bool(use_default_image),
        );
        Ok(Value::Object(out))
    }

    fn redact_config(&self, config: &Value) -> Value {
        let mut out = config.as_object().cloned().unwrap_or_else(Map::new);
        let has_bot_token = out
            .remove("bot_token")
            .and_then(|v| v.as_str().map(|s| !s.trim().is_empty()))
            .unwrap_or(false);
        out.insert("has_bot_token".to_string(), Value::Bool(has_bot_token));

        let custom_proxy = out
            .remove("custom_proxy_url")
            .and_then(|v| v.as_str().map(str::trim).map(str::to_string))
            .filter(|s| !s.is_empty());
        out.insert(
            "has_custom_proxy_url".to_string(),
            Value::Bool(custom_proxy.is_some()),
        );
        if let Some(url) = custom_proxy {
            out.insert(
                "custom_proxy_masked".to_string(),
                Value::String(domain::mask_proxy_url(&url)),
            );
        }
        Value::Object(out)
    }

    fn send<'a>(
        &'a self,
        ctx: &'a SendContext,
        account: &'a ChannelAccountRuntime,
        target: &'a OutboundTarget,
        msg: &'a RenderedOutbound,
    ) -> BoxFuture<'a, DeliveryOutcome> {
        let cfg = TelegramConfig::from_value(&account.config);
        let chat_id = target.chat_id.trim().to_string();
        let thread_id = target
            .thread_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let title = msg.title.clone();
        let body = msg.body.clone();
        let deep_link = msg.deep_link.clone();
        let poster = msg.poster.clone();
        let buttons = msg.buttons.clone();
        let http_work = ctx.http_work.clone();
        let self_listen = ctx.self_listen;

        Box::pin(async move {
            if cfg.bot_token.is_empty() {
                return DeliveryOutcome::Permanent {
                    reason: "telegram bot_token is missing".to_string(),
                    auth_invalid: true,
                };
            }
            if chat_id.is_empty() {
                return DeliveryOutcome::Permanent {
                    reason: "telegram chat_id is missing".to_string(),
                    auth_invalid: false,
                };
            }
            let reply_markup = build_inline_keyboard_json(&buttons);
            let res = http_work
                .run(SEND_BUDGET_DEADLINE, move || {
                    send_sync(
                        &cfg,
                        self_listen,
                        &chat_id,
                        thread_id.as_deref(),
                        &title,
                        &body,
                        deep_link.as_deref(),
                        poster.as_ref(),
                        reply_markup.as_ref(),
                    )
                })
                .await;
            match res {
                Ok(outcome) => outcome,
                Err(BlockingError::Busy) => DeliveryOutcome::Retryable {
                    retry_after_ms: Some(1_000),
                    reason: "telegram worker busy".to_string(),
                },
                Err(BlockingError::Timeout) => DeliveryOutcome::Unknown {
                    reason: "telegram request timed out".to_string(),
                },
                Err(err) => DeliveryOutcome::Retryable {
                    retry_after_ms: None,
                    reason: redact_notification_text(&err.to_string()),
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
        let cfg = TelegramConfig::from_value(&account.config);
        if cfg.bot_token.is_empty() {
            return None;
        }
        let poll_timeout_secs = self.poll_timeout_secs;
        Some(tokio::spawn(async move {
            run_inbound_loop(
                ctx,
                account.id,
                account.state,
                cfg,
                poll_timeout_secs,
                cancel,
            )
            .await;
        }))
    }
}

fn telegram_fields() -> Vec<ChannelFieldSpec> {
    vec![
        ChannelFieldSpec {
            key: "bot_token".to_string(),
            label: "Bot Token".to_string(),
            secret: true,
            required: true,
            placeholder: Some("123456:ABC-DEF...".to_string()),
            help: Some("由 @BotFather 创建，编辑时留空保留已保存的令牌".to_string()),
            kind: ChannelFieldKind::Password,
            options: Vec::new(),
        },
        ChannelFieldSpec {
            key: "chat_id".to_string(),
            label: "默认 Chat ID".to_string(),
            secret: false,
            required: false,
            placeholder: Some("-1001234567890".to_string()),
            help: Some("可选私聊、群组或频道 ID；也可通过配对码自动绑定".to_string()),
            kind: ChannelFieldKind::Text,
            options: Vec::new(),
        },
        ChannelFieldSpec {
            key: "message_thread_id".to_string(),
            label: "话题 Thread ID".to_string(),
            secret: false,
            required: false,
            placeholder: None,
            help: Some("可选，用于发送到超级群组的指定话题".to_string()),
            kind: ChannelFieldKind::Text,
            options: Vec::new(),
        },
        ChannelFieldSpec {
            key: "api_base_url".to_string(),
            label: "API 地址".to_string(),
            secret: false,
            required: false,
            placeholder: Some(DEFAULT_API_BASE_URL.to_string()),
            help: Some("默认 https://api.telegram.org，可填自建反代地址".to_string()),
            kind: ChannelFieldKind::Text,
            options: Vec::new(),
        },
        ChannelFieldSpec {
            key: "proxy_mode".to_string(),
            label: "代理模式".to_string(),
            secret: false,
            required: false,
            placeholder: None,
            help: None,
            kind: ChannelFieldKind::Select,
            options: vec![
                ChannelFieldOption {
                    value: "system".to_string(),
                    label: "跟随系统代理".to_string(),
                },
                ChannelFieldOption {
                    value: "custom".to_string(),
                    label: "自定义代理".to_string(),
                },
                ChannelFieldOption {
                    value: "direct".to_string(),
                    label: "直连".to_string(),
                },
            ],
        },
        ChannelFieldSpec {
            key: "custom_proxy_url".to_string(),
            label: "自定义代理地址".to_string(),
            secret: true,
            required: false,
            placeholder: Some("socks5://127.0.0.1:7890".to_string()),
            help: Some("代理模式为自定义时必填；编辑时留空保留已保存的值".to_string()),
            kind: ChannelFieldKind::Password,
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

fn optional_trimmed_str(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn resolve_secret(obj: &Map<String, Value>, existing: Option<&Value>, key: &str) -> Option<String> {
    optional_trimmed_str(obj, key).or_else(|| existing_secret(existing, key))
}

fn resolve_optional_secret(
    obj: &Map<String, Value>,
    existing: Option<&Value>,
    key: &str,
) -> Option<String> {
    match obj.get(key) {
        Some(Value::Null) => None,
        Some(_) => optional_trimmed_str(obj, key).or_else(|| existing_secret(existing, key)),
        None => existing_secret(existing, key),
    }
}

fn existing_secret(existing: Option<&Value>, key: &str) -> Option<String> {
    existing
        .and_then(|ex| ex.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn normalize_api_base_url(obj: &Map<String, Value>) -> Result<String, ChannelConfigError> {
    let raw = optional_trimmed_str(obj, "api_base_url")
        .unwrap_or_else(|| DEFAULT_API_BASE_URL.to_string());
    let parsed =
        validate_base_url_strict(&raw, None, true, &["http", "https"]).map_err(|message| {
            ChannelConfigError::Invalid {
                field: "api_base_url".to_string(),
                message,
            }
        })?;
    Ok(parsed.to_string().trim_end_matches('/').to_string())
}

fn normalize_proxy_mode(obj: &Map<String, Value>) -> Result<String, ChannelConfigError> {
    let mode = optional_trimmed_str(obj, "proxy_mode")
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "system".to_string());
    if !matches!(mode.as_str(), "system" | "custom" | "direct") {
        return Err(ChannelConfigError::Invalid {
            field: "proxy_mode".to_string(),
            message: format!("unsupported proxy_mode '{mode}'"),
        });
    }
    Ok(mode)
}

fn normalize_thread_id(obj: &Map<String, Value>) -> Result<Option<String>, ChannelConfigError> {
    let Some(raw) = optional_trimmed_str(obj, "message_thread_id") else {
        return Ok(None);
    };
    raw.parse::<i64>()
        .map_err(|_| ChannelConfigError::Invalid {
            field: "message_thread_id".to_string(),
            message: "must be an integer".to_string(),
        })?;
    Ok(Some(raw))
}
