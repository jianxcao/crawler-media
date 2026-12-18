use std::path::Path;

use domain::{Media, MediaKind};
use serde::Deserialize;

use crate::cache::CatalogCache;
use crate::parse::{self, CatalogHit};

#[derive(Deserialize)]
struct GenreList {
    genres: Vec<Genre>,
}

#[derive(Deserialize)]
struct Genre {
    id: i64,
    name: String,
}

#[derive(Clone, Debug, thiserror::Error)]
pub enum TmdbError {
    #[error("catalog origin deadline elapsed")]
    OriginTimeout,
    #[error("catalog request deadline elapsed")]
    Deadline,
    #[error("catalog request cancelled")]
    Cancelled,
    #[error("not found: {0}")]
    NotFound(String),
    #[error("http: {0}")]
    Http(String),
    #[error("parse: {0}")]
    Parse(String),
    #[error("cache backend: {0}")]
    CacheBackend(String),
    #[error(transparent)]
    Io(std::sync::Arc<std::io::Error>),
    #[error(transparent)]
    Json(std::sync::Arc<serde_json::Error>),
    #[error(transparent)]
    Sqlite(std::sync::Arc<rusqlite::Error>),
    #[error(transparent)]
    CacheDb(std::sync::Arc<crate::response_cache::CacheDbError>),
}

macro_rules! shared_error_from {
    ($error:ty, $variant:ident) => {
        impl From<$error> for TmdbError {
            fn from(error: $error) -> Self {
                Self::$variant(std::sync::Arc::new(error))
            }
        }
    };
}
shared_error_from!(std::io::Error, Io);
shared_error_from!(serde_json::Error, Json);
shared_error_from!(rusqlite::Error, Sqlite);
shared_error_from!(crate::response_cache::CacheDbError, CacheDb);

pub trait CatalogGet {
    fn get(&self, path: &str) -> Result<String, TmdbError>;
}

pub struct Tmdb<H> {
    http: H,
    cache: CatalogCache,
    /// Extra query params appended to every request and cache key, so a
    /// language change does not serve stale keys from another locale.
    language: String,
}

impl<H: CatalogGet> Tmdb<H> {
    pub fn new(http: H, catalog_db: &Path) -> Result<Self, TmdbError> {
        // now = 0 → CatalogCache 走实时时钟（生产路径缓存正常过期）。
        Self::new_at(http, catalog_db, 0)
    }

    pub fn with_cache(http: H, cache: CatalogCache) -> Self {
        Self {
            http,
            cache,
            language: "zh-CN".to_string(),
        }
    }

    pub fn with_language(mut self, language: &str) -> Self {
        let language = language.trim();
        self.language = if language.is_empty() {
            "zh-CN"
        } else {
            language
        }
        .to_string();
        self
    }

    pub fn new_at(http: H, catalog_db: &Path, now: i64) -> Result<Self, TmdbError> {
        Ok(Self {
            http,
            cache: CatalogCache::open(catalog_db, now)?,
            language: "zh-CN".to_string(),
        })
    }

    pub fn set_now(&self, now: i64) {
        self.cache.set_now(now);
    }

    pub fn search_movie(&self, query: &str) -> Result<Vec<CatalogHit>, TmdbError> {
        self.search_movie_year(query, None)
    }

    /// Movie search constrained by release year when the library path has one.
    pub fn search_movie_year(
        &self,
        query: &str,
        year: Option<u16>,
    ) -> Result<Vec<CatalogHit>, TmdbError> {
        let mut path = format!("/search/movie?query={}", form_encode(query));
        if let Some(year) = year {
            path.push_str(&format!("&year={year}"));
        }
        self.cached_search(MediaKind::Movie, &path)
    }

    pub fn search_tv(&self, query: &str) -> Result<Vec<CatalogHit>, TmdbError> {
        self.search_tv_year(query, None)
    }

    /// TV search constrained by first-air year when the library path has one.
    pub fn search_tv_year(
        &self,
        query: &str,
        year: Option<u16>,
    ) -> Result<Vec<CatalogHit>, TmdbError> {
        let mut path = format!("/search/tv?query={}", form_encode(query));
        if let Some(year) = year {
            path.push_str(&format!("&first_air_date_year={year}"));
        }
        self.cached_search(MediaKind::Tv, &path)
    }

