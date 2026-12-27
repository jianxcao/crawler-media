//! Unified TV season/episode metadata adoption, optional NFO mirroring, and still collection.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use domain::{EntityScope, Media, MetadataAdoption, MetadataPreferences};

use super::super::targets;
use super::super::work::write_nfo;
use super::{file_nfo_episode, nfo_from_episode};
use crate::management::ApiState;

pub(super) fn adopt_tmdb_episode(
    state: &ApiState,
    media: &Media,
    tmdb_id: &str,
    season: u32,
    episode_number: u32,
    episode: &media::EpisodeMeta,
    locale: &str,
    expected_revision: i64,
) {
    let preferences = MetadataPreferences {
        language_priority: vec![locale.to_string()],
        cert_country_priority: Vec::new(),
    };
    let mut payload = serde_json::Map::new();
    if let Some(value) = &episode.name {
        payload.insert("title".into(), value.clone().into());
    }
    if let Some(value) = &episode.overview {
        payload.insert("overview".into(), value.clone().into());
    }
    if let Some(value) = &episode.air_date {
        payload.insert("air_date".into(), value.clone().into());
    }
    if let Some(value) = episode.runtime_minutes {
        payload.insert("runtime".into(), value.into());
    }
    if let Some(value) = episode
        .rating
        .as_deref()
        .and_then(|value| value.parse::<f64>().ok())
    {
        payload.insert("vote_average".into(), value.into());
    }
    if let Some(value) = episode.vote_count {
        payload.insert("vote_count".into(), value.into());
    }
    if let Some(value) = &episode.still_path {
        payload.insert("still_path".into(), value.clone().into());
    }
    let scope = EntityScope::Episode {
        season,
        episode: episode_number,
    };
    let normalized = match media::normalize_metadata(
        "tmdb",
        scope,
        &serde_json::Value::Object(payload).to_string(),
        &preferences,
    ) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(%error, media_id=%media.id, season, episode_number, "episode metadata normalization failed");
            return;
        }
    };
    let fetched_at = crate::job_loop::unix_now() * 1000;
    let adoption = MetadataAdoption {
        media_id: media.id,
        scope,
        locale: locale.to_string(),
        source: "tmdb".into(),
        provider_entity_id: format!("{tmdb_id}:{season}:{episode_number}"),
        provider_work_id: tmdb_id.to_string(),
        fetched_at,
        normalized,
        expected_revision: Some(expected_revision),
        preferences,
    };
    if let Err(error) = state.store.as_ref().adopt_metadata(&adoption, fetched_at) {
        tracing::warn!(%error, media_id=%media.id, season, episode_number, "episode metadata adoption failed");
    }
}

pub(super) fn adopt_tmdb_season(
    state: &ApiState,
    media: &Media,
    tmdb_id: &str,
    season: &media::TvSeason,
    locale: &str,
    expected_revision: i64,
) {
    let preferences = MetadataPreferences {
        language_priority: vec![locale.to_string()],
        cert_country_priority: Vec::new(),
    };
    let mut payload = serde_json::Map::new();
    payload.insert("name".into(), season.name.clone().into());
    if let Some(value) = &season.overview {
        payload.insert("overview".into(), value.clone().into());
    }
    if let Some(value) = &season.air_date {
        payload.insert("air_date".into(), value.clone().into());
    }
    if let Some(value) = season.episode_count {
        payload.insert("episode_count".into(), value.into());
    }
    if let Some(value) = &season.poster_path {
        payload.insert("poster_path".into(), value.clone().into());
    }
    let scope = EntityScope::Season(season.season_number);
    let normalized = match media::normalize_metadata(
        "tmdb",
        scope,
        &serde_json::Value::Object(payload).to_string(),
        &preferences,
    ) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(%error, media_id=%media.id, season=season.season_number, "season metadata normalization failed");
            return;
        }
    };
    let fetched_at = crate::job_loop::unix_now() * 1000;
    let adoption = MetadataAdoption {
        media_id: media.id,
        scope,
        locale: locale.to_string(),
        source: "tmdb".into(),
        provider_entity_id: format!("{tmdb_id}:{}", season.season_number),
        provider_work_id: tmdb_id.to_string(),
        fetched_at,
        normalized,
        expected_revision: Some(expected_revision),
        preferences,
    };
    if let Err(error) = state.store.as_ref().adopt_metadata(&adoption, fetched_at) {
        tracing::warn!(%error, media_id=%media.id, season=season.season_number, "season metadata adoption failed");
    }
}

pub(super) fn season_episodes(
    catalog: &dyn crate::catalog::Catalog,
    tmdb_id: &str,
    season: u32,
    language: &str,
) -> Option<Vec<media::EpisodeMeta>> {
    let episodes = match catalog.season_details_lang(tmdb_id, season, language) {
        Ok(episodes) if !episodes.is_empty() => episodes,
        Ok(_) => match catalog.season_details(tmdb_id, season) {
            Ok(episodes) => episodes,
            Err(error) => {
                tracing::warn!(%error, tmdb_id, season, "failed to scrape TV season episode metadata");
                return None;
            }
        },
        Err(error) => {
            tracing::warn!(%error, tmdb_id, season, "failed to scrape TV season episode metadata");
            return None;
        }
    };
    Some(episodes)
}

