use domain::{EntityScope, MetadataAdoption, MetadataPreferences};

use crate::scrape_store::ScrapeStoreExt;
use domain::Media;
use std::path::{Path, PathBuf};

use super::targets;
use super::work::{
    LeasedArtworkFetch, adopt_tmdb_metadata, fetch_tmdb_metadata, nfo_from_tmdb,
    preferred_language, record_scraped_display, write_nfo,
};

fn adopt_tmdb_episode(
    state: &crate::management::ApiState,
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

fn adopt_tmdb_season(
    state: &crate::management::ApiState,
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

pub(crate) fn write_series_nfos(
    state: &crate::management::ApiState,
    media: &Media,
    tmdb_id: &str,
    show_root: &Path,
    coverages: &[domain::FileCoverage],
    show_metadata: &library::NfoMeta,
    language: &str,
) -> Vec<(PathBuf, Option<String>)> {
    let target = show_root.join("tvshow.nfo");
    let lease = match state.acquire_path_work(&target, media.kind) {
        Ok(Some(lease)) => lease,
        _ => return Vec::new(),
    };
    // Published ownership is the row's explicit Library: the NFO goes beside the
    // files this Library recorded, nothing path-guessed. No Store read is needed.
    let rows: Vec<_> = coverages
        .iter()
        .filter(|coverage| {
            coverage.file.library_id.to_string() == lease.library_id()
                && super::show_root(&coverage.file.path, coverage) == show_root
        })
        .cloned()
        .collect();
    let catalog = state.catalog.as_ref();
    let Ok(captured) = crate::metadata_service::capture_metadata_revision(state, media.id) else {
        return Vec::new();
    };
    if lease
        .publish(|| Ok(write_nfo(&target, media, show_metadata)))
        .is_err()
    {
        return Vec::new();
    }
    let mut matched_episodes = Vec::new();
    let seasons = rows
        .iter()
        .flat_map(|coverage| coverage.units.iter())
        .filter_map(|unit| unit.episode_coordinates())
        .map(|(season, _)| season)
        .collect::<std::collections::BTreeSet<_>>();
    for season in seasons {
        let Some(episodes) = season_episodes(catalog, tmdb_id, season, language) else {
            continue;
        };
        for row in &rows {
            for unit in &row.units {
                let Some((unit_season, episode_number)) = unit.episode_coordinates() else {
                    continue;
                };
                if unit_season != season {
                    continue;
                }
                if lease.control().is_cancelled() {
                    return matched_episodes;
                }
                if !targets::video_present(&row.file.path) {
                    continue;
                }
                let Some(episode) = episodes
                    .iter()
                    .find(|episode| episode.episode_number == episode_number)
                    .cloned()
                else {
                    continue;
                };
                // One file has one sidecar: it describes the file's first
                // episode. Later units of a multi-episode file still adopt
                // their metadata but must not overwrite that NFO.
                let writes_file_nfo =
                    file_nfo_episode(&row.units) == Some((unit_season, episode_number));
                let path = row.file.path.with_extension("nfo");
                let mut still_path = episode.still_path.clone();
                if still_path.is_none()
                    && let Ok(stills) = catalog.episode_stills(tmdb_id, season, episode_number)
                {
                    still_path = stills.into_iter().next();
                }
                adopt_tmdb_episode(
                    state,
                    media,
                    tmdb_id,
                    season,
                    episode_number,
                    &episode,
                    language,
                    captured,
                );
                let episode_coverage = domain::FileCoverage {
                    path_key: String::new(),
                    file: row.file.clone(),
                    units: vec![*unit],
                };
                if writes_file_nfo
                    && lease
                        .publish(|| {
                            Ok(write_nfo(
                                &path,
                                media,
                                &nfo_from_episode(&episode_coverage, episode),
                            ))
                        })
                        .is_err()
                {
                    return matched_episodes;
                }
                matched_episodes.push((row.file.path.clone(), still_path));
            }
        }
    }
    matched_episodes
}

/// Episode a file's own `.nfo` describes: its first episode unit.
fn file_nfo_episode(units: &[domain::UnitKey]) -> Option<(u32, u32)> {
    units.iter().find_map(|unit| unit.episode_coordinates())
}

#[cfg(test)]
mod file_nfo_tests {
    use super::file_nfo_episode;
    use domain::UnitKey;

    #[test]
    fn multi_episode_file_nfo_describes_its_first_episode() {
        let units = [
            UnitKey::new(1, 90),
            UnitKey::new(1, 91),
            UnitKey::new(1, 200),
        ];
        assert_eq!(file_nfo_episode(&units), Some((1, 90)));
        assert_eq!(file_nfo_episode(&[UnitKey::WHOLE]), None);
    }
}

pub(crate) fn nfo_from_episode(
    coverage: &domain::FileCoverage,
    episode: media::EpisodeMeta,
) -> library::NfoMeta {
    let coordinates = coverage
        .units
        .iter()
        .find_map(|unit| unit.episode_coordinates());
    library::NfoMeta {
        title: episode.name,
        plot: episode.overview,
        runtime_minutes: episode.runtime_minutes.map(|value| value.to_string()),
        rating: episode.rating,
        vote_count: episode.vote_count,
        aired: episode.air_date,
        season: coordinates.map(|(season, _)| season),
        episode: coordinates.map(|(_, episode)| episode),
        thumb: episode
            .still_path
            .map(|path| format!("https://image.tmdb.org/t/p/w300{path}")),
        ..Default::default()
    }
}

pub(super) struct PosterFetchCatalogGet<'a> {
    pub(super) fetch: &'a dyn crate::poster_fetch::PosterFetch,
}

impl media::CatalogGet for PosterFetchCatalogGet<'_> {
    fn get(&self, path: &str) -> Result<String, media::TmdbError> {
        let bytes = self
            .fetch
            .get_fanart(path)
            .map_err(media::TmdbError::Http)?;
        String::from_utf8(bytes).map_err(|e| media::TmdbError::Parse(e.to_string()))
    }
}

