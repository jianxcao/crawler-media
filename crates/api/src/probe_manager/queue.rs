use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::time::{Instant, timeout_at};

use super::ProbeManager;

impl ProbeManager {
    pub fn metadata_stage_finished(&self) {
        self.metadata_completed.notify_waiters();
        match self
            .metadata_pending
            .try_update(Ordering::AcqRel, Ordering::Acquire, |pending| {
                pending.checked_sub(1)
            }) {
            Ok(1) => {
                self.metadata_idle_generation.fetch_add(1, Ordering::AcqRel);
                self.metadata_idle.notify_waiters();
                if !self.shutting_down.load(Ordering::SeqCst) {
                    self.wake.notify_one();
                }
            }
            Ok(_) => {}
            Err(_) => tracing::error!("媒体信息队列待处理计数异常：完成时计数已为 0"),
        }
    }

    /// Wait up to `timeout` for a playback-triggered metadata probe of `ledger_id`
    /// to persist tracks or leave the active metadata stage.
    ///
    /// Returns `true` when cached tracks are now readable in the store, or `false`
    /// immediately on shutdown, unstarted workers, deferred remote reads, probe failure,
    /// or timeout so playback never stalls indefinitely.
    pub async fn wait_for_playback_metadata(
        &self,
        ledger_id: &str,
        path: &Path,
        timeout: Duration,
    ) -> bool {
        self.wait_for_playback_metadata_until(ledger_id, path, Instant::now() + timeout)
            .await
    }

    pub(crate) async fn wait_for_playback_metadata_until(
        &self,
        ledger_id: &str,
        path: &Path,
        deadline: Instant,
    ) -> bool {
        if !self.workers_started.load(Ordering::Acquire) || self.should_defer_remote_dispatch(path)
        {
            return false;
        }
        timeout_at(
            deadline,
            self.observe_playback_metadata(ledger_id, path, deadline),
        )
        .await
        .unwrap_or(false)
    }

    async fn observe_playback_metadata(
        &self,
        ledger_id: &str,
        path: &Path,
        deadline: Instant,
    ) -> bool {
        loop {
            let notified = self.metadata_completed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if self.shutting_down.load(Ordering::Acquire)
                || self.should_defer_remote_dispatch(path)
                || Instant::now() >= deadline
            {
                return false;
            }
            let lid = ledger_id.to_owned();
            let check = self
                .store_access()
                .read_async(move |store| {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(store::StoreError::ReadDeadline);
                    }
                    store.with_read_snapshot(&[store::Db::Library], remaining, || {
                        let has_tracks = store.get_file_meta(&lid)?.is_some_and(|tracks| {
                            tracks.video.is_some() || !tracks.audio.is_empty()
                        });
                        if has_tracks {
                            return Ok((true, None));
                        }
                        let active_metadata = match store
                            .active_probe_unit_for_ledger(&lid)?
                            .filter(|unit| unit.stage == store::ProbeDispatchStage::Metadata)
                        {
                            Some(unit) => {
                                let job_is_marker =
                                    store.get_probe_job(&unit.job_id)?.is_some_and(|job| {
                                        matches!(
                                            job.kind.as_str(),
                                            "marker_refresh" | "fingerprint_probe"
                                        )
                                    });
                                let is_marker_unit = (unit.force_fingerprint
                                    && unit.overwrite_markers)
                                    || job_is_marker;
                                Some((unit.job_id, unit.status, is_marker_unit))
                            }
                            None => None,
                        };
                        Ok((false, active_metadata))
                    })?
                })
                .await;
            match check {
                Ok(Ok((true, _))) => return true,
                Ok(Ok((false, Some((job_id, status, is_marker_unit))))) => {
                    let paused = if is_marker_unit {
                        self.fingerprint_dispatch_paused()
                    } else {
                        self.background_is_paused()
                    };
                    if status == "queued"
                        && paused
                        && !self.is_dispatch_paused_exempt(&job_id, ledger_id)
                    {
                        return false;
                    }
                }
                Ok(Ok((false, None))) if !self.has_seen(ledger_id) => return false,
                Ok(Err(_)) | Err(_) => return false,
                _ => {}
            }
            notified.await;
        }
    }
}
