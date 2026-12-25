//! Unified `catalog_refresh` job runner and immediate intake refresh helpers.
//!
//! - `JobScope::Global`: refreshes recently added Library items, active ongoing
//!   TV series, and active Subscribes (force-bypassing cache, abandoning on
//!   upstream failure without touching existing cache/DB/NFO/artwork).
//! - `JobScope::Media(id)`: one-shot refresh enqueued when a Subscribe is
//!   created (uses normal cache, updates Media identity and adopted metadata).
//! - [`refresh_intake_media`]: immediate post-intake refresh for newly placed
//!   or scanned files whose Media already carries a `tmdb_id`.

use std::str::FromStr;

use domain::{Media, MediaId, MediaKind};
use jobs::{Job, JobScope};

use crate::management::ApiState;
use crate::scrape_store::ScrapeStoreExt;

mod global;
mod intake;

pub(crate) use intake::refresh_intake_media;

pub fn run(state: &ApiState, job: &Job) -> Result<(), String> {
    match job.scope {
        JobScope::Global => global::run_global_refresh(state),
        JobScope::Media(media_id) => run_single_media(state, media_id),
        _ => {
            let media_id = payload_media_id(&job.payload)?;
            run_single_media(state, media_id)
        }
    }
}

pub(super) fn refresh_media_identity_and_work(
    state: &ApiState,
    media_id: MediaId,
) -> Result<Option<Media>, String> {
    let (stored, target, rev) = {
        let store = state.store.as_ref();
        let Some(stored) = store.get_media(media_id).map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        let target = store
            .media_refresh_alias(media_id, "tmdb")
            .map_err(|e| e.to_string())?;
        let rev = store
            .media_revision(media_id)
            .map_err(|e| e.to_string())?
            .unwrap_or(0);
        (stored, target, rev)
    };
    let Some(refresh_target) = target.or_else(|| {
        stored.tmdb_id.clone().map(|ext_id| domain::MediaAlias {
            source: "tmdb".into(),
            kind: stored.kind,
            external_id: ext_id,
        })
    }) else {
        return Ok(None);
    };
    let tmdb_id = refresh_target.external_id;
    tracing::debug!(media = %stored.title, tmdb_id = %tmdb_id, "刷新目录元数据");
    let Some(fresh) = state.catalog.details(stored.kind, &tmdb_id).map_err(|e| {
        tracing::error!(media = %stored.title, tmdb_id = %tmdb_id, error = %e, "从目录拉取最新元数据失败");
        e.to_string()
    })?
    else {
        tracing::warn!(media = %stored.title, tmdb_id = %tmdb_id, "目录未返回详情");
        return Ok(None);
    };
    let mut updated = apply_details(stored, fresh);
    // Keep the selected refresh target visible on `updated.tmdb_id` for downstream callers.
    if updated.tmdb_id.is_none() {
        updated.tmdb_id = Some(tmdb_id);
    }
    tracing::info!(media = %updated.title, "已从目录更新媒体元数据");
    state
        .store
        .as_ref()
        .update_media_identity(rev, &updated)
        .map_err(|e| e.to_string())?;

    let meta_service =
        crate::metadata_service::MetadataService::new(std::sync::Arc::new(state.clone()));
    if let Err(e) = meta_service.refresh_media_metadata(&updated) {
        tracing::warn!(media = %updated.title, error = %e, "刷新采纳元数据失败");
    }

    Ok(Some(updated))
}

fn run_single_media(state: &ApiState, media_id: MediaId) -> Result<(), String> {
    let Some(updated) = refresh_media_identity_and_work(state, media_id)? else {
        return Ok(());
    };
    if updated.kind != MediaKind::Video {
        let has_files = !state
            .store
            .as_ref()
            .file_coverage_for_media(media_id)
            .unwrap_or_default()
            .is_empty();
        if has_files {
            let (mirror_images, mirror_nfo) = mirror_flags(state);
            global::refresh_library_sidecars(state, &updated, mirror_images, mirror_nfo, false);
        }
    }
    Ok(())
}

