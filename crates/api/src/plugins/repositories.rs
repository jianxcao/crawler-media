#[path = "repositories_catalog.rs"]
mod catalog;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use domain::UserId;
use serde::{Deserialize, Serialize};
use store::Store;
use store::plugins::{CanonicalPluginRequest, PluginLifecycle, PluginSubject};
use uuid::Uuid;

pub(crate) use self::catalog::build_repo_http_policy;
use self::catalog::{
    MAX_INDEX_BYTES, MAX_PACKAGE_BYTES, UrlErrMode, download_repo_artifacts_sync,
    fetch_url_bounded_sync, invalid_arg, merge_catalog_item, parse_and_validate_catalog,
    validate_remote_url,
};
use super::config_ops::run_app_write_tx;
use super::idempotency::{
    check_idempotent_replay, check_idempotent_replay_after_write, validate_idempotency_input,
};
use super::service::{PluginService, run_app_read, run_blocking};
use super::staging::{
    PackageTrustSource, build_package_policy_for_source, stage_upload_with_source_sync,
    uploads_root,
};
use super::types::PluginServiceError;
use crate::management::ApiState;

pub const OFFICIAL_REPO_ID: &str = "official";
pub const OFFICIAL_REPO_NAME: &str = "crawler-media Official Plugins";
pub const OFFICIAL_REPO_INDEX_URL: &str =
    "https://raw.githubusercontent.com/jianxcao/crawler-media-plugins/main/registry/index.json";

