use serde::Deserialize;

use crate::client::TmdbError;
use crate::parse::{clean_opt_text, strip_zero_width};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EpisodeMeta {
    pub episode_number: u32,
    pub name: Option<String>,
    pub overview: Option<String>,
    pub still_path: Option<String>,
    pub air_date: Option<String>,
    pub runtime_minutes: Option<u32>,
    /// TMDB episode vote_average, rounded to the same one-decimal string as ItemMeta.rating.
    pub rating: Option<String>,
    pub vote_count: Option<u64>,
}

pub fn season_details(body: &str) -> Result<Vec<EpisodeMeta>, TmdbError> {
    #[derive(Deserialize)]
    struct Season {
        #[serde(default)]
        episodes: Vec<EpisodeRow>,
    }
    #[derive(Deserialize)]
    struct EpisodeRow {
        episode_number: u32,
        name: Option<String>,
        overview: Option<String>,
        still_path: Option<String>,
        #[serde(default)]
        air_date: Option<String>,
        #[serde(default)]
        runtime: Option<i64>,
        #[serde(default)]
        vote_average: Option<f64>,
        #[serde(default)]
        vote_count: Option<u64>,
    }
    let parsed: Season = serde_json::from_str(body)?;
    Ok(parsed
        .episodes
        .into_iter()
        .map(|row| EpisodeMeta {
            episode_number: row.episode_number,
            name: clean_opt_text(row.name),
            overview: clean_opt_text(row.overview),
            still_path: row.still_path.filter(|p| !p.is_empty()),
            air_date: row.air_date.filter(|date| !date.is_empty()),
            runtime_minutes: row.runtime.and_then(|runtime| u32::try_from(runtime).ok()),
            rating: row.vote_average.map(|rating| format!("{rating:.1}")),
            vote_count: row.vote_count,
        })
        .collect())
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct BrandMeta {
    pub name: String,
    pub logo_path: Option<String>,
    pub kind: &'static str,
}

const MAX_BRANDS: usize = 6;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ItemMeta {
    pub overview: Option<String>,
    pub rating: Option<String>,
    pub runtime_minutes: Option<String>,
    /// Movie release date or TV first-air date, as returned by TMDB.
    pub release_date: Option<String>,
    pub last_air_date: Option<String>,
    /// Broadcast networks (TV) and production companies (movies / TV).
    pub studios: Vec<String>,
    pub studio_logo: Option<String>,
    pub brands: Vec<BrandMeta>,
    /// Certification selected in CN → US → first available order.
    pub content_rating: Option<String>,
    pub original_language: Option<String>,
    pub status: Option<String>,
    pub vote_count: Option<u64>,
    pub tagline: Option<String>,
    pub number_of_seasons: Option<u32>,
    pub number_of_episodes: Option<u32>,
    pub episode_run_time: Vec<u32>,
    pub directors: Vec<String>,
    pub creators: Vec<String>,
    pub genres: Vec<String>,
    pub genre_ids: Vec<i64>,
    pub origin_countries: Vec<String>,
    pub cast: Vec<CastRow>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CastRow {
    pub name: String,
    pub role: Option<String>,
    /// TMDB `/person/{id}` reference (clickable to the person page).
    pub person_id: Option<i64>,
    /// TMDB profile file path (`/abc.jpg`), used for the avatar.
    pub avatar_path: Option<String>,
    /// TMDB cast order, falling back to the row's response position when omitted.
    pub order: u32,
}

#[derive(Deserialize)]
struct DetailsMeta {
    #[serde(default)]
    overview: Option<String>,
    #[serde(default)]
    tagline: Option<String>,
    #[serde(default)]
    vote_average: Option<f64>,
    #[serde(default)]
    vote_count: Option<u64>,
    #[serde(default)]
    runtime: Option<u32>,
    #[serde(default)]
    episode_run_time: Vec<i64>,
    #[serde(default)]
    release_date: Option<String>,
    #[serde(default)]
    first_air_date: Option<String>,
    #[serde(default)]
    last_air_date: Option<String>,
    #[serde(default)]
    original_language: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    number_of_seasons: Option<i64>,
    #[serde(default)]
    number_of_episodes: Option<i64>,
    #[serde(default)]
    genres: Option<Vec<GenreRow>>,
    #[serde(default)]
    origin_country: Vec<String>,
    credits: Option<Credits>,
    aggregate_credits: Option<Credits>,
    #[serde(default)]
    created_by: Vec<NameRow>,
    #[serde(default)]
    production_companies: Vec<NameRow>,
    #[serde(default)]
    networks: Vec<NameRow>,
    #[serde(default)]
    release_dates: Option<ReleaseDates>,
    #[serde(default)]
    content_ratings: Option<ContentRatings>,
    #[serde(default)]
    translations: Option<TranslationsWrapper>,
}

#[derive(Deserialize)]
struct TranslationsWrapper {
    #[serde(default)]
    translations: Vec<TranslationItem>,
}

#[derive(Deserialize)]
struct TranslationItem {
    iso_639_1: Option<String>,
    #[serde(default)]
    iso_3166_1: Option<String>,
    #[serde(default)]
    data: TranslationData,
}

#[derive(Deserialize, Default)]
struct TranslationData {
    overview: Option<String>,
    tagline: Option<String>,
}

#[derive(Deserialize)]
struct NameRow {
    name: Option<String>,
    logo_path: Option<String>,
}

#[derive(Deserialize)]
struct ReleaseDates {
    #[serde(default)]
    results: Vec<ReleaseCountry>,
}

#[derive(Deserialize)]
struct ReleaseCountry {
    iso_3166_1: Option<String>,
    #[serde(default)]
    release_dates: Vec<ReleaseDateRow>,
}

#[derive(Deserialize)]
struct ReleaseDateRow {
    certification: Option<String>,
}

#[derive(Deserialize)]
struct ContentRatings {
    #[serde(default)]
    results: Vec<ContentRatingRow>,
}

#[derive(Deserialize)]
struct ContentRatingRow {
    iso_3166_1: Option<String>,
    rating: Option<String>,
}

#[derive(Deserialize)]
struct GenreRow {
    #[serde(default)]
    id: Option<i64>,
    name: String,
}

#[derive(Deserialize, Default)]
struct Credits {
    #[serde(default)]
    cast: Vec<CastRowRaw>,
    #[serde(default)]
    crew: Vec<CrewRowRaw>,
}

#[derive(Clone, Deserialize)]
struct CastRowRaw {
    name: Option<String>,
    character: Option<String>,
    #[serde(default)]
    roles: Vec<CastRoleRaw>,
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    profile_path: Option<String>,
    #[serde(default)]
    order: Option<u32>,
}

#[derive(Deserialize)]
struct CrewRowRaw {
    name: Option<String>,
    job: Option<String>,
}

#[derive(Clone, Deserialize)]
struct CastRoleRaw {
    character: Option<String>,
}

/// Parse item metadata using caller-provided language and certification priorities.
pub fn details_meta_for(
    body: &str,
    metadata_languages: &[&str],
    rating_countries: &[&str],
) -> Result<ItemMeta, TmdbError> {
    let parsed: DetailsMeta = serde_json::from_str(body)?;
    let aggregate_cast = parsed
        .aggregate_credits
        .as_ref()
        .filter(|credits| !credits.cast.is_empty());
    let include_all_cast = aggregate_cast.is_some();
    let cast_rows = aggregate_cast
        .map(|credits| credits.cast.clone())
        .unwrap_or_else(|| {
            parsed
                .credits
                .as_ref()
                .map(|credits| credits.cast.clone())
                .unwrap_or_default()
        });
    let crew = parsed.credits.as_ref().map(|credits| &credits.crew);
    let directors = crew
        .into_iter()
        .flatten()
        .filter(|credit| credit.job.as_deref() == Some("Director"))
        .filter_map(|credit| credit.name.clone().filter(|name| !name.is_empty()))
        .collect();
    let (studios, studio_logo, brands) =
        extract_brands(&parsed.networks, &parsed.production_companies);
    let episode_run_time: Vec<u32> = parsed
        .episode_run_time
        .iter()
        .filter_map(|runtime| u32::try_from(*runtime).ok())
        .collect();
    let runtime_minutes = parsed
        .runtime
        .or_else(|| episode_run_time.first().copied())
        .map(|runtime| runtime.to_string());
    let overview = clean_opt_text(parsed.overview.clone())
        .or_else(|| translated_text(&parsed, metadata_languages, TranslationField::Overview));
    let tagline = clean_opt_text(parsed.tagline.clone())
        .or_else(|| translated_text(&parsed, metadata_languages, TranslationField::Tagline));
    let content_rating = selected_content_rating(&parsed, rating_countries);
    let parsed_genres = parsed.genres.unwrap_or_default();
    let genres: Vec<String> = parsed_genres
        .iter()
        .map(|g| g.name.clone())
        .filter(|n| !n.is_empty())
        .collect();
    let genre_ids: Vec<i64> = parsed_genres.iter().filter_map(|g| g.id).collect();
    Ok(ItemMeta {
        overview,
        rating: parsed
            .vote_average
            .filter(|&v| v > 0.0 && parsed.vote_count.unwrap_or(0) >= 5)
            .map(|v| format!("{v:.1}")),
        runtime_minutes,
        release_date: parsed
            .release_date
            .or(parsed.first_air_date)
            .filter(|date| !date.is_empty()),
        last_air_date: parsed.last_air_date.filter(|date| !date.is_empty()),
        studios,
        studio_logo,
        brands,
        content_rating,
        original_language: parsed
            .original_language
            .filter(|language| !language.is_empty()),
        status: parsed.status.filter(|status| !status.is_empty()),
        vote_count: parsed.vote_count,
        tagline,
        number_of_seasons: parsed
            .number_of_seasons
            .and_then(|count| u32::try_from(count).ok()),
        number_of_episodes: parsed
            .number_of_episodes
            .and_then(|count| u32::try_from(count).ok()),
        episode_run_time,
        directors,
        creators: parsed
            .created_by
            .into_iter()
            .filter_map(|row| row.name.filter(|name| !name.is_empty()))
            .collect(),
        genres,
        genre_ids,
        origin_countries: parsed.origin_country,
        cast: parse_cast_rows(cast_rows, include_all_cast),
    })
}

fn extract_brands(
    networks: &[NameRow],
    companies: &[NameRow],
) -> (Vec<String>, Option<String>, Vec<BrandMeta>) {
    let mut all: Vec<BrandMeta> = Vec::new();
    let sources = networks
        .iter()
        .map(|row| (row, "network"))
        .chain(companies.iter().map(|row| (row, "studio")));
    for (row, kind) in sources {
        let Some(name) = row
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        let logo_path = row
            .logo_path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(str::to_string);
        if let Some(existing) = all.iter_mut().find(|b| b.name.eq_ignore_ascii_case(name)) {
            if existing.logo_path.is_none() && logo_path.is_some() {
                existing.logo_path = logo_path;
            }
        } else {
            all.push(BrandMeta {
                name: name.to_string(),
                logo_path,
                kind,
            });
        }
    }
    let studios = all.iter().map(|b| b.name.clone()).collect();
    let studio_logo = all.iter().find_map(|b| b.logo_path.clone()).or_else(|| {
        networks.iter().chain(companies.iter()).find_map(|row| {
            row.logo_path
                .as_deref()
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(str::to_string)
        })
    });
    all.truncate(MAX_BRANDS);
    (studios, studio_logo, all)
}

fn translated_text(
    details: &DetailsMeta,
    priorities: &[&str],
    field: TranslationField,
) -> Option<String> {
    let translations = &details.translations.as_ref()?.translations;
    let cleaned = |row: &TranslationItem| {
        clean_opt_text(translation_value(&row.data, field).map(str::to_owned))
    };
    for priority in priorities
        .iter()
        .filter(|language| !language.trim().is_empty())
    {
        let (language, region) = priority.split_once('-').unwrap_or((priority, ""));
        let mut same_language = translations
            .iter()
            .filter(|row| row.iso_639_1.as_deref() == Some(language));
        if !region.is_empty()
            && let Some(value) = same_language
                .clone()
                .filter(|row| row.iso_3166_1.as_deref() == Some(region))
                .find_map(cleaned)
        {
            return Some(value);
        }
        if let Some(value) = same_language.find_map(cleaned) {
            return Some(value);
        }
    }
    None
}

#[derive(Clone, Copy)]
enum TranslationField {
    Overview,
    Tagline,
}

fn translation_value(data: &TranslationData, field: TranslationField) -> Option<&str> {
    match field {
        TranslationField::Overview => data.overview.as_deref(),
        TranslationField::Tagline => data.tagline.as_deref(),
    }
}

fn selected_content_rating(details: &DetailsMeta, priorities: &[&str]) -> Option<String> {
    let mut ratings = Vec::new();
    if let Some(release_dates) = &details.release_dates {
        for country in &release_dates.results {
            if let Some(certification) = country
                .release_dates
                .iter()
                .filter_map(|release| release.certification.as_deref())
                .find(|certification| !certification.trim().is_empty())
            {
                ratings.push((country.iso_3166_1.as_deref(), certification.to_string()));
            }
        }
    }
    if let Some(content_ratings) = &details.content_ratings {
        ratings.extend(content_ratings.results.iter().filter_map(|row| {
            let rating = row.rating.as_deref()?.trim();
            (!rating.is_empty()).then(|| (row.iso_3166_1.as_deref(), rating.to_string()))
        }));
    }
    priorities
        .iter()
        .find_map(|region| {
            ratings
                .iter()
                .find(|(country, _)| *country == Some(*region))
                .map(|(_, rating)| rating.clone())
        })
        .or_else(|| ratings.first().map(|(_, rating)| rating.clone()))
}

fn parse_cast_rows(rows: Vec<CastRowRaw>, include_all: bool) -> Vec<CastRow> {
    let mut cast: Vec<CastRow> = rows
        .into_iter()
        .enumerate()
        .filter_map(|(position, credit)| {
            credit
                .name
                .filter(|name| !name.is_empty())
                .map(|name| CastRow {
                    name,
                    role: cast_role(credit.character, credit.roles),
                    person_id: credit.id,
                    avatar_path: credit.profile_path.filter(|path| !path.is_empty()),
                    order: credit.order.unwrap_or(position as u32),
                })
        })
        .collect();
    cast.sort_by_key(|credit| credit.order);
    if !include_all {
        cast.truncate(20);
    }
    cast
}

fn cast_role(direct_role: Option<String>, roles: Vec<CastRoleRaw>) -> Option<String> {
    let direct_role = direct_role.filter(|role| !role.is_empty());
    if direct_role.is_some() {
        return direct_role;
    }

    let mut role_names = Vec::new();
    for role in roles.into_iter().filter_map(|role| role.character) {
        if !role.is_empty() && !role_names.contains(&role) {
            role_names.push(role);
        }
    }
    (!role_names.is_empty()).then(|| role_names.join(" / "))
}

#[derive(Deserialize)]
struct TvSeasonRow {
    name: Option<String>,
    season_number: i64,
    #[serde(default)]
    episode_count: Option<i64>,
    #[serde(default)]
    air_date: Option<String>,
    #[serde(default)]
    overview: Option<String>,
    #[serde(default)]
    poster_path: Option<String>,
}

/// 一集（season/episode 列表，用于订阅单元的播出日期）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeasonEpisode {
    pub episode_number: u32,
    pub air_date: Option<String>,
}

/// One season from the `/tv/{id}` details body (used by subscription preview).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TvSeason {
    pub season_number: u32,
    pub name: String,
    pub episode_count: Option<u32>,
    pub air_date: Option<String>,
    pub overview: Option<String>,
    pub poster_path: Option<String>,
}

