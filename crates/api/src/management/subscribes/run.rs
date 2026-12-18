mod admission;

pub(crate) use admission::ensure_current;

use std::str::FromStr;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use domain::{FetchMode, Filter, Media, Site, Subscribe, SubscribeId, UserId};
use serde_json::{Value, json};
use subscribe::RunInput;

use crate::blocking_budget::BlockingError;
use crate::delivery::RoutedDownloader;
use crate::http::subscriptions::ensure_subscribe_owner;
use crate::management::{ApiError, ApiState};

struct RunContext {
    subscribe: Subscribe,
    media: Media,
    filter: Filter,
    wash_filter: Option<Filter>,
    sites: Vec<Site>,
}

struct RunFactsObservation {
    facts: domain::SubscribeFacts,
    snapshot: store::SubscribeLibrarySnapshot,
}

pub(crate) async fn run_subscribe(
    State(state): State<ApiState>,
    axum::Extension(user_id): axum::Extension<UserId>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    // H-1: manual runs write pending rows and library files.
    if !state.instance_writable() {
        return Err(lifecycle_conflict(
            "instance.read_only",
            "数据目录由另一个实例占用，本实例为只读模式",
        ));
    }
    let state_for_work = state.clone();
    // 整段同步业务 pipeline（搜索 → 准入 → 海报）都在 blocking worker 上跑到
    // 结束：LibraryLease / 执行标记由闭包持有；订阅 guard 仅包住短 SQL 决策。
    let work = state
        .http_work
        .run_to_completion(move || {
            let id = parse_subscribe_id(&id)?;
            let is_admin = state_for_work
                .store
                .user_role(user_id)
                .is_ok_and(|role| role == "admin");
            run_subscribe_inner(&state_for_work, id, user_id).map_err(|err| {
                err.map_message(|msg| {
                    if is_admin {
                        hooks::sanitize_reason(msg)
                    } else {
                        hooks::redact_urls(msg)
                    }
                })
            })
        })
        .await;
    match work {
        Ok(result) => result,
        Err(BlockingError::Busy) => Err(ApiError::with(
            StatusCode::SERVICE_UNAVAILABLE,
            "runtime.busy",
            "服务繁忙，请重试".into(),
        )),
        Err(error) => Err(ApiError::internal(error.to_string())),
    }
}

fn run_subscribe_inner(
    state: &ApiState,
    id: SubscribeId,
    user_id: UserId,
) -> Result<Json<Value>, ApiError> {
    let search_context = load_search_context(state, id, user_id)?;
    reject_if_inactive(state, id, &search_context.subscribe)?;
    let (torrents, search_keywords) = fetch_torrents(state, id, &search_context)?;
    let torrents = crate::season_check::drop_misnumbered(
        state,
        &search_context.subscribe,
        &search_context.media,
        torrents,
    );
    let admitted = admit_after_search(state, id, user_id, torrents, search_keywords)?;
    if admitted.scrape {
        for coverage in &admitted.files {
            admitted
                .library_lease
                .control()
                .check()
                .map_err(|e| ApiError::internal(e.to_string()))?;
            let path = coverage.file.path.as_path();
            crate::poster_fetch::attach_poster(state, &admitted.media, path);
            crate::poster_fetch::attach_backdrop(state, &admitted.media, path);
        }
    }
    if !admitted.run_errors.is_empty() {
        return Err(ApiError::with(
            StatusCode::INTERNAL_SERVER_ERROR,
            "subscribe.run_failed",
            format!(
                "{} subscription processing failure(s): {}",
                admitted.run_errors.len(),
                admitted.run_errors.join("; ")
            ),
        ));
    }
    Ok(Json(json!({
        "ok": true,
        "data": {
            "completed": admitted.completed,
            "ledger_rows": admitted.ledger_rows,
        }
    })))
}

fn parse_subscribe_id(id: &str) -> Result<SubscribeId, ApiError> {
    SubscribeId::from_str(id)
        .map_err(|_| ApiError::invalid("subscribe.invalid", "invalid Subscribe id".into()))
}

