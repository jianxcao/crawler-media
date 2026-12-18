use plugin_package::{ValidatedConfigSchema, validate_config_schema};
use store::plugins::{PluginError, PluginLifecycle, PluginPage, PluginSubject, PluginTaskBinding};
use store::{App, StoreError};

use super::idempotency::{check_idempotent_replay, validate_idempotency_input};
use super::lifecycle_ops::matches_task_snapshot;
use super::service::{PluginService, run_app_read, run_app_write};
use super::task_ops::{PLUGIN_TASK_MAX_INTERVAL_SECS, PLUGIN_TASK_MIN_INTERVAL_SECS};
use super::types::{
    ConfigValidationView, PluginConfigSchemaView, PluginConfigTaskChange, PluginConfigView,
    PluginServiceError, PluginTaskRevision, UpdateConfigInput, ValidateConfigInput,
    map_package_err,
};
use crate::management::ApiState;

pub(super) trait ConfigObjectLookup {
    fn site_exists(&self, site_id: domain::SiteId) -> Result<bool, StoreError>;
    fn downloader_exists(&self, dl_id: domain::DownloaderId) -> Result<bool, StoreError>;
}

pub(super) trait PluginConfigLookup: ConfigObjectLookup {
    fn get_plugin_config(
        &self,
        id: &str,
    ) -> Result<Option<store::plugins::PluginConfig>, StoreError>;
}

impl ConfigObjectLookup for App<'_> {
    fn site_exists(&self, site_id: domain::SiteId) -> Result<bool, StoreError> {
        Ok(App::observe_site(self, site_id)?.is_some())
    }
    fn downloader_exists(&self, dl_id: domain::DownloaderId) -> Result<bool, StoreError> {
        Ok(self.get_downloader(dl_id)?.is_some()
            || (dl_id == domain::DownloaderId::from_uuid(uuid::Uuid::nil())
                && self.default_downloader()?.is_none()))
    }
}

impl PluginConfigLookup for App<'_> {
    fn get_plugin_config(
        &self,
        id: &str,
    ) -> Result<Option<store::plugins::PluginConfig>, StoreError> {
        App::get_plugin_config(self, id)
    }
}

impl ConfigObjectLookup for store::Store {
    fn site_exists(&self, site_id: domain::SiteId) -> Result<bool, StoreError> {
        Ok(store::Store::observe_site(self, site_id)?.is_some())
    }
    fn downloader_exists(&self, dl_id: domain::DownloaderId) -> Result<bool, StoreError> {
        Ok(self.get_downloader(dl_id)?.is_some()
            || (dl_id == domain::DownloaderId::from_uuid(uuid::Uuid::nil())
                && self.default_downloader()?.is_none()))
    }
}

impl PluginConfigLookup for store::Store {
    fn get_plugin_config(
        &self,
        id: &str,
    ) -> Result<Option<store::plugins::PluginConfig>, StoreError> {
        store::Store::get_plugin_config(self, id)
    }
}

