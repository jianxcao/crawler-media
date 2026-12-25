//! Bounded async Notification & Messaging Hub.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use domain::{NotificationChannelId, NotificationChannelStatus, NotificationMessage};
use parking_lot::{Mutex, RwLock};
use serde_json::Value;
use store::NotificationChannelRecord;
use tokio::sync::{RwLock as AsyncRwLock, mpsc};
use tokio_util::sync::CancellationToken;

use super::dedupe::DedupeCache;
use super::default_image::{
    DefaultImageCache, DefaultImageFetcher, NetGuardDefaultImageFetcher, validate_config_urls,
};
use super::driver::{
    ChannelAccountRuntime, ChannelConfigError, ChannelRegistry, DeliveryOutcome, InboundContext,
    InboundHandler, InboundMessage, OutboundTarget, SendContext,
};
use super::drivers::weixin_ilink_binding::WeixinBindingManager;
use super::hub_lifecycle::{
    CallbackContext, ChannelEntry, ChannelTasks, build_inbound_handler, cancel_and_abort_tasks,
    join_channel_tasks, load_channel_ids, load_channel_record, make_state_callback,
    make_status_callback, persist_dropped_entry, spawn_drop_logger,
};
use super::interactive::{InteractiveReply, InteractiveRouter};
use super::pairing::PairingManager;
pub use super::worker::{DEFAULT_BACKOFF_MS, MAX_RETRY_AFTER_MS, MAX_RETRY_ATTEMPTS};
use super::worker::{
    WorkerContext, load_default_image, record_to_runtime, run_channel_worker,
    send_interactive_reply,
};
pub(crate) use super::worker::{default_target_from_config, default_target_from_runtime};
use crate::Store;
use crate::blocking_budget::BlockingBudget;
use crate::media_posters::MediaPosterSource;
use crate::write_gate::WriteGate;

pub const CHANNEL_QUEUE_CAPACITY: usize = 128;
pub const DROP_LOG_QUEUE_CAPACITY: usize = 512;
pub const DEDUPE_CAPACITY: usize = 2048;
pub const DEDUPE_TTL: Duration = Duration::from_secs(10 * 60);
pub const DELIVERY_LOG_RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1000;
pub const DELIVERY_LOG_MAX_ROWS: usize = 2000;
const MAX_CHANNEL_LOCKS: usize = 512;

