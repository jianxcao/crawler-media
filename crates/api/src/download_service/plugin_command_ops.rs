use std::collections::HashSet;
use std::str::FromStr;

use domain::DownloaderId;
use serde::Deserialize;
use serde_json::json;
use store::Db;
use store::download_operations::{
    BoostProtectionSets, BoostProtectionState, BoostTaskFactRecord, BoostTaskState,
    DownloadOwnershipRecord, DownloadOwnershipState, UpsertBoostTaskFactInput,
};
use store::plugins::PluginGrantScope;

use super::plugin_command_cleanup::{execute_delete_files, execute_prepare_cleanup};
use super::plugin_command_delete::execute_staged_delete_task;
use super::plugin_command_verify::verify_remote_boost_target;
use super::task_delete_boost::{ObservedStorageRoot, parse_delete_intent, verify_storage_roots};
use crate::delivery;
use crate::management::ApiState;
use crate::plugins::boost::{expand_protection_sets_off_lock, extract_plan_paths, path_is_in_set};
use crate::plugins::command_targets::grant_scopes_cover_downloader;
use crate::plugins::effect::sanitize_prefixed_phase;
use crate::plugins::{ExternalEffectStep, PluginEffectContext};

#[derive(Deserialize)]
pub(super) struct AdminControlPayload {
    #[serde(default)]
    pub(super) task_fact_id: Option<String>,
    #[serde(default)]
    pub(super) task_id: Option<String>,
    #[serde(default)]
    pub(super) downloader_id: Option<String>,
    #[serde(default)]
    pub(super) expected_revision: Option<i64>,
    pub(super) action: String,
    #[serde(default)]
    pub(super) hashes: Vec<String>,
    #[serde(default)]
    pub(super) tags: Vec<String>,
    #[serde(default)]
    pub(super) category: Option<String>,
    #[serde(default)]
    pub(super) upload_limit: Option<u64>,
    #[serde(default)]
    pub(super) download_limit: Option<u64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct AdminDeleteTaskPayload {
    pub(super) task_id: Option<String>,
    pub(super) task_handle: Option<String>,
    pub(super) info_hash: Option<String>,
    pub(super) downloader_id: Option<String>,
    pub(super) expected_revision: Option<i64>,
}

#[derive(Deserialize)]
pub(super) struct PrepareTargetItem {
    pub(super) task_id: String,
    #[serde(default)]
    pub(super) expected_revision: Option<i64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct AdminPrepareCleanupPayload {
    pub(super) downloader_id: Option<String>,
    pub(super) task_ids: Vec<String>,
    pub(super) targets: Vec<PrepareTargetItem>,
    pub(super) reason: Option<String>,
    pub(super) ttl_secs: Option<i64>,
}

#[derive(Deserialize)]
pub(super) struct AdminDeleteFilesPayload {
    pub(super) host_file_plan_handle: String,
    #[serde(default)]
    pub(super) revision: Option<i64>,
    #[serde(default)]
    pub(super) confirmation_token: Option<String>,
}

pub(super) fn sanitize_phase(prefix: &str, err: impl std::fmt::Display) -> String {
    sanitize_prefixed_phase(prefix, err)
}

fn rejected(phase: impl Into<String>) -> ExternalEffectStep {
    ExternalEffectStep::Rejected {
        phase: phase.into(),
    }
}

fn failed(phase: impl Into<String>) -> ExternalEffectStep {
    ExternalEffectStep::Failed {
        phase: phase.into(),
    }
}

pub(super) fn parse_opt_dl_scope_checked(
    raw: Option<&str>,
    targets: &[PluginGrantScope],
) -> Result<Option<DownloaderId>, ExternalEffectStep> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let Ok(dl_id) = DownloaderId::from_str(s) else {
        return Err(rejected("invalid-downloader"));
    };
    if !grant_scopes_cover_downloader(targets, dl_id) {
        return Err(rejected("target-mismatch"));
    }
    Ok(Some(dl_id))
}

pub(super) fn collect_prepare_cleanup_items(
    req: &AdminPrepareCleanupPayload,
) -> Result<(String, Option<i64>), &'static str> {
    let mut items: Vec<(String, Option<i64>)> = Vec::new();
    for t in &req.targets {
        let trimmed = t.task_id.trim();
        if trimmed.is_empty() {
            return Err("missing-targets");
        }
        items.push((trimmed.to_string(), t.expected_revision));
    }
    for tid in &req.task_ids {
        let trimmed = tid.trim();
        if trimmed.is_empty() {
            return Err("missing-targets");
        }
        if !items.iter().any(|(id, _)| id == trimmed) {
            items.push((trimmed.to_string(), None));
        } else if req.task_ids.len() > 1 {
            return Err("multiple-targets-unsupported");
        }
    }
    if items.is_empty() {
        return Err("missing-targets");
    }
    if items.len() != 1 {
        return Err("multiple-targets-unsupported");
    }
    Ok(items.remove(0))
}