pub(super) fn validate_config_object_grants<L: ConfigObjectLookup>(
    lookup: &L,
    values: &serde_json::Value,
) -> Result<(), PluginServiceError> {
    if let Some(site_str) = values
        .get("site_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(super::ports::strip_site_prefix)
    {
        let site_id = site_str.parse::<domain::SiteId>().map_err(|_| {
            PluginServiceError::invalid("plugin.scope_invalid", "invalid site_id UUID")
        })?;
        if !lookup.site_exists(site_id)? {
            return Err(PluginServiceError::invalid(
                "plugin.scope_invalid",
                "referenced site_id does not exist",
            ));
        }
    }
    if let Some(sites) = values.get("sites").and_then(|v| v.as_array()) {
        for item in sites {
            let Some(site_str) = item
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(super::ports::strip_site_prefix)
            else {
                continue;
            };
            let site_id = site_str.parse::<domain::SiteId>().map_err(|_| {
                PluginServiceError::invalid("plugin.scope_invalid", "invalid sites[] UUID")
            })?;
            if !lookup.site_exists(site_id)? {
                return Err(PluginServiceError::invalid(
                    "plugin.scope_invalid",
                    "referenced site in sites[] does not exist",
                ));
            }
        }
    }
    for dl_key in ["downloader", "downloader_id"] {
        if let Some(dl_str) = values
            .get(dl_key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let dl_id = dl_str.parse::<domain::DownloaderId>().map_err(|_| {
                PluginServiceError::invalid("plugin.scope_invalid", "invalid downloader UUID")
            })?;
            if !lookup.downloader_exists(dl_id)? {
                return Err(PluginServiceError::invalid(
                    "plugin.scope_invalid",
                    "referenced downloader does not exist",
                ));
            }
        }
    }
    Ok(())
}

fn sync_interval_secs_task_binding_in_app(
    app: &App<'_>,
    plugin: &store::plugins::PluginRecord,
    public_values: &serde_json::Value,
) -> Result<Option<(store::plugins::PluginTaskBinding, PluginConfigTaskChange)>, PluginServiceError>
{
    let Some(secs) = public_values
        .get("interval_secs")
        .and_then(|v| {
            v.as_i64().or_else(|| {
                v.as_f64()
                    .filter(|f| f.is_finite() && f.fract() == 0.0)
                    .map(|f| f as i64)
            })
        })
        .filter(|s| (PLUGIN_TASK_MIN_INTERVAL_SECS..=PLUGIN_TASK_MAX_INTERVAL_SECS).contains(s))
    else {
        return Ok(None);
    };
    let target = match app.get_plugin_task_binding(&plugin.plugin_id, "check-in")? {
        Some(binding) if binding.definition.interval_secs.is_none() => return Ok(None),
        Some(binding) => Some(binding),
        None => {
            let mut cursor = None;
            let mut periodic = None;
            loop {
                let page =
                    app.list_plugin_task_bindings(&plugin.plugin_id, cursor.as_deref(), Some(200))?;
                for binding in page.items {
                    if binding.definition.interval_secs.is_some()
                        && periodic.replace(binding).is_some()
                    {
                        return Ok(None);
                    }
                }
                let Some(next_cursor) = page.next_cursor else {
                    break;
                };
                cursor = Some(next_cursor);
            }
            periodic
        }
    };
    let Some(binding) = target else {
        return Ok(None);
    };
    if binding.definition.interval_secs == Some(secs) {
        return Ok(None);
    }
    let mut next_def = binding.definition.clone();
    next_def.interval_secs = Some(secs);
    let saved = app.save_plugin_task_binding(
        plugin,
        &binding.task_id,
        binding.definition_revision,
        &next_def,
    )?;
    let change = PluginConfigTaskChange {
        task_id: saved.task_id.clone(),
        binding_id: saved.binding_id,
        previous_definition_revision: binding.definition_revision,
        definition_revision: saved.definition_revision,
    };
    Ok(Some((saved, change)))
}

fn task_revisions(
    mut read: impl FnMut(Option<&str>) -> Result<PluginPage<PluginTaskBinding>, StoreError>,
) -> Result<Vec<PluginTaskRevision>, StoreError> {
    let mut cursor = None;
    let mut tasks = Vec::new();
    loop {
        let page = read(cursor.as_deref())?;
        tasks.extend(page.items.into_iter().map(|task| PluginTaskRevision {
            task_id: task.task_id,
            binding_id: task.binding_id,
            definition_revision: task.definition_revision,
        }));
        let Some(next) = page.next_cursor else {
            return Ok(tasks);
        };
        cursor = Some(next);
    }
}

fn apply_config_update_tx(
    app: &App<'_>,
    pid: &str,
    input: &UpdateConfigInput,
) -> Result<(PluginConfigView, Option<store::plugins::PluginTaskBinding>), PluginServiceError> {
    let p = app
        .get_plugin(pid)?
        .ok_or_else(|| PluginServiceError::not_found("plugin.missing", "plugin not found"))?;
    if !matches!(
        p.lifecycle,
        PluginLifecycle::InstalledDisabled | PluginLifecycle::Disabled
    ) || p.desired_enabled
        || p.active_operation_id.is_some()
    {
        return Err(PluginServiceError::Store(PluginError::NotDrained.into()));
    }
    if p.revision != input.expected_revision {
        return Err(PluginServiceError::conflict(
            "plugin.revision_conflict",
            "plugin revision mismatch",
        ));
    }
    let ver = app
        .get_plugin_version(pid, &p.package_hash)?
        .ok_or_else(|| PluginServiceError::not_found("plugin.missing", "plugin version missing"))?;
    let raw_schema: serde_json::Value = serde_json::from_str(&ver.config_schema_json)
        .map_err(|e| PluginServiceError::Io(e.to_string()))?;
    let schema = validate_config_schema(&raw_schema).map_err(map_package_err)?;
    if input.schema_revision != schema.schema_revision() {
        return Err(PluginServiceError::config_invalid(
            "schema_revision mismatch",
            Vec::new(),
        ));
    }
    let public_values = checked_values(app, &schema, &input.values)?;
    if !matches_task_snapshot(app, pid, &input.expected_tasks)? {
        return Err(PluginServiceError::conflict(
            "plugin.revision_conflict",
            "plugin task definitions changed before config save",
        ));
    }
    let updated = app.save_plugin_config(
        pid,
        input.expected_revision,
        schema.schema_revision(),
        &public_values,
    )?;
    let (updated_binding, task_revision_change) =
        match sync_interval_secs_task_binding_in_app(app, &updated, &public_values)? {
            Some((binding, change)) => (Some(binding), Some(change)),
            None => (None, None),
        };
    Ok((
        PluginConfigView {
            tasks: task_revisions(|cursor| app.list_plugin_task_bindings(pid, cursor, Some(200)))?,
            plugin_id: pid.to_string(),
            revision: updated.revision,
            config_revision: updated.config_revision,
            schema_revision: schema.schema_revision().to_string(),
            values: public_values,
            task_revision_change,
        },
        updated_binding,
    ))
}

pub(crate) fn app_write_service<T, F>(
    store: &store::Store,
    work: F,
) -> Result<T, PluginServiceError>
where
    F: FnOnce(&App<'_>) -> Result<T, PluginServiceError>,
{
    let mut service_err: Option<PluginServiceError> = None;
    let out = store.app_write(|app| match work(app) {
        Ok(val) => Ok(val),
        Err(err) => {
            service_err = Some(err);
            Err(StoreError::Plugin(PluginError::Conflict))
        }
    });
    match (out, service_err) {
        (Ok(val), _) => Ok(val),
        (Err(_), Some(err)) => Err(err),
        (Err(e), None) => Err(PluginServiceError::Store(e)),
    }
}

pub(crate) async fn run_app_write_tx<T, F>(
    state: &ApiState,
    work: F,
) -> Result<T, PluginServiceError>
where
    F: FnOnce(&App<'_>) -> Result<T, PluginServiceError> + Send + 'static,
    T: Send + 'static,
{
    run_app_write(state, move |store| app_write_service(store, work)).await
}

impl PluginService {
    pub async fn get_config_schema(
        &self,
        state: &ApiState,
        plugin_id: &str,
    ) -> Result<PluginConfigSchemaView, PluginServiceError> {
        let pid = plugin_id.to_string();
        run_app_read(state, move |store| {
            let p = store.get_plugin(&pid)?.ok_or_else(|| {
                PluginServiceError::not_found("plugin.missing", "plugin not found")
            })?;
            let ver = store
                .get_plugin_version(&pid, &p.package_hash)?
                .ok_or_else(|| {
                    PluginServiceError::not_found("plugin.missing", "plugin version missing")
                })?;
            let raw: serde_json::Value = serde_json::from_str(&ver.config_schema_json)
                .map_err(|e| PluginServiceError::Io(e.to_string()))?;
            let validated = validate_config_schema(&raw).map_err(map_package_err)?;
            Ok(PluginConfigSchemaView {
                plugin_id: pid,
                schema_revision: validated.schema_revision().to_string(),
                schema: raw,
            })
        })
        .await
    }

    pub async fn get_config(
        &self,
        state: &ApiState,
        plugin_id: &str,
    ) -> Result<PluginConfigView, PluginServiceError> {
        let pid = plugin_id.to_string();
        run_app_read(state, move |store| {
            let p = store.get_plugin(&pid)?.ok_or_else(|| {
                PluginServiceError::not_found("plugin.missing", "plugin not found")
            })?;
            let ver = store
                .get_plugin_version(&pid, &p.package_hash)?
                .ok_or_else(|| {
                    PluginServiceError::not_found("plugin.missing", "plugin version missing")
                })?;
            let raw_schema: serde_json::Value = serde_json::from_str(&ver.config_schema_json)
                .map_err(|e| PluginServiceError::Io(e.to_string()))?;
            let schema = validate_config_schema(&raw_schema).map_err(map_package_err)?;
            let summary = store.get_plugin_config_summary(&pid)?;
            let values = summary
                .config
                .as_ref()
                .map(|c| c.values.clone())
                .unwrap_or_else(|| serde_json::json!({}));
            Ok(PluginConfigView {
                tasks: task_revisions(|cursor| {
                    store.list_plugin_task_bindings(&pid, cursor, Some(200))
                })?,
                plugin_id: pid,
                revision: summary.revision,
                config_revision: summary.config_revision,
                schema_revision: schema.schema_revision().to_string(),
                values,
                task_revision_change: None,
            })
        })
        .await
    }

    pub async fn validate_config(
        &self,
        state: &ApiState,
        plugin_id: &str,
        input: ValidateConfigInput,
    ) -> Result<ConfigValidationView, PluginServiceError> {
        let pid = plugin_id.to_string();
        run_app_read(state, move |store| {
            let p = store.get_plugin(&pid)?.ok_or_else(|| {
                PluginServiceError::not_found("plugin.missing", "plugin not found")
            })?;
            let ver = store
                .get_plugin_version(&pid, &p.package_hash)?
                .ok_or_else(|| {
                    PluginServiceError::not_found("plugin.missing", "plugin version missing")
                })?;
            let raw_schema: serde_json::Value = serde_json::from_str(&ver.config_schema_json)
                .map_err(|e| PluginServiceError::Io(e.to_string()))?;
            let schema = validate_config_schema(&raw_schema).map_err(map_package_err)?;
            if input.schema_revision != schema.schema_revision() {
                return Err(PluginServiceError::config_invalid(
                    "schema_revision mismatch",
                    Vec::new(),
                ));
            }
            let public_values = checked_values(store, &schema, &input.values)?;
            Ok(ConfigValidationView {
                valid: true,
                schema_revision: schema.schema_revision().to_string(),
                values: public_values,
            })
        })
        .await
    }

    pub async fn update_config(
        &self,
        state: &ApiState,
        plugin_id: &str,
        input: UpdateConfigInput,
    ) -> Result<PluginConfigView, PluginServiceError> {
        validate_idempotency_input(&input.idempotency_key, &input.request)?;
        if let Some(replayed) = check_idempotent_replay::<PluginConfigView>(
            state,
            input.actor_user_id,
            "config-update",
            &input.idempotency_key,
            &input.request,
        )
        .await?
        {
            return Ok(replayed);
        }

        let pid = plugin_id.to_string();
        let (view, updated_binding) = run_app_write_tx(state, move |app| {
            let subject = PluginSubject::User(input.actor_user_id);
            if let Some(val) = app.get_plugin_idempotency_envelope(
                &subject,
                "config-update",
                &input.idempotency_key,
                &input.request,
            )? {
                let replayed = serde_json::from_value(val)
                    .map_err(|e| PluginServiceError::Io(e.to_string()))?;
                return Ok((replayed, None));
            }
            let (view, updated_binding) = apply_config_update_tx(app, &pid, &input)?;
            let json =
                serde_json::to_value(&view).map_err(|e| PluginServiceError::Io(e.to_string()))?;
            app.put_plugin_idempotency_envelope(
                &subject,
                "config-update",
                &input.idempotency_key,
                &input.request,
                &json,
            )?;
            Ok((view, updated_binding))
        })
        .await?;
        if let Some(binding) = updated_binding {
            let s = state.clone();
            let _ =
                super::service::run_blocking(move || super::tasks::sync_task_binding(&s, &binding))
                    .await;
        }
        Ok(view)
    }
}

pub(super) fn checked_values<L: ConfigObjectLookup>(
    lookup: &L,
    schema: &ValidatedConfigSchema,
    values: &serde_json::Value,
) -> Result<serde_json::Value, PluginServiceError> {
    let values = schema.validate_values(values, true).map_err(|fields| {
        PluginServiceError::config_invalid("configuration validation failed", fields)
    })?;
    validate_config_object_grants(lookup, &values)?;
    Ok(values)
}

pub(super) fn effective_public_config<L: ConfigObjectLookup>(
    lookup: &L,
    version: &store::plugins::PluginVersionMetadata,
    saved_config: Option<&store::plugins::PluginConfig>,
) -> Result<store::plugins::PluginConfig, (&'static str, String)> {
    let raw_schema: serde_json::Value =
        serde_json::from_str(&version.config_schema_json).map_err(|e| {
            (
                "config-invalid",
                format!("invalid stored config schema: {e}"),
            )
        })?;
    let schema =
        validate_config_schema(&raw_schema).map_err(|e| ("config-invalid", e.to_string()))?;
    let empty = serde_json::json!({});
    let values = schema
        .validate_values(saved_config.map_or(&empty, |c| &c.values), true)
        .map_err(|fields| {
            (
                "config-invalid",
                fields
                    .into_iter()
                    .map(|field| format!("{}: {}", field.path, field.message))
                    .collect::<Vec<_>>()
                    .join("; "),
            )
        })?;
    validate_config_object_grants(lookup, &values).map_err(|e| ("scope-invalid", e.to_string()))?;
    Ok(store::plugins::PluginConfig {
        schema_revision: schema.schema_revision().to_string(),
        revision: saved_config.map_or(0, |c| c.revision),
        values,
    })
}