fn load_owned_subscribe(
    state: &ApiState,
    id: SubscribeId,
    user_id: UserId,
) -> Result<(Subscribe, Media, Filter, Option<Filter>, Vec<Site>), ApiError> {
    let store = state.store.as_ref();
    let subscribe = store
        .get_subscribe(id)?
        .ok_or_else(|| ApiError::missing("subscription.missing", "Subscribe not found".into()))?;
    owner_or_missing(&store, &subscribe, user_id)?;
    let media = store
        .get_media(subscribe.media_id)?
        .ok_or_else(|| ApiError::missing("media.missing", "Media not found".into()))?;
    let filter = store
        .get_filter(subscribe.filter_id)?
        .ok_or_else(|| ApiError::missing("filter.missing", "Filter not found".into()))?;
    let wash_filter = subscribe
        .wash_cut_filter_id
        .map(|id| store.get_filter(id))
        .transpose()?
        .flatten();
    let sites = store.list_enabled_sites()?;
    Ok((subscribe, media, filter, wash_filter, sites))
}

fn owner_or_missing(
    store: &crate::Store,
    subscribe: &Subscribe,
    user_id: UserId,
) -> Result<(), ApiError> {
    ensure_subscribe_owner(store, subscribe, user_id)
        .map_err(|_| ApiError::missing("subscription.missing", "Subscribe not found".into()))
}

fn load_search_context(
    state: &ApiState,
    id: SubscribeId,
    user_id: UserId,
) -> Result<RunContext, ApiError> {
    let (subscribe, media, filter, wash_filter, sites) = load_owned_subscribe(state, id, user_id)?;
    Ok(RunContext {
        subscribe,
        media,
        filter,
        wash_filter,
        sites,
    })
}

fn reject_if_inactive(
    state: &ApiState,
    id: SubscribeId,
    subscribe: &Subscribe,
) -> Result<(), ApiError> {
    if state.subscribe_is_deleting(id) {
        return Err(lifecycle_conflict(
            "subscription.deleting",
            "订阅正在删除，无法运行",
        ));
    }
    if subscribe.tracking_state == "paused" {
        return Err(lifecycle_conflict(
            "subscription.paused",
            "订阅已暂停，无法运行",
        ));
    }
    Ok(())
}

fn lifecycle_conflict(code: &'static str, message: &str) -> ApiError {
    ApiError::with(StatusCode::CONFLICT, code, message.into())
}

struct AdmittedRun {
    media: Media,
    scrape: bool,
    completed: bool,
    ledger_rows: usize,
    files: Vec<domain::FileCoverage>,
    run_errors: Vec<String>,
    library_lease: crate::library_lifecycle::LibraryWorkLease,
}

fn admit_after_search(
    state: &ApiState,
    id: SubscribeId,
    user_id: UserId,
    torrents: Vec<domain::Torrent>,
    search_keywords: Vec<String>,
) -> Result<AdmittedRun, ApiError> {
    let (context, _active) = {
        let guard = state.subscribe_guard(id);
        let _guard = guard.lock();
        (
            reload_locked(state, id, user_id)?,
            admission::ActiveRun::begin(state, id)?,
        )
    };
    let routed = RoutedDownloader::new(state, Some(&context.subscribe));
    let (outcome, baseline, scrape, library_lease, plan) =
        execute(state, id, &context, &routed, torrents, search_keywords)?;
    let completed = outcome.completed;
    let ledger_rows = outcome.files.len();
    let files = outcome.files.clone();
    let run_errors = outcome
        .submission_errors
        .iter()
        .chain(outcome.collection_errors.iter())
        .cloned()
        .collect::<Vec<_>>();
    persist(
        state,
        &context.subscribe,
        &baseline,
        outcome,
        &library_lease,
        &plan,
    )?;
    Ok(AdmittedRun {
        media: context.media,
        scrape,
        completed,
        ledger_rows,
        files,
        run_errors,
        library_lease,
    })
}

fn reload_locked(
    state: &ApiState,
    id: SubscribeId,
    user_id: UserId,
) -> Result<RunContext, ApiError> {
    if state.subscribe_is_deleting(id) {
        tracing::info!(subscribe_id = %id, "订阅在搜索期间已删除，跳过下载提交");
        return Err(lifecycle_conflict(
            "subscription.deleting",
            "订阅正在删除，无法运行",
        ));
    }
    let (subscribe, media, filter, wash_filter, sites) = load_owned_subscribe(state, id, user_id)?;
    if subscribe.tracking_state == "paused" {
        tracing::info!(subscribe_id = %id, "订阅在搜索期间已暂停，跳过下载提交");
        return Err(lifecycle_conflict(
            "subscription.paused",
            "订阅已暂停，无法运行",
        ));
    }
    Ok(RunContext {
        subscribe,
        media,
        filter,
        wash_filter,
        sites,
    })
}

