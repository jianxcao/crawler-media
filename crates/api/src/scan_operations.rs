//! ScanCoordinator orchestrating single-flight durable scan operations.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

mod plugin_refresh;
pub use plugin_refresh::PluginRefreshLibraryTarget;

use parking_lot::Mutex;
use store::{ScanOperation, ScanOperationStatus};

use crate::management::ApiState;

#[derive(Debug)]
pub enum ScanEnqueueError {
    Busy,
    Reconfiguring,
    StorageUnavailable(String),
    NotFound(String),
    Conflict(String),
    Internal(String),
}

pub struct ScanCoordinator {
    dispatch: Mutex<ScanDispatch>,
    active_controls: Mutex<HashMap<String, library::WorkControl>>,
}

#[derive(Default)]
struct ScanDispatch {
    running: HashSet<String>,
    claiming: bool,
    wake: bool,
}

/// 扫描 scope 的持久化指纹：Library 种类 + 根数量 + 排序后的根路径。
///
/// 入队时写入 `scan_operations.scope_signature`，执行/恢复前用它做准入比对：
/// 配置变过的旧 operation 必须取消，而不是拿旧 scope 继续扫（B3 design:99）。
///
/// 编码必须无歧义：根路径长度前缀 + 分隔符，逗号只是路径里的普通字符，
/// `["/x/a,/x/b","/x/c"]` 与 `["/x/a","/x/b,/x/c"]` 不能碰撞（P2-4）。
pub fn scan_scope_signature(lib: &store::Library) -> String {
    let mut roots: Vec<_> = lib
        .root_paths
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    roots.sort();
    let mut signature = format!("v2:{}:{}", lib.kind.as_str(), roots.len());
    for root in roots {
        signature.push(':');
        signature.push_str(&root.len().to_string());
        signature.push(':');
        signature.push_str(&root);
    }
    signature
}

impl Default for ScanCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl ScanCoordinator {
    pub fn new() -> Self {
        Self {
            dispatch: Mutex::new(ScanDispatch::default()),
            active_controls: Mutex::new(HashMap::new()),
        }
    }

    pub fn register_control(&self, op_id: &str, control: library::WorkControl) {
        self.active_controls
            .lock()
            .insert(op_id.to_string(), control);
    }

    pub fn unregister_control(&self, op_id: &str) {
        self.active_controls.lock().remove(op_id);
    }

    pub fn cancel_operation(&self, op_id: &str) {
        if let Some(control) = self.active_controls.lock().get(op_id) {
            control.cancel();
        }
    }

    pub fn trigger_next(&self, state: &ApiState) {
        {
            let mut dispatch = self.dispatch.lock();
            dispatch.wake = true;
            if dispatch.claiming {
                return;
            }
            dispatch.claiming = true;
        }
        let state = state.clone();
        let worker = state.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("scan-dispatch".into())
            .spawn(move || worker.scan_coordinator.dispatch_queued(&worker))
        {
            state.scan_coordinator.dispatch.lock().claiming = false;
            tracing::error!(%error, "无法启动扫描协调线程");
        }
    }

