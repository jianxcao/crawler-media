//! Bounded TTL deduplication cache for outbound notification delivery.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use domain::NotificationChannelId;

pub(super) struct DedupeCache {
    capacity: usize,
    ttl: Duration,
    entries: HashMap<(NotificationChannelId, String), Instant>,
    order: VecDeque<((NotificationChannelId, String), Instant)>,
}

impl DedupeCache {
    pub(super) fn new(capacity: usize, ttl: Duration) -> Self {
        Self {
            capacity,
            ttl,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn purge_expired(&mut self, now: Instant) {
        while let Some((_, seen_at)) = self.order.front() {
            if now.duration_since(*seen_at) >= self.ttl {
                if let Some((k, t)) = self.order.pop_front()
                    && self.entries.get(&k) == Some(&t)
                {
                    self.entries.remove(&k);
                }
            } else {
                break;
            }
        }
    }

    pub(super) fn check_and_mark(&mut self, channel_id: NotificationChannelId, key: &str) -> bool {
        let now = Instant::now();
        self.purge_expired(now);
        let cache_key = (channel_id, key.to_string());
        if let Some(seen_at) = self.entries.get(&cache_key)
            && now.duration_since(*seen_at) < self.ttl
        {
            return true;
        }
        while self.entries.len() >= self.capacity {
            if let Some((old_key, old_at)) = self.order.pop_front() {
                if self.entries.get(&old_key) == Some(&old_at) {
                    self.entries.remove(&old_key);
                }
            } else {
                break;
            }
        }
        self.entries.insert(cache_key.clone(), now);
        self.order.push_back((cache_key, now));
        false
    }
}
