//! Pluggable action queue + SSE broadcast hub for `/actions/*`.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::Stream;
use serde::Deserialize;
use tokio::sync::broadcast;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;

use crate::protocol::{ActionAckRequest, PendingActionsResponse, PluginAction};

/// Persistent or in-memory backing store for outbound host actions.
pub trait ActionStore: Send + Sync + 'static {
    fn push(&self, action: PluginAction);
    fn pending(&self, limit: usize) -> Vec<PluginAction>;
    fn ack(&self, action_id: &str, ack: &ActionAckRequest) -> bool;
}

/// Default in-memory queue (useful for fixtures and lightweight plugins).
#[derive(Default)]
pub struct MemoryActionStore {
    queue: Mutex<VecDeque<PluginAction>>,
}

impl ActionStore for MemoryActionStore {
    fn push(&self, action: PluginAction) {
        let mut q = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        if !q.iter().any(|a| a.action_id() == action.action_id()) {
            q.push_back(action);
        }
    }

    fn pending(&self, limit: usize) -> Vec<PluginAction> {
        let q = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        q.iter().take(limit).cloned().collect()
    }

    fn ack(&self, action_id: &str, _ack: &ActionAckRequest) -> bool {
        let mut q = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(pos) = q.iter().position(|a| a.action_id() == action_id) {
            q.remove(pos);
            true
        } else {
            false
        }
    }
}

/// Coordinates action persistence, SSE live streaming, and host acknowledgements.
#[derive(Clone)]
pub struct ActionHub {
    store: Arc<dyn ActionStore>,
    tx: broadcast::Sender<PluginAction>,
}

impl Default for ActionHub {
    fn default() -> Self {
        Self::new(Arc::new(MemoryActionStore::default()))
    }
}

impl ActionHub {
    pub fn new(store: Arc<dyn ActionStore>) -> Self {
        let (tx, _) = broadcast::channel(128);
        Self { store, tx }
    }

    /// Persist and publish an action to any connected SSE subscriber.
    pub fn enqueue(&self, action: PluginAction) {
        self.store.push(action.clone());
        let _ = self.tx.send(action);
    }

    pub fn pending(&self, limit: usize) -> Vec<PluginAction> {
        self.store.pending(limit)
    }

    pub fn ack(&self, action_id: &str, ack: &ActionAckRequest) -> bool {
        self.store.ack(action_id, ack)
    }

    /// Axum router implementing `/actions/stream`, `/actions/pending`, and `/actions/{action_id}/ack`.
    pub fn router(&self) -> Router {
        Router::new()
            .route("/actions/stream", get(stream_actions))
            .route("/actions/pending", get(list_pending))
            .route("/actions/{action_id}/ack", post(ack_action))
            .with_state(self.clone())
    }
}

#[derive(Deserialize)]
struct PendingQuery {
    limit: Option<usize>,
}

async fn list_pending(
    State(hub): State<ActionHub>,
    Query(query): Query<PendingQuery>,
) -> Json<PendingActionsResponse> {
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    Json(PendingActionsResponse {
        items: hub.pending(limit),
    })
}

async fn ack_action(
    State(hub): State<ActionHub>,
    Path(action_id): Path<String>,
    Json(ack): Json<ActionAckRequest>,
) -> StatusCode {
    if hub.ack(&action_id, &ack) {
        StatusCode::OK
    } else {
        StatusCode::NOT_FOUND
    }
}

async fn stream_actions(
    State(hub): State<ActionHub>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = hub.tx.subscribe();
    let stream = BroadcastStream::new(rx).filter_map(|item| {
        let action = item.ok()?;
        let id = action.action_id().to_string();
        let data = serde_json::to_string(&action).ok()?;
        Some(Ok(Event::default().id(id).event("action").data(data)))
    });
    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(20))
            .text("keepalive"),
    )
}
