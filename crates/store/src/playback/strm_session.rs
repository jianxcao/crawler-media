//! Resolve active local playback sessions preserved across an in-place `.strm` replacement.

use domain::{FileVersion, LibraryFile, UserId};
use rusqlite::{OptionalExtension, params};

use crate::maps::{LIBRARY_FILE_COLUMNS, map_library_file};
use crate::{Store, StoreError};

#[derive(Clone, Debug)]
pub(crate) struct ActiveStrmLocalBinding {
    pub file_id: String,
    pub file_revision: i64,
    pub source_version: String,
    pub library_id: String,
    pub config_revision: i64,
    pub generation: i64,
    pub strm_local_path: String,
    pub strm_target_revision: i64,
    pub strm_target_source_version: String,
}

pub(crate) fn active_strm_local_binding_in_tx(
    conn: &rusqlite::Connection,
    user_id: UserId,
    device_id: &str,
    play_session_id: &str,
) -> Result<Option<ActiveStrmLocalBinding>, StoreError> {
    let row = conn
        .query_row(
            "SELECT s.file_id, s.file_revision, s.source_version, s.library_id, s.config_revision,
                    s.generation,
                    s.strm_local_path, s.strm_target_revision, s.strm_target_source_version
             FROM playback_sessions s
             JOIN playback_session_ids sid
               ON sid.user_id = s.user_id
              AND sid.device_id = s.device_id
              AND sid.play_session_id = s.play_session_id
             JOIN library_files f
               ON f.file_id = s.file_id
             WHERE s.user_id = ?1
               AND s.device_id = ?2
               AND s.play_session_id = ?3
               AND s.admin_ended = 0
               AND s.strm_local_path IS NOT NULL
               AND s.strm_target_revision IS NOT NULL
               AND s.strm_target_source_version IS NOT NULL
               AND sid.state = 'active'
               AND sid.generation = s.generation
               AND sid.file_id = s.file_id
               AND sid.file_revision = s.file_revision
               AND sid.source_version = s.source_version
               AND f.presence_state = 'present'
               AND f.publication_state = 'published'
               AND f.file_revision = s.strm_target_revision
               AND f.source_version = s.strm_target_source_version
               AND EXISTS (
                   SELECT 1 FROM library_file_units u
                   WHERE u.file_id = s.file_id
                     AND u.media_id = s.media_id
                     AND u.season = s.season
                     AND u.episode = s.episode
               )",
            params![user_id.to_string(), device_id, play_session_id],
            |r| {
                Ok(ActiveStrmLocalBinding {
                    file_id: r.get(0)?,
                    file_revision: r.get(1)?,
                    source_version: r.get(2)?,
                    library_id: r.get(3)?,
                    config_revision: r.get(4)?,
                    generation: r.get(5)?,
                    strm_local_path: r.get(6)?,
                    strm_target_revision: r.get(7)?,
                    strm_target_source_version: r.get(8)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

impl Store {
    pub fn active_strm_local_source(
        &self,
        user_id: UserId,
        device_id: &str,
        play_session_id: &str,
    ) -> Result<Option<LibraryFile>, StoreError> {
        let Some(user) = self.with_app_read(|app| app.get_user(user_id))? else {
            return Ok(None);
        };
        if !user.enabled {
            return Ok(None);
        }
        self.with_library_read(|db| {
            db.active_strm_local_source(user_id, user.role, device_id, play_session_id)
        })
    }
}

impl crate::LibraryConnection<'_> {
    pub(crate) fn active_strm_local_source(
        &self,
        user_id: UserId,
        role: domain::UserRole,
        device_id: &str,
        play_session_id: &str,
    ) -> Result<Option<LibraryFile>, StoreError> {
        let Some(binding) =
            active_strm_local_binding_in_tx(self.library, user_id, device_id, play_session_id)?
        else {
            return Ok(None);
        };
        let lib_ok: bool = self
            .library
            .query_row(
                "SELECT l.lifecycle_state, l.config_revision, l.access_mode, l.admin_visible,
                        l.member_ids_json,
                        EXISTS(SELECT 1 FROM library_removals r
                               WHERE r.library_id = l.library_id AND r.state != 'succeeded')
                 FROM libraries l WHERE l.library_id = ?1",
                params![binding.library_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)? != 0,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)? != 0,
                    ))
                },
            )
            .optional()?
            .is_some_and(
                |(lifecycle, cfg_rev, access_mode, admin_visible, members_json, removed)| {
                    lifecycle == "ready"
                        && cfg_rev == binding.config_revision
                        && !removed
                        && crate::library_read::library_access_permitted(
                            user_id,
                            role,
                            &access_mode,
                            admin_visible,
                            &members_json,
                        )
                },
            );
        if !lib_ok {
            return Ok(None);
        }
        let sql =
            format!("SELECT {LIBRARY_FILE_COLUMNS} FROM library_files f WHERE f.file_id = ?1");
        let Some(mut file) = self
            .library
            .query_row(&sql, params![binding.file_id], map_library_file)
            .optional()?
        else {
            return Ok(None);
        };
        file.path = std::path::PathBuf::from(binding.strm_local_path);
        file.version = FileVersion {
            revision: binding.file_revision,
            source_version: binding.source_version,
        };
        Ok(Some(file))
    }
}
