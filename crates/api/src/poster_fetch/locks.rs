//! Per-kind (`poster` / `backdrop`) manual artwork locks and monotonic revisions.

use std::collections::HashMap;
use std::sync::LazyLock;

use domain::MediaId;
use parking_lot::Mutex;
use serde_json::{Value, json};
use store::{Store, StoreError};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ArtworkKind {
    Poster,
    Backdrop,
}

impl ArtworkKind {
    fn lock_field(self) -> &'static str {
        match self {
            Self::Poster => "poster_locked",
            Self::Backdrop => "backdrop_locked",
        }
    }

    fn source_field(self) -> &'static str {
        match self {
            Self::Poster => "poster_source",
            Self::Backdrop => "backdrop_source",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ArtworkLocks {
    pub(crate) poster_locked: bool,
    pub(crate) backdrop_locked: bool,
}

static MANUAL_REVISIONS: LazyLock<Mutex<HashMap<(MediaId, ArtworkKind), u64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn artwork_key(media_id: MediaId) -> String {
    format!("artwork.{media_id}")
}

/// Read the current manual revision counter for `(media_id, kind)`.
/// Pure in-memory lookup; never held across IO.
pub(crate) fn current_manual_revision(media_id: MediaId, kind: ArtworkKind) -> u64 {
    MANUAL_REVISIONS
        .lock()
        .get(&(media_id, kind))
        .copied()
        .unwrap_or(0)
}

/// Advance the manual revision counter for `(media_id, kind)` so any in-flight
/// automatic artwork fetch started before this manual edit refuses to overwrite it.
pub(crate) fn bump_manual_revision(media_id: MediaId, kind: ArtworkKind) -> u64 {
    let mut map = MANUAL_REVISIONS.lock();
    let entry = map.entry((media_id, kind)).or_insert(0);
    *entry = entry.saturating_add(1);
    *entry
}

fn parse_locks(raw: Option<&str>) -> Result<ArtworkLocks, StoreError> {
    let Some(raw) = raw else {
        return Ok(ArtworkLocks::default());
    };
    let val: Value = serde_json::from_str(raw)
        .map_err(|e| StoreError::Invalid(format!("corrupt artwork lock json: {e}")))?;
    Ok(ArtworkLocks {
        poster_locked: val
            .get("poster_locked")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        backdrop_locked: val
            .get("backdrop_locked")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

/// Read both artwork lock flags for `media_id`. Propagates DB/parse errors so
/// callers fail closed instead of treating an unreadable lock as unlocked.
pub(crate) fn read_locks(store: &Store, media_id: MediaId) -> Result<ArtworkLocks, StoreError> {
    let raw = store.get_setting(&artwork_key(media_id))?;
    parse_locks(raw.as_deref())
}

/// Atomically update only `kind`'s lock flag inside a single App write transaction,
/// preserving the sibling artwork lock state.
pub(crate) fn set_manual_lock(
    store: &Store,
    media_id: MediaId,
    kind: ArtworkKind,
    locked: bool,
    source: Option<&str>,
) -> Result<(), StoreError> {
    let key = artwork_key(media_id);
    store.mutate_setting(&key, |existing| {
        let mut obj = match existing.as_deref() {
            Some(raw) => serde_json::from_str::<Value>(raw)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default(),
            None => serde_json::Map::new(),
        };
        obj.insert(kind.lock_field().to_string(), Value::Bool(locked));
        if locked {
            if let Some(src) = source {
                obj.insert(kind.source_field().to_string(), json!(src));
            }
        } else {
            obj.remove(kind.source_field());
            if kind == ArtworkKind::Poster {
                obj.remove("source");
            }
        }
        let poster_locked = obj
            .get("poster_locked")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let backdrop_locked = obj
            .get("backdrop_locked")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !poster_locked && !backdrop_locked {
            Ok((None, ()))
        } else {
            let encoded = Value::Object(obj).to_string();
            Ok((Some(encoded), ()))
        }
    })
}