pub(crate) fn scrape_tv_sidecars(
    state: &crate::management::ApiState,
    media: &Media,
    show_root: &Path,
    coverages: &[domain::FileCoverage],
) {
    scrape_tv_sidecars_with_options(state, media, show_root, coverages, false);
}

pub(crate) fn scrape_tv_sidecars_with_options(
    state: &crate::management::ApiState,
    media: &Media,
    _show_root: &Path,
    coverages: &[domain::FileCoverage],
    overwrite_stills: bool,
) {
    let Some(tmdb_id) = media.tmdb_id.as_deref() else {
        return;
    };
    let path_leases: Vec<_> = coverages
        .iter()
        .filter_map(|coverage| {
            state
                .acquire_path_work(&coverage.file.path, media.kind)
                .ok()
                .map(|lease| (coverage.clone(), lease))
        })
        .collect();
    let allowed_rows: Vec<_> = path_leases
        .iter()
        .map(|(coverage, _)| coverage.clone())
        .collect();
    let groups = targets::live_groups(&allowed_rows);
    if groups.is_empty() {
        tracing::debug!(media = %media.title, "没有可用的视频文件，跳过电视剧刮削");
        return;
    }
    tracing::info!(media = %media.title, "开始电视剧刮削与附属文件处理");
    let scrape_config = state.store.as_ref().get_scrape_config().ok();
    let (mirror_nfo, mirror_thumbs, mirror_images, still_size, fanart_api_key, fanart_lang) =
        match scrape_config {
            Some(ref c) => (
                c.effective.mirror_nfo,
                c.effective.mirror_episode_thumbs,
                c.effective.mirror_images,
                c.effective.still_size.clone(),
                c.effective.fanart_api_key.clone(),
                c.effective.fanart_language.clone(),
            ),
            None => (
                true,
                true,
                true,
                "w300".to_string(),
                Some(crate::scrape_config::DEFAULT_FANART_API_KEY.to_string()),
                vec!["zh".into(), "en".into()],
            ),
        };

    for (effective_root, group_rows) in groups {
        let matched_episodes = scrape_tv_episodes_and_nfos(
            state,
            media,
            tmdb_id,
            &effective_root,
            &group_rows,
            mirror_nfo,
            overwrite_stills,
        );

        if mirror_thumbs {
            scrape_tv_stills(state, matched_episodes, &still_size, overwrite_stills);
        }

        if mirror_images && let Some(ref api_key) = fanart_api_key {
            scrape_tv_fanart(
                state,
                media,
                &effective_root,
                &group_rows,
                api_key,
                &fanart_lang,
            );
        }
    }
    tracing::info!(media = %media.title, "完成电视剧刮削与附属文件处理");
}