/// Status and counts from one fresh series response, not joined across
/// separately aged catalog keys. A season's count may legitimately be unknown.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TvCompletionDetails {
    pub status: Option<String>,
    pub number_of_seasons: Option<u32>,
    pub number_of_episodes: Option<u32>,
    pub season_counts: Vec<(u32, Option<u32>)>,
}

pub(crate) fn tv_completion_details(body: &str) -> Result<TvCompletionDetails, TmdbError> {
    #[derive(Deserialize)]
    struct Series {
        status: Option<String>,
        number_of_seasons: Option<u32>,
        number_of_episodes: Option<u32>,
        #[serde(default)]
        seasons: Vec<SeasonCount>,
    }
    #[derive(Deserialize)]
    struct SeasonCount {
        season_number: u32,
        episode_count: Option<u32>,
    }
    let series: Series = serde_json::from_str(body)?;
    Ok(TvCompletionDetails {
        status: series.status,
        number_of_seasons: series.number_of_seasons,
        number_of_episodes: series.number_of_episodes,
        season_counts: series
            .seasons
            .into_iter()
            .filter(|season| season.season_number != 0)
            .map(|season| (season.season_number, season.episode_count))
            .collect(),
    })
}

/// Unlike display, a malformed coordinate must not silently disappear from
/// the ordered evidence for a complete season.
pub(crate) fn completion_season_episodes(
    body: &str,
    expected_season: u32,
) -> Result<Vec<SeasonEpisode>, TmdbError> {
    #[derive(Deserialize)]
    struct CompletionSeason {
        season_number: Option<u32>,
        episodes: Vec<CompletionEpisode>,
    }
    #[derive(Deserialize)]
    struct CompletionEpisode {
        season_number: Option<u32>,
        episode_number: u32,
        air_date: Option<String>,
    }
    let parsed: CompletionSeason = serde_json::from_str(body)?;
    if parsed
        .season_number
        .is_some_and(|season| season != expected_season)
    {
        return Err(TmdbError::Parse(
            "wrong season in completion evidence".into(),
        ));
    }
    parsed
        .episodes
        .into_iter()
        .map(|row| {
            if row.episode_number == 0
                || row
                    .season_number
                    .is_some_and(|season| season != expected_season)
            {
                return Err(TmdbError::Parse(
                    "wrong episode coordinate in completion evidence".into(),
                ));
            }
            Ok(SeasonEpisode {
                episode_number: row.episode_number,
                air_date: row.air_date.filter(|date| !date.is_empty()),
            })
        })
        .collect()
}

