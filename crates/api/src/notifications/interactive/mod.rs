//! Deterministic inbound interactive command router for Notification Hub.

mod commands;
pub mod defaults;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use domain::{
    Coverage, Media, NotificationChannelId, PosterSource, Subscribe, Torrent, User, UserId,
    UserRole,
};
use parking_lot::Mutex;
use tokio::sync::Mutex as AsyncMutex;

use super::driver::{BoxFuture, InboundMessage, OutboundButton};
use super::pairing::{PairingManager, PairingOutcome};
use crate::Store;
use crate::write_gate::WriteGate;

pub const DEDUPE_CAPACITY: usize = 512;
pub const SESSION_TTL: Duration = Duration::from_secs(10 * 60);
pub const MAX_CATALOG_CANDIDATES: usize = 8;
pub const MAX_TORRENT_CANDIDATES: usize = 5;
pub const MAX_SESSION_ENTRIES: usize = 1024;
const MAX_CHAT_LOCK_ENTRIES: usize = 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InteractiveReply {
    pub text: String,
    pub buttons: Vec<Vec<OutboundButton>>,
    pub poster: Option<PosterSource>,
}

impl InteractiveReply {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            buttons: Vec::new(),
            poster: None,
        }
    }

    pub fn with_buttons(mut self, buttons: Vec<Vec<OutboundButton>>) -> Self {
        self.buttons = buttons;
        self
    }

    pub fn with_poster(mut self, poster: Option<PosterSource>) -> Self {
        self.poster = poster;
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogCandidate {
    pub media: Media,
    pub overview: Option<String>,
    pub poster_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TorrentCandidate {
    pub site_name: String,
    pub torrent: Torrent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobSummary {
    pub kind: String,
    pub status: String,
    pub summary: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckinSummary {
    pub total_sites: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub detail: String,
}

pub trait CatalogSearcher: Send + Sync {
    fn search<'a>(
        &'a self,
        query: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<CatalogCandidate>, String>>;
}

pub trait TorrentSearcher: Send + Sync {
    fn search<'a>(
        &'a self,
        query: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<TorrentCandidate>, String>>;
}

pub trait SubscribeCreator: Send + Sync {
    fn create_subscribe<'a>(
        &'a self,
        user_id: UserId,
        media: Media,
        coverage: Coverage,
    ) -> BoxFuture<'a, Result<Subscribe, String>>;
}

pub trait InteractiveDownloader: Send + Sync {
    fn submit_download<'a>(
        &'a self,
        user_id: UserId,
        torrent: Torrent,
    ) -> BoxFuture<'a, Result<String, String>>;
}

pub trait CheckinTrigger: Send + Sync {
    fn trigger_checkin<'a>(
        &'a self,
        user_id: UserId,
    ) -> BoxFuture<'a, Result<CheckinSummary, String>>;
}

pub trait JobsLister: Send + Sync {
    fn list_recent<'a>(&'a self, limit: usize) -> BoxFuture<'a, Result<Vec<JobSummary>, String>>;
}

#[derive(Clone)]
pub enum StoreHandle {
    Strong(Arc<Store>),
    Weak(Weak<Store>),
}

impl StoreHandle {
    pub fn resolve(&self) -> Option<Arc<Store>> {
        match self {
            Self::Strong(store) => Some(store.clone()),
            Self::Weak(weak) => weak.upgrade(),
        }
    }
}

#[derive(Clone)]
pub struct InteractiveDeps {
    pub store: StoreHandle,
    pub pairing: Arc<PairingManager>,
    pub instance_writable: Option<Arc<AtomicBool>>,
    pub write_gate: Option<Arc<WriteGate>>,
    pub jobs_lister: Arc<dyn JobsLister>,
    pub catalog_search: Arc<dyn CatalogSearcher>,
    pub torrent_search: Arc<dyn TorrentSearcher>,
    pub subscribe_creator: Arc<dyn SubscribeCreator>,
    pub download_submitter: Arc<dyn InteractiveDownloader>,
    pub checkin_trigger: Arc<dyn CheckinTrigger>,
}

type ChatKey = (NotificationChannelId, String);

#[derive(Clone, Default)]
pub(super) struct ChatSession {
    pub(super) updated_at: Option<Instant>,
    pub(super) catalog_candidates: Vec<CatalogCandidate>,
    pub(super) selected: Option<CatalogCandidate>,
    pub(super) torrent_candidates: Vec<TorrentCandidate>,
}

impl ChatSession {
    fn is_expired(&self, now: Instant) -> bool {
        self.updated_at
            .is_some_and(|at| now.saturating_duration_since(at) > SESSION_TTL)
    }

    pub(super) fn touch(&mut self, now: Instant) {
        self.updated_at = Some(now);
    }
}

struct MessageDedupe {
    capacity: usize,
    order: VecDeque<(NotificationChannelId, String)>,
    map: std::collections::HashSet<(NotificationChannelId, String)>,
}

impl MessageDedupe {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            order: VecDeque::with_capacity(capacity.min(64)),
            map: std::collections::HashSet::with_capacity(capacity.min(64)),
        }
    }

    fn check_and_insert(&mut self, channel_id: NotificationChannelId, key: String) -> bool {
        let entry = (channel_id, key);
        if self.map.contains(&entry) {
            return true;
        }
        if self.order.len() >= self.capacity
            && let Some(evicted) = self.order.pop_front()
        {
            self.map.remove(&evicted);
        }
        self.order.push_back(entry.clone());
        self.map.insert(entry);
        false
    }
}

