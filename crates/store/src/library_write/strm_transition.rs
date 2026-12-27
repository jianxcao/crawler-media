//! In-place transition from a published local file row to a `.strm` row.
//!
//! Keeps the original `file_id`, `source_path`, probed `file_details`, unit
//! coverage, and `playback_units` resume bindings (rebound to the new revision
//! and `source_version`) so the Transfer ledger stays a single row and remote
//! probing is not re-triggered.

use std::path::{Component, Path, PathBuf};

use domain::{FileVersion, LedgerId, LibraryFile, LibraryId, MediaId};
use library::SourceObservation;
use rusqlite::{OptionalExtension, params};

use super::WriteScope;
use super::publish::{ensure_config_revision, ensure_library_writable, ensure_media_writable};
use super::reduce::reduce_library_media;
use crate::maps::{LIBRARY_FILE_COLUMNS, map_library_file};
use crate::pending_file_deletions::{
    enqueue_deferred_strm_local_deletion_in_tx, ensure_path_not_pending_deletion,
};
use crate::{LibraryConnection, Store, StoreError};

mod fact_rewrites;
mod intent;
mod revert;
pub(crate) mod scan_guard;
pub use fact_rewrites::PendingStrmFactRewrite;
pub use intent::{
    PendingPluginActionReceipt, PendingStrmActionSource, PendingStrmPhase, PendingStrmTransition,
    RegisterPendingStrmTransition,
};

#[derive(Clone, Debug)]
pub struct StrmTransitionLookup {
    pub file: LibraryFile,
    pub root_id: String,
    pub root_path: PathBuf,
    pub config_revision: i64,
    pub is_strm: bool,
    pub strm_from_revision: Option<i64>,
    pub strm_from_source_version: Option<String>,
    pub pending_phase: Option<PendingStrmPhase>,
}

#[derive(Clone, Debug)]
pub struct DeferredLocalDeletion {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub device: u64,
    pub inode: u64,
    pub mtime_ns: i64,
    pub require_target: crate::RequiredDeletionTarget,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StrmTransitionResult {
    pub file_id: LedgerId,
    pub version: FileVersion,
    pub deferred_local_deletion: bool,
}

fn is_strm_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("strm"))
}

fn validate_relative_path(relative_path: &str) -> Result<&Path, StoreError> {
    if relative_path.is_empty()
        || relative_path.contains('\\')
        || relative_path.chars().any(char::is_control)
    {
        return Err(StoreError::Invalid("invalid relative_path".into()));
    }
    let path = Path::new(relative_path);
    if path.is_absolute() {
        return Err(StoreError::Invalid(
            "relative_path must not be absolute".into(),
        ));
    }
    for comp in path.components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(StoreError::Invalid(
                "relative_path must not contain traversal segments".into(),
            ));
        }
    }
    Ok(path)
}

fn active_local_playback_in_tx(
    conn: &rusqlite::Connection,
    file_id: LedgerId,
) -> Result<bool, StoreError> {
    // Any non-STRM live session (Web `local`, Jellyfin/Infuse `DirectPlay`, etc.)
    // reads the physical local file and must defer unlinking it until stopped.
    let active: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM playback_sessions
             WHERE file_id = ?1 AND admin_ended = 0 AND source_version NOT LIKE 'strm:%'
         )",
        [file_id.to_string()],
        |r| r.get(0),
    )?;
    Ok(active)
}

impl Store {
    pub fn resolve_strm_transition_target(
        &self,
        library_id: LibraryId,
        root_id: Option<&str>,
        relative_path: &str,
    ) -> Result<StrmTransitionLookup, StoreError> {
        self.with_library_read(|db| {
            db.resolve_strm_transition_target(library_id, root_id, relative_path)
        })
    }

    pub fn has_active_local_playback_session(&self, file_id: LedgerId) -> Result<bool, StoreError> {
        self.with_library_read(|db| db.has_active_local_playback_session(file_id))
    }

    pub fn transition_file_to_strm(
        &self,
        scope: &WriteScope,
        file_id: LedgerId,
        expected: &FileVersion,
        strm_path: &Path,
        strm_obs: &SourceObservation,
        defer_delete: Option<&DeferredLocalDeletion>,
        _now_ms: i64,
    ) -> Result<StrmTransitionResult, StoreError> {
        self.with_library_write(|db| {
            db.transition_file_to_strm(scope, file_id, expected, strm_path, strm_obs, defer_delete)
        })
    }

