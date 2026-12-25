pub use crate::notification_redact::redact_notification_text;
use crate::{MediaId, UserId};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::str::FromStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationCategory {
    Subscribe,
    Download,
    Transfer,
    Library,
    Site,
    Plugin,
    Other,
}

impl NotificationCategory {
    const ALL: [Self; 7] = [
        Self::Subscribe,
        Self::Download,
        Self::Transfer,
        Self::Library,
        Self::Site,
        Self::Plugin,
        Self::Other,
    ];

    pub fn all() -> &'static [Self] {
        &Self::ALL
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Subscribe => "subscribe",
            Self::Download => "download",
            Self::Transfer => "transfer",
            Self::Library => "library",
            Self::Site => "site",
            Self::Plugin => "plugin",
            Self::Other => "other",
        }
    }

    pub fn default_enabled(&self) -> bool {
        !matches!(self, Self::Library)
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Subscribe => "订阅",
            Self::Download => "下载",
            Self::Transfer => "转移与入库",
            Self::Library => "媒体库与删除",
            Self::Site => "站点与维护",
            Self::Plugin => "插件",
            Self::Other => "其他",
        }
    }
}

impl FromStr for NotificationCategory {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "subscribe" => Ok(Self::Subscribe),
            "download" => Ok(Self::Download),
            "transfer" => Ok(Self::Transfer),
            "library" => Ok(Self::Library),
            "site" => Ok(Self::Site),
            "plugin" => Ok(Self::Plugin),
            "other" => Ok(Self::Other),
            other => Err(format!("unknown notification category '{other}'")),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationSeverity {
    #[default]
    Info,
    Warning,
    Error,
}

impl NotificationSeverity {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

impl FromStr for NotificationSeverity {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "info" => Ok(Self::Info),
            "warning" => Ok(Self::Warning),
            "error" => Ok(Self::Error),
            other => Err(format!("unknown notification severity '{other}'")),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationChannelStatus {
    #[default]
    Active,
    Stale,
    Error,
}

impl NotificationChannelStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Stale => "stale",
            Self::Error => "error",
        }
    }
}

impl FromStr for NotificationChannelStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "active" => Ok(Self::Active),
            "stale" => Ok(Self::Stale),
            "error" => Ok(Self::Error),
            other => Err(format!("unknown notification channel status '{other}'")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationDeliveryStatus {
    Delivered,
    Failed,
    Unknown,
    Dropped,
}

impl NotificationDeliveryStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Delivered => "delivered",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
            Self::Dropped => "dropped",
        }
    }
}

impl FromStr for NotificationDeliveryStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "delivered" => Ok(Self::Delivered),
            "failed" => Ok(Self::Failed),
            "unknown" => Ok(Self::Unknown),
            "dropped" => Ok(Self::Dropped),
            other => Err(format!("unknown notification delivery status '{other}'")),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationOwnerScope {
    #[default]
    Global,
    User,
}

impl NotificationOwnerScope {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::User => "user",
        }
    }
}

