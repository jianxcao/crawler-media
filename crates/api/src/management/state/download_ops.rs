use std::collections::HashMap;
use std::sync::Arc;

use domain::DownloaderId;
use parking_lot::Mutex;

use super::ApiState;

#[derive(Default)]
pub(crate) struct DownloaderAdmissionState {
    active_deliveries: usize,
    deleting: bool,
}

pub(crate) struct DownloaderDeliveryGuard {
    admissions: Arc<Mutex<HashMap<DownloaderId, DownloaderAdmissionState>>>,
    downloader_id: DownloaderId,
}

impl Drop for DownloaderDeliveryGuard {
    fn drop(&mut self) {
        let mut admissions = self.admissions.lock();
        if let Some(entry) = admissions.get_mut(&self.downloader_id) {
            entry.active_deliveries = entry.active_deliveries.saturating_sub(1);
            if entry.active_deliveries == 0 && !entry.deleting {
                admissions.remove(&self.downloader_id);
            }
        }
    }
}

pub(crate) struct DownloaderDeleteGuard {
    admissions: Arc<Mutex<HashMap<DownloaderId, DownloaderAdmissionState>>>,
    downloader_id: DownloaderId,
}

impl Drop for DownloaderDeleteGuard {
    fn drop(&mut self) {
        let mut admissions = self.admissions.lock();
        if let Some(entry) = admissions.get_mut(&self.downloader_id) {
            entry.deleting = false;
            if entry.active_deliveries == 0 {
                admissions.remove(&self.downloader_id);
            }
        }
    }
}

pub(crate) struct InFlightDownloadOpGuard {
    ops: Arc<Mutex<HashMap<String, usize>>>,
    op_id: String,
    downloader_guard: Option<DownloaderDeliveryGuard>,
}

impl InFlightDownloadOpGuard {
    pub(crate) fn with_downloader_guard(mut self, guard: Option<DownloaderDeliveryGuard>) -> Self {
        self.downloader_guard = guard;
        self
    }
}

impl Drop for InFlightDownloadOpGuard {
    fn drop(&mut self) {
        let mut ops = self.ops.lock();
        if let Some(count) = ops.get_mut(&self.op_id) {
            if *count <= 1 {
                ops.remove(&self.op_id);
            } else {
                *count -= 1;
            }
        }
        drop(ops);
        self.downloader_guard.take();
    }
}

impl ApiState {
    pub(crate) fn enter_download_op_in_flight(&self, op_id: String) -> InFlightDownloadOpGuard {
        {
            let mut ops = self.in_flight_download_ops.lock();
            *ops.entry(op_id.clone()).or_insert(0) += 1;
        }
        InFlightDownloadOpGuard {
            ops: Arc::clone(&self.in_flight_download_ops),
            op_id,
            downloader_guard: None,
        }
    }

    /// Exclusively claim an operation id when no other in-process executor (submit,
    /// pending finalization, rollback, or replay verification) currently holds it.
    pub(crate) fn try_claim_exclusive_download_op(
        &self,
        op_id: String,
    ) -> Option<InFlightDownloadOpGuard> {
        let mut ops = self.in_flight_download_ops.lock();
        if ops.contains_key(&op_id) {
            return None;
        }
        ops.insert(op_id.clone(), 1);
        drop(ops);
        Some(InFlightDownloadOpGuard {
            ops: Arc::clone(&self.in_flight_download_ops),
            op_id,
            downloader_guard: None,
        })
    }

    pub(crate) fn is_download_op_in_flight(&self, op_id: &str) -> bool {
        self.in_flight_download_ops.lock().contains_key(op_id)
    }

    /// Acquire a shared in-flight delivery or remote task-removal slot for `downloader_id`.
    /// Rejected when a deletion/retirement holds exclusive admission for the same ID.
    pub(crate) fn try_enter_downloader_delivery(
        &self,
        downloader_id: DownloaderId,
    ) -> Option<DownloaderDeliveryGuard> {
        let mut admissions = self.downloader_admissions.lock();
        let entry = admissions.entry(downloader_id).or_default();
        if entry.deleting {
            return None;
        }
        entry.active_deliveries += 1;
        drop(admissions);
        Some(DownloaderDeliveryGuard {
            admissions: Arc::clone(&self.downloader_admissions),
            downloader_id,
        })
    }

    /// Acquire exclusive deletion admission for `downloader_id`.
    /// Rejected while any delivery or another deletion is active for the same ID.
    pub(crate) fn try_enter_downloader_delete(
        &self,
        downloader_id: DownloaderId,
    ) -> Option<DownloaderDeleteGuard> {
        let mut admissions = self.downloader_admissions.lock();
        let entry = admissions.entry(downloader_id).or_default();
        if entry.deleting || entry.active_deliveries > 0 {
            return None;
        }
        entry.deleting = true;
        drop(admissions);
        Some(DownloaderDeleteGuard {
            admissions: Arc::clone(&self.downloader_admissions),
            downloader_id,
        })
    }

    pub fn with_rollback_before_stage_barrier(
        mut self,
        barrier: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        self.rollback_before_stage_barrier = Some(barrier);
        self
    }

    pub fn with_admit_replay_before_pending_barrier(
        mut self,
        barrier: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        self.admit_replay_before_pending_barrier = Some(barrier);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;
    use indexer::{Fetcher, RegistrySnapshot};

    struct StubFetcher;
    impl Fetcher for StubFetcher {
        fn fetch(&self, _: &indexer::FetchRequest) -> Result<String, indexer::IndexerError> {
            Err(indexer::IndexerError::Fetch("unused".into()))
        }
    }

    #[test]
    fn in_flight_download_op_guard_refcounts_concurrent_entries() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        let dl = Arc::new(downloader::MemoryDownloader::new(dir.path().join("stage")));
        let state = ApiState::new(
            store,
            "tok".into(),
            RegistrySnapshot::builtin().unwrap(),
            Arc::new(StubFetcher),
            dl,
        )
        .unwrap();

        let g1 = state.enter_download_op_in_flight("op-race".into());
        assert!(state.is_download_op_in_flight("op-race"));
        let g2 = state.enter_download_op_in_flight("op-race".into());
        assert!(state.is_download_op_in_flight("op-race"));
        drop(g2);
        assert!(
            state.is_download_op_in_flight("op-race"),
            "winner must stay in-flight when loser drops guard"
        );
        drop(g1);
        assert!(!state.is_download_op_in_flight("op-race"));
    }
}