pub(super) fn find_task_for_plugin(
    store: &store::Store,
    plugin_id: &str,
    handle_opt: Option<&str>,
    dl_opt: Option<DownloaderId>,
) -> Result<Option<BoostTaskFactRecord>, store::StoreError> {
    let Some(raw) = handle_opt.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if let Some(tf) = store.find_boost_task_fact_by_handle(plugin_id, raw)? {
        if dl_opt.is_none_or(|dl| dl == tf.downloader_id) {
            return Ok(Some(tf));
        }
        if tf.task_fact_id == raw {
            return Ok(None);
        }
    }
    if let Some(dl_id) = dl_opt {
        return store.get_boost_task_fact_by_hash(plugin_id, dl_id, raw);
    }
    Ok(None)
}

pub(super) fn verify_owned_task(
    store: &store::Store,
    tf: &BoostTaskFactRecord,
    plugin_id: &str,
) -> Result<DownloadOwnershipRecord, &'static str> {
    if tf.plugin_id != plugin_id {
        return Err("foreign-task");
    }
    let Ok(Some(own)) = store.get_download_ownership(tf.downloader_id, &tf.ownership_tag) else {
        return Err("ownership-missing");
    };
    if own.plugin_id.as_deref() != Some(plugin_id) {
        return Err("foreign-task");
    }
    if tf.state == BoostTaskState::Cleaned {
        return Err("already-cleaned");
    }
    if matches!(
        tf.state,
        BoostTaskState::Downloading | BoostTaskState::Seeding | BoostTaskState::Paused
    ) && own.ownership_state != DownloadOwnershipState::Owned
    {
        return Err("foreign-or-broken-task");
    }
    Ok(own)
}

pub(super) fn check_protection_eligible(
    tf: &BoostTaskFactRecord,
    paths: &[String],
    protections: &BoostProtectionSets,
    sibling_paths: &HashSet<String>,
    now: i64,
    allow_transfer_active: bool,
) -> Result<(), &'static str> {
    check_protection_eligible_with_hold(
        tf,
        paths,
        protections,
        sibling_paths,
        now,
        allow_transfer_active,
        false,
    )
}

pub(super) fn check_protection_eligible_with_hold(
    tf: &BoostTaskFactRecord,
    paths: &[String],
    protections: &BoostProtectionSets,
    sibling_paths: &HashSet<String>,
    now: i64,
    allow_transfer_active: bool,
    bypass_hold_active: bool,
) -> Result<(), &'static str> {
    let can_bypass_hold = bypass_hold_active && tf.state == BoostTaskState::Downloading;
    if tf.hr_active != Some(false) {
        return Err("protection-denied:hr");
    }
    if tf.hr_until.is_some_and(|u| u > now) {
        return Err("protection-denied:hr-until");
    }
    if !can_bypass_hold && tf.hold_until.is_some_and(|u| u > now) {
        return Err("protection-denied:hold-until");
    }
    let state_ok = tf.protection_state == BoostProtectionState::Eligible
        || (can_bypass_hold
            && tf.protection_state == BoostProtectionState::Protected
            && tf.protection_reason.as_deref() == Some("hold-active"));
    if !state_ok {
        return Err("protection-denied:state");
    }
    if !allow_transfer_active {
        let hash_norm = tf.info_hash.trim().to_ascii_lowercase();
        if protections.active_subscribe_hashes.contains(&hash_norm)
            || paths
                .iter()
                .any(|p| path_is_in_set(p, &protections.transfer_paths))
        {
            return Err("protection-denied:transfer-active");
        }
    }
    if paths
        .iter()
        .any(|p| path_is_in_set(p, &protections.library_paths))
    {
        return Err("protection-denied:library-referenced");
    }
    if paths.iter().any(|p| path_is_in_set(p, sibling_paths)) {
        return Err("protection-denied:shared-path");
    }
    Ok(())
}