fn execute(
    state: &ApiState,
    id: SubscribeId,
    context: &RunContext,
    routed: &RoutedDownloader<'_>,
    mut torrents: Vec<domain::Torrent>,
    search_keywords: Vec<String>,
) -> Result<
    (
        subscribe::RunOutcome,
        RunFactsObservation,
        bool,
        crate::library_lifecycle::LibraryWorkLease,
        crate::worker::transfer::TransferPlan,
    ),
    ApiError,
> {
    exclude_pending(state, id, &mut torrents)?;
    crate::worker::finish_search::filter_active_defers(state, id, &mut torrents);
    let facts = load_run_facts(state, id, context)?;
    let plan =
        crate::worker::transfer::resolve_transfer_plan(state, &context.media, &context.subscribe)
            .map_err(ApiError::internal)?;
    let destinations = routed
        .imported_destinations()
        .map_err(|error| ApiError::internal(error.to_string()))?;
    let policy_binding = {
        let guard = state.subscribe_guard(id);
        let _guard = guard.lock();
        admission::ensure_current(state, &context.subscribe)?;
        let store = state.store.as_ref();
        if !store
            .library_accepts_work(&plan.library_id)
            .map_err(|e| ApiError::internal(e.to_string()))?
        {
            return Err(lifecycle_conflict(
                "library.unavailable",
                "目标媒体库不可写入",
            ));
        }
        validate_facts_observation(&store, context, &facts)?;
        store
            .subscribe_policy_binding(id)
            .map_err(|e| ApiError::internal(e.to_string()))?
    };
    let overlap = crate::worker::finish_search::overlap_policy(state);
    let absolute = crate::season_check::absolute_map(
        state,
        &context.media,
        torrents.iter().map(|t| t.title.as_str()),
    );
    let chooser = crate::pack_fallback::effective(state, &context.subscribe);
    let submitter = crate::download_service::LibraryCancelSubmitter::new(
        state.clone(),
        plan.library_id.clone(),
        id,
        None,
    )
    .with_expected_subscribe(Some(context.subscribe.clone()));
    let policy_hooks = crate::plugins::hooks_runtime::ApiSubscribeHooks::new(state.clone());
    let orphans = state.store.pending_operation_owners(id, "orphan")?;
    let added = subscribe::admit_and_add(RunInput {
        subscribe: &chooser,
        media: &context.media,
        filter: &context.filter,
        wash_filter: context.wash_filter.as_ref(),
        torrents,
        search_keywords,
        facts: facts.facts.clone(),
        downloader: routed,
        library_root: &plan.root,
        library_id: plan.library_id.parse().ok(),
        root_id: Some(plan.root_id.clone()),
        config_revision: Some(plan.config_revision),
        transfer_mode: plan.mode,
        scrape: plan.nfo,
        hooks: None,
        policy_hooks: Some(&policy_hooks),
        submitter: Some(&submitter),
        naming: Some(&plan.naming),
        preserve_removed: true,
        overlap,
        absolute: absolute.as_ref(),
        renamed_destinations: Default::default(),
    })?;
    admission::record_accepted(
        state,
        (&context.subscribe, &plan.library_id, &policy_binding),
        &added.broken,
        &orphans,
        added.select_deferred(),
    )?;
    let (outcome, library_lease) = collect_and_finalize_accepted(
        state,
        id,
        context,
        added,
        &destinations,
        absolute.as_ref(),
        &facts,
        &plan,
    )?;
    Ok((outcome, facts, plan.scrape, library_lease, plan))
}

#[allow(clippy::too_many_arguments)]
fn collect_and_finalize_accepted<'a>(
    state: &ApiState,
    id: SubscribeId,
    context: &RunContext,
    mut added: subscribe::Added<'a, RoutedDownloader<'a>>,
    destinations: &[subscribe::collection_destinations::DestinationMapping],
    absolute: Option<&subscribe::AbsoluteEpisodes>,
    facts: &RunFactsObservation,
    plan: &crate::worker::transfer::TransferPlan,
) -> Result<
    (
        subscribe::RunOutcome,
        crate::library_lifecycle::LibraryWorkLease,
    ),
    ApiError,
