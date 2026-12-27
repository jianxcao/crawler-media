use std::path::{Path, PathBuf};

use domain::{EntityScope, Media};

use super::sidecar_scope::{SidecarScope, atomic_write_sidecar};
use super::targets;
use super::work::{
    adopt_tmdb_metadata, fetch_tmdb_metadata, nfo_from_tmdb, preferred_language,
    record_scraped_display,
};
use crate::scrape_store::ScrapeStoreExt;

mod episodes;
use episodes::{
    adopt_tmdb_season, build_season_artworks, process_series_episodes, write_tvshow_and_season_nfos,
};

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
    show_root: &Path,
    coverages: &[domain::FileCoverage],
    overwrite_stills: bool,
) {
    let mut by_root: std::collections::BTreeMap<(String, String), Vec<domain::FileCoverage>> =
        std::collections::BTreeMap::new();
    for cov in coverages {
        by_root
            .entry((cov.file.library_id.to_string(), cov.file.root_id.clone()))
            .or_default()
            .push(cov.clone());
    }
    for ((lib_id, root_id), rows) in by_root {
        let Ok(scope) = SidecarScope::capture(state, &lib_id, &root_id) else {
            continue;
        };
        scrape_tv_sidecars_with_scope(state, media, show_root, &rows, overwrite_stills, &scope);
    }
}

pub(crate) fn scrape_tv_sidecars_with_scope(
    state: &crate::management::ApiState,
    media: &Media,
    _show_root: &Path,
    coverages: &[domain::FileCoverage],
    overwrite_stills: bool,
    scope: &SidecarScope,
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
            scope,
        );

        if mirror_thumbs {
            scrape_tv_stills(
                state,
                matched_episodes,
                &still_size,
                overwrite_stills,
                scope,
            );
        }

        if mirror_images && let Some(ref api_key) = fanart_api_key {
            scrape_tv_fanart(
                state,
                media,
                &effective_root,
                &group_rows,
                api_key,
                &fanart_lang,
                scope,
            );
        }
    }
    tracing::info!(media = %media.title, "完成电视剧刮削与附属文件处理");
}

struct ScopedArtworkFetch<'a> {
    state: &'a crate::management::ApiState,
    scope: &'a SidecarScope,
    fetch: &'a dyn crate::poster_fetch::PosterFetch,
}

impl crate::poster_fetch::PosterFetch for ScopedArtworkFetch<'_> {
    fn get(&self, url: &str) -> Result<Vec<u8>, String> {
        self.scope.admit(self.state)?;
        let bytes = self.fetch.get(url)?;
        self.scope.admit(self.state)?;
        Ok(bytes)
    }

    fn get_fanart(&self, url: &str) -> Result<Vec<u8>, String> {
        self.scope.admit(self.state)?;
        let bytes = self.fetch.get_fanart(url)?;
        self.scope.admit(self.state)?;
        Ok(bytes)
    }

    fn write(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        atomic_write_sidecar(self.state, self.scope, path, bytes).map_err(std::io::Error::other)
    }
}

#[allow(clippy::too_many_arguments)]
fn scrape_tv_episodes_and_nfos(
    state: &crate::management::ApiState,
    media: &Media,
    tmdb_id: &str,
    show_root: &Path,
    rows: &[domain::FileCoverage],
    mirror_nfo: bool,
    refresh_mode: bool,
    scope: &SidecarScope,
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

    let owned_seasons: std::collections::BTreeSet<u32> = rows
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
    let season_artworks = build_season_artworks(tv_seasons, &owned_seasons);
    let lease = state
        .acquire_path_work(show_root, media.kind)
        .ok()
        .flatten();
    if mirror_nfo {
        write_tvshow_and_season_nfos(
            state,
            media,
            show_root,
            rows,
            &show_nfo,
            seasons_ok,
            &season_artworks,
            scope,
        );
    }
    process_series_episodes(
        state,
        media,
        tmdb_id,
        rows,
        &preferred_lang,
        captured,
        lease.as_ref(),
        mirror_nfo,
        scope,
    )
}

fn scrape_tv_stills(
    state: &crate::management::ApiState,
    matched_episodes: Vec<(PathBuf, Option<String>)>,
    still_size: &str,
    overwrite_stills: bool,
    scope: &SidecarScope,
) {
    scrape_tv_stills_with(
        state,
        matched_episodes,
        still_size,
        overwrite_stills,
        Some(scope),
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
    explicit_scope: Option<&SidecarScope>,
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
        let scope = match explicit_scope {
            Some(s) => s.clone(),
            None => match SidecarScope::capture_for_video(state, &ep_path) {
                Ok(s) => s,
                Err(_) => continue,
            },
        };
        let still_dest = crate::episode_still::path(&ep_path);
        if scope.validate_target(&still_dest).is_err() {
            continue;
        }
        let fetch = ScopedArtworkFetch {
            state,
            scope: &scope,
            fetch: state.poster_fetch.as_ref(),
        };
        let ok = crate::fanart_artwork::mirror_episode_still_opts(
            &fetch,
            &ep_path,
            still_path.as_deref(),
            still_size,
            overwrite_stills,
        );
        if scope.admit(state).is_err() {
            continue;
        }
        if !ok
            && targets::video_present(&ep_path)
            && is_allowed(&ep_path)
            && crate::episode_still::existing(&ep_path).is_none()
            && scope.validate_target(&still_dest).is_ok()
            && let Err(err) = extract(&ep_path, 60_000, &still_dest)
        {
            tracing::warn!(error = %err, path = %ep_path.display(), "ffmpeg 抽取剧照失败");
        }
        if let Some(existing_still) = crate::episode_still::existing(&ep_path) {
            crate::poster_fetch::record_still(state, &ep_path, &existing_still);
        }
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
        let tv_dir = tmp.path().join("tv");
        std::fs::create_dir_all(&tv_dir).unwrap();
        let video = tv_dir.join("S01E01.mkv");
        std::fs::write(&video, b"video").unwrap();
        let called = AtomicBool::new(false);
        let store = crate::Store::open(tmp.path().join("data")).unwrap();
        let lib = store
            .create_library(
                domain::MediaKind::Tv,
                "TV",
                &[tv_dir.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        let root_id = store
            .list_library_roots()
            .unwrap()
            .into_iter()
            .find(|r| r.library_id == lib.id)
            .unwrap()
            .id;
        let state = crate::management::ApiState::new(
            store,
            "test-token".into(),
            indexer::RegistrySnapshot::builtin().unwrap(),
            Arc::new(EmptyFetcher),
            Arc::new(downloader::MemoryDownloader::new(tmp.path().join("stage"))),
        )
        .unwrap()
        .with_poster_fetch(Arc::new(RenameFetch {
            video: video.clone(),
        }));
        let scope = SidecarScope::capture(&state, &lib.id, &root_id).unwrap();
        scrape_tv_stills_with(
            &state,
            vec![(video.clone(), Some("/ep1.jpg".into()))],
            "w300",
            false,
            Some(&scope),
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
    scope: &SidecarScope,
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

    let fetch = ScopedArtworkFetch {
        state,
        scope,
        fetch: state.poster_fetch.as_ref(),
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
