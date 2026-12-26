//! Idempotent plugin-initiated `library_refresh` enqueueing.

use std::path::PathBuf;

use sha2::{Digest, Sha256};

use super::{ScanCoordinator, ScanEnqueueError, scan_scope_signature, scan_store_error};
use crate::management::ApiState;

fn compute_target_digest(targets: &[PathBuf]) -> String {
    let mut normalized: Vec<String> = targets
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    normalized.sort();
    normalized.dedup();
    let mut hasher = Sha256::new();
    for item in &normalized {
        hasher.update((item.len() as u64).to_be_bytes());
        hasher.update(item.as_bytes());
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl ScanCoordinator {
    /// Idempotently enqueue a plugin `library_refresh` action for one library.
    ///
    /// Replays with the same `(plugin_id, action_id, library_id)` and target digest
    /// return `Replayed` without creating a scan or bumping `dirty_rev`.
    pub fn enqueue_plugin_refresh_once(
        &self,
        state: &ApiState,
        plugin_id: &str,
        action_id: &str,
        library_id: &str,
        targets: Vec<PathBuf>,
    ) -> Result<store::PluginScanAcceptanceResult, ScanEnqueueError> {
        state
            .store
            .with_read_scope(crate::http::store_wait::STORE_READ_WAIT, || {
                if state
                    .store
                    .get_library(library_id)
                    .map_err(scan_store_error)?
                    .is_none()
                {
                    return Err(ScanEnqueueError::NotFound("Library 不存在".into()));
                }
                if !state
                    .store
                    .library_accepts_work(library_id)
                    .map_err(scan_store_error)?
                {
                    return Err(ScanEnqueueError::Conflict(
                        "Library 正在删除或已冻结".into(),
                    ));
                }
                Ok(())
            })
            .map_err(scan_store_error)??;

        let lease = state
            .library_work
            .acquire_bounded(&state.store, library_id)
            .map_err(|error| match error {
                crate::library_lifecycle::BoundedLeaseError::RegistryBusy
                | crate::library_lifecycle::BoundedLeaseError::StoreBusy => ScanEnqueueError::Busy,
                crate::library_lifecycle::BoundedLeaseError::Reconfiguring => {
                    ScanEnqueueError::Reconfiguring
                }
                other => ScanEnqueueError::Conflict(other.to_string()),
            })?;
        drop(lease);

        let target_digest = compute_target_digest(&targets);
        let now_ms = crate::job_loop::unix_now() * 1000;
        let outcome = crate::http::store_wait::with_foreground_store(state, |store| {
            store.library_write_with_error(scan_store_error, |db| {
                let library = db
                    .get_library(library_id)
                    .map_err(scan_store_error)?
                    .ok_or_else(|| ScanEnqueueError::NotFound("Library 不存在".into()))?;
                if db
                    .library_lifecycle_state(library_id)
                    .map_err(scan_store_error)?
                    != "ready"
                {
                    return Err(ScanEnqueueError::Reconfiguring);
                }
                if !db
                    .library_accepts_work(library_id)
                    .map_err(scan_store_error)?
                {
                    return Err(ScanEnqueueError::Conflict(
                        "Library 正在删除或已冻结".into(),
                    ));
                }
                db.enqueue_plugin_refresh_once(
                    plugin_id,
                    action_id,
                    library_id,
                    &target_digest,
                    &scan_scope_signature(&library),
                    &targets,
                    now_ms,
                )
                .map_err(scan_store_error)
            })
        })
        .map_err(|response| match response.status() {
            axum::http::StatusCode::SERVICE_UNAVAILABLE => ScanEnqueueError::Busy,
            axum::http::StatusCode::CONFLICT => {
                ScanEnqueueError::Conflict("instance is read-only or under maintenance".into())
            }
            status => ScanEnqueueError::Internal(format!("scan write admission failed: {status}")),
        })??;

        if let store::PluginScanAcceptanceResult::Accepted(ref op) = outcome {
            let already_running = {
                let dispatch = self.dispatch.lock();
                dispatch.running.contains(&op.id)
                    || op.status == store::ScanOperationStatus::Running
            };
            if !already_running {
                self.trigger_next(state);
            }
        }
        Ok(outcome)
    }
}
