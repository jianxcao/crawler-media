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

use super::directory_lease::{remove_dir_strict, try_claim_directory};
use super::{
    ProcessError, ProcessPluginSpec, ProcessPreflight, compute_socket_path, current_host_platform,
    plugin_data_dir, plugin_log_dir,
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

fn scoped_library_roots(
    store: &Store,
    plugin_id: &str,
) -> Result<Vec<LibraryRootsDto>, PluginServiceError> {
    let grants = store.get_plugin_grants(plugin_id)?;
    let lib_grants: Vec<_> = grants
        .into_iter()
        .filter(|g| g.capability == "library:read")
        .collect();
    if lib_grants.is_empty() {
        return Ok(Vec::new());
    }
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
        .filter(|lib| {
            store.library_accepts_work(&lib.id).unwrap_or(false)
                && lib_grants.iter().any(|g| {
                    crate::plugins::hooks_runtime::grant_covers_target_scope(
                        &g.scope,
                        None,
                        Some(&lib.id),
                        None,
                    )
                })
        })
        .map(|lib| LibraryRootsDto {
            roots: by_lib.remove(&lib.id).unwrap_or_default(),
            library_id: lib.id,
            name: lib.name,
        })
        .collect();
    Ok(dtos)
}

pub(crate) fn build_libraries_json(
    store: &Store,
    plugin_id: &str,
) -> Result<String, PluginServiceError> {
    let dtos = scoped_library_roots(store, plugin_id)?;
    serde_json::to_string(&dtos).map_err(|e| PluginServiceError::Io(e.to_string()))
}

/// Push `host.libraries.updated` to all running process plugins authorized for it.
pub(crate) async fn notify_process_plugins_libraries_updated(state: &ApiState) {
    if !state.instance_writable() {
        return;
    }
    let supervisor = state.plugins().process_supervisor();
    let ids = supervisor.running_plugin_ids();
    for pid in ids {
        if supervisor.is_starting_or_backoff(&pid) {
            // Defer push until the newly starting/restarting child reaches Ready.
            supervisor.mark_roots_dirty(&pid);
            continue;
        }
        let pid_read = pid.clone();
        let payload = crate::http::store_wait::store_read(
            state,
            &[store::Db::Library, store::Db::App],
            move |store| {
                let grants = store.get_plugin_grants(&pid_read)?;
                let wants_update = grants.iter().any(|g| {
                    g.capability == "events:host.libraries.updated"
                        || g.capability == "library:read"
                });
                if !wants_update {
                    return Ok(None);
                }
                let roots = scoped_library_roots(store, &pid_read)
                    .map_err(|e| store::StoreError::Invalid(e.to_string()))?;
                let body = serde_json::json!({
                    "event_kind": "host.libraries.updated",
                    "event_id": format!("evt-libs-{}", uuid::Uuid::new_v4().simple()),
                    "schema_version": 1,
                    "occurred_at": crate::plugins::events::unix_now_ms_fallback(),
                    "library_roots": roots,
                });
                Ok::<_, store::StoreError>(serde_json::to_vec(&body).ok())
            },
        )
        .await;
        match payload {
            Ok(Ok(Some(bytes))) => {
                if let Err(err) = supervisor.push_event(&pid, &bytes).await {
                    supervisor.mark_roots_dirty(&pid);
                    tracing::debug!(plugin_id = %pid, error = %err, "host.libraries.updated push skipped; marked dirty");
                }
            }
            Ok(Ok(None)) => {}
            Ok(Err(err)) => {
                supervisor.mark_roots_dirty(&pid);
                tracing::debug!(plugin_id = %pid, error = %err, "host.libraries.updated read failed; marked dirty");
            }
            Err(err) => {
                supervisor.mark_roots_dirty(&pid);
                tracing::debug!(plugin_id = %pid, error = %err, "host.libraries.updated snapshot busy; marked dirty");
            }
        }
    }
}

fn is_valid_writable_dir(raw: &str, data_dir: &std::path::Path) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return false;
    }
    let path = std::path::Path::new(trimmed);
    if !path.is_absolute() || path.parent().is_none() {
        return false;
    }
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }
    let canon_data = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let canon_target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    !canon_target.starts_with(&canon_data)
}

