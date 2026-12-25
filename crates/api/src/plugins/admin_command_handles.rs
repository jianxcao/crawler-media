use std::str::FromStr;

use domain::{DownloaderId, SiteId, UserId};
use serde_json::{Value, json};
use store::Store;
use store::plugins::{
    BoundOwnedDownloadTarget, PluginCommandTarget, PluginIndexerSearchSiteBinding, PluginRecord,
};

use super::types::PluginServiceError;
use crate::management::ApiState;

fn verify_owned_download_handle(
    state: &ApiState,
    plugin: &PluginRecord,
    actor_user_id: UserId,
    handle: &str,
) -> Result<BoundOwnedDownloadTarget, PluginServiceError> {
    let verified = state.plugins.verify_ui_handle(
        &plugin.plugin_id,
        plugin.generation,
        actor_user_id,
        Some("owned_download"),
        handle,
    )?;
    let target: BoundOwnedDownloadTarget =
        serde_json::from_str(&verified.entity_id).map_err(|_| {
            PluginServiceError::conflict(
                "plugin.stale_handle",
                "owned download handle lacks exact binding; select the task again",
            )
        })?;
    let valid_ids = match &target {
        BoundOwnedDownloadTarget::TaskFact { task_fact_id, .. } => !task_fact_id.trim().is_empty(),
        BoundOwnedDownloadTarget::Ownership {
            operation_id,
            ownership_tag,
            ..
        } => !operation_id.trim().is_empty() && !ownership_tag.trim().is_empty(),
    };
    if !valid_ids
        || target.expected_revision() <= 0
        || target.expected_revision() != verified.revision
    {
        return Err(PluginServiceError::conflict(
            "plugin.stale_handle",
            "owned download handle binding is invalid; select the task again",
        ));
    }
    Ok(target)
}

fn verify_caller_revision(
    obj: &serde_json::Map<String, Value>,
    keys: &[&str],
    bound_rev: i64,
) -> Result<(), PluginServiceError> {
    for key in keys {
        if let Some(val) = obj.get(*key) {
            let parsed = parse_revision_value(val).ok_or_else(|| {
                PluginServiceError::invalid(
                    "plugin.invalid_input",
                    format!("{key} must be an integer or numeric string"),
                )
            })?;
            if parsed != bound_rev {
                return Err(PluginServiceError::conflict(
                    "plugin.revision_conflict",
                    format!("{key} does not match the selected download handle revision"),
                ));
            }
        }
    }
    Ok(())
}

fn reject_host_reserved_download_fields(
    obj: &serde_json::Map<String, Value>,
) -> Result<(), PluginServiceError> {
    if obj.contains_key("bound_target") || obj.contains_key("bound_targets") {
        return Err(PluginServiceError::invalid(
            "plugin.invalid_input",
            "bound_target/bound_targets are reserved for the host",
        ));
    }
    Ok(())
}

fn observe_enabled_site(
    store: &Store,
    sid: SiteId,
) -> Result<store::SiteObservation, PluginServiceError> {
    let obs = store.observe_site(sid)?.ok_or_else(|| {
        PluginServiceError::not_found("site.missing", "target site does not exist")
    })?;
    if !obs.site().enabled {
        return Err(PluginServiceError::conflict(
            "plugin.site_disabled",
            "target site is disabled",
        ));
    }
    Ok(obs)
}

fn verify_site_ui_handle(
    state: &ApiState,
    plugin: &PluginRecord,
    actor_user_id: UserId,
    handle: &str,
) -> Result<store::SiteObservation, PluginServiceError> {
    let verified = state.plugins.verify_ui_handle(
        &plugin.plugin_id,
        plugin.generation,
        actor_user_id,
        Some("site"),
        handle,
    )?;
    let sid = SiteId::from_str(&verified.entity_id).map_err(|_| {
        PluginServiceError::invalid("plugin.invalid_handle", "invalid site handle target")
    })?;
    let obs = state
        .store
        .observe_site(sid)?
        .ok_or_else(super::ui_indexer::stale_site)?;
    if verified.revision != obs.revision()
        || verified.site_version.as_deref()
            != Some(state.plugins.ui_handles().site_version(&obs).as_str())
    {
        return Err(super::ui_indexer::stale_site());
    }
    if !obs.site().enabled {
        return Err(PluginServiceError::conflict(
            "plugin.site_disabled",
            "target site is disabled",
        ));
    }
    Ok(obs)
}