impl FromStr for NotificationOwnerScope {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "global" => Ok(Self::Global),
            "user" => Ok(Self::User),
            other => Err(format!("unknown notification owner scope '{other}'")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelBindingMode {
    Form,
    FormWithPairing,
    QrFlow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelFieldKind {
    Text,
    Password,
    Select,
    Bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelFieldOption {
    pub value: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelFieldSpec {
    pub key: String,
    pub label: String,
    pub secret: bool,
    pub required: bool,
    pub placeholder: Option<String>,
    pub help: Option<String>,
    pub kind: ChannelFieldKind,
    pub options: Vec<ChannelFieldOption>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelCapabilities {
    pub outbound: bool,
    pub inbound: bool,
    pub photo: bool,
    pub interactive_buttons: bool,
    pub binding_mode: ChannelBindingMode,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelKindDescriptor {
    pub kind: String,
    pub display_name: String,
    pub description: String,
    pub capabilities: ChannelCapabilities,
    pub fields: Vec<ChannelFieldSpec>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategorySubscription {
    pub categories: Vec<NotificationCategory>,
    pub plugin_ids: Option<Vec<String>>,
}

impl CategorySubscription {
    pub fn default_subscription() -> Self {
        Self {
            categories: NotificationCategory::all()
                .iter()
                .copied()
                .filter(NotificationCategory::default_enabled)
                .collect(),
            plugin_ids: None,
        }
    }

    pub fn matches(&self, category: NotificationCategory, source_plugin_id: Option<&str>) -> bool {
        if !self.categories.contains(&category) {
            return false;
        }
        if category == NotificationCategory::Plugin
            && let Some(allowlist) = &self.plugin_ids
        {
            return source_plugin_id.is_some_and(|pid| allowlist.iter().any(|entry| entry == pid));
        }
        true
    }
}

impl Default for CategorySubscription {
    fn default() -> Self {
        Self::default_subscription()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PosterSource {
    Media(MediaId),
    LocalPath(PathBuf),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultNotificationImageMode {
    #[default]
    Builtin,
    Upload,
    Url,
    None,
}

impl DefaultNotificationImageMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Upload => "upload",
            Self::Url => "url",
            Self::None => "none",
        }
    }
}

impl FromStr for DefaultNotificationImageMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "builtin" => Ok(Self::Builtin),
            "upload" => Ok(Self::Upload),
            "url" => Ok(Self::Url),
            "none" => Ok(Self::None),
            other => Err(format!("unknown default notification image mode '{other}'")),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationSettings {
    pub default_image_mode: DefaultNotificationImageMode,
    pub default_image_url: Option<String>,
    pub has_uploaded_image: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationMessage {
    pub event_id: String,
    pub category: NotificationCategory,
    pub event_kind: String,
    pub severity: NotificationSeverity,
    pub title: String,
    pub body: String,
    pub poster: Option<PosterSource>,
    pub deep_link: Option<String>,
    pub owner_user_id: Option<UserId>,
    pub source_plugin_id: Option<String>,
    pub dedupe_key: Option<String>,
    pub occurred_at_ms: i64,
}

impl NotificationMessage {
    pub const MAX_TITLE_CHARS: usize = 256;
    pub const MAX_BODY_CHARS: usize = 4096;
    pub const MAX_DEEP_LINK_CHARS: usize = 512;

    pub fn sanitized_for_delivery(&self) -> Self {
        let title = truncate_chars(
            &redact_notification_text(&self.title),
            Self::MAX_TITLE_CHARS,
        );
        let body = truncate_chars(&redact_notification_text(&self.body), Self::MAX_BODY_CHARS);
        let deep_link = self.deep_link.as_deref().and_then(sanitize_deep_link);
        Self {
            event_id: self.event_id.clone(),
            category: self.category,
            event_kind: self.event_kind.clone(),
            severity: self.severity,
            title,
            body,
            poster: self.poster.clone(),
            deep_link,
            owner_user_id: self.owner_user_id,
            source_plugin_id: self.source_plugin_id.clone(),
            dedupe_key: self.dedupe_key.clone(),
            occurred_at_ms: self.occurred_at_ms,
        }
    }
}

fn sanitize_deep_link(raw: &str) -> Option<String> {
    let stripped: String = raw.chars().filter(|ch| !ch.is_control()).collect();
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        return None;
    }
    let redacted = redact_notification_text(trimmed);
    let capped = truncate_chars(&redacted, NotificationMessage::MAX_DEEP_LINK_CHARS);
    (!capped.is_empty()).then_some(capped)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => s[..idx].to_string(),
        None => s.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MediaId, UserId};
    use std::str::FromStr;

    #[test]
    fn notification_category_roundtrip_covers_all_seven_categories() {
        let all = NotificationCategory::all();
        assert_eq!(all.len(), 7);

        let expected = [
            (NotificationCategory::Subscribe, "subscribe", true, "订阅"),
            (NotificationCategory::Download, "download", true, "下载"),
            (
                NotificationCategory::Transfer,
                "transfer",
                true,
                "转移与入库",
            ),
            (
                NotificationCategory::Library,
                "library",
                false,
                "媒体库与删除",
            ),
            (NotificationCategory::Site, "site", true, "站点与维护"),
            (NotificationCategory::Plugin, "plugin", true, "插件"),
            (NotificationCategory::Other, "other", true, "其他"),
        ];

        assert_eq!(all.len(), expected.len());
        for (cat, wire, default_enabled, label) in expected {
            assert!(all.contains(&cat));
            assert_eq!(cat.as_str(), wire);
            assert_eq!(NotificationCategory::from_str(wire).unwrap(), cat);
            assert_eq!(cat.default_enabled(), default_enabled);
            assert_eq!(cat.label(), label);
            let json = serde_json::to_string(&cat).unwrap();
            assert_eq!(json, format!("\"{wire}\""));
            let back: NotificationCategory = serde_json::from_str(&json).unwrap();
            assert_eq!(back, cat);
        }

        assert!(NotificationCategory::from_str("unknown_category").is_err());
        assert!(serde_json::from_str::<NotificationCategory>("\"unknown_category\"").is_err());
    }

    #[test]
    fn category_subscription_filters_by_category_and_optional_plugin_allowlist() {
        let default_sub = CategorySubscription::default_subscription();
        assert!(default_sub.matches(NotificationCategory::Subscribe, None));
        assert!(default_sub.matches(NotificationCategory::Download, None));
        assert!(default_sub.matches(NotificationCategory::Transfer, None));
        assert!(!default_sub.matches(NotificationCategory::Library, None));
        assert!(default_sub.matches(NotificationCategory::Site, None));
        assert!(default_sub.matches(NotificationCategory::Plugin, Some("cm.checkin")));
        assert!(default_sub.matches(NotificationCategory::Other, None));

        let no_other = CategorySubscription {
            categories: vec![
                NotificationCategory::Subscribe,
                NotificationCategory::Plugin,
            ],
            plugin_ids: None,
        };
        assert!(!no_other.matches(NotificationCategory::Other, None));
        assert!(no_other.matches(NotificationCategory::Plugin, Some("cm.checkin")));
        assert!(no_other.matches(NotificationCategory::Plugin, Some("cm.boost")));
        assert!(no_other.matches(NotificationCategory::Plugin, None));

        let restricted = CategorySubscription {
            categories: vec![NotificationCategory::Plugin],
            plugin_ids: Some(vec!["cm.checkin".to_string()]),
        };
        assert!(restricted.matches(NotificationCategory::Plugin, Some("cm.checkin")));
        assert!(!restricted.matches(NotificationCategory::Plugin, Some("cm.boost")));
        assert!(!restricted.matches(NotificationCategory::Plugin, None));
        assert!(!restricted.matches(NotificationCategory::Subscribe, None));
    }

    #[test]
    fn redact_notification_text_strips_bot_tokens_bearer_and_webhook_keys() {
        let raw = concat!(
            "send failed at https://api.telegram.org/bot12345:AASECRET_XYZ/sendMessage ",
            "file https://api.telegram.org/file/bot12345:AASECRET_XYZ/photos/a.jpg ",
            "custom https://tg.proxy.local/bot987654:BBSECRET/getUpdates ",
            "Authorization: Bearer tok_secret_123 ",
            "corpsecret=my_secret_val&access_token=at_999&key=wk_secret_99 ",
            "bot_token=bt_1&bot_secret=bs_2&app_secret=as_3&api_key=ak_4 ",
            "passkey=pk_5&token=tk_6&secret=sc_7&password=pw_8 ",
            "webhook_key=wh_9&encoding_aes_key=aes_10 ",
            "proxy=http://alice:s3cr3t@127.0.0.1:7890 ",
            "status=502 monkey=ok"
        );
        let redacted = redact_notification_text(raw);

        for secret in [
            "12345:AASECRET_XYZ",
            "987654:BBSECRET",
            "tok_secret_123",
            "my_secret_val",
            "at_999",
            "wk_secret_99",
            "bt_1",
            "bs_2",
            "as_3",
            "ak_4",
            "pk_5",
            "tk_6",
            "sc_7",
            "pw_8",
            "wh_9",
            "aes_10",
            "s3cr3t",
        ] {
            assert!(
                !redacted.contains(secret),
                "secret '{secret}' leaked in: {redacted}"
            );
        }

        assert!(redacted.contains("https://api.telegram.org/bot[REDACTED]/sendMessage"));
        assert!(redacted.contains("https://api.telegram.org/file/bot[REDACTED]/photos/a.jpg"));
        assert!(redacted.contains("https://tg.proxy.local/bot[REDACTED]/getUpdates"));
        assert!(redacted.contains("Authorization: Bearer [REDACTED]"));
        assert!(redacted.contains("corpsecret=[REDACTED]"));
        assert!(redacted.contains("access_token=[REDACTED]"));
        assert!(redacted.contains("key=[REDACTED]"));
        assert!(redacted.contains("bot_token=[REDACTED]"));
        assert!(redacted.contains("bot_secret=[REDACTED]"));
        assert!(redacted.contains("app_secret=[REDACTED]"));
        assert!(redacted.contains("api_key=[REDACTED]"));
        assert!(redacted.contains("passkey=[REDACTED]"));
        assert!(redacted.contains("token=[REDACTED]"));
        assert!(redacted.contains("secret=[REDACTED]"));
        assert!(redacted.contains("password=[REDACTED]"));
        assert!(redacted.contains("webhook_key=[REDACTED]"));
        assert!(redacted.contains("encoding_aes_key=[REDACTED]"));
        assert!(redacted.contains("http://alice:***@127.0.0.1:7890"));
        assert!(redacted.contains("status=502"));
        assert!(redacted.contains("monkey=ok"));
        assert!(redacted.contains("/photos/a.jpg"));
    }

    #[test]
    fn redact_notification_text_handles_extra_keys_json_quotes_and_bare_creds() {
        let raw = concat!(
            "notify_token=nt_1 callback_token=ct_2 context_token=cx_3 ",
            "corp_secret=cs_4 secret_key=sk_5 client_secret=cl_6 ",
            "refresh_token=rt_7 webhook_secret=ws_8 aes_key=ak_9 aeskey=ak_10 ",
            r#"{"bot_token":"12345:JSON_TOK","access_token": "at_json_9","password": "my \"secret\" pw"} "#,
            r#"escaped=\"client_secret\":\"esc_sec_42\" "#,
            "app_secret: colon_sec_7 ",
            r#"token="dq_sec_1" secret='sq_sec_2' "#,
            r#"Authorization: Bearer "bearer_dq_3" Bearer 'bearer_sq_4' "#,
            "bare=bob:bare_pw@127.0.0.1:7890 ",
            "email=user@example.com primary_key=1 monkey=1 ",
            "mailto:person@example.com ",
            "foohttps://api.telegram.org/bot11:XX/sendMessage ",
            "https:// https://api.telegram.org/ https://api.telegram.org/bot"
        );
        let redacted = redact_notification_text(raw);

        for secret in [
            "nt_1",
            "ct_2",
            "cx_3",
            "cs_4",
            "sk_5",
            "cl_6",
            "rt_7",
            "ws_8",
            "ak_9",
            "ak_10",
            "12345:JSON_TOK",
            "at_json_9",
            "esc_sec_42",
            "colon_sec_7",
            "dq_sec_1",
            "sq_sec_2",
            "bearer_dq_3",
            "bearer_sq_4",
            "bare_pw",
        ] {
            assert!(
                !redacted.contains(secret),
                "secret '{secret}' leaked in: {redacted}"
            );
        }
        assert!(
            !redacted.contains(r#"my \"secret\" pw"#),
            "escaped quoted password leaked in: {redacted}"
        );

        assert!(redacted.contains("notify_token=[REDACTED]"));
        assert!(redacted.contains("callback_token=[REDACTED]"));
        assert!(redacted.contains("context_token=[REDACTED]"));
        assert!(redacted.contains("corp_secret=[REDACTED]"));
        assert!(redacted.contains("secret_key=[REDACTED]"));
        assert!(redacted.contains("client_secret=[REDACTED]"));
        assert!(redacted.contains("refresh_token=[REDACTED]"));
        assert!(redacted.contains("webhook_secret=[REDACTED]"));
        assert!(redacted.contains("aes_key=[REDACTED]"));
        assert!(redacted.contains("aeskey=[REDACTED]"));
        assert!(redacted.contains(r#""bot_token":"[REDACTED]""#));
        assert!(redacted.contains(r#""access_token": "[REDACTED]""#));
        assert!(redacted.contains(r#""password": "[REDACTED]""#));
        assert!(redacted.contains(r#"\"client_secret\":\"[REDACTED]\""#));
        assert!(redacted.contains("app_secret: [REDACTED]"));
        assert!(redacted.contains(r#"token="[REDACTED]""#));
        assert!(redacted.contains("secret='[REDACTED]'"));
        assert!(redacted.contains(r#"Authorization: Bearer "[REDACTED]""#));
        assert!(redacted.contains("Bearer '[REDACTED]'"));
        assert!(redacted.contains("bare=bob:***@127.0.0.1:7890"));
        assert!(redacted.contains("email=user@example.com"));
        assert!(redacted.contains("mailto:person@example.com"));
        assert!(redacted.contains("primary_key=1"));
        assert!(redacted.contains("monkey=1"));
        assert!(redacted.contains("foohttps://api.telegram.org/bot11:XX/sendMessage"));
    }

    #[test]
    fn notification_message_sanitized_truncates_utf8_safely_and_redacts() {
        let title_prefix = "🎬".repeat(240);
        let title = format!("{title_prefix} Bearer super_secret_title_token tail");
        let body_prefix = "中文通知内容".repeat(700); // 4200 chars
        let body = format!("{body_prefix} key=body_secret");

        let msg = NotificationMessage {
            event_id: "evt-1".to_string(),
            category: NotificationCategory::Transfer,
            event_kind: "transfer.completed".to_string(),
            severity: NotificationSeverity::Info,
            title,
            body,
            poster: Some(PosterSource::Media(MediaId::new())),
            deep_link: Some("/media/123".to_string()),
            owner_user_id: Some(UserId::new()),
            source_plugin_id: None,
            dedupe_key: Some("transfer:1".to_string()),
            occurred_at_ms: 1_700_000_000_000,
        };

        let sanitized = msg.sanitized_for_delivery();
        assert_eq!(sanitized.title.chars().count(), 256);
        assert_eq!(sanitized.body.chars().count(), 4096);
        assert!(!sanitized.title.contains("super_secret_title_token"));
        assert!(sanitized.title.contains("Bearer"));
        assert!(!sanitized.body.contains("body_secret"));
        assert_eq!(sanitized.event_id, "evt-1");
        assert_eq!(sanitized.category, NotificationCategory::Transfer);
        assert_eq!(sanitized.event_kind, "transfer.completed");
        assert_eq!(sanitized.deep_link.as_deref(), Some("/media/123"));
        assert_eq!(sanitized.poster, msg.poster);
        assert_eq!(sanitized.owner_user_id, msg.owner_user_id);

        // Secret inside short title/body is fully redacted too.
        let short_msg = NotificationMessage {
            title: "Error: token=abc123".to_string(),
            body: "Call https://api.telegram.org/bot99:ZZSECRET/sendMessage failed".to_string(),
            ..msg
        };
        let short_sanitized = short_msg.sanitized_for_delivery();
        assert_eq!(short_sanitized.title, "Error: token=[REDACTED]");
        assert_eq!(
            short_sanitized.body,
            "Call https://api.telegram.org/bot[REDACTED]/sendMessage failed"
        );
    }

    #[test]
    fn sanitize_deep_link_strips_controls_redacts_and_caps_at_512_chars() {
        let base = NotificationMessage {
            event_id: "evt-dl".to_string(),
            category: NotificationCategory::Other,
            event_kind: "other.test".to_string(),
            severity: NotificationSeverity::Info,
            title: "t".to_string(),
            body: "b".to_string(),
            poster: None,
            deep_link: Some("https://example.com/ok\r\nX-Inject:1\x07?token=dl_secret".to_string()),
            owner_user_id: None,
            source_plugin_id: None,
            dedupe_key: None,
            occurred_at_ms: 0,
        };
        let sanitized = base.sanitized_for_delivery();
        let dl = sanitized.deep_link.expect("deep_link should remain");
        assert!(!dl.contains('\r') && !dl.contains('\n') && !dl.contains('\x07'));
        assert!(!dl.contains("dl_secret"));
        assert!(dl.contains("token=[REDACTED]"));

        let long_msg = NotificationMessage {
            deep_link: Some(format!("https://example.com/{}", "a".repeat(600))),
            ..base.clone()
        };
        assert_eq!(
            long_msg
                .sanitized_for_delivery()
                .deep_link
                .unwrap()
                .chars()
                .count(),
            512
        );

        let only_ctrl = NotificationMessage {
            deep_link: Some("\r\n\t\x00".to_string()),
            ..base
        };
        assert_eq!(only_ctrl.sanitized_for_delivery().deep_link, None);
    }

    #[test]
    fn redact_notification_text_masks_basic_auth_and_tracker_secret_keys() {
        let raw = concat!(
            "Authorization: Basic dXNlcjpzZWNyZXQ= ",
            "authkey=ak_secret_1&torrent_pass=tp_secret_2&downhash=dh_secret_3 ",
            "rsskey=rk_secret_4&sign=sg_secret_5 ",
            "signature=keep_sig signal=keep_signal design=keep_design"
        );
        let redacted = redact_notification_text(raw);
        for secret in [
            "dXNlcjpzZWNyZXQ=",
            "ak_secret_1",
            "tp_secret_2",
            "dh_secret_3",
            "rk_secret_4",
            "sg_secret_5",
        ] {
            assert!(
                !redacted.contains(secret),
                "secret '{secret}' leaked in: {redacted}"
            );
        }
        assert!(redacted.contains("Authorization: Basic [REDACTED]"));
        assert!(redacted.contains("authkey=[REDACTED]"));
        assert!(redacted.contains("torrent_pass=[REDACTED]"));
        assert!(redacted.contains("downhash=[REDACTED]"));
        assert!(redacted.contains("rsskey=[REDACTED]"));
        assert!(redacted.contains("sign=[REDACTED]"));
        assert!(redacted.contains("signature=keep_sig"));
        assert!(redacted.contains("signal=keep_signal"));
        assert!(redacted.contains("design=keep_design"));
    }
}
