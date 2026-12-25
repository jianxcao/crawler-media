//! Per-channel serial outbound worker pump, poster resolution, retries, and drop logging.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use domain::{
    DefaultNotificationImageMode, NotificationChannelId, NotificationChannelStatus,
    NotificationDeliveryStatus, NotificationMessage, PosterSource, UserRole,
    redact_notification_text,
};
use parking_lot::RwLock;
use serde_json::Value;
use store::NewNotificationDelivery;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::default_image::{
    BUILTIN_BANNER_BYTES, DefaultImageCache, DefaultImageFetcher, REMOTE_IMAGE_MAX_BYTES,
    find_uploaded_image, load_settings, normalize_poster_for_delivery, validate_default_image_url,
};
use super::driver::{
    ChannelAccountRuntime, ChannelDriver, DeliveryOutcome, InboundMessage, OutboundTarget,
    PosterImage, RenderedOutbound, SendContext, StateUpdateCallback, StatusChangeCallback,
};
use super::hub_lifecycle::ChannelEntry;
use super::interactive::InteractiveReply;
use crate::Store;
use crate::blocking_budget::BlockingBudget;
use crate::media_posters::MediaPosterSource;
use crate::write_gate::WriteGate;

pub const MAX_RETRY_ATTEMPTS: usize = 2;
pub const DEFAULT_BACKOFF_MS: [u64; 2] = [2_000, 5_000];
pub const MAX_RETRY_AFTER_MS: u64 = 60_000;
const DEFAULT_IMAGE_FETCH_BUDGET: Duration = Duration::from_secs(15);

pub(super) struct WorkerContext {
    pub(super) driver: Arc<dyn ChannelDriver>,
    pub(super) channel_id: NotificationChannelId,
    pub(super) generation: u64,
    pub(super) snapshots: Weak<RwLock<HashMap<NotificationChannelId, ChannelEntry>>>,
    pub(super) store: Arc<Store>,
    pub(super) media_posters: Arc<RwLock<Arc<dyn MediaPosterSource>>>,
    pub(super) http_work: Arc<BlockingBudget>,
    pub(super) self_listen: Arc<RwLock<Option<SocketAddr>>>,
    pub(super) instance_writable: Arc<AtomicBool>,
    pub(super) write_gate: Arc<RwLock<Arc<WriteGate>>>,
    pub(super) default_image_fetcher: Arc<dyn DefaultImageFetcher>,
    pub(super) default_image_cache: Arc<DefaultImageCache>,
    pub(super) on_state_update: StateUpdateCallback,
    pub(super) on_status_change: StatusChangeCallback,
    pub(super) cancel: CancellationToken,
    pub(super) inbound_cancel: CancellationToken,
}

impl WorkerContext {
    fn current_runtime(&self) -> Option<ChannelAccountRuntime> {
        let snapshots = self.snapshots.upgrade()?;
        snapshots
            .read()
            .get(&self.channel_id)
            .filter(|e| e.generation == self.generation)
            .map(|e| e.runtime.clone())
    }

