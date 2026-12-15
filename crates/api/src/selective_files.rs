//! F-1: when a pack is chosen only to fill some missing episodes, ask the
//! client to skip the files of episodes already owned or in flight.
//! Controlled by the global setting `subscribe.selective_files` (applies to
//! every subscription; there is no per-subscription switch). Off unless it
//! is `true`.

use std::collections::BTreeSet;

use downloader::{Downloader, SelectionTarget};
use store::{DeferredFileSelection, PendingSelectionCheck, PendingSelectionEvidence};

use crate::ApiState;

pub(crate) fn enabled(state: &ApiState) -> bool {
    state
        .store
        .get_setting(crate::settings_keys::SUBSCRIBE_SELECTIVE_FILES)
        .ok()
        .flatten()
        .is_some_and(|value| matches!(value.trim(), "true" | "1" | "on"))
}

/// Episodes of `release` that `facts` (owned + in flight before this run) lacks.
/// `None` when nothing should be deselected (movie, pure upgrade, all missing).
pub(crate) fn missing_episodes(
    subscribe: &domain::Subscribe,
    release: &domain::Release,
    facts: &domain::SubscribeFacts,
) -> Option<BTreeSet<(u32, u32)>> {
    let episodes: Vec<(u32, u32)> = subscribe::pending_slots(subscribe, release)
        .into_iter()
        .filter_map(|slot| match slot {
            (Some(season), Some(episode)) => Some((season, episode)),
            _ => None,
        })
        .collect();
    let missing: BTreeSet<_> = episodes
        .iter()
        .copied()
        .filter(|(s, e)| facts.get(Some(*s), Some(*e)).is_none())
        .collect();
    (!missing.is_empty() && missing.len() < episodes.len()).then_some(missing)
}

/// Keep a file unless it names only episodes outside `missing`. Files without a
/// recognisable episode (nfo, extras) are kept.
///
/// Review H-2: a file name without a season marker (`Show - E03.mkv`) parses
/// with the default season 1 (`season_inferred`). Such a file inherits the
/// season of its folder when the folder names one, else the subscribed season
/// (the season of `missing`), so a season-2 pack is not deselected wholesale.
///
/// Review M-6: without a folder season an absolute-numbered file
/// (`Show - 15.mkv`) is mapped onto the catalog seasons first; if that is not
/// possible and `missing` spans several seasons the file is kept.
pub(crate) fn keep_file(
    name: &str,
    missing: &BTreeSet<(u32, u32)>,
    absolute: Option<&subscribe::AbsoluteEpisodes>,
) -> bool {
    let mut parts: Vec<&str> = name.split(['/', '\\']).collect();
    let base = parts.pop().unwrap_or(name);
    let parsed = release::parse(base);
    let mut units = parsed.covered_episodes();
    if parsed.season_inferred {
        let folder_season = parts
            .iter()
            .rev()
            .map(|dir| release::parse(dir))
            .find(|dir| dir.season.is_some() && !dir.season_inferred)
            .and_then(|dir| dir.season);
        if folder_season.is_none()
            && let Some(map) = absolute
        {
            match map.remap(&parsed) {
                Ok(Some(mapped)) => {
                    let mapped = mapped.covered_episodes();
                    return mapped.is_empty() || mapped.iter().any(|unit| missing.contains(unit));
                }
                Err(_) => return true,
                Ok(None) => {}
            }
        }
        let seasons: BTreeSet<u32> = missing.iter().map(|(s, _)| *s).collect();
        let season = match (folder_season, seasons.len()) {
            (Some(season), _) => season,
            (None, 1) => *seasons.iter().next().expect("one season"),
            _ => return true,
        };
        for unit in &mut units {
            unit.0 = season;
        }
    }
    units.is_empty() || units.iter().any(|unit| missing.contains(unit))
}