fn owned_seasons(rows: &[domain::FileCoverage]) -> BTreeSet<u32> {
    rows.iter()
        .flat_map(|row| row.units.iter())
        .filter_map(|unit| unit.episode_coordinates())
        .map(|(season, _)| season)
        .collect()
}

fn resolve_episode_still(
    catalog: &dyn crate::catalog::Catalog,
    tmdb_id: &str,
    season: u32,
    episode_number: u32,
    episode: Option<&media::EpisodeMeta>,
) -> Option<String> {
    episode.and_then(|ep| ep.still_path.clone()).or_else(|| {
        catalog
            .episode_stills(tmdb_id, season, episode_number)
            .ok()?
            .into_iter()
            .next()
    })
}

/// Traverse every owned episode unit once: always adopt TMDB episode metadata into
/// SQLite when `expected_revision` is available, write episode `.nfo` only when
/// `mirror_nfo` is true and the unit is the file's primary episode, and return
/// collected `(video_path, still_path)` pairs for still mirroring.
#[allow(clippy::too_many_arguments)]
pub(super) fn process_series_episodes(
    state: &ApiState,
    media: &Media,
    tmdb_id: &str,
    rows: &[domain::FileCoverage],
    language: &str,
    expected_revision: Option<i64>,
    lease: Option<&crate::library_lifecycle::LibraryWorkLease>,
    mirror_nfo: bool,
    scope: &super::super::sidecar_scope::SidecarScope,
) -> Vec<(PathBuf, Option<String>)> {
    let catalog = state.catalog.as_ref();
    let seasons = owned_seasons(rows);
    let mut matched_episodes = Vec::new();
    for season in seasons {
        let fetched = season_episodes(catalog, tmdb_id, season, language);
        for row in rows {
            for unit in &row.units {
                let Some((unit_season, episode_number)) = unit.episode_coordinates() else {
                    continue;
                };
                if unit_season != season {
                    continue;
                }
                if lease.is_some_and(|l| l.control().is_cancelled()) {
                    return matched_episodes;
                }
                if !targets::video_present(&row.file.path) {
                    continue;
                }
                let episode = fetched
                    .as_deref()
                    .and_then(|list| list.iter().find(|ep| ep.episode_number == episode_number))
                    .cloned();
                let still_path = resolve_episode_still(
                    catalog,
                    tmdb_id,
                    season,
                    episode_number,
                    episode.as_ref(),
                );
                if let Some(ep) = episode {
                    if let Some(rev) = expected_revision {
                        adopt_tmdb_episode(
                            state,
                            media,
                            tmdb_id,
                            season,
                            episode_number,
                            &ep,
                            language,
                            rev,
                        );
                    }
                    let writes_file_nfo = mirror_nfo
                        && file_nfo_episode(&row.units) == Some((unit_season, episode_number));
                    if writes_file_nfo {
                        let path = row.file.path.with_extension("nfo");
                        if scope.validate_target(&path).is_ok() && scope.admit(state).is_ok() {
                            let episode_coverage = domain::FileCoverage {
                                path_key: String::new(),
                                file: row.file.clone(),
                                units: vec![*unit],
                            };
                            if let Ok(lib_lease) = state.acquire_library_work(&scope.library_id) {
                                let _ = lib_lease.publish(|| {
                                    scope.admit(state)?;
                                    scope.validate_target(&path)?;
                                    Ok(write_nfo(
                                        &path,
                                        media,
                                        &nfo_from_episode(&episode_coverage, ep),
                                    ))
                                });
                            }
                        }
                    }
                }
                matched_episodes.push((row.file.path.clone(), still_path));
            }
        }
    }
    matched_episodes
}

pub(super) fn build_season_artworks(
    tv_seasons: Vec<media::TvSeason>,
    owned: &BTreeSet<u32>,
) -> Vec<crate::fanart_artwork::SeasonArtwork> {
    tv_seasons
        .into_iter()
        .filter(|s| owned.contains(&s.season_number))
        .map(|s| crate::fanart_artwork::SeasonArtwork {
            number: s.season_number,
            name: Some(s.name),
            overview: s.overview,
            air_date: s.air_date,
            poster_url: s
                .poster_path
                .as_deref()
                .filter(|p| p.starts_with('/'))
                .map(|p| format!("https://image.tmdb.org/t/p/w780{p}")),
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn write_tvshow_and_season_nfos(
    state: &ApiState,
    media: &Media,
    show_root: &Path,
    rows: &[domain::FileCoverage],
    show_metadata: &library::NfoMeta,
    seasons_ok: bool,
    season_artworks: &[crate::fanart_artwork::SeasonArtwork],
    scope: &super::super::sidecar_scope::SidecarScope,
) {
    let target = show_root.join("tvshow.nfo");
    if scope.validate_target(&target).is_ok()
        && let Ok(lease) = state.acquire_library_work(&scope.library_id)
    {
        let _ = lease.publish(|| {
            scope.admit(state)?;
            scope.validate_target(&target)?;
            Ok(write_nfo(&target, media, show_metadata))
        });
    }
    if seasons_ok
        && scope.validate_target(show_root).is_ok()
        && let Ok(lease) = state.acquire_library_work(&scope.library_id)
    {
        let _ = lease.publish(|| {
            scope.admit(state)?;
            scope.validate_target(show_root)?;
            crate::fanart_artwork::write_season_nfos(show_root, rows, season_artworks);
            Ok(())
        });
    }
}
