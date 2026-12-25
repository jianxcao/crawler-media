//! Channel task lifecycle helpers, fenced state/status callbacks, and bounded drop logging.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use domain::{
    NotificationChannelId, NotificationChannelStatus, NotificationDeliveryStatus,
    NotificationMessage, redact_notification_text,
};
use parking_lot::{Mutex, RwLock};
use store::NewNotificationDelivery;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::driver::{
    ChannelAccountRuntime, ChannelRegistry, InboundHandler, StateUpdateCallback,
    StatusChangeCallback,
};
use super::hub::DROP_LOG_QUEUE_CAPACITY;
use super::interactive::InteractiveRouter;
use super::worker::{send_interactive_reply, spawn_db_write};
use crate::Store;
use crate::blocking_budget::BlockingBudget;
use crate::media_posters::MediaPosterSource;
use crate::write_gate::WriteGate;

#[derive(Clone)]
pub(super) struct ChannelEntry {
    pub(super) generation: u64,
    pub(super) runtime: ChannelAccountRuntime,
    pub(super) last_error: Option<String>,
    pub(super) tx: mpsc::Sender<NotificationMessage>,
    pub(super) write_lock: Arc<Mutex<()>>,
}

pub(super) struct ChannelTasks {
    pub(super) generation: u64,
    pub(super) cancel: CancellationToken,
    pub(super) worker: Option<JoinHandle<()>>,
    pub(super) inbound_cancel: CancellationToken,
    pub(super) inbound: Option<JoinHandle<()>>,
}

#[derive(Clone)]
pub(super) struct CallbackContext {
    pub(super) store: Weak<Store>,
    pub(super) snapshots: Weak<RwLock<HashMap<NotificationChannelId, ChannelEntry>>>,
    pub(super) tasks: Weak<Mutex<HashMap<NotificationChannelId, ChannelTasks>>>,
    pub(super) writable: Arc<AtomicBool>,
    pub(super) write_gate: Arc<RwLock<Arc<WriteGate>>>,
}

fn writes_open(writable: &AtomicBool, write_gate: &RwLock<Arc<WriteGate>>) -> bool {
    let gate = write_gate.read().clone();
    writable.load(Ordering::Acquire) && !gate.is_closed()
}

pub(super) fn make_state_callback(
    ctx: CallbackContext,
    generation: u64,
    expected_rev: i64,
    write_lock: Arc<Mutex<()>>,
) -> StateUpdateCallback {
    Arc::new(move |channel_id, state| {
        let Some(snaps) = ctx.snapshots.upgrade() else {
            return;
        };
        {
            let mut guard = snaps.write();
            let Some(entry) = guard
                .get_mut(&channel_id)
                .filter(|e| e.generation == generation && e.runtime.revision == expected_rev)
            else {
                return;
            };
            entry.runtime.state = state;
        }
        if !writes_open(&ctx.writable, &ctx.write_gate) {
            return;
        }
        let ctx = ctx.clone();
        let write_lock = write_lock.clone();
        spawn_db_write(move || {
            let _serial = write_lock.lock();
            if !writes_open(&ctx.writable, &ctx.write_gate) {
                return;
            }
            let (Some(snaps), Some(store)) = (ctx.snapshots.upgrade(), ctx.store.upgrade()) else {
                return;
            };
            let latest = snaps
                .read()
                .get(&channel_id)
                .filter(|e| e.generation == generation && e.runtime.revision == expected_rev)
                .map(|e| e.runtime.state.to_string());
            if let Some(raw) = latest
                && let Err(err) = store.update_notification_channel_state_for_revision(
                    channel_id,
                    expected_rev,
                    &raw,
                )
            {
                tracing::warn!(channel_id = %channel_id, error = %err, "failed to persist channel state");
            }
        });
    })
}