    fn writes_allowed(&self) -> bool {
        let gate = self.write_gate.read().clone();
        self.instance_writable.load(Ordering::Acquire) && !gate.is_closed()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeliveryStep {
    Continue,
    AuthInvalid,
    Stopped,
}

pub(super) async fn run_channel_worker(
    ctx: WorkerContext,
    mut rx: mpsc::Receiver<NotificationMessage>,
) {
    loop {
        let msg = tokio::select! {
            _ = ctx.cancel.cancelled() => break,
            next = rx.recv() => match next {
                Some(m) => m,
                None => break,
            }
        };
        match process_message(&ctx, msg).await {
            DeliveryStep::Continue => {}
            DeliveryStep::AuthInvalid => {
                ctx.cancel.cancel();
                ctx.inbound_cancel.cancel();
                break;
            }
            DeliveryStep::Stopped => break,
        }
    }
}

async fn process_message(ctx: &WorkerContext, msg: NotificationMessage) -> DeliveryStep {
    let Some(runtime) = ctx.current_runtime() else {
        return DeliveryStep::Stopped;
    };
    let targets = resolve_targets(&ctx.store, &runtime, msg.owner_user_id).await;
    if targets.is_empty() {
        record_delivery(
            ctx,
            &msg,
            NotificationDeliveryStatus::Failed,
            Some("no delivery target configured".to_string()),
            1,
        )
        .await;
        return DeliveryStep::Continue;
    }
    let poster = resolve_poster(ctx, &runtime, msg.poster.as_ref()).await;
    let rendered = RenderedOutbound {
        event_id: msg.event_id.clone(),
        category: msg.category,
        event_kind: msg.event_kind.clone(),
        severity: msg.severity,
        title: msg.title.clone(),
        body: msg.body.clone(),
        poster,
        deep_link: msg.deep_link.clone(),
        buttons: Vec::new(),
    };
    for target in targets {
        if ctx.cancel.is_cancelled() {
            return DeliveryStep::Stopped;
        }
        match deliver_with_retry(ctx, &target, &msg, &rendered).await {
            DeliveryStep::Continue => {}
            stop => return stop,
        }
    }
    DeliveryStep::Continue
}

async fn deliver_with_retry(
    ctx: &WorkerContext,
    target: &OutboundTarget,
    msg: &NotificationMessage,
    rendered: &RenderedOutbound,
) -> DeliveryStep {
    let max_attempts = 1 + MAX_RETRY_ATTEMPTS;
    for attempt in 1..=max_attempts {
        if ctx.cancel.is_cancelled() {
            return DeliveryStep::Stopped;
        }
        let Some(runtime) = ctx.current_runtime() else {
            return DeliveryStep::Stopped;
        };
        let send_ctx = SendContext {
            self_listen: *ctx.self_listen.read(),
            http_work: ctx.http_work.clone(),
            on_state_update: ctx.on_state_update.clone(),
        };
        let outcome = ctx.driver.send(&send_ctx, &runtime, target, rendered).await;
        match outcome {
            DeliveryOutcome::Delivered => {
                record_delivery(
                    ctx,
                    msg,
                    NotificationDeliveryStatus::Delivered,
                    None,
                    attempt as i64,
                )
                .await;
                return DeliveryStep::Continue;
            }
            DeliveryOutcome::Unknown { reason } => {
                record_delivery(
                    ctx,
                    msg,
                    NotificationDeliveryStatus::Unknown,
                    Some(reason),
                    attempt as i64,
                )
                .await;
                return DeliveryStep::Continue;
            }
            DeliveryOutcome::Permanent {
                reason,
                auth_invalid,
            } => {
                let redacted = redact_notification_text(&reason);
                if auth_invalid {
                    (ctx.on_status_change)(
                        ctx.channel_id,
                        NotificationChannelStatus::Stale,
                        Some(redacted.clone()),
                    );
                }
                record_delivery(
                    ctx,
                    msg,
                    NotificationDeliveryStatus::Failed,
                    Some(redacted),
                    attempt as i64,
                )
                .await;
                return if auth_invalid {
                    DeliveryStep::AuthInvalid
                } else {
                    DeliveryStep::Continue
                };
            }
            DeliveryOutcome::Retryable {
                retry_after_ms,
                reason,
            } => {
                if attempt == max_attempts {
                    record_delivery(
                        ctx,
                        msg,
                        NotificationDeliveryStatus::Failed,
                        Some(reason),
                        attempt as i64,
                    )
                    .await;
                    return DeliveryStep::Continue;
                }
                let backoff = retry_after_ms
                    .unwrap_or(DEFAULT_BACKOFF_MS[attempt - 1])
                    .min(MAX_RETRY_AFTER_MS);
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(backoff)) => {},
                    _ = ctx.cancel.cancelled() => {
                        record_delivery(
                            ctx,
                            msg,
                            NotificationDeliveryStatus::Dropped,
                            Some("channel cancelled during retry backoff".to_string()),
                            attempt as i64,
                        ).await;
                        return DeliveryStep::Stopped;
                    }
                }
            }
        }
    }
    DeliveryStep::Continue
}

