//! Lifecycle orchestration, trust checks, and spec construction for process plugins.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use domain::UserId;
use plugin_package::{PluginManifest, PluginRuntime};
use serde::Serialize;
use store::Store;
use store::plugins::{
    GrantPluginProcessTrust, PluginConfig, PluginLifecycle, PluginProcessTrustRecord, PluginRecord,
    PluginVersionMetadata,
};

use super::{
    ProcessError, ProcessPluginSpec, compute_socket_path, current_host_platform, plugin_data_dir,
    plugin_log_dir,
};
use crate::management::ApiState;
use crate::plugins::component_cache::resolve_artifact_path;
use crate::plugins::reauth::now_unix;
use crate::plugins::staging::safe_rel_path;
use crate::plugins::types::{PluginServiceError, format_rfc3339};

#[derive(Serialize)]
struct LibraryRootEntryDto {
    root_id: String,
    path: PathBuf,
}

#[derive(Serialize)]
struct LibraryRootsDto {
    library_id: String,
    name: String,
    roots: Vec<LibraryRootEntryDto>,
}

pub(crate) fn parse_manifest(version: &PluginVersionMetadata) -> Result<PluginManifest, String> {
    if version.manifest_json == "{}" {
        return Err("empty manifest_json".into());
    }
    serde_json::from_str::<PluginManifest>(&version.manifest_json)
        .map_err(|e| format!("corrupt manifest_json: {e}"))
}

pub(crate) fn is_process_manifest(version: &PluginVersionMetadata) -> bool {
    parse_manifest(version).is_ok_and(|m| m.runtime == PluginRuntime::Process)
}

pub(crate) fn host_binary_info(
    manifest: &PluginManifest,
) -> Result<(&'static str, &str, &str), PluginServiceError> {
    let platform = current_host_platform().ok_or_else(|| {
        PluginServiceError::conflict(
            "plugin.platform_unsupported",
            "host platform is not supported for process plugins",
        )
    })?;
    let proc_cfg = manifest.process.as_ref().ok_or_else(|| {
        PluginServiceError::invalid("plugin.invalid_package", "missing [process] section")
    })?;
    let bin = proc_cfg.binaries.get(platform).ok_or_else(|| {
        PluginServiceError::conflict(
            "plugin.platform_unsupported",
            format!("process plugin has no binary for platform `{platform}`"),
        )
    })?;
    Ok((platform, bin.path.as_str(), bin.sha256.as_str()))
}

pub(crate) fn verify_active_process_trust(
    store: &Store,
    plugin_id: &str,
    package_hash: &str,
    binary_sha256: &str,
    platform: &str,
) -> Result<bool, PluginServiceError> {
    let Some(trust) = store.get_active_process_trust(plugin_id, package_hash)? else {
        return Ok(false);
    };
    Ok(trust.binary_sha256 == binary_sha256 && trust.platform == platform)
}

pub(crate) fn build_libraries_json(store: &Store) -> Result<String, PluginServiceError> {
    let libs = store.list_libraries()?;
    let roots = store.list_library_roots()?;
    let mut by_lib: BTreeMap<String, Vec<LibraryRootEntryDto>> = BTreeMap::new();
    for root in roots {
        if !root.enabled {
            continue;
        }
        by_lib
            .entry(root.library_id)
            .or_default()
            .push(LibraryRootEntryDto {
                root_id: root.id,
                path: root.path,
            });
    }
    let dtos: Vec<LibraryRootsDto> = libs
        .into_iter()
        .map(|lib| LibraryRootsDto {
            roots: by_lib.remove(&lib.id).unwrap_or_default(),
            library_id: lib.id,
            name: lib.name,
        })
        .collect();
    serde_json::to_string(&dtos).map_err(|e| PluginServiceError::Io(e.to_string()))
}

