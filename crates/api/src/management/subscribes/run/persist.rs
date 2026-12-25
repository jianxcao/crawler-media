use domain::{Subscribe, SubscribeId};

use super::{RunFactsObservation, admission, lifecycle_conflict};
use crate::management::{ApiError, ApiState};
use crate::worker::transfer::{self, TransferFileObservation, TransferPlan};

fn publish_outcome_files(
    store: &store::LibraryConnection<'_>,
    plan: &TransferPlan,
    outcome: &subscribe::RunOutcome,
    observations: &[TransferFileObservation],
) -> Result<Vec<domain::LibraryFile>, String> {
    let mut published = Vec::with_capacity(outcome.files.len());
    for (coverage, observation) in outcome.files.iter().zip(observations) {
        let path = coverage.file.path.to_string_lossy().to_string();
        let source_path = transfer::recorded_file_source(outcome, coverage.file.file_id)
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
        if existing_key != Some((coverage.file.file_id, coverage.file.media_id, path.clone()))
            || !store
                .ledger_source_path_matches(&path, source_path.as_deref())
                .map_err(|error| error.to_string())?
        {
            return Err(format!("Transfer reservation missing or replaced: {path}"));
        }
        published.push(
            transfer::publish_transfer_file(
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
    Ok(published)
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
        for (season, episode) in transfer::wanted_slots(&coverage.units) {
            store.mark_wanted_imported(id, season, episode, now)?;
        }
    }
    Ok(())
}

pub(super) fn persist(
    state: &ApiState,
    expected: &Subscribe,
    baseline: &RunFactsObservation,
    outcome: subscribe::RunOutcome,
    lease: &crate::library_lifecycle::LibraryWorkLease,
    plan: &TransferPlan,
) -> Result<(), ApiError> {
    let id = expected.id;
    // Transfer-mode observation is filesystem work: observe it before taking the lock.
    let default_transfer_mode = {
        let store = state.store.as_ref();
        store.transfer_mode().unwrap_or_else(|_| "copy".into())
    };
    let observations =
        transfer::observe_transfer_files(state, &outcome.files, &default_transfer_mode);
    let removed =
        transfer::observe_round_removals(state, plan, expected, &baseline.snapshot.saved, &outcome)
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
        transfer::validate_committed_transfer_plan(&store, expected, lease, plan)
            .map_err(ApiError::internal)?;
        let published =
            transfer::with_plan_write(store, lease, None, &Default::default(), plan, |store| {
                let published = publish_outcome_files(store, plan, &outcome, &observations)?;
                transfer::commit_round_removals(state, store, &plan.library_id, &removed)?;
                for coverage in &outcome.files {
                    let path = coverage.file.path.to_string_lossy().to_string();
                    store.clear_ledger_missing(&path).map_err(|error| {
                        tracing::error!(path = %path, %error, "清理 Library 缺失标记失败");
                        error.to_string()
                    })?;
                }
                Ok(published)
            })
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
    crate::probe_wait::notify_exhausted_probe_waits_for(state, id, &exhausted);
    crate::http::file_delete::retry_queued_deletions_for_state(state)?;
    crate::http::library::enqueue_probes_for_files(state, &published);
    Ok(())
}