pub(crate) fn is_active_boost_task_state(state: BoostTaskState) -> bool {
    matches!(
        state,
        BoostTaskState::Downloading | BoostTaskState::Seeding | BoostTaskState::Paused
    )
}

#[derive(Default)]
pub(crate) struct ActiveSiblings {
    pub(crate) hashes: Vec<(DownloaderId, String)>,
    // None for any task makes the whole disabled downloader unbounded.
    roots: std::collections::HashMap<DownloaderId, Option<Vec<ObservedStorageRoot>>>,
}

fn original_active_roots(task: &BoostTaskFactRecord) -> Option<Vec<ObservedStorageRoot>> {
    let (_, intent) = parse_delete_intent(task)?;
    let evidence = intent.host_evidence?;
    (intent.status == "pending"
        && intent.ownership_tag == task.ownership_tag
        && intent.info_hash.eq_ignore_ascii_case(&task.info_hash)
        && evidence.has_verified_host_binding())
    .then_some(evidence.roots)
}

pub(crate) fn collect_db_sibling_paths(
    all_tasks: &[BoostTaskFactRecord],
    exclude_ids: &HashSet<String>,
) -> (HashSet<String>, ActiveSiblings) {
    let mut set = HashSet::new();
    let mut active = ActiveSiblings::default();
    for t in all_tasks {
        if t.state == BoostTaskState::Cleaned || exclude_ids.contains(&t.task_fact_id) {
            continue;
        }
        for p in extract_plan_paths(t) {
            set.insert(p);
        }
        if is_active_boost_task_state(t.state) {
            let h = t.info_hash.trim().to_ascii_lowercase();
            let roots = active
                .roots
                .entry(t.downloader_id)
                .or_insert_with(|| Some(Vec::new()));
            if let Some(current) = roots {
                if let Some(observed) = original_active_roots(t) {
                    current.extend(observed);
                } else {
                    *roots = None;
                }
            }
            active.hashes.push((t.downloader_id, h));
        }
    }
    (set, active)
}

pub(crate) fn normalize_task_file_path(
    save_path: &str,
    file: &std::path::Path,
    path_maps: &[downloader::PathMap],
) -> String {
    super::task_file_paths::resolve_task_file_path_lossy(save_path, file, path_maps)
}

/// A disabled Downloader must not be contacted, but an active task on
/// it can still use any file beneath its mapped roots. No roots is not
/// evidence that the sibling has no files.
#[derive(Default)]
pub(crate) struct ProtectedSiblingRoots {
    roots: HashSet<String>,
    unknown: bool,
}

impl ProtectedSiblingRoots {
    pub(crate) fn protect(&mut self, row: Option<&store::DownloaderRow>, active: &ActiveSiblings) {
        let Some(row) = row.filter(|row| !row.path_maps.is_empty()) else {
            self.unknown = true;
            return;
        };
        // Stopping a downloader can also replace its maps. Only a complete
        // pre-detach observation proves the task's old roots. Current maps
        // may add protection, never narrow the original one. No RPC here.
        let Some(Some(original)) = active.roots.get(&row.id) else {
            self.unknown = true;
            return;
        };
        if verify_storage_roots(original).is_err() {
            self.unknown = true;
            return;
        }
        self.roots.extend(
            original
                .iter()
                .map(|root| store::path_key::normalize_path_key(&root.canonical_path)),
        );
        for map in &row.path_maps {
            let remote = std::path::Path::new(&map.from);
            if !remote.is_absolute()
                || !map.to.is_absolute()
                || remote
                    .components()
                    .chain(map.to.components())
                    .any(|c| c == std::path::Component::ParentDir)
            {
                self.unknown = true;
                return;
            }
            let Ok(canonical) = map.to.canonicalize() else {
                self.unknown = true;
                return;
            };
            if canonical.parent().is_none() || !canonical.is_dir() {
                self.unknown = true;
                return;
            }
            for path in [&map.to, &canonical] {
                let Some(path) = path.to_str() else {
                    self.unknown = true;
                    return;
                };
                self.roots.insert(store::path_key::normalize_path_key(path));
            }
        }
    }

    pub(crate) fn overlaps(&self, paths: &[String]) -> bool {
        self.unknown
            || paths.iter().any(|path| {
                path_is_in_set(path, &self.roots)
                    || std::path::Path::new(path)
                        .parent()
                        .and_then(std::path::Path::to_str)
                        .is_some_and(|parent| path_is_in_set(parent, &self.roots))
            })
    }
}

