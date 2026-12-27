use std::fmt;

use domain::UserId;
use plugin_package::SchemaFieldError;
use serde::{Deserialize, Serialize};
use store::plugins::{
    CanonicalPluginRequest, PluginGrant, PluginGrantScope, PluginGrantStatus, PluginLifecycle,
    PluginOperationState, PluginSecurityScope,
};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

pub use super::errors::PluginServiceError;
pub(crate) use super::errors::map_package_err;

pub(crate) fn format_rfc3339(ts: i64) -> String {
    OffsetDateTime::from_unix_timestamp(ts)
        .ok()
        .and_then(|dt| dt.format(&Rfc3339).ok())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".into())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReauthPurpose {
    #[serde(rename = "developer-mode:enable")]
    DeveloperModeEnable,
    #[serde(rename = "plugin:upgrade")]
    PluginUpgrade,
    #[serde(rename = "plugin:rollback")]
    PluginRollback,
    #[serde(rename = "plugin:state-reset")]
    PluginStateReset,
    #[serde(rename = "plugin:upload")]
    PluginUpload,
    #[serde(rename = "plugin-ui-trust")]
    PluginUiTrust,
    #[serde(rename = "plugin-process-trust")]
    PluginProcessTrust,
}

impl ReauthPurpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DeveloperModeEnable => "developer-mode:enable",
            Self::PluginUpgrade => "plugin:upgrade",
            Self::PluginRollback => "plugin:rollback",
            Self::PluginStateReset => "plugin:state-reset",
            Self::PluginUpload => "plugin:upload",
            Self::PluginUiTrust => "plugin-ui-trust",
            Self::PluginProcessTrust => "plugin-process-trust",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "developer-mode:enable" => Some(Self::DeveloperModeEnable),
            "plugin:upgrade" => Some(Self::PluginUpgrade),
            "plugin:rollback" => Some(Self::PluginRollback),
            "plugin:state-reset" => Some(Self::PluginStateReset),
            "plugin:upload" => Some(Self::PluginUpload),
            "plugin-ui-trust" => Some(Self::PluginUiTrust),
            "plugin-process-trust" => Some(Self::PluginProcessTrust),
            _ => None,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ReauthTokenView {
    pub reauth_token: String,
    pub expires_at: String,
    pub purpose: ReauthPurpose,
}

impl fmt::Debug for ReauthTokenView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReauthTokenView")
            .field("reauth_token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .field("purpose", &self.purpose)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PagedView<T> {
    pub items: Vec<T>,
    pub next_cursor: Option<String>,
}

#[derive(Clone)]
pub struct StageUploadInput {
    pub actor_user_id: UserId,
    pub upload_id: Uuid,
    pub cmplugin_bytes: Vec<u8>,
    pub expected_sha256: Option<String>,
    pub reauth_token: String,
    pub idempotency_key: String,
    pub request: CanonicalPluginRequest,
}