pub(crate) fn build_writable_dirs_json(
    manifest: &PluginManifest,
    config: Option<&PluginConfig>,
) -> String {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let slots = manifest
        .process
        .as_ref()
        .map(|p| p.writable_dir_slots.as_slice())
        .unwrap_or(&[]);
    let values = config.map(|c| &c.values);
    for slot in slots {
        let dirs: Vec<String> = values
            .and_then(|v| v.get("writable_dir_slots").and_then(|m| m.get(slot)))
            .or_else(|| values.and_then(|v| v.get(slot)))
            .and_then(|entry| match entry {
                serde_json::Value::String(s) if !s.trim().is_empty() => Some(vec![s.clone()]),
                serde_json::Value::Array(arr) => Some(
                    arr.iter()
                        .filter_map(|x| x.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_string)
                        .collect(),
                ),
                _ => None,
            })
            .unwrap_or_default();
        if !dirs.is_empty() {
            map.insert(slot.clone(), dirs);
        }
    }
    serde_json::to_string(&map).unwrap_or_else(|_| "{}".into())
}

pub(crate) fn build_process_spec(
    state: &ApiState,
    plugin: &PluginRecord,
    version: &PluginVersionMetadata,
    manifest: &PluginManifest,
    config: Option<&PluginConfig>,
) -> Result<ProcessPluginSpec, PluginServiceError> {
    let (platform, rel_bin, bin_sha256) = host_binary_info(manifest)?;
    let proc_cfg = manifest.process.as_ref().ok_or_else(|| {
        PluginServiceError::invalid("plugin.invalid_package", "missing [process] section")
    })?;
    let data_dir = state.store.data_dir();
    let base = resolve_artifact_path(data_dir, &version.artifact_path);
    let binary_path = safe_rel_path(&base, rel_bin)?;
    let config_json = config
        .map(|c| serde_json::to_string(&c.values).unwrap_or_else(|_| "{}".into()))
        .unwrap_or_else(|| "{}".into());
    let libraries_json = build_libraries_json(&state.store)?;
    let writable_dirs_json = build_writable_dirs_json(manifest, config);
    Ok(ProcessPluginSpec {
        plugin_id: plugin.plugin_id.clone(),
        version: version.version.clone(),
        generation: plugin.generation,
        package_hash: version.package_hash.clone(),
        binary_path,
        binary_sha256: bin_sha256.to_string(),
        platform: platform.to_string(),
        plugin_data_dir: plugin_data_dir(data_dir, &plugin.plugin_id),
        socket_path: compute_socket_path(data_dir, &plugin.plugin_id),
        config_json,
        libraries_json,
        writable_dirs_json,
        startup_timeout: Duration::from_secs(proc_cfg.startup_timeout_secs.max(1)),
        graceful_shutdown_timeout: Duration::from_secs(proc_cfg.drain_timeout_secs.max(1)),
        health_path: proc_cfg.health_path.clone(),
        max_restart_attempts: proc_cfg.max_restart_attempts,
        log_dir: plugin_log_dir(data_dir),
        log_level: "info".to_string(),
    })
}

pub(crate) fn check_process_trust_for_enable(
    store: &Store,
    plugin_id: &str,
    version: &PluginVersionMetadata,
) -> Result<(), PluginServiceError> {
    let Ok(manifest) = parse_manifest(version) else {
        return Ok(());
    };
    if manifest.runtime != PluginRuntime::Process {
        return Ok(());
    }
    let (platform, _, bin_sha) = host_binary_info(&manifest)?;
    if !verify_active_process_trust(store, plugin_id, &version.package_hash, bin_sha, platform)? {
        return Err(PluginServiceError::conflict(
            "plugin.process_trust_required",
            "administrator must grant process execution trust for this package before enabling",
        ));
    }
    Ok(())
}

pub(crate) async fn ensure_process_plugin_started(
    state: &ApiState,
    plugin_id: &str,
) -> Result<(), ProcessError> {
    if !state.instance_writable() {
        return Err(ProcessError::ReadOnlyInstance);
    }
    let plugin = state
        .store
        .get_plugin(plugin_id)
        .map_err(|e| ProcessError::Io(e.to_string()))?
        .ok_or_else(|| ProcessError::NotRunning(plugin_id.to_string()))?;
    if plugin.lifecycle != PluginLifecycle::Enabled || !plugin.desired_enabled {
        return Ok(());
    }
    let version = state
        .store
        .get_plugin_version(&plugin.plugin_id, &plugin.package_hash)
        .map_err(|e| ProcessError::Io(e.to_string()))?
        .ok_or_else(|| ProcessError::Io("active plugin version missing".into()))?;
    let Ok(manifest) = parse_manifest(&version) else {
        return Ok(());
    };
    if manifest.runtime != PluginRuntime::Process {
        return Ok(());
    }
    let config = state
        .store
        .get_plugin_config(plugin_id)
        .map_err(|e| ProcessError::Io(e.to_string()))?;
    let spec = build_process_spec(state, &plugin, &version, &manifest, config.as_ref())
        .map_err(|e| ProcessError::Io(e.to_string()))?;
    let trusted = verify_active_process_trust(
        &state.store,
        plugin_id,
        &version.package_hash,
        &spec.binary_sha256,
        &spec.platform,
    )
    .map_err(|e| ProcessError::Io(e.to_string()))?;
    state
        .plugins
        .process_supervisor()
        .start_plugin(spec, state.instance_writable(), trusted)
        .await
}