async fn resolve_targets(
    store: &Arc<Store>,
    runtime: &ChannelAccountRuntime,
    owner_user_id: Option<domain::UserId>,
) -> Vec<OutboundTarget> {
    let store = store.clone();
    let channel_id = runtime.id;
    let bindings_and_users = tokio::task::spawn_blocking(move || {
        let bindings = store.list_notification_bindings(channel_id).ok()?;
        let users = store.list_users().ok()?;
        Some((bindings, users))
    })
    .await
    .ok()
    .flatten();

    if let Some((bindings, users)) = bindings_and_users {
        let user_map: HashMap<domain::UserId, &domain::User> =
            users.iter().map(|u| (u.id, u)).collect();
        if let Some(owner_uid) = owner_user_id
            && let Some(user) = user_map.get(&owner_uid)
            && user.enabled
            && let Some(binding) = bindings
                .iter()
                .find(|b| b.user_id == owner_uid && b.receive_notifications)
        {
            return vec![OutboundTarget {
                chat_id: binding.platform_chat_id.clone(),
                thread_id: binding.platform_thread_id.clone(),
                platform_user_id: Some(binding.platform_user_id.clone()),
            }];
        }
        let admin_targets: Vec<OutboundTarget> = bindings
            .into_iter()
            .filter(|b| b.receive_notifications)
            .filter(|b| {
                user_map
                    .get(&b.user_id)
                    .is_some_and(|u| u.enabled && u.role == UserRole::Admin)
            })
            .map(|b| OutboundTarget {
                chat_id: b.platform_chat_id,
                thread_id: b.platform_thread_id,
                platform_user_id: Some(b.platform_user_id),
            })
            .collect();
        if !admin_targets.is_empty() {
            return admin_targets;
        }
    }
    default_target_from_runtime(runtime).into_iter().collect()
}

pub(super) async fn resolve_poster_source(
    media_posters: &Arc<dyn MediaPosterSource>,
    source: Option<&PosterSource>,
) -> Option<PosterImage> {
    match source {
        Some(PosterSource::Media(media_id)) => {
            let pb = media_posters.get(*media_id).await.ok()?;
            let bytes = pb.bytes.to_vec();
            let content_type = pb.content_type;
            tokio::task::spawn_blocking(move || normalize_poster_for_delivery(bytes, &content_type))
                .await
                .ok()
                .flatten()
        }
        Some(PosterSource::LocalPath(path)) => {
            let path = path.clone();
            tokio::task::spawn_blocking(move || read_and_normalize_local(&path))
                .await
                .ok()
                .flatten()
        }
        None => None,
    }
}

async fn resolve_poster(
    ctx: &WorkerContext,
    runtime: &ChannelAccountRuntime,
    source: Option<&PosterSource>,
) -> Option<PosterImage> {
    if !ctx.driver.descriptor().capabilities.photo {
        return None;
    }
    if source.is_some() {
        let posters = ctx.media_posters.read().clone();
        return resolve_poster_source(&posters, source).await;
    }
    if runtime.use_default_image() {
        let self_listen = *ctx.self_listen.read();
        load_default_image(
            ctx.store.clone(),
            self_listen,
            ctx.http_work.clone(),
            ctx.default_image_fetcher.clone(),
            ctx.default_image_cache.clone(),
        )
        .await
    } else {
        None
    }
}

