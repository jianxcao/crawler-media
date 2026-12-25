//! Coverage checks executed on the already owned Subscribe writer.
use domain::{Coverage, Subscribe, SubscribeId};
use rusqlite::{Connection, OptionalExtension, params};

use crate::StoreError;

pub(crate) fn ensure_library_open(
    conn: &Connection,
    library: Option<domain::LibraryId>,
) -> Result<(), StoreError> {
    if let Some(library) = library {
        let closed: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM subscribe_library_fences WHERE library_id=?1)",
            [library.to_string()],
            |row| row.get(0),
        )?;
        if closed {
            tracing::warn!(library_id = %library, "Subscribe binding rejected after Library removal");
            return Err(StoreError::Conflict(format!(
                "Library {library} 已删除，无法绑定 Subscribe"
            )));
        }
    }
    Ok(())
}

pub(crate) fn ensure_nonoverlapping(
    conn: &Connection,
    candidate: &Subscribe,
) -> Result<(), StoreError> {
    let (kind, season, first, last) = match candidate.coverage {
        Coverage::Movie => ("movie", None, None, None),
        Coverage::Tv {
            season,
            episode_from,
            episode_to,
        } => (
            "tv",
            Some(i64::from(season)),
            Some(i64::from(episode_from)),
            episode_to.map(i64::from),
        ),
    };
    let overlap: Option<String> = conn
        .query_row(
            "SELECT id FROM subscribes
         WHERE media_id = ?1 AND library_id IS ?2 AND id != ?3
           AND coverage_kind = ?4
           AND (?4 = 'movie' OR
                (season = ?5 AND (?7 IS NULL OR episode_from <= ?7)
                 AND (episode_to IS NULL OR episode_to >= ?6)))
         ORDER BY id LIMIT 1",
            params![
                candidate.media_id.to_string(),
                candidate.library_id.map(|id| id.to_string()),
                candidate.id.to_string(),
                kind,
                season,
                first,
                last
            ],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(id) = overlap {
        return Err(StoreError::SubscribeOverlap {
            subscribe_id: id.parse::<SubscribeId>()?,
        });
    }
    Ok(())
}

pub(crate) fn insert_row(
    subscribe_conn: &Connection,
    subscribe: &Subscribe,
    generation: &str,
    epoch: i64,
    auto_next_season: bool,
) -> Result<(), StoreError> {
    ensure_library_open(subscribe_conn, subscribe.library_id)?;
    let (coverage_kind, season, episode_from, episode_to) = match &subscribe.coverage {
        Coverage::Movie => ("movie", None, None, None),
        Coverage::Tv {
            season,
            episode_from,
            episode_to,
        } => (
            "tv",
            Some(*season as i64),
            Some(*episode_from as i64),
            episode_to.map(|v| v as i64),
        ),
    };
    let timestamp = crate::time::unix_now_ms()?;
    subscribe_conn.execute(
            "INSERT INTO subscribes (
                id, user_id, media_id, coverage_kind, season, episode_from, episode_to,
                fetch_mode, filter_id, wash_cut, wash_cut_filter_id, full_season_pack, downloader_id,
                tracking_state, follow_future, search_interval_secs, keep_old_versions, library_id, created_at, updated_at, jobs_sync_generation, lifecycle_epoch, auto_next_season
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23)",
            params![
                subscribe.id.to_string(),
                subscribe.user_id.to_string(),
                subscribe.media_id.to_string(),
                coverage_kind,
                season,
                episode_from,
                episode_to,
                subscribe.fetch_mode.as_str(),
                subscribe.filter_id.to_string(),
                subscribe.wash_cut as i64,
                subscribe.wash_cut_filter_id.map(|id| id.to_string()),
                subscribe.full_season_pack as i64,
                subscribe.downloader_id.map(|id| id.to_string()),
                subscribe.tracking_state,
                subscribe.follow_future as i64,
                subscribe.search_interval_secs as i64,
                subscribe.keep_old_versions as i64,
                subscribe.library_id.map(|id| id.to_string()),
                timestamp,
                timestamp,
                generation, epoch, auto_next_season,
            ],
        )?;
    crate::subscribe_coverage_rechecks::refresh_coverage_due_in_tx(
        subscribe_conn,
        subscribe.id,
        timestamp,
    )?;
    Ok(())
}