    pub fn popular_movie(&self) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_search(MediaKind::Movie, "/movie/popular")
    }

    pub fn popular_tv(&self) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_search(MediaKind::Tv, "/tv/popular")
    }

    pub fn top_rated_movie(&self) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_search(MediaKind::Movie, "/movie/top_rated")
    }

    pub fn top_rated_tv(&self) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_search(MediaKind::Tv, "/tv/top_rated")
    }

    pub fn now_playing_movie(&self) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_search(MediaKind::Movie, "/movie/now_playing")
    }

    pub fn on_the_air_tv(&self) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_search(MediaKind::Tv, "/tv/on_the_air")
    }

    /// Filtered Discover wall. `query` is a TMDB discover query string
    /// (e.g. "with_genres=28&sort_by=vote_average.desc&language=zh-CN").
    pub fn discover_movie(&self, query: &str) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_search(MediaKind::Movie, &format!("/discover/movie?{query}"))
    }

    pub fn discover_tv(&self, query: &str) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_search(MediaKind::Tv, &format!("/discover/tv?{query}"))
    }

    /// Paged discover for a collection wall: `(hits, page, total_pages, total_results)`.
    pub fn discover_movie_paged(
        &self,
        query: &str,
        page: i64,
    ) -> Result<(Vec<CatalogHit>, i64, i64, i64), TmdbError> {
        self.paged_search(
            MediaKind::Movie,
            &format!("/discover/movie?{query}&page={page}"),
        )
    }

    pub fn discover_tv_paged(
        &self,
        query: &str,
        page: i64,
    ) -> Result<(Vec<CatalogHit>, i64, i64, i64), TmdbError> {
        self.paged_search(MediaKind::Tv, &format!("/discover/tv?{query}&page={page}"))
    }

    pub fn trending_movie(&self) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_search(MediaKind::Movie, "/trending/movie/day")
    }

    pub fn trending_tv(&self) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_search(MediaKind::Tv, "/trending/tv/day")
    }

    pub fn upcoming_movie(&self) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_search(MediaKind::Movie, "/movie/upcoming")
    }

    pub fn airing_today_tv(&self) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_search(MediaKind::Tv, "/tv/airing_today")
    }

    /// TMDB genre list `[{id, name}]` for the discover filter dialog.
    pub fn genres(&self, kind: MediaKind) -> Result<Vec<(i64, String)>, TmdbError> {
        let path = match kind {
            MediaKind::Movie | MediaKind::Video => "/genre/movie/list",
            MediaKind::Tv => "/genre/tv/list",
        };
        self.fetch(path, |body| {
            let parsed: GenreList = serde_json::from_str(body)?;
            Ok(parsed
                .genres
                .into_iter()
                .map(|genre| (genre.id, genre.name))
                .collect())
        })
    }

    pub fn details_poster(
        &self,
        kind: MediaKind,
        tmdb_id: &str,
    ) -> Result<Option<String>, TmdbError> {
        let path = match kind {
            MediaKind::Movie | MediaKind::Video => {
                crate::tmdb_keys::movie_details_paths(tmdb_id)[2].clone()
            }
            MediaKind::Tv => crate::tmdb_keys::tv_details_paths(tmdb_id)[2].clone(),
        };
        self.fetch(&path, |body| {
            crate::contracts::object(body, &["poster_path", "id", "title", "name"])?;
            parse::details_poster_path(body)
        })
    }

    /// Read previously fetched artwork without initiating a catalog request.
    pub fn cached_details_poster(
        &self,
        kind: MediaKind,
        tmdb_id: &str,
    ) -> Result<Option<String>, TmdbError> {
        let paths = match kind {
            MediaKind::Movie | MediaKind::Video => crate::tmdb_keys::movie_details_paths(tmdb_id),
            MediaKind::Tv => crate::tmdb_keys::tv_details_paths(tmdb_id),
        };
        let mut saw_valid = false;
        let mut last_error: Option<TmdbError> = None;
        for path in &paths {
            match self.cached_fetch(path, &self.language, |body| {
                crate::contracts::object(body, &["poster_path", "id", "title", "name"])?;
                parse::details_poster_path(body)
            }) {
                Ok(Some(Some(poster))) => return Ok(Some(poster)),
                Ok(Some(None)) => saw_valid = true,
                Ok(None) => {}
                Err(
                    err @ (TmdbError::Sqlite(_)
                    | TmdbError::CacheDb(_)
                    | TmdbError::CacheBackend(_)),
                ) => return Err(err),
                Err(err) => last_error = Some(err),
            }
        }
        if saw_valid {
            Ok(None)
        } else if let Some(err) = last_error {
            Err(err)
        } else {
            Ok(None)
        }
    }

    pub fn movie_details(&self, tmdb_id: &str) -> Result<Media, TmdbError> {
        let paths = crate::tmdb_keys::movie_details_paths(tmdb_id);
        match self.cached_details(MediaKind::Movie, &paths[0]) {
            Ok(media) => Ok(media),
            Err(err @ (TmdbError::OriginTimeout | TmdbError::Deadline | TmdbError::Cancelled)) => {
                Err(err)
            }
            Err(_) => self.cached_details(MediaKind::Movie, &paths[2]),
        }
    }

    pub fn tv_details(&self, tmdb_id: &str) -> Result<Media, TmdbError> {
        let path = crate::tmdb_keys::tv_details_paths(tmdb_id)[0].clone();
        match self.cached_details(MediaKind::Tv, &path) {
            Ok(media) => Ok(media),
            Err(err @ (TmdbError::OriginTimeout | TmdbError::Deadline | TmdbError::Cancelled)) => {
                Err(err)
            }
            Err(_) => self.cached_details(
                MediaKind::Tv,
                &crate::tmdb_keys::tv_details_paths(tmdb_id)[2].clone(),
            ),
        }
    }

    /// Season overviews from the `/tv/{id}` details body (shares its cache key).
    pub fn tv_seasons(&self, tmdb_id: &str) -> Result<Vec<parse::TvSeason>, TmdbError> {
        let path1 = crate::tmdb_keys::tv_details_paths(tmdb_id)[0].clone();
        let decode = |body: &str| {
            crate::contracts::object(body, &["seasons", "id", "name"])?;
            parse::tv_seasons(body)
        };
        match self.fetch(&path1, decode) {
            Ok(seasons) => Ok(seasons),
            Err(err @ (TmdbError::OriginTimeout | TmdbError::Deadline | TmdbError::Cancelled)) => {
                Err(err)
            }
            Err(err) => {
                tracing::warn!(tmdb_id, error = ?err, "TMDB seasons unavailable; trying basic details");
                self.fetch(
                    &crate::tmdb_keys::tv_details_paths(tmdb_id)[2].clone(),
                    decode,
                )
            }
        }
    }

    /// `/tv/{id}/season/{season}` episodes (episode_number + air_date).
    pub fn season_episodes(
        &self,
        tmdb_id: &str,
        season: u32,
    ) -> Result<Vec<parse::SeasonEpisode>, TmdbError> {
        let path = format!("/tv/{tmdb_id}/season/{season}");
        self.fetch(&path, |body| {
            crate::contracts::object(body, &["episodes", "id", "name", "season_number"])?;
            parse::season_episodes(body)
        })
    }

    /// Fresh TV-series facts for a completion decision. In cache-only mode
    /// a miss or expiry is unknown and never triggers an origin request.
    pub fn tv_completion_details(
        &self,
        tmdb_id: &str,
        cached_only: bool,
    ) -> Result<Option<crate::TvCompletionDetails>, TmdbError> {
        let path = &crate::tmdb_keys::tv_details_paths(tmdb_id)[1];
        let key = crate::tmdb_keys::request_key(path, &self.language);
        self.cache
            .get_fresh_for_decision(&self.http, &key, cached_only, |body| {
                crate::contracts::metadata(body)?;
                crate::metadata::tv_completion_details(body)
            })
    }

    /// Only fresh and structurally sound episode rows may close a Subscribe.
    pub fn completion_season_episodes(
        &self,
        tmdb_id: &str,
        season: u32,
        cached_only: bool,
    ) -> Result<Option<Vec<parse::SeasonEpisode>>, TmdbError> {
        let path = format!("/tv/{tmdb_id}/season/{season}");
        let key = crate::tmdb_keys::request_key(&path, &self.language);
        self.cache
            .get_fresh_for_decision(&self.http, &key, cached_only, |body| {
                crate::contracts::object(body, &["episodes", "id", "name", "season_number"])?;
                crate::metadata::completion_season_episodes(body, season)
            })
    }

    /// Read adopted-display episode facts from any retained valid cache entry.
    pub fn cached_season_episodes(
        &self,
        tmdb_id: &str,
        season: u32,
    ) -> Result<Option<Vec<parse::SeasonEpisode>>, TmdbError> {
        let path = format!("/tv/{tmdb_id}/season/{season}");
        self.cached_fetch(&path, &self.language, |body| {
            crate::contracts::object(body, &["episodes", "id", "name", "season_number"])?;
            parse::season_episodes(body)
        })
    }

    pub fn tvdb_id(&self, tmdb_id: &str) -> Result<Option<String>, TmdbError> {
        let path = format!("/tv/{tmdb_id}/external_ids");
        self.fetch(&path, |body| {
            let value: serde_json::Value = serde_json::from_str(body)?;
            let id = match value.get("tvdb_id") {
                Some(serde_json::Value::Number(number)) => Some(number.to_string()),
                Some(serde_json::Value::String(text)) if !text.is_empty() => Some(text.clone()),
                _ => None,
            };
            Ok(id)
        })
    }

    /// Details + rich metadata using the client's language, then English fallback,
    /// and the default CN → US → first available certification preference.
    pub fn details_with_meta(
        &self,
        kind: MediaKind,
        tmdb_id: &str,
    ) -> Result<parse::ItemMeta, TmdbError> {
        let languages = [self.language.as_str(), "en-US"];
        self.details_with_meta_for(kind, tmdb_id, &languages, &["CN", "US"])
    }

    /// Fetch rich details with explicit metadata-language and certification priorities.
    /// TMDB's translations are appended to this same response, so missing overview and
    /// tagline values fall back without issuing additional requests.
    pub fn details_with_meta_for(
        &self,
        kind: MediaKind,
        tmdb_id: &str,
        metadata_languages: &[&str],
        rating_countries: &[&str],
    ) -> Result<parse::ItemMeta, TmdbError> {
        let default_languages = [self.language.as_str(), "en-US"];
        let languages = if metadata_languages.is_empty() {
            &default_languages[..]
        } else {
            metadata_languages
        };
        let default_countries = ["CN", "US"];
        let countries = if rating_countries.is_empty() {
            &default_countries[..]
        } else {
            rating_countries
        };
        let request_language = languages
            .iter()
            .copied()
            .find(|language| !language.trim().is_empty())
            .unwrap_or(self.language.as_str());
        let path = match kind {
            MediaKind::Movie | MediaKind::Video => {
                crate::tmdb_keys::movie_details_paths(tmdb_id)[1].clone()
            }
            // `credits` on TV details only returns the principal cast. The
            // aggregate endpoint includes cast credited across the series. Ratings and
            // translations are subresources, so they must be appended explicitly.
            MediaKind::Tv => crate::tmdb_keys::tv_details_paths(tmdb_id)[1].clone(),
        };
        self.fetch_with_language(&path, request_language, |body| {
            crate::contracts::metadata(body)?;
            parse::details_meta_for(body, languages, countries)
        })
    }

    /// Optional enrichment consumes retained metadata and never waits for origin.
    pub fn cached_details_with_meta_for(
        &self,
        kind: MediaKind,
        tmdb_id: &str,
        metadata_languages: &[&str],
        rating_countries: &[&str],
    ) -> Result<Option<parse::ItemMeta>, TmdbError> {
        let default_languages = [self.language.as_str(), "en-US"];
        let languages = if metadata_languages.is_empty() {
            &default_languages[..]
        } else {
            metadata_languages
        };
        let countries = if rating_countries.is_empty() {
            &["CN", "US"][..]
        } else {
            rating_countries
        };
        let language = languages
            .iter()
            .copied()
            .find(|language| !language.trim().is_empty())
            .unwrap_or(&self.language);
        let path = match kind {
            MediaKind::Movie | MediaKind::Video => {
                crate::tmdb_keys::movie_details_paths(tmdb_id)[1].clone()
            }
            MediaKind::Tv => crate::tmdb_keys::tv_details_paths(tmdb_id)[1].clone(),
        };
        self.cached_fetch(&path, language, |body| {
            crate::contracts::metadata(body)?;
            parse::details_meta_for(body, languages, countries)
        })
    }

    /// The validated full details response (same request and cache entry as
    /// [`Self::details_with_meta_for`]) normalized into a source snapshot.
    pub fn normalized_details(
        &self,
        kind: MediaKind,
        tmdb_id: &str,
        scope: domain::EntityScope,
        preferences: &domain::MetadataPreferences,
    ) -> Result<domain::NormalizedMetadata, TmdbError> {
        let request_language = preferences
            .language_priority
            .iter()
            .map(String::as_str)
            .find(|language| !language.trim().is_empty())
            .unwrap_or(self.language.as_str());
        let path = match kind {
            MediaKind::Movie | MediaKind::Video => {
                crate::tmdb_keys::movie_details_paths(tmdb_id)[1].clone()
            }
            MediaKind::Tv => crate::tmdb_keys::tv_details_paths(tmdb_id)[1].clone(),
        };
        self.fetch_with_language(&path, request_language, |body| {
            crate::contracts::metadata(body)?;
            crate::normalized::normalize_metadata("tmdb", scope, body, preferences)
        })
    }

    /// TMDB configuration countries (cached via the normal body cache).
    pub fn configuration_countries(&self) -> Result<Vec<parse::CountryRow>, TmdbError> {
        self.fetch("/configuration/countries", parse::configuration_countries)
    }

    /// TMDB configuration languages (cached via the normal body cache).
    pub fn configuration_languages(&self) -> Result<Vec<parse::LanguageRow>, TmdbError> {
        self.fetch("/configuration/languages", parse::configuration_languages)
    }

    /// Similar titles (`/movie|tv/{id}/similar`), same hit shape as search.
    pub fn similar(
        &self,
        kind: MediaKind,
        tmdb_id: &str,
    ) -> Result<Vec<parse::CatalogHit>, TmdbError> {
        let path = match kind {
            MediaKind::Movie | MediaKind::Video => format!("/movie/{tmdb_id}/similar"),
            MediaKind::Tv => format!("/tv/{tmdb_id}/similar"),
        };
        self.fetch(&path, |body| parse::search_results(kind, body))
    }

    /// Return only a fresh persisted similar response, including typed NotFound.
    /// An unfetched or expired key is None; no catalog origin is contacted.
    pub fn cached_similar(
        &self,
        kind: MediaKind,
        tmdb_id: &str,
    ) -> Result<Option<Vec<parse::CatalogHit>>, TmdbError> {
        let segment = match kind {
            MediaKind::Movie | MediaKind::Video => "movie",
            MediaKind::Tv => "tv",
        };
        let key = format!("/{segment}/{tmdb_id}/similar?language={}", self.language);
        let Some(body) = self.cache.get_fresh(&key)? else {
            return Ok(None);
        };
        let decoded =
            crate::contracts::json(&body).and_then(|_| parse::search_results(kind, &body));
        match decoded {
            Ok(hits) => Ok(Some(hits)),
            Err(error @ TmdbError::NotFound(_)) => Err(error),
            Err(error) => {
                // Match get_or_fetch: invalid durable bytes need a refresh;
                // storage failures above and real origin failures stay errors.
                tracing::warn!(path = %key, %error, "Malformed cached recommendations; refresh required");
                Ok(None)
            }
        }
    }

    /// Whole-season episode details (names/overviews/stills) — one request
    /// instead of per-episode.
    pub fn season_details(
        &self,
        tmdb_id: &str,
        season: u32,
    ) -> Result<Vec<parse::EpisodeMeta>, TmdbError> {
        self.season_details_lang(tmdb_id, season, None)
    }

    /// Season details with an explicit language (e.g. 季级回落用次语言重拉）；
    /// `lang=None` 用客户端默认语言。
    pub fn season_details_lang(
        &self,
        tmdb_id: &str,
        season: u32,
        lang: Option<&str>,
    ) -> Result<Vec<parse::EpisodeMeta>, TmdbError> {
        let path = format!("/tv/{tmdb_id}/season/{season}");
        let language = lang.unwrap_or(self.language.as_str());
        self.fetch_with_language(&path, language, |body| {
            crate::contracts::object(body, &["episodes", "id", "name", "season_number"])?;
            parse::season_details(body)
        })
    }
    /// Return cached season details (fresh or stale) without fetching.
    pub fn cached_season_details(
        &self,
        tmdb_id: &str,
        season: u32,
    ) -> Result<Option<Vec<parse::EpisodeMeta>>, TmdbError> {
        self.cached_season_details_lang(tmdb_id, season, None)
    }

    pub fn cached_season_details_lang(
        &self,
        tmdb_id: &str,
        season: u32,
        lang: Option<&str>,
    ) -> Result<Option<Vec<parse::EpisodeMeta>>, TmdbError> {
        let path = format!("/tv/{tmdb_id}/season/{season}");
        self.cached_fetch(&path, lang.unwrap_or(&self.language), |body| {
            crate::contracts::object(body, &["episodes", "id", "name", "season_number"])?;
            parse::season_details(body)
        })
    }

    /// TMDB episode still file paths (`/tv/{id}/season/{s}/episode/{e}/images`).
    pub fn episode_images(
        &self,
        tmdb_id: &str,
        season: u32,
        episode: u32,
    ) -> Result<Vec<String>, TmdbError> {
        let path = format!("/tv/{tmdb_id}/season/{season}/episode/{episode}/images");
        self.fetch_with_language(&path, "", |body| {
            crate::contracts::object(body, &["stills", "id"])?;
            parse::episode_stills(body)
        })
    }

    /// Raw poster/backdrop candidate rows for an item (`/images`).
    pub fn images(&self, kind: MediaKind, tmdb_id: &str) -> Result<parse::Images, TmdbError> {
        let path = match kind {
            MediaKind::Movie | MediaKind::Video => format!("/movie/{tmdb_id}/images"),
            MediaKind::Tv => format!("/tv/{tmdb_id}/images"),
        };
        self.fetch_with_language(&path, "", |body| {
            crate::contracts::object(body, &["posters", "backdrops", "id"])?;
            parse::images(body)
        })
    }

    /// Person + combined credits (`/person/{id}?append_to_response=combined_credits`).
    pub fn person_details(
        &self,
        tmdb_person_id: &str,
    ) -> Result<crate::person::PersonDetails, TmdbError> {
        let path = format!("/person/{tmdb_person_id}?append_to_response=combined_credits");
        self.fetch(&path, |body| {
            crate::contracts::object(body, &["name", "profile_path", "combined_credits", "id"])?;
            crate::person::person_details(body)
        })
    }
    fn cached_search(&self, kind: MediaKind, path: &str) -> Result<Vec<CatalogHit>, TmdbError> {
        self.fetch(path, |body| parse::search_results(kind, body))
    }

    fn cached_fetch<T>(
        &self,
        path: &str,
        language: &str,
        decode: impl Fn(&str) -> Result<T, TmdbError>,
    ) -> Result<Option<T>, TmdbError> {
        let key = crate::tmdb_keys::request_key(path, language);
        self.cache
            .get_stale(&key)?
            .map(|body| {
                crate::contracts::json(&body)?;
                decode(&body)
            })
            .transpose()
    }

    fn paged_search(
        &self,
        kind: MediaKind,
        path: &str,
    ) -> Result<(Vec<CatalogHit>, i64, i64, i64), TmdbError> {
        self.fetch(path, |body| {
            crate::contracts::paged(body)?;
            parse::paged_search_results(kind, body)
        })
    }

    fn cached_details(&self, kind: MediaKind, path: &str) -> Result<Media, TmdbError> {
        self.fetch(path, |body| parse::details(kind, body))
    }

    fn fetch<T>(
        &self,
        path: &str,
        decode: impl Fn(&str) -> Result<T, TmdbError>,
    ) -> Result<T, TmdbError> {
        self.fetch_with_language(path, &self.language, decode)
    }

    // An empty language preserves the all-languages contract of image endpoints.
    fn fetch_with_language<T>(
        &self,
        path: &str,
        language: &str,
        decode: impl Fn(&str) -> Result<T, TmdbError>,
    ) -> Result<T, TmdbError> {
        let full = crate::tmdb_keys::request_key(path, language);
        self.cache.get_or_fetch(&self.http, &full, |body| {
            crate::contracts::json(body)?;
            decode(body)
        })
    }
}

fn form_encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(char::from(byte));
            }
            b' ' => encoded.push('+'),
            _ => {
                use std::fmt::Write;
                let _ = write!(encoded, "%{byte:02X}");
            }
        }
    }
    encoded
}
