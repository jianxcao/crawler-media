//! In-process ownership registry for active `.strm` transitions.
//!
//! Ensures periodic/startup recovery skips any transition whose foreground
//! request (or a blocking closure spawned by it) is still executing, without
//! relying on database timestamps or holding a mutex across IO/await.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use parking_lot::Mutex;

#[derive(Default)]
pub(crate) struct TransitionOwners {
    active: Mutex<HashMap<String, Weak<LeaseInner>>>,
}

struct LeaseInner {
    key: String,
    owners: Arc<TransitionOwners>,
}

#[derive(Clone)]
pub(crate) struct TransitionLease(#[allow(dead_code)] Arc<LeaseInner>);

impl TransitionOwners {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn try_acquire(self: &Arc<Self>, id: &str) -> Option<TransitionLease> {
        let mut active = self.active.lock();
        // Inspect strong_count without calling Weak::upgrade(): upgrading inside
        // the mutex could become the last strong ref and re-enter LeaseInner::drop.
        if active.get(id).is_some_and(|entry| entry.strong_count() > 0) {
            return None;
        }
        let inner = Arc::new(LeaseInner {
            key: id.to_string(),
            owners: Arc::clone(self),
        });
        active.insert(id.to_string(), Arc::downgrade(&inner));
        Some(TransitionLease(inner))
    }
}

impl Drop for LeaseInner {
    fn drop(&mut self) {
        let mut active = self.owners.active.lock();
        if active.get(&self.key).is_some_and(|w| w.strong_count() == 0) {
            active.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clones_hold_ownership_and_old_drop_cannot_evict_replacement() {
        let owners = Arc::new(TransitionOwners::new());
        let first = owners.try_acquire("tx-1").unwrap();
        let clone = first.clone();
        assert!(owners.try_acquire("tx-1").is_none());
        let other = owners.try_acquire("tx-2").unwrap();
        drop(first);
        assert!(owners.try_acquire("tx-1").is_none());
        drop(clone);
        let replacement = owners.try_acquire("tx-1").unwrap();
        drop(other);
        assert!(owners.try_acquire("tx-1").is_none());
        drop(replacement);
        assert!(owners.try_acquire("tx-1").is_some());
    }
}