> {
    // Admission already recorded failed sources. Only rejections from this
    // collection may be applied below, never a stale enclosure-only failure.
    added.outcome.rejected_enclosures.clear();
    let observed = admission::observe_current_deliveries(&state.store, id, &mut added)?;
    let routed = RoutedDownloader::with_observed_pending(state, &context.subscribe, &observed);
    let mut added = admission::with_collection_downloader(added, &routed);
    if let Ok(destination_library) = plan.library_id.parse::<domain::LibraryId>() {
        added.input.renamed_destinations =
            crate::plugins::transfer_rename::plan_subscribe_renamed_destinations(
                state,
                &context.subscribe,
                &context.media,
                destination_library,
                &plan.root,
                Some(&plan.naming),
                plan.mode,
                absolute,
                added.input.downloader,
                &added.chosen,
                destinations,
            );
    }
    let library_lease = state
        .acquire_library_work(&plan.library_id)
        .map_err(ApiError::internal)?;
    {
        let guard = state.subscribe_guard(id);
        let _guard = guard.lock();
        admission::ensure_current(state, &context.subscribe)?;
        let store = state.store.as_ref();
        crate::worker::transfer::validate_transfer_plan(
            &store,
            &context.subscribe,
            &library_lease,
            &plan.fingerprint,
            plan,
        )
        .map_err(ApiError::internal)?;
    }
    let recorder = crate::worker::transfer::PlannedPublicationRecorder::new(
        crate::worker::transfer::PublicationRecorder {
            state,
            subscribe: &context.subscribe,
            lease: &library_lease,
            fingerprint: plan.fingerprint.clone(),
            snapshot: facts.snapshot.clone(),
        },
        plan,
    )
    .with_pending_observations(&observed);
    let outcome = subscribe::collect_completed_recorded(
        added,
        &library::Ffprobe::default(),
        destinations,
        library_lease.control(),
        Some(&recorder),
    )?;
    let outcome = finish_collection(state, context, outcome, &library_lease, plan)?;
    Ok((outcome, library_lease))
}

fn finish_collection(
    state: &ApiState,
    context: &RunContext,
    mut outcome: subscribe::RunOutcome,
    library_lease: &crate::library_lifecycle::LibraryWorkLease,
    plan: &crate::worker::transfer::TransferPlan,
) -> Result<subscribe::RunOutcome, ApiError> {
    if !outcome.submission_errors.is_empty() && outcome.torrents_added.is_empty() {
        return Err(
            subscribe::SubscribeError::Downloader(downloader::DownloaderError::Message(
                outcome.submission_errors.join("; "),
            ))
            .into(),
        );
    }
    library_lease
        .control()
        .check()
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let guard = state.subscribe_guard(context.subscribe.id);
    let _guard = guard.lock();
    admission::ensure_current(state, &context.subscribe)?;
    // Publication legitimately changes the file fingerprint. Revalidate the
    // Subscribe and publication-independent plan before publishing final facts.
    crate::worker::transfer::validate_committed_transfer_plan(
        state.store.as_ref(),
        &context.subscribe,
        library_lease,
        plan,
    )
    .map_err(ApiError::internal)?;
    outcome.facts.retain_owned();
    outcome.completed = subscribe::is_complete(&context.subscribe, &outcome.facts);
    Ok(outcome)
}

fn load_run_facts(
    state: &ApiState,
    id: SubscribeId,
    context: &RunContext,
) -> Result<RunFactsObservation, ApiError> {
    let existing = state.store.as_ref().load_pending(id)?;
    let observed = crate::subscribe_library_read::observe_subscribe_library_facts(
        state,
        &context.subscribe,
        context.media.kind,
    )
    .map_err(ApiError::internal)?;
    if observed.read_failed_in_scope(&context.subscribe) {
        return Err(ApiError::with(
            StatusCode::SERVICE_UNAVAILABLE,
            "subscribe.observation_failed",
            "暂时无法确认订阅现有文件，请稍后重试".into(),
        ));
    }
    // H4: same placeholder rule as the scheduled path (shared in subscribe).
    let releases = crate::worker::finish_search::pending_releases(&existing);
    let facts = subscribe::facts_with_pending(
        observed.facts,
        &releases,
        &context.subscribe,
        &context.media,
    );
    Ok(RunFactsObservation {
        facts,
        snapshot: observed.snapshot,
    })
}