    fn dispatch_queued(&self, state: &ApiState) {
        loop {
            let excluding = {
                let mut dispatch = self.dispatch.lock();
                if !dispatch.wake || dispatch.running.len() >= 2 {
                    dispatch.claiming = false;
                    return;
                }
                dispatch.wake = false;
                dispatch.running.iter().cloned().collect::<Vec<_>>()
            };
            let op_opt = match state.store.as_ref().claim_next_queued_scan(&excluding) {
                Ok(op) => op,
                Err(e) => {
                    tracing::error!(%e, "Failed to claim next queued scan operation");
                    None
                }
            };
            let Some(op) = op_opt else { continue };
            {
                let mut dispatch = self.dispatch.lock();
                dispatch.running.insert(op.id.clone());
                dispatch.wake = true;
            }
            let mut state_clone = state.clone();
            state_clone.refresh_scan_catalog();
            let guard = RunningGuard {
                state: state_clone.clone(),
                op_id: op.id.clone(),
            };
            let failed_op = op.clone();
            if let Err(error) = std::thread::Builder::new()
                .name("scan-worker".into())
                .spawn(move || {
                    let _guard = guard;
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run_operation(&state_clone, &op)
                    }))
                    .is_err()
                    {
                        tracing::error!(op_id = %op.id, "扫描 worker panic");
                        finish_scan_failure(&state_clone, &op, "scan worker panicked");
                    }
                })
            {
                tracing::error!(%error, op_id = %failed_op.id, "无法启动扫描 worker");
                finish_scan_failure(state, &failed_op, &error.to_string());
            }
        }
    }

    /// Enqueue a scan operation. If an active operation already exists for this library, returns it.
    pub fn enqueue(
        &self,
        state: &ApiState,
        library_id: &str,
        targets: Vec<PathBuf>,
    ) -> Result<ScanOperation, ScanEnqueueError> {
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

        let now_ms = crate::job_loop::unix_now() * 1000;
        let op = crate::http::store_wait::with_foreground_store(state, |store| {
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
                db.enqueue_scan(
                    library_id,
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

        // If operation is already running or being executed by a worker, return it
        {
            let dispatch = self.dispatch.lock();
            if dispatch.running.contains(&op.id) || op.status == ScanOperationStatus::Running {
                return Ok(op);
            }
        }

        self.trigger_next(state);

        Ok(op)
    }
}

fn scan_store_error(error: store::StoreError) -> ScanEnqueueError {
    match error {
        store::StoreError::ReadBusy
        | store::StoreError::ReadClosed
        | store::StoreError::ReadDeadline
        | store::StoreError::ReadCancelled
        | store::StoreError::WriteBusy => ScanEnqueueError::Busy,
        store::StoreError::Missing(message) => ScanEnqueueError::NotFound(message),
        store::StoreError::Protected(message) | store::StoreError::Invalid(message) => {
            ScanEnqueueError::Conflict(message)
        }
        other => ScanEnqueueError::StorageUnavailable(other.to_string()),
    }
}

/// 释放 running 槽位的 RAII guard：worker 正常结束或 panic 都会移除 op id。
/// worker 结束（正常或 panic）都释放 running 槽位，并唤醒下一个排队 operation。
struct RunningGuard {
    state: ApiState,
    op_id: String,
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.state.scan_coordinator.unregister_control(&self.op_id);
        self.state
            .scan_coordinator
            .dispatch
            .lock()
            .running
            .remove(&self.op_id);
        if std::thread::panicking() {
            tracing::error!(
                op_id = %self.op_id,
                "扫描 worker 异常退出；本次 operation 未写终态，槽位已释放并继续排队"
            );
        }
        self.state.scan_coordinator.trigger_next(&self.state);
    }
}

/// 写终态（CAS）：只有本轮消费的 `dirty_rev` 仍是当前版本才落终态；否则补扫重排（P3-1）。
///
/// 判定与写入在 store 的同一个 IMMEDIATE 事务里完成，另一连接在判定后、写入前并入的
/// 事件不会被覆盖。返回 `true` 表示 operation 已终态（或已被取消），本轮结束。
fn finalize_scan(
    store: &crate::Store,
    op_id: &str,
    expected_dirty_rev: i64,
    status: ScanOperationStatus,
    report: &serde_json::Value,
) -> bool {
    match store.finalize_or_requeue_scan(op_id, expected_dirty_rev, status, report) {
        Ok(Some(consumed_rev)) => {
            tracing::info!(
                %op_id,
                consumed_rev,
                "扫描期间并入新的请求，累计报告已保留并回到队列补扫一轮"
            );
            false
        }
        Ok(None) => true,
        Err(error) => {
            tracing::error!(%error, %op_id, status = status.as_str(), "写入扫描终态失败");
            false
        }
    }
}

/// 执行准入读到的持久化状态：累计报告与 scope 取消原因。
struct ScanAdmission {
    base_report: serde_json::Value,
    stale_reason: Option<String>,
}

fn stale_scope_reason(persisted: &str, current: &str) -> String {
    format!("library scope changed: persisted={persisted} current={current}")
}

/// 执行准入：持久化的 scope signature 与当前 scope 不一致时返回取消原因。
///
/// 读失败（库不存在/查询出错）不在这里取消：让后续的 `acquire_library_work` 与
/// `ScanScope::validate` 按既有语义处理，避免把瞬时读错误当成配置变化。
fn scan_admission(store: &crate::Store, op_id: &str, library_id: &str) -> Option<ScanAdmission> {
    let op = match store.scan_operation(op_id) {
        Ok(Some(op)) => op,
        Ok(None) => return None,
        Err(error) => {
            tracing::error!(%error, %op_id, "读取扫描 operation 失败，跳过 scope 准入复核");
            return None;
        }
    };
    if op.status != ScanOperationStatus::Running {
        return None;
    }
    let base_report = op.report.clone();
    let lib = match store.get_library(library_id) {
        Ok(Some(lib)) => lib,
        Ok(None) => return None,
        Err(error) => {
            tracing::error!(%error, %library_id, %op_id, "读取 Library 失败，跳过 scope 准入复核");
            return None;
        }
    };
    let current = scan_scope_signature(&lib);
    Some(ScanAdmission {
        base_report,
        stale_reason: (op.scope_signature != current)
            .then(|| stale_scope_reason(&op.scope_signature, &current)),
    })
}

/// 取消过期 operation：写 cancelled 并清理断点，零登记。
fn cancel_stale_operation(store: &crate::Store, op_id: &str, reason: &str) {
    if let Err(error) = store.update_scan_operation_status(
        op_id,
        ScanOperationStatus::Cancelled,
        &serde_json::json!({ "error": "library.scope_changed", "reason": reason }),
    ) {
        tracing::error!(%error, %op_id, "取消过期扫描 operation 失败");
    }
    if let Err(error) = store.clear_scan_seen(op_id) {
        tracing::error!(%error, %op_id, "清理过期扫描断点失败");
    }
}

fn run_operation(state: &ApiState, op: &ScanOperation) {
    let Some(admission) = scan_admission(state.store.as_ref(), &op.id, &op.library_id) else {
        return;
    };
    if let Some(reason) = admission.stale_reason {
        tracing::warn!(op_id = %op.id, library_id = %op.library_id, %reason, "扫描 scope 已变化，取消过期 operation");
        cancel_stale_operation(state.store.as_ref(), &op.id, &reason);
        return;
    }
    let lease = match state.acquire_library_work(&op.library_id) {
        Ok(lease) => lease,
        Err(error) => {
            finish_scan_failure(state, op, &error);
            return;
        }
    };
    state
        .scan_coordinator
        .register_control(&op.id, lease.control().clone());
    match state
        .store
        .as_ref()
        .set_scan_operation_status(&op.id, ScanOperationStatus::Running)
    {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            tracing::error!(%error, op_id = %op.id, "标记扫描为 running 失败");
            return;
        }
    }
    let result = crate::http::library_scan::scan_library_leased_resumable(
        state,
        &op.library_id,
        &lease,
        &op.targets,
        op.is_full_scope(),
        Some(&op.id),
    );
    if result.is_ok() {
        refresh_scan_statistics(state, op, &lease);
    }
    let outcome = scan_outcome(&admission.base_report, result);
    record_scan_outcome(&state.store.as_ref(), &op.id, op.dirty_rev, outcome);
}