fn encode(missing: &BTreeSet<(u32, u32)>) -> String {
    missing
        .iter()
        .map(|(s, e)| format!("{s}:{e}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn decode(raw: &str) -> BTreeSet<(u32, u32)> {
    raw.split(',')
        .filter_map(|pair| {
            let (s, e) = pair.split_once(':')?;
            Some((s.trim().parse().ok()?, e.trim().parse().ok()?))
        })
        .collect()
}

pub(crate) struct UnreadySelection {
    pub(crate) enclosure: String,
    pub(crate) operation_id: String,
    pub(crate) missing: String,
}

/// Apply selection to the exact confirmed delivery, not the enclosure's
/// current meaning in the Downloader. Preserve the owner of a deferred plan.
pub(crate) fn apply<D: Downloader + ?Sized>(
    state: &ApiState,
    subscribe: &domain::Subscribe,
    added: &subscribe::Added<'_, D>,
    facts: &domain::SubscribeFacts,
    absolute: Option<&subscribe::AbsoluteEpisodes>,
) -> Vec<UnreadySelection> {
    let mut deferred = Vec::new();
    for scored in &added.chosen {
        let enc = &scored.torrent.enclosure;
        let Some(meta) = added.submitted_meta.get(enc) else {
            continue;
        };
        let (Some(operation_id), Some(info_hash), Some(downloader_id), Some(missing)) = (
            meta.operation_id.as_deref(),
            meta.info_hash.as_deref(),
            meta.downloader_id,
            missing_episodes(subscribe, &scored.release, facts),
        ) else {
            continue;
        };
        let Ok(client) = crate::delivery::frozen_client_for_id(state, Some(downloader_id)) else {
            continue;
        };
        let check = PendingSelectionCheck {
            enclosure: enc,
            operation_id,
            info_hash,
            downloader_id,
            missing: None,
        };
        let Some(evidence) = selection_evidence(state, subscribe, client.as_ref(), &check) else {
            continue;
        };
        let still_current = || {
            selection_evidence(state, subscribe, client.as_ref(), &check).as_ref()
                == Some(&evidence)
        };
        // M-6: same rule as collect: only titles without a season marker.
        let absolute = absolute.filter(|_| !release::has_explicit_season(&scored.torrent.title));
        match client.select_files(
            &selection_target(info_hash, &evidence),
            &|name| keep_file(name, &missing, absolute),
            &still_current,
        ) {
            Ok(None) => {
                tracing::info!(torrent = %scored.torrent.title, "选择性下载：文件列表未就绪，待对账时重试");
                deferred.push(UnreadySelection {
                    enclosure: enc.clone(),
                    operation_id: operation_id.into(),
                    missing: encode(&missing),
                });
            }
            Ok(Some(skipped)) => {
                tracing::info!(torrent = %scored.torrent.title, skipped, "选择性下载：已跳过已有集的文件")
            }
            Err(error) => {
                tracing::warn!(torrent = %scored.torrent.title, %error, "选择性下载设置失败，整包下载")
            }
        }
    }
    deferred
}

/// Reconcile-time retry for deferred selections (metadata arrived later).
pub(crate) fn retry_deferred(
    state: &ApiState,
    expected: &domain::Subscribe,
    pending: &[store::ObservedPending],
) {
    let subscribe_id = expected.id;
    let deferred = match state.store.load_pending_selective(subscribe_id) {
        Ok(map) if !map.is_empty() => map,
        _ => return,
    };
    if !enabled(state) {
        return;
    }
    let media = state.store.get_media(expected.media_id).ok().flatten();
    for observed in pending {
        let enc = &observed.pending.torrent.enclosure;
        let Some(plan) = deferred
            .get(enc)
            .filter(|plan| observed.operation_id.as_deref() == Some(&plan.operation_id))
        else {
            continue;
        };
        let missing = decode(&plan.missing);
        let Ok(client) = crate::delivery::frozen_client_for_id(state, Some(plan.downloader_id))
        else {
            continue;
        };
        let absolute = media
            .as_ref()
            .filter(|_| !release::has_explicit_season(&plan.torrent_title))
            .and_then(|media| {
                crate::season_check::absolute_map(state, media, [plan.torrent_title.as_str()])
            });
        let check = PendingSelectionCheck {
            enclosure: enc,
            operation_id: &plan.operation_id,
            info_hash: &plan.info_hash,
            downloader_id: plan.downloader_id,
            missing: Some(&plan.missing),
        };
        let Some(evidence) = selection_evidence(state, expected, client.as_ref(), &check) else {
            continue;
        };
        let still_current = || {
            selection_evidence(state, expected, client.as_ref(), &check).as_ref() == Some(&evidence)
        };
        match client.select_files(
            &selection_target(&plan.info_hash, &evidence),
            &|name| keep_file(name, &missing, absolute.as_ref()),
            &still_current,
        ) {
            Ok(None) => {}
            Ok(Some(skipped)) => {
                tracing::info!(torrent = %plan.torrent_title, skipped, "选择性下载：元数据到达后已跳过已有集的文件");
                clear_if_current(state, expected, enc, plan);
            }
            Err(error) => {
                tracing::warn!(torrent = %plan.torrent_title, %error, "选择性下载重试失败")
            }
        }
    }
}

fn clear_if_current(
    state: &ApiState,
    expected: &domain::Subscribe,
    enclosure: &str,
    plan: &DeferredFileSelection,
) {
    let guard = state.subscribe_guard(expected.id);
    let _guard = guard.lock();
    let clear = || -> Result<(), store::StoreError> {
        if subscribe_is_current(state, expected)? {
            state.store.set_pending_selective_for_operation(
                expected.id,
                enclosure,
                &plan.operation_id,
                None,
            )?;
        }
        Ok(())
    };
    if let Err(error) = clear() {
        tracing::warn!(%error, subscribe_id = %expected.id, "清除待选择文件标记失败");
    }
}

fn selection_target<'a>(
    hash: &'a str,
    evidence: &'a PendingSelectionEvidence,
) -> SelectionTarget<'a> {
    SelectionTarget {
        hash,
        session_id: evidence.session_id.as_deref(),
        task_instance_id: evidence.task_instance_id.as_deref(),
        ownership_tag: Some(&evidence.ownership_tag),
    }
}