fn resolve_indexer_search_handles(
    state: &ApiState,
    plugin: &PluginRecord,
    actor_user_id: UserId,
    obj: &mut serde_json::Map<String, Value>,
) -> Result<(), PluginServiceError> {
    if obj.contains_key("site_bindings") {
        return Err(PluginServiceError::invalid(
            "plugin.invalid_input",
            "site_bindings are reserved for the host",
        ));
    }
    if obj.contains_key("sites") && obj.contains_key("site_handle") {
        return Err(PluginServiceError::invalid(
            "plugin.invalid_input",
            "cannot provide both sites and site_handle",
        ));
    }
    if (obj.contains_key("sites") || obj.contains_key("site_handle"))
        && (obj.contains_key("site_id") || obj.contains_key("site_ids"))
    {
        return Err(PluginServiceError::invalid(
            "plugin.invalid_handle",
            "cannot combine opaque site handles with raw site_id/site_ids",
        ));
    }

    let bindings = if let Some(handles_val) = obj.remove("sites") {
        let arr = handles_val.as_array().ok_or_else(|| {
            PluginServiceError::invalid("plugin.invalid_handle", "sites must be an array")
        })?;
        if arr.is_empty() || arr.len() > 200 {
            return Err(PluginServiceError::invalid(
                "plugin.invalid_input",
                "sites must not be empty or contain more than 200 handles",
            ));
        }
        let mut bindings = Vec::<PluginIndexerSearchSiteBinding>::with_capacity(arr.len());
        for item in arr {
            let handle = item.as_str().ok_or_else(|| {
                PluginServiceError::invalid("plugin.invalid_handle", "sites items must be strings")
            })?;
            let observation = verify_site_ui_handle(state, plugin, actor_user_id, handle)?;
            let binding = PluginIndexerSearchSiteBinding::from_observation(&observation);
            if !bindings.iter().any(|v| v.site_id == binding.site_id) {
                bindings.push(binding);
            }
        }
        bindings
    } else if let Some(handle_val) = obj.remove("site_handle") {
        let handle = handle_val.as_str().ok_or_else(|| {
            PluginServiceError::invalid("plugin.invalid_handle", "site_handle must be a string")
        })?;
        let observation = verify_site_ui_handle(state, plugin, actor_user_id, handle)?;
        vec![PluginIndexerSearchSiteBinding::from_observation(
            &observation,
        )]
    } else {
        let parse = |raw: &Value| {
            raw.as_str()
                .and_then(|s| s.parse::<SiteId>().ok())
                .ok_or_else(|| {
                    PluginServiceError::invalid("plugin.invalid_input", "invalid site ID")
                })
        };
        let ids = match obj.get("site_ids") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(ids)) if ids.len() <= 200 => {
                ids.iter().map(parse).collect::<Result<Vec<_>, _>>()?
            }
            Some(_) => {
                return Err(PluginServiceError::invalid(
                    "plugin.invalid_input",
                    "site_ids must be an array of up to 200 IDs",
                ));
            }
        };
        let ids = if ids.is_empty() {
            let raw = obj.get("site_id").ok_or_else(|| {
                PluginServiceError::invalid(
                    "plugin.invalid_input",
                    "site_handle, sites, or site_id is required",
                )
            })?;
            vec![parse(raw)?]
        } else {
            ids
        };
        let mut bindings = Vec::<PluginIndexerSearchSiteBinding>::with_capacity(ids.len());
        for sid in ids {
            if !bindings.iter().any(|binding| binding.site_id == sid) {
                let obs = observe_enabled_site(&state.store, sid)?;
                bindings.push(PluginIndexerSearchSiteBinding::from_observation(&obs));
            }
        }
        bindings
    };

    let ids: Vec<_> = bindings.iter().map(|binding| binding.site_id).collect();
    obj.insert("site_id".into(), json!(ids.first()));
    obj.insert("site_ids".into(), json!(ids));
    obj.insert("site_bindings".into(), json!(bindings));
    Ok(())
}

