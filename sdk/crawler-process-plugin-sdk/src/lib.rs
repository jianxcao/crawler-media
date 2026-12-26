//! Rust SDK for `crawler-media` managed process plugins (`runtime = "process"`).
//!
//! Encapsulates `CM_PLUGIN_*` environment parsing, Unix Domain Socket (`0600`)
//! serving via `axum`, standalone TCP fallback (`--listen`), graceful `SIGTERM`
//! draining, typed host events/actions, SSE action streaming, and `X-CM-*`
//! identity extraction.

pub mod actions;
pub mod env;
pub mod extractors;
pub mod protocol;
pub mod server;

pub use actions::{ActionHub, ActionStore, EnqueueOutcome, MemoryActionStore, PendingActionsPage};
pub use env::{LibraryRootEntry, LibraryRoots, ListenTarget, PluginRuntimeEnv, SdkEnvError};
pub use extractors::HostIdentity;
pub use protocol::{
    ActionAckOutcome, ActionAckRequest, HealthResponse, HealthStatus, HostEvent,
    HostLibrariesUpdatedEvent, LibraryRefreshAction, PendingActionsResponse, PluginAction,
    ReplaceWithStrmAction, TransferCompletedEvent, validate_action_id,
};
pub use server::{SdkServerError, serve, serve_with_shutdown};
