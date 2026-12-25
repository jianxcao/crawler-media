//! Pluggable channel driver contract and runtime registry.

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use domain::{
    CategorySubscription, ChannelKindDescriptor, NotificationCategory, NotificationChannelId,
    NotificationChannelStatus, NotificationSeverity,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::NotifyTransport;
use crate::Store;
use crate::blocking_budget::BlockingBudget;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type InboundHandler = Arc<dyn Fn(InboundMessage) -> BoxFuture<'static, ()> + Send + Sync>;
pub type StateUpdateCallback = Arc<dyn Fn(NotificationChannelId, Value) + Send + Sync>;
pub type StatusChangeCallback =
    Arc<dyn Fn(NotificationChannelId, NotificationChannelStatus, Option<String>) + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryOutcome {
    Delivered,
    Retryable {
        retry_after_ms: Option<u64>,
        reason: String,
    },
    Permanent {
        reason: String,
        auth_invalid: bool,
    },
    Unknown {
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundButton {
    pub label: String,
    pub callback_data: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PosterImage {
    pub bytes: Vec<u8>,
    pub content_type: String,
    pub filename: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedOutbound {
    pub event_id: String,
    pub category: NotificationCategory,
    pub event_kind: String,
    pub severity: NotificationSeverity,
    pub title: String,
    pub body: String,
    pub poster: Option<PosterImage>,
    pub deep_link: Option<String>,
    pub buttons: Vec<Vec<OutboundButton>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundTarget {
    pub chat_id: String,
    pub thread_id: Option<String>,
    pub platform_user_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelAccountRuntime {
    pub id: NotificationChannelId,
    pub kind: String,
    pub name: String,
    pub enabled: bool,
    pub interactive_enabled: bool,
    pub categories: CategorySubscription,
    pub config: Value,
    pub state: Value,
    pub status: NotificationChannelStatus,
    pub revision: i64,
}

impl ChannelAccountRuntime {
    pub fn use_default_image(&self) -> bool {
        self.config
            .get("use_default_image")
            .and_then(Value::as_bool)
            .unwrap_or(true)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboundCallback {
    pub callback_id: String,
    pub data: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboundMessage {
    pub channel_id: NotificationChannelId,
    pub message_id: String,
    pub platform_user_id: String,
    pub chat_id: String,
    pub thread_id: Option<String>,
    pub display_name: Option<String>,
    pub text: Option<String>,
    pub callback: Option<InboundCallback>,
    pub received_at_ms: i64,
}

#[derive(Clone)]
pub struct SendContext {
    pub self_listen: Option<SocketAddr>,
    pub http_work: Arc<BlockingBudget>,
    pub on_state_update: StateUpdateCallback,
}

#[derive(Clone)]
pub struct InboundContext {
    pub store: Arc<Store>,
    pub self_listen: Option<SocketAddr>,
    pub on_inbound: InboundHandler,
    pub on_state_update: StateUpdateCallback,
    pub on_status_change: StatusChangeCallback,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChannelConfigError {
    #[error("missing required field '{field}'")]
    MissingField { field: String },
    #[error("invalid field '{field}': {message}")]
    Invalid { field: String, message: String },
    #[error("unknown channel kind '{0}'")]
    UnknownKind(String),
    #[error("{0}")]
    Other(String),
}

pub trait ChannelDriver: Send + Sync {
    fn descriptor(&self) -> ChannelKindDescriptor;

    fn validate_and_normalize_config(
        &self,
        raw: &Value,
        existing: Option<&Value>,
    ) -> Result<Value, ChannelConfigError>;

    fn redact_config(&self, config: &Value) -> Value;

    fn send<'a>(
        &'a self,
        ctx: &'a SendContext,
        account: &'a ChannelAccountRuntime,
        target: &'a OutboundTarget,
        msg: &'a RenderedOutbound,
    ) -> BoxFuture<'a, DeliveryOutcome>;

    fn spawn_inbound(
        &self,
        _ctx: InboundContext,
        _account: ChannelAccountRuntime,
        _cancel: CancellationToken,
    ) -> Option<JoinHandle<()>> {
        None
    }

    fn requires_persistent_connection(&self) -> bool {
        false
    }

    fn test_connection<'a>(
        &'a self,
        ctx: &'a SendContext,
        account: &'a ChannelAccountRuntime,
        target: &'a OutboundTarget,
        poster: Option<&'a PosterImage>,
    ) -> BoxFuture<'a, DeliveryOutcome> {
        let msg = RenderedOutbound {
            event_id: format!("test-{}", uuid::Uuid::new_v4()),
            category: NotificationCategory::Other,
            event_kind: "other.test".to_string(),
            severity: NotificationSeverity::Info,
            title: "crawler-media 测试通知".to_string(),
            body: "通知配置已生效，后续将按已勾选分类发送消息。".to_string(),
            poster: poster.cloned(),
            deep_link: None,
            buttons: Vec::new(),
        };
        Box::pin(async move { self.send(ctx, account, target, &msg).await })
    }
}

#[derive(Default)]
pub struct ChannelRegistry {
    drivers: HashMap<String, Arc<dyn ChannelDriver>>,
    order: Vec<String>,
}

impl ChannelRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_builtins(notify_transport: Arc<dyn NotifyTransport>) -> Self {
        let mut registry = Self::new();
        super::drivers::register_builtins(&mut registry, notify_transport);
        registry
    }

    pub fn register(&mut self, driver: Arc<dyn ChannelDriver>) -> &mut Self {
        let kind = driver.descriptor().kind;
        if !self.drivers.contains_key(&kind) {
            self.order.push(kind.clone());
        }
        self.drivers.insert(kind, driver);
        self
    }

    pub fn get(&self, kind: &str) -> Option<Arc<dyn ChannelDriver>> {
        self.drivers.get(kind).cloned()
    }

    pub fn descriptors(&self) -> Vec<ChannelKindDescriptor> {
        self.order
            .iter()
            .filter_map(|kind| self.drivers.get(kind).map(|d| d.descriptor()))
            .collect()
    }
}
