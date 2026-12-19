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

const RETRY_INITIAL_BACKOFF: std::time::Duration = std::time::Duration::from_millis(100);
const RETRY_MAX_BACKOFF: std::time::Duration = std::time::Duration::from_secs(2);

enum LoopExit {
    Done,
    WaitReconfiguration(AutoFingerprintEnqueueGuard),
    Retry {
        guard: AutoFingerprintEnqueueGuard,
        after: Option<domain::LedgerId>,
    },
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
        let lib_str = library_id.to_string();
        let mut cursor = None;
        let mut backoff = RETRY_INITIAL_BACKOFF;
        let mut guard = guard;
        loop {
            match run_auto_fingerprint_enqueue_loop(&state, library_id, cursor, guard) {
                LoopExit::Done | LoopExit::WaitReconfiguration(_) => return,
                LoopExit::Retry {
                    guard: pending,
                    after,
                } => {
                    guard = pending;
                    if !state.instance_writable()
                        || state.job_loop_control().is_stopping()
                        || state.library_work.is_permanently_cancelled(&lib_str)
                    {
                        return;
                    }
                    if after != cursor {
                        backoff = RETRY_INITIAL_BACKOFF;
                    }
                    cursor = after;
                    std::thread::sleep(backoff);
                    backoff = (backoff * 2).min(RETRY_MAX_BACKOFF);
                }
            }
        }
    };
    handle.spawn(async move {
        let lib_str = library_id.to_string();
        let mut guard = guard;
        let mut cursor: Option<domain::LedgerId> = None;
        let mut backoff = RETRY_INITIAL_BACKOFF;
        loop {
            if !state.instance_writable()
                || state.job_loop_control().is_stopping()
                || state.library_work.is_permanently_cancelled(&lib_str)
            {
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
            let outcome = match reservation
                .run_to_completion(move || {
                    run_auto_fingerprint_enqueue_loop(&worker, library_id, cursor, guard)
                })
                .await
            {
                Ok(outcome) => outcome,
                Err(error) => {
                    tracing::warn!(%library_id, %error, "开启片头片尾后后台补入队任务调度失败");
                    return;
                }
            };
            match outcome {
                LoopExit::Done => return,
                LoopExit::WaitReconfiguration(pending) => {
                    guard = pending;
                    cursor = None;
                    backoff = RETRY_INITIAL_BACKOFF;
                    // The same PATCH can also own a root or locale reconfiguration.
                    // Wait without holding a Library lease, reader, or fs_work slot.
                    state.library_work.wait_reconfiguration(&lib_str).await;
                }
                LoopExit::Retry {
                    guard: pending,
                    after,
                } => {
                    guard = pending;
                    if after != cursor {
                        backoff = RETRY_INITIAL_BACKOFF;
                    }
                    cursor = after;
                    let delay = backoff;
                    backoff = (backoff * 2).min(RETRY_MAX_BACKOFF);
                    tracing::warn!(
                        %library_id,
                        cursor = ?cursor,
                        ?delay,
                        "开启片头片尾补入队遇暂时性繁忙，释放工作槽后退避重试"
                    );
                    tokio::time::sleep(delay).await;
                }
            }
        }
    });
}

fn run_auto_fingerprint_enqueue_loop(
    state: &ApiState,
    library_id: domain::LibraryId,
    mut cursor: Option<domain::LedgerId>,
    guard: AutoFingerprintEnqueueGuard,
) -> LoopExit {
    loop {
        {
            let mut active = AUTO_FINGERPRINT_ENQUEUE_ACTIVE.lock();
            if let Some(rerun_pending) = active.get_mut(&library_id)
                && *rerun_pending
            {
                *rerun_pending = false;
                cursor = None;
            }
        }
        match enqueue_library_auto_fingerprints_blocking(state, library_id, cursor) {
            AutoFingerprintPass::Reconfiguring => {
                return LoopExit::WaitReconfiguration(guard);
            }
            AutoFingerprintPass::Retry { after } => {
                // Keep `rerun_pending` untouched across transient retry sleeps so a
                // concurrent PATCH restarts from the beginning on the next attempt.
                return LoopExit::Retry { guard, after };
            }
            AutoFingerprintPass::Finished => {
                let mut active = AUTO_FINGERPRINT_ENQUEUE_ACTIVE.lock();
                if let Some(rerun_pending) = active.get_mut(&library_id)
                    && *rerun_pending
                {
                    *rerun_pending = false;
                    cursor = None;
                    continue;
                }
                active.remove(&library_id);
                std::mem::forget(guard);
                return LoopExit::Done;
            }
        }
    }
}

enum AutoFingerprintPass {
    Finished,
    Reconfiguring,
    Retry { after: Option<domain::LedgerId> },
}