pub(super) async fn load_default_image(
    store: Arc<Store>,
    self_listen: Option<SocketAddr>,
    http_work: Arc<BlockingBudget>,
    fetcher: Arc<dyn DefaultImageFetcher>,
    cache: Arc<DefaultImageCache>,
) -> Option<PosterImage> {
    let settings = tokio::task::spawn_blocking(move || {
        let settings = load_settings(&store);
        let data_dir = store.data_dir().to_path_buf();
        (settings, data_dir)
    })
    .await
    .ok()?;
    let (settings, data_dir) = settings;
    match settings.default_image_mode {
        DefaultNotificationImageMode::Builtin => tokio::task::spawn_blocking(|| {
            normalize_poster_for_delivery(BUILTIN_BANNER_BYTES.to_vec(), "image/jpeg")
        })
        .await
        .ok()
        .flatten(),
        DefaultNotificationImageMode::Upload => tokio::task::spawn_blocking(move || {
            let (path, ct) = find_uploaded_image(&data_dir)?;
            let bytes = read_bounded_file(&path, REMOTE_IMAGE_MAX_BYTES)?;
            normalize_poster_for_delivery(bytes, ct)
        })
        .await
        .ok()
        .flatten(),
        DefaultNotificationImageMode::Url => {
            let raw = settings.default_image_url?;
            let url = validate_default_image_url(&raw, self_listen).ok()?;
            let cache_key = url.to_string();
            if let Some(cached) = cache.get(&cache_key) {
                return Some(cached);
            }
            let fetched = http_work
                .run(DEFAULT_IMAGE_FETCH_BUDGET, move || {
                    match fetcher.fetch(&url, self_listen) {
                        Ok(v) => Some(v),
                        Err(err) => {
                            tracing::warn!(
                                error = %redact_notification_text(&err),
                                "failed to fetch default notification image"
                            );
                            None
                        }
                    }
                })
                .await
                .ok()??;
            let (bytes, ct) = fetched;
            let img =
                tokio::task::spawn_blocking(move || normalize_poster_for_delivery(bytes, &ct))
                    .await
                    .ok()
                    .flatten()?;
            cache.insert(cache_key, img.clone());
            Some(img)
        }
        DefaultNotificationImageMode::None => None,
    }
}

fn read_and_normalize_local(path: &Path) -> Option<PosterImage> {
    let bytes = read_bounded_file(path, REMOTE_IMAGE_MAX_BYTES)?;
    normalize_poster_for_delivery(bytes, "")
}

fn read_bounded_file(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > max_bytes as u64 {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= max_bytes).then_some(bytes)
}

async fn record_delivery(
    ctx: &WorkerContext,
    msg: &NotificationMessage,
    status: NotificationDeliveryStatus,
    error_message: Option<String>,
    attempts: i64,
) {
    if !ctx.writes_allowed() {
        tracing::debug!(
            channel_id = %ctx.channel_id,
            event_id = %msg.event_id,
            "skipping delivery log write while read-only or write gate closed"
        );
        return;
    }
    let store = ctx.store.clone();
    let writable = ctx.instance_writable.clone();
    let write_gate = ctx.write_gate.clone();
    let channel_id = ctx.channel_id;
    let entry = NewNotificationDelivery {
        event_id: msg.event_id.clone(),
        channel_id,
        category: msg.category,
        event_kind: msg.event_kind.clone(),
        title: msg.title.clone(),
        status,
        error_message,
        attempts,
        created_at: None,
        finished_at: None,
    };
    let _ = tokio::task::spawn_blocking(move || {
        let gate = write_gate.read().clone();
        if !writable.load(Ordering::Acquire) || gate.is_closed() {
            return;
        }
        if let Err(err) = store.record_notification_delivery(&entry) {
            tracing::warn!(
                error = %err,
                channel_id = %channel_id,
                "failed to record notification delivery log"
            );
        }
    })
    .await;
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn send_interactive_reply(
    driver: Arc<dyn ChannelDriver>,
    runtime: ChannelAccountRuntime,
    media_posters: Arc<dyn MediaPosterSource>,
    http_work: Arc<BlockingBudget>,
    self_listen: Option<SocketAddr>,
    on_state_update: StateUpdateCallback,
    msg: &InboundMessage,
    reply: &InteractiveReply,
) -> DeliveryOutcome {
    if !runtime.enabled || runtime.status != NotificationChannelStatus::Active {
        return DeliveryOutcome::Permanent {
            reason: "channel is not active".to_string(),
            auth_invalid: false,
        };
    }
    let poster = if driver.descriptor().capabilities.photo && reply.poster.is_some() {
        resolve_poster_source(&media_posters, reply.poster.as_ref()).await
    } else {
        None
    };
    let rendered = RenderedOutbound {
        event_id: format!("reply-{}", msg.message_id),
        category: domain::NotificationCategory::Other,
        event_kind: "interactive.reply".to_string(),
        severity: domain::NotificationSeverity::Info,
        title: String::new(),
        body: redact_notification_text(&reply.text),
        poster,
        deep_link: None,
        buttons: reply.buttons.clone(),
    };
    let target = OutboundTarget {
        chat_id: msg.chat_id.clone(),
        thread_id: msg.thread_id.clone(),
        platform_user_id: Some(msg.platform_user_id.clone()),
    };
    let send_ctx = SendContext {
        self_listen,
        http_work,
        on_state_update,
    };
    driver.send(&send_ctx, &runtime, &target, &rendered).await
}

pub(super) fn spawn_db_write(write_fn: impl FnOnce() + Send + 'static) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn_blocking(write_fn);
    } else {
        std::thread::spawn(write_fn);
    }
}