fn scrape_tv_episodes_and_nfos(
    state: &crate::management::ApiState,
    media: &Media,
    tmdb_id: &str,
    show_root: &Path,
    rows: &[domain::FileCoverage],
    mirror_nfo: bool,
    refresh_mode: bool,
) -> Vec<(PathBuf, Option<String>)> {
    let captured = crate::metadata_service::capture_metadata_revision(state, media.id).ok();
    let tmdb_meta = match fetch_tmdb_metadata(state, media.kind, tmdb_id) {
        Ok(Some(meta)) => Some(meta),
        Ok(None) => {
            if refresh_mode {
                tracing::warn!(media = %media.title, tmdb_id, "刷新模式未获取到 TV 元数据，保留现有 NFO 与剧照");
                return Vec::new();
            }
            None
        }
        Err(error) => {
            if refresh_mode {
                tracing::warn!(%error, media = %media.title, tmdb_id, "刷新模式获取 TV 元数据失败，保留现有 NFO 与剧照");
                return Vec::new();
            }
            None
        }
    };
    if let Some(meta) = &tmdb_meta {
        adopt_tmdb_metadata(state, media, tmdb_id, EntityScope::Work);
        record_scraped_display(state, media.id, meta);
    }
    let show_nfo = tmdb_meta
        .as_ref()
        .map(|meta| nfo_from_tmdb(media, meta))
        .unwrap_or_default();
    let preferred_lang = preferred_language(state);

    let (tv_seasons, seasons_ok) = match state.catalog.tv_seasons(tmdb_id) {
        Ok(s) => (s, true),
        Err(err) => {
            tracing::warn!(tmdb_id, error = %err, "获取 TV 季列表失败");
            (Vec::new(), false)
        }
    };

    let owned_seasons: std::collections::HashSet<u32> = rows
        .iter()
        .flat_map(|row| row.units.iter())
        .filter_map(|unit| unit.episode_coordinates())
        .map(|(season, _)| season)
        .collect();
    for season_meta in &tv_seasons {
        if owned_seasons.contains(&season_meta.season_number)
            && let Some(captured) = captured
        {
            adopt_tmdb_season(
                state,
                media,
                tmdb_id,
                season_meta,
                &preferred_lang,
                captured,
            );
        }
    }
    let season_artworks: Vec<crate::fanart_artwork::SeasonArtwork> = tv_seasons
        .into_iter()
        .filter(|s| owned_seasons.contains(&s.season_number))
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
        .collect();

    if mirror_nfo {
        let mut ep_matches = write_series_nfos(
            state,
            media,
            tmdb_id,
            show_root,
            rows,
            &show_nfo,
            &preferred_lang,
        );
        if seasons_ok && let Ok(lease) = state.acquire_path_work(show_root, media.kind) {
            let write = || {
                crate::fanart_artwork::write_season_nfos(show_root, rows, &season_artworks);
                Ok(())
            };
            let _ = match lease {
                Some(lease) => lease.publish(write),
                None => write(),
            };
        }
        for row in rows {
            let row_path = row.file.path.clone();
            if !ep_matches.iter().any(|(p, _)| p == &row_path) {
                let still_path = row
                    .units
                    .iter()
                    .find_map(|unit| unit.episode_coordinates())
                    .and_then(|(s, e)| {
                        state
                            .catalog
                            .episode_stills(tmdb_id, s, e)
                            .ok()
                            .and_then(|mut v| v.drain(..).next())
                    });
                ep_matches.push((row_path, still_path));
            }
        }
        ep_matches
    } else {
        scrape_tv_episode_stills(state, tmdb_id, rows, &owned_seasons)
    }
}

