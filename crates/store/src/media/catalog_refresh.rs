//! Read-only candidate selection for the unified global `catalog_refresh` Job.
use std::collections::{HashMap, HashSet};

use domain::{MediaId, MediaKind, MetadataFields};

use crate::{Store, StoreError};

/// One `Media` eligible for periodic catalog metadata refresh.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogRefreshCandidate {
    pub media_id: MediaId,
    pub kind: MediaKind,
    pub in_library: bool,
    pub recent: bool,
    pub ongoing_tv: bool,
    pub active_subscribe: bool,
}

#[derive(Default)]
struct LibraryAgg {
    kind: Option<MediaKind>,
    max_added_ns: Option<i64>,
}

fn is_ended_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "ended" | "canceled" | "cancelled"
    )
}

/// Convert unix seconds into a UTC `"YYYY-MM-DD"` date string (Howard Hinnant algorithm).
fn utc_date_string(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

fn extract_status_and_end_date(details_json: &str) -> (Option<String>, Option<String>) {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(details_json) else {
        return (None, None);
    };
    let Some(fields_val) = val.get("fields") else {
        return (None, None);
    };
    let Ok(fields) = serde_json::from_value::<MetadataFields>(fields_val.clone()) else {
        return (None, None);
    };
    let status = fields.status.value().cloned();
    let end_date = fields.end_date.value().cloned();
    (status, end_date)
}

fn date_prefix(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.len() >= 10 {
        trimmed.get(..10)
    } else {
        None
    }
}

impl Store {
    /// Collect all non-Video, non-retired `Media` carrying a `tmdb` alias that
    /// qualify for the unified global `catalog_refresh` Job:
    /// 1. Published in a `ready` Library with `added_at_sort` within `recent_days` (`recent_days > 0`).
    /// 2. TV `Media` in a `ready` Library whose adopted `status` is not `Ended`/`Canceled`
    ///    (or absent), guarded by recent activity within `ongoing_activity_days` (recent add,
    ///    recent `end_date`, recent `media_episodes.air_date`, no dated episodes yet, or active subscribe).
    /// 3. Any `Media` in `active_subscribe_media_ids` (even if not yet in any Library).
    pub fn list_catalog_refresh_candidates(
        &self,
        now_secs: i64,
        recent_days: u32,
        include_ongoing_tv: bool,
        ongoing_activity_days: u32,
        active_subscribe_media_ids: &HashSet<MediaId>,
    ) -> Result<Vec<CatalogRefreshCandidate>, StoreError> {
        let recent_cutoff_ns = (recent_days > 0).then(|| {
            now_secs
                .saturating_sub(i64::from(recent_days).saturating_mul(86_400))
                .saturating_mul(1_000_000_000)
        });
        let activity_cutoff_ns = now_secs
            .saturating_sub(i64::from(ongoing_activity_days).saturating_mul(86_400))
            .saturating_mul(1_000_000_000);
        let activity_cutoff_date = utc_date_string(
            now_secs.saturating_sub(i64::from(ongoing_activity_days).saturating_mul(86_400)),
        );

        self.with_library_read(|conn| {
            // Eligible Media: non-retired, movie/tv, with at least one tmdb alias.
            let mut eligible: HashMap<MediaId, MediaKind> = HashMap::new();
            {
                let mut stmt = conn.library.prepare(
                    "SELECT m.media_id, m.kind
                     FROM media m
                     WHERE m.identity_state <> 'retired'
                       AND m.kind IN ('movie', 'tv')
                       AND EXISTS (
                           SELECT 1 FROM media_aliases a
                           WHERE a.media_id = m.media_id
                             AND a.source = 'tmdb'
                             AND a.kind = m.kind
                       )",
                )?;
                let rows =
                    stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
                for row in rows {
                    let (id_str, kind_str) = row?;
                    let Ok(media_id) = id_str.parse::<MediaId>() else {
                        continue;
                    };
                    let Ok(kind) = kind_str.parse::<MediaKind>() else {
                        continue;
                    };
                    eligible.insert(media_id, kind);
                }
            }
            if eligible.is_empty() {
                return Ok(Vec::new());
            }

            // Library items in ready Libraries.
            let mut in_lib: HashMap<MediaId, LibraryAgg> = HashMap::new();
            {
                let mut stmt = conn.library.prepare(
                    "SELECT i.media_id, i.kind, i.added_at_sort
                     FROM library_items i
                     JOIN libraries l ON l.library_id = i.library_id
                     WHERE l.lifecycle_state = 'ready'
                       AND i.kind IN ('movie', 'tv')",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })?;
                for row in rows {
                    let (id_str, kind_str, added_ns) = row?;
                    let Ok(media_id) = id_str.parse::<MediaId>() else {
                        continue;
                    };
                    if !eligible.contains_key(&media_id) {
                        continue;
                    }
                    let Ok(kind) = kind_str.parse::<MediaKind>() else {
                        continue;
                    };
                    let entry = in_lib.entry(media_id).or_default();
                    entry.kind = Some(kind);
                    entry.max_added_ns = Some(
                        entry
                            .max_added_ns
                            .map_or(added_ns, |prev| prev.max(added_ns)),
                    );
                }
            }

            // Work status / end_date for TV items (latest revision per media_id).
            let mut tv_meta: HashMap<MediaId, (Option<String>, Option<String>, i64)> =
                HashMap::new();
            let mut ep_air_dates: HashMap<MediaId, Option<String>> = HashMap::new();
            if include_ongoing_tv {
                let mut stmt = conn.library.prepare(
                    "SELECT mm.media_id, mm.details_json, mm.revision
                     FROM media_metadata mm
                     JOIN media m ON m.media_id = mm.media_id
                     WHERE m.kind = 'tv' AND m.identity_state <> 'retired'",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })?;
                for row in rows {
                    let (id_str, details_json, rev) = row?;
                    let Ok(media_id) = id_str.parse::<MediaId>() else {
                        continue;
                    };
                    if !in_lib.contains_key(&media_id) {
                        continue;
                    }
                    let (status, end_date) = extract_status_and_end_date(&details_json);
                    let replace = tv_meta
                        .get(&media_id)
                        .is_none_or(|(_, _, prev_rev)| rev >= *prev_rev);
                    if replace {
                        tv_meta.insert(media_id, (status, end_date, rev));
                    }
                }

                let mut ep_stmt = conn.library.prepare(
                    "SELECT media_id, MAX(NULLIF(substr(trim(air_date), 1, 10), ''))
                     FROM media_episodes
                     WHERE air_date IS NOT NULL AND trim(air_date) <> ''
                     GROUP BY media_id",
                )?;
                let ep_rows = ep_stmt.query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                })?;
                for row in ep_rows {
                    let (id_str, max_date) = row?;
                    if let Ok(media_id) = id_str.parse::<MediaId>() {
                        ep_air_dates.insert(media_id, max_date);
                    }
                }
            }

            let mut out = Vec::new();
            for (media_id, kind) in eligible {
                let lib = in_lib.get(&media_id);
                let in_library = lib.is_some();
                let active_subscribe = active_subscribe_media_ids.contains(&media_id);
                let max_added_ns = lib.and_then(|l| l.max_added_ns);
                let recent = recent_cutoff_ns
                    .zip(max_added_ns)
                    .is_some_and(|(cutoff, added)| added >= cutoff);
                let ongoing_tv = if include_ongoing_tv && in_library && kind == MediaKind::Tv {
                    let (status, end_date) = tv_meta
                        .get(&media_id)
                        .map(|(s, e, _)| (s.as_deref(), e.as_deref()))
                        .unwrap_or((None, None));
                    let not_ended = status
                        .filter(|s| !s.trim().is_empty())
                        .is_none_or(|s| !is_ended_status(s));
                    if not_ended {
                        let recent_add = max_added_ns.is_some_and(|a| a >= activity_cutoff_ns);
                        let recent_end_date = end_date
                            .and_then(date_prefix)
                            .is_some_and(|d| d >= activity_cutoff_date.as_str());
                        let ep_active = match ep_air_dates.get(&media_id).and_then(|d| d.as_deref())
                        {
                            Some(max_ep_date) => max_ep_date >= activity_cutoff_date.as_str(),
                            None => true,
                        };
                        active_subscribe || recent_add || recent_end_date || ep_active
                    } else {
                        false
                    }
                } else {
                    false
                };

                if recent || ongoing_tv || active_subscribe {
                    out.push(CatalogRefreshCandidate {
                        media_id,
                        kind,
                        in_library,
                        recent,
                        ongoing_tv,
                        active_subscribe,
                    });
                }
            }
            out.sort_by(|a, b| {
                b.recent
                    .cmp(&a.recent)
                    .then_with(|| b.ongoing_tv.cmp(&a.ongoing_tv))
                    .then_with(|| a.media_id.to_string().cmp(&b.media_id.to_string()))
            });
            Ok(out)
        })
    }
}