    /// Enqueue a deferred local-copy deletion after an already-committed STRM
    /// transition (used as a fallback when immediate unlink encounters an IO error).
    pub fn enqueue_deferred_strm_local_deletion(
        &self,
        library_id: LibraryId,
        wait_for_playback_file_id: LedgerId,
        target: &DeferredLocalDeletion,
    ) -> Result<(), StoreError> {
        self.with_library_write(|db| {
            let tx = crate::write_tx(db.library)?;
            let expected_target_version = target
                .require_target
                .expected_version
                .clone()
                .ok_or_else(|| {
                    StoreError::Invalid("strm deferred deletion requires expected_version".into())
                })?;
            enqueue_deferred_strm_local_deletion_in_tx(
                &tx,
                library_id,
                wait_for_playback_file_id,
                target,
                &expected_target_version,
            )?;
            tx.commit()?;
            Ok(())
        })
    }
}

impl LibraryConnection<'_> {
    pub fn has_active_local_playback_session(&self, file_id: LedgerId) -> Result<bool, StoreError> {
        active_local_playback_in_tx(self.library, file_id)
    }

    pub fn resolve_strm_transition_target(
        &self,
        library_id: LibraryId,
        root_id: Option<&str>,
        relative_path: &str,
    ) -> Result<StrmTransitionLookup, StoreError> {
        let rel = validate_relative_path(relative_path)?;
        let lib_str = library_id.to_string();
        let config_revision: i64 = self
            .library
            .query_row(
                "SELECT config_revision FROM libraries WHERE library_id = ?1",
                [&lib_str],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| StoreError::Missing(format!("library {lib_str}")))?;
        let mut stmt = self.library.prepare(
            "SELECT root_id, display_path FROM library_roots
             WHERE library_id = ?1 ORDER BY sort_order, root_id",
        )?;
        let roots: Vec<(String, String)> = stmt
            .query_map([&lib_str], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let (chosen_root_id, chosen_root_path) = select_root(&roots, root_id)?;
        let root_path = PathBuf::from(&chosen_root_path);
        let full_path = root_path.join(rel);

        let (file, strm_from_revision, strm_from_source_version, pending_phase) =
            match query_file_at(self.library, &lib_str, &full_path)? {
                Some(row) => row,
                None if !is_strm_path(&full_path) => {
                    let strm_path = full_path.with_extension("strm");
                    query_file_at(self.library, &lib_str, &strm_path)?.ok_or_else(|| {
                        StoreError::Missing(format!("file not found at {}", full_path.display()))
                    })?
                }
                None => {
                    return Err(StoreError::Missing(format!(
                        "file not found at {}",
                        full_path.display()
                    )));
                }
            };
        let is_strm = is_strm_path(&file.path);
        Ok(StrmTransitionLookup {
            file,
            root_id: chosen_root_id,
            root_path,
            config_revision,
            is_strm,
            strm_from_revision,
            strm_from_source_version,
            pending_phase,
        })
    }

    pub fn transition_file_to_strm(
        &self,
        scope: &WriteScope,
        file_id: LedgerId,
        expected: &FileVersion,
        strm_path: &Path,
        strm_obs: &SourceObservation,
        defer_delete: Option<&DeferredLocalDeletion>,
    ) -> Result<StrmTransitionResult, StoreError> {
        if !is_strm_path(strm_path) || !strm_path.is_absolute() {
            return Err(StoreError::Invalid(
                "strm_path must be an absolute .strm path".into(),
            ));
        }
        let tx = crate::write_tx(self.library)?;
        let lib_str = scope.library_id.to_string();
        ensure_library_writable(&tx, &lib_str)?;
        ensure_config_revision(&tx, scope)?;

        let file_id_str = file_id.to_string();
        let row = validate_transition_row(&tx, &file_id_str, &lib_str, expected, strm_path)?;
        let media_id: MediaId = row.media_id.parse()?;

        let new_revision = row.file_revision + 1;
        let new_source_version = strm_obs.source_version.clone();
        let strm_str = strm_path.to_string_lossy().into_owned();
        apply_strm_transition_updates(
            &tx,
            &file_id_str,
            &row.display_path,
            expected,
            &strm_str,
            new_revision,
            &new_source_version,
            strm_obs,
        )?;
        reduce_library_media(&tx, scope.library_id, media_id)?;

        let deferred_local_deletion = record_local_deletion(
            &tx,
            scope.library_id,
            file_id,
            defer_delete,
            &FileVersion {
                revision: new_revision,
                source_version: new_source_version.clone(),
            },
        )?;
        tx.commit()?;
        Ok(StrmTransitionResult {
            file_id,
            version: FileVersion {
                revision: new_revision,
                source_version: new_source_version,
            },
            deferred_local_deletion,
        })
    }
}