fn validate_facts_observation(
    store: &store::Store,
    context: &RunContext,
    observed: &RunFactsObservation,
) -> Result<(), ApiError> {
    let current = store
        .subscribe_snapshot_is_current(&observed.snapshot, &Default::default())
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if !current {
        tracing::warn!(subscribe_id = %context.subscribe.id,
            "Subscribe facts source rows or ownership changed after filesystem observation");
        return Err(ApiError::internal(
            "Subscribe facts source changed during admission".into(),
        ));
    }
    Ok(())
}

fn fetch_torrents(
    state: &ApiState,
    id: SubscribeId,
    context: &RunContext,
) -> Result<(Vec<domain::Torrent>, Vec<String>), ApiError> {
    let snapshot = state.indexer.snapshot();
    let mut failures = Vec::new();
    let (torrents, keywords, succeeded) = match context.subscribe.fetch_mode {
        FetchMode::Search => {
            let (torrents, keywords, succeeded, search_failures) =
                crate::worker::search_torrents_for_subscribe_with_snapshot(
                    state,
                    &snapshot,
                    &context.sites,
                    &context.media,
                    &context.subscribe.coverage,
                );
            failures.extend(search_failures);
            (torrents, keywords, succeeded)
        }
        FetchMode::Rss => {
            let (torrents, succeeded, rss_failures) =
                crate::worker::rss_torrents_for_sites_with_snapshot(
                    state,
                    &snapshot,
                    &context.sites,
                );
            failures.extend(rss_failures);
            (torrents, Vec::new(), succeeded)
        }
        FetchMode::Both => {
            let (mut merged, keywords, search_succeeded, mut search_failures) =
                crate::worker::search_torrents_for_subscribe_with_snapshot(
                    state,
                    &snapshot,
                    &context.sites,
                    &context.media,
                    &context.subscribe.coverage,
                );
            let (rss_torrents, rss_succeeded, rss_failures) =
                crate::worker::rss_torrents_for_sites_with_snapshot(
                    state,
                    &snapshot,
                    &context.sites,
                );
            search_failures.extend(rss_failures);
            let mut seen: std::collections::HashSet<String> = merged
                .iter()
                .map(|torrent| torrent.enclosure.clone())
                .collect();
            merged.extend(
                rss_torrents
                    .into_iter()
                    .filter(|torrent| seen.insert(torrent.enclosure.clone())),
            );
            failures.extend(search_failures);
            (merged, keywords, search_succeeded || rss_succeeded)
        }
    };
    if succeeded {
        return Ok((torrents, keywords));
    }
    let clean_failures: Vec<String> = failures.iter().map(|f| hooks::sanitize_reason(f)).collect();
    let raw_message = format!("所有索引站点均搜索失败: {}", failures.join("; "));
    let log_message = format!("所有索引站点均搜索失败: {}", clean_failures.join("; "));
    tracing::error!(subscribe_id = %id, error = %log_message, "订阅搜索失败");
    Err(ApiError::with(
        StatusCode::INTERNAL_SERVER_ERROR,
        "subscribe.run_failed",
        raw_message,
    ))
}

fn exclude_pending(
    state: &ApiState,
    id: SubscribeId,
    torrents: &mut Vec<domain::Torrent>,
) -> Result<(), ApiError> {
    let existing = state.store.as_ref().load_pending(id)?;
    let rejected = state.store.as_ref().load_rejected_enclosures(id)?;
    let enclosures: std::collections::HashSet<&str> = existing
        .iter()
        .map(|(_, pending)| pending.torrent.enclosure.as_str())
        .chain(rejected.iter().map(String::as_str))
        .collect();
    let before = torrents.len();
    torrents.retain(|torrent| !enclosures.contains(torrent.enclosure.as_str()));
    if torrents.len() != before {
        tracing::debug!(subscribe_id = %id, skipped = before - torrents.len(), "跳过已在下载中的 Torrent");
    }
    Ok(())
}