fn selection_evidence(
    state: &ApiState,
    expected: &domain::Subscribe,
    client: &dyn Downloader,
    check: &PendingSelectionCheck<'_>,
) -> Option<PendingSelectionEvidence> {
    let evidence = || {
        let guard = state.subscribe_guard(expected.id);
        let _guard = guard.lock();
        if !subscribe_is_current(state, expected)? {
            return Ok(None);
        }
        state.store.pending_selection_evidence(expected.id, check)
    };
    match evidence() {
        // No Subscribe or Store guard is held while asking the frozen client.
        Ok(recorded) => recorded.filter(|seen| {
            crate::download_service::client_matches_expected_endpoint(
                client,
                seen.endpoint.as_deref(),
            )
        }),
        Err(error) => {
            tracing::error!(subscribe_id=%expected.id, %error, "重新验证待选择文件任务失败");
            None
        }
    }
}

fn subscribe_is_current(
    state: &ApiState,
    expected: &domain::Subscribe,
) -> Result<bool, store::StoreError> {
    Ok(!state.subscribe_is_deleting(expected.id)
        && state.store.get_subscribe(expected.id)?.as_ref() == Some(expected))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review M-6: absolute numbers map onto the catalog season first.
    #[test]
    fn absolute_numbered_files_are_mapped_before_selection() {
        let map = subscribe::AbsoluteEpisodes::new(vec![(1, 12), (2, 12)]);
        let missing = BTreeSet::from([(2, 3)]);
        assert!(
            keep_file("Pack/Show Episode 15 1080p.mkv", &missing, Some(&map)),
            "15 = S02E03"
        );
        assert!(
            !keep_file("Pack/Show Episode 14 1080p.mkv", &missing, Some(&map)),
            "14 = S02E02 owned"
        );
        assert!(
            keep_file("Pack/Show Episode 99 1080p.mkv", &missing, Some(&map)),
            "unmappable: keep"
        );
    }

    #[test]
    fn keeps_missing_and_unknown_files() {
        let missing = BTreeSet::from([(1, 2)]);
        assert!(keep_file("Pack/Show.S01E02.1080p.mkv", &missing, None));
        assert!(!keep_file("Pack/Show.S01E01.1080p.mkv", &missing, None));
        assert!(keep_file("Pack/Show.nfo", &missing, None));
        // H-2: season-less names inherit the folder / subscribed season.
        let s2 = BTreeSet::from([(2, 3)]);
        assert!(keep_file("Show.S02/Show - E03.mkv", &s2, None));
        assert!(keep_file("Pack/Show - E03.mkv", &s2, None));
        assert!(!keep_file("Pack/Show - E01.mkv", &s2, None));
        let set = BTreeSet::from([(1, 2), (2, 10)]);
        // M-6: missing spans two seasons and no folder season: keep.
        assert!(keep_file("Pack/Show - E03.mkv", &set, None));
        assert_eq!(decode(&encode(&set)), set);
    }
}
