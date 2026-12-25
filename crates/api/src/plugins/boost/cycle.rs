use std::collections::{HashMap, HashSet};

use domain::{DownloaderId, Site, SiteId};
use serde_json::json;
use store::download_operations::{BoostTaskFactRecord, CycleAttempt};
use store::plugins::{
    PluginCommandTarget, PluginGrantScope, PluginLifecycle, PluginRecord, PluginStateKind,
};
use uuid::Uuid;

use super::config::{BoostConfig, quota_key};
use super::cycle_evict::{
    LiveDownloaderFilesCache, run_auto_cleanup_pass, run_condition_delete_pass,
    run_dynamic_eviction_pass, run_free_expired_pass,
};
use super::cycle_submit::{collect_tracked_hashes, discover_candidates, submit_boost_candidates};
use super::cycle_sync::sync_live_task_facts;
use super::snapshot::{SnapshotQuery, collect_boost_snapshot_sync};
use crate::delivery;
use crate::job_loop::unix_now;
use crate::management::ApiState;
use crate::plugins::command_targets::{
    grant_scopes_cover_downloader, grant_scopes_cover_site, targets_cover_downloader,
    targets_cover_site,
};
use crate::plugins::effect::sanitize_phase_token;
use crate::plugins::{ExternalEffectStep, PluginEffectContext, PluginServiceError};

#[derive(Debug)]
pub(crate) enum BoostCycleError {
    PendingDelete,
    Other(String),
}

impl From<String> for BoostCycleError {
    fn from(value: String) -> Self {
        Self::Other(value)
    }
}

#[derive(Debug, Default)]
pub(crate) struct BoostCycleSummary {
    pub dry_run: bool,
    pub added: usize,
    pub skipped_disk: bool,
    pub skipped_quota: bool,
    pub reconciled_tasks: usize,
    pub evicted_tasks: usize,
    pub cleaned_files_tasks: usize,
}

pub(super) fn is_live_plugin_active_at(state: &ApiState, plugin: &PluginRecord) -> bool {
    let Ok(Some(live)) = state.store.get_plugin(&plugin.plugin_id) else {
        return false;
    };
    live.generation == plugin.generation
        && state
            .store
            .issue_plugin_state_authority(&live, None)
            .is_ok()
}

pub(crate) fn validate_admin_boost_run_targets(
    state: &ApiState,
    plugin: &PluginRecord,
    targets: &[PluginCommandTarget],
    payload: &serde_json::Value,
) -> Result<(), PluginServiceError> {
    if targets.contains(&PluginCommandTarget::Global) {
        return Ok(());
    }
    let stored_cfg = state
        .store
        .get_plugin_config(&plugin.plugin_id)?
        .map(|c| c.values)
        .unwrap_or_else(|| json!({}));
    let cfg = BoostConfig::from_layers(&[&stored_cfg, payload])
        .map_err(|e| PluginServiceError::invalid("plugin.invalid_input", e))?;
    if let Some(dl_id) = cfg.downloader_id
        && !targets_cover_downloader(targets, dl_id)
    {
        return Err(PluginServiceError::forbidden(
            "plugin.forbidden",
            "command targets do not cover boost.run downloader_id",
        ));
    }
    if cfg.sites.is_empty()
        || cfg
            .sites
            .iter()
            .any(|sid| !targets_cover_site(targets, *sid))
    {
        return Err(PluginServiceError::forbidden(
            "plugin.forbidden",
            "command targets do not cover boost.run sites",
        ));
    }
    let dl_id = resolve_target_downloader(state, &cfg)
        .map_err(|e| PluginServiceError::invalid("plugin.invalid_input", e))?;
    if !targets_cover_downloader(targets, dl_id) {
        return Err(PluginServiceError::forbidden(
            "plugin.forbidden",
            "command targets do not cover boost.run downloader_id",
        ));
    }
    Ok(())
}

pub(crate) fn validate_exec_boost_run_targets(
    state: &ApiState,
    cfg: &BoostConfig,
    targets: &[PluginGrantScope],
) -> bool {
    if targets.contains(&PluginGrantScope::Global) {
        return true;
    }
    let Ok(dl_id) = resolve_target_downloader(state, cfg) else {
        return false;
    };
    grant_scopes_cover_downloader(targets, dl_id)
        && !cfg.sites.is_empty()
        && cfg
            .sites
            .iter()
            .all(|sid| grant_scopes_cover_site(targets, *sid))
}

