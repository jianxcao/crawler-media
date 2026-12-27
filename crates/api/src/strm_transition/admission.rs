//! Per-action cancellation permit and durable receipt flushing for STRM transitions.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use plugin_host::Invocation;
use store::library_write::PendingStrmActionSource;
use store::plugins::{PluginActionOutcome, RecordPluginActionReceipt};

use crate::management::ApiState;

const RECEIPT_FLUSH_BATCH: usize = 64;

/// Binds a `.strm` transition triggered by a process-plugin action to both the
/// plugin invocation cancellation token and the exact Ready spawn's liveness flag.
#[derive(Clone)]
pub(crate) struct ActionPermit {
    pub(crate) invocation: Invocation,
    pub(crate) alive: Arc<AtomicBool>,
    pub(crate) plugin_id: String,
    pub(crate) action_id: String,
    pub(crate) relative_path: String,
}

impl ActionPermit {
    pub(crate) fn check(&self) -> Result<(), store::StoreError> {
        if self.invocation.cancelled() || !self.alive.load(Ordering::Acquire) {
            return Err(store::StoreError::Protected("action cancelled".into()));
        }
        Ok(())
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.check().is_err()
    }

    pub(crate) fn action_source(&self) -> PendingStrmActionSource {
        PendingStrmActionSource {
            plugin_id: self.plugin_id.clone(),
            action_id: self.action_id.clone(),
            relative_path: self.relative_path.clone(),
        }
    }
}

fn parse_receipt_outcome(raw: &str) -> PluginActionOutcome {
    match raw {
        "applied" => PluginActionOutcome::Applied,
        "duplicate" => PluginActionOutcome::Duplicate,
        _ => PluginActionOutcome::Rejected,
    }
}

/// Async wrapper flushing durable `pending_plugin_action_receipts` on the blocking pool.
pub(crate) async fn flush_action_receipts_async(state: &ApiState) {
    let flush_state = state.clone();
    match tokio::task::spawn_blocking(move || flush_pending_action_receipts(&flush_state)).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => {
            tracing::warn!(%error, "STRM 转换后刷盘动作回执未完成，留待后台重试");
        }
        Err(error) => {
            tracing::warn!(%error, "STRM 转换后刷盘动作回执任务中断，留待后台重试");
        }
    }
}

/// Flush durable Library-side `pending_plugin_action_receipts` rows into `app.db`
/// idempotently, then delete each flushed row from `library.db`.
pub(crate) fn flush_pending_action_receipts(state: &ApiState) -> Result<usize, store::StoreError> {
    let items = state
        .store
        .list_pending_plugin_action_receipts(RECEIPT_FLUSH_BATCH)?;
    let mut flushed = 0usize;
    let mut first_err = None;
    for item in items {
        let record = RecordPluginActionReceipt {
            plugin_id: item.plugin_id.clone(),
            action_id: item.action_id.clone(),
            action_kind: item.action_kind,
            library_id: item.library_id,
            root_id: item.root_id,
            relative_path: item.relative_path,
            outcome: parse_receipt_outcome(&item.outcome),
            detail: item.detail,
            created_at: item.created_at_ms,
        };
        if let Err(err) = state.store.record_action_receipt(&record) {
            tracing::warn!(
                plugin_id = %item.plugin_id,
                action_id = %item.action_id,
                %err,
                "动作回执写入 app.db 失败，保留 library.db 待补写记录"
            );
            first_err.get_or_insert(err);
            continue;
        }
        match state
            .store
            .delete_pending_plugin_action_receipt(&item.plugin_id, &item.action_id)
        {
            Ok(_) => flushed += 1,
            Err(err) => {
                tracing::warn!(
                    plugin_id = %item.plugin_id,
                    action_id = %item.action_id,
                    %err,
                    "删除已刷盘动作回执失败，留待下次幂等重试"
                );
                first_err.get_or_insert(err);
            }
        }
    }
    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(flushed)
}
