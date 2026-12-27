//! Durable action receipt persistence and ACK replay helpers for process plugins.

use store::plugins::{PluginActionOutcome, RecordPluginActionReceipt};

use super::super::supervisor::ReadyInstance;
use super::ActionDecision;
use super::ack::ack_saved;
use crate::http::store_wait::{store_read, store_write};
use crate::management::ApiState;

/// Attempt to replay an already-persisted receipt from `app.db`.
///
/// Returns `Ok(true)` when a receipt existed (even if the ACK transport failed and
/// must be retried later), `Ok(false)` when no receipt exists yet, and `Err(())`
/// when reading `app.db` failed transiently.
pub(super) async fn replay_existing_receipt(
    state: &ApiState,
    plugin_id: &str,
    source: &ReadyInstance,
    action_id: &str,
) -> Result<bool, ()> {
    let pid = plugin_id.to_string();
    let aid = action_id.to_string();
    let existing = match store_read(state, &[store::Db::App], move |store| {
        store.get_action_receipt(&pid, &aid)
    })
    .await
    {
        Ok(Ok(existing)) => existing,
        Ok(Err(err)) => {
            tracing::warn!(plugin_id, action_id, error = %err, "action receipt read failed; will retry");
            return Err(());
        }
        Err(_) => {
            tracing::debug!(plugin_id, action_id, "action receipt read busy; will retry");
            return Err(());
        }
    };
    let Some(receipt) = existing else {
        return Ok(false);
    };
    if let Err(error) = ack_saved(
        state.plugins().process_supervisor(),
        plugin_id,
        source,
        receipt,
    )
    .await
    {
        tracing::warn!(plugin_id, action_id, %error, "action ack replay pending");
    }
    Ok(true)
}

pub(super) async fn save_and_ack(
    state: &ApiState,
    plugin_id: &str,
    source: &ReadyInstance,
    action_id: &str,
    decision: ActionDecision,
) {
    let created_at = store::unix_now_ms().unwrap_or(0);
    let rec_input = RecordPluginActionReceipt {
        plugin_id: plugin_id.to_string(),
        action_id: action_id.to_string(),
        action_kind: decision.action_kind.to_string(),
        library_id: decision.library_id,
        root_id: decision.root_id,
        relative_path: decision.relative_path,
        outcome: decision.outcome,
        detail: decision.detail,
        created_at,
    };
    let saved = match store_write(state, move |store| store.record_action_receipt(&rec_input)).await
    {
        Ok(Ok(saved)) => saved,
        Ok(Err(error)) => {
            tracing::warn!(plugin_id, action_id, %error, "action receipt write failed");
            return;
        }
        Err(response) => {
            tracing::warn!(plugin_id, action_id, status = %response.status(), "action receipt busy");
            return;
        }
    };
    if let Err(error) = ack_saved(
        state.plugins().process_supervisor(),
        plugin_id,
        source,
        saved,
    )
    .await
    {
        tracing::warn!(plugin_id, action_id, %error, "action ack pending");
    }
}

pub(super) fn target_removed_decision(
    action_kind: &'static str,
    library_id: Option<String>,
    root_id: Option<String>,
    relative_path: Option<String>,
) -> ActionDecision {
    ActionDecision {
        outcome: PluginActionOutcome::Rejected,
        detail: Some("target library is not accepting work".into()),
        action_kind,
        library_id,
        root_id,
        relative_path,
    }
}