pub(crate) fn execute_boost_run_command(
    state: &ApiState,
    ctx: &PluginEffectContext<'_>,
) -> ExternalEffectStep {
    let Some(plugin_id) = ctx.plugin_id else {
        return ExternalEffectStep::Rejected {
            phase: "missing-plugin-id".into(),
        };
    };
    let Ok(Some(plugin)) = state.store.get_plugin(plugin_id) else {
        return ExternalEffectStep::Rejected {
            phase: "plugin-missing".into(),
        };
    };
    if plugin.lifecycle != PluginLifecycle::Enabled
        || !plugin.desired_enabled
        || ctx.generation.is_some_and(|g| g != plugin.generation)
    {
        return ExternalEffectStep::Rejected {
            phase: "authority-rejected".into(),
        };
    }
    let stored_cfg = state
        .store
        .get_plugin_config(plugin_id)
        .ok()
        .flatten()
        .map(|c| c.values)
        .unwrap_or_else(|| json!({}));
    let cmd_val: serde_json::Value = ctx
        .payload
        .and_then(|raw| serde_json::from_slice(raw).ok())
        .unwrap_or_else(|| json!({}));
    let cfg = match BoostConfig::from_layers(&[&stored_cfg, &cmd_val]) {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(operation_id = %ctx.operation_id, error = %err, "boost.run config rejected");
            return ExternalEffectStep::Rejected {
                phase: sanitize_phase_token(&err, "invalid-config"),
            };
        }
    };
    if !validate_exec_boost_run_targets(state, &cfg, ctx.targets) {
        return ExternalEffectStep::Rejected {
            phase: "target-mismatch".into(),
        };
    }
    let parent = CycleAttempt {
        operation_id: ctx.operation_id,
        attempt: ctx.attempt,
    };
    let start_now = unix_now();
    if let Err(err) = state.store.start_boost_run_attempt(parent, start_now) {
        tracing::warn!(operation_id = %ctx.operation_id, error = %err, "boost.run start record failed");
        return ExternalEffectStep::Failed {
            phase: "record-boost-run-start-failed".into(),
        };
    }
    let result = execute_boost_cycle_inner(
        state,
        &plugin,
        &cfg,
        &ctx.cause.cause_id,
        false,
        Some(parent),
    );
    finish_boost_run_attempt(state, ctx, parent, result)
}

fn finish_boost_run_attempt(
    state: &ApiState,
    ctx: &PluginEffectContext<'_>,
    parent: CycleAttempt,
    result: Result<BoostCycleSummary, BoostCycleError>,
) -> ExternalEffectStep {
    match result {
        Ok(summary) => {
            if has_pending_delete_effect(state, parent) {
                let _ = state.store.fail_boost_run_attempt(parent, unix_now());
                tracing::warn!(
                    operation_id = %ctx.operation_id,
                    "boost.run has pending delete_task effects; deferring finalization to reconciliation"
                );
                return ExternalEffectStep::Unknown {
                    phase: "boost-effects-pending".into(),
                };
            }
            let summary_val = json!({
                "dry_run": summary.dry_run,
                "added": summary.added,
                "skipped_disk": summary.skipped_disk,
                "skipped_quota": summary.skipped_quota,
                "reconciled_tasks": summary.reconciled_tasks,
                "evicted_tasks": summary.evicted_tasks,
                "cleaned_files_tasks": summary.cleaned_files_tasks,
            });
            let result_str = summary_val.to_string();
            if let Err(err) =
                state
                    .store
                    .complete_boost_run_attempt(parent, &result_str, unix_now())
            {
                tracing::warn!(operation_id = %ctx.operation_id, error = %err, "boost.run completion record failed");
                return ExternalEffectStep::Unknown {
                    phase: "record-boost-run-complete-failed".into(),
                };
            }
            if !super::reconcile::cycle_effects_resolved(state, parent) {
                return ExternalEffectStep::Unknown {
                    phase: "boost-effects-pending".into(),
                };
            }
            ExternalEffectStep::Succeeded {
                result: Some(result_str.into_bytes()),
            }
        }
        Err(BoostCycleError::PendingDelete) => {
            let _ = state.store.fail_boost_run_attempt(parent, unix_now());
            tracing::warn!(
                operation_id = %ctx.operation_id,
                "boost.run stopped with unresolved delete_task outcome; deferring finalization to reconciliation"
            );
            ExternalEffectStep::Unknown {
                phase: "boost-effects-pending".into(),
            }
        }
        Err(BoostCycleError::Other(err)) => {
            let phase = sanitize_phase_token(&err, "boost-run-failed");
            let loaded = state.store.get_boost_run_attempt_with_effects(parent);
            let no_effects = matches!(loaded, Ok(Some((_, ref effects))) if effects.is_empty());
            let _ = state.store.fail_boost_run_attempt(parent, unix_now());
            tracing::warn!(operation_id = %ctx.operation_id, error = %err, no_effects, "boost.run execution failed");
            if no_effects {
                ExternalEffectStep::Failed { phase }
            } else {
                ExternalEffectStep::Unknown { phase }
            }
        }
    }
}

