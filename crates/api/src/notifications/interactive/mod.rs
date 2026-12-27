//! Deterministic inbound interactive command router for Notification Hub.

mod buttons;
mod commands;
pub mod defaults;
mod session;

use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;

use domain::{
    Coverage, Media, NotificationChannelId, PosterSource, Subscribe, Torrent, User, UserId,
    UserRole,
};
use parking_lot::Mutex;

use super::driver::{BoxFuture, InboundMessage, OutboundButton};
use super::pairing::{PairingManager, PairingOutcome};
use crate::Store;
use crate::write_gate::WriteGate;
use session::{
    ChatKey, ChatSession, EnqueueOutcome, RouterState, chat_key, delivery_key, try_enqueue_job,
};
pub use session::{DEDUPE_CAPACITY, MAX_SESSION_ENTRIES, SESSION_TTL};

pub const MAX_CATALOG_CANDIDATES: usize = 8;
pub const MAX_TORRENT_CANDIDATES: usize = 5;
const BUSY_REPLY: &str = "当前会话繁忙，请稍后重试。";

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

pub struct InteractiveRouter {
    deps: InteractiveDeps,
    state: Arc<Mutex<RouterState>>,
}

impl InteractiveRouter {
    pub fn new(deps: InteractiveDeps) -> Self {
        Self {
            deps,
            state: Arc::new(Mutex::new(RouterState::new())),
        }
    }

    pub async fn handle_inbound(&self, msg: InboundMessage) -> Option<InteractiveReply> {
        let dedupe = delivery_key(&msg);
        let key = chat_key(&msg);
        let deps = self.deps.clone();
        let state = Arc::clone(&self.state);
        match try_enqueue_job(&self.state, key, dedupe, msg, move |actor_key, mut rx| {
            tokio::spawn(async move {
                loop {
                    let Some(job) = rx.recv().await else {
                        let mut guard = state.lock();
                        if guard
                            .actors
                            .get(&actor_key)
                            .is_some_and(|tx| tx.is_closed())
                        {
                            guard.actors.remove(&actor_key);
                        }
                        break;
                    };
                    let reply = process_serialized(&deps, &state, &actor_key, job.msg).await;
                    let _ = job.reply_tx.send(reply);
                    // Reap actor once its queue drains so idle chats hold zero tasks.
                    let mut guard = state.lock();
                    if rx.is_empty() {
                        guard.actors.remove(&actor_key);
                        drop(guard);
                        break;
                    }
                }
            });
        }) {
            EnqueueOutcome::Duplicate => None,
            EnqueueOutcome::Busy => Some(InteractiveReply::text(BUSY_REPLY)),
            EnqueueOutcome::Enqueued(rx) => rx.await.ok().flatten(),
        }
    }
}

async fn process_serialized(
    deps: &InteractiveDeps,
    state: &Arc<Mutex<RouterState>>,
    chat_key: &ChatKey,
    msg: InboundMessage,
) -> Option<InteractiveReply> {
    let Some(store) = deps.store.resolve() else {
        return Some(InteractiveReply::text("实例已停止。"));
    };

    // 1. Pairing check runs BEFORE authorization so an unbound admin can pair.
    let pairing_outcome = {
        let pairing = deps.pairing.clone();
        let store = store.clone();
        let msg_c = msg.clone();
        let writable = deps.instance_writable.clone();
        let write_gate = deps.write_gate.clone();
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
        tokio::task::spawn_blocking(move || authorize_live(&store, channel_id, &platform_user_id))
            .await
            .ok()
            .flatten()
    };
    let Some(user) = user else {
        return Some(InteractiveReply::text(
            "未授权操作：请先由管理员绑定并启用当前账号。",
        ));
    };

    // 3. Route command or callback using isolated per-chat/user/thread TTL session state.
    let mut session = state.lock().load_session(chat_key, user.id);
    let reply = commands::dispatch(deps, &user, &msg, &mut session).await;
    state.lock().save_session(chat_key.clone(), session);
    Some(reply)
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
