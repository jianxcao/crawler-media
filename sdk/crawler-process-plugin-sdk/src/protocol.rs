//! Typed HTTP over UDS protocol messages exchanged between host and process plugin.

use serde::{Deserialize, Serialize};

use crate::env::LibraryRoots;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HealthStatus {
    Ok,
    Starting,
    Draining,
    Degraded,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: HealthStatus,
    pub version: String,
    pub active_jobs: u64,
    pub drainable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl HealthResponse {
    pub fn ok(version: impl Into<String>, active_jobs: u64) -> Self {
        Self {
            status: HealthStatus::Ok,
            version: version.into(),
            active_jobs,
            drainable: active_jobs == 0,
            detail: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferCompletedEvent {
    pub event_id: String,
    pub schema_version: u32,
    pub occurred_at: i64,
    pub library_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_revision: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_version: Option<String>,
    pub media_id: String,
    pub relative_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_path: Option<String>,
    pub file_count: u64,
    pub total_bytes: u64,
    #[serde(default)]
    pub is_strm: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostLibrariesUpdatedEvent {
    pub event_id: String,
    pub schema_version: u32,
    pub occurred_at: i64,
    pub library_roots: Vec<LibraryRoots>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event_kind")]
pub enum HostEvent {
    #[serde(rename = "transfer.completed")]
    TransferCompleted(TransferCompletedEvent),
    #[serde(rename = "host.libraries.updated")]
    HostLibrariesUpdated(HostLibrariesUpdatedEvent),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaceWithStrmAction {
    pub action_id: String,
    pub library_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_revision: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_version: Option<String>,
    pub relative_path: String,
    pub strm_url: String,
    pub delete_local: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_size_bytes: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryRefreshAction {
    pub action_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relative_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum PluginAction {
    #[serde(rename = "replace_with_strm")]
    ReplaceWithStrm(ReplaceWithStrmAction),
    #[serde(rename = "library_refresh")]
    LibraryRefresh(LibraryRefreshAction),
}

impl PluginAction {
    pub fn action_id(&self) -> &str {
        match self {
            Self::ReplaceWithStrm(a) => &a.action_id,
            Self::LibraryRefresh(a) => &a.action_id,
        }
    }
}

/// Validate that an outbound plugin action ID can be represented safely as a
/// single percent-encoded URL path segment.
pub fn validate_action_id(action_id: &str) -> Result<(), String> {
    if action_id.is_empty()
        || matches!(action_id, "." | "..")
        || action_id.chars().any(char::is_control)
    {
        return Err(
            "action_id must be non-empty, not '.' or '..', and free of control characters".into(),
        );
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingActionsResponse {
    pub items: Vec<PluginAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActionAckOutcome {
    Applied,
    Duplicate,
    Rejected,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionAckRequest {
    pub outcome: ActionAckOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}
