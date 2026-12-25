//! Thread-scoped force-origin refresh mode for `CatalogCache`.
//!
//! Inside [`with_force_refresh`], each distinct cache key bypasses fresh and
//! stale local entries on its first access in the scope, hits upstream, and
//! replaces `cache.db` only when upstream returns a valid decodable response.
//! Subsequent accesses to the same key within the same scope reuse the freshly
//! updated entry so a single refresh pass never hits upstream twice for one key.
//! Any failure returns an error directly without serving stale cache or
//! overwriting existing cached bytes.
use std::cell::RefCell;
use std::collections::HashSet;

thread_local! {
    static FORCE_REFRESH: RefCell<Option<HashSet<String>>> = const { RefCell::new(None) };
}

struct Restore(Option<HashSet<String>>);

impl Drop for Restore {
    fn drop(&mut self) {
        FORCE_REFRESH.with(|slot| *slot.borrow_mut() = self.0.take());
    }
}

/// Run `work` in force-refresh mode: every distinct cache key bypasses local
/// cache once, updates `cache.db` only on valid upstream response, and fails
/// without stale fallback or negative-cache overwrite on upstream error.
pub fn with_force_refresh<T>(work: impl FnOnce() -> T) -> T {
    let previous = FORCE_REFRESH.with(|slot| slot.replace(Some(HashSet::new())));
    let _restore = Restore(previous);
    work()
}

pub(super) fn is_force_refresh() -> bool {
    FORCE_REFRESH.with(|slot| slot.borrow().is_some())
}

pub(super) fn already_refreshed(key: &str) -> bool {
    FORCE_REFRESH.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|keys| keys.contains(key))
    })
}

pub(super) fn mark_refreshed(key: &str) {
    FORCE_REFRESH.with(|slot| {
        if let Some(keys) = slot.borrow_mut().as_mut() {
            keys.insert(key.to_string());
        }
    });
}