/// Maintenance follows the whole round's cleanup, before its completion receipt.
/// Refused maintenance does not undo registrations already committed by the scan.
fn refresh_scan_statistics(
    state: &ApiState,
    op: &ScanOperation,
    lease: &crate::library_lifecycle::LibraryWorkLease,
) {
    let result = crate::http::store_wait::with_foreground_store(state, |store| {
        if lease.control().is_cancelled() || !store.library_accepts_work(&op.library_id)? {
            return Ok(());
        }
        store.optimize_library_statistics()
    });
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(
            %error, op_id = %op.id, library_id = %op.library_id,
            "扫描结束后刷新 Library 查询统计失败，保留已完成的扫描结果"
        ),
        Err(response) => tracing::warn!(
            status = %response.status(), op_id = %op.id, library_id = %op.library_id,
            "扫描结束后的 Library 查询统计维护暂不可用，保留已完成的扫描结果"
        ),
    }
}

fn finish_scan_failure(state: &ApiState, op: &ScanOperation, reason: &str) {
    let store = state.store.as_ref();
    let base = match store.scan_operation(&op.id) {
        Ok(Some(current)) => current.report,
        Ok(None) => return,
        Err(error) => {
            tracing::error!(%error, op_id = %op.id, "读取扫描失败报告失败");
            return;
        }
    };
    let report = with_error(
        merge_scan_reports(&base, &serde_json::json!({})),
        reason,
        None,
    );
    finalize_scan(
        &store,
        &op.id,
        op.dirty_rev,
        ScanOperationStatus::Failed,
        &report,
    );
}