fn validate_transition_row(
    tx: &rusqlite::Connection,
    file_id_str: &str,
    lib_str: &str,
    expected: &FileVersion,
    strm_path: &Path,
) -> Result<TransitionRow, StoreError> {
    let row = load_transition_row(tx, file_id_str)?;
    super::rename_guard::ensure_no_live_rename(tx, file_id_str)?;
    if row.library_id != lib_str {
        return Err(StoreError::Invalid(
            "file library_id does not match write scope".into(),
        ));
    }
    if Path::new(&row.display_path).with_extension("strm") != strm_path {
        return Err(StoreError::Protected(format!(
            "STRM target {} does not match source path {}",
            strm_path.display(),
            row.display_path
        )));
    }
    if row.file_revision != expected.revision || row.source_version != expected.source_version {
        return Err(StoreError::Protected(format!(
            "StaleVersion for file {file_id_str}: expected r{}v{}, got r{}v{}",
            expected.revision, expected.source_version, row.file_revision, row.source_version
        )));
    }
    if row.presence_state != "present" || row.publication_state != "published" {
        return Err(StoreError::Protected(format!(
            "file {file_id_str} is not present/published"
        )));
    }
    let media_id: MediaId = row.media_id.parse()?;
    ensure_media_writable(tx, media_id)?;
    ensure_strm_within_root(tx, &row.root_id, lib_str, strm_path)?;

    let strm_str = strm_path.to_string_lossy().into_owned();
    ensure_path_not_pending_deletion(tx, &row.path_key)?;
    ensure_path_not_pending_deletion(tx, &strm_str)?;
    let occupied: bool = tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM library_files
             WHERE path_key = norm_path_key(?1) AND file_id <> ?2
         )",
        params![strm_str, file_id_str],
        |r| r.get(0),
    )?;
    if occupied {
        return Err(StoreError::Protected(format!(
            "destination {strm_str} is already occupied"
        )));
    }
    Ok(row)
}

#[allow(clippy::too_many_arguments)]
fn apply_strm_transition_updates(
    tx: &rusqlite::Connection,
    file_id_str: &str,
    old_display_path: &str,
    expected: &FileVersion,
    strm_str: &str,
    new_revision: i64,
    new_source_version: &str,
    strm_obs: &SourceObservation,
) -> Result<(), StoreError> {
    let updated = tx.execute(
        "UPDATE library_files
         SET path_key = norm_path_key(?2),
             display_path = ?3,
             file_revision = ?4,
             source_version = ?5,
             source_digest = ?6,
             size_bytes = COALESCE(?7, size_bytes),
             mtime_ns = COALESCE(?8, mtime_ns),
             stat_known = 1,
             strm_from_revision = ?9,
             strm_from_source_version = ?10
         WHERE file_id = ?1 AND file_revision = ?9 AND source_version = ?10",
        params![
            file_id_str,
            strm_str,
            strm_str,
            new_revision,
            new_source_version,
            strm_obs.content_digest,
            strm_obs.size_bytes.map(|v| v as i64),
            strm_obs.modified_ns,
            expected.revision,
            expected.source_version,
        ],
    )?;
    if updated != 1 {
        return Err(StoreError::Protected(format!(
            "file {file_id_str} changed during STRM transition"
        )));
    }
    tx.execute(
        "UPDATE file_details SET source_revision = ?2, source_version = ?3
         WHERE file_id = ?1",
        params![file_id_str, new_revision, new_source_version],
    )?;
    tx.execute(
        "UPDATE file_markers
         SET file_revision = ?2, source_version = ?3
         WHERE file_id = ?1 AND file_revision = ?4 AND source_version = ?5",
        params![
            file_id_str,
            new_revision,
            new_source_version,
            expected.revision,
            expected.source_version,
        ],
    )?;
    tx.execute(
        "UPDATE chapter_frame_tasks
         SET source_version = ?2
         WHERE file_id = ?1 AND source_version = ?3
           AND status NOT IN ('superseded','cancelled')",
        params![file_id_str, new_source_version, expected.source_version],
    )?;
    tx.execute(
        "UPDATE playback_units
         SET resume_file_revision = ?2, resume_source_version = ?3
         WHERE resume_file_id = ?1
           AND resume_file_revision = ?4
           AND resume_source_version = ?5",
        params![
            file_id_str,
            new_revision,
            new_source_version,
            expected.revision,
            expected.source_version,
        ],
    )?;
    // Bind live local playback sessions to the exact transition target so they can keep
    // reading the old local file and commit progress/stop against this STRM generation.
    tx.execute(
        "UPDATE playback_sessions
         SET strm_local_path = ?6,
             strm_target_revision = ?2,
             strm_target_source_version = ?3
         WHERE file_id = ?1
           AND file_revision = ?4
           AND source_version = ?5
           AND admin_ended = 0
           AND strm_local_path IS NULL",
        params![
            file_id_str,
            new_revision,
            new_source_version,
            expected.revision,
            expected.source_version,
            old_display_path,
        ],
    )?;
    Ok(())
}