#[derive(Deserialize)]
struct SeasonEpisodesBody {
    #[serde(default)]
    episodes: Vec<SeasonEpisodeRow>,
}

#[derive(Deserialize)]
struct SeasonEpisodeRow {
    episode_number: i64,
    #[serde(default)]
    air_date: Option<String>,
}

/// `/tv/{id}/season/{s}` → (episode_number, air_date) 列表。
pub fn season_episodes(body: &str) -> Result<Vec<SeasonEpisode>, TmdbError> {
    let parsed: SeasonEpisodesBody = serde_json::from_str(body)?;
    Ok(parsed
        .episodes
        .into_iter()
        .filter(|row| row.episode_number > 0)
        .map(|row| SeasonEpisode {
            episode_number: row.episode_number as u32,
            air_date: row.air_date.filter(|d| !d.is_empty()),
        })
        .collect())
}

pub fn tv_seasons(body: &str) -> Result<Vec<TvSeason>, TmdbError> {
    #[derive(Deserialize)]
    struct SeasonsBody {
        #[serde(default)]
        seasons: Vec<TvSeasonRow>,
    }
    let parsed: SeasonsBody = serde_json::from_str(body)?;
    tracing::debug!(
        seasons_count = parsed.seasons.len(),
        "parse::tv_seasons 正在解析"
    );
    Ok(parsed
        .seasons
        .into_iter()
        .filter(|row| row.season_number > 0)
        .map(|row| TvSeason {
            season_number: row.season_number as u32,
            name: strip_zero_width(row.name.as_deref().unwrap_or_default()),
            episode_count: row.episode_count.and_then(|n| u32::try_from(n).ok()),
            air_date: row.air_date,
            overview: clean_opt_text(row.overview),
            poster_path: row.poster_path.filter(|path| !path.is_empty()),
        })
        .collect())
}
