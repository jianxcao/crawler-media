use super::*;
use crate::storage_operations::{self, ReconfigurationRequest};
use store::library_operations::LibraryOperationView;

pub(super) struct Applied {
    pub library: store::Library,
    pub operation: Option<Value>,
}

pub(super) fn apply(
    state: &ApiState,
    id: &str,
    body: &Value,
    request: ReconfigurationRequest,
) -> Result<Applied, StorageOperationError> {
    let kind = if request.root_paths.is_some() {
        "roots"
    } else {
        "locale"
    };
    let prepared = if request.root_paths.is_some() || request.display_locale.is_some() {
        Some(storage_operations::prepare_library_reconfiguration(
            state, id, request,
        )?)
    } else {
        None
    };
    let now_ms = state.playback_clock.now_ms();
    let committed = state
        .library_work
        .configure_settings(state, id, |store| {
            let settings = |db: &store::LibraryConnection<'_>| apply_library_settings(db, id, body);
            let ((library, disabling, enabling_auto_fingerprint), status) = match &prepared {
                Some(prepared) => {
                    let (value, status) =
                        store.reconfigure_library_with(prepared, now_ms, settings)?;
                    (value, Some(status))
                }
                None => (store.library_write(settings)?, None),
            };
            let operation = status.map(|status| LibraryOperationView {
                operation_id: status.operation_id,
                library_id: id.into(),
                kind: kind.into(),
                state: status.state,
                cursor: None,
                error: status.error,
                updated_at_ms: now_ms,
            });
            let operation_id = operation.as_ref().map(|op| op.operation_id.clone());
            Ok((
                (library, operation, enabling_auto_fingerprint),
                disabling,
                operation_id,
            ))
        })
        .map_err(StorageOperationError::Admission)?;
    let (library, operation, enabling_auto_fingerprint) =
        committed.map_err(|error| patch_error(state, id, error))?;
    if let Some(operation) = &operation {
        storage_operations::spawn_driver(state, &operation.operation_id, id);
        tracing::info!(library_id = id, operation_id = %operation.operation_id, kind, "Library 重配置已受理");
    }
    if enabling_auto_fingerprint && let Ok(lib_id) = id.parse::<domain::LibraryId>() {
        spawn_library_auto_fingerprint_enqueue(state.clone(), lib_id);
    }
    Ok(Applied {
        library,
        operation: operation.as_ref().map(storage_operations::operation_json),
    })
}

static AUTO_FINGERPRINT_ENQUEUE_ACTIVE: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<domain::LibraryId, bool>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

struct AutoFingerprintEnqueueGuard(domain::LibraryId);

impl Drop for AutoFingerprintEnqueueGuard {
    fn drop(&mut self) {
        AUTO_FINGERPRINT_ENQUEUE_ACTIVE.lock().remove(&self.0);
    }
}

fn spawn_library_auto_fingerprint_enqueue(state: ApiState, library_id: domain::LibraryId) {
    {
        let mut active = AUTO_FINGERPRINT_ENQUEUE_ACTIVE.lock();
        if let Some(rerun_pending) = active.get_mut(&library_id) {
            *rerun_pending = true;
            return;
        }
        active.insert(library_id, false);
    }
    let guard = AutoFingerprintEnqueueGuard(library_id);
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        let _ = run_auto_fingerprint_enqueue_loop(&state, library_id, guard);
        return;
    };
    handle.spawn(async move {
        let lib_str = library_id.to_string();
        let mut guard = guard;
        loop {
            if !state.instance_writable() || state.job_loop_control().is_stopping() {
                return;
            }
            // This is accepted background work, not a new foreground request.
            // A busy filesystem budget delays it; it must not discard it.
            let reservation = match state.fs_work.reserve_until_available().await {
                Ok(reservation) => reservation,
                Err(error) => {
                    tracing::warn!(%library_id, %error, "开启片头片尾后后台补入队准入关闭");
                    return;
                }
            };
            let worker = state.clone();
            match reservation
                .run_to_completion(move || {
                    run_auto_fingerprint_enqueue_loop(&worker, library_id, guard)
                })
                .await
            {
                Ok(None) => return,
                Ok(Some(pending)) => guard = pending,
                Err(error) => {
                    tracing::warn!(%library_id, %error, "开启片头片尾后后台补入队任务调度失败");
                    return;
                }
            }
            // The same PATCH can also own a root or locale reconfiguration.
            // Wait without holding a filesystem slot the driver needs.
            state.library_work.wait_reconfiguration(&lib_str).await;
        }
    });
}