/// Apply one walk's verdict. Runs on the walk's own thread, never on a second
/// blocking-pool thread that the walk would have to wait for.
fn record_scan_outcome(
    store: &crate::Store,
    op_id: &str,
    expected_dirty_rev: i64,
    outcome: ScanOutcome,
) -> bool {
    match outcome {
        ScanOutcome::Finished { status, report } => {
            finalize_scan(store, op_id, expected_dirty_rev, status, &report)
        }
        ScanOutcome::Cancelled { reason } => {
            cancel_stale_operation(store, op_id, &reason);
            false
        }
    }
}

/// What a finished scan round asks the store to record.
enum ScanOutcome {
    /// A terminal state for the operation, unless a newer round was merged meanwhile.
    Finished {
        status: ScanOperationStatus,
        report: serde_json::Value,
    },
    /// The scope moved under the round: cancel instead of publishing registrations.
    Cancelled { reason: String },
}

/// Turn one round's result into the single store verdict it implies.
///
/// Kept separate from the store write so the report arithmetic stays testable without
/// a database and the write itself needs only one lock acquisition.
type ScanRound = Result<
    (library::ScanReport, serde_json::Value),
    crate::http::library_scan::runner::ScanRunError,
>;

fn scan_outcome(base_report: &serde_json::Value, result: ScanRound) -> ScanOutcome {
    match result {
        Ok((_scan_report, report_data)) => {
            // 累计本轮报告：补扫轮不能丢掉第一轮已提交的计数（P3-3）。
            let report = merge_scan_reports(base_report, &report_data);
            // 终态取累计报告的 status：前几轮的 partial/unreachable 不能被后续干净轮洗掉。
            let status =
                if report.get("status").and_then(serde_json::Value::as_str) == Some("partial") {
                    ScanOperationStatus::Partial
                } else {
                    ScanOperationStatus::Completed
                };
            ScanOutcome::Finished { status, report }
        }
        Err(crate::http::library_scan::runner::ScanRunError::ScopeChanged { reason }) => {
            // 捕获 scope 复核失败发生在发布任何 chunk 之前：零登记。
            tracing::warn!(%reason, "捕获 scope 已变化，取消过期 operation");
            ScanOutcome::Cancelled { reason }
        }
        Err(crate::http::library_scan::runner::ScanRunError::Failed(failure)) => {
            // 失败终态：已提交计数 + 有界失败历史 + 错误摘要（P3-NEW-2）。
            let http_status = failure.response.status().as_u16();
            let report = with_error(
                merge_scan_reports(base_report, &failure.report),
                &failure.error,
                Some(http_status),
            );
            ScanOutcome::Finished {
                status: ScanOperationStatus::Failed,
                report,
            }
        }
    }
}

fn is_nonempty_object(value: &serde_json::Value) -> bool {
    value.as_object().is_some_and(|map| !map.is_empty())
}

fn sum_report_field(base: &serde_json::Value, round: &serde_json::Value, key: &str) -> u64 {
    base.get(key)
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
        + round
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
}

fn worst_root_status(a: Option<&str>, b: Option<&str>) -> &'static str {
    let rank = |status: Option<&str>| match status {
        Some("unreachable") => 2,
        Some("partial") => 1,
        _ => 0,
    };
    match rank(a).max(rank(b)) {
        2 => "unreachable",
        1 => "partial",
        _ => "completed",
    }
}

/// 按路径合并两轮的根报告：visited/errors 相加，status 取更差的一侧。
fn merge_report_roots(
    base: &serde_json::Value,
    round: &serde_json::Value,
) -> Vec<serde_json::Value> {
    let mut merged: Vec<serde_json::Value> = Vec::new();
    for source in [base, round] {
        for root in source
            .get("roots")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
        {
            let path = root
                .get("path")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            match merged
                .iter_mut()
                .find(|row| row.get("path").and_then(serde_json::Value::as_str) == Some(path))
            {
                Some(existing) => {
                    existing["visited"] =
                        serde_json::json!(sum_report_field(existing, root, "visited"));
                    existing["errors"] =
                        serde_json::json!(sum_report_field(existing, root, "errors"));
                    existing["status"] = serde_json::json!(worst_root_status(
                        existing.get("status").and_then(serde_json::Value::as_str),
                        root.get("status").and_then(serde_json::Value::as_str),
                    ));
                }
                None => merged.push(root.clone()),
            }
        }
    }
    merged
}