pub(super) fn make_status_callback(
    ctx: CallbackContext,
    generation: u64,
    expected_rev: i64,
    write_lock: Arc<Mutex<()>>,
) -> StatusChangeCallback {
    Arc::new(move |channel_id, status, last_error| {
        let Some(snaps) = ctx.snapshots.upgrade() else {
            return;
        };
        let redacted = last_error.map(|e| redact_notification_text(&e));
        {
            let mut guard = snaps.write();
            let Some(entry) = guard
                .get_mut(&channel_id)
                .filter(|e| e.generation == generation && e.runtime.revision == expected_rev)
            else {
                return;
            };
            entry.runtime.status = status;
            entry.last_error = redacted;
        }
        if status == NotificationChannelStatus::Stale
            && let Some(tasks_arc) = ctx.tasks.upgrade()
            && let Some(t) = tasks_arc
                .lock()
                .get(&channel_id)
                .filter(|t| t.generation == generation)
        {
            t.cancel.cancel();
            t.inbound_cancel.cancel();
        }
        if !writes_open(&ctx.writable, &ctx.write_gate) {
            return;
        }
        let ctx = ctx.clone();
        let write_lock = write_lock.clone();
        spawn_db_write(move || {
            let _serial = write_lock.lock();
            if !writes_open(&ctx.writable, &ctx.write_gate) {
                return;
            }
            let (Some(snaps), Some(store)) = (ctx.snapshots.upgrade(), ctx.store.upgrade()) else {
                return;
            };
            let latest = snaps
                .read()
                .get(&channel_id)
                .filter(|e| e.generation == generation && e.runtime.revision == expected_rev)
                .map(|e| (e.runtime.status, e.last_error.clone()));
            if let Some((latest_status, latest_error)) = latest
                && let Err(err) = store.set_notification_channel_status_for_revision(
                    channel_id,
                    expected_rev,
                    latest_status,
                    latest_error.as_deref(),
                )
            {
                tracing::warn!(channel_id = %channel_id, error = %err, "failed to persist channel status");
            }
        });
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_inbound_handler(
    extra: Option<InboundHandler>,
    router_slot: Weak<RwLock<Option<Arc<InteractiveRouter>>>>,
    snapshots: Weak<RwLock<HashMap<NotificationChannelId, ChannelEntry>>>,
    registry: Arc<ChannelRegistry>,
    posters: Arc<RwLock<Arc<dyn MediaPosterSource>>>,
    http_work: Arc<BlockingBudget>,
    self_listen: Arc<RwLock<Option<SocketAddr>>>,
    state_cb: StateUpdateCallback,
) -> InboundHandler {
    Arc::new(move |msg| {
        let extra = extra.clone();
        let router_slot = router_slot.clone();
        let snapshots = snapshots.clone();
        let registry = registry.clone();
        let posters = posters.clone();
        let http_work = http_work.clone();
        let self_listen = self_listen.clone();
        let state_cb = state_cb.clone();
        Box::pin(async move {
            if let Some(h) = extra {
                h(msg.clone()).await;
            }
            let Some(router) = router_slot.upgrade().and_then(|s| s.read().clone()) else {
                return;
            };
            let Some(reply) = router.handle_inbound(msg.clone()).await else {
                return;
            };
            let Some(rt) = snapshots
                .upgrade()
                .and_then(|snaps| snaps.read().get(&msg.channel_id).map(|e| e.runtime.clone()))
            else {
                return;
            };
            let Some(drv) = registry.get(&rt.kind) else {
                return;
            };
            let cur_posters = posters.read().clone();
            let cur_listen = *self_listen.read();
            let _ = send_interactive_reply(
                drv,
                rt,
                cur_posters,
                http_work,
                cur_listen,
                state_cb,
                &msg,
                &reply,
            )
            .await;
        })
    })
}

pub(super) fn persist_dropped_entry(
    store: &Store,
    channel_id: NotificationChannelId,
    msg: NotificationMessage,
) {
    let entry = NewNotificationDelivery {
        event_id: msg.event_id,
        channel_id,
        category: msg.category,
        event_kind: msg.event_kind,
        title: msg.title,
        status: NotificationDeliveryStatus::Dropped,
        error_message: Some("channel outbound queue full".to_string()),
        attempts: 1,
        created_at: None,
        finished_at: None,
    };
    if let Err(err) = store.record_notification_delivery(&entry) {
        tracing::warn!(
            error = %err,
            channel_id = %channel_id,
            "failed to record dropped notification"
        );
    }
}

pub(super) fn spawn_drop_logger(
    handle: &tokio::runtime::Handle,
    store: Weak<Store>,
    slot: Weak<Mutex<Option<mpsc::Sender<(NotificationChannelId, NotificationMessage)>>>>,
    writable: Arc<AtomicBool>,
    write_gate: Arc<RwLock<Arc<WriteGate>>>,
) -> mpsc::Sender<(NotificationChannelId, NotificationMessage)> {
    let (tx, mut rx) = mpsc::channel(DROP_LOG_QUEUE_CAPACITY);
    handle.spawn(async move {
        loop {
            match tokio::time::timeout(Duration::from_millis(250), rx.recv()).await {
                Ok(Some((channel_id, msg))) => {
                    flush_dropped_if_allowed(&store, &writable, &write_gate, channel_id, msg).await;
                }
                Ok(None) => break,
                Err(_) => {
                    let Some(slot_arc) = slot.upgrade() else {
                        break;
                    };
                    let mut guard = slot_arc.lock();
                    if let Ok((channel_id, msg)) = rx.try_recv() {
                        drop(guard);
                        flush_dropped_if_allowed(&store, &writable, &write_gate, channel_id, msg)
                            .await;
                        continue;
                    }
                    *guard = None;
                    break;
                }
            }
        }
    });
    tx
}

async fn flush_dropped_if_allowed(
    store: &Weak<Store>,
    writable: &AtomicBool,
    write_gate: &RwLock<Arc<WriteGate>>,
    channel_id: NotificationChannelId,
    msg: NotificationMessage,
) {
    if !writes_open(writable, write_gate) {
        return;
    }
    let Some(store) = store.upgrade() else {
        return;
    };
    let _ = tokio::task::spawn_blocking(move || {
        persist_dropped_entry(&store, channel_id, msg);
    })
    .await;
}

pub(super) fn cancel_and_abort_tasks(tasks: ChannelTasks) {
    tasks.cancel.cancel();
    tasks.inbound_cancel.cancel();
    if let Some(handle) = tasks.worker {
        handle.abort();
    }
    if let Some(handle) = tasks.inbound {
        handle.abort();
    }
}

pub(super) async fn join_channel_tasks(tasks: ChannelTasks) {
    tasks.cancel.cancel();
    tasks.inbound_cancel.cancel();
    if let Some(mut handle) = tasks.worker
        && tokio::time::timeout(Duration::from_secs(2), &mut handle)
            .await
            .is_err()
    {
        tracing::warn!("notification worker task did not stop within timeout; aborting");
        handle.abort();
    }
    if let Some(mut handle) = tasks.inbound
        && tokio::time::timeout(Duration::from_secs(2), &mut handle)
            .await
            .is_err()
    {
        tracing::warn!("notification inbound task did not stop within timeout; aborting");
        handle.abort();
    }
}

pub(super) async fn load_channel_ids(store: Arc<Store>) -> Option<Vec<NotificationChannelId>> {
    match tokio::task::spawn_blocking(move || {
        store
            .list_notification_channels()
            .map(|list| list.into_iter().map(|r| r.id).collect())
    })
    .await
    {
        Ok(Ok(ids)) => Some(ids),
        Ok(Err(err)) => {
            tracing::error!(error = %err, "failed to load notification channels on startup");
            None
        }
        Err(err) => {
            tracing::error!(error = %err, "notification startup loader panicked");
            None
        }
    }
}

pub(super) async fn load_channel_record(
    store: Arc<Store>,
    id: NotificationChannelId,
    ctx: &'static str,
) -> Option<store::NotificationChannelRecord> {
    match tokio::task::spawn_blocking(move || store.get_notification_channel(id)).await {
        Ok(Ok(rec)) => rec,
        Ok(Err(err)) => {
            tracing::error!(channel_id = %id, error = %err, "failed to load notification channel ({ctx})");
            None
        }
        Err(err) => {
            tracing::error!(channel_id = %id, error = %err, "notification channel loader panicked ({ctx})");
            None
        }
    }
}
