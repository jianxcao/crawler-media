//! Low priority fingerprint processing and deferred marker publication.

pub(super) fn start_persisted_unit(
    manager: &ProbeManager,
    unit: &ProbeUnit,
    stage: store::ProbeDispatchStage,
) -> bool {
    let ledger_id = unit.row.file.file_id.to_string();
    let store = manager.store.as_ref();
    let Some(job_id) = unit.job_id.as_deref() else {
        tracing::error!(ledger_id, "队列单元缺少任务 ID，无法启动持久化任务");
        return false;
    };
    let started = store.start_probe_unit(job_id, &ledger_id, stage);
    match started {
        Ok(true) => true,
        Ok(false) => {
            tracing::warn!(ledger_id, "队列单元已被处理或数据库状态缺失，跳过重复执行");
            if !store
                .active_probe_unit_for_ledger(&ledger_id)
                .ok()
                .flatten()
                .is_some_and(|u| u.job_id == job_id && u.status == "running")
            {
                manager.remove_seen_if_job_unless_running(&ledger_id, job_id);
            }
            false
        }
        Err(error) => {
            tracing::error!(%error, ledger_id, job_id = ?unit.job_id, "探测任务开始状态写入失败");
            if !crate::probe_manager::store_access::is_busy(&error) {
                manager.finish(unit, false);
            }
            false
        }
    }
}
use super::{
    FingerprintWindowGuard, fingerprint_step, is_temporary_busy, refresh_leases, retry_dispatch,
    source_ready, step, wait_for_shutdown, work_lease,
};
use crate::probe_manager::{ProbeManager, ProbeUnit, probe, stages};
use std::sync::Arc;
use std::sync::atomic::Ordering;

struct FingerprintPermit(Arc<ProbeManager>);

impl Drop for FingerprintPermit {
    fn drop(&mut self) {
        self.0.fingerprint_admission.lock().active -= 1;
        self.0.fingerprint_capacity.notify_waiters();
    }
}

struct ActiveFingerprintGuard {
    manager: Arc<ProbeManager>,
    job_id: String,
    ledger_id: String,
}

impl Drop for ActiveFingerprintGuard {
    fn drop(&mut self) {
        self.manager
            .unregister_active_fingerprint(&self.job_id, &self.ledger_id);
    }
}

enum PermitOutcome {
    Acquired(FingerprintPermit),
    Skipped,
    Shutdown,
}

async fn fingerprint_permit(
    manager: &Arc<ProbeManager>,
    id: &store::ProbeDispatchId,
) -> PermitOutcome {
    loop {
        if manager.fingerprint_dispatch_paused()
            && !manager.is_dispatch_paused_exempt(&id.job_id, &id.ledger_id)
        {
            return PermitOutcome::Skipped;
        }
        if !manager.has_seen(&id.ledger_id) {
            return PermitOutcome::Skipped;
        }
        let available = manager.fingerprint_capacity.notified();
        tokio::pin!(available);
        available.as_mut().enable();
        let woken = manager.wake.notified();
        tokio::pin!(woken);
        woken.as_mut().enable();
        {
            let mut admission = manager.fingerprint_admission.lock();
            if admission.active < admission.limit {
                admission.active += 1;
                return PermitOutcome::Acquired(FingerprintPermit(manager.clone()));
            }
        }
        tokio::select! {
            _ = wait_for_shutdown(manager) => return PermitOutcome::Shutdown,
            _ = available => {}
            _ = woken => {}
        }
    }
}

async fn next_fingerprint_item(
    manager: &Arc<ProbeManager>,
    active: &mut tokio::task::JoinSet<()>,
) -> Option<(store::ProbeDispatchId, probe::FingerprintWork)> {
    loop {
        while active.try_join_next().is_some() {}
        if manager.shutting_down.load(Ordering::Acquire) {
            return None;
        }
        let ready = manager.fingerprint_ready.notified();
        tokio::pin!(ready);
        ready.as_mut().enable();
        let woken = manager.wake.notified();
        tokio::pin!(woken);
        woken.as_mut().enable();
        if let Some(item) = manager.fingerprint_queue.lock().pop_front() {
            return Some(item);
        }
        tokio::select! {
            _ = wait_for_shutdown(manager) => return None,
            _ = &mut ready => {}
            _ = &mut woken => {}
            _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
            joined = active.join_next(), if !active.is_empty() => {
                if let Some(Err(error)) = joined {
                    tracing::error!(%error, "声纹任务退出异常");
                }
            }
        }
    }
}