pub(crate) fn extend_sibling_paths_from_live_downloaders(
    state: &ApiState,
    downloader_ids: &[DownloaderId],
    excluded_target_hashes: &HashSet<(DownloaderId, String)>,
    active: &ActiveSiblings,
    sibling_paths: &mut HashSet<String>,
) -> Result<ProtectedSiblingRoots, downloader::DownloaderError> {
    let mut protected = ProtectedSiblingRoots::default();
    for &dl_id in downloader_ids {
        let dl_row = state
            .store
            .get_downloader(dl_id)
            .map_err(|e| downloader::DownloaderError::Message(e.to_string()))?;
        let has_active = active.hashes.iter().any(|(id, hash)| {
            *id == dl_id && !excluded_target_hashes.contains(&(dl_id, hash.clone()))
        });
        let is_nil_fallback = dl_id.as_uuid().is_nil() && dl_row.is_none();
        if !is_nil_fallback && dl_row.as_ref().is_none_or(|row| !row.enabled) {
            if has_active {
                protected.protect(dl_row.as_ref(), active);
            }
            continue;
        }
        let client = match delivery::frozen_client_for_store_id(
            &state.store,
            &state.downloader,
            Some(dl_id),
        ) {
            Ok(client) => client,
            Err(err) if dl_row.as_ref().is_some_and(|r| r.enabled) => return Err(err),
            Err(_) => {
                if has_active {
                    protected.protect(None, active);
                }
                continue;
            }
        };
        let path_maps = client
            .path_maps()
            .or_else(|| dl_row.as_ref().map(|r| r.path_maps.as_slice()))
            .unwrap_or(&[]);
        let mut other_hashes: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        let snaps = match client.task_snapshots() {
            Ok(snaps) => snaps,
            Err(err)
                if is_nil_fallback && err.to_string().contains("missing default Downloader") =>
            {
                if has_active {
                    protected.protect(None, active);
                }
                continue;
            }
            Err(err) => return Err(err),
        };
        for snap in snaps {
            let h = snap.info_hash.trim().to_ascii_lowercase();
            if !h.is_empty() && !excluded_target_hashes.contains(&(dl_id, h.clone())) {
                other_hashes.insert(h, snap.name);
            }
        }
        for (sib_dl, sib_h) in &active.hashes {
            if *sib_dl == dl_id
                && !sib_h.is_empty()
                && !excluded_target_hashes.contains(&(dl_id, sib_h.clone()))
            {
                other_hashes.entry(sib_h.clone()).or_default();
            }
        }
        for (hash, snap_name) in other_hashes {
            let Some(fset) = client.task_files_by_hash(&hash)? else {
                continue;
            };
            if !fset.files.is_empty() {
                for file in &fset.files {
                    sibling_paths.insert(normalize_task_file_path(
                        &fset.save_path,
                        &file.path,
                        path_maps,
                    ));
                }
            } else if !fset.save_path.trim().is_empty() && !snap_name.trim().is_empty() {
                let joined = std::path::Path::new(&fset.save_path).join(snap_name.trim());
                let mapped = downloader::apply_maps(&joined, path_maps);
                sibling_paths.insert(mapped.to_string_lossy().into_owned());
            }
        }
    }
    Ok(protected)
}

pub(super) fn sibling_paths_for(
    store: &store::Store,
    exclude_task_fact_id: &str,
) -> Result<(HashSet<String>, ActiveSiblings), store::StoreError> {
    let all = store.list_active_boost_task_facts()?;
    let exclude = HashSet::from([exclude_task_fact_id.to_string()]);
    Ok(collect_db_sibling_paths(&all, &exclude))
}

pub(super) fn execute_downloader_command_step(
    state: &ApiState,
    ctx: &PluginEffectContext<'_>,
) -> ExternalEffectStep {
    let Some(plugin_id) = ctx.plugin_id else {
        return rejected("missing-plugin-id");
    };
    let Some(raw) = ctx.payload else {
        return rejected("missing-payload");
    };
    match ctx.kind {
        "downloader.control" => execute_control(state, plugin_id, ctx.targets, raw, ctx.now),
        "downloader.delete-task" => {
            execute_delete_task(state, plugin_id, ctx.targets, raw, ctx.now)
        }
        "downloader.prepare-cleanup" => {
            execute_prepare_cleanup(state, plugin_id, ctx.targets, raw, ctx.now)
        }
        "downloader.delete-files" => execute_delete_files(state, ctx, plugin_id, raw),
        _ => rejected("unsupported-command"),
    }
}