fn scrape_tv_stills(
    state: &crate::management::ApiState,
    matched_episodes: Vec<(PathBuf, Option<String>)>,
    still_size: &str,
    overwrite_stills: bool,
) {
    scrape_tv_stills_with(
        state,
        matched_episodes,
        still_size,
        overwrite_stills,
        |video, at, target| {
            let lease = state.acquire_path_work(video, domain::MediaKind::Tv)?;
            let control = lease
                .as_ref()
                .map(|lease| lease.control().clone())
                .unwrap_or_default();
            library::extract_frame_controlled(video, at, target, &control)
                .map_err(|error| error.to_string())
        },
    );
}

fn scrape_tv_stills_with(
    state: &crate::management::ApiState,
    matched_episodes: Vec<(PathBuf, Option<String>)>,
    still_size: &str,
    overwrite_stills: bool,
    extract: impl Fn(&Path, i64, &Path) -> Result<(), String>,
) {
    let is_allowed = |path: &Path| -> bool {
        let store = state.store.as_ref();
        if let Ok(libraries) = store.list_libraries() {
            libraries
                .into_iter()
                .filter(|lib| lib.root_paths.iter().any(|r| path.starts_with(r)))
                .max_by_key(|lib| {
                    lib.root_paths
                        .iter()
                        .filter(|r| path.starts_with(r))
                        .map(|r| r.components().count())
                        .max()
                        .unwrap_or(0)
                })
                .map(|lib| lib.generate_thumbnails)
                .unwrap_or(true)
        } else {
            true
        }
    };

    for (ep_path, still_path) in matched_episodes {
        if !targets::video_present(&ep_path) {
            continue;
        }
        let Ok(lease) = state.acquire_path_work(&ep_path, domain::MediaKind::Tv) else {
            continue;
        };
        let fetch = LeasedArtworkFetch {
            fetch: state.poster_fetch.as_ref(),
            lease: lease.as_ref(),
        };
        let ok = crate::fanart_artwork::mirror_episode_still_opts(
            &fetch,
            &ep_path,
            still_path.as_deref(),
            still_size,
            overwrite_stills,
        );
        if lease
            .as_ref()
            .is_some_and(|lease| lease.control().is_cancelled())
        {
            continue;
        }
        if !ok
            && targets::video_present(&ep_path)
            && is_allowed(&ep_path)
            && crate::episode_still::existing(&ep_path).is_none()
        {
            let still_dest = crate::episode_still::path(&ep_path);
            if let Err(err) = extract(&ep_path, 60_000, &still_dest) {
                tracing::warn!(error = %err, path = %ep_path.display(), "ffmpeg 抽取剧照失败");
            }
        }
        crate::poster_fetch::record_discovered_artwork(state, &ep_path);
    }
}