#[derive(Debug, thiserror::Error)]
pub enum NotificationError {
    #[error("unknown channel kind '{0}'")]
    UnknownKind(String),
    #[error(transparent)]
    Config(#[from] ChannelConfigError),
    #[error("invalid channel URL field '{field}': {message}")]
    InvalidUrl { field: String, message: String },
    #[error("no delivery target configured")]
    NoTarget,
    #[error("instance is read-only")]
    ReadOnly,
    #[error("store error: {0}")]
    Store(#[from] store::StoreError),
    #[error("internal error: {0}")]
    Internal(String),
}

pub struct NotificationHub {
    registry: Arc<ChannelRegistry>,
    store: Arc<Store>,
    media_posters: Arc<RwLock<Arc<dyn MediaPosterSource>>>,
    http_work: Arc<BlockingBudget>,
    self_listen: Arc<RwLock<Option<SocketAddr>>>,
    instance_writable: Arc<AtomicBool>,
    write_gate: Arc<RwLock<Arc<WriteGate>>>,
    default_image_fetcher: Arc<dyn DefaultImageFetcher>,
    default_image_cache: Arc<DefaultImageCache>,
    snapshots: Arc<RwLock<HashMap<NotificationChannelId, ChannelEntry>>>,
    tasks: Arc<Mutex<HashMap<NotificationChannelId, ChannelTasks>>>,
    channel_locks: Mutex<HashMap<NotificationChannelId, Arc<tokio::sync::Mutex<()>>>>,
    lifecycle_lock: AsyncRwLock<()>,
    shutting_down: AtomicBool,
    next_generation: AtomicU64,
    dedupe: Mutex<DedupeCache>,
    drop_log_tx: Arc<Mutex<Option<mpsc::Sender<(NotificationChannelId, NotificationMessage)>>>>,
    inbound_handler: RwLock<Option<InboundHandler>>,
    pairing: Arc<PairingManager>,
    interactive_router: Arc<RwLock<Option<Arc<InteractiveRouter>>>>,
    weixin_binding: Mutex<Option<Arc<WeixinBindingManager>>>,
}

impl Drop for NotificationHub {
    fn drop(&mut self) {
        self.snapshots.write().clear();
        self.drop_log_tx.lock().take();
        *self.interactive_router.write() = None;
        let all: Vec<_> = self.tasks.lock().drain().map(|(_, t)| t).collect();
        for tasks in all {
            cancel_and_abort_tasks(tasks);
        }
    }
}

impl NotificationHub {
    pub fn new(
        store: Arc<Store>,
        media_posters: Arc<dyn MediaPosterSource>,
        http_work: Arc<BlockingBudget>,
        self_listen: Option<SocketAddr>,
        instance_writable: Arc<AtomicBool>,
        notify_transport: Arc<dyn crate::NotifyTransport>,
    ) -> Self {
        Self::with_components(
            store,
            Arc::new(ChannelRegistry::with_builtins(notify_transport)),
            media_posters,
            http_work,
            self_listen,
            instance_writable,
            Arc::new(NetGuardDefaultImageFetcher),
        )
    }

    pub fn for_test(
        store: Arc<Store>,
        registry: Arc<ChannelRegistry>,
        media_posters: Arc<dyn MediaPosterSource>,
        http_work: Arc<BlockingBudget>,
        self_listen: Option<SocketAddr>,
        instance_writable: Arc<AtomicBool>,
        default_image_fetcher: Option<Arc<dyn DefaultImageFetcher>>,
    ) -> Self {
        Self::with_components(
            store,
            registry,
            media_posters,
            http_work,
            self_listen,
            instance_writable,
            default_image_fetcher.unwrap_or_else(|| Arc::new(NetGuardDefaultImageFetcher)),
        )
    }

    fn with_components(
        store: Arc<Store>,
        registry: Arc<ChannelRegistry>,
        media_posters: Arc<dyn MediaPosterSource>,
        http_work: Arc<BlockingBudget>,
        self_listen: Option<SocketAddr>,
        instance_writable: Arc<AtomicBool>,
        default_image_fetcher: Arc<dyn DefaultImageFetcher>,
    ) -> Self {
        Self {
            registry,
            store,
            media_posters: Arc::new(RwLock::new(media_posters)),
            http_work,
            self_listen: Arc::new(RwLock::new(self_listen)),
            instance_writable,
            write_gate: Arc::new(RwLock::new(Arc::new(WriteGate::new()))),
            default_image_fetcher,
            default_image_cache: Arc::new(DefaultImageCache::new()),
            snapshots: Arc::new(RwLock::new(HashMap::new())),
            tasks: Arc::new(Mutex::new(HashMap::new())),
            channel_locks: Mutex::new(HashMap::new()),
            lifecycle_lock: AsyncRwLock::new(()),
            shutting_down: AtomicBool::new(false),
            next_generation: AtomicU64::new(1),
            dedupe: Mutex::new(DedupeCache::new(DEDUPE_CAPACITY, DEDUPE_TTL)),
            drop_log_tx: Arc::new(Mutex::new(None)),
            inbound_handler: RwLock::new(None),
            pairing: Arc::new(PairingManager::new()),
            interactive_router: Arc::new(RwLock::new(None)),
            weixin_binding: Mutex::new(None),
        }
    }

    pub fn with_write_gate(self, write_gate: Arc<WriteGate>) -> Self {
        self.set_write_gate(write_gate);
        self
    }

    pub fn set_write_gate(&self, write_gate: Arc<WriteGate>) {
        *self.write_gate.write() = write_gate;
    }

    pub fn set_media_posters(&self, posters: Arc<dyn MediaPosterSource>) {
        *self.media_posters.write() = posters;
    }

    pub fn set_self_listen(&self, self_listen: Option<SocketAddr>) {
        *self.self_listen.write() = self_listen;
    }

    pub fn current_self_listen(&self) -> Option<SocketAddr> {
        *self.self_listen.read()
    }

    pub fn is_channel_active(&self, id: NotificationChannelId) -> bool {
        self.snapshots.read().get(&id).is_some_and(|e| {
            e.runtime.enabled && e.runtime.status == NotificationChannelStatus::Active
        })
    }

    pub fn writes_allowed(&self) -> bool {
        let gate = self.write_gate.read().clone();
        self.instance_writable.load(Ordering::Acquire) && !gate.is_closed()
    }

    pub fn registry(&self) -> &ChannelRegistry {
        &self.registry
    }

    pub fn pairing(&self) -> &Arc<PairingManager> {
        &self.pairing
    }

    pub fn set_inbound_handler(&self, handler: InboundHandler) {
        *self.inbound_handler.write() = Some(handler);
    }

    pub fn set_interactive_router(&self, router: Arc<InteractiveRouter>) {
        *self.interactive_router.write() = Some(router);
    }

    pub fn set_weixin_binding(&self, manager: Arc<WeixinBindingManager>) {
        *self.weixin_binding.lock() = Some(manager);
    }

    pub fn get_or_init_weixin_binding(
        &self,
        init: impl FnOnce() -> Arc<WeixinBindingManager>,
    ) -> Arc<WeixinBindingManager> {
        let mut guard = self.weixin_binding.lock();
        if let Some(existing) = guard.as_ref() {
            return existing.clone();
        }
        let created = init();
        *guard = Some(created.clone());
        created
    }

    pub fn weixin_binding(&self) -> Option<Arc<WeixinBindingManager>> {
        self.weixin_binding.lock().clone()
    }

    pub async fn handle_inbound(&self, msg: InboundMessage) -> Option<InteractiveReply> {
        let router = self.interactive_router.read().clone()?;
        let reply = router.handle_inbound(msg.clone()).await?;
        self.send_reply(&msg, &reply).await;
        Some(reply)
    }

    pub async fn send_reply(
        &self,
        msg: &InboundMessage,
        reply: &InteractiveReply,
    ) -> DeliveryOutcome {
        let runtime = self
            .snapshots
            .read()
            .get(&msg.channel_id)
            .map(|e| (e.generation, e.runtime.clone(), e.write_lock.clone()));
        let Some((generation, runtime, write_lock)) = runtime else {
            return DeliveryOutcome::Permanent {
                reason: "channel is not active".to_string(),
                auth_invalid: false,
            };
        };
        let Some(driver) = self.registry.get(&runtime.kind) else {
            return DeliveryOutcome::Permanent {
                reason: format!("no driver for kind '{}'", runtime.kind),
                auth_invalid: false,
            };
        };
        let posters = self.media_posters.read().clone();
        let self_listen = *self.self_listen.read();
        let on_state_update = make_state_callback(
            self.callback_context(),
            generation,
            runtime.revision,
            write_lock,
        );
        send_interactive_reply(
            driver,
            runtime,
            posters,
            self.http_work.clone(),
            self_listen,
            on_state_update,
            msg,
            reply,
        )
        .await
    }

    pub fn validate_channel_config(
        &self,
        kind: &str,
        raw: &Value,
        existing: Option<&Value>,
    ) -> Result<Value, NotificationError> {
        let driver = self
            .registry
            .get(kind)
            .ok_or_else(|| NotificationError::UnknownKind(kind.to_string()))?;
        let normalized = driver.validate_and_normalize_config(raw, existing)?;
        validate_config_urls(&normalized, *self.self_listen.read())?;
        Ok(normalized)
    }

    pub fn publish(&self, msg: NotificationMessage) {
        let sanitized = msg.sanitized_for_delivery();
        let targets = self.collect_matching_channels(&sanitized, None);
        self.enqueue_for_targets(targets, sanitized);
    }

    pub fn publish_to_channels(
        &self,
        msg: NotificationMessage,
        channel_ids: &[NotificationChannelId],
    ) {
        if channel_ids.is_empty() {
            return;
        }
        let sanitized = msg.sanitized_for_delivery();
        let targets = self.collect_matching_channels(&sanitized, Some(channel_ids));
        self.enqueue_for_targets(targets, sanitized);
    }

    fn collect_matching_channels(
        &self,
        msg: &NotificationMessage,
        allowlist: Option<&[NotificationChannelId]>,
    ) -> Vec<(NotificationChannelId, mpsc::Sender<NotificationMessage>)> {
        let guard = self.snapshots.read();
        let mut matched = Vec::new();
        for (id, entry) in guard.iter() {
            if let Some(ids) = allowlist
                && !ids.contains(id)
            {
                continue;
            }
            if !entry.runtime.enabled || entry.runtime.status == NotificationChannelStatus::Stale {
                continue;
            }
            if !entry
                .runtime
                .categories
                .matches(msg.category, msg.source_plugin_id.as_deref())
            {
                continue;
            }
            matched.push((*id, entry.tx.clone()));
        }
        matched
    }

    fn enqueue_for_targets(
        &self,
        targets: Vec<(NotificationChannelId, mpsc::Sender<NotificationMessage>)>,
        msg: NotificationMessage,
    ) {
        for (channel_id, tx) in targets {
            if let Some(key) = msg.dedupe_key.as_deref().filter(|s| !s.is_empty())
                && self.dedupe.lock().check_and_mark(channel_id, key)
            {
                continue;
            }
            match tx.try_send(msg.clone()) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(dropped)) => {
                    tracing::warn!(
                        channel_id = %channel_id,
                        event_id = %dropped.event_id,
                        category = dropped.category.as_str(),
                        "notification channel queue full; dropping message"
                    );
                    self.record_dropped_async(channel_id, dropped);
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    tracing::debug!(
                        channel_id = %channel_id,
                        "notification channel worker closed before send"
                    );
                }
            }
        }
    }

