//! Bounded dispatch preference for metadata requested by playback.
use std::collections::VecDeque;
use std::sync::atomic::Ordering;

use store::ProbeDispatchId;

use super::ProbeManager;

/// A small, bounded preference lane, not a second probe worker or remote-read
/// permit. Durable work always remains in SQLite if the preference lane is full.
#[derive(Default)]
pub(in crate::probe_manager) struct PlaybackDispatch {
    pub(in crate::probe_manager) preferred: VecDeque<ProbeDispatchId>,
    pub(in crate::probe_manager) ordinary_head: Option<ProbeDispatchId>,
}
impl PlaybackDispatch {
    pub(in crate::probe_manager) fn is_empty(&self) -> bool {
        self.preferred.is_empty() && self.ordinary_head.is_none()
    }
    pub(in crate::probe_manager) fn pop(&mut self) -> Option<ProbeDispatchId> {
        self.preferred
            .pop_front()
            .or_else(|| self.ordinary_head.take())
    }
}

impl ProbeManager {
    /// Prefer the exact queued playback unit even if an ordinary reference to
    /// it was already buffered. SQLite's current job/stage claim is the fence
    /// for the now-stale ordinary reference.
    pub(in crate::probe_manager) fn prefer_playback_metadata(&self, id: ProbeDispatchId) -> bool {
        const PREFERRED_WINDOW: usize = 8;
        let mut priority = self.playback_dispatch.lock();
        if priority.preferred.contains(&id) {
            return true;
        }
        if self.shutting_down.load(Ordering::Acquire)
            || priority.preferred.len() >= PREFERRED_WINDOW
        {
            return false;
        }
        let mut seen = self.seen.lock();
        if seen.get(&id.ledger_id).is_some_and(|job| job != &id.job_id) {
            return false;
        }
        seen.insert(id.ledger_id.clone(), id.job_id.clone());
        self.metadata_pending.fetch_add(1, Ordering::AcqRel);
        priority.preferred.push_back(id);
        self.playback_dispatch_ready.notify_one();
        true
    }
}