fn resolve_prepare_cleanup_handles(
    state: &ApiState,
    plugin: &PluginRecord,
    actor_user_id: UserId,
    obj: &mut serde_json::Map<String, Value>,
) -> Result<bool, PluginServiceError> {
    reject_host_reserved_download_fields(obj)?;
    let Some(handles_val) = obj.remove("owned_task_handles") else {
        return Ok(false);
    };
    if obj.contains_key("task_ids")
        || obj.contains_key("targets")
        || obj.contains_key("task_id")
        || obj.contains_key("downloader_id")
    {
        return Err(PluginServiceError::invalid(
            "plugin.invalid_handle",
            "cannot combine owned_task_handles with raw task_ids/targets/task_id/downloader_id",
        ));
    }
    let arr = handles_val.as_array().ok_or_else(|| {
        PluginServiceError::invalid(
            "plugin.invalid_handle",
            "owned_task_handles must be an array",
        )
    })?;
    if arr.is_empty() {
        return Err(PluginServiceError::invalid(
            "plugin.invalid_handle",
            "owned_task_handles must not be empty",
        ));
    }
    let mut targets = Vec::with_capacity(arr.len());
    let mut bound_targets = Vec::with_capacity(arr.len());
    for item in arr {
        let handle = item.as_str().ok_or_else(|| {
            PluginServiceError::invalid(
                "plugin.invalid_handle",
                "owned_task_handles items must be strings",
            )
        })?;
        let bound = verify_owned_download_handle(state, plugin, actor_user_id, handle)?;
        verify_caller_revision(
            obj,
            &["expected_revision", "revision"],
            bound.expected_revision(),
        )?;
        targets.push(json!({
            "task_id": bound.display_id(),
            "expected_revision": bound.expected_revision(),
        }));
        bound_targets.push(serde_json::to_value(&bound).map_err(|e| {
            PluginServiceError::Io(format!("failed to serialize bound download target: {e}"))
        })?);
    }
    obj.remove("expected_revision");
    obj.remove("revision");
    obj.insert("targets".into(), Value::Array(targets));
    obj.insert("bound_targets".into(), Value::Array(bound_targets));
    Ok(true)
}

fn resolve_site_command_handle(
    state: &ApiState,
    plugin: &PluginRecord,
    actor_user_id: UserId,
    kind: &str,
    obj: &mut serde_json::Map<String, Value>,
) -> Result<bool, PluginServiceError> {
    if kind == "site.check-in" {
        ensure_fixed_site_action(obj, "check-in")?;
    } else if kind == "site.verify-session" {
        ensure_fixed_site_action(obj, "verify-session")?;
    }
    if let Some(handle_val) = obj.remove("site_handle") {
        let handle = handle_val.as_str().ok_or_else(|| {
            PluginServiceError::invalid("plugin.invalid_handle", "site_handle must be a string")
        })?;
        let observed = verify_site_ui_handle(state, plugin, actor_user_id, handle)?;
        let sid = observed.site().id;
        if let Some(existing) = obj.get("site_id").and_then(Value::as_str)
            && existing != sid.to_string()
        {
            return Err(PluginServiceError::invalid(
                "plugin.invalid_handle",
                "site_handle does not match site_id",
            ));
        }
        // The handle supplies the frozen Site observation. Explicit
        // client preconditions may narrow it, never be overwritten.
        if obj
            .get("expected_site_revision")
            .filter(|value| !value.is_null())
            .is_some_and(|value| value.as_i64() != Some(observed.revision()))
            || obj
                .get("expected_credential_epoch")
                .filter(|value| !value.is_null())
                .is_some_and(|value| {
                    value.as_str() != Some(observed.credential_epoch().storage_key())
                })
        {
            return Err(PluginServiceError::conflict(
                "plugin.site_changed",
                "site preconditions do not match the approved site handle",
            ));
        }
        obj.insert("site_id".into(), Value::String(sid.to_string()));
        obj.insert(
            "expected_site_revision".into(),
            Value::from(observed.revision()),
        );
        obj.insert(
            "expected_credential_epoch".into(),
            Value::String(observed.credential_epoch().storage_key().to_owned()),
        );
    }
    Ok(false)
}