fn enqueue_library_auto_fingerprints_blocking(
    state: &ApiState,
    library_id: domain::LibraryId,
    mut cursor: Option<domain::LedgerId>,
) -> AutoFingerprintPass {
    use crate::library_lifecycle::{BoundedLeaseError, LibraryWorkKind, is_transient_store_error};
    use crate::probe_manager::AutoFingerprintAdmission;

    if !state.instance_writable() || state.job_loop_control().is_stopping() {
        return AutoFingerprintPass::Finished;
    }
    let lib_str = library_id.to_string();
    let lease = match state.library_work.acquire_optional(
        &state.store,
        &lib_str,
        LibraryWorkKind::AutomaticDetection,
    ) {
        Ok(lease) => lease,
        Err(BoundedLeaseError::Reconfiguring) => {
            return AutoFingerprintPass::Reconfiguring;
        }
        Err(error @ (BoundedLeaseError::RegistryBusy | BoundedLeaseError::StoreBusy)) => {
            tracing::warn!(%library_id, ?cursor, reason = %error, "自动片头片尾补入队获取工作资格繁忙，保留游标重试");
            return AutoFingerprintPass::Retry { after: cursor };
        }
        Err(
            BoundedLeaseError::Unavailable
            | BoundedLeaseError::OptionalDisabled
            | BoundedLeaseError::StoreClosed,
        ) => {
            tracing::debug!(%library_id, "媒体库当前不接受自动片头片尾补入队，结束");
            return AutoFingerprintPass::Finished;
        }
        Err(BoundedLeaseError::Store(error)) => {
            tracing::warn!(%library_id, ?cursor, %error, "自动片头片尾补入队获取工作资格失败，结束");
            return AutoFingerprintPass::Finished;
        }
    };
    let mut queued = 0usize;
    let interrupted = || {
        lease.control().is_cancelled()
            || state.library_work.is_cancelled(&lib_str)
            || !state.instance_writable()
            || state.job_loop_control().is_stopping()
    };
    let mut retry_after: Option<Option<domain::LedgerId>> = None;
    'pages: loop {
        if interrupted() {
            break;
        }
        let still_enabled = state.store.library_read_snapshot(|store| {
            Ok::<_, StoreError>(
                store.library_accepts_work(&lib_str)?
                    && store
                        .get_library(&lib_str)?
                        .is_some_and(|lib| lib.detect_intros && lib.enable_fingerprint),
            )
        });
        match still_enabled {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => break,
            Ok(Err(error)) | Err(error) => {
                if is_transient_store_error(&error) {
                    tracing::warn!(%library_id, ?cursor, reason = %error, "读取自动片头片尾开关繁忙，保留游标重试");
                    retry_after = Some(cursor);
                    break;
                }
                tracing::warn!(%library_id, ?cursor, %error, "读取自动片头片尾开关失败，停止补入队");
                break;
            }
        }
        let page = match state.store.list_file_coverage_page(library_id, cursor, 100) {
            Ok(page) => page,
            Err(error) => {
                if is_transient_store_error(&error) {
                    tracing::warn!(%library_id, ?cursor, reason = %error, "开启片头片尾后分页读取媒体库文件繁忙，保留游标重试");
                    retry_after = Some(cursor);
                    break;
                }
                tracing::warn!(%library_id, ?cursor, %error, "开启片头片尾后分页读取媒体库文件失败，停止补入队");
                break;
            }
        };
        if page.is_empty() {
            break;
        }
        let page_last = page.last().map(|row| row.file.file_id);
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
            match state.probe.enqueue_auto_fingerprint_for_file(&row) {
                Ok(AutoFingerprintAdmission::Queued) => queued += 1,
                Ok(AutoFingerprintAdmission::Covered | AutoFingerprintAdmission::Ineligible) => {}
                Ok(AutoFingerprintAdmission::Deferred) => {
                    if let Err(error) = state
                        .store
                        .defer_auto_fingerprint(&row, state.playback_clock.now_ms())
                    {
                        if is_transient_store_error(&error) {
                            tracing::warn!(%library_id, ?cursor, file_id = %row.file.file_id, reason = %error, "登记自动片头片尾待办繁忙，保留页游标重试");
                            retry_after = Some(cursor);
                            break 'pages;
                        }
                        tracing::warn!(%library_id, ?cursor, file_id = %row.file.file_id, %error, "登记自动片头片尾待办失败，停止补入队");
                        break 'pages;
                    }
                }
                Err(error) => {
                    if is_transient_store_error(&error) {
                        tracing::warn!(%library_id, ?cursor, file_id = %row.file.file_id, reason = %error, "评估自动片头片尾入队繁忙，保留页游标重试");
                        retry_after = Some(cursor);
                        break 'pages;
                    }
                    tracing::warn!(%library_id, ?cursor, file_id = %row.file.file_id, %error, "评估自动片头片尾入队失败，停止补入队");
                    break 'pages;
                }
            }
        }
        cursor = page_last;
        if !has_more {
            break;
        }
    }
    if queued > 0 {
        tracing::info!(%library_id, queued, "媒体库已开启片头片尾探测，已将未检测剧集加入独立片头片尾队列");
    }
    if let Some(after) = retry_after {
        return AutoFingerprintPass::Retry { after };
    }
    if interrupted() {
        return interrupted_pass(state, &lib_str);
    }
    AutoFingerprintPass::Finished
}

fn interrupted_pass(state: &ApiState, library_id: &str) -> AutoFingerprintPass {
    if !state.instance_writable()
        || state.job_loop_control().is_stopping()
        || state.library_work.is_permanently_cancelled(library_id)
    {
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
            if crate::library_lifecycle::is_transient_store_error(&error) {
                tracing::warn!(%library_id, reason = %error, "中断后确认自动片头片尾开关繁忙，退避重试");
                AutoFingerprintPass::Retry { after: None }
            } else {
                tracing::warn!(%library_id, %error, "中断后无法确认自动片头片尾开关，停止补入队");
                AutoFingerprintPass::Finished
            }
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