/// 累计报告里保留的失败条数上限（P3-NEW-2）：历史有界，`failure_count` 仍记总数。
const MAX_REPORT_FAILURES: usize = 5;

/// 跨轮累计：把本轮报告并入已持久化的累计报告（P3-3）。
///
/// 计数相加、roots 按路径合并、issues 截断到 20 条；status 由合并结果重算。
/// 失败历史（`failures` / `failure_count`）与签名升级原因跨轮保留：一次成功的补扫
/// 可以让 operation 以 `completed` 结束，但失败记录不能被抹掉（P3-NEW-2）。
fn merge_scan_reports(base: &serde_json::Value, round: &serde_json::Value) -> serde_json::Value {
    if !is_nonempty_object(base) {
        return round.clone();
    }
    if !is_nonempty_object(round) {
        return base.clone();
    }
    let roots = merge_report_roots(base, round);
    let issues: Vec<serde_json::Value> = [base, round]
        .into_iter()
        .flat_map(|source| {
            source
                .get("issues")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default()
        })
        .take(20)
        .collect();
    let error_count = sum_report_field(base, round, "error_count");
    let any_bad_root = roots.iter().any(|root| {
        matches!(
            root.get("status").and_then(serde_json::Value::as_str),
            Some("partial") | Some("unreachable")
        )
    });
    let failure_count = sum_report_field(base, round, "failure_count");
    let mut merged = serde_json::json!({
        "queued": true,
        "transferred": true,
        "status": if any_bad_root || error_count > 0 { "partial" } else { "completed" },
        "scanned": sum_report_field(base, round, "scanned"),
        "inserted": sum_report_field(base, round, "inserted"),
        "restored": sum_report_field(base, round, "restored"),
        "probe_pending": sum_report_field(base, round, "probe_pending"),
        "roots": roots,
        "error_count": error_count,
        "errors_truncated": error_count > 20,
        "issues": issues,
    });
    if failure_count > 0 {
        merged["failure_count"] = serde_json::json!(failure_count);
        let failures = merged_failures(base, round);
        if let Some(last) = failures.last() {
            merged["last_failure"] = last.clone();
        }
        merged["failures"] = serde_json::json!(failures);
    }
    merged
}

/// 合并两侧的失败历史并截断到 [`MAX_REPORT_FAILURES`] 条（保留最近发生的）。
fn merged_failures(base: &serde_json::Value, round: &serde_json::Value) -> Vec<serde_json::Value> {
    let mut failures: Vec<serde_json::Value> = [base, round]
        .into_iter()
        .flat_map(|source| {
            source
                .get("failures")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default()
        })
        .collect();
    if failures.len() > MAX_REPORT_FAILURES {
        let excess = failures.len() - MAX_REPORT_FAILURES;
        failures.drain(0..excess);
    }
    failures
}

/// 失败终态：保留累计计数，记录有界失败历史与错误摘要（P3-3 / P3-NEW-2）。
fn with_error(
    mut report: serde_json::Value,
    error: &str,
    http_status: Option<u16>,
) -> serde_json::Value {
    if !report.is_object() {
        report = serde_json::json!({});
    }
    report["status"] = serde_json::json!("failed");
    report["error"] = serde_json::json!(error);
    if let Some(status) = http_status {
        report["http_status"] = serde_json::json!(status);
    }
    let failure_count = report
        .get("failure_count")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
        + 1;
    report["failure_count"] = serde_json::json!(failure_count);
    let mut failures = report
        .get("failures")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    failures.push(serde_json::json!({
        "error": error,
        "http_status": http_status,
        "status": "failed",
    }));
    if failures.len() > MAX_REPORT_FAILURES {
        let excess = failures.len() - MAX_REPORT_FAILURES;
        failures.drain(0..excess);
    }
    if let Some(last) = failures.last() {
        report["last_failure"] = last.clone();
    }
    report["failures"] = serde_json::json!(failures);
    report
}

#[cfg(test)]
mod tests;