fn resolve_single_owned_download_handle(
    state: &ApiState,
    plugin: &PluginRecord,
    actor_user_id: UserId,
    obj: &mut serde_json::Map<String, Value>,
) -> Result<bool, PluginServiceError> {
    reject_host_reserved_download_fields(obj)?;
    let Some(handle_val) = obj.remove("owned_task_handle") else {
        return Ok(false);
    };
    if obj.contains_key("task_id")
        || obj.contains_key("task_fact_id")
        || obj.contains_key("task_handle")
        || obj.contains_key("info_hash")
        || obj.contains_key("hashes")
        || obj.contains_key("downloader_id")
    {
        return Err(PluginServiceError::invalid(
            "plugin.invalid_handle",
            "cannot combine owned_task_handle with raw task or downloader fields",
        ));
    }
    let handle = handle_val.as_str().ok_or_else(|| {
        PluginServiceError::invalid(
            "plugin.invalid_handle",
            "owned_task_handle must be a string",
        )
    })?;
    let bound = verify_owned_download_handle(state, plugin, actor_user_id, handle)?;
    verify_caller_revision(
        obj,
        &["expected_revision", "revision"],
        bound.expected_revision(),
    )?;
    obj.remove("revision");
    if let Some(tf_id) = bound.task_fact_id() {
        obj.insert("task_fact_id".into(), Value::String(tf_id.to_string()));
    }
    obj.insert(
        "task_id".into(),
        Value::String(bound.display_id().to_string()),
    );
    obj.insert(
        "downloader_id".into(),
        Value::String(bound.downloader_id().to_string()),
    );
    obj.insert(
        "expected_revision".into(),
        Value::Number(bound.expected_revision().into()),
    );
    obj.insert(
        "bound_target".into(),
        serde_json::to_value(&bound).map_err(|e| {
            PluginServiceError::Io(format!("failed to serialize bound download target: {e}"))
        })?,
    );
    Ok(true)
}

pub(super) fn resolve_ui_command_handles(
    state: &ApiState,
    plugin: &PluginRecord,
    actor_user_id: UserId,
    kind: &str,
    payload: &mut Value,
) -> Result<bool, PluginServiceError> {
    let Some(obj) = payload.as_object_mut() else {
        if kind == "indexer.search" {
            return Err(PluginServiceError::invalid(
                "plugin.invalid_input",
                "indexer.search payload must be an object",
            ));
        }
        return Ok(false);
    };
    match kind {
        "site.maintenance" | "site.check-in" | "site.verify-session" => {
            resolve_site_command_handle(state, plugin, actor_user_id, kind, obj)
        }
        "indexer.search" => {
            resolve_indexer_search_handles(state, plugin, actor_user_id, obj)?;
            Ok(false)
        }
        "downloader.delete-task" | "downloader.control" => {
            resolve_single_owned_download_handle(state, plugin, actor_user_id, obj)
        }
        "downloader.prepare-cleanup" => {
            resolve_prepare_cleanup_handles(state, plugin, actor_user_id, obj)
        }
        "downloader.delete-files" => {
            if let Some(rev_val) = obj.get("revision")
                && !rev_val.is_null()
                && let Some(rev) = parse_revision_value(rev_val)
            {
                obj.insert("revision".into(), Value::Number(rev.into()));
            }
            Ok(false)
        }
        _ => Ok(false),
    }
}

fn ensure_fixed_site_action(
    obj: &mut serde_json::Map<String, Value>,
    expected: &str,
) -> Result<(), PluginServiceError> {
    match obj.get("action") {
        None | Some(Value::Null) => {
            obj.insert("action".into(), Value::String(expected.into()));
            Ok(())
        }
        Some(Value::String(actual)) if actual == expected => Ok(()),
        Some(_) => Err(PluginServiceError::invalid(
            "plugin.invalid_input",
            format!("action must be `{expected}`"),
        )),
    }
}

