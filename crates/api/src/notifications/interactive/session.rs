//! Bounded per-chat actor queue, typed delivery deduplication, and isolated session keys.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use domain::{NotificationChannelId, UserId};
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};

use super::{CatalogCandidate, InteractiveReply, TorrentCandidate};
use crate::notifications::driver::InboundMessage;

pub const DEDUPE_CAPACITY: usize = 512;
pub const SESSION_TTL: Duration = Duration::from_secs(10 * 60);
pub const MAX_SESSION_ENTRIES: usize = 1024;
pub const CHAT_QUEUE_CAPACITY: usize = 16;
const MAX_CHAT_ACTORS: usize = 1024;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum InboundId {
    Message(String),
    Callback(String),
}

pub(super) type DeliveryKey = (NotificationChannelId, String, InboundId);
pub(super) type ChatKey = (NotificationChannelId, String, String, Option<String>);

pub(super) fn delivery_key(msg: &InboundMessage) -> Option<DeliveryKey> {
    let inbound_id = match msg.callback.as_ref() {
        Some(cb) if !cb.callback_id.is_empty() => InboundId::Callback(cb.callback_id.clone()),
        Some(_) => return None,
        None if !msg.message_id.is_empty() => InboundId::Message(msg.message_id.clone()),
        None => return None,
    };
    Some((msg.channel_id, msg.chat_id.clone(), inbound_id))
}

pub(super) fn chat_key(msg: &InboundMessage) -> ChatKey {
    (
        msg.channel_id,
        msg.chat_id.clone(),
        msg.platform_user_id.clone(),
        msg.thread_id.clone(),
    )
}

#[derive(Clone, Default)]
pub(super) struct ChatSession {
    pub(super) owner_user_id: Option<UserId>,
    pub(super) updated_at: Option<Instant>,
    pub(super) catalog_token: Option<String>,
    pub(super) catalog_candidates: Vec<CatalogCandidate>,
    pub(super) selection_token: Option<String>,
    pub(super) selected: Option<CatalogCandidate>,
    pub(super) torrent_token: Option<String>,
    pub(super) torrent_candidates: Vec<TorrentCandidate>,
}

impl ChatSession {
    pub(super) fn is_expired(&self, now: Instant) -> bool {
        self.updated_at
            .is_some_and(|at| now.saturating_duration_since(at) > SESSION_TTL)
    }

    pub(super) fn touch(&mut self, now: Instant) {
        self.updated_at = Some(now);
    }

    pub(super) fn clear_downstream_selection(&mut self) {
        self.selection_token = None;
        self.selected = None;
        self.torrent_token = None;
        self.torrent_candidates.clear();
    }

    pub(super) fn clear_all_results(&mut self) {
        self.catalog_token = None;
        self.catalog_candidates.clear();
        self.clear_downstream_selection();
    }
}

pub(super) struct MessageDedupe {
    capacity: usize,
    order: VecDeque<DeliveryKey>,
    map: HashSet<DeliveryKey>,
}

impl MessageDedupe {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            order: VecDeque::with_capacity(capacity.min(64)),
            map: HashSet::with_capacity(capacity.min(64)),
        }
    }

    pub(super) fn contains(&self, key: &DeliveryKey) -> bool {
        self.map.contains(key)
    }

    pub(super) fn insert(&mut self, key: DeliveryKey) {
        if self.map.contains(&key) {
            return;
        }
        if self.order.len() >= self.capacity
            && let Some(evicted) = self.order.pop_front()
        {
            self.map.remove(&evicted);
        }
        self.order.push_back(key.clone());
        self.map.insert(key);
    }
}

pub(super) struct ChatJob {
    pub(super) msg: InboundMessage,
    pub(super) reply_tx: oneshot::Sender<Option<InteractiveReply>>,
}

pub(super) struct RouterState {
    pub(super) dedupe: MessageDedupe,
    pub(super) sessions: HashMap<ChatKey, ChatSession>,
    pub(super) actors: HashMap<ChatKey, mpsc::Sender<ChatJob>>,
}

impl RouterState {
    pub(super) fn new() -> Self {
        Self {
            dedupe: MessageDedupe::new(DEDUPE_CAPACITY),
            sessions: HashMap::new(),
            actors: HashMap::new(),
        }
    }

    pub(super) fn prune_closed_actors(&mut self) {
        if self.actors.len() >= MAX_CHAT_ACTORS {
            self.actors.retain(|_, tx| !tx.is_closed());
        }
    }

    pub(super) fn load_session(&mut self, key: &ChatKey, owner_user_id: UserId) -> ChatSession {
        let now = Instant::now();
        self.sessions.retain(|_, s| !s.is_expired(now));
        match self.sessions.get(key) {
            Some(existing) if existing.owner_user_id == Some(owner_user_id) => existing.clone(),
            _ => {
                // Owner changed or session missing/expired: drop any stale state.
                self.sessions.remove(key);
                ChatSession {
                    owner_user_id: Some(owner_user_id),
                    ..Default::default()
                }
            }
        }
    }

    pub(super) fn save_session(&mut self, key: ChatKey, session: ChatSession) {
        if session.updated_at.is_none() {
            return;
        }
        let now = Instant::now();
        if self.sessions.len() >= MAX_SESSION_ENTRIES && !self.sessions.contains_key(&key) {
            self.sessions.retain(|_, s| !s.is_expired(now));
            if self.sessions.len() >= MAX_SESSION_ENTRIES
                && let Some(oldest_key) = self
                    .sessions
                    .iter()
                    .min_by_key(|(_, s)| s.updated_at.unwrap_or(now))
                    .map(|(k, _)| k.clone())
            {
                self.sessions.remove(&oldest_key);
            }
        }
        self.sessions.insert(key, session);
    }
}

pub(super) enum EnqueueOutcome {
    Duplicate,
    Busy,
    Enqueued(oneshot::Receiver<Option<InteractiveReply>>),
}

pub(super) fn try_enqueue_job(
    state: &Arc<Mutex<RouterState>>,
    key: ChatKey,
    dedupe: Option<DeliveryKey>,
    msg: InboundMessage,
    spawn_actor: impl FnOnce(ChatKey, mpsc::Receiver<ChatJob>),
) -> EnqueueOutcome {
    let (reply_tx, reply_rx) = oneshot::channel();
    let mut job = ChatJob { msg, reply_tx };
    let mut guard = state.lock();
    if let Some(dk) = dedupe.as_ref()
        && guard.dedupe.contains(dk)
    {
        return EnqueueOutcome::Duplicate;
    }
    if let Some(tx) = guard.actors.get(&key) {
        match tx.try_send(job) {
            Ok(()) => {
                if let Some(dk) = dedupe {
                    guard.dedupe.insert(dk);
                }
                return EnqueueOutcome::Enqueued(reply_rx);
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                return EnqueueOutcome::Busy;
            }
            Err(mpsc::error::TrySendError::Closed(returned)) => {
                job = returned;
                guard.actors.remove(&key);
            }
        }
    }
    guard.prune_closed_actors();
    let (tx, rx) = mpsc::channel(CHAT_QUEUE_CAPACITY);
    if tx.try_send(job).is_err() {
        return EnqueueOutcome::Busy;
    }
    guard.actors.insert(key.clone(), tx);
    if let Some(dk) = dedupe {
        guard.dedupe.insert(dk);
    }
    drop(guard);
    spawn_actor(key, rx);
    EnqueueOutcome::Enqueued(reply_rx)
}