pub(super) fn mirror_flags(state: &ApiState) -> (bool, bool) {
    state
        .store
        .as_ref()
        .get_scrape_config()
        .ok()
        .map(|c| (c.effective.mirror_images, c.effective.mirror_nfo))
        .unwrap_or((true, true))
}

pub(super) fn refresh_movie_sidecars(
    state: &ApiState,
    media: &Media,
    path: &std::path::Path,
    mirror_images: bool,
    mirror_nfo: bool,
    force_overwrite_artwork: bool,
) {
    let Some(tmdb_id) = media.tmdb_id.as_deref() else {
        return;
    };
    let metadata = match crate::scrape_metadata::fetch_tmdb_metadata(state, media.kind, tmdb_id) {
        Ok(Some(meta)) => meta,
        Ok(None) => {
            tracing::debug!(%tmdb_id, media_id = %media.id, "电影目录元数据为空，跳过覆写");
            return;
        }
        Err(error) => {
            tracing::warn!(%error, %tmdb_id, media_id = %media.id, "拉取电影元数据失败，保留现有 NFO 与图片");
            return;
        }
    };
    let nfo = crate::scrape_metadata::nfo_from_tmdb(media, &metadata);
    crate::scrape_metadata::adopt_tmdb_metadata(state, media, tmdb_id, domain::EntityScope::Work);
    crate::scrape_metadata::record_scraped_display_meta(state, media.id, &metadata, &nfo);
    if mirror_nfo {
        match crate::scrape_metadata::export::begin_sidecar_export(
            state,
            media,
            path,
            domain::EntityScope::Work,
        ) {
            Ok(crate::scrape_metadata::export::ExportPreparation::Ledgered(request)) => {
                crate::scrape_metadata::export::finish_sidecar_export(state, request);
            }
            Ok(crate::scrape_metadata::export::ExportPreparation::NotLedgered) => {
                tracing::debug!(media_id = %media.id, path = %path.display(), "未入台账的电影不导出 NFO");
            }
            Err(_) => {}
        }
    }
    if mirror_images {
        if force_overwrite_artwork {
            let _ = crate::poster_fetch::refresh_poster_from_catalog(state, media, path);
            let _ = crate::poster_fetch::force_attach_backdrop(state, media, path);
        } else {
            let _ = crate::poster_fetch::attach_poster_outcome_if_missing(state, media, path);
            let _ = crate::poster_fetch::attach_backdrop_outcome(state, media, path);
        }
        if let Some(movie_root) = path.parent() {
            crate::scrape_metadata::scrape_movie_fanart(state, media, movie_root);
        }
    }
}

fn apply_details(stored: Media, fresh: Media) -> Media {
    Media {
        id: stored.id,
        kind: stored.kind,
        title: if fresh.title.is_empty() {
            stored.title
        } else {
            fresh.title
        },
        year: fresh.year.or(stored.year),
        original_title: fresh.original_title.or(stored.original_title),
        aliases: if fresh.aliases.is_empty() {
            stored.aliases
        } else {
            fresh.aliases
        },
        tmdb_id: fresh.tmdb_id.or(stored.tmdb_id),
        douban_id: fresh.douban_id.or(stored.douban_id),
        tvdb_id: fresh.tvdb_id.or(stored.tvdb_id),
        bangumi_id: fresh.bangumi_id.or(stored.bangumi_id),
        anilist_id: fresh.anilist_id.or(stored.anilist_id),
    }
}

fn payload_media_id(payload: &str) -> Result<MediaId, String> {
    let value: serde_json::Value = serde_json::from_str(payload).map_err(|e| e.to_string())?;
    let raw = value
        .get("media_id")
        .and_then(|id| id.as_str())
        .ok_or("catalog_refresh payload missing media_id")?;
    MediaId::from_str(raw).map_err(|e| e.to_string())
}
