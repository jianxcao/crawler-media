//! Protocol streams consume the play session PlaybackInfo issued: the session
//! must belong to this user and device, still be open, and name exactly the
//! logical unit and physical source revision/version being streamed.

use domain::UserId;
use store::playback::PlaySessionIdState;

use super::ApiServerProvider;
use super::items::ResolvedEntry;

impl ApiServerProvider {
    pub(super) fn session_physical_source(
        &self,
        user_id: UserId,
        device_id: Option<&str>,
        session_id: &str,
    ) -> Result<Option<domain::PhysicalSourceId>, String> {
        let Some(device_id) = device_id else {
            return Ok(None);
        };
        self.bounded_reader(&[store::Db::Library], |store| {
            let binding = store
                .play_session_binding(user_id, device_id, session_id)
                .map_err(|error| error.to_string())?;
            Ok(binding.and_then(|binding| {
                if binding.state == PlaySessionIdState::Closed {
                    return None;
                }
                Some(domain::PhysicalSourceId {
                    file_id: binding.ledger_id,
                    revision: binding.file_revision?,
                })
            }))
        })
    }

    pub(super) fn stream_matches_binding(
        &self,
        user_id: UserId,
        device_id: Option<&str>,
        session_id: &str,
        entry: &ResolvedEntry,
        file: &domain::LibraryFile,
    ) -> Result<bool, String> {
        let Some(device_id) = device_id else {
            return Ok(false);
        };
        let Some((binding, library_current)) =
            self.bounded_reader(&[store::Db::Library], |store| {
                let Some(binding) = store
                    .play_session_binding(user_id, device_id, session_id)
                    .map_err(|e| e.to_string())?
                else {
                    return Ok(None);
                };
                let current = match binding.library_id.as_deref() {
                    Some(id) if id == file.library_id.to_string() => store
                        .play_session_library_current(id, binding.config_revision)
                        .map_err(|e| e.to_string())?,
                    _ => false,
                };
                Ok(Some((binding, current)))
            })?
        else {
            return Ok(false);
        };
        let file_id = file.file_id.to_string();
        Ok(library_current
            && binding.state != PlaySessionIdState::Closed
            && binding.media_id == entry.media.id
            && binding.unit == domain::UnitKey::new(entry.unit.0, entry.unit.1)
            && binding.file_id.as_deref() == Some(file_id.as_str())
            && binding.file_revision == Some(file.version.revision)
            && binding.source_version.as_deref() == Some(file.version.source_version.as_str()))
    }

    pub(super) fn resolve_active_strm_local_entry(
        &self,
        user_id: UserId,
        device_id: &str,
        session_id: &str,
        id: &str,
        preferred_source: Option<&domain::PhysicalSourceId>,
    ) -> Result<Option<ResolvedEntry>, String> {
        let Some(item) = domain::TypedItemId::from_wire_string(id) else {
            return Ok(None);
        };
        self.bounded_reader(&[store::Db::Library, store::Db::App], |store| {
            let Some(file) = store
                .active_strm_local_source(user_id, device_id, session_id)
                .map_err(|e| e.to_string())?
            else {
                return Ok(None);
            };
            if let Some(pref) = preferred_source
                && (file.file_id != pref.file_id || file.version.revision != pref.revision)
            {
                return Ok(None);
            }
            let Some(binding) = store
                .play_session_binding(user_id, device_id, session_id)
                .map_err(|e| e.to_string())?
            else {
                return Ok(None);
            };
            if binding.state != PlaySessionIdState::Active
                || binding.media_id != file.media_id
                || binding.file_id.as_deref() != Some(file.file_id.to_string().as_str())
                || binding.file_revision != Some(file.version.revision)
                || binding.source_version.as_deref() != Some(file.version.source_version.as_str())
            {
                return Ok(None);
            }
            let item_matches = match item {
                domain::TypedItemId::Work(media) => media == binding.media_id,
                domain::TypedItemId::Season { media, season } => {
                    media == binding.media_id && binding.unit.season == season as i32
                }
                domain::TypedItemId::Unit { media, key } => {
                    media == binding.media_id && binding.unit == key
                }
            };
            if !item_matches {
                return Ok(None);
            }
            let Some(media) = store.get_media(file.media_id).map_err(|e| e.to_string())? else {
                return Ok(None);
            };
            let is_series =
                media.kind == domain::MediaKind::Tv && matches!(item, domain::TypedItemId::Work(_));
            Ok(Some(ResolvedEntry {
                file,
                media,
                unit: (binding.unit.season, binding.unit.episode),
                is_series,
            }))
        })
    }
}

pub(super) struct BoundStreamSource {
    pub(super) file: domain::LibraryFile,
    pub(super) is_strm: bool,
    pub(super) verified_local: Option<std::fs::File>,
}

pub(crate) fn open_verified_local_file(
    path: &std::path::Path,
    expected_version: &str,
) -> Option<std::fs::File> {
    use std::io::Seek;
    let lmeta = std::fs::symlink_metadata(path).ok()?;
    if !lmeta.is_file() {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if lmeta.dev() != meta.dev() || lmeta.ino() != meta.ino() {
            return None;
        }
    }
    let obs = library::observe_open_source(path, &file, &meta).ok()?;
    if obs.source_version != expected_version {
        return None;
    }
    file.rewind().ok()?;
    Some(file)
}