fn has_pending_delete_effect(state: &ApiState, parent: CycleAttempt) -> bool {
    match state.store.get_boost_run_attempt_with_effects(parent) {
        Ok(Some((_, effects))) => effects.iter().any(|e| {
            e.action_kind == store::download_operations::BoostRunActionKind::DeleteTask
                && e.status == store::download_operations::BoostRunEffectStatus::Pending
        }),
        Ok(None) => false,
        Err(err) => {
            tracing::warn!(
                operation_id = %parent.operation_id,
                attempt = parent.attempt,
                error = %err,
                "failed to check pending delete_task effects"
            );
            true
        }
    }
}

pub(super) fn resolve_target_downloader(
    state: &ApiState,
    cfg: &BoostConfig,
) -> Result<DownloaderId, String> {
    let all_dls = state.store.list_downloaders().map_err(|e| e.to_string())?;
    if let Some(dl_id) = cfg.downloader_id {
        if let Some(row) = all_dls.iter().find(|r| r.id == dl_id) {
            if !row.enabled {
                return Err("target-downloader-disabled".into());
            }
        } else if !dl_id.as_uuid().is_nil() {
            return Err("target-downloader-missing".into());
        }
        return Ok(dl_id);
    }
    if let Some(row) = state
        .store
        .default_downloader()
        .map_err(|e| e.to_string())?
        && row.enabled
    {
        return Ok(row.id);
    }
    if all_dls.iter().any(|r| r.is_default && !r.enabled) {
        return Err("default-downloader-disabled".into());
    }
    if all_dls.iter().any(|r| r.enabled) {
        return Err("default-downloader-missing".into());
    }
    Ok(DownloaderId::from_uuid(Uuid::nil()))
}

pub(super) struct AuthorizedBoostSite {
    pub(super) site: Site,
    pub(super) can_search: bool,
    pub(super) can_rss: bool,
}

fn authorize_and_resolve_target_sites(
    state: &ApiState,
    plugin: &PluginRecord,
    cfg: &BoostConfig,
    dl_id: DownloaderId,
) -> Result<Vec<AuthorizedBoostSite>, String> {
    let pid = &plugin.plugin_id;
    let auth = state
        .store
        .issue_plugin_state_authority(plugin, None)
        .map_err(|e| e.to_string())?;
    state
        .store
        .authorize_plugin_command(
            &auth,
            "downloader.add",
            &[PluginCommandTarget::Downloader(dl_id)],
        )
        .map_err(|e| format!("{pid} unauthorized for downloader `{dl_id}`: {e}"))?;

    let grants = state
        .store
        .get_plugin_grants(pid)
        .map_err(|e| e.to_string())?;
    let has_cap = |cap: &str, sid: SiteId| -> bool {
        grants.iter().any(|g| {
            g.capability == cap && grant_scopes_cover_site(std::slice::from_ref(&g.scope), sid)
        })
    };
    let site_caps = |sid: SiteId| -> Option<(bool, bool)> {
        if !has_cap("read:sites", sid) {
            return None;
        }
        let can_search = has_cap("command:indexer.search", sid);
        let can_rss = has_cap("command:indexer.rss", sid);
        (can_search || can_rss).then_some((can_search, can_rss))
    };

    if !cfg.sites.is_empty() {
        for sid in &cfg.sites {
            if site_caps(*sid).is_none() {
                return Err(format!("{pid} unauthorized for site `{sid}`"));
            }
        }
    } else if !grants.iter().any(|g| g.capability == "read:sites")
        || !grants.iter().any(|g| {
            g.capability == "command:indexer.search" || g.capability == "command:indexer.rss"
        })
    {
        return Err(format!(
            "{pid} lacks read:sites or command:indexer.search/command:indexer.rss grant"
        ));
    }

    let all_sites = state.store.list_sites().map_err(|e| e.to_string())?;
    let enabled = all_sites.into_iter().filter(|s| s.enabled);
    if cfg.sites.is_empty() {
        return Ok(enabled
            .filter_map(|site| {
                site_caps(site.id).map(|(can_search, can_rss)| AuthorizedBoostSite {
                    site,
                    can_search,
                    can_rss,
                })
            })
            .collect());
    }
    Ok(enabled
        .filter(|s| cfg.sites.contains(&s.id))
        .filter_map(|site| {
            site_caps(site.id).map(|(can_search, can_rss)| AuthorizedBoostSite {
                site,
                can_search,
                can_rss,
            })
        })
        .collect())
}