fn grants_cover_all_targets(
    grants: &[store::plugins::PluginGrant],
    capability: &str,
    targets: &[PluginCommandTarget],
) -> bool {
    !targets.is_empty()
        && targets.iter().all(|target| {
            grants.iter().any(|g| {
                g.capability == capability
                    && store::plugins::grant_scope_covers_command_target(&g.scope, target)
            })
        })
}

/// Resolve the effective command kind against the **selected targets** using Store's
/// scope coverage rules. Store read errors are always propagated (never swallowed).
pub(super) fn resolve_effective_admin_command_kind(
    store: &Store,
    plugin: &PluginRecord,
    kind: &str,
    targets: &[PluginCommandTarget],
) -> Result<String, PluginServiceError> {
    if !matches!(kind, "site.check-in" | "site.verify-session") {
        return Ok(kind.to_string());
    }
    let grants = store.get_plugin_grants(&plugin.plugin_id)?;
    let exact = format!("command:{kind}");
    if grants_cover_all_targets(&grants, &exact, targets) {
        return Ok(kind.to_string());
    }
    let Some(version) = store.get_plugin_version(&plugin.plugin_id, &plugin.package_hash)? else {
        return Ok(kind.to_string());
    };
    let manifest_declares_maint =
        serde_json::from_str::<plugin_package::PluginManifest>(&version.manifest_json)
            .ok()
            .is_some_and(|m| {
                m.components.iter().any(|comp| {
                    comp.permissions
                        .iter()
                        .any(|c| c == "command:site.maintenance")
                }) || m.ui.as_ref().is_some_and(|u| {
                    u.capabilities
                        .iter()
                        .any(|c| c == "command:site.maintenance")
                })
            });
    if manifest_declares_maint
        && grants_cover_all_targets(&grants, "command:site.maintenance", targets)
    {
        return Ok("site.maintenance".into());
    }
    Ok(kind.to_string())
}

