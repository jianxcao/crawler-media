use std::collections::HashMap;
use std::path::Path;

use domain::Media;

/// Result of attempting to match a catalog search response to a local Media item.
pub(super) enum CatalogMatchOutcome {
    Matched {
        hit: Box<media::CatalogHit>,
        /// Non-empty when disambiguated from multiple exact same-name/same-year candidates.
        disambiguated_from: Vec<media::CatalogHit>,
    },
    Ambiguous {
        candidates: Vec<media::CatalogHit>,
    },
    NoMatch,
}

/// Localized search names can differ from the file's regional name. Consult
/// bounded candidate details for translations/aliases before giving up.
pub(super) fn find_catalog_match(
    catalog: &dyn crate::catalog::Catalog,
    wanted: &Media,
    effective_year: Option<u16>,
    query: &str,
    hits: &[media::CatalogHit],
) -> CatalogMatchOutcome {
    let eligible: Vec<_> = hits
        .iter()
        .filter(|hit| hit.media.kind == wanted.kind && hit.media.tmdb_id.is_some())
        .filter(|hit| {
            effective_year.is_none_or(|year| hit.media.year.is_none_or(|found| found == year))
        })
        .cloned()
        .collect();
    match find_best_catalog_match(query, effective_year, &eligible) {
        CatalogMatchOutcome::NoMatch => {}
        outcome => return outcome,
    }
    if eligible.len() > 5 {
        return CatalogMatchOutcome::NoMatch;
    }
    let enriched: Vec<_> = eligible
        .into_iter()
        .map(|mut hit| {
            let Some(id) = hit.media.tmdb_id.as_deref() else {
                return hit;
            };
            match catalog.details(wanted.kind, id) {
                Ok(Some(details))
                    if details.kind == wanted.kind
                        && details.tmdb_id == hit.media.tmdb_id
                        && effective_year
                            .is_none_or(|year| details.year.is_none_or(|found| found == year)) =>
                {
                    hit.media
                        .aliases
                        .extend(catalog_names(&details).map(str::to_string));
                    if hit.media.year.is_none() {
                        hit.media.year = details.year;
                    }
                }
                Err(error) => tracing::error!(%error, tmdb_id = %id, "扫描候选别名读取失败"),
                _ => {}
            }
            hit
        })
        .collect();
    find_best_catalog_match(query, effective_year, &enriched)
}

fn find_best_catalog_match(
    title: &str,
    year: Option<u16>,
    hits: &[media::CatalogHit],
) -> CatalogMatchOutcome {
    let norm_target = normalize_title(title);
    if norm_target.is_empty() {
        return CatalogMatchOutcome::NoMatch;
    }
    let eligible: Vec<_> = hits
        .iter()
        .filter(|hit| hit.media.tmdb_id.is_some())
        .filter(|hit| year.is_none_or(|target| hit.media.year.is_none_or(|found| found == target)))
        .collect();
    let exact: Vec<_> = eligible
        .iter()
        .copied()
        .filter(|hit| catalog_names(&hit.media).any(|name| normalize_title(name) == norm_target))
        .collect();
    // Prefer the known year; when multiple exact hits still collide in the same year,
    // only pick a dominant mainstream release and report Ambiguous otherwise.
    if let Some(target_year) = year {
        let dated: Vec<_> = exact
            .iter()
            .copied()
            .filter(|hit| hit.media.year == Some(target_year))
            .collect();
        if !dated.is_empty() {
            return resolve_exact_candidates(&dated, true);
        }
    }
    if !exact.is_empty() {
        let all_same_known_year = exact
            .first()
            .and_then(|h| h.media.year)
            .is_some_and(|y| exact.iter().all(|h| h.media.year == Some(y)));
        return resolve_exact_candidates(&exact, all_same_known_year);
    }
    // Partial names are only safe when the catalog itself has a single candidate.
    if eligible.len() == 1
        && catalog_names(&eligible[0].media).any(|name| {
            let name = normalize_title(name);
            !name.is_empty() && (name.contains(&norm_target) || norm_target.contains(&name))
        })
    {
        return CatalogMatchOutcome::Matched {
            hit: Box::new(eligible[0].clone()),
            disambiguated_from: Vec::new(),
        };
    }

    CatalogMatchOutcome::NoMatch
}

