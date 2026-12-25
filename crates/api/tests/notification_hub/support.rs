//! Shared fakes and builders for `notification_hub` integration tests.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use api::Store;
use api::blocking_budget::BlockingBudget;
use api::media_posters::{MediaPosterSource, PosterBytes, PosterError};
use api::notifications::default_image::DefaultImageFetcher;
use api::notifications::driver::{
    BoxFuture, ChannelAccountRuntime, ChannelConfigError, ChannelDriver, ChannelRegistry,
    DeliveryOutcome, InboundContext, OutboundTarget, RenderedOutbound, SendContext,
};
use api::notifications::hub::NotificationHub;
use domain::{
    CategorySubscription, ChannelBindingMode, ChannelCapabilities, ChannelKindDescriptor, MediaId,
    NotificationCategory, NotificationChannelId, NotificationMessage, NotificationOwnerScope,
    NotificationSeverity, PosterSource,
};
use parking_lot::Mutex;
use serde_json::Value;
use store::NewNotificationChannel;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
pub struct RecordedSend {
    pub channel_id: NotificationChannelId,
    pub target_chat_id: String,
    pub msg: RenderedOutbound,
}

#[derive(Clone)]
pub struct FakeDriver {
    kind: String,
    photo: bool,
    inbound: bool,
    sends: Arc<Mutex<Vec<RecordedSend>>>,
    outcomes: Arc<Mutex<VecDeque<DeliveryOutcome>>>,
    pub inbound_spawns: Arc<AtomicUsize>,
    pub inbound_contexts: Arc<Mutex<Vec<InboundContext>>>,
    block_gate: Option<Arc<Notify>>,
    entered: Option<Arc<Notify>>,
}

impl FakeDriver {
    pub fn new(kind: &str) -> Self {
        Self {
            kind: kind.to_string(),
            photo: false,
            inbound: false,
            sends: Arc::new(Mutex::new(Vec::new())),
            outcomes: Arc::new(Mutex::new(VecDeque::new())),
            inbound_spawns: Arc::new(AtomicUsize::new(0)),
            inbound_contexts: Arc::new(Mutex::new(Vec::new())),
            block_gate: None,
            entered: None,
        }
    }

    pub fn with_photo(mut self) -> Self {
        self.photo = true;
        self
    }

    pub fn with_inbound(mut self) -> Self {
        self.inbound = true;
        self
    }

    pub fn with_block(mut self, entered: Arc<Notify>, gate: Arc<Notify>) -> Self {
        self.entered = Some(entered);
        self.block_gate = Some(gate);
        self
    }

    pub fn push_outcomes(&self, list: Vec<DeliveryOutcome>) {
        let mut guard = self.outcomes.lock();
        for o in list {
            guard.push_back(o);
        }
    }

    pub fn recorded(&self) -> Vec<RecordedSend> {
        self.sends.lock().clone()
    }
}

impl ChannelDriver for FakeDriver {
    fn descriptor(&self) -> ChannelKindDescriptor {
        ChannelKindDescriptor {
            kind: self.kind.clone(),
            display_name: format!("Fake {}", self.kind),
            description: "Test channel driver".into(),
            capabilities: ChannelCapabilities {
                outbound: true,
                inbound: self.inbound,
                photo: self.photo,
                interactive_buttons: false,
                binding_mode: ChannelBindingMode::Form,
            },
            fields: Vec::new(),
        }
    }

    fn validate_and_normalize_config(
        &self,
        raw: &Value,
        _existing: Option<&Value>,
    ) -> Result<Value, ChannelConfigError> {
        Ok(raw.clone())
    }

    fn redact_config(&self, config: &Value) -> Value {
        config.clone()
    }

