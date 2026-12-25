use std::collections::HashMap;

use domain::SubscribeFacts;
use domain::{FileCoverage, LedgerId, Media, Subscribe, SubscribeId};
use filter::ScoredTorrent;
use store::ObservedPending;
use subscribe::{Added, RunInput, RunOutcome, collect_completed_recorded};

use crate::management::ApiState;

use super::decision::{ActiveTransfer, ensure_current};
use super::plan::{TransferPlan, resolve_transfer_plan, with_plan_write};
use super::publication::{observe_transfer_files, publish_transfer_file};
use super::recorder::{PlannedPublicationRecorder, PublicationRecorder};
use super::removals::{commit_round_removals, observe_round_removals};

fn attach_metadata_and_chapters(state: &ApiState, media: &Media, files: &[FileCoverage]) {
    for coverage in files {
        let path = coverage.file.path.as_path();
        crate::poster_fetch::attach_poster(state, media, path);
        crate::poster_fetch::attach_backdrop(state, media, path);
        crate::http::library_chapters::auto_generate_chapters(state, path);
    }
}

/// The download source this round recorded for a published file, if any. The
/// outcome owns the mapping, keyed by the file identity the reservation minted.
pub(crate) fn recorded_file_source(
    outcome: &RunOutcome,
    file_id: LedgerId,
) -> Option<&std::path::Path> {
    outcome
        .file_sources
        .iter()
        .find(|source| source.file_id == file_id)
        .map(|source| source.source.as_path())
}