fn resolve_exact_candidates(
    hits: &[&media::CatalogHit],
    allow_same_year_primary: bool,
) -> CatalogMatchOutcome {
    let deduped = dedup_candidates_by_tmdb(hits);
    if deduped.is_empty() {
        return CatalogMatchOutcome::NoMatch;
    }
    if deduped.len() == 1 {
        return CatalogMatchOutcome::Matched {
            hit: Box::new(deduped.into_iter().next().unwrap()),
            disambiguated_from: Vec::new(),
        };
    }
    if allow_same_year_primary && let Some(primary) = select_dominant_primary(&deduped) {
        return CatalogMatchOutcome::Matched {
            hit: Box::new(primary),
            disambiguated_from: deduped,
        };
    }
    CatalogMatchOutcome::Ambiguous {
        candidates: deduped,
    }
}

/// Deduplicate candidates sharing the same `(kind, tmdb_id)` while preserving
/// first-seen order and preferring the entry with richer signal/artwork.
fn dedup_candidates_by_tmdb(hits: &[&media::CatalogHit]) -> Vec<media::CatalogHit> {
    let mut order: Vec<(domain::MediaKind, String)> = Vec::new();
    let mut best_by_key: HashMap<(domain::MediaKind, String), media::CatalogHit> = HashMap::new();
    for hit in hits {
        let Some(tmdb_id) = hit.media.tmdb_id.clone() else {
            continue;
        };
        let key = (hit.media.kind, tmdb_id);
        match best_by_key.get_mut(&key) {
            Some(existing) => {
                if candidate_richness(hit) > candidate_richness(existing) {
                    *existing = (*hit).clone();
                }
            }
            None => {
                order.push(key.clone());
                best_by_key.insert(key, (*hit).clone());
            }
        }
    }
    order
        .into_iter()
        .filter_map(|key| best_by_key.remove(&key))
        .collect()
}

fn candidate_richness(hit: &media::CatalogHit) -> (u64, u8) {
    let votes = hit.vote_count.unwrap_or(0);
    let art = u8::from(hit.poster_path.is_some()) + u8::from(hit.backdrop_path.is_some());
    (votes, art)
}

/// Conservative disambiguation for exact same-name + same-year collisions:
/// only succeeds when exactly one candidate is a clear mainstream release
/// (real votes, positive rating, full poster+backdrop artwork) and every
/// competing candidate has zero votes and lacks backdrop or has at most 1/5 of its measured popularity.
fn select_dominant_primary(candidates: &[media::CatalogHit]) -> Option<media::CatalogHit> {
    const MIN_PRIMARY_VOTES: u64 = 5;
    const MIN_POPULARITY_RATIO: f32 = 5.0;

    let mut primaries = candidates.iter().enumerate().filter(|(_, hit)| {
        hit.vote_count.unwrap_or(0) >= MIN_PRIMARY_VOTES
            && hit.rating.unwrap_or(0.0) > 0.0
            && hit.poster_path.is_some()
            && hit.backdrop_path.is_some()
    });
    let (primary_idx, primary) = primaries.next()?;
    if primaries.next().is_some() {
        return None;
    }
    let dominates_all = candidates
        .iter()
        .enumerate()
        .filter(|(idx, _)| *idx != primary_idx)
        .all(|(_, other)| {
            other.vote_count == Some(0)
                && (other.backdrop_path.is_none()
                    || primary
                        .popularity
                        .zip(other.popularity)
                        .is_some_and(|(primary, other)| {
                            primary.is_finite()
                                && other.is_finite()
                                && primary > 0.0
                                && other >= 0.0
                                && primary >= other * MIN_POPULARITY_RATIO
                        }))
        });
    dominates_all.then(|| primary.clone())
}