impl fmt::Debug for StageUploadInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StageUploadInput")
            .field("actor_user_id", &self.actor_user_id)
            .field("upload_id", &self.upload_id)
            .field("cmplugin_bytes_len", &self.cmplugin_bytes.len())
            .field("expected_sha256", &self.expected_sha256)
            .field("reauth_token", &"[REDACTED]")
            .field("idempotency_key", &self.idempotency_key)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedUploadView {
    pub upload_id: Uuid,
    pub hash: String,
    pub expires_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSettingsView {
    pub developer_mode: bool,
    pub revision: i64,
    pub updated_at: Option<String>,
    pub updated_by: Option<String>,
}

#[derive(Clone)]
pub struct EnableDeveloperModeInput {
    pub reauth_token: String,
    pub expected_revision: i64,
    pub idempotency_key: String,
    pub request: CanonicalPluginRequest,
}

#[derive(Clone, Debug)]
pub struct DisableDeveloperModeInput {
    pub expected_revision: i64,
    pub idempotency_key: String,
    pub request: CanonicalPluginRequest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantView {
    pub capability: String,
    pub scope: PluginGrantScope,
    pub sensitive: bool,
    pub status: PluginGrantStatus,
}

fn default_wasm_runtime() -> String {
    "wasm".to_string()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSummaryView {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default = "default_wasm_runtime")]
    pub runtime: String,
    pub package_hash: String,
    pub source: String,
    pub revision: i64,
    pub config_revision: i64,
    pub generation: i64,
    pub enabled: bool,
    pub lifecycle: PluginLifecycle,
    pub health: String,
    pub required_grants: Vec<String>,
    pub effective_grants: Vec<PluginGrant>,
    pub active_operation_id: Option<Uuid>,
    pub failure_reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginDetailView {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default = "default_wasm_runtime")]
    pub runtime: String,
    pub package_hash: String,
    pub source: String,
    pub revision: i64,
    pub config_revision: i64,
    pub generation: i64,
    pub enabled: bool,
    pub lifecycle: PluginLifecycle,
    pub health: String,
    pub required_grants: Vec<String>,
    pub effective_grants: Vec<PluginGrant>,
    pub active_operation_id: Option<Uuid>,
    pub failure_reason: Option<String>,
    pub state_schema: u32,
    pub credential_bound: bool,
    pub task_count: usize,
    pub version_count: usize,
    #[serde(default)]
    pub writable_dir_slots: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginConfigSchemaView {
    pub plugin_id: String,
    pub schema_revision: String,
    pub schema: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginConfigView {
    pub tasks: Vec<PluginTaskRevision>,
    pub plugin_id: String,
    pub revision: i64,
    pub config_revision: i64,
    pub schema_revision: String,
    pub values: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_revision_change: Option<PluginConfigTaskChange>,
}

/// Exact task revision transition committed by a config write; GET omits it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginConfigTaskChange {
    pub task_id: String,
    pub binding_id: Uuid,
    pub previous_definition_revision: i64,
    pub definition_revision: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginTaskRevision {
    pub task_id: String,
    pub binding_id: Uuid,
    pub definition_revision: i64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PluginTaskRestorePrecondition {
    pub binding_id: Uuid,
    pub generation: i64,
}

#[derive(Clone)]
pub struct ValidateConfigInput {
    pub schema_revision: String,
    pub values: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConfigValidationView {
    pub valid: bool,
    pub schema_revision: String,
    pub values: serde_json::Value,
}

#[derive(Clone)]
pub struct UpdateConfigInput {
    pub expected_tasks: Vec<PluginTaskRevision>,
    pub actor_user_id: UserId,
    pub schema_revision: String,
    pub values: serde_json::Value,
    pub expected_revision: i64,
    pub idempotency_key: String,
    pub request: CanonicalPluginRequest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionsView {
    pub plugin_id: String,
    pub package_hash: String,
    pub revision: i64,
    pub required_capabilities: Vec<String>,
    pub effective_grants: Vec<GrantView>,
}

#[derive(Clone, Debug)]
pub struct PreparePermissionsInput {
    pub requested_grants: Vec<PluginGrant>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantDiffView {
    pub added: Vec<PluginGrant>,
    pub kept: Vec<PluginGrant>,
    pub removed: Vec<PluginGrant>,
    pub required: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparationImpactView {
    pub summary: String,
    pub requires_drain: bool,
    pub requires_reauth: bool,
    pub resets_state: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PermissionsPreparationView {
    pub preparation_id: Uuid,
    pub plugin_id: String,
    pub package_hash: String,
    pub base_revision: i64,
    pub grant_diff: GrantDiffView,
    pub impact: PreparationImpactView,
    pub consent_token: String,
    pub expires_at: String,
}

impl fmt::Debug for PermissionsPreparationView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PermissionsPreparationView")
            .field("preparation_id", &self.preparation_id)
            .field("plugin_id", &self.plugin_id)
            .field("package_hash", &self.package_hash)
            .field("base_revision", &self.base_revision)
            .field("consent_token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[derive(Clone)]
pub struct GrantPermissionsInput {
    pub actor_user_id: UserId,
    pub consent_token: String,
    pub grants: Vec<PluginGrant>,
    pub expected_revision: i64,
    pub idempotency_key: String,
    pub request: CanonicalPluginRequest,
}

#[derive(Clone, Debug)]
pub struct RevokePermissionsInput {
    pub actor_user_id: UserId,
    pub grants: Vec<PluginGrant>,
    pub reason: String,
    pub expected_revision: i64,
    pub idempotency_key: String,
    pub request: CanonicalPluginRequest,
}

#[derive(Clone, Debug)]
pub struct EnablePluginInput {
    pub actor_user_id: UserId,
    pub expected_revision: i64,
    pub idempotency_key: String,
    pub request: CanonicalPluginRequest,
}

#[derive(Clone, Debug)]
pub struct DisablePluginInput {
    pub actor_user_id: UserId,
    pub reason: Option<String>,
    pub expected_revision: i64,
    pub idempotency_key: String,
    pub request: CanonicalPluginRequest,
}

#[derive(Clone, Debug)]
pub struct UninstallPluginInput {
    pub actor_user_id: UserId,
    pub remove_private_data: bool,
    pub expected_revision: i64,
    pub idempotency_key: String,
    pub request: CanonicalPluginRequest,
}

#[derive(Clone, Debug)]
pub struct PrepareInstallInput {
    pub actor_user_id: UserId,
    pub upload_id: Option<Uuid>,
    pub repo_id: Option<String>,
    pub plugin_id: Option<String>,
    pub version: Option<String>,
    pub idempotency_key: String,
    pub request: CanonicalPluginRequest,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct InstallationPreparationView {
    pub preparation_id: Uuid,
    pub plugin_id: String,
    pub version: String,
    pub package_hash: String,
    pub base_revision: i64,
    pub runtime: plugin_package::PluginRuntime,
    #[serde(default)]
    pub process_preview: Option<super::process::preview::ProcessPreviewView>,
    pub required_capabilities: Vec<String>,
    #[serde(default)]
    pub http_destinations: Vec<plugin_package::HttpDestinationManifest>,
    pub grant_diff: GrantDiffView,
    pub config_schema: serde_json::Value,
    pub config_schema_revision: String,
    pub state_schema: u32,
    pub impact: PreparationImpactView,
    pub consent_token: String,
    pub expires_at: String,
}

impl fmt::Debug for InstallationPreparationView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InstallationPreparationView")
            .field("preparation_id", &self.preparation_id)
            .field("plugin_id", &self.plugin_id)
            .field("version", &self.version)
            .field("package_hash", &self.package_hash)
            .field("consent_token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[derive(Clone)]
pub struct ExecuteInstallInput {
    pub actor_user_id: UserId,
    pub preparation_id: Uuid,
    pub consent_token: String,
    pub grants: Vec<PluginGrant>,
    pub expected_revision: i64,
    pub idempotency_key: String,
    pub request: CanonicalPluginRequest,
}

#[derive(Clone)]
pub struct UpgradeTargetConfigInput {
    pub use_schema_defaults: bool,
    pub schema_revision: String,
    pub values: serde_json::Value,
}

#[derive(Clone)]
pub struct PrepareUpgradeInput {
    pub actor_user_id: UserId,
    pub version: String,
    pub upload_id: Option<Uuid>,
    pub package_hash: Option<String>,
    pub repo_id: Option<String>,
    pub target_config: UpgradeTargetConfigInput,
    pub state_policy: String,
    pub reset_scopes: Option<Vec<PluginSecurityScope>>,
    pub expected_revision: i64,
    pub idempotency_key: String,
    pub request: CanonicalPluginRequest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateResetPreviewView {
    pub kv_entries: i64,
    pub blob_entries: i64,
    pub kv_bytes: i64,
    pub blob_bytes: i64,
    pub state_revision: i64,
    #[serde(default)]
    pub removes_private_data: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateDiffView {
    pub old_state_schema: u32,
    pub new_state_schema: u32,
    pub schema_changed: bool,
    pub preserve_allowed: bool,
    pub reset_preview: Option<StateResetPreviewView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigDiffView {
    pub old_schema_revision: Option<String>,
    pub new_schema_revision: String,
    pub target_config_digest: String,
    pub existing_valid: bool,
    pub validation_errors: Vec<SchemaFieldError>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct UpgradePreparationView {
    pub preparation_id: Uuid,
    pub plugin_id: String,
    pub version: String,
    pub package_hash: String,
    pub base_revision: i64,
    pub runtime: plugin_package::PluginRuntime,
    #[serde(default)]
    pub process_preview: Option<super::process::preview::ProcessPreviewView>,
    pub state_policy: String,
    #[serde(default)]
    pub target_config_digest: String,
    #[serde(default)]
    pub http_destinations: Vec<plugin_package::HttpDestinationManifest>,
    pub grant_diff: GrantDiffView,
    pub config_diff: ConfigDiffView,
    pub state_diff: StateDiffView,
    pub impact: PreparationImpactView,
    pub consent_token: String,
    pub expires_at: String,
}

impl fmt::Debug for UpgradePreparationView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpgradePreparationView")
            .field("preparation_id", &self.preparation_id)
            .field("plugin_id", &self.plugin_id)
            .field("version", &self.version)
            .field("package_hash", &self.package_hash)
            .field("state_policy", &self.state_policy)
            .field("consent_token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[derive(Clone)]
pub struct ExecuteUpgradeInput {
    pub actor_user_id: UserId,
    pub expected_tasks: Option<Vec<PluginTaskRevision>>,
    pub preparation_id: Uuid,
    pub consent_token: String,
    pub grants: Vec<PluginGrant>,
    pub state_policy: String,
    pub target_config_digest: String,
    pub reauth_token: Option<String>,
    pub expected_revision: i64,
    pub idempotency_key: String,
    pub request: CanonicalPluginRequest,
}

#[derive(Clone)]
pub struct RollbackInput {
    pub actor_user_id: UserId,
    pub package_hash: String,
    pub preparation_id: Uuid,
    pub consent_token: String,
    pub grants: Vec<PluginGrant>,
    pub state_policy: String,
    pub target_config_digest: String,
    pub reauth_token: Option<String>,
    pub expected_revision: i64,
    pub idempotency_key: String,
    pub request: CanonicalPluginRequest,
}

#[derive(Clone, Debug)]
pub struct PrepareStateResetInput {
    pub security_scopes: Vec<PluginSecurityScope>,
    pub remove_private_data: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct StateResetPreparationView {
    pub preparation_id: Uuid,
    pub plugin_id: String,
    pub base_revision: i64,
    pub kv_entries: i64,
    pub blob_entries: i64,
    pub kv_bytes: i64,
    pub blob_bytes: i64,
    pub state_revision: i64,
    pub remove_private_data: bool,
    pub consent_token: String,
    pub expires_at: String,
}

impl fmt::Debug for StateResetPreparationView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StateResetPreparationView")
            .field("preparation_id", &self.preparation_id)
            .field("plugin_id", &self.plugin_id)
            .field("base_revision", &self.base_revision)
            .field("state_revision", &self.state_revision)
            .field("remove_private_data", &self.remove_private_data)
            .field("consent_token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[derive(Clone)]
pub struct ExecuteStateResetInput {
    pub actor_user_id: UserId,
    pub security_scopes: Vec<PluginSecurityScope>,
    pub remove_private_data: bool,
    pub consent_token: String,
    pub reauth_token: String,
    pub expected_revision: i64,
    pub idempotency_key: String,
    pub request: CanonicalPluginRequest,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OperationAdminView {
    pub operation_id: Uuid,
    pub plugin_id: Option<String>,
    pub kind: String,
    pub state: PluginOperationState,
    pub phase: String,
    pub revision: i64,
    pub generation: Option<i64>,
    pub job_id: Option<String>,
    pub progress: u8,
    pub blocked_reason: Option<String>,
    pub error: Option<String>,
    pub result: Option<serde_json::Value>,
    pub next_run_at: Option<String>,
    pub retry_after_ms: Option<u64>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug)]
pub struct CancelOperationInput {
    pub actor_user_id: UserId,
    pub reason: Option<String>,
    pub expected_revision: i64,
    pub idempotency_key: String,
    pub request: CanonicalPluginRequest,
}

#[derive(Clone, Debug)]
pub struct ResumeOperationInput {
    pub actor_user_id: UserId,
    pub expected_revision: i64,
    pub evidence_ref: Option<String>,
    pub idempotency_key: String,
    pub request: CanonicalPluginRequest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskScheduleView {
    pub interval_secs: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskAdminView {
    pub id: String,
    pub binding_id: Uuid,
    pub plugin_id: String,
    pub definition_revision: i64,
    pub projection_pending: bool,
    pub enabled: bool,
    pub schedule: TaskScheduleView,
    pub config: serde_json::Value,
    pub last_job: Option<String>,
    pub next_run_after: Option<String>,
    pub ownership_summary: String,
}

#[derive(Clone, Debug)]
pub struct UpdateTaskInput {
    pub actor_user_id: UserId,
    pub enabled: bool,
    pub interval_secs: Option<i64>,
    pub config: serde_json::Value,
    pub expected_revision: i64,
    pub idempotency_key: String,
    pub request: CanonicalPluginRequest,
}

#[derive(Clone, Debug)]
pub struct RunTaskInput {
    pub actor_user_id: UserId,
    pub input: serde_json::Value,
    pub expected_revision: i64,
    pub idempotency_key: String,
    pub request: CanonicalPluginRequest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskReceiptView {
    pub command_id: Uuid,
    pub operation_id: Uuid,
    pub job_id: Option<String>,
    pub scope: Vec<PluginGrantScope>,
    pub generation: Option<i64>,
    pub state: PluginOperationState,
    pub phase: String,
    pub effect: String,
    pub evidence: Option<String>,
    pub observed_at: String,
}

#[derive(Clone, Debug)]
pub struct SubmitAdminCommandInput {
    pub actor_user_id: UserId,
    pub kind: String,
    pub payload: serde_json::Value,
    pub targets: Vec<store::plugins::PluginCommandTarget>,
    pub evidence_ref: Option<String>,
    pub expected_revision: i64,
    pub idempotency_key: String,
    pub request: CanonicalPluginRequest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEventView {
    pub operation_id: Uuid,
    pub plugin_id: Option<String>,
    pub action: String,
    pub subject_kind: String,
    pub canonical_method: String,
    pub canonical_path: String,
    pub state: PluginOperationState,
    pub phase: String,
    pub effect: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginMetricsView {
    pub plugin_id: String,
    pub window_secs: u64,
    pub active_workers: usize,
    pub in_flight_invocations: usize,
    pub draining: bool,
    pub unknown_operations: usize,
    pub total_invocations: u64,
    pub total_errors: u64,
    pub avg_latency_ms: f64,
    pub max_latency_ms: u64,
}