pub struct InteractiveRouter {
    deps: InteractiveDeps,
    dedupe: Mutex<MessageDedupe>,
    sessions: Mutex<HashMap<ChatKey, ChatSession>>,
    chat_locks: Mutex<HashMap<ChatKey, Arc<AsyncMutex<()>>>>,
}

impl InteractiveRouter {
    pub fn new(deps: InteractiveDeps) -> Self {
        Self {
            deps,
            dedupe: Mutex::new(MessageDedupe::new(DEDUPE_CAPACITY)),
            sessions: Mutex::new(HashMap::new()),
            chat_locks: Mutex::new(HashMap::new()),
        }
    }

    pub async fn handle_inbound(&self, msg: InboundMessage) -> Option<InteractiveReply> {
        let dedupe_key = match msg.callback.as_ref() {
            Some(cb) if !cb.callback_id.is_empty() => format!("cb:{}", cb.callback_id),
            Some(_) => String::new(),
            None => msg.message_id.clone(),
        };
        if !dedupe_key.is_empty()
            && self
                .dedupe
                .lock()
                .check_and_insert(msg.channel_id, dedupe_key)
        {
            return None;
        }

        let chat_key = (msg.channel_id, msg.chat_id.clone());
        let chat_lock = self.chat_lock_for(chat_key.clone());
        let _serial = chat_lock.lock().await;

        let Some(store) = self.deps.store.resolve() else {
            return Some(InteractiveReply::text("实例已停止。"));
        };

        // 1. Pairing check runs BEFORE authorization so an unbound admin can pair.
        let pairing_outcome = {
            let pairing = self.deps.pairing.clone();
            let store = store.clone();
            let msg_c = msg.clone();
            let writable = self.deps.instance_writable.clone();
            let write_gate = self.deps.write_gate.clone();
            tokio::task::spawn_blocking(move || match (writable, write_gate) {
                (Some(w), Some(g)) => pairing.try_consume_with_admission(&store, w, g, &msg_c),
                _ => pairing.try_consume(&store, &msg_c),
            })
            .await
            .unwrap_or(PairingOutcome::NotPairing)
        };
        if let Some(reply) = pairing_reply(pairing_outcome) {
            return Some(reply);
        }

        // 2. Live authorization check on EVERY non-pairing inbound message.
        let user = {
            let channel_id = msg.channel_id;
            let platform_user_id = msg.platform_user_id.clone();
            tokio::task::spawn_blocking(move || {
                authorize_live(&store, channel_id, &platform_user_id)
            })
            .await
            .ok()
            .flatten()
        };
        let Some(user) = user else {
            return Some(InteractiveReply::text(
                "未授权操作：请先由管理员绑定并启用当前账号。",
            ));
        };

        // 3. Route command or callback using per-chat TTL session state.
        let mut session = self.load_session(&chat_key);
        let reply = commands::dispatch(&self.deps, &user, &msg, &mut session).await;
        self.save_session(chat_key, session);
        Some(reply)
    }

    fn chat_lock_for(&self, key: ChatKey) -> Arc<AsyncMutex<()>> {
        let mut guard = self.chat_locks.lock();
        if let Some(lock) = guard.get(&key) {
            return lock.clone();
        }
        if guard.len() >= MAX_CHAT_LOCK_ENTRIES {
            guard.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        let lock = Arc::new(AsyncMutex::new(()));
        guard.insert(key, lock.clone());
        lock
    }

    fn load_session(&self, key: &ChatKey) -> ChatSession {
        let now = Instant::now();
        let mut guard = self.sessions.lock();
        guard.retain(|_, s| !s.is_expired(now));
        guard.get(key).cloned().unwrap_or_default()
    }

    fn save_session(&self, key: ChatKey, session: ChatSession) {
        let now = Instant::now();
        let mut guard = self.sessions.lock();
        if guard.len() >= MAX_SESSION_ENTRIES && !guard.contains_key(&key) {
            guard.retain(|_, s| !s.is_expired(now));
            if guard.len() >= MAX_SESSION_ENTRIES
                && let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, s)| s.updated_at.unwrap_or(now))
                    .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(key, session);
    }
}

fn authorize_live(
    store: &Store,
    channel_id: NotificationChannelId,
    platform_user_id: &str,
) -> Option<User> {
    let binding = store
        .find_notification_binding_by_platform(channel_id, platform_user_id)
        .ok()??;
    if !binding.allow_interaction {
        return None;
    }
    let user = store.get_user(binding.user_id).ok()??;
    if !user.enabled || user.role != UserRole::Admin {
        return None;
    }
    Some(user)
}

fn pairing_reply(outcome: PairingOutcome) -> Option<InteractiveReply> {
    match outcome {
        PairingOutcome::NotPairing => None,
        PairingOutcome::Paired { .. } => Some(InteractiveReply::text(
            "配对成功！已绑定当前管理员账号，发送 /help 查看可用指令。",
        )),
        PairingOutcome::InvalidCode { remaining_attempts } => Some(InteractiveReply::text(
            format!("配对码不正确，剩余尝试次数：{remaining_attempts}。"),
        )),
        PairingOutcome::Exhausted => Some(InteractiveReply::text(
            "配对失败次数已达上限，当前配对码已失效，请在设置页重新生成。",
        )),
        PairingOutcome::Expired => Some(InteractiveReply::text(
            "配对码已过期或不存在，请在设置页重新生成。",
        )),
        PairingOutcome::UserUnavailable => Some(InteractiveReply::text(
            "配对失败：目标账号已禁用或无管理员权限。",
        )),
    }
}