    fn record_dropped_async(&self, channel_id: NotificationChannelId, msg: NotificationMessage) {
        if !self.writes_allowed() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            let store = self.store.clone();
            std::thread::spawn(move || {
                persist_dropped_entry(&store, channel_id, msg);
            });
            return;
        };
        let mut guard = self.drop_log_tx.lock();
        if let Some(tx) = guard.as_ref() {
            match tx.try_send((channel_id, msg)) {
                Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => return,
                Err(mpsc::error::TrySendError::Closed((cid, m))) => {
                    let tx = spawn_drop_logger(
                        &handle,
                        Arc::downgrade(&self.store),
                        Arc::downgrade(&self.drop_log_tx),
                        self.instance_writable.clone(),
                        self.write_gate.clone(),
                    );
                    let _ = tx.try_send((cid, m));
                    *guard = Some(tx);
                    return;
                }
            }
        }
        let tx = spawn_drop_logger(
            &handle,
            Arc::downgrade(&self.store),
            Arc::downgrade(&self.drop_log_tx),
            self.instance_writable.clone(),
            self.write_gate.clone(),
        );
        let _ = tx.try_send((channel_id, msg));
        *guard = Some(tx);
    }

    pub async fn test_channel(
        &self,
        kind: &str,
        config: &Value,
        existing_config: Option<&Value>,
        target_override: Option<&OutboundTarget>,
    ) -> Result<DeliveryOutcome, NotificationError> {
        self.test_channel_with_context(
            None,
            kind,
            config,
            existing_config,
            Value::Object(Default::default()),
            target_override,
        )
        .await
    }

    pub async fn test_channel_with_context(
        &self,
        id: Option<NotificationChannelId>,
        kind: &str,
        config: &Value,
        existing_config: Option<&Value>,
        state: Value,
        target_override: Option<&OutboundTarget>,
    ) -> Result<DeliveryOutcome, NotificationError> {
        let driver = self
            .registry
            .get(kind)
            .ok_or_else(|| NotificationError::UnknownKind(kind.to_string()))?;
        let normalized = self.validate_channel_config(kind, config, existing_config)?;
        let runtime = ChannelAccountRuntime {
            id: id.unwrap_or_default(),
            kind: kind.to_string(),
            name: "test".to_string(),
            enabled: true,
            interactive_enabled: false,
            categories: Default::default(),
            config: normalized,
            state,
            status: NotificationChannelStatus::Active,
            revision: 1,
        };
        let target = target_override
            .cloned()
            .or_else(|| default_target_from_runtime(&runtime))
            .ok_or(NotificationError::NoTarget)?;
        let self_listen = *self.self_listen.read();
        let ctx = SendContext {
            self_listen,
            http_work: self.http_work.clone(),
            on_state_update: Arc::new(|_, _| {}),
        };
        let poster = if driver.descriptor().capabilities.photo && runtime.use_default_image() {
            load_default_image(
                self.store.clone(),
                self_listen,
                self.http_work.clone(),
                self.default_image_fetcher.clone(),
                self.default_image_cache.clone(),
            )
            .await
        } else {
            None
        };
        Ok(driver
            .test_connection(&ctx, &runtime, &target, poster.as_ref())
            .await)
    }

    pub async fn start_all(&self) {
        let _life = self.lifecycle_lock.read().await;
        if self.shutting_down.load(Ordering::Acquire)
            || !self.instance_writable.load(Ordering::Acquire)
        {
            return;
        }
        let Some(channel_ids) = load_channel_ids(self.store.clone()).await else {
            return;
        };
        for id in channel_ids {
            let ch_lock = self.channel_lock(id);
            let _serial = ch_lock.lock().await;
            if self.shutting_down.load(Ordering::Acquire)
                || !self.instance_writable.load(Ordering::Acquire)
            {
                return;
            }
            let Some(record) = load_channel_record(self.store.clone(), id, "startup").await else {
                continue;
            };
            if !record.enabled || record.status == NotificationChannelStatus::Stale {
                continue;
            }
            let already_active = self.snapshots.read().get(&record.id).is_some_and(|e| {
                e.runtime.revision >= record.revision
                    && e.runtime.status == NotificationChannelStatus::Active
            });
            if !already_active {
                self.activate_channel_locked(record).await;
            }
        }
    }

    pub async fn reload_channel(&self, id: NotificationChannelId) {
        let _life = self.lifecycle_lock.read().await;
        if self.shutting_down.load(Ordering::Acquire)
            || !self.instance_writable.load(Ordering::Acquire)
        {
            return;
        }
        let ch_lock = self.channel_lock(id);
        let _serial = ch_lock.lock().await;
        self.stop_channel_locked(id).await;
        let Some(record) = load_channel_record(self.store.clone(), id, "reload").await else {
            return;
        };
        if record.enabled && record.status != NotificationChannelStatus::Stale {
            self.activate_channel_locked(record).await;
        }
    }

    pub async fn stop_channel(&self, id: NotificationChannelId) {
        let _life = self.lifecycle_lock.read().await;
        let ch_lock = self.channel_lock(id);
        let _serial = ch_lock.lock().await;
        self.stop_channel_locked(id).await;
    }

    /// Stops all channel workers and inbound tasks without clearing `interactive_router`.
    /// Used when the instance loses its data-directory lease and transitions to read-only.
    pub async fn pause_all_channels(&self) {
        let _life = self.lifecycle_lock.write().await;
        self.snapshots.write().clear();
        let all: Vec<_> = self.tasks.lock().drain().map(|(_, t)| t).collect();
        for tasks in &all {
            tasks.cancel.cancel();
            tasks.inbound_cancel.cancel();
        }
        for tasks in all {
            join_channel_tasks(tasks).await;
        }
    }

    pub async fn shutdown(&self) {
        let _life = self.lifecycle_lock.write().await;
        self.shutting_down.store(true, Ordering::Release);
        self.snapshots.write().clear();
        self.drop_log_tx.lock().take();
        *self.interactive_router.write() = None;
        let binding = self.weixin_binding.lock().take();
        let all: Vec<_> = self.tasks.lock().drain().map(|(_, t)| t).collect();
        for tasks in &all {
            tasks.cancel.cancel();
            tasks.inbound_cancel.cancel();
        }
        if let Some(mgr) = binding {
            mgr.shutdown().await;
        }
        for tasks in all {
            join_channel_tasks(tasks).await;
        }
    }

    pub fn prune_delivery_logs_sync(&self) -> Result<usize, NotificationError> {
        if !self.writes_allowed() {
            return Ok(0);
        }
        let cutoff = crate::plugins::events::unix_now_ms_fallback() - DELIVERY_LOG_RETENTION_MS;
        self.store
            .prune_notification_deliveries(cutoff, DELIVERY_LOG_MAX_ROWS)
            .map_err(Into::into)
    }

    pub async fn prune_delivery_logs(&self) -> Result<usize, NotificationError> {
        if !self.writes_allowed() {
            return Ok(0);
        }
        let store = self.store.clone();
        let writable = self.instance_writable.clone();
        let write_gate = self.write_gate.clone();
        let cutoff = crate::plugins::events::unix_now_ms_fallback() - DELIVERY_LOG_RETENTION_MS;
        tokio::task::spawn_blocking(move || {
            let gate = write_gate.read().clone();
            if !writable.load(Ordering::Acquire) || gate.is_closed() {
                return Ok(0);
            }
            store.prune_notification_deliveries(cutoff, DELIVERY_LOG_MAX_ROWS)
        })
        .await
        .map_err(|err| NotificationError::Internal(err.to_string()))?
        .map_err(Into::into)
    }

    fn channel_lock(&self, id: NotificationChannelId) -> Arc<tokio::sync::Mutex<()>> {
        let mut guard = self.channel_locks.lock();
        if let Some(lock) = guard.get(&id) {
            return lock.clone();
        }
        if guard.len() >= MAX_CHANNEL_LOCKS {
            guard.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        guard.insert(id, lock.clone());
        lock
    }

    async fn stop_channel_locked(&self, id: NotificationChannelId) {
        self.snapshots.write().remove(&id);
        let removed = self.tasks.lock().remove(&id);
        if let Some(tasks) = removed {
            join_channel_tasks(tasks).await;
        }
    }

    async fn activate_channel_locked(&self, record: NotificationChannelRecord) {
        if self.shutting_down.load(Ordering::Acquire)
            || !self.instance_writable.load(Ordering::Acquire)
            || !record.enabled
            || record.status == NotificationChannelStatus::Stale
        {
            return;
        }
        let Some(driver) = self.registry.get(&record.kind) else {
            tracing::warn!(channel_id = %record.id, kind = %record.kind, "no driver registered for notification channel");
            return;
        };
        let Some(runtime) = record_to_runtime(record) else {
            return;
        };
        let (tx, rx) = mpsc::channel(CHANNEL_QUEUE_CAPACITY);
        let cancel = CancellationToken::new();
        let inbound_cancel = CancellationToken::new();
        let id = runtime.id;
        let expected_rev = runtime.revision;
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let write_lock = Arc::new(Mutex::new(()));

        self.snapshots.write().insert(
            id,
            ChannelEntry {
                generation,
                runtime: runtime.clone(),
                last_error: None,
                tx,
                write_lock: write_lock.clone(),
            },
        );
        if let Some(displaced) = self.tasks.lock().insert(
            id,
            ChannelTasks {
                generation,
                cancel: cancel.clone(),
                worker: None,
                inbound_cancel: inbound_cancel.clone(),
                inbound: None,
            },
        ) {
            cancel_and_abort_tasks(displaced);
        }
        let cb_ctx = self.callback_context();
        let on_state_update =
            make_state_callback(cb_ctx.clone(), generation, expected_rev, write_lock.clone());
        let on_status_change = make_status_callback(cb_ctx, generation, expected_rev, write_lock);
        let worker_ctx = WorkerContext {
            driver: driver.clone(),
            channel_id: id,
            generation,
            snapshots: Arc::downgrade(&self.snapshots),
            store: self.store.clone(),
            media_posters: self.media_posters.clone(),
            http_work: self.http_work.clone(),
            self_listen: self.self_listen.clone(),
            instance_writable: self.instance_writable.clone(),
            write_gate: self.write_gate.clone(),
            default_image_fetcher: self.default_image_fetcher.clone(),
            default_image_cache: self.default_image_cache.clone(),
            on_state_update: on_state_update.clone(),
            on_status_change: on_status_change.clone(),
            cancel: cancel.clone(),
            inbound_cancel: inbound_cancel.clone(),
        };
        let worker = tokio::spawn(run_channel_worker(worker_ctx, rx));
        let should_spawn_inbound = self.instance_writable.load(Ordering::Acquire)
            && runtime.enabled
            && runtime.status == NotificationChannelStatus::Active
            && (driver.requires_persistent_connection()
                || (runtime.interactive_enabled && driver.descriptor().capabilities.inbound));
        let self_listen = *self.self_listen.read();
        let inbound = should_spawn_inbound
            .then(|| {
                let on_inbound = build_inbound_handler(
                    self.inbound_handler.read().clone(),
                    Arc::downgrade(&self.interactive_router),
                    Arc::downgrade(&self.snapshots),
                    self.registry.clone(),
                    self.media_posters.clone(),
                    self.http_work.clone(),
                    self.self_listen.clone(),
                    on_state_update.clone(),
                );
                driver.spawn_inbound(
                    InboundContext {
                        store: self.store.clone(),
                        self_listen,
                        on_inbound,
                        on_state_update,
                        on_status_change,
                    },
                    runtime,
                    inbound_cancel.clone(),
                )
            })
            .flatten();

        let mut tasks = self.tasks.lock();
        if let Some(slot) = tasks.get_mut(&id).filter(|t| t.generation == generation) {
            slot.worker = Some(worker);
            slot.inbound = inbound;
        } else {
            cancel.cancel();
            inbound_cancel.cancel();
            worker.abort();
            if let Some(h) = inbound {
                h.abort();
            }
        }
    }

    fn callback_context(&self) -> CallbackContext {
        CallbackContext {
            store: Arc::downgrade(&self.store),
            snapshots: Arc::downgrade(&self.snapshots),
            tasks: Arc::downgrade(&self.tasks),
            writable: self.instance_writable.clone(),
            write_gate: self.write_gate.clone(),
        }
    }
}
