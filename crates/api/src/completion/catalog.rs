use std::collections::HashSet;

use domain::{Coverage, Subscribe};
use store::SubscribeCompletionCatalog;

use crate::ApiState;

pub(super) enum CompletionUnits {
    Units(Vec<(Option<u32>, Option<u32>)>),
    NotComplete,
    Indeterminate,
}

fn is_ended_show_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "ended" | "canceled" | "cancelled"
    )
}

/// Resolve the concrete `(season, episode)` slots that must exist on disk for
/// `subscribe` to be considered complete.
///
/// - Movies and bounded TV windows (`episode_to: Some(_)`) use `coverage.units()`.
/// - Open TV windows (`episode_to: None`) resolve to the season's episode list
///   only when the catalog explicitly marks the show as `Ended` / `Canceled`
///   and none of the listed episodes have a future air date.
/// - When `cached_only` is true, only durable local catalog cache is consulted
///   (never external HTTP IO), returning `Indeterminate` on cache miss.
pub(super) fn completion_units(
    state: &ApiState,
    subscribe: &Subscribe,
    cached_only: bool,
) -> (CompletionUnits, Option<SubscribeCompletionCatalog>) {
    match subscribe.coverage {
        Coverage::Movie
        | Coverage::Tv {
            episode_to: Some(_),
            ..
        } => {
            let units = subscribe.coverage.units();
            if units.is_empty() {
                (CompletionUnits::NotComplete, None)
            } else {
                (CompletionUnits::Units(units), None)
            }
        }
        Coverage::Tv {
            season,
            episode_from,
            episode_to: None,
        } => {
            let catalog = match state.store.subscribe_completion_catalog(subscribe.media_id) {
                Ok(Some(catalog)) => catalog,
                Ok(None) => return (CompletionUnits::NotComplete, None),
                Err(_) => return (CompletionUnits::Indeterminate, None),
            };
            let units = catalog_units(state, &catalog.tmdb_id, season, episode_from, cached_only);
            (units, Some(catalog))
        }
    }
}

fn catalog_units(
    state: &ApiState,
    tmdb_id: &str,
    season: u32,
    episode_from: u32,
    cached_only: bool,
) -> CompletionUnits {
    // Catalog calls must run without holding any Store lock.
    let meta = match state.catalog.tv_completion_details(tmdb_id, cached_only) {
        Ok(Some(meta)) => meta,
        Ok(None) | Err(_) => return CompletionUnits::Indeterminate,
    };
    let Some(status) = meta
        .status
        .as_deref()
        .filter(|status| !status.trim().is_empty())
    else {
        return CompletionUnits::Indeterminate;
    };
    if !is_ended_show_status(status) {
        return CompletionUnits::NotComplete;
    }
    let Some(expected) = expected_season_count(&meta, season) else {
        return CompletionUnits::Indeterminate;
    };
    let mut episodes = match state
        .catalog
        .completion_season_episodes(tmdb_id, season, cached_only)
    {
        Ok(Some(episodes)) => episodes,
        Ok(None) | Err(_) => return CompletionUnits::Indeterminate,
    };
    episodes.sort_unstable_by_key(|ep| ep.episode_number);
    // Verify the whole season before a Subscribe's lower bound removes
    // portions of the evidence. This rejects duplicates and gaps alike.
    if episodes.len() != expected as usize
        || episodes
            .iter()
            .zip(1..)
            .any(|(ep, expected_number)| ep.episode_number != expected_number)
    {
        return CompletionUnits::Indeterminate;
    }
    let today = crate::compact_time::local_date(crate::job_loop::unix_now());
    if episodes.iter().any(|ep| {
        ep.air_date
            .as_deref()
            .and_then(|date| date.get(..10))
            .is_some_and(|date| date > today.as_str())
    }) {
        return CompletionUnits::NotComplete;
    }
    let units: Vec<_> = episodes
        .into_iter()
        .filter(|ep| ep.episode_number >= episode_from)
        .map(|ep| (Some(season), Some(ep.episode_number)))
        .collect();
    if units.is_empty() {
        CompletionUnits::NotComplete
    } else {
        CompletionUnits::Units(units)
    }
}

fn expected_season_count(meta: &media::TvCompletionDetails, season: u32) -> Option<u32> {
    if season == 0
        || meta
            .number_of_seasons
            .is_some_and(|declared| season > declared)
    {
        return None;
    }
    let mut seen = HashSet::new();
    let mut season_count = None;
    let mut known_sum = 0u64;
    let mut known_counts = 0usize;
    for &(number, count) in &meta.season_counts {
        if number == 0
            || !seen.insert(number)
            || meta
                .number_of_seasons
                .is_some_and(|declared| number > declared)
        {
            return None;
        }
        if number == season {
            season_count = count;
        }
        if let Some(count) = count {
            known_sum += u64::from(count);
            known_counts += 1;
        }
    }
    if let Some(total) = meta.number_of_episodes {
        let total = u64::from(total);
        let all_known = meta
            .number_of_seasons
            .is_some_and(|number| number as usize == known_counts);
        if known_sum > total || (all_known && known_sum != total) {
            return None;
        }
    }
    let single_season = season == 1 && meta.number_of_seasons == Some(1);
    match (season_count, meta.number_of_episodes) {
        (Some(0), _) => None,
        (Some(count), Some(total)) if count > total || (single_season && count != total) => None,
        (Some(count), _) => Some(count),
        (None, Some(total)) if single_season && total > 0 => Some(total),
        _ => None,
    }
}