fn release_unhandled_queue(manager: &ProbeManager) {
    let drained: Vec<_> = manager
        .fingerprint_queue
        .lock()
        .drain(..)
        .map(|(id, _)| id)
        .collect();
    if !drained.is_empty() {
        let mut seen = manager.seen.lock();
        for id in &drained {
            crate::probe_manager::remove_seen_entry_if_job(&mut seen, &id.ledger_id, &id.job_id);
        }
    }
}

pub(super) async fn run_fingerprint_worker(manager: Arc<ProbeManager>) {
    let mut active = tokio::task::JoinSet::new();
    while let Some((id, work)) = next_fingerprint_item(&manager, &mut active).await {
        if manager.shutting_down.load(Ordering::Acquire) {
            manager.remove_seen_if_job(&id.ledger_id, &id.job_id);
            break;
        }
        if manager.fingerprint_dispatch_paused()
            && !manager.is_dispatch_paused_exempt(&id.job_id, &id.ledger_id)
        {
            manager.remove_seen_if_job(&id.ledger_id, &id.job_id);
            continue;
        }
        let permit = match fingerprint_permit(&manager, &id).await {
            PermitOutcome::Acquired(permit) => permit,
            PermitOutcome::Skipped => {
                manager.remove_seen_if_job(&id.ledger_id, &id.job_id);
                continue;
            }
            PermitOutcome::Shutdown => {
                manager.remove_seen_if_job(&id.ledger_id, &id.job_id);
                break;
            }
        };
        if manager.shutting_down.load(Ordering::Acquire) {
            manager.remove_seen_if_job(&id.ledger_id, &id.job_id);
            drop(permit);
            break;
        }
        if manager.fingerprint_dispatch_paused()
            && !manager.is_dispatch_paused_exempt(&id.job_id, &id.ledger_id)
        {
            manager.remove_seen_if_job(&id.ledger_id, &id.job_id);
            drop(permit);
            continue;
        }
        let task_mgr = manager.clone();
        active.spawn(async move {
            let _window = FingerprintWindowGuard(task_mgr.clone());
            let owns_running = process_fingerprint(&task_mgr, work).await;
            drop(permit);
            if let Some(owns_running) = owns_running {
                retry_dispatch(&task_mgr, &id, owns_running).await;
            }
        });
    }
    release_unhandled_queue(&manager);
    while let Some(result) = active.join_next().await {
        if let Err(error) = result {
            tracing::error!(%error, "声纹任务关闭时异常退出");
        }
    }
}