pub(crate) fn build_writable_dirs_json(
    manifest: &PluginManifest,
    config: Option<&PluginConfig>,
    data_dir: &std::path::Path,
) -> String {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let slots = manifest
        .process
        .as_ref()
        .map(|p| p.writable_dir_slots.as_slice())
        .unwrap_or(&[]);
    let values = config.map(|c| &c.values);
    for slot in slots {
        let raw_dirs: Vec<String> = values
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
        let dirs: Vec<String> = raw_dirs
            .into_iter()
            .filter(|dir| {
                let ok = is_valid_writable_dir(dir, data_dir);
                if !ok {
                    tracing::warn!(slot = %slot, dir = %dir, "忽略非法的进程插件可写目录配置");
                }
                ok
            })
            .collect();
        if !dirs.is_empty() {
            map.insert(slot.clone(), dirs);
        }
    }
    serde_json::to_string(&map).unwrap_or_else(|_| "{}".into())
}

pub(crate) fn build_process_spec_from_parts(
    data_dir: &std::path::Path,
    plugin: &PluginRecord,
    version: &PluginVersionMetadata,
    manifest: &PluginManifest,
    config: Option<&PluginConfig>,
    libraries_json: String,
) -> Result<ProcessPluginSpec, PluginServiceError> {
    let (platform, rel_bin, bin_sha256) = host_binary_info(manifest)?;
    let proc_cfg = manifest.process.as_ref().ok_or_else(|| {
        PluginServiceError::invalid("plugin.invalid_package", "missing [process] section")
    })?;
    let base = resolve_artifact_path(data_dir, &version.artifact_path);
    let binary_path = safe_rel_path(&base, rel_bin)?;
    let config_json = config
        .map(|c| serde_json::to_string(&c.values).unwrap_or_else(|_| "{}".into()))
        .unwrap_or_else(|| "{}".into());
    let writable_dirs_json = build_writable_dirs_json(manifest, config, data_dir);
    Ok(ProcessPluginSpec {
        plugin_id: plugin.plugin_id.clone(),
        version: version.version.clone(),
        generation: plugin.generation,
        package_hash: version.package_hash.clone(),
        binary_path,
        binary_sha256: bin_sha256.to_string(),
        platform: platform.to_string(),
        host_data_dir: data_dir.to_path_buf(),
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

fn build_process_preflight(
    store: std::sync::Arc<Store>,
    spec: &ProcessPluginSpec,
) -> ProcessPreflight {
    let pid = spec.plugin_id.clone();
    let expected_generation = spec.generation;
    let expected_package_hash = spec.package_hash.clone();
    let expected_binary_sha256 = spec.binary_sha256.clone();
    let expected_platform = spec.platform.clone();
    std::sync::Arc::new(move || {
        store
            .with_read_snapshot(
                &[store::Db::Library, store::Db::App],
                Duration::from_secs(1),
                || {
                    let Some(plugin) = store
                        .get_plugin(&pid)
                        .map_err(|e| ProcessError::Io(e.to_string()))?
                    else {
                        return Err(ProcessError::NotRunning(pid.clone()));
                    };
                    if plugin.lifecycle != PluginLifecycle::Enabled || !plugin.desired_enabled {
                        return Err(ProcessError::NotRunning(format!("{pid} disabled")));
                    }
                    if plugin.generation != expected_generation
                        || plugin.package_hash != expected_package_hash
                    {
                        return Err(ProcessError::TrustRequired(format!(
                            "{pid} generation or package changed"
                        )));
                    }
                    let trusted = verify_active_process_trust(
                        &store,
                        &pid,
                        &expected_package_hash,
                        &expected_binary_sha256,
                        &expected_platform,
                    )
                    .map_err(|e| ProcessError::Io(e.to_string()))?;
                    if !trusted {
                        return Err(ProcessError::TrustRequired(pid.clone()));
                    }
                    build_libraries_json(&store, &pid).map_err(|e| ProcessError::Io(e.to_string()))
                },
            )
            .map_err(|e| ProcessError::Io(format!("preflight read failed: {e}")))?
    })
}

pub(crate) async fn ensure_process_plugin_started(
    state: &ApiState,
    plugin_id: &str,
) -> Result<(), ProcessError> {
    if !state.instance_writable() {
        return Err(ProcessError::ReadOnlyInstance);
    }
    let pid = plugin_id.to_string();
    // Keep only DB reads inside the read snapshot; run all filesystem canonicalization
    // and binary preparation after releasing Library/App read leases.
    let loaded = crate::http::store_wait::store_read(
        state,
        &[store::Db::Library, store::Db::App],
        move |store| {
            let Some(plugin) = store.get_plugin(&pid)? else {
                return Ok(None);
            };
            if plugin.lifecycle != PluginLifecycle::Enabled || !plugin.desired_enabled {
                return Ok(Some(Err("disabled")));
            }
            let Some(version) =
                store.get_plugin_version(&plugin.plugin_id, &plugin.package_hash)?
            else {
                return Ok(Some(Err("version_missing")));
            };
            let Ok(manifest) = parse_manifest(&version) else {
                return Ok(Some(Err("disabled")));
            };
            if manifest.runtime != PluginRuntime::Process {
                return Ok(Some(Err("disabled")));
            }
            let (platform, _, bin_sha) = host_binary_info(&manifest)
                .map_err(|e| store::StoreError::Invalid(e.to_string()))?;
            let config = store.get_plugin_config(&pid)?;
            let libraries_json = build_libraries_json(store, &plugin.plugin_id)
                .map_err(|e| store::StoreError::Invalid(e.to_string()))?;
            let trusted =
                verify_active_process_trust(store, &pid, &version.package_hash, bin_sha, platform)
                    .map_err(|e| store::StoreError::Invalid(e.to_string()))?;
            Ok::<_, store::StoreError>(Some(Ok((
                plugin,
                version,
                manifest,
                config,
                libraries_json,
                trusted,
            ))))
        },
    )
    .await
    .map_err(|e| ProcessError::Io(format!("store read busy: {e}")))?
    .map_err(|e| ProcessError::Io(e.to_string()))?;

    match loaded {
        None => Err(ProcessError::NotRunning(plugin_id.to_string())),
        Some(Err("disabled")) => Ok(()),
        Some(Err(msg)) => Err(ProcessError::Io(msg.into())),
        Some(Ok((plugin, version, manifest, config, libraries_json, trusted))) => {
            let data_dir = state.store.data_dir().to_path_buf();
            let spec = tokio::task::spawn_blocking(move || {
                build_process_spec_from_parts(
                    &data_dir,
                    &plugin,
                    &version,
                    &manifest,
                    config.as_ref(),
                    libraries_json,
                )
            })
            .await
            .map_err(|e| ProcessError::Io(format!("spec build join failed: {e}")))?
            .map_err(|e| ProcessError::Io(e.to_string()))?;
            let preflight = build_process_preflight(state.store.clone(), &spec);
            state
                .plugins
                .process_supervisor()
                .start_plugin(spec, state.instance_writable(), trusted, preflight)
                .await
        }
    }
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
        if state
            .plugins()
            .process_supervisor()
            .is_current_owner_ready_or_starting(&plugin.plugin_id)
        {
            continue;
        }
        if let Err(err) = ensure_process_plugin_started(state, &plugin.plugin_id).await {
            tracing::warn!(
                plugin_id = %plugin.plugin_id,
                error = %err,
                "failed to start enabled process plugin on startup"
            );
        }
    }
}

pub(crate) async fn stop_process_plugin_strict(
    service: &crate::plugins::PluginService,
    plugin_id: &str,
) -> Result<(), PluginServiceError> {
    service
        .process_supervisor()
        .stop_plugin(plugin_id)
        .await
        .map_err(|err| {
            tracing::error!(plugin_id, error = %err, "停止进程插件失败，拒绝推进排空状态");
            PluginServiceError::conflict(
                "plugin.process_stop_failed",
                format!("failed to stop process plugin `{plugin_id}`: {err}"),
            )
        })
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
    let host_data_dir = state.store.data_dir().to_path_buf();
    let pid = plugin_id.to_string();
    let dir = plugin_data_dir(&host_data_dir, plugin_id);
    tokio::task::spawn_blocking(move || {
        let _lease = try_claim_directory(&host_data_dir, &pid)?
            .ok_or_else(|| ProcessError::Io("plugin data dir locked by another instance".into()))?;
        remove_dir_strict(&dir)
    })
    .await
    .map_err(|e| ProcessError::Io(e.to_string()))??;
    Ok(())
}

pub async fn grant_process_trust(
    state: &ApiState,
    actor_user_id: UserId,
    plugin_id: &str,
    expected_revision: i64,
    reauth_token: &str,
    requested_package_sha256: Option<&str>,
    requested_binary_sha256: Option<&str>,
) -> Result<PluginProcessTrustRecord, PluginServiceError> {
    crate::plugins::service::require_foreground_write_admitted(state)?;
    let pid = plugin_id.to_string();
    let (version, platform, bin_sha, current_rev) =
        crate::http::store_wait::store_read(state, &[store::Db::App], move |store| {
            let plugin = store
                .get_plugin(&pid)?
                .ok_or_else(|| store::StoreError::Missing("plugin not found".into()))?;
            let version = store
                .get_plugin_version(&pid, &plugin.package_hash)?
                .ok_or_else(|| store::StoreError::Missing("plugin version missing".into()))?;
            let trust_rev = store
                .get_process_trust(&pid, &plugin.package_hash)?
                .map_or(0, |t| t.revision);
            Ok((version, trust_rev))
        })
        .await
        .map_err(|e| PluginServiceError::Busy {
            code: "runtime.busy",
            message: e.to_string(),
        })?
        .map_err(|e| match e {
            store::StoreError::Missing(msg) => PluginServiceError::not_found("plugin.missing", msg),
            other => PluginServiceError::Store(other),
        })
        .and_then(|(version, trust_rev)| {
            let manifest = parse_manifest(&version)
                .map_err(|e| PluginServiceError::invalid("plugin.invalid_package", e))?;
            if manifest.runtime != PluginRuntime::Process {
                return Err(PluginServiceError::invalid(
                    "plugin.invalid_input",
                    "process trust only applies to runtime = \"process\" plugins",
                ));
            }
            let (platform, _, bin_sha) = host_binary_info(&manifest)?;
            Ok((version, platform, bin_sha.to_string(), trust_rev))
        })?;
    if requested_package_sha256.is_some_and(|h| h != version.package_hash)
        || requested_binary_sha256.is_some_and(|h| h != bin_sha)
    {
        return Err(PluginServiceError::conflict(
            "plugin.package_conflict",
            "package_sha256 or binary_sha256 does not match active plugin package",
        ));
    }
    if current_rev != expected_revision {
        return Err(PluginServiceError::conflict(
            "plugin.revision_conflict",
            "process trust revision mismatch",
        ));
    }
    state
        .plugins()
        .reauth()
        .verify_and_consume(
            state,
            actor_user_id,
            crate::plugins::ReauthPurpose::PluginProcessTrust,
            reauth_token,
        )
        .await?;
    let granted_at = format_rfc3339(now_unix());
    let input = GrantPluginProcessTrust {
        plugin_id: plugin_id.to_string(),
        package_sha256: version.package_hash,
        binary_sha256: bin_sha,
        platform: platform.to_string(),
        granted_by_user_id: actor_user_id.to_string(),
        granted_at,
        expected_revision,
    };
    crate::http::store_wait::store_write(state, move |store| store.grant_process_trust(&input))
        .await
        .map_err(|resp| PluginServiceError::Busy {
            code: "runtime.busy",
            message: format!("store write unavailable ({})", resp.status()),
        })?
        .map_err(Into::into)
}

pub async fn revoke_process_trust(
    state: &ApiState,
    actor_user_id: UserId,
    plugin_id: &str,
    expected_revision: i64,
) -> Result<PluginProcessTrustRecord, PluginServiceError> {
    crate::plugins::service::require_foreground_write_admitted(state)?;
    let pid = plugin_id.to_string();
    let plugin = crate::http::store_wait::store_read(state, &[store::Db::App], move |store| {
        store.get_plugin(&pid)
    })
    .await
    .map_err(|e| PluginServiceError::Busy {
        code: "runtime.busy",
        message: e.to_string(),
    })??
    .ok_or_else(|| PluginServiceError::not_found("plugin.missing", "plugin not found"))?;
    let revoked_at = format_rfc3339(now_unix());
    let pid_w = plugin_id.to_string();
    let pkg_hash = plugin.package_hash.clone();
    let rec = crate::http::store_wait::store_write(state, move |store| {
        store.revoke_process_trust(&pid_w, &pkg_hash, expected_revision, &revoked_at)
    })
    .await
    .map_err(|resp| PluginServiceError::Busy {
        code: "runtime.busy",
        message: format!("store write unavailable ({})", resp.status()),
    })??;
    stop_process_plugin_strict(state.plugins(), plugin_id).await?;
    if plugin.lifecycle == PluginLifecycle::Enabled {
        let disable_res = state
            .plugins()
            .disable_plugin(
                state,
                plugin_id,
                crate::plugins::DisablePluginInput {
                    actor_user_id,
                    reason: Some("process-trust-revoked".into()),
                    expected_revision: plugin.revision,
                    idempotency_key: format!(
                        "revoke-proc-trust:{plugin_id}:{}:{}",
                        plugin.revision,
                        uuid::Uuid::new_v4()
                    ),
                    request: store::plugins::CanonicalPluginRequest {
                        method: "POST".into(),
                        path: format!("/plugins/{plugin_id}/process-trust/revoke"),
                        body_digest: [0; 32],
                    },
                },
            )
            .await;
        if let Err(err) = disable_res {
            tracing::warn!(plugin_id, error = %err, "撤销进程信任后停用插件失败");
        }
    }
    Ok(rec)
}