fn record_kv_summary(
    state: &ApiState,
    plugin: &PluginRecord,
    summary: &BoostCycleSummary,
    now: i64,
) {
    let Ok(auth) = state.store.issue_plugin_state_authority(plugin, None) else {
        return;
    };
    let expected = state
        .store
        .plugin_state_get(&auth, PluginStateKind::Kv, "last_cycle")
        .ok()
        .flatten()
        .map_or(0, |e| e.revision);
    let body = json!({
        "observed_at": now,
        "dry_run": summary.dry_run,
        "added": summary.added,
        "skipped_disk": summary.skipped_disk,
        "skipped_quota": summary.skipped_quota,
        "reconciled_tasks": summary.reconciled_tasks,
        "evicted_tasks": summary.evicted_tasks,
        "cleaned_files_tasks": summary.cleaned_files_tasks,
    });
    if let Ok(bytes) = serde_json::to_vec(&body) {
        let _ = state.store.plugin_state_put(
            &auth,
            PluginStateKind::Kv,
            "last_cycle",
            &bytes,
            expected,
        );
    }
}

fn live_downloader_speeds(
    state: &ApiState,
    dl_id: DownloaderId,
    snap: &plugin_api::BoostSnapshotView,
) -> (u64, u64) {
    if let Ok(client) = delivery::client_for_store_id(&state.store, &state.downloader, Some(dl_id))
        && let Ok(snaps) = client.task_snapshots()
    {
        let up = snaps
            .iter()
            .map(|s| s.upload_speed)
            .fold(0u64, u64::saturating_add);
        let dn = snaps
            .iter()
            .map(|s| s.download_speed)
            .fold(0u64, u64::saturating_add);
        return (up, dn);
    }
    let up = snap
        .tasks
        .iter()
        .map(|t| t.upload_speed)
        .fold(0u64, u64::saturating_add);
    let dn = snap
        .tasks
        .iter()
        .map(|t| t.download_speed)
        .fold(0u64, u64::saturating_add);
    (up, dn)
}