async fn process_fingerprint(
    manager: &Arc<ProbeManager>,
    work: probe::FingerprintWork,
) -> Option<bool> {
    let owns_running = work.start_job;
    let unit = work.unit.clone();
    let leased = step(manager, {
        let unit = unit.clone();
        move |manager| {
            if unit.marker_refresh_id.is_some() {
                refresh_leases(manager, &unit)
            } else {
                work_lease(manager, &unit, true).map(|lease| lease.into_iter().collect())
            }
        }
    })
    .await;
    let _refresh_leases = match leased {
        Ok(Ok(leases)) => leases,
        Ok(Err(reason)) => {
            if !is_temporary_busy(&reason) {
                let _ = step(manager, {
                    let unit = unit.clone();
                    move |manager| manager.cancel_unit(&unit, &reason.to_string())
                })
                .await;
            }
            return Some(false);
        }
        Err(_) => return Some(false),
    };
    let owner = unit.row.file.library_id.to_string();
    let base_control = _refresh_leases
        .iter()
        .find(|lease| lease.library_id() == owner)
        .map(|lease| lease.control().signal().clone())
        .unwrap_or_else(|| {
            let control = marker::WorkControl::default();
            if manager.library_work.lock().is_some() {
                control.cancel();
            }
            control
        })
        .with_read_stop(manager.remote_reads_wait_stopped.clone());
    let control = base_control.linked_child();
    let active_guard = unit.job_id.as_ref().map(|job_id| {
        let ledger_id = unit.row.file.file_id.to_string();
        manager.register_active_fingerprint(job_id, &ledger_id, &unit, control.clone());
        ActiveFingerprintGuard {
            manager: manager.clone(),
            job_id: job_id.clone(),
            ledger_id,
        }
    });
    let ready = step(manager, {
        let unit = unit.clone();
        move |manager| {
            let ledger_id = unit.row.file.file_id.to_string();
            if let Some(job_id) = unit.job_id.as_deref()
                && manager.fingerprint_dispatch_paused()
                && !manager.is_dispatch_paused_exempt(job_id, &ledger_id)
            {
                manager.remove_seen_if_job(&ledger_id, job_id);
                return Err(());
            }
            Ok(source_ready(manager, &unit)
                && (!work.start_job
                    || start_persisted_unit(
                        manager,
                        &unit,
                        store::ProbeDispatchStage::Fingerprint,
                    )))
        }
    })
    .await;
    match ready {
        Ok(Ok(true)) => {}
        Ok(Err(())) => {
            drop(active_guard);
            return None;
        }
        Ok(Ok(false)) | Err(_) => {
            drop(active_guard);
            return Some(false);
        }
    }
    let runtime = tokio::runtime::Handle::current();
    let outcome = match fingerprint_step(manager, move |manager| {
        runtime.block_on(probe::probe_fingerprint_detailed(manager, &work, &control))
    })
    .await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            drop(active_guard);
            tracing::error!(%error, "声纹流水线 worker 失败，保留持久单元供重试");
            return Some(owns_running);
        }
    };
    drop(active_guard);
    let _ = step(manager, move |manager| {
        if manager.shutting_down.load(Ordering::Acquire)
            || marker::media_read::remote_reads_stopping()
        {
            return;
        }
        if !source_ready(manager, &unit) {
            return;
        }
        finish_fingerprint_outcome(manager, &unit, outcome);
    })
    .await;
    Some(owns_running)
}

fn finish_fingerprint_outcome(
    manager: &ProbeManager,
    unit: &crate::probe_manager::ProbeUnit,
    outcome: stages::FingerprintRunOutcome,
) {
    match outcome {
        stages::FingerprintRunOutcome::Retry => {}
        stages::FingerprintRunOutcome::NotApplicable { reason } => {
            manager.finish_not_applicable_unit(unit, "no_audio_track", &reason);
        }
        stages::FingerprintRunOutcome::Uncertain { reason } => {
            manager.finish_with_status(
                unit,
                "succeeded",
                Some("verification_uncertain"),
                Some(&reason),
            );
        }
        stages::FingerprintRunOutcome::Complete => {
            if let Err(error) = crate::probe_manager::analysis::handoff(manager, unit) {
                if crate::probe_manager::store_access::is_busy(&error) {
                    tracing::warn!(%error, job_id = ?unit.job_id, "持久分析交接繁忙，保留采集单元等待重试");
                } else if matches!(error, store::StoreError::Missing(_)) {
                    tracing::warn!(%error, job_id = ?unit.job_id, "持久分析交接源已缺失，取消单元");
                    manager.cancel_unit(unit, &error.to_string());
                } else {
                    let error_kind = match error {
                        store::StoreError::Invalid(_) => "analysis_handoff_invalid",
                        _ => "analysis_handoff_rejected",
                    };
                    tracing::error!(%error, job_id = ?unit.job_id, error_kind, "持久分析交接永久失败，终止单元");
                    manager.finish_with_status(
                        unit,
                        "failed",
                        Some(error_kind),
                        Some(&error.to_string()),
                    );
                }
            }
        }
        stages::FingerprintRunOutcome::Partial { error_kind, error } => {
            manager.finish_with_status(unit, "partial", Some(&error_kind), Some(&error));
        }
        stages::FingerprintRunOutcome::Failed { error_kind, error } => {
            manager.finish_with_status(unit, "failed", Some(&error_kind), Some(&error));
        }
        stages::FingerprintRunOutcome::Cancelled { reason } => {
            if reason == "source_unavailable"
                || crate::fingerprint_job::source::is_source_unavailable(&reason)
            {
                manager.cancel_unit_or_rearm_auto(unit, &reason);
            } else {
                manager.cancel_unit(unit, &reason);
            }
        }
    }
}

#[cfg(test)]
#[path = "fingerprint_tests.rs"]
mod tests;
