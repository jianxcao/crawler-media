//! Guest configuration is scoped to its active package, generation and Site.
use plugin_api::{ApiError, ConfigView, ErrorCode};
use store::Store;
use store::plugins::{PluginConfig, PluginStateAuthority};

use super::{ActiveAuth, ActiveInvocation, api_err, map_store_error};
use crate::http::store_wait::STORE_READ_WAIT;

pub(super) fn config_for_invocation(ctx: ActiveInvocation) -> Result<ConfigView, ApiError> {
    let config = match ctx.auth {
        ActiveAuth::Runtime { authority, .. } => Some(runtime_config(&ctx.deps.store, &authority)?),
        ActiveAuth::Lifecycle { config, .. } => config,
    };
    let Some(config) = config else {
        return Ok(ConfigView {
            revision: 0,
            validated_json: "{}".into(),
        });
    };
    let validated_json = serde_json::to_string(&config.values)
        .map_err(|error| api_err(ErrorCode::InvalidArgument, &error.to_string()))?;
    Ok(ConfigView {
        revision: u64::try_from(config.revision).unwrap_or(0),
        validated_json,
    })
}

fn runtime_config(
    store: &Store,
    authority: &PluginStateAuthority,
) -> Result<PluginConfig, ApiError> {
    store
        .with_read_snapshot(&[store::Db::App], STORE_READ_WAIT, || {
            store
                .validate_plugin_state_authority(authority)
                .map_err(map_store_error)?;
            let plugin_id = authority.plugin_id();
            let version = store
                .get_plugin_version(plugin_id, authority.package_hash())
                .map_err(map_store_error)?
                .ok_or_else(|| api_err(ErrorCode::NotFound, "plugin package version missing"))?;
            let saved = store
                .get_plugin_config(plugin_id)
                .map_err(map_store_error)?;
            super::super::config_ops::effective_public_config(store, &version, saved.as_ref())
                .map_err(|(_, message)| api_err(ErrorCode::InvalidArgument, &message))
        })
        .map_err(map_store_error)?
}
