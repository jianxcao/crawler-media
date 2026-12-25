use serde_json::Value;
use store::download_operations::{BoostTaskFactRecord, BoostTaskState, DownloadOwnershipState};
use store::plugins::{BoundOwnedDownloadTarget, strip_host_owned_download_payload};

use crate::plugins::PluginServiceError;

#[derive(Debug)]
pub(super) enum BoundLookupError {
    Foreign,
    MissingTaskFact,
    RevisionConflict,
    Invalid(&'static str),
    Store(store::StoreError),
}

impl From<store::StoreError> for BoundLookupError {
    fn from(err: store::StoreError) -> Self {
        Self::Store(err)
    }
}

impl BoundLookupError {
    pub(super) fn into_service_error(self) -> PluginServiceError {
        match self {
            Self::Foreign => PluginServiceError::forbidden(
                "plugin.foreign_task",
                "target task is not owned by this plugin",
            ),
            Self::MissingTaskFact => PluginServiceError::not_found(
                "plugin.task_missing",
                "bound download task fact does not exist",
            ),
            Self::RevisionConflict => PluginServiceError::conflict(
                "plugin.revision_conflict",
                "target task revision does not match the selected handle",
            ),
            Self::Invalid(msg) => PluginServiceError::invalid("plugin.invalid_input", msg),
            Self::Store(err) => PluginServiceError::Store(err),
        }
    }

    pub(super) fn as_effect_phase(&self) -> &'static str {
        match self {
            Self::Foreign => "task-not-found",
            Self::MissingTaskFact => "task-not-found",
            Self::RevisionConflict => "revision-conflict",
            Self::Invalid(_) => "invalid-bound-target",
            Self::Store(_) => "read-task-failed",
        }
    }
}

pub(super) fn unwrap_host_bound_payload(raw: &[u8]) -> (&[u8], bool) {
    match strip_host_owned_download_payload(raw) {
        Some(inner) => (inner, true),
        None => (raw, false),
    }
}

pub(super) fn parse_single_bound_target(
    payload: &Value,
) -> Result<BoundOwnedDownloadTarget, BoundLookupError> {
    let val = payload
        .get("bound_target")
        .ok_or(BoundLookupError::Invalid("missing host bound_target"))?;
    let target: BoundOwnedDownloadTarget = serde_json::from_value(val.clone())
        .map_err(|_| BoundLookupError::Invalid("invalid host bound_target"))?;
    validate_bound_target_fields(&target)?;
    Ok(target)
}

pub(super) fn parse_prepare_bound_target(
    payload: &Value,
) -> Result<BoundOwnedDownloadTarget, BoundLookupError> {
    let arr = payload
        .get("bound_targets")
        .and_then(Value::as_array)
        .ok_or(BoundLookupError::Invalid("missing host bound_targets"))?;
    if arr.is_empty() {
        return Err(BoundLookupError::Invalid("missing-targets"));
    }
    if arr.len() != 1 {
        return Err(BoundLookupError::Invalid("multiple-targets-unsupported"));
    }
    let target: BoundOwnedDownloadTarget = serde_json::from_value(arr[0].clone())
        .map_err(|_| BoundLookupError::Invalid("invalid host bound_targets"))?;
    validate_bound_target_fields(&target)?;
    Ok(target)
}

fn validate_bound_target_fields(target: &BoundOwnedDownloadTarget) -> Result<(), BoundLookupError> {
    let valid_ids = match target {
        BoundOwnedDownloadTarget::TaskFact { task_fact_id, .. } => !task_fact_id.trim().is_empty(),
        BoundOwnedDownloadTarget::Ownership {
            operation_id,
            ownership_tag,
            ..
        } => !operation_id.trim().is_empty() && !ownership_tag.trim().is_empty(),
    };
    if !valid_ids || target.expected_revision() <= 0 {
        return Err(BoundLookupError::Invalid("invalid host bound_target"));
    }
    Ok(())
}

pub(super) fn resolve_bound_task_fact(
    store: &store::Store,
    plugin_id: &str,
    target: &BoundOwnedDownloadTarget,
) -> Result<BoostTaskFactRecord, BoundLookupError> {
    match target {
        BoundOwnedDownloadTarget::TaskFact {
            task_fact_id,
            downloader_id,
            expected_revision,
        } => {
            let tf = store
                .get_boost_task_fact(task_fact_id)?
                .ok_or(BoundLookupError::Foreign)?;
            if tf.plugin_id != plugin_id
                || tf.downloader_id != *downloader_id
                || tf.state == BoostTaskState::Cleaned
            {
                return Err(BoundLookupError::Foreign);
            }
            if tf.revision != *expected_revision {
                return Err(BoundLookupError::RevisionConflict);
            }
            Ok(tf)
        }
        BoundOwnedDownloadTarget::Ownership {
            operation_id,
            downloader_id,
            ownership_tag,
            expected_revision,
        } => {
            let own = store
                .get_download_ownership(*downloader_id, ownership_tag)?
                .ok_or(BoundLookupError::Foreign)?;
            if own.plugin_id.as_deref() != Some(plugin_id)
                || own.operation_id != *operation_id
                || own.subscribe_id.is_some()
                || own.ownership_state != DownloadOwnershipState::Owned
            {
                return Err(BoundLookupError::Foreign);
            }
            if own.revision != *expected_revision {
                return Err(BoundLookupError::RevisionConflict);
            }
            // Ownership-only handle must never be hijacked by a later fact via alias.
            Err(BoundLookupError::MissingTaskFact)
        }
    }
}