fn resolve_control_task(
    state: &ApiState,
    plugin_id: &str,
    targets: &[PluginGrantScope],
    req: &AdminControlPayload,
) -> Result<(BoostTaskFactRecord, DownloadOwnershipRecord), ExternalEffectStep> {
    let dl_opt = parse_opt_dl_scope_checked(req.downloader_id.as_deref(), targets)?;
    let handle = req
        .task_fact_id
        .as_deref()
        .or(req.task_id.as_deref())
        .or_else(|| req.hashes.first().map(String::as_str));
    let Ok(Some(tf)) = find_task_for_plugin(&state.store, plugin_id, handle, dl_opt) else {
        return Err(rejected("task-not-found"));
    };
    let own = match verify_owned_task(&state.store, &tf, plugin_id) {
        Ok(own) => own,
        Err(phase) => return Err(rejected(phase)),
    };
    if !grant_scopes_cover_downloader(targets, tf.downloader_id) {
        return Err(rejected("target-mismatch"));
    }
    if req.expected_revision.is_some_and(|rev| rev != tf.revision) {
        return Err(rejected("revision-conflict"));
    }
    if !is_active_boost_task_state(tf.state) {
        return Err(rejected("invalid-task-state"));
    }
    Ok((tf, own))
}

fn execute_control(
    state: &ApiState,
    plugin_id: &str,
    targets: &[PluginGrantScope],
    raw: &[u8],
    now: i64,
) -> ExternalEffectStep {
    let Ok(req) = serde_json::from_slice::<AdminControlPayload>(raw) else {
        return rejected("invalid-payload");
    };
    let (tf, own) = match resolve_control_task(state, plugin_id, targets, &req) {
        Ok(pair) => pair,
        Err(step) => return step,
    };
    let action = req.action.trim().to_ascii_lowercase();
    if action == "pause"
        && let Err(phase) = check_protection_eligible(
            &tf,
            &[],
            &BoostProtectionSets::default(),
            &HashSet::new(),
            now,
            true,
        )
    {
        return rejected(phase);
    }
    let Ok(client) = delivery::frozen_client_for_store_id(
        &state.store,
        &state.downloader,
        Some(tf.downloader_id),
    ) else {
        return failed("downloader-unavailable");
    };
    let verified = match verify_remote_boost_target(client.as_ref(), &tf, &own) {
        Ok(verified) => verified,
        Err(step) => return step,
    };
    let pinned = verified
        .task_instance_id()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let session = verified.session_id();
    let res = match action.as_str() {
        "pause" => match pinned {
            Some(id) => client.pause_task_instance(&tf.info_hash, id, session),
            None => client.pause_task(&tf.info_hash),
        },
        "resume" => match pinned {
            Some(id) => client.resume_task_instance(&tf.info_hash, id, session),
            None => client.resume_task(&tf.info_hash),
        },
        "tags" => match pinned {
            Some(id) => client.set_task_tags_instance(&tf.info_hash, id, session, &req.tags),
            None => client.set_task_tags(&tf.info_hash, &req.tags),
        },
        "category" => {
            let Some(cat) = req.category.as_deref() else {
                return rejected("missing-category");
            };
            client.set_task_category(&tf.info_hash, cat)
        }
        "limits" => match pinned {
            Some(id) => client.set_task_limits_instance(
                &tf.info_hash,
                id,
                session,
                req.upload_limit,
                req.download_limit,
            ),
            None => client.set_task_limits(&tf.info_hash, req.upload_limit, req.download_limit),
        },
        _ => return rejected("invalid-control-action"),
    };
    if let Err(err) = res {
        return failed(sanitize_phase("downloader-control-failed", err));
    }
    if matches!(action.as_str(), "pause" | "resume") {
        let next_state = if action == "pause" {
            BoostTaskState::Paused
        } else {
            BoostTaskState::Downloading
        };
        let _ = state
            .store
            .upsert_boost_task_fact(&UpsertBoostTaskFactInput {
                task_fact_id: tf.task_fact_id.clone(),
                plugin_id: tf.plugin_id.clone(),
                quota_key: tf.quota_key.clone(),
                downloader_id: tf.downloader_id,
                ownership_tag: tf.ownership_tag.clone(),
                info_hash: tf.info_hash.clone(),
                site_id: tf.site_id,
                state: next_state,
                occupied_bytes: tf.occupied_bytes,
                retained_bytes: tf.retained_bytes,
                hr_active: tf.hr_active,
                hr_until: tf.hr_until,
                hold_until: tf.hold_until,
                free_until: tf.free_until,
                protection_state: tf.protection_state,
                protection_reason: tf.protection_reason.clone(),
                observed_at: now,
                expected_revision: Some(tf.revision),
                now_utc: now,
            });
    }
    ExternalEffectStep::Succeeded {
        result: serde_json::to_vec(&json!({
            "task_id": tf.task_fact_id,
            "downloader_id": tf.downloader_id.to_string(),
            "info_hash": tf.info_hash,
            "action": action,
        }))
        .ok(),
    }
}

