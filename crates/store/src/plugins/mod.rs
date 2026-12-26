//! Authoritative plugin metadata and durable host intents. No package or runtime IO.
mod action_receipts;
mod admin_reads;
mod audit;
mod authority;
mod config;
mod dev_reload;
mod developer_mode;
mod grants;
mod idempotency;
mod lifecycle;
pub(crate) mod paging;
mod process_trust;
mod quota;
pub(crate) use quota::purge_retired_site_scopes;
mod records;
mod staged_accept;
mod staged_operations;
mod state;
mod state_types;
mod ui_trust;
mod upgrade;
pub use action_receipts::{
    PluginActionOutcome, PluginActionReceiptRecord, RecordPluginActionReceipt,
};
pub use admin_reads::{PluginAuditEvent, PluginConfigSummary, PluginTaskReceiptSummary};
pub use audit::RecordPluginAudit;
pub use authority::{
    PluginConfigAuthority, PluginSecurityScope, PluginStateAuthority,
    grant_scope_covers_command_target,
};
pub use developer_mode::{PLUGIN_DEVELOPER_MODE_SETTING_KEY, PluginDeveloperMode};
pub use grants::{PluginGrantRecord, PluginGrantStatus};
pub use idempotency::{PluginIdempotencyEnvelope, validate_idempotency_input};
pub use lifecycle::UninstalledPlugin;
pub use process_trust::{GrantPluginProcessTrust, PluginProcessTrustRecord};
pub use staged_operations::{
    AcceptStagedPluginOperation, AcceptedStagedPluginOperation, PendingPrivatePurge,
    PluginAdminOperation, StagedPluginIntent, StagedPluginOpKind,
};
pub use state_types::*;
pub use ui_trust::{GrantPluginUiTrust, PluginUiTrustRecord};
pub use upgrade::{
    ApplyPluginPackageSwitch, PluginStatePolicy, PluginStateResetPreview, PluginStateResetResult,
    PluginUpgradeConfig,
};
mod command_authority;
mod commands;
pub use command_authority::{PluginCommandAuthority, PluginCommandTarget};
pub(crate) use commands::MAX_COMMAND_RESULT_BYTES;
mod operation_payloads;
pub use operation_payloads::{
    PluginIndexerSearchCache, PluginIndexerSearchSiteBinding, ScheduleBindingSnapshot,
    encode_plugin_indexer_search_payload, plugin_indexer_search_payload_json,
};
mod operation_rows;
mod operation_types;
mod operations;
mod owned_download_commands;
pub use owned_download_commands::{
    BoundOwnedDownloadTarget, encode_host_owned_download_payload, is_owned_download_command_kind,
    strip_host_owned_download_payload,
};
mod reconciliation;
mod site_maintenance_commands;
pub use site_maintenance_commands::is_site_maintenance_command_kind;
pub(crate) use site_maintenance_commands::record_site_receipt_transition;
mod task_types;
mod tasks;
mod types;
pub use operation_types::*;
pub use task_types::*;
pub use types::*;