#[allow(clippy::too_many_arguments)]
fn evaluate_cycle_admission(
    state: &ApiState,
    plugin: &PluginRecord,
    cfg: &BoostConfig,
    dl_id: DownloaderId,
    sites: &[AuthorizedBoostSite],
    snap: plugin_api::BoostSnapshotView,
    summary: &mut BoostCycleSummary,
    now: i64,
) -> Result<Option<(plugin_api::BoostSnapshotView, usize)>, String> {
    if !is_live_plugin_active_at(state, plugin) {
        return Ok(None);
    }

    let disk_ok = snap.disk.status == "available"
        && snap.disk.available_bytes.is_some_and(|b| {
            b.saturating_sub(snap.reserved_bytes)
                >= u64::try_from(cfg.min_free_disk_bytes).unwrap_or(0)
        });
    if !disk_ok {
        summary.skipped_disk = true;
        record_kv_summary(state, plugin, summary, now);
        tracing::warn!(
            plugin_id = %plugin.plugin_id,
            disk_status = %snap.disk.status,
            available_bytes = ?snap.disk.available_bytes,
            "boost paused auto-add due to unknown/unavailable/insufficient disk space"
        );
        return Ok(None);
    }

    let downloading_count = snap
        .tasks
        .iter()
        .filter(|t| t.state == "downloading")
        .count();
    if cfg
        .max_downloading
        .is_some_and(|cap| downloading_count >= cap)
    {
        record_kv_summary(state, plugin, summary, now);
        return Ok(None);
    }

    if cfg.global_max_upspeed_bytes.is_some() || cfg.global_max_dlspeed_bytes.is_some() {
        let (total_up, total_dn) = live_downloader_speeds(state, dl_id, &snap);
        if cfg
            .global_max_upspeed_bytes
            .is_some_and(|lim| total_up >= lim)
            || cfg
                .global_max_dlspeed_bytes
                .is_some_and(|lim| total_dn >= lim)
        {
            record_kv_summary(state, plugin, summary, now);
            return Ok(None);
        }
    }

    let active_count = snap
        .tasks
        .iter()
        .filter(|t| matches!(t.state.as_str(), "downloading" | "seeding" | "paused"))
        .count();
    let hourly_used = state
        .store
        .count_boost_adds_since(&plugin.plugin_id, now - 3600)
        .map_err(|e| e.to_string())?;
    let hourly_remaining =
        usize::try_from((cfg.max_adds_per_hour - hourly_used).max(0)).unwrap_or(0);
    let sites_round_budget = sites
        .iter()
        .filter(|entry| cfg.is_site_enabled(entry.site.id))
        .map(|entry| {
            cfg.effective_for_site(Some(entry.site.id))
                .max_adds_per_round
        })
        .fold(0usize, usize::saturating_add);
    let round_cap = sites_round_budget
        .min(hourly_remaining)
        .min(cfg.max_active.saturating_sub(active_count))
        .min(
            cfg.max_downloading
                .map_or(usize::MAX, |cap| cap.saturating_sub(downloading_count)),
        );

    if round_cap == 0 {
        record_kv_summary(state, plugin, summary, now);
        return Ok(None);
    }

    if let Some(budget) = cfg.budget_bytes {
        let occupied = snap
            .used_bytes
            .saturating_add(snap.reserved_bytes)
            .saturating_add(snap.retained_file_bytes);
        if occupied >= u64::try_from(budget).unwrap_or(0) {
            summary.skipped_quota = true;
            record_kv_summary(state, plugin, summary, now);
            return Ok(None);
        }
    }

    Ok(Some((snap, round_cap)))
}

fn load_snapshot(
    state: &ApiState,
    plugin: &PluginRecord,
    dl_id: DownloaderId,
) -> Result<plugin_api::BoostSnapshotView, String> {
    collect_boost_snapshot_sync(
        &state.store,
        &state.downloader,
        &SnapshotQuery {
            plugin_id: &plugin.plugin_id,
            site_ids: &[],
            downloader_ids: &[dl_id],
            allowed_sites: None,
            allowed_downloaders: None,
        },
    )
    .map_err(|e| e.to_string())
}