fn persist(
    state: &ApiState,
    expected: &Subscribe,
    baseline: &RunFactsObservation,
    outcome: subscribe::RunOutcome,
    lease: &crate::library_lifecycle::LibraryWorkLease,
    plan: &crate::worker::transfer::TransferPlan,
) -> Result<(), ApiError> {
    let id = expected.id;
    // Transfer-mode observation is filesystem work: observe it before taking the lock.
    let default_transfer_mode = {
        let store = state.store.as_ref();
        store.transfer_mode().unwrap_or_else(|_| "copy".into())
    };
    let observations = crate::worker::transfer::observe_transfer_files(
        state,
        &outcome.files,
        &default_transfer_mode,
    );
    let removed = crate::worker::transfer::observe_round_removals(
        state,
        plan,
        expected,
        &baseline.snapshot.saved,
        &outcome,
    )
    .map_err(ApiError::internal)?;

    let (published, exhausted) = {
        let guard = state.subscribe_guard(id);
        let _guard = guard.lock();
        admission::ensure_current(state, expected)?;
        let store = state.store.as_ref();
        lease
            .control()
            .check()
            .map_err(|e| ApiError::internal(e.to_string()))?;
        if !store.library_accepts_work(lease.library_id())? {
            return Err(lifecycle_conflict(
                "library.deleting",
                "目标 Library 正在删除或已不存在",
            ));
        }
        crate::worker::transfer::validate_committed_transfer_plan(&store, expected, lease, plan)
            .map_err(ApiError::internal)?;
        let published = crate::worker::transfer::with_plan_write(
            store,
            lease,
            None,
            &Default::default(),
            plan,
            |store| {
                let mut published = Vec::with_capacity(outcome.files.len());
                for (coverage, observation) in outcome.files.iter().zip(&observations) {
                    let path = coverage.file.path.to_string_lossy().to_string();
                    let source_path = crate::worker::transfer::recorded_file_source(
                        &outcome,
                        coverage.file.file_id,
                    )
                    .map(|source| source.display().to_string());
                    let existing = store
                        .file_coverage_by_path(&path)
                        .map_err(|error| error.to_string())?;
                    let existing_key = existing.as_ref().map(|existing| {
                        (
                            existing.file.file_id,
                            existing.file.media_id,
                            existing.file.path.to_string_lossy().into_owned(),
                        )
                    });
                    if existing_key
                        != Some((coverage.file.file_id, coverage.file.media_id, path.clone()))
                        || !store
                            .ledger_source_path_matches(&path, source_path.as_deref())
                            .map_err(|error| error.to_string())?
                    {
                        return Err(format!("Transfer reservation missing or replaced: {path}"));
                    }
                    published.push(
                        crate::worker::transfer::publish_transfer_file(
                            store,
                            &plan.library_id,
                            plan.config_revision,
                            coverage,
                            source_path.as_deref().map(std::path::Path::new),
                            observation,
                        )
                        .map_err(|error| error.to_string())?,
                    );
                }
                crate::worker::transfer::commit_round_removals(
                    state,
                    store,
                    &plan.library_id,
                    &removed,
                )?;
                for coverage in &outcome.files {
                    let path = coverage.file.path.to_string_lossy().to_string();
                    store.clear_ledger_missing(&path).map_err(|error| {
                        tracing::error!(path = %path, %error, "清理 Library 缺失标记失败");
                        error.to_string()
                    })?;
                }
                Ok(published)
            },
        )
        .map_err(ApiError::internal)?;
        persist_pending(store, id, &baseline.facts, &outcome)?;
        let awaiting = outcome.awaiting_probe_enclosures.iter().filter_map(|enc| {
            let owner = outcome.submitted_meta.get(enc)?.operation_id.as_deref()?;
            Some((enc.as_str(), owner))
        });
        (
            published,
            crate::probe_wait::exhausted_probe_waits(state, id, awaiting),
        )
    };
    crate::probe_wait::notify_exhausted_probe_waits(state, &exhausted);
    crate::http::file_delete::retry_queued_deletions_for_state(state)?;
    crate::http::library::enqueue_probes_for_files(state, &published);
    Ok(())
}

fn persist_pending(
    store: &crate::Store,
    id: SubscribeId,
    baseline_facts: &domain::SubscribeFacts,
    outcome: &subscribe::RunOutcome,
) -> Result<(), ApiError> {
    let now = crate::job_loop::unix_now();
    let transferred = &outcome.transferred_enclosures;
    let rejected = &outcome.rejected_enclosures;
    for (enclosures, rejected) in [(transferred, false), (rejected, true)] {
        for enc in enclosures {
            if let Some(owner) = outcome
                .submitted_meta
                .get(enc)
                .and_then(|meta| meta.operation_id.as_deref())
            {
                store.settle_pending_collection(id, enc, owner, rejected)?;
            }
        }
    }
    store.save_subscribe_facts_diff(id, baseline_facts, &outcome.facts)?;
    for coverage in &outcome.files {
        for (season, episode) in crate::worker::transfer::wanted_slots(&coverage.units) {
            store.mark_wanted_imported(id, season, episode, now)?;
        }
    }
    Ok(())
}
