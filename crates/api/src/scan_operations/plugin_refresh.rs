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

/// Target set for one library inside a `library_refresh` plugin action.
#[derive(Clone, Debug)]
pub struct PluginRefreshLibraryTarget {
    pub library_id: String,
    pub root_id: Option<String>,
    pub targets: Vec<PathBuf>,
}

fn map_write_admission_err(response: axum::response::Response) -> ScanEnqueueError {
    match response.status() {
        axum::http::StatusCode::SERVICE_UNAVAILABLE => ScanEnqueueError::Busy,
        axum::http::StatusCode::CONFLICT => {
            ScanEnqueueError::Conflict("instance is read-only or under maintenance".into())
        }
        status => {
            ScanEnqueueError::StorageUnavailable(format!("scan write admission failed: {status}"))
        }
    }
}

fn map_bounded_lease_err(error: crate::library_lifecycle::BoundedLeaseError) -> ScanEnqueueError {
    match error {
        crate::library_lifecycle::BoundedLeaseError::RegistryBusy
        | crate::library_lifecycle::BoundedLeaseError::StoreBusy => ScanEnqueueError::Busy,
        crate::library_lifecycle::BoundedLeaseError::Reconfiguring => {
            ScanEnqueueError::Reconfiguring
        }
        other => ScanEnqueueError::Conflict(other.to_string()),
    }
}

fn map_checked_refresh_store_err(err: store::StoreError) -> ScanEnqueueError {
    match err {
        store::StoreError::Missing(msg) => ScanEnqueueError::NotFound(msg),
        store::StoreError::Protected(msg) if msg.starts_with("reconfiguring:") => {
            ScanEnqueueError::Reconfiguring
        }
        store::StoreError::Protected(msg) => ScanEnqueueError::Conflict(msg),
        store::StoreError::Invalid(msg) => ScanEnqueueError::Conflict(msg),
        other => scan_store_error(other),
    }
}

fn preflight_plugin_refresh_action(
    state: &ApiState,
    plugin_id: &str,
    action_id: &str,
    request_digest: &str,
    sorted_ids: &[String],
) -> Result<Option<store::PluginRefreshActionOutcome>, ScanEnqueueError> {
    state
        .store
        .with_read_scope(crate::http::store_wait::STORE_READ_WAIT, || {
            if let Some(existing) = state
                .store
                .get_plugin_refresh_action(plugin_id, action_id)
                .map_err(scan_store_error)?
            {
                return Ok(Some(if existing.request_digest == request_digest {
                    store::PluginRefreshActionOutcome::Replayed(existing)
                } else {
                    store::PluginRefreshActionOutcome::Conflict
                }));
            }
            for library_id in sorted_ids {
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
            }
            Ok(None)
        })
        .map_err(scan_store_error)?
}

impl ScanCoordinator {
    /// Atomically accept an entire multi-library `library_refresh` action in one
    /// Library write transaction, keyed by `(plugin_id, action_id)` + `request_digest`.
    pub fn enqueue_plugin_refresh_action(
        &self,
        state: &ApiState,
        plugin_id: &str,
        action_id: &str,
        request_digest: &str,
        items: Vec<PluginRefreshLibraryTarget>,
    ) -> Result<store::PluginRefreshActionOutcome, ScanEnqueueError> {
        let mut sorted_ids: Vec<String> = items.iter().map(|i| i.library_id.clone()).collect();
        sorted_ids.sort();
        sorted_ids.dedup();
        if let Some(outcome) = preflight_plugin_refresh_action(
            state,
            plugin_id,
            action_id,
            request_digest,
            &sorted_ids,
        )? {
            return Ok(outcome);
        }
        for library_id in &sorted_ids {
            let lease = state
                .library_work
                .acquire_bounded(&state.store, library_id)
                .map_err(map_bounded_lease_err)?;
            drop(lease);
        }
        let primary_library_id = items.first().map(|i| i.library_id.clone());
        let entries: Vec<store::PluginRefreshAcceptanceEntry> = items
            .into_iter()
            .map(|item| store::PluginRefreshAcceptanceEntry {
                target_digest: compute_target_digest(&item.targets),
                library_id: item.library_id,
                expected_root_id: item.root_id,
                signature: String::new(),
                targets: item.targets,
            })
            .collect();
        let now_ms = crate::job_loop::unix_now() * 1000;
        let outcome = crate::http::store_wait::with_foreground_store(state, |store| {
            store.library_write_with_error(map_checked_refresh_store_err, |db| {
                db.enqueue_plugin_refresh_action_checked(
                    plugin_id,
                    action_id,
                    request_digest,
                    primary_library_id.as_deref(),
                    &entries,
                    now_ms,
                    |library| {
                        let lib_id = library.id.to_string();
                        if db.library_lifecycle_state(&lib_id)? != "ready" {
                            return Err(store::StoreError::Protected(format!(
                                "reconfiguring:{lib_id}"
                            )));
                        }
                        if !db.library_accepts_work(&lib_id)? {
                            return Err(store::StoreError::Protected(
                                "Library 正在删除或已冻结".into(),
                            ));
                        }
                        Ok(scan_scope_signature(library))
                    },
                )
                .map_err(map_checked_refresh_store_err)
            })
        })
        .map_err(map_write_admission_err)??;
        if let store::PluginRefreshActionOutcome::Accepted(ref ops) = outcome {
            let need_trigger = {
                let dispatch = self.dispatch.lock();
                ops.iter().any(|op| {
                    !dispatch.running.contains(&op.id)
                        && op.status != store::ScanOperationStatus::Running
                })
            };
            if need_trigger {
                self.trigger_next(state);
            }
        }
        Ok(outcome)
    }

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
