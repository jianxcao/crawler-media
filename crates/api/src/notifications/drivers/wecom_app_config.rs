//! Configuration parsing, validation, secret redaction, and field descriptors
//! for the Enterprise WeChat (`wecom_app`) self-built application driver.

use domain::{ChannelFieldKind, ChannelFieldOption, ChannelFieldSpec};
use serde_json::{Map, Value};
use sha1::{Digest, Sha1};

use super::telegram_http::parse_proxy;
use super::url_guard::validate_base_url_strict;
use super::wecom_crypto::decode_aes_key;
use crate::notifications::driver::{ChannelConfigError, DeliveryOutcome};

pub const DEFAULT_API_BASE_URL: &str = "https://qyapi.weixin.qq.com";

#[derive(Clone)]
pub(super) struct WecomAppConfig {
    pub(super) corp_id: String,
    pub(super) agent_id: i64,
    pub(super) app_secret: String,
    pub(super) to_user: String,
    pub(super) api_base_url: String,
    pub(super) proxy_mode: String,
    pub(super) custom_proxy_url: Option<String>,
}

impl WecomAppConfig {
    pub(super) fn from_value(value: &Value) -> Result<Self, DeliveryOutcome> {
        let get_str = |k: &str| {
            value
                .get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let corp_id = get_str("corp_id").ok_or_else(|| DeliveryOutcome::Permanent {
            reason: "wecom_app corp_id is missing".to_string(),
            auth_invalid: true,
        })?;
        let app_secret = get_str("app_secret").ok_or_else(|| DeliveryOutcome::Permanent {
            reason: "wecom_app app_secret is missing".to_string(),
            auth_invalid: true,
        })?;
        let agent_id_raw = get_str("agent_id").ok_or_else(|| DeliveryOutcome::Permanent {
            reason: "wecom_app agent_id is missing".to_string(),
            auth_invalid: false,
        })?;
        let agent_id = agent_id_raw
            .parse::<i64>()
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(|| DeliveryOutcome::Permanent {
                reason: "wecom_app agent_id must be a positive integer".to_string(),
                auth_invalid: false,
            })?;
        Ok(Self {
            corp_id,
            agent_id,
            app_secret,
            to_user: get_str("to_user").unwrap_or_else(|| "@all".to_string()),
            api_base_url: get_str("api_base_url")
                .unwrap_or_else(|| DEFAULT_API_BASE_URL.to_string())
                .trim_end_matches('/')
                .to_string(),
            proxy_mode: get_str("proxy_mode")
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_else(|| "system".to_string()),
            custom_proxy_url: get_str("custom_proxy_url"),
        })
    }

    pub(super) fn token_fingerprint(&self) -> [u8; 20] {
        let mut hasher = Sha1::new();
        hasher.update(self.api_base_url.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.corp_id.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.app_secret.as_bytes());
        hasher.finalize().into()
    }
}

pub(super) fn validate_and_normalize_config(
    raw: &Value,
    existing: Option<&Value>,
) -> Result<Value, ChannelConfigError> {
    let obj = raw
        .as_object()
        .ok_or_else(|| ChannelConfigError::Other("config must be a JSON object".into()))?;
    let corp_id = required_trimmed_str(obj, "corp_id")?;
    let agent_id_raw = required_trimmed_str(obj, "agent_id")?;
    let agent_id = agent_id_raw
        .parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| ChannelConfigError::Invalid {
            field: "agent_id".to_string(),
            message: "must be a positive integer".to_string(),
        })?;
    let app_secret = resolve_secret(obj, existing, "app_secret").ok_or_else(|| {
        ChannelConfigError::MissingField {
            field: "app_secret".to_string(),
        }
    })?;
    let to_user = optional_trimmed_str(obj, "to_user").unwrap_or_else(|| "@all".to_string());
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
    let callback_token = resolve_optional_secret(obj, existing, "callback_token");
    let encoding_aes_key = resolve_optional_secret(obj, existing, "encoding_aes_key");
    if let Some(ref key) = encoding_aes_key {
        decode_aes_key(key).map_err(|err| ChannelConfigError::Invalid {
            field: "encoding_aes_key".to_string(),
            message: err.to_string(),
        })?;
    }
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
    out.insert("corp_id".to_string(), Value::String(corp_id));
    out.insert("agent_id".to_string(), Value::String(agent_id.to_string()));
    out.insert("app_secret".to_string(), Value::String(app_secret));
    out.insert("to_user".to_string(), Value::String(to_user));
    out.insert("api_base_url".to_string(), Value::String(api_base_url));
    out.insert("proxy_mode".to_string(), Value::String(proxy_mode));
    if let Some(proxy) = custom_proxy_url {
        out.insert("custom_proxy_url".to_string(), Value::String(proxy));
    }
    if let Some(cb) = callback_token {
        out.insert("callback_token".to_string(), Value::String(cb));
    }
    if let Some(aes) = encoding_aes_key {
        out.insert("encoding_aes_key".to_string(), Value::String(aes));
    }
    out.insert(
        "use_default_image".to_string(),
        Value::Bool(use_default_image),
    );
    Ok(Value::Object(out))
}