/// The Subscribe slots a published file covers, as `mark_wanted_imported`
/// spells them: a whole-work unit is `(None, None)` (its `wanted_key` maps both
/// to `(-1, -1)`), an episode unit is its own `(season, episode)`.
pub(crate) fn wanted_slots(units: &[domain::UnitKey]) -> Vec<(Option<u32>, Option<u32>)> {
    units
        .iter()
        .map(|unit| {
            if unit.is_whole() {
                (None, None)
            } else {
                (Some(unit.season as u32), Some(unit.episode as u32))
            }
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn commit_transfer_outcome(
    state: &ApiState,
    subscribe: &Subscribe,
    baseline_facts: &SubscribeFacts,
    saved_facts: &SubscribeFacts,
    outcome: &RunOutcome,
    observed: &HashMap<String, ObservedPending>,
    lease: &crate::library_lifecycle::LibraryWorkLease,
    plan: &TransferPlan,
) -> Result<Vec<domain::LibraryFile>, String> {
    let default_transfer_mode = {
        let store = state.store.as_ref();
        store.transfer_mode().unwrap_or_else(|_| "copy".into())
    };

    // Observe transfer modes outside Store lock
    let observations = observe_transfer_files(state, &outcome.files, &default_transfer_mode);
    let removed = observe_round_removals(state, plan, subscribe, saved_facts, outcome)?;

    // Commit replacement file/source mapping and facts in a short Store section
    let mut published = Vec::with_capacity(outcome.files.len());
    {
        let guard = state.subscribe_guard(subscribe.id);
        let _guard = guard.lock();
        let store = state.store.as_ref();
        ensure_current(state, store, subscribe)?;
        // Publication already validated the pre-publication fingerprint before
        // each reservation; the scoped fingerprint now reflects this round's
        // own published rows, so only the untouched plan parts are re-checked.
        with_plan_write(
            store,
            lease,
            None,
            &std::collections::HashSet::new(),
            plan,
            |db| {
                for (coverage, observation) in outcome.files.iter().zip(&observations) {
                    let path = coverage.file.path.to_string_lossy().to_string();
                    let source_path = recorded_file_source(outcome, coverage.file.file_id)
                        .map(|source| source.display().to_string());
                    let existing = db.file_coverage_by_path(&path).map_err(|e| e.to_string())?;
                    let identity_ok = existing
                        .as_ref()
                        .map(|existing| (existing.file.file_id, existing.file.media_id))
                        == Some((coverage.file.file_id, coverage.file.media_id));
                    let source_ok = db
                        .ledger_source_path_matches(&path, source_path.as_deref())
                        .map_err(|e| e.to_string())?;
                    if !identity_ok || !source_ok {
                        return Err(format!("Transfer reservation missing or replaced: {path}"));
                    }
                    published.push(
                        publish_transfer_file(
                            db,
                            &plan.library_id,
                            plan.config_revision,
                            coverage,
                            source_path.as_deref().map(std::path::Path::new),
                            observation,
                        )
                        .map_err(|e| e.to_string())?,
                    );
                }
                commit_round_removals(state, db, &plan.library_id, &removed)?;

                for coverage in &outcome.files {
                    let path = coverage.file.path.to_string_lossy().to_string();
                    db.clear_ledger_missing(&path).map_err(|error| {
                        tracing::error!(path = %path, %error, "清理 Library 缺失标记失败");
                        error.to_string()
                    })?;
                }
                Ok(())
            },
        )?;

        store
            .save_subscribe_facts_diff(subscribe.id, baseline_facts, &outcome.facts)
            .map_err(|e| e.to_string())?;

        let now = crate::job_loop::unix_now();
        for coverage in &outcome.files {
            for (season, episode) in wanted_slots(&coverage.units) {
                store
                    .mark_wanted_imported(subscribe.id, season, episode, now)
                    .map_err(|e| e.to_string())?;
            }
        }
        for (enclosures, rejected) in [
            (&outcome.transferred_enclosures, false),
            (&outcome.rejected_enclosures, true),
        ] {
            for enc in enclosures {
                if let Some(row) = observed.get(enc) {
                    store
                        .settle_observed_collection(subscribe.id, row, rejected)
                        .map_err(|e| e.to_string())?;
                }
            }
        }
    }

    // A capped wait updates only the operation whose source was probed.
    let awaiting = outcome.awaiting_probe_enclosures.iter().filter_map(|enc| {
        let owner = observed.get(enc)?.operation_id.as_deref()?;
        Some((enc.as_str(), owner))
    });
    let exhausted = crate::probe_wait::exhausted_probe_waits(state, subscribe.id, awaiting);
    crate::probe_wait::notify_exhausted_probe_waits_for(state, subscribe.id, &exhausted);
    crate::http::file_delete::retry_queued_deletions_for_state(state).map_err(|e| e.to_string())?;
    Ok(published)
}

fn load_transfer_context(
    state: &ApiState,
    subscribe: &Subscribe,
) -> Result<
    (
        Media,
        domain::Filter,
        SubscribeFacts,
        Option<domain::Filter>,
        store::ReadFingerprint,
        store::SubscribeLibrarySnapshot,
    ),
    String,
> {
    let (media, filter, wash_filter) = {
        let store = state.store.as_ref();
        let media = store
            .get_media(subscribe.media_id)
            .map_err(|e| e.to_string())?
            .ok_or("Media not found")?;
        let filter = store
            .get_filter(subscribe.filter_id)
            .map_err(|e| e.to_string())?
            .ok_or("Filter not found")?;
        let wash_filter = subscribe
            .wash_cut_filter_id
            .map(|fid| store.get_filter(fid))
            .transpose()
            .map_err(|e| e.to_string())?
            .flatten()
            .or_else(|| store.get_filter(subscribe.filter_id).ok().flatten());
        (media, filter, wash_filter)
    };
    let obs = crate::subscribe_library_read::observe_subscribe_library_facts(
        state, subscribe, media.kind,
    )?;
    if obs.read_failed_in_scope(subscribe) {
        return Err("暂时无法确认订阅现有文件，推迟本轮转存".into());
    }
    Ok((
        media,
        filter,
        obs.facts,
        wash_filter,
        obs.fingerprint,
        obs.snapshot,
    ))
}

/// D-M3: hand persisted info hashes back to the (possibly fresh) clients so
/// label-less Transmission tasks stay collectable across restarts.
fn restore_identities(
    routed: &crate::delivery::RoutedDownloader<'_>,
    pending: &HashMap<String, ObservedPending>,
) {
    for row in pending.values() {
        let item = &row.pending;
        if let Some(hash) = row.info_hash.as_deref() {
            use downloader::Downloader as _;
            if let Err(error) = routed.remember_identity(&item.torrent, hash) {
                tracing::warn!(torrent = %item.torrent.title, %error, "恢复下载器任务身份失败");
            }
        }
    }
}

fn filter_matched_pending(
    subscribe: &Subscribe,
    media: &Media,
    pending: &[ObservedPending],
    absolute: Option<&subscribe::AbsoluteEpisodes>,
) -> Vec<ScoredTorrent> {
    pending
        .iter()
        .filter_map(|row| {
            let pending = &row.pending;
            let release = pending
                .release_override
                .clone()
                .unwrap_or_else(|| release::parse(&pending.torrent.title));
            // G-H2b: absolute episode numbers → catalog season + episode.
            let release = absolute.map_or_else(|| release.clone(), |map| map.apply(&release));
            if !subscribe::candidate_matches_subscribe(subscribe, media, &release) {
                tracing::error!(subscribe_id = %subscribe.id, media = %media.title,
                    torrent = %pending.torrent.title, "拒绝转存与订阅不匹配的待处理种子");
                return None;
            }
            Some(ScoredTorrent {
                release,
                torrent: pending.torrent.clone(),
                score: row.score,
            })
        })
        .collect()
}

fn build_added_input<'a>(
    input: RunInput<'a, crate::delivery::RoutedDownloader<'a>>,
    chosen: Vec<ScoredTorrent>,
) -> Added<'a, crate::delivery::RoutedDownloader<'a>> {
    Added {
        input,
        chosen,
        add_errors: Vec::new(),
        rejected: Vec::new(),
        outcome: subscribe::RunOutcome {
            facts: Default::default(),
            files: Vec::new(),
            file_sources: Vec::new(),
            removed_paths: Vec::new(),
            completed: false,
            transferred_enclosures: Vec::new(),
            rejected_enclosures: Vec::new(),
            awaiting_probe_enclosures: Vec::new(),
            collection_errors: Vec::new(),
            submission_errors: Vec::new(),
            torrents_added: Vec::new(),
            deferred_enclosures: Vec::new(),
            unknown_enclosures: Vec::new(),
            submitted_meta: Default::default(),
        },
        broken: Vec::new(),
        deferred: Vec::new(),
        select_deferred: Vec::new(),
        unknown: Vec::new(),
        submitted_meta: Default::default(),
    }
}

/// Join existing Library work before observing facts or acquiring our own lease.
/// In particular, a first scan must not claim a just-published Transfer file while
/// probing is still running and before its authoritative ledger row is committed.
fn wait_for_transfer_library(state: &ApiState, library_id: &str) -> Result<bool, String> {
    let started = std::time::Instant::now();
    let runtime = tokio::runtime::Handle::try_current().map_err(|error| error.to_string())?;
    // Match the Library lifecycle drain budget; never hold Store while waiting.
    let idle = runtime.block_on(async {
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            state.wait_library_idle(library_id),
        )
        .await
        .is_ok()
    });
    if !idle {
        tracing::warn!(
            library_id,
            elapsed_ms = started.elapsed().as_millis(),
            "Library 工作尚未结束，保留待处理下载供下一轮 Transfer 重试"
        );
    }
    Ok(idle)
}

/// Load this subscription's pending rows, releasing tasks that provably
/// vanished from the client. `None` means there is nothing to transfer.
fn load_pending_transfer(
    state: &ApiState,
    subscribe_id: SubscribeId,
) -> Result<Option<(Subscribe, Vec<ObservedPending>)>, String> {
    let (subscribe, pending) = {
        let guard = state.subscribe_guard(subscribe_id);
        let _guard = guard.lock();
        if state.subscribe_is_deleting(subscribe_id) {
            return Ok(None);
        }
        let Some(subscribe) = state
            .store
            .get_subscribe(subscribe_id)
            .map_err(|error| error.to_string())?
        else {
            tracing::info!(%subscribe_id, "订阅已不存在，跳过 Transfer");
            return Ok(None);
        };
        // In-flight/Unknown rows occupy the slot but cannot supply files.
        let pending = state
            .store
            .observe_pending(Some(subscribe_id))
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|(_, row)| row)
            .filter(|row| row.pending.submitted_at.is_some())
            .collect();
        (subscribe, pending)
    };
    // H3: release rows whose task provably vanished from the client, so a
    // slot never stays blocked just because nobody opened the task center.
    let pending = crate::pending_reconcile::reconcile_subscribe(state, &subscribe, pending);
    crate::selective_files::retry_deferred(state, &subscribe, &pending);

    if pending.is_empty() {
        return Ok(None);
    }
    Ok(Some((subscribe, pending)))
}

