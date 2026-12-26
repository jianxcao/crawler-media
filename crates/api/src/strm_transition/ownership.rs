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
        if active.get(id).and_then(Weak::upgrade).is_some() {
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