pub(super) fn redact_config(config: &Value) -> Value {
    let mut out = config.as_object().cloned().unwrap_or_else(Map::new);
    mask_secret_bool(&mut out, "app_secret", "has_app_secret");
    mask_secret_bool(&mut out, "callback_token", "has_callback_token");
    mask_secret_bool(&mut out, "encoding_aes_key", "has_encoding_aes_key");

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

pub(super) fn wecom_app_fields() -> Vec<ChannelFieldSpec> {
    vec![
        text_field(
            "corp_id",
            "企业 ID (CorpID)",
            true,
            Some("ww1234567890abcdef"),
            None,
        ),
        text_field(
            "agent_id",
            "应用 AgentId",
            true,
            Some("1000002"),
            Some("企业微信自建应用的正整数 AgentId"),
        ),
        secret_field(
            "app_secret",
            "应用 Secret",
            true,
            "编辑时留空保留已保存的 Secret",
        ),
        text_field(
            "to_user",
            "接收成员",
            false,
            Some("@all"),
            Some("默认 @all，多名成员用 | 分隔"),
        ),
        text_field(
            "api_base_url",
            "API 地址",
            false,
            Some(DEFAULT_API_BASE_URL),
            Some("可填写反代地址以绕开固定公网 IP 白名单限制"),
        ),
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
        secret_field(
            "custom_proxy_url",
            "自定义代理地址",
            false,
            "代理模式为自定义时必填；编辑时留空保留已保存的值",
        ),
        secret_field(
            "callback_token",
            "回调 Token（可选）",
            false,
            "用于校验企业微信消息回调签名",
        ),
        secret_field(
            "encoding_aes_key",
            "回调 EncodingAESKey（可选）",
            false,
            "43 位 Base64 字符，用于加解密回调消息",
        ),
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

fn text_field(
    key: &str,
    label: &str,
    required: bool,
    placeholder: Option<&str>,
    help: Option<&str>,
) -> ChannelFieldSpec {
    ChannelFieldSpec {
        key: key.to_string(),
        label: label.to_string(),
        secret: false,
        required,
        placeholder: placeholder.map(str::to_string),
        help: help.map(str::to_string),
        kind: ChannelFieldKind::Text,
        options: Vec::new(),
    }
}

fn secret_field(key: &str, label: &str, required: bool, help: &str) -> ChannelFieldSpec {
    ChannelFieldSpec {
        key: key.to_string(),
        label: label.to_string(),
        secret: true,
        required,
        placeholder: None,
        help: Some(help.to_string()),
        kind: ChannelFieldKind::Password,
        options: Vec::new(),
    }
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

fn mask_secret_bool(out: &mut Map<String, Value>, key: &str, has_key: &str) {
    let present = out
        .remove(key)
        .and_then(|v| v.as_str().map(|s| !s.trim().is_empty()))
        .unwrap_or(false);
    out.insert(has_key.to_string(), Value::Bool(present));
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
            message: "must be one of: system, custom, direct".to_string(),
        });
    }
    Ok(mode)
}
