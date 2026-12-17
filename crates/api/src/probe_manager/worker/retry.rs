use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::{ProbeManager, step, wait_for_shutdown};

pub(super) async fn retry_dispatch(
    manager: &Arc<ProbeManager>,
    id: &store::ProbeDispatchId,
    owns_running: bool,
) {
    loop {
        let result = step(manager, {
            let id = id.clone();
            move |manager| {
                manager.store.library_write(|store| {
                    // Acquire the SQL scope first; never wait for seen while holding it.
                    let Some(mut seen) = manager.seen.try_lock() else {
                        return Err(store::StoreError::WriteBusy);
                    };
                    let active = store.active_probe_unit_for_ledger(&id.ledger_id).map_err(
                        |error| {
                            tracing::error!(%error, job_id = %id.job_id, "读取待重试探测单元失败");
                            error
                        },
                    )?;
                    if active
                        .as_ref()
                        .is_none_or(|unit| unit.job_id != id.job_id || unit.stage != id.stage)
                    {
                        if active.as_ref().is_none_or(|unit| unit.job_id != id.job_id) {
                            super::super::remove_seen_entry_if_job(
                                &mut seen,
                                &id.ledger_id,
                                &id.job_id,
                            );
                        }
                        return Ok(false);
                    }
                    if active.as_ref().is_some_and(|unit| unit.status == "running") && !owns_running
                    {
                        return Ok(false);
                    }
                    store
                        .retry_probe_unit(&id.job_id, &id.ledger_id)
                        .map_err(|error| {
                            tracing::error!(%error, job_id = %id.job_id, "重排探测单元失败");
                            error
                        })?;
                    let is_paused_strm = manager.remote_reads_are_paused()
                        && super::super::ledger_id(&id.ledger_id)
                            .and_then(|file_id| store.file_coverage_by_id(file_id).ok().flatten())
                            .is_some_and(|row| {
                                super::super::dispatch::is_strm_path(&row.file.path)
                            });
                    if is_paused_strm {
                        super::super::remove_seen_entry_if_job(
                            &mut seen,
                            &id.ledger_id,
                            &id.job_id,
                        );
                    }
                    Ok(!is_paused_strm)
                })
            }
        })
        .await;
        if let Ok(Ok(should_backoff)) = result {
            if should_backoff {
                tokio::select! {
                    _ = wait_for_shutdown(manager) => {
                        manager.remove_seen_if_job(&id.ledger_id, &id.job_id);
                        return;
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
                }
                manager.remove_seen_if_job(&id.ledger_id, &id.job_id);
            }
            manager.wake.notify_one();
            return;
        }
        if manager.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        tokio::select! {
            _ = wait_for_shutdown(manager) => return,
            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
        }
    }
}