const CUSTOM_REPOS_KEY: &str = "plugin.repositories";
const OFFICIAL_ENABLED_KEY: &str = "plugin.official_repository_enabled";
const REPOS_SAVE_SCOPE: &str = "plugin-repositories-save";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginRepositoryView {
    pub id: String,
    pub name: String,
    pub index_url: String,
    pub enabled: bool,
    #[serde(default)]
    pub builtin: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginRepositoryListView {
    pub repositories: Vec<PluginRepositoryView>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginRepositoryInput {
    pub id: String,
    pub name: String,
    pub index_url: String,
    pub enabled: bool,
    pub builtin: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCatalogItemView {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub authors: Vec<String>,
    pub license: String,
    pub package_url: String,
    pub signature_url: Option<String>,
    pub sha256: String,
    pub capabilities: Vec<String>,
    pub homepage: Option<String>,
    pub installed_version: Option<String>,
    pub lifecycle: Option<PluginLifecycle>,
    pub update_available: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginRepositoryCatalogView {
    pub repo_id: String,
    pub repo_name: String,
    pub plugins: Vec<PluginCatalogItemView>,
}

#[derive(Clone, Debug)]
pub struct SavePluginRepositoriesInput {
    pub actor_user_id: UserId,
    pub repositories: Vec<PluginRepositoryInput>,
    pub idempotency_key: Option<String>,
    pub request: Option<CanonicalPluginRequest>,
}

pub(super) struct RepoStagedPackage {
    pub upload_id: Uuid,
    pub version: String,
}

impl PluginService {
    pub async fn list_repositories(
        &self,
        state: &ApiState,
    ) -> Result<PluginRepositoryListView, PluginServiceError> {
        run_app_read(state, |store| {
            let (official_enabled, custom) = load_repositories_from_store(store)?;
            Ok(PluginRepositoryListView {
                repositories: build_full_repo_list(official_enabled, custom),
            })
        })
        .await
    }

    pub async fn save_repositories(
        &self,
        state: &ApiState,
        input: SavePluginRepositoriesInput,
    ) -> Result<PluginRepositoryListView, PluginServiceError> {
        if let (Some(key), Some(req)) = (&input.idempotency_key, &input.request) {
            validate_idempotency_input(key, req)?;
            if let Some(replayed) = check_idempotent_replay::<PluginRepositoryListView>(
                state,
                input.actor_user_id,
                REPOS_SAVE_SCOPE,
                key,
                req,
            )
            .await?
            {
                return Ok(replayed);
            }
        }
        super::service::require_foreground_write_admitted(state)?;

        let allow_loopback = state.plugin_http_policy_override.is_some();
        let (official_override, custom) =
            validate_save_repositories_input(input.repositories, allow_loopback)?;
        persist_repositories_tx(
            state,
            input.actor_user_id,
            input.idempotency_key,
            input.request,
            official_override,
            custom,
        )
        .await
    }

    pub async fn get_repository_catalog(
        &self,
        state: &ApiState,
        repo_id: &str,
    ) -> Result<PluginRepositoryCatalogView, PluginServiceError> {
        let repo = load_enabled_repository(state, repo_id).await?;
        let policy = build_repo_http_policy(state, MAX_INDEX_BYTES);
        let allow_loopback = state.plugin_http_policy_override.is_some();
        let index_url = repo.index_url.clone();

        let entries = run_blocking(move || {
            let body = fetch_url_bounded_sync(
                &policy,
                &index_url,
                "application/json",
                MAX_INDEX_BYTES,
                "plugin.catalog_too_large",
            )?;
            parse_and_validate_catalog(&body, allow_loopback)
        })
        .await?;

        let installed = run_app_read(state, load_installed_plugin_versions).await?;
        let plugins = entries
            .into_iter()
            .map(|entry| {
                let inst = installed.get(&entry.item.id);
                merge_catalog_item(entry, inst)
            })
            .collect();

        Ok(PluginRepositoryCatalogView {
            repo_id: repo.id,
            repo_name: repo.name,
            plugins,
        })
    }
}

async fn persist_repositories_tx(
    state: &ApiState,
    actor: UserId,
    idempotency_key: Option<String>,
    request: Option<CanonicalPluginRequest>,
    official_override: Option<bool>,
    custom: Vec<PluginRepositoryView>,
) -> Result<PluginRepositoryListView, PluginServiceError> {
    let custom_json =
        serde_json::to_string(&custom).map_err(|e| PluginServiceError::Io(e.to_string()))?;
    let idem_tx = idempotency_key.clone();
    let req_tx = request.clone();
    let tx_res = run_app_write_tx(state, move |app| {
        if let (Some(key), Some(req)) = (&idem_tx, &req_tx)
            && let Some(existing) = app.get_plugin_idempotency_envelope(
                &PluginSubject::User(actor),
                REPOS_SAVE_SCOPE,
                key,
                req,
            )?
        {
            return serde_json::from_value(existing)
                .map_err(|e| PluginServiceError::Io(e.to_string()));
        }
        app.put_setting(CUSTOM_REPOS_KEY, &custom_json)?;
        let official_enabled = match official_override {
            Some(flag) => {
                app.put_setting(OFFICIAL_ENABLED_KEY, if flag { "true" } else { "false" })?;
                flag
            }
            None => parse_official_enabled(app.get_setting(OFFICIAL_ENABLED_KEY)?),
        };
        let view = PluginRepositoryListView {
            repositories: build_full_repo_list(official_enabled, custom),
        };
        if let (Some(key), Some(req)) = (&idem_tx, &req_tx) {
            let json =
                serde_json::to_value(&view).map_err(|e| PluginServiceError::Io(e.to_string()))?;
            app.put_plugin_idempotency_envelope(
                &PluginSubject::User(actor),
                REPOS_SAVE_SCOPE,
                key,
                req,
                &json,
            )?;
        }
        Ok(view)
    })
    .await;
    if let Err(err) = &tx_res
        && matches!(err, PluginServiceError::Conflict { .. })
        && let (Some(key), Some(req)) = (&idempotency_key, &request)
        && let Some(replayed) =
            check_idempotent_replay_after_write(state, actor, REPOS_SAVE_SCOPE, key, req).await?
    {
        return Ok(replayed);
    }
    tx_res
}

pub(super) async fn download_and_stage_from_repo(
    state: &ApiState,
    actor_user_id: UserId,
    repo_id: &str,
    plugin_id: &str,
    requested_version: Option<&str>,
) -> Result<RepoStagedPackage, PluginServiceError> {
    let pid = plugin_id.trim().to_string();
    if pid.is_empty() {
        return Err(invalid_arg(
            "plugin_id is required when installing from a repository",
        ));
    }
    let req_ver = requested_version
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let repo = load_enabled_repository(state, repo_id).await?;
    let allow_loopback = state.plugin_http_policy_override.is_some();
    let policy = build_repo_http_policy(state, MAX_PACKAGE_BYTES);
    let index_url = repo.index_url.clone();

    let downloaded = run_blocking(move || {
        download_repo_artifacts_sync(
            &policy,
            &index_url,
            &pid,
            req_ver.as_deref(),
            allow_loopback,
        )
    })
    .await?;

    let sig_for_policy = downloaded.signature_text.clone();
    let package_policy = run_app_read(state, move |store| {
        build_package_policy_for_source(store, sig_for_policy, PackageTrustSource::Repository)
    })
    .await?;

    let data_dir = state.store.data_dir().to_path_buf();
    let upload_id = Uuid::new_v4();
    let version = downloaded.version;
    let expected_sha256 = downloaded.sha256;
    run_blocking(move || {
        stage_upload_with_source_sync(
            &data_dir,
            actor_user_id,
            upload_id,
            &downloaded.package_bytes,
            downloaded.signature_text.as_deref(),
            Some(&expected_sha256),
            &package_policy,
            PackageTrustSource::Repository,
        )
    })
    .await?;

    Ok(RepoStagedPackage { upload_id, version })
}

pub(super) async fn cleanup_staged_upload(data_dir: PathBuf, upload_id: Option<Uuid>) {
    let Some(uid) = upload_id else {
        return;
    };
    let dir = uploads_root(&data_dir).join(uid.to_string());
    let _ = tokio::task::spawn_blocking(move || {
        let _ = std::fs::remove_dir_all(dir);
    })
    .await;
}

async fn load_enabled_repository(
    state: &ApiState,
    repo_id: &str,
) -> Result<PluginRepositoryView, PluginServiceError> {
    let needle = repo_id.to_string();
    let repo = run_app_read(state, move |store| {
        let (official_enabled, custom) = load_repositories_from_store(store)?;
        Ok(build_full_repo_list(official_enabled, custom)
            .into_iter()
            .find(|r| r.id == needle))
    })
    .await?
    .ok_or_else(|| {
        PluginServiceError::not_found(
            "plugin.repository_missing",
            format!("plugin repository `{repo_id}` not found"),
        )
    })?;
    if !repo.enabled {
        return Err(PluginServiceError::conflict(
            "plugin.repository_disabled",
            format!("plugin repository `{repo_id}` is disabled"),
        ));
    }
    Ok(repo)
}

fn parse_official_enabled(raw: Option<String>) -> bool {
    raw.as_deref().map(str::trim) != Some("false")
}

fn load_repositories_from_store(
    store: &Store,
) -> Result<(bool, Vec<PluginRepositoryView>), PluginServiceError> {
    let official_enabled = parse_official_enabled(store.get_setting(OFFICIAL_ENABLED_KEY)?);
    let custom = match store.get_setting(CUSTOM_REPOS_KEY)? {
        Some(raw) if !raw.trim().is_empty() => {
            let mut parsed: Vec<PluginRepositoryView> =
                serde_json::from_str(&raw).map_err(|e| PluginServiceError::Io(e.to_string()))?;
            parsed.retain(|r| r.id != OFFICIAL_REPO_ID);
            parsed.iter_mut().for_each(|r| r.builtin = false);
            parsed
        }
        _ => Vec::new(),
    };
    Ok((official_enabled, custom))
}

fn build_full_repo_list(
    official_enabled: bool,
    mut custom: Vec<PluginRepositoryView>,
) -> Vec<PluginRepositoryView> {
    let mut out = Vec::with_capacity(1 + custom.len());
    out.push(PluginRepositoryView {
        id: OFFICIAL_REPO_ID.to_string(),
        name: OFFICIAL_REPO_NAME.to_string(),
        index_url: OFFICIAL_REPO_INDEX_URL.to_string(),
        enabled: official_enabled,
        builtin: true,
    });
    out.append(&mut custom);
    out
}

fn validate_save_repositories_input(
    items: Vec<PluginRepositoryInput>,
    allow_loopback: bool,
) -> Result<(Option<bool>, Vec<PluginRepositoryView>), PluginServiceError> {
    let mut seen = HashSet::with_capacity(items.len());
    let mut official_enabled = None;
    let mut custom = Vec::new();
    for item in items {
        let id = validate_repo_id(&item.id)?;
        if !seen.insert(id.clone()) {
            return Err(invalid_arg(format!("duplicate repository id `{id}`")));
        }
        let name = item.name.trim();
        if name.is_empty() || name.len() > 128 {
            return Err(invalid_arg("repository name must be 1..=128 characters"));
        }
        if id == OFFICIAL_REPO_ID {
            if name != OFFICIAL_REPO_NAME
                || item.index_url.trim() != OFFICIAL_REPO_INDEX_URL
                || item.builtin == Some(false)
            {
                return Err(invalid_arg(
                    "built-in official repository metadata cannot be altered",
                ));
            }
            official_enabled = Some(item.enabled);
            continue;
        }
        if item.builtin == Some(true) {
            return Err(invalid_arg("custom repositories cannot set builtin=true"));
        }
        let index_url = validate_remote_url(&item.index_url, allow_loopback, UrlErrMode::Input)?;
        custom.push(PluginRepositoryView {
            id,
            name: name.to_string(),
            index_url,
            enabled: item.enabled,
            builtin: false,
        });
    }
    Ok((official_enabled, custom))
}

fn validate_repo_id(raw: &str) -> Result<String, PluginServiceError> {
    if raw.is_empty() || raw.len() > 64 || raw != raw.trim() {
        return Err(invalid_arg("repository id must be 1..=64 chars"));
    }
    let mut bytes = raw.bytes();
    let first_ok = bytes
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    let rest_ok =
        bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if !first_ok || !rest_ok {
        return Err(invalid_arg(
            "repository id must match ^[a-z0-9][a-z0-9_-]*$",
        ));
    }
    Ok(raw.to_string())
}

fn load_installed_plugin_versions(
    store: &Store,
) -> Result<HashMap<String, (Option<String>, PluginLifecycle)>, PluginServiceError> {
    let records = PluginService::list_all_plugins(store, None)?;
    let mut map = HashMap::with_capacity(records.len());
    for rec in records {
        let ver = store
            .get_plugin_version(&rec.plugin_id, &rec.package_hash)?
            .map(|m| m.version);
        map.insert(rec.plugin_id, (ver, rec.lifecycle));
    }
    Ok(map)
}

#[cfg(test)]
#[path = "repositories_tests.rs"]
mod tests;