/// Outcome of one guarded Transfer attempt.
enum Attempt {
    Done,
    /// The target Library changed or became busy after we waited for it idle.
    Retarget,
}

/// Blocking-context entry: wait for the target Library to go idle **without** any
/// Subscribe/Store lock held, then re-lock, re-read and re-validate before acting.
pub fn transfer_one(state: &ApiState, subscribe_id: SubscribeId) -> Result<(), String> {
    let Some(_active) = ActiveTransfer::begin(state, subscribe_id) else {
        tracing::debug!(%subscribe_id, "Transfer round already active");
        return Ok(());
    };
    for _ in 0..3 {
        let Some(library_id) = prepare_transfer_target(state, subscribe_id)? else {
            return Ok(());
        };
        if !wait_for_transfer_library(state, &library_id)? {
            return Ok(());
        }
        match transfer_after_idle(state, subscribe_id, &library_id)? {
            Attempt::Done => return Ok(()),
            Attempt::Retarget => continue,
        }
    }
    tracing::warn!(%subscribe_id, "Transfer 目标库持续变化或忙碌，保留待处理下载供下一轮重试");
    Ok(())
}

/// Lock-free pre-read of the Library the Transfer would publish into.
fn prepare_transfer_target(
    state: &ApiState,
    subscribe_id: SubscribeId,
) -> Result<Option<String>, String> {
    let Some(subscribe) = state
        .store
        .get_subscribe(subscribe_id)
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let media = state
        .store
        .get_media(subscribe.media_id)
        .map_err(|error| error.to_string())?
        .ok_or("Media not found")?;
    Ok(Some(
        resolve_transfer_plan(state, &media, &subscribe)?.library_id,
    ))
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn acquire_transfer_lease_and_destinations(
    state: &ApiState,
    subscribe: &Subscribe,
    media: &Media,
    plan: &TransferPlan,
    destination_library: domain::LibraryId,
    absolute: Option<&subscribe::AbsoluteEpisodes>,
    routed: &crate::delivery::RoutedDownloader<'_>,
    chosen: &[ScoredTorrent],
) -> Result<
    Option<(
        crate::library_lifecycle::LibraryWorkLease,
        Vec<subscribe::collection_destinations::DestinationMapping>,
        std::collections::HashMap<std::path::PathBuf, std::path::PathBuf>,
    )>,
    String,
> {
    if !crate::plugins::transfer_rename::has_transfer_rename_subscribers(state) {
        let Ok(library_lease) = state.acquire_library_work(&plan.library_id) else {
            return Ok(None);
        };
        library_lease.control().check().map_err(|e| e.to_string())?;
        let destinations = routed.imported_destinations().map_err(|e| e.to_string())?;
        return Ok(Some((
            library_lease,
            destinations,
            std::collections::HashMap::new(),
        )));
    }

    let destinations = routed.imported_destinations().map_err(|e| e.to_string())?;
    let renamed_destinations = crate::plugins::transfer_rename::plan_subscribe_renamed_destinations(
        state,
        subscribe,
        media,
        destination_library,
        &plan.root,
        Some(&plan.naming),
        plan.mode,
        absolute,
        routed,
        chosen,
        &destinations,
    );
    let Ok(library_lease) = state.acquire_library_work(&plan.library_id) else {
        return Ok(None);
    };
    library_lease.control().check().map_err(|e| e.to_string())?;
    Ok(Some((library_lease, destinations, renamed_destinations)))
}

fn transfer_after_idle(
    state: &ApiState,
    subscribe_id: SubscribeId,
    waited_library: &str,
) -> Result<Attempt, String> {
    if state.subscribe_is_deleting(subscribe_id) {
        tracing::info!(subscribe_id = %subscribe_id, "订阅正在删除中，跳过 Transfer");
        return Ok(Attempt::Done);
    }
    crate::http::file_delete::retry_queued_deletions_for_state(state).map_err(|e| e.to_string())?;

    let Some((subscribe, pending)) = load_pending_transfer(state, subscribe_id)? else {
        return Ok(Attempt::Done);
    };

    let media = state
        .store
        .get_media(subscribe.media_id)
        .map_err(|error| error.to_string())?
        .ok_or("Media not found")?;
    let plan = resolve_transfer_plan(state, &media, &subscribe)?;
    if plan.library_id != waited_library {
        return Ok(Attempt::Retarget);
    }
    let (media, filter, facts, wash_filter, observation_fingerprint, snapshot) =
        load_transfer_context(state, &subscribe)?;
    let absolute = crate::season_check::absolute_map(
        state,
        &media,
        pending.iter().map(|p| p.pending.torrent.title.as_str()),
    );
    let chosen = filter_matched_pending(&subscribe, &media, &pending, absolute.as_ref());
    let pending: HashMap<_, _> = pending
        .into_iter()
        .map(|row| (row.pending.torrent.enclosure.clone(), row))
        .collect();
    let routed =
        crate::delivery::RoutedDownloader::with_observed_pending(state, &subscribe, &pending);
    restore_identities(&routed, &pending);
    let destination_library: domain::LibraryId = plan
        .library_id
        .parse()
        .map_err(|error| format!("Library id {} 无法作为目标身份: {error}", plan.library_id))?;
    let Some((library_lease, destinations, renamed_destinations)) =
        acquire_transfer_lease_and_destinations(
            state,
            &subscribe,
            &media,
            &plan,
            destination_library,
            absolute.as_ref(),
            &routed,
            &chosen,
        )?
    else {
        return Ok(Attempt::Retarget);
    };
    tracing::info!(%subscribe_id, pending_count = chosen.len(), "Transfer 开始");

    let baseline_facts = facts.clone();
    let added = build_added_input(
        RunInput {
            subscribe: &subscribe,
            media: &media,
            filter: &filter,
            wash_filter: wash_filter.as_ref(),
            torrents: Vec::new(),
            facts,
            search_keywords: Vec::new(),
            downloader: &routed,
            library_root: &plan.root,
            library_id: Some(destination_library),
            root_id: Some(plan.root_id.clone()),
            config_revision: Some(plan.config_revision),
            transfer_mode: plan.mode,
            scrape: plan.nfo,
            hooks: None,
            policy_hooks: None,
            submitter: None,
            naming: Some(&plan.naming),
            preserve_removed: true,
            overlap: Default::default(),
            absolute: absolute.as_ref(),
            renamed_destinations,
        },
        chosen,
    );

    // M7: do not start writing library files for a subscription being deleted.
    if state.subscribe_is_deleting(subscribe_id) {
        tracing::warn!(subscribe_id = %subscribe_id, "订阅已被预留删除，跳过 Transfer");
        return Ok(Attempt::Done);
    }
    publish_and_commit_transfer(
        state,
        subscribe_id,
        &subscribe,
        &media,
        &baseline_facts,
        added,
        &pending,
        &destinations,
        &library_lease,
        &plan,
        observation_fingerprint,
        snapshot,
    )
    .map(|()| Attempt::Done)
}

#[allow(clippy::too_many_arguments)]
fn publish_and_commit_transfer<'a>(
    state: &ApiState,
    subscribe_id: SubscribeId,
    subscribe: &Subscribe,
    media: &Media,
    baseline_facts: &SubscribeFacts,
    added: Added<'a, crate::delivery::RoutedDownloader<'a>>,
    observed: &HashMap<String, ObservedPending>,
    destinations: &[subscribe::collection_destinations::DestinationMapping],
    library_lease: &crate::library_lifecycle::LibraryWorkLease,
    plan: &TransferPlan,
    observation_fingerprint: store::ReadFingerprint,
    snapshot: store::SubscribeLibrarySnapshot,
) -> Result<(), String> {
    let known: std::collections::HashSet<std::path::PathBuf> = destinations
        .iter()
        .map(|m| m.destination_path.clone())
        .collect();
    // D-M2: hardlink fallback policy and fallback counting for this round.
    let fallbacks_before = arm_hardlink_fallback(state);
    let recorder = PlannedPublicationRecorder::new(
        PublicationRecorder {
            state,
            subscribe,
            lease: library_lease,
            fingerprint: observation_fingerprint,
            snapshot,
        },
        plan,
    )
    .with_pending_observations(observed);
    let outcome = collect_completed_recorded(
        added,
        &library::Ffprobe::default(),
        destinations,
        library_lease.control(),
        Some(&recorder),
    )
    .map_err(|e| e.to_string())?;
    commit_transfer_round(
        state,
        subscribe_id,
        subscribe,
        media,
        baseline_facts,
        &recorder.recorder.snapshot.saved,
        &outcome,
        observed,
        library_lease,
        plan,
        &known,
        fallbacks_before,
    )
}

