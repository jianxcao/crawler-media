use std::collections::{HashMap, HashSet};

use domain::DownloaderId;
use plugin_api::{BoostSnapshotView, BoostTaskView};
use serde_json::json;
use store::Db;
use store::download_operations::{
    BoostProtectionSets, BoostProtectionState, BoostRunActionKind, BoostRunEffectStatus,
    BoostTaskFactRecord, BoostTaskState, CycleAttempt,
};
use store::plugins::{PluginCommandTarget, PluginGrantScope, PluginRecord};

use super::config::BoostConfig;
use super::cycle::{
    BoostCycleError, BoostCycleSummary, is_live_plugin_active_at, resolve_target_downloader,
};
use super::cycle_filter::{condition_triggered, max_download_hours_triggered};
use super::snapshot::{
    SnapshotQuery, collect_boost_snapshot_sync, expand_path_set_off_lock,
    expand_protection_sets_off_lock, path_is_in_set,
};
use crate::delivery;
use crate::download_service::plugin_command_cleanup::{
    auto_cleanup_retained_task, precheck_auto_cleanup_prerequisites,
};
use crate::download_service::plugin_command_ops::{
    collect_db_sibling_paths, execute_delete_task_with_hold_policy,
    extend_sibling_paths_from_live_downloaders, normalize_task_file_path,
};
use crate::management::ApiState;
use crate::plugins::ExternalEffectStep;

struct CachedLiveTask {
    files: downloader::TaskFileSet,
    file_paths: Vec<String>,
    fallback_path: Option<String>,
}

#[derive(Default)]
pub(super) struct LiveDownloaderFilesCache {
    loaded: bool,
    load_failed: bool,
    endpoint: Option<String>,
    tasks_by_hash: HashMap<String, CachedLiveTask>,
    path_maps: Vec<downloader::PathMap>,
}

impl LiveDownloaderFilesCache {
    fn ensure_loaded(
        &mut self,
        state: &ApiState,
        dl_id: DownloaderId,
        dl_row: Option<&store::DownloaderRow>,
        db_active_hashes: &[(DownloaderId, String)],
    ) -> bool {
        if self.loaded {
            return !self.load_failed;
        }
        self.loaded = true;
        if dl_row.is_some_and(|r| !r.enabled) {
            self.load_failed = true;
            return false;
        }
        let client = match delivery::frozen_client_for_store_id(
            &state.store,
            &state.downloader,
            Some(dl_id),
        ) {
            Ok(c) => c,
            Err(_) => {
                self.load_failed = true;
                return false;
            }
        };
        let is_nil_fallback = dl_id.as_uuid().is_nil() && dl_row.is_none();
        let path_maps = client
            .path_maps()
            .or_else(|| dl_row.map(|r| r.path_maps.as_slice()))
            .unwrap_or(&[]);
        self.endpoint = client.endpoint();
        self.path_maps = path_maps.to_vec();
        let snaps = match client.task_snapshots() {
            Ok(snaps) => snaps,
            Err(err)
                if is_nil_fallback && err.to_string().contains("missing default Downloader") =>
            {
                return true;
            }
            Err(_) => {
                self.load_failed = true;
                return false;
            }
        };
        let mut hashes: HashMap<String, (String, bool)> = HashMap::new();
        for snap in snaps {
            let h = snap.info_hash.trim().to_ascii_lowercase();
            if !h.is_empty() {
                hashes.insert(h, (snap.name, true));
            }
        }
        for (sib_dl, sib_h) in db_active_hashes {
            if *sib_dl == dl_id && !sib_h.is_empty() {
                hashes
                    .entry(sib_h.clone())
                    .or_insert_with(|| (String::new(), false));
            }
        }
        for (hash, (snap_name, from_live_snapshot)) in hashes {
            let fset = match client.task_files_by_hash(&hash) {
                Ok(Some(fset)) => fset,
                Ok(None) => continue,
                Err(_) if from_live_snapshot => {
                    self.load_failed = true;
                    return false;
                }
                Err(_) => continue,
            };
            let file_paths: Vec<String> = fset
                .files
                .iter()
                .map(|file| normalize_task_file_path(&fset.save_path, &file.path, path_maps))
                .collect();
            let fallback_path = (file_paths.is_empty()
                && !fset.save_path.trim().is_empty()
                && !snap_name.trim().is_empty())
            .then(|| {
                let joined = std::path::Path::new(&fset.save_path).join(snap_name.trim());
                downloader::apply_maps(&joined, path_maps)
                    .to_string_lossy()
                    .into_owned()
            });
            self.tasks_by_hash.insert(
                hash,
                CachedLiveTask {
                    files: fset,
                    file_paths,
                    fallback_path,
                },
            );
        }
        true
    }