    fn send<'a>(
        &'a self,
        _ctx: &'a SendContext,
        account: &'a ChannelAccountRuntime,
        target: &'a OutboundTarget,
        msg: &'a RenderedOutbound,
    ) -> BoxFuture<'a, DeliveryOutcome> {
        let sends = self.sends.clone();
        let outcomes = self.outcomes.clone();
        let block_gate = self.block_gate.clone();
        let entered = self.entered.clone();
        let record = RecordedSend {
            channel_id: account.id,
            target_chat_id: target.chat_id.clone(),
            msg: msg.clone(),
        };
        Box::pin(async move {
            sends.lock().push(record);
            if let Some(notify) = entered {
                notify.notify_waiters();
            }
            if let Some(gate) = block_gate {
                gate.notified().await;
            }
            outcomes
                .lock()
                .pop_front()
                .unwrap_or(DeliveryOutcome::Delivered)
        })
    }

    fn spawn_inbound(
        &self,
        ctx: InboundContext,
        _account: ChannelAccountRuntime,
        cancel: CancellationToken,
    ) -> Option<JoinHandle<()>> {
        if !self.inbound {
            return None;
        }
        self.inbound_spawns.fetch_add(1, Ordering::SeqCst);
        self.inbound_contexts.lock().push(ctx);
        Some(tokio::spawn(async move {
            cancel.cancelled().await;
        }))
    }
}

pub struct FakePosters {
    poster: Mutex<Option<(MediaId, PosterBytes)>>,
}

impl FakePosters {
    pub fn empty() -> Self {
        Self {
            poster: Mutex::new(None),
        }
    }

    pub fn with_media(id: MediaId, content_type: &str, bytes: Vec<u8>) -> Self {
        Self {
            poster: Mutex::new(Some((
                id,
                PosterBytes {
                    content_type: content_type.to_string(),
                    bytes: Arc::from(bytes),
                },
            ))),
        }
    }
}

#[async_trait::async_trait]
impl MediaPosterSource for FakePosters {
    async fn cached(&self, media_id: MediaId) -> Result<Option<PosterBytes>, PosterError> {
        Ok(self
            .poster
            .lock()
            .as_ref()
            .filter(|(id, _)| *id == media_id)
            .map(|(_, pb)| pb.clone()))
    }

    async fn get(&self, media_id: MediaId) -> Result<PosterBytes, PosterError> {
        self.cached(media_id).await?.ok_or(PosterError::NotFound)
    }
}

pub struct StubImageFetcher;

impl DefaultImageFetcher for StubImageFetcher {
    fn fetch(
        &self,
        _url: &url::Url,
        _self_listen: Option<SocketAddr>,
    ) -> Result<(Vec<u8>, String), String> {
        Err("stub fetcher should not hit network".into())
    }
}

pub fn msg(
    event_id: &str,
    category: NotificationCategory,
    dedupe_key: Option<&str>,
    poster: Option<PosterSource>,
) -> NotificationMessage {
    NotificationMessage {
        event_id: event_id.to_string(),
        category,
        event_kind: format!("{}.test", category.as_str()),
        severity: NotificationSeverity::Info,
        title: format!("Title {event_id}"),
        body: format!("Body {event_id}"),
        poster,
        deep_link: None,
        owner_user_id: None,
        source_plugin_id: None,
        dedupe_key: dedupe_key.map(str::to_string),
        occurred_at_ms: 1_700_000_000_000,
    }
}

pub fn create_channel(
    store: &Store,
    kind: &str,
    name: &str,
    categories: CategorySubscription,
    interactive_enabled: bool,
    config: Value,
) -> NotificationChannelId {
    store
        .create_notification_channel(&NewNotificationChannel {
            id: None,
            kind: kind.to_string(),
            name: name.to_string(),
            enabled: true,
            interactive_enabled,
            categories,
            config_json: config.to_string(),
            state_json: None,
            owner_scope: NotificationOwnerScope::Global,
            owner_user_id: None,
        })
        .unwrap()
        .id
}

pub fn make_hub(
    store: Arc<Store>,
    registry: ChannelRegistry,
    posters: Arc<dyn MediaPosterSource>,
    writable: bool,
    self_listen: Option<SocketAddr>,
) -> NotificationHub {
    NotificationHub::for_test(
        store,
        Arc::new(registry),
        posters,
        Arc::new(BlockingBudget::new(4)),
        self_listen,
        Arc::new(AtomicBool::new(writable)),
        Some(Arc::new(StubImageFetcher)),
    )
}

pub async fn wait_for(timeout: Duration, mut pred: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !pred() {
        assert!(Instant::now() < deadline, "timed out waiting for condition");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