fn record_local_deletion(
    tx: &rusqlite::Connection,
    library_id: LibraryId,
    file_id: LedgerId,
    defer_delete: Option<&DeferredLocalDeletion>,
    expected_target_version: &FileVersion,
) -> Result<bool, StoreError> {
    let Some(target) = defer_delete else {
        return Ok(false);
    };
    enqueue_deferred_strm_local_deletion_in_tx(
        tx,
        library_id,
        file_id,
        target,
        expected_target_version,
    )?;
    active_local_playback_in_tx(tx, file_id)
}

struct TransitionRow {
    library_id: String,
    media_id: String,
    root_id: String,
    path_key: String,
    display_path: String,
    file_revision: i64,
    source_version: String,
    presence_state: String,
    publication_state: String,
}

fn load_transition_row(
    tx: &rusqlite::Connection,
    file_id: &str,
) -> Result<TransitionRow, StoreError> {
    tx.query_row(
        "SELECT library_id, media_id, root_id, path_key, display_path, file_revision,
                source_version, presence_state, publication_state
         FROM library_files WHERE file_id = ?1",
        [file_id],
        |r| {
            Ok(TransitionRow {
                library_id: r.get(0)?,
                media_id: r.get(1)?,
                root_id: r.get(2)?,
                path_key: r.get(3)?,
                display_path: r.get(4)?,
                file_revision: r.get(5)?,
                source_version: r.get(6)?,
                presence_state: r.get(7)?,
                publication_state: r.get(8)?,
            })
        },
    )
    .optional()?
    .ok_or_else(|| StoreError::Missing(format!("file {file_id}")))
}

fn select_root(
    roots: &[(String, String)],
    requested: Option<&str>,
) -> Result<(String, String), StoreError> {
    match requested {
        Some(rid) => roots
            .iter()
            .find(|(id, _)| id == rid)
            .cloned()
            .ok_or_else(|| StoreError::Missing(format!("library root {rid}"))),
        None if roots.len() == 1 => Ok(roots[0].clone()),
        None if roots.is_empty() => Err(StoreError::Missing("library has no roots".into())),
        None => Err(StoreError::Invalid(
            "ambiguous_root: library has multiple roots; root_id is required".into(),
        )),
    }
}

type TransitionFileRow = (
    LibraryFile,
    Option<i64>,
    Option<String>,
    Option<PendingStrmPhase>,
);

fn query_file_at(
    conn: &rusqlite::Connection,
    library_id: &str,
    path: &Path,
) -> Result<Option<TransitionFileRow>, StoreError> {
    let sql = format!(
        "SELECT {LIBRARY_FILE_COLUMNS},
                f.strm_from_revision,
                f.strm_from_source_version,
                p.phase AS pending_phase
         FROM library_files f
         LEFT JOIN pending_strm_transitions p ON p.file_id = f.file_id
         WHERE f.library_id = ?1 AND f.path_key = norm_path_key(?2)"
    );
    let path_str = path.to_string_lossy();
    Ok(conn
        .query_row(&sql, params![library_id, path_str], |row| {
            let file = map_library_file(row)?;
            let strm_from_revision: Option<i64> = row.get("strm_from_revision")?;
            let strm_from_source_version: Option<String> = row.get("strm_from_source_version")?;
            let pending_phase: Option<String> = row.get("pending_phase")?;
            let pending_phase = pending_phase
                .as_deref()
                .map(PendingStrmPhase::from_db)
                .transpose()?;
            Ok((
                file,
                strm_from_revision,
                strm_from_source_version,
                pending_phase,
            ))
        })
        .optional()?)
}

fn ensure_strm_within_root(
    tx: &rusqlite::Connection,
    root_id: &str,
    library_id: &str,
    strm_path: &Path,
) -> Result<(), StoreError> {
    let root_display: String = tx
        .query_row(
            "SELECT display_path FROM library_roots WHERE root_id = ?1 AND library_id = ?2",
            params![root_id, library_id],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| StoreError::Invalid(format!("root {root_id} missing")))?;
    let canonical_root = crate::path_key::canonical_recorded_key(tx, &root_display);
    let canonical_strm = crate::path_key::canonical_recorded_key(tx, &strm_path.to_string_lossy());
    if !Path::new(&canonical_strm).starts_with(Path::new(&canonical_root)) {
        return Err(StoreError::Protected(format!(
            "{} is outside library root",
            strm_path.display()
        )));
    }
    Ok(())
}