pub(super) fn format_candidates(candidates: &[media::CatalogHit]) -> String {
    candidates
        .iter()
        .map(|hit| {
            let id = hit.media.tmdb_id.as_deref().unwrap_or("?");
            let year = hit
                .media
                .year
                .map(|y| y.to_string())
                .unwrap_or_else(|| "未知年份".to_string());
            let votes = hit
                .vote_count
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".to_string());
            let pop = hit
                .popularity
                .map(|p| format!("{p:.1}"))
                .unwrap_or_else(|| "-".to_string());
            format!(
                "tmdb:{id}《{}》({year}, votes={votes}, pop={pop})",
                hit.media.title
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn catalog_names(media: &Media) -> impl Iterator<Item = &str> {
    std::iter::once(media.title.as_str())
        .chain(media.original_title.as_deref())
        .chain(media.aliases.iter().map(String::as_str))
}

/// 当 Media 本身没有年份时，仅从作品自身所在目录（跳过纯季目录后的第一个非季父目录，
/// 如 `新生 (2024)`）补提取参考年份，绝不向上爬入分类目录或媒体库根路径误取容器年份。
pub(super) fn extract_year_from_path(sample_path: &Path) -> Option<u16> {
    let mut current = sample_path.parent();
    let mut depth = 0;
    while let Some(dir) = current {
        if depth >= 3 {
            break;
        }
        depth += 1;
        if let Some(name) = dir.file_name().and_then(|name| name.to_str())
            && !is_season_dir_name(name)
        {
            let parsed = release::parse(name);
            return (parsed.confidence != domain::Confidence::Low)
                .then_some(parsed.year)
                .flatten();
        }
        current = dir.parent();
    }
    None
}

/// 文件名标题优先；上层目录里和它不同的标题（常见是中文别名）作为后续搜索词。
/// 纯季目录（如 `Season 1`、`Specials`、`S01`）不作为搜索词。
pub(super) fn search_queries(title: &str, sample_path: &Path) -> Vec<String> {
    let mut queries = vec![title.to_string()];
    let mut current = sample_path.parent();
    let mut depth = 0;
    while let Some(dir) = current {
        if depth >= 4 {
            break;
        }
        depth += 1;
        if let Some(name) = dir.file_name().and_then(|name| name.to_str())
            && !is_season_dir_name(name)
        {
            let parsed = release::parse(name);
            let candidate = parsed.title.trim();
            if parsed.confidence != domain::Confidence::Low
                && !candidate.is_empty()
                && normalize_title(candidate) != normalize_title(title)
                && !queries
                    .iter()
                    .any(|query| normalize_title(query) == normalize_title(candidate))
            {
                queries.push(candidate.to_string());
            }
        }
        current = dir.parent();
    }
    queries
}

fn is_season_dir_name(name: &str) -> bool {
    let trimmed = name.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower == "specials" || lower == "extras" {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("season") {
        let rest = rest.trim_start_matches([' ', '_', '-', '.']);
        return !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit());
    }
    if let Some(rest) = lower.strip_prefix('s') {
        return !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit());
    }
    if let Some(rest) = trimmed
        .strip_prefix('第')
        .and_then(|s| s.strip_suffix('季'))
    {
        let rest = rest.trim();
        return !rest.is_empty()
            && rest.chars().all(|c| {
                c.is_ascii_digit()
                    || matches!(
                        c,
                        '零' | '一'
                            | '二'
                            | '三'
                            | '四'
                            | '五'
                            | '六'
                            | '七'
                            | '八'
                            | '九'
                            | '十'
                            | '百'
                    )
            });
    }
    false
}

fn normalize_title(t: &str) -> String {
    t.chars()
        .filter(|c| {
            !c.is_whitespace()
                && !matches!(
                    *c,
                    '.' | '-'
                        | '_'
                        | ':'
                        | '：'
                        | '\u{200B}'
                        | '\u{200C}'
                        | '\u{200D}'
                        | '\u{2060}'
                        | '\u{FEFF}'
                )
        })
        .collect::<String>()
        .to_lowercase()
}

#[cfg(test)]
mod path_year_tests {
    use super::extract_year_from_path;
    use std::path::Path;

    #[test]
    fn extract_year_from_path_stops_at_work_dir_and_ignores_ancestor_category_year() {
        assert_eq!(
            extract_year_from_path(Path::new("/media/tv/2024新剧/某剧/Season 1/S01E01.mkv")),
            None
        );
        assert_eq!(
            extract_year_from_path(Path::new(
                "/media/tv/2024新剧/某剧 (2025)/Season 1/S01E01.mkv"
            )),
            Some(2025)
        );
        assert_eq!(
            extract_year_from_path(Path::new("/media/movies/2023合集/某片/movie.mkv")),
            None
        );
    }
}