pub(super) fn infer_admin_command_targets(
    store: &Store,
    plugin_id: &str,
    kind: &str,
    payload: &Value,
    host_bound_owned_download: bool,
) -> Vec<PluginCommandTarget> {
    let Some(obj) = payload.as_object() else {
        return vec![PluginCommandTarget::Global];
    };
    if host_bound_owned_download {
        if let Some(val) = obj.get("bound_target")
            && let Ok(bound) = serde_json::from_value::<BoundOwnedDownloadTarget>(val.clone())
        {
            return vec![PluginCommandTarget::Downloader(bound.downloader_id())];
        }
        if let Some(arr) = obj.get("bound_targets").and_then(Value::as_array) {
            let mut out = Vec::new();
            for item in arr {
                if let Ok(bound) = serde_json::from_value::<BoundOwnedDownloadTarget>(item.clone())
                {
                    let tgt = PluginCommandTarget::Downloader(bound.downloader_id());
                    if !out.contains(&tgt) {
                        out.push(tgt);
                    }
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
    }
    match kind {
        "site.maintenance" | "site.check-in" | "site.verify-session" => {
            if let Some(sid) = obj
                .get("site_id")
                .and_then(Value::as_str)
                .and_then(|s| SiteId::from_str(s).ok())
            {
                return vec![PluginCommandTarget::Site(sid)];
            }
        }
        "indexer.search" => {
            if let Some(arr) = obj.get("site_ids").and_then(Value::as_array) {
                let sids: Vec<PluginCommandTarget> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .filter_map(|s| SiteId::from_str(s).ok())
                    .map(PluginCommandTarget::Site)
                    .collect();
                if !sids.is_empty() {
                    return sids;
                }
            }
            if let Some(sid) = obj
                .get("site_id")
                .and_then(Value::as_str)
                .and_then(|s| SiteId::from_str(s).ok())
            {
                return vec![PluginCommandTarget::Site(sid)];
            }
        }
        "downloader.add" | "downloader.prepare-cleanup" | "downloader.delete-files" => {
            if let Some(dl_id) = obj
                .get("downloader_id")
                .and_then(Value::as_str)
                .and_then(|s| DownloaderId::from_str(s).ok())
            {
                return vec![PluginCommandTarget::Downloader(dl_id)];
            }
            if kind == "downloader.prepare-cleanup"
                && let Some(targets) = infer_prepare_cleanup_targets(store, plugin_id, obj)
            {
                return targets;
            }
            if kind == "downloader.delete-files"
                && let Some(plan_handle) = obj
                    .get("host_file_plan_handle")
                    .or_else(|| obj.get("plan_handle"))
                    .and_then(Value::as_str)
                && let Ok(Some(tf)) = store.get_boost_task_fact_by_plan(plan_handle.trim())
                && tf.plugin_id == plugin_id
            {
                return vec![PluginCommandTarget::Downloader(tf.downloader_id)];
            }
        }
        "downloader.delete-task" | "downloader.control" => {
            if let Some(dl_id) = obj
                .get("downloader_id")
                .and_then(Value::as_str)
                .and_then(|s| DownloaderId::from_str(s).ok())
            {
                return vec![PluginCommandTarget::Downloader(dl_id)];
            }
            let candidates = [
                obj.get("task_fact_id").and_then(Value::as_str),
                obj.get("task_id").and_then(Value::as_str),
                obj.get("task_handle").and_then(Value::as_str),
                obj.get("info_hash").and_then(Value::as_str),
                obj.get("hashes")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_str),
            ];
            for cand in candidates.into_iter().flatten() {
                if let Some(dl_id) = resolve_task_downloader(store, plugin_id, cand) {
                    return vec![PluginCommandTarget::Downloader(dl_id)];
                }
            }
        }
        _ => {}
    }
    vec![PluginCommandTarget::Global]
}

fn resolve_task_downloader(store: &Store, plugin_id: &str, tid: &str) -> Option<DownloaderId> {
    let trimmed = tid.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(Some(tf)) = store.get_boost_task_fact(trimmed) {
        return (tf.plugin_id == plugin_id
            && tf.state != store::download_operations::BoostTaskState::Cleaned)
            .then_some(tf.downloader_id);
    }
    if let Ok(Some(tf)) = store.find_boost_task_fact_by_handle(plugin_id, trimmed) {
        return Some(tf.downloader_id);
    }
    store
        .list_owned_download_tasks()
        .ok()?
        .into_iter()
        .find(|t| {
            t.plugin_id.as_deref() == Some(plugin_id)
                && (t.task_id == trimmed
                    || t.ownership_tag == trimmed
                    || t.operation_id == trimmed
                    || t.info_hash
                        .as_deref()
                        .is_some_and(|h| h.eq_ignore_ascii_case(trimmed)))
        })
        .map(|t| t.downloader_id)
}

fn infer_prepare_cleanup_targets(
    store: &Store,
    plugin_id: &str,
    obj: &serde_json::Map<String, Value>,
) -> Option<Vec<PluginCommandTarget>> {
    let mut dl_ids = Vec::new();
    let mut push_tid = |tid: &str| {
        if let Some(dl_id) = resolve_task_downloader(store, plugin_id, tid)
            && !dl_ids.contains(&dl_id)
        {
            dl_ids.push(dl_id);
        }
    };
    if let Some(arr) = obj.get("targets").and_then(Value::as_array) {
        for item in arr {
            if let Some(tid) = item.get("task_id").and_then(Value::as_str) {
                push_tid(tid);
            }
        }
    }
    if let Some(arr) = obj.get("task_ids").and_then(Value::as_array) {
        for item in arr {
            if let Some(tid) = item.as_str() {
                push_tid(tid);
            }
        }
    }
    if let Some(tid) = obj.get("task_id").and_then(Value::as_str) {
        push_tid(tid);
    }
    (!dl_ids.is_empty()).then(|| {
        dl_ids
            .into_iter()
            .map(PluginCommandTarget::Downloader)
            .collect()
    })
}

fn parse_revision_value(val: &Value) -> Option<i64> {
    val.as_i64()
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}