#[cfg(test)]
mod still_fallback_tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct EmptyFetcher;
    impl indexer::Fetcher for EmptyFetcher {
        fn fetch(&self, _: &indexer::FetchRequest) -> Result<String, indexer::IndexerError> {
            Err(indexer::IndexerError::Fetch("unused".into()))
        }
    }

    struct RenameFetch {
        video: PathBuf,
    }
    impl crate::poster_fetch::PosterFetch for RenameFetch {
        fn get(&self, _: &str) -> Result<Vec<u8>, String> {
            let _ = std::fs::remove_file(&self.video);
            Err("download failed after rename".into())
        }
    }

    #[test]
    fn still_fallback_skips_ffmpeg_when_source_vanishes_during_download() {
        let tmp = tempfile::tempdir().unwrap();
        let video = tmp.path().join("S01E01.mkv");
        std::fs::write(&video, b"video").unwrap();
        let called = AtomicBool::new(false);
        let state = crate::management::ApiState::new(
            crate::Store::open(tmp.path().join("data")).unwrap(),
            "test-token".into(),
            indexer::RegistrySnapshot::builtin().unwrap(),
            Arc::new(EmptyFetcher),
            Arc::new(downloader::MemoryDownloader::new(tmp.path().join("stage"))),
        )
        .unwrap()
        .with_poster_fetch(Arc::new(RenameFetch {
            video: video.clone(),
        }));
        scrape_tv_stills_with(
            &state,
            vec![(video.clone(), Some("/ep1.jpg".into()))],
            "w300",
            false,
            |_, _, _| {
                called.store(true, Ordering::SeqCst);
                panic!("ffmpeg must not run after the source disappears");
            },
        );
        assert!(!called.load(Ordering::SeqCst));
        assert!(!video.exists());
    }
}

fn scrape_tv_fanart(
    state: &crate::management::ApiState,
    media: &Media,
    show_root: &Path,
    rows: &[domain::FileCoverage],
    api_key: &str,
    fanart_lang: &[String],
) {
    let Some(tmdb_id) = media.tmdb_id.as_deref() else {
        return;
    };
    let tvdb_id = match media.tvdb_id.clone() {
        Some(id) if !id.is_empty() => Some(id),
        _ => match state.catalog.tvdb_id(tmdb_id) {
            Ok(Some(id)) if !id.is_empty() => {
                let alias = domain::MediaAlias {
                    source: "tvdb".into(),
                    kind: media.kind,
                    external_id: id.clone(),
                };
                let _ = state.store.as_ref().add_media_alias(media.id, &alias);
                Some(id)
            }
            _ => None,
        },
    };

    let Some(tvdb_id) = tvdb_id else {
        tracing::info!(media = %media.title, "缺少 tvdb_id，跳过 Fanart.tv 抓取");
        return;
    };

    let Ok(lease) = state.acquire_path_work(show_root, media.kind) else {
        return;
    };
    let fetch = LeasedArtworkFetch {
        fetch: state.poster_fetch.as_ref(),
        lease: lease.as_ref(),
    };
    let getter = PosterFetchCatalogGet { fetch: &fetch };
    let client = media::fanart::FanartClient::with_cache(getter, state.fanart_cache(), api_key);
    let lang_refs: Vec<&str> = fanart_lang.iter().map(|s| s.as_str()).collect();
    match client.tv(&tvdb_id, &lang_refs) {
        Ok(set) => {
            crate::fanart_artwork::save_fanart_files(&fetch, show_root, rows, &set);
        }
        Err(error) => {
            tracing::warn!(%error, %tvdb_id, "请求 Fanart.tv 失败");
        }
    }
}

fn season_episodes(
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

fn scrape_tv_episode_stills(
    state: &crate::management::ApiState,
    tmdb_id: &str,
    rows: &[domain::FileCoverage],
    owned_seasons: &std::collections::HashSet<u32>,
) -> Vec<(PathBuf, Option<String>)> {
    let mut ep_matches = Vec::new();
    for season in owned_seasons {
        let episodes = state
            .catalog
            .season_details(tmdb_id, *season)
            .unwrap_or_default();
        for row in rows.iter() {
            for unit in &row.units {
                let Some((unit_season, ep_num)) = unit.episode_coordinates() else {
                    continue;
                };
                if unit_season != *season {
                    continue;
                }
                let mut still_path = episodes
                    .iter()
                    .find(|e| e.episode_number == ep_num)
                    .and_then(|ep| ep.still_path.clone());
                if still_path.is_none()
                    && let Ok(stills) = state.catalog.episode_stills(tmdb_id, *season, ep_num)
                {
                    still_path = stills.into_iter().next();
                }
                ep_matches.push((row.file.path.clone(), still_path));
            }
        }
    }
    ep_matches
}