pub async fn start_enabled_process_plugins_on_startup(state: &ApiState) {
    if !state.instance_writable() {
        tracing::info!("skipping process plugin startup on read-only instance");
        return;
    }
    let Ok(plugins) = crate::plugins::PluginService::list_all_plugins(
        &state.store,
        Some(PluginLifecycle::Enabled),
    ) else {
        return;
    };
    for plugin in plugins {
        if let Err(err) = ensure_process_plugin_started(state, &plugin.plugin_id).await {
            tracing::warn!(
                plugin_id = %plugin.plugin_id,
                error = %err,
                "failed to start enabled process plugin on startup"
            );
        }
    }
}

pub(crate) async fn purge_process_plugin_data_dir(
    state: &ApiState,
    plugin_id: &str,
) -> Result<(), ProcessError> {
    state
        .plugins
        .process_supervisor()
        .stop_plugin(plugin_id)
        .await?;
    let dir = plugin_data_dir(state.store.data_dir(), plugin_id);
    if dir.exists() {
        std::fs::remove_dir_all(&dir)
            .map_err(|e| ProcessError::Io(format!("purge {}: {e}", dir.display())))?;
    }
    Ok(())
}

pub async fn grant_process_trust(
    state: &ApiState,
    actor_user_id: UserId,
    plugin_id: &str,
    expected_revision: i64,
) -> Result<PluginProcessTrustRecord, PluginServiceError> {
    let plugin = state
        .store
        .get_plugin(plugin_id)?
        .ok_or_else(|| PluginServiceError::not_found("plugin.missing", "plugin not found"))?;
    let version = state
        .store
        .get_plugin_version(plugin_id, &plugin.package_hash)?
        .ok_or_else(|| PluginServiceError::not_found("plugin.missing", "plugin version missing"))?;
    let manifest = parse_manifest(&version)
        .map_err(|e| PluginServiceError::invalid("plugin.invalid_package", e))?;
    if manifest.runtime != PluginRuntime::Process {
        return Err(PluginServiceError::invalid(
            "plugin.invalid_input",
            "process trust only applies to runtime = \"process\" plugins",
        ));
    }
    let (platform, _, bin_sha) = host_binary_info(&manifest)?;
    let granted_at = format_rfc3339(now_unix());
    let input = GrantPluginProcessTrust {
        plugin_id: plugin_id.to_string(),
        package_sha256: version.package_hash.clone(),
        binary_sha256: bin_sha.to_string(),
        platform: platform.to_string(),
        granted_by_user_id: actor_user_id.to_string(),
        granted_at,
        expected_revision,
    };
    state.store.grant_process_trust(&input).map_err(Into::into)
}

pub async fn revoke_process_trust(
    state: &ApiState,
    plugin_id: &str,
    expected_revision: i64,
) -> Result<PluginProcessTrustRecord, PluginServiceError> {
    let plugin = state
        .store
        .get_plugin(plugin_id)?
        .ok_or_else(|| PluginServiceError::not_found("plugin.missing", "plugin not found"))?;
    let revoked_at = format_rfc3339(now_unix());
    let rec = state.store.revoke_process_trust(
        plugin_id,
        &plugin.package_hash,
        expected_revision,
        &revoked_at,
    )?;
    let _ = state
        .plugins
        .process_supervisor()
        .stop_plugin(plugin_id)
        .await;
    Ok(rec)
}