pub(super) fn record_to_runtime(
    record: store::NotificationChannelRecord,
) -> Option<ChannelAccountRuntime> {
    let config: Value = match serde_json::from_str(&record.config_json) {
        Ok(v) => v,
        Err(err) => {
            tracing::error!(channel_id = %record.id, error = %err, "invalid channel config_json");
            return None;
        }
    };
    let state: Value = serde_json::from_str(&record.state_json)
        .unwrap_or_else(|_| Value::Object(Default::default()));
    Some(ChannelAccountRuntime {
        id: record.id,
        kind: record.kind,
        name: record.name,
        enabled: record.enabled,
        interactive_enabled: record.interactive_enabled,
        categories: record.categories,
        config,
        state,
        status: record.status,
        revision: record.revision,
    })
}

pub(crate) fn default_target_from_runtime(
    runtime: &ChannelAccountRuntime,
) -> Option<OutboundTarget> {
    default_target_from_config(&runtime.kind, &runtime.config, Some(&runtime.state))
}

pub(crate) fn default_target_from_config(
    kind: &str,
    config: &Value,
    state: Option<&Value>,
) -> Option<OutboundTarget> {
    let non_empty = |v: &Value, k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    match kind {
        "notify" => Some(OutboundTarget {
            chat_id: "notify".to_string(),
            thread_id: None,
            platform_user_id: None,
        }),
        "telegram" => non_empty(config, "chat_id").map(|chat_id| OutboundTarget {
            chat_id,
            thread_id: non_empty(config, "message_thread_id"),
            platform_user_id: None,
        }),
        "wecom_app" => Some(OutboundTarget {
            chat_id: non_empty(config, "to_user").unwrap_or_else(|| "@all".to_string()),
            thread_id: None,
            platform_user_id: None,
        }),
        "wecom_bot" => non_empty(config, "default_chat_id").map(|chat_id| OutboundTarget {
            chat_id,
            thread_id: None,
            platform_user_id: None,
        }),
        "weixin_ilink" => non_empty(config, "bound_user_id")
            .or_else(|| state.and_then(|s| non_empty(s, "bound_user_id")))
            .map(|uid| OutboundTarget {
                chat_id: uid.clone(),
                thread_id: None,
                platform_user_id: Some(uid),
            }),
        _ => non_empty(config, "chat_id")
            .or_else(|| non_empty(config, "default_chat_id"))
            .map(|chat_id| OutboundTarget {
                chat_id,
                thread_id: non_empty(config, "thread_id"),
                platform_user_id: None,
            }),
    }
}