    fn remove_hash(&mut self, info_hash: &str) {
        let norm = info_hash.trim().to_ascii_lowercase();
        self.tasks_by_hash.remove(&norm);
    }

    fn extend_sibling_paths(&self, exclude_hash: &str, sibling_paths: &mut HashSet<String>) {
        for (hash, entry) in &self.tasks_by_hash {
            if hash == exclude_hash {
                continue;
            }
            if !entry.file_paths.is_empty() {
                sibling_paths.extend(entry.file_paths.iter().cloned());
            } else if let Some(fp) = &entry.fallback_path {
                sibling_paths.insert(fp.clone());
            }
        }
    }
}

fn task_in_eviction_scope(cfg: &BoostConfig, tf: &BoostTaskFactRecord) -> bool {
    if !cfg.sites.is_empty() && !tf.site_id.is_some_and(|s| cfg.sites.contains(&s)) {
        return false;
    }
    if tf.site_id.is_some_and(|s| !cfg.is_site_enabled(s)) {
        return false;
    }
    true
}

fn task_in_budget_eviction_scope(cfg: &BoostConfig, tf: &BoostTaskFactRecord) -> bool {
    cfg.enforce_budget_on_all || task_in_eviction_scope(cfg, tf)
}

pub(super) fn run_auto_cleanup_pass(
    state: &ApiState,
    plugin: &PluginRecord,
    cfg: &BoostConfig,
    dl_id: DownloaderId,
    tasks: &[BoostTaskFactRecord],
    now: i64,
    parent: Option<CycleAttempt>,
) -> usize {
    let mut cleaned = 0usize;
    for tf in tasks {
        if !is_live_plugin_active_at(state, plugin)
            || resolve_target_downloader(state, cfg) != Ok(dl_id)
        {
            break;
        }
        if tf.downloader_id != dl_id {
            continue;
        }
        if !task_in_budget_eviction_scope(cfg, tf) {
            continue;
        }
        if tf.cleanup_reconfirm_required {
            continue;
        }
        let eligible_state = tf.state == BoostTaskState::RetainedOnly
            || (tf.state == BoostTaskState::CleanupPlanned
                && tf.cleanup_plan_expires_at.is_some_and(|e| e < now));
        if !eligible_state {
            continue;
        }
        match auto_cleanup_retained_task(state, plugin, tf, now, parent) {
            Ok(true) => cleaned += 1,
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(
                    plugin_id = %plugin.plugin_id,
                    task_fact_id = %tf.task_fact_id,
                    error = %err,
                    "boost auto_cleanup_files task skipped"
                );
            }
        }
    }
    cleaned
}