/// D-M2: apply this round's hardlink fallback policy; returns the counter baseline.
fn arm_hardlink_fallback(state: &ApiState) -> u64 {
    let fallback_copy = state
        .store
        .get_setting(crate::settings_keys::LIBRARY_HARDLINK_FALLBACK)
        .ok()
        .flatten()
        .is_none_or(|value| value.trim() != "fail");
    library::set_hardlink_fallback_copy(fallback_copy);
    library::hardlink_fallback_count()
}

/// Finish a collected round: abandon it if the subscription or its lease is
/// gone, otherwise commit it and report the result.
#[allow(clippy::too_many_arguments)]
fn commit_transfer_round(
    state: &ApiState,
    subscribe_id: SubscribeId,
    subscribe: &Subscribe,
    media: &Media,
    baseline_facts: &SubscribeFacts,
    saved_facts: &SubscribeFacts,
    outcome: &RunOutcome,
    observed: &HashMap<String, ObservedPending>,
    lease: &crate::library_lifecycle::LibraryWorkLease,
    plan: &TransferPlan,
    known: &std::collections::HashSet<std::path::PathBuf>,
    fallbacks_before: u64,
) -> Result<(), String> {
    if state.subscribe_is_deleting(subscribe_id) {
        tracing::warn!(subscribe_id = %subscribe_id, "Transfer 完成但订阅已被预留删除，取消提交并回滚本轮新文件");
        rollback_new_files(state, outcome, plan.mode, known);
        return Ok(());
    }

    if let Err(error) = lease.control().check() {
        rollback_new_files(state, outcome, plan.mode, known);
        return Err(error.to_string());
    }
    if plan.scrape {
        attach_metadata_and_chapters(state, media, &outcome.files);
    }

    lease.control().check().map_err(|e| e.to_string())?;
    let ledger_count = outcome.files.len();
    let published = commit_transfer_outcome(
        state,
        subscribe,
        baseline_facts,
        saved_facts,
        outcome,
        observed,
        lease,
        plan,
    )?;

    if media.tmdb_id.is_some() && !published.is_empty() && !lease.control().is_cancelled() {
        let published_paths: Vec<std::path::PathBuf> =
            published.iter().map(|file| file.path.clone()).collect();
        crate::catalog_refresh::refresh_intake_media(state, media, &published_paths);
    }

    crate::http::library::enqueue_probes_for_files(state, &published);
    let fallbacks = library::hardlink_fallback_count().saturating_sub(fallbacks_before);
    if fallbacks > 0 {
        tracing::warn!(%subscribe_id, fallbacks, "硬链接失败，已回退为复制");
        state
            .notifications()
            .publish(crate::notifications::events::transfer_hardlink_fallback(
                media.id,
                &media.title,
                fallbacks,
            ));
    }
    if ledger_count > 0 {
        let ep_range = crate::notifications::events::format_episode_range(&outcome.files);
        let quality = crate::notifications::events::extract_quality_summary(&outcome.files);
        state
            .notifications()
            .publish(crate::notifications::events::transfer_completed(
                media.id,
                &media.title,
                ep_range,
                ledger_count,
                quality,
                Some(subscribe.user_id),
            ));
    }
    crate::worker::notify_subscription_complete(state, subscribe, media, true)?;
    let transfer_errors: Vec<String> = outcome
        .collection_errors
        .iter()
        .chain(outcome.submission_errors.iter())
        .cloned()
        .collect();
    tracing::info!(%subscribe_id, ledger_count, imported_count = outcome.transferred_enclosures.len(),
        error_count = transfer_errors.len(), "Transfer 完成");
    if !transfer_errors.is_empty() {
        state
            .notifications()
            .publish(crate::notifications::events::transfer_failed(
                media.id,
                &media.title,
                &transfer_errors,
            ));
        return Err(format!(
            "{} file collection failure(s): {}",
            transfer_errors.len(),
            transfer_errors.join("; ")
        ));
    }
    Ok(())
}