fn load_delete_task_context(
    state: &ApiState,
    plugin_id: &str,
    targets: &[PluginGrantScope],
    raw: &[u8],
) -> Result<
    (
        BoostTaskFactRecord,
        DownloadOwnershipRecord,
        BoostProtectionSets,
        Option<store::DownloaderRow>,
    ),
    ExternalEffectStep,
> {
    let Ok(req) = serde_json::from_slice::<AdminDeleteTaskPayload>(raw) else {
        return Err(rejected("invalid-payload"));
    };
    let dl_opt = parse_opt_dl_scope_checked(req.downloader_id.as_deref(), targets)?;
    let handle = req
        .task_id
        .as_deref()
        .or(req.task_handle.as_deref())
        .or(req.info_hash.as_deref());
    let Ok(Some(tf)) = find_task_for_plugin(&state.store, plugin_id, handle, dl_opt) else {
        return Err(rejected("task-not-found"));
    };
    let own = match verify_owned_task(&state.store, &tf, plugin_id) {
        Ok(own) => own,
        Err(phase) => return Err(rejected(phase)),
    };
    if !grant_scopes_cover_downloader(targets, tf.downloader_id) {
        return Err(rejected("target-mismatch"));
    }
    if req.expected_revision.is_some_and(|rev| rev != tf.revision) {
        return Err(rejected("revision-conflict"));
    }
    if !is_active_boost_task_state(tf.state) {
        return Err(rejected("invalid-task-state"));
    }
    let Ok((mut protections, dl_row)) = state
        .store
        .with_read_snapshot(
            &[Db::Library, Db::App, Db::Subscribe],
            std::time::Duration::from_secs(2),
            || {
                let dl_row = state.store.get_downloader(tf.downloader_id)?;
                let prot = state.store.load_boost_protection_sets()?;
                Ok((prot, dl_row))
            },
        )
        .and_then(|r| r)
    else {
        return Err(failed("read-protection-failed"));
    };
    expand_protection_sets_off_lock(&mut protections);
    Ok((tf, own, protections, dl_row))
}

pub(crate) fn execute_delete_task(
    state: &ApiState,
    plugin_id: &str,
    targets: &[PluginGrantScope],
    raw: &[u8],
    now: i64,
) -> ExternalEffectStep {
    execute_delete_task_with_hold_policy(state, plugin_id, targets, raw, now, false)
}

pub(crate) fn execute_delete_task_with_hold_policy(
    state: &ApiState,
    plugin_id: &str,
    targets: &[PluginGrantScope],
    raw: &[u8],
    now: i64,
    bypass_hold_active: bool,
) -> ExternalEffectStep {
    let (tf, own, protections, dl_row) =
        match load_delete_task_context(state, plugin_id, targets, raw) {
            Ok(ctx) => ctx,
            Err(step) => return step,
        };
    if let Err(phase) = check_protection_eligible_with_hold(
        &tf,
        &[],
        &protections,
        &HashSet::new(),
        now,
        false,
        bypass_hold_active,
    ) {
        return rejected(phase);
    }
    let Ok(client) = delivery::frozen_client_for_store_id(
        &state.store,
        &state.downloader,
        Some(tf.downloader_id),
    ) else {
        return failed("downloader-unavailable");
    };
    let path_maps = client
        .path_maps()
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            dl_row
                .as_ref()
                .map(|row| row.path_maps.clone())
                .unwrap_or_default()
        });
    execute_staged_delete_task(
        state,
        client.as_ref(),
        &tf,
        &own,
        &protections,
        &path_maps,
        now,
        bypass_hold_active,
    )
}