fn run_auto_fingerprint_enqueue_loop(
    state: &ApiState,
    library_id: domain::LibraryId,
    guard: AutoFingerprintEnqueueGuard,
) -> Option<AutoFingerprintEnqueueGuard> {
    loop {
        if matches!(
            enqueue_library_auto_fingerprints_blocking(state, library_id),
            AutoFingerprintPass::Reconfiguring
        ) {
            return Some(guard);
        }
        let mut active = AUTO_FINGERPRINT_ENQUEUE_ACTIVE.lock();
        if let Some(rerun_pending) = active.get_mut(&library_id)
            && *rerun_pending
        {
            *rerun_pending = false;
            continue;
        }
        active.remove(&library_id);
        std::mem::forget(guard);
        return None;
    }
}

enum AutoFingerprintPass {
    Finished,
    Reconfiguring,
}

fn enqueue_library_auto_fingerprints_blocking(
    state: &ApiState,
    library_id: domain::LibraryId,
) -> AutoFingerprintPass {
    let lib_str = library_id.to_string();
    let lease = match state.library_work.acquire_optional(
        &state.store,
        &lib_str,
        crate::library_lifecycle::LibraryWorkKind::AutomaticDetection,
    ) {
        Ok(lease) => lease,
        Err(crate::library_lifecycle::BoundedLeaseError::Reconfiguring) => {
            return AutoFingerprintPass::Reconfiguring;
        }
        Err(error) => {
            tracing::debug!(%library_id, ?error, "媒体库当前不接受自动片头片尾补入队，跳过");
            return AutoFingerprintPass::Finished;
        }
    };
    let mut cursor = None;
    let mut queued = 0usize;
    let interrupted = || {
        lease.control().is_cancelled()
            || state.library_work.is_cancelled(&lib_str)
            || !state.instance_writable()
            || state.job_loop_control().is_stopping()
    };
    'pages: loop {
        if interrupted() {
            break;
        }
        let still_enabled = state
            .store
            .get_library(&lib_str)
            .ok()
            .flatten()
            .is_some_and(|lib| lib.detect_intros && lib.enable_fingerprint);
        if !still_enabled {
            break;
        }
        let page = match state.store.list_file_coverage_page(library_id, cursor, 100) {
            Ok(page) => page,
            Err(error) => {
                tracing::warn!(%library_id, %error, "开启片头片尾后分页读取媒体库文件失败");
                break;
            }
        };
        if page.is_empty() {
            break;
        }
        cursor = page.last().map(|row| row.file.file_id);
        let has_more = page.len() == 100;
        for row in page {
            if interrupted() {
                break 'pages;
            }
            if row.file.publication != domain::FilePublication::Published
                || row.file.presence != domain::FilePresence::Present
                || row.units.len() != 1
            {
                continue;
            }
            if state.probe.enqueue_auto_fingerprint_for_file(&row) {
                queued += 1;
            }
        }
        if !has_more {
            break;
        }
    }
    if queued > 0 {
        tracing::info!(%library_id, queued, "媒体库已开启片头片尾探测，已将未检测剧集加入独立片头片尾队列");
    }
    if interrupted() {
        return interrupted_pass(state, &lib_str);
    }
    AutoFingerprintPass::Finished
}

fn interrupted_pass(state: &ApiState, library_id: &str) -> AutoFingerprintPass {
    if !state.instance_writable() || state.job_loop_control().is_stopping() {
        return AutoFingerprintPass::Finished;
    }
    // A cancelled lease may outlive the operation that interrupted it. Retry
    // the same accepted pass if the Library and both switches are still live,
    // even when the reconfiguration already cleared its registry block.
    let still_enabled = state.store.library_read_snapshot(|store| {
        Ok::<_, StoreError>(
            store.library_accepts_work(library_id)?
                && store
                    .get_library(library_id)?
                    .is_some_and(|library| library.detect_intros && library.enable_fingerprint),
        )
    });
    match still_enabled {
        Ok(Ok(true)) => AutoFingerprintPass::Reconfiguring,
        Ok(Ok(false)) => AutoFingerprintPass::Finished,
        Ok(Err(error)) | Err(error) => {
            tracing::warn!(%library_id, %error, "重配置后无法确认自动片头片尾开关");
            // Reacquisition will recheck both lifecycle and switch state.
            AutoFingerprintPass::Reconfiguring
        }
    }
}

fn patch_error(state: &ApiState, id: &str, error: StoreError) -> StorageOperationError {
    if !matches!(error, StoreError::Protected(_)) {
        return storage_operations::map_store_error(error);
    }
    match super::super::store_wait::with_store_read(state, &[store::Db::Library], |store| {
        store.library_accepts_work(id)
    }) {
        Ok(Ok(false)) => StorageOperationError::Store(error),
        Ok(Ok(true)) => storage_operations::reconfiguration_error(
            state,
            id,
            StorageOperationError::Store(error),
        ),
        Ok(Err(error)) => storage_operations::map_store_error(error),
        Err(response) => StorageOperationError::Admission(response),
    }
}