#[allow(clippy::too_many_arguments)]
fn run_eviction_and_cleanup_passes(
    state: &ApiState,
    plugin: &PluginRecord,
    cfg: &BoostConfig,
    dl_id: DownloaderId,
    db_facts: &store::download_operations::BoostSnapshotFacts,
    snap: &mut plugin_api::BoostSnapshotView,
    summary: &mut BoostCycleSummary,
    now: i64,
    parent: Option<CycleAttempt>,
) -> Result<(), BoostCycleError> {
    let facts_by_id: HashMap<String, BoostTaskFactRecord> = db_facts
        .tasks
        .iter()
        .cloned()
        .map(|tf| (tf.task_fact_id.clone(), tf))
        .collect();
    let mut deleted_ids = HashSet::new();
    let mut live_cache = LiveDownloaderFilesCache::default();
    run_free_expired_pass(
        state,
        plugin,
        cfg,
        dl_id,
        snap,
        &facts_by_id,
        &mut deleted_ids,
        &mut live_cache,
        summary,
        now,
        parent,
    )?;
    run_condition_delete_pass(
        state,
        plugin,
        cfg,
        dl_id,
        snap,
        &facts_by_id,
        &mut deleted_ids,
        &mut live_cache,
        summary,
        now,
        parent,
    )?;
    if cfg.auto_cleanup_files {
        let refreshed = state
            .store
            .get_boost_snapshot_for_plugin(&plugin.plugin_id, &[], &[dl_id])
            .map_err(|e| e.to_string())?;
        summary.cleaned_files_tasks +=
            run_auto_cleanup_pass(state, plugin, cfg, dl_id, &refreshed.tasks, now, parent);
    }
    if summary.evicted_tasks > 0 || summary.cleaned_files_tasks > 0 {
        *snap = load_snapshot(state, plugin, dl_id)?;
    }
    if cfg.dynamic_delete {
        let refreshed = state
            .store
            .get_boost_snapshot_for_plugin(&plugin.plugin_id, &[], &[dl_id])
            .map_err(|e| e.to_string())?;
        let refreshed_by_id: HashMap<String, BoostTaskFactRecord> = refreshed
            .tasks
            .into_iter()
            .map(|tf| (tf.task_fact_id.clone(), tf))
            .collect();
        run_dynamic_eviction_pass(
            state,
            plugin,
            cfg,
            dl_id,
            snap,
            &refreshed_by_id,
            &mut deleted_ids,
            &mut live_cache,
            summary,
            now,
            parent,
        )?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn execute_boost_cycle(
    state: &ApiState,
    plugin: &PluginRecord,
    cfg: &BoostConfig,
    cause_id: &str,
) -> Result<BoostCycleSummary, BoostCycleError> {
    execute_boost_cycle_inner(state, plugin, cfg, cause_id, false, None)
}

pub(crate) fn execute_boost_cycle_from_task(
    state: &ApiState,
    plugin: &PluginRecord,
    cfg: &BoostConfig,
    cause_id: &str,
) -> Result<BoostCycleSummary, BoostCycleError> {
    execute_boost_cycle_inner(state, plugin, cfg, cause_id, true, None)
}

fn execute_boost_cycle_inner(
    state: &ApiState,
    plugin: &PluginRecord,
    cfg: &BoostConfig,
    cause_id: &str,
    exclude_self_hook: bool,
    parent: Option<CycleAttempt>,
) -> Result<BoostCycleSummary, BoostCycleError> {
    let now = unix_now();
    let dl_id = resolve_target_downloader(state, cfg)?;
    let sites = authorize_and_resolve_target_sites(state, plugin, cfg, dl_id)?;
    let qkey = quota_key(&plugin.plugin_id, dl_id);

    let mut db_facts = state
        .store
        .get_boost_snapshot_for_plugin(&plugin.plugin_id, &[], &[dl_id])
        .map_err(|e| e.to_string())?;
    let reconciled_tasks = sync_live_task_facts(state, dl_id, &db_facts.tasks, now);
    if reconciled_tasks > 0 {
        db_facts = state
            .store
            .get_boost_snapshot_for_plugin(&plugin.plugin_id, &[], &[dl_id])
            .map_err(|e| e.to_string())?;
    }

    let mut summary = BoostCycleSummary {
        dry_run: cfg.dry_run,
        reconciled_tasks,
        ..Default::default()
    };

    if cfg.dry_run {
        let candidates = discover_candidates(state, cfg, &sites, now);
        record_kv_summary(state, plugin, &summary, now);
        tracing::info!(
            plugin_id = %plugin.plugin_id,
            candidate_count = candidates.len(),
            "boost dry_run cycle completed"
        );
        return Ok(summary);
    }

    let mut snap = load_snapshot(state, plugin, dl_id)?;
    run_eviction_and_cleanup_passes(
        state,
        plugin,
        cfg,
        dl_id,
        &db_facts,
        &mut snap,
        &mut summary,
        now,
        parent,
    )?;

    let Some((snap, round_cap)) =
        evaluate_cycle_admission(state, plugin, cfg, dl_id, &sites, snap, &mut summary, now)?
    else {
        return Ok(summary);
    };

    let candidates = discover_candidates(state, cfg, &sites, now);
    let tracked_enclosures = state
        .store
        .list_active_boost_enclosures(&qkey, dl_id)
        .map_err(|e| e.to_string())?;
    let tracked_hashes = collect_tracked_hashes(&snap);

    submit_boost_candidates(
        state,
        plugin,
        cfg,
        dl_id,
        &qkey,
        cause_id,
        candidates,
        tracked_enclosures,
        &tracked_hashes,
        round_cap,
        exclude_self_hook,
        parent,
        &mut summary,
    );
    record_kv_summary(state, plugin, &summary, now);
    Ok(summary)
}