enum DeleteOutcome {
    Skipped,
    Unresolved,
    Deleted { freed: Option<u64> },
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_free_expired_pass(
    state: &ApiState,
    plugin: &PluginRecord,
    cfg: &BoostConfig,
    dl_id: DownloaderId,
    snap: &BoostSnapshotView,
    facts_by_id: &HashMap<String, BoostTaskFactRecord>,
    deleted_ids: &mut HashSet<String>,
    live_cache: &mut LiveDownloaderFilesCache,
    summary: &mut BoostCycleSummary,
    now: i64,
    parent: Option<CycleAttempt>,
) -> Result<(), BoostCycleError> {
    for view in &snap.tasks {
        if deleted_ids.contains(&view.handle) {
            continue;
        }
        if view.state != "downloading" || view.progress_permille >= 1000 {
            continue;
        }
        let Some(tf) = facts_by_id.get(&view.handle) else {
            continue;
        };
        if !task_in_eviction_scope(cfg, tf) {
            continue;
        }
        let rule = cfg.effective_for_site(tf.site_id);
        if !rule.delete_on_free_expired {
            continue;
        }
        if !tf.free_until.is_some_and(|fu| fu <= now + 300) {
            continue;
        }
        match delete_task_with_guards(
            state, plugin, cfg, dl_id, tf, view, false, true, live_cache, now, parent,
        ) {
            DeleteOutcome::Deleted { .. } => {
                deleted_ids.insert(tf.task_fact_id.clone());
                summary.evicted_tasks += 1;
            }
            DeleteOutcome::Unresolved => {
                return Err(BoostCycleError::PendingDelete);
            }
            DeleteOutcome::Skipped => {}
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_condition_delete_pass(
    state: &ApiState,
    plugin: &PluginRecord,
    cfg: &BoostConfig,
    dl_id: DownloaderId,
    snap: &BoostSnapshotView,
    facts_by_id: &HashMap<String, BoostTaskFactRecord>,
    deleted_ids: &mut HashSet<String>,
    live_cache: &mut LiveDownloaderFilesCache,
    summary: &mut BoostCycleSummary,
    now: i64,
    parent: Option<CycleAttempt>,
) -> Result<(), BoostCycleError> {
    for view in &snap.tasks {
        if deleted_ids.contains(&view.handle) {
            continue;
        }
        if !matches!(view.state.as_str(), "downloading" | "seeding" | "paused") {
            continue;
        }
        let Some(tf) = facts_by_id.get(&view.handle) else {
            continue;
        };
        if !task_in_eviction_scope(cfg, tf) {
            continue;
        }
        let rule = cfg.effective_for_site(tf.site_id);
        let max_dl_hit = max_download_hours_triggered(view, &rule, now);
        if !max_dl_hit && !condition_triggered(view, &rule, now) {
            continue;
        }
        let bypass_hold =
            max_dl_hit && view.state == "downloading" && view.progress_permille < 1000;
        match delete_task_with_guards(
            state,
            plugin,
            cfg,
            dl_id,
            tf,
            view,
            false,
            bypass_hold,
            live_cache,
            now,
            parent,
        ) {
            DeleteOutcome::Deleted { .. } => {
                deleted_ids.insert(tf.task_fact_id.clone());
                summary.evicted_tasks += 1;
            }
            DeleteOutcome::Unresolved => {
                return Err(BoostCycleError::PendingDelete);
            }
            DeleteOutcome::Skipped => {}
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_dynamic_eviction_pass(
    state: &ApiState,
    plugin: &PluginRecord,
    cfg: &BoostConfig,
    dl_id: DownloaderId,
    snap: &mut BoostSnapshotView,
    facts_by_id: &HashMap<String, BoostTaskFactRecord>,
    deleted_ids: &mut HashSet<String>,
    live_cache: &mut LiveDownloaderFilesCache,
    summary: &mut BoostCycleSummary,
    now: i64,
    parent: Option<CycleAttempt>,
) -> Result<(), BoostCycleError> {
    if !cfg.dynamic_delete {
        return Ok(());
    }
    let Some(budget) = cfg.budget_bytes else {
        return Ok(());
    };
    let budget_u64 = u64::try_from(budget).unwrap_or(0);
    if budget_u64 == 0 {
        return Ok(());
    }
    let mut occupied = snap
        .used_bytes
        .saturating_add(snap.reserved_bytes)
        .saturating_add(snap.retained_file_bytes);
    if occupied == 0 || occupied < budget_u64 {
        return Ok(());
    }
    let watermark = cfg
        .watermark_low_bytes
        .map(|w| u64::try_from(w).unwrap_or(0).min(budget_u64))
        .unwrap_or_else(|| budget_u64.saturating_sub(1));

    let mut candidates: Vec<&BoostTaskView> = snap
        .tasks
        .iter()
        .filter(|t| t.state == "seeding" && !deleted_ids.contains(&t.handle))
        .collect();
    candidates.sort_by_key(|t| {
        (
            t.upload_speed,
            t.added_at.unwrap_or(u64::MAX),
            t.handle.clone(),
        )
    });

    let mut changed = false;
    for view in candidates {
        if occupied <= watermark && occupied < budget_u64 {
            break;
        }
        let Some(tf) = facts_by_id.get(&view.handle) else {
            continue;
        };
        if !task_in_budget_eviction_scope(cfg, tf) {
            continue;
        }
        match delete_task_with_guards(
            state, plugin, cfg, dl_id, tf, view, true, false, live_cache, now, parent,
        ) {
            DeleteOutcome::Skipped => {}
            DeleteOutcome::Unresolved => {
                tracing::warn!(
                    plugin_id = %plugin.plugin_id,
                    task_fact_id = %tf.task_fact_id,
                    "boost dynamic eviction delete outcome unresolved; stopping eviction pass"
                );
                return Err(BoostCycleError::PendingDelete);
            }
            DeleteOutcome::Deleted { freed } => {
                deleted_ids.insert(tf.task_fact_id.clone());
                summary.evicted_tasks += 1;
                changed = true;
                if let Some(freed_bytes) = freed {
                    summary.cleaned_files_tasks += 1;
                    occupied = occupied.saturating_sub(freed_bytes);
                    if freed_bytes == 0 {
                        break;
                    }
                } else {
                    tracing::warn!(
                        plugin_id = %plugin.plugin_id,
                        task_fact_id = %tf.task_fact_id,
                        "boost dynamic eviction deleted torrent without freeing disk space; stopping eviction pass"
                    );
                    break;
                }
            }
        }
    }

    if changed {
        *snap = collect_boost_snapshot_sync(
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
        .map_err(|e| BoostCycleError::Other(e.to_string()))?;
    }
    Ok(())
}

fn execute_tracked_delete_task(
    state: &ApiState,
    plugin_id: &str,
    dl_scope: &[PluginGrantScope],
    del_raw: &[u8],
    task_fact_id: &str,
    now: i64,
    can_bypass_hold: bool,
    parent: Option<CycleAttempt>,
) -> Option<ExternalEffectStep> {
    let effect_seq = if let Some(p) = parent {
        Some(
            state
                .store
                .record_boost_run_effect_intent(
                    p,
                    BoostRunActionKind::DeleteTask,
                    None,
                    Some(task_fact_id),
                    now,
                )
                .ok()?,
        )
    } else {
        None
    };
    let step = execute_delete_task_with_hold_policy(
        state,
        plugin_id,
        dl_scope,
        del_raw,
        now,
        can_bypass_hold,
    );
    if let (Some(p), Some(seq)) = (parent, effect_seq) {
        let next_status = match &step {
            ExternalEffectStep::Succeeded { .. } => Some(BoostRunEffectStatus::Settled),
            ExternalEffectStep::Rejected { .. } => Some(BoostRunEffectStatus::Skipped),
            ExternalEffectStep::Failed { .. } => Some(BoostRunEffectStatus::Failed),
            ExternalEffectStep::Unknown { .. } | ExternalEffectStep::Deferred { .. } => None,
        };
        if let Some(status) = next_status {
            let _ = state
                .store
                .update_boost_run_effect_status(p, seq, status, None, now);
        }
    }
    Some(step)
}

#[allow(clippy::too_many_arguments)]
fn can_delete_boost_task(
    state: &ApiState,
    plugin: &PluginRecord,
    cfg: &BoostConfig,
    dl_id: DownloaderId,
    tf: &BoostTaskFactRecord,
    view: &BoostTaskView,
    cleanup_files: bool,
    can_bypass_hold: bool,
    now: i64,
) -> bool {
    if !is_live_plugin_active_at(state, plugin)
        || resolve_target_downloader(state, cfg) != Ok(dl_id)
    {
        return false;
    }
    if tf.downloader_id != dl_id || tf.hr_active != Some(false) {
        return false;
    }
    let prot_ok = tf.protection_state == BoostProtectionState::Eligible
        || (can_bypass_hold
            && tf.protection_state == BoostProtectionState::Protected
            && tf.protection_reason.as_deref() == Some("hold-active"));
    if tf.hr_until.is_some_and(|u| u > now)
        || (!can_bypass_hold && tf.hold_until.is_some_and(|u| u > now))
        || !prot_ok
        || view.library_referenced
        || view.transfer_active
    {
        return false;
    }
    let Ok(auth) = state.store.issue_plugin_state_authority(plugin, None) else {
        return false;
    };
    let targets = [PluginCommandTarget::Downloader(dl_id)];
    if state
        .store
        .authorize_plugin_command(&auth, "downloader.delete-task", &targets)
        .is_err()
    {
        return false;
    }
    if cleanup_files
        && (state
            .store
            .authorize_plugin_command(&auth, "downloader.prepare-cleanup", &targets)
            .is_err()
            || state
                .store
                .authorize_plugin_command(&auth, "downloader.delete-files", &targets)
                .is_err())
    {
        return false;
    }
    true
}

fn finalize_deleted_boost_task(
    state: &ApiState,
    plugin: &PluginRecord,
    tf: &BoostTaskFactRecord,
    cleanup_files: bool,
    now: i64,
    parent: Option<CycleAttempt>,
) -> DeleteOutcome {
    if !cleanup_files {
        return DeleteOutcome::Deleted { freed: None };
    }
    let Ok(Some(updated_tf)) = state.store.get_boost_task_fact(&tf.task_fact_id) else {
        return DeleteOutcome::Deleted { freed: None };
    };
    match auto_cleanup_retained_task(state, plugin, &updated_tf, now, parent) {
        Ok(true) => DeleteOutcome::Deleted {
            freed: Some(u64::try_from(tf.occupied_bytes.max(0)).unwrap_or(0)),
        },
        Ok(false) => DeleteOutcome::Deleted { freed: None },
        Err(err) => {
            tracing::warn!(
                plugin_id = %plugin.plugin_id,
                task_fact_id = %tf.task_fact_id,
                error = %err,
                "boost dynamic eviction cleanup failed"
            );
            DeleteOutcome::Deleted { freed: None }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn delete_task_with_guards(
    state: &ApiState,
    plugin: &PluginRecord,
    cfg: &BoostConfig,
    dl_id: DownloaderId,
    tf: &BoostTaskFactRecord,
    view: &BoostTaskView,
    cleanup_files: bool,
    bypass_hold_active: bool,
    live_cache: &mut LiveDownloaderFilesCache,
    now: i64,
    parent: Option<CycleAttempt>,
) -> DeleteOutcome {
    let can_bypass_hold = bypass_hold_active && tf.state == BoostTaskState::Downloading;
    if !can_delete_boost_task(
        state,
        plugin,
        cfg,
        dl_id,
        tf,
        view,
        cleanup_files,
        can_bypass_hold,
        now,
    ) {
        return DeleteOutcome::Skipped;
    }
    if has_host_protection_conflict(
        state,
        plugin,
        dl_id,
        tf,
        cleanup_files,
        can_bypass_hold,
        live_cache,
        now,
    ) {
        return DeleteOutcome::Skipped;
    }
    let dl_scope = [PluginGrantScope::Object {
        kind: "downloader".into(),
        id: dl_id.to_string(),
    }];
    let Ok(del_raw) = serde_json::to_vec(&json!({
        "task_id": tf.task_fact_id,
        "downloader_id": dl_id.to_string(),
        "expected_revision": tf.revision,
    })) else {
        return DeleteOutcome::Skipped;
    };
    let Some(step) = execute_tracked_delete_task(
        state,
        &plugin.plugin_id,
        &dl_scope,
        &del_raw,
        &tf.task_fact_id,
        now,
        can_bypass_hold,
        parent,
    ) else {
        return DeleteOutcome::Skipped;
    };
    match step {
        ExternalEffectStep::Succeeded { .. } => {}
        ExternalEffectStep::Unknown { .. } | ExternalEffectStep::Deferred { .. } => {
            return DeleteOutcome::Unresolved;
        }
        ExternalEffectStep::Rejected { .. } | ExternalEffectStep::Failed { .. } => {
            return DeleteOutcome::Skipped;
        }
    }
    live_cache.remove_hash(&tf.info_hash);
    finalize_deleted_boost_task(state, plugin, tf, cleanup_files, now, parent)
}

#[allow(clippy::too_many_arguments)]
fn has_host_protection_conflict(
    state: &ApiState,
    plugin: &PluginRecord,
    dl_id: DownloaderId,
    tf: &BoostTaskFactRecord,
    cleanup_files: bool,
    can_bypass_hold: bool,
    live_cache: &mut LiveDownloaderFilesCache,
    now: i64,
) -> bool {
    let Ok((mut protections, all_active, downloaders)) = state
        .store
        .with_read_snapshot(
            &[Db::Library, Db::App, Db::Subscribe],
            std::time::Duration::from_secs(2),
            || {
                let prot = state.store.load_boost_protection_sets()?;
                let all_active = state.store.list_active_boost_task_facts()?;
                let downloaders = state.store.list_downloaders()?;
                Ok((prot, all_active, downloaders))
            },
        )
        .and_then(|r| r)
    else {
        return true;
    };
    expand_protection_sets_off_lock(&mut protections);

    let exclude_ids = HashSet::from([tf.task_fact_id.clone()]);
    let (mut sib_paths, mut active) = collect_db_sibling_paths(&all_active, &exclude_ids);
    active.include_ordinary(&protections);
    let all_active_hashes = &mut active.hashes;
    let hash_norm = tf.info_hash.trim().to_ascii_lowercase();
    if !hash_norm.is_empty()
        && !all_active_hashes
            .iter()
            .any(|(d, h)| *d == tf.downloader_id && h == &hash_norm)
    {
        all_active_hashes.push((tf.downloader_id, hash_norm.clone()));
    }
    let dl_row = downloaders.iter().find(|row| row.id == dl_id);
    if !live_cache.ensure_loaded(state, dl_id, dl_row, all_active_hashes) {
        return true;
    }
    live_cache.extend_sibling_paths(&hash_norm, &mut sib_paths);

    let Some(live_entry) = live_cache.tasks_by_hash.get(&hash_norm) else {
        return true;
    };
    if live_entry.files.claimed_by_app {
        return true;
    }
    if cleanup_files {
        if !protections.ordinary_endpoint_matches(dl_id, live_cache.endpoint.as_deref()) {
            return true;
        }
        let Ok(protected) = extend_sibling_paths_from_live_downloaders(
            state,
            &downloaders,
            std::slice::from_ref(tf),
            &active,
            &protections,
            Some(dl_id),
            &mut sib_paths,
        ) else {
            return true;
        };
        if protected.overlaps(&live_entry.file_paths) {
            return true;
        }
    }
    expand_path_set_off_lock(&mut sib_paths);
    if cleanup_files
        && let Err(reason) = precheck_auto_cleanup_prerequisites(
            state,
            plugin,
            tf,
            dl_id,
            &live_entry.files,
            &live_cache.path_maps,
        )
    {
        tracing::warn!(
            plugin_id = %plugin.plugin_id,
            task_fact_id = %tf.task_fact_id,
            reason,
            "boost dynamic eviction pre-check blocked task deletion before removing torrent"
        );
        return true;
    }
    if tf.hr_active != Some(false)
        || tf.hr_until.is_some_and(|u| u > now)
        || (!can_bypass_hold && tf.hold_until.is_some_and(|u| u > now))
        || protections.active_subscribe_hashes.contains(&hash_norm)
    {
        return true;
    }
    if !live_entry.file_paths.is_empty() {
        path_list_conflicts(&live_entry.file_paths, &protections, &sib_paths)
    } else if let Some(fp) = &live_entry.fallback_path {
        path_list_conflicts(std::slice::from_ref(fp), &protections, &sib_paths)
    } else {
        false
    }
}

fn path_list_conflicts(
    paths: &[String],
    protections: &BoostProtectionSets,
    sibling_paths: &HashSet<String>,
) -> bool {
    paths.iter().any(|p| {
        path_is_in_set(p, &protections.library_paths)
            || path_is_in_set(p, &protections.transfer_paths)
            || path_is_in_set(p, sibling_paths)
    })
}