/// M7: undo library files this abandoned round created. Only paths that were
/// not already known destinations before the round are touched. Hardlink /
/// Copy: delete the new file (the download keeps its data). Move: move the
/// file back to its download source; if that fails it is left in place.
fn rollback_new_files(
    state: &ApiState,
    outcome: &subscribe::RunOutcome,
    mode: Option<library::TransferMode>,
    known: &std::collections::HashSet<std::path::PathBuf>,
) {
    for coverage in &outcome.files {
        let path = coverage.file.path.clone();
        if known.contains(&path) || !path.exists() {
            continue;
        }
        let source =
            recorded_file_source(outcome, coverage.file.file_id).map(std::path::Path::to_path_buf);
        let result = match (mode, source) {
            (Some(library::TransferMode::Move), Some(source)) => {
                if source.exists() {
                    tracing::warn!(path = %path.display(), "回滚：Move 源路径已存在，保留库文件");
                    continue;
                }
                std::fs::rename(&path, &source)
            }
            (Some(library::TransferMode::Move), None) => {
                tracing::warn!(path = %path.display(), "回滚：Move 模式缺少源路径，保留库文件");
                continue;
            }
            _ => std::fs::remove_file(&path),
        };
        match result {
            Ok(()) => {
                tracing::info!(path = %path.display(), "回滚放弃提交的 Transfer 新文件");
                // The ledger row was reserved before publishing: drop it too.
                let ledger_path = path.to_string_lossy().to_string();
                if let Err(error) = state.store.delete_ledger_path(&ledger_path) {
                    tracing::warn!(path = %ledger_path, %error, "回滚时删除预留台账行失败");
                }
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "回滚 Transfer 新文件失败")
            }
        }
    }
}
