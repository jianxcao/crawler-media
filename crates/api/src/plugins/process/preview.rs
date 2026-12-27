//! Read-only preview summary of process-runtime security attributes for install/upgrade review.

use plugin_package::{PluginManifest, PluginRuntime};
use serde::{Deserialize, Serialize};

use super::lifecycle::host_binary_info;
use crate::plugins::types::PluginServiceError;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessPublicRoutePreview {
    pub method: String,
    pub path: String,
    pub allow_external_redirect: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessPreviewView {
    pub platform: String,
    pub binary_sha256: String,
    pub writable_dir_slots: Vec<String>,
    pub public_routes: Vec<ProcessPublicRoutePreview>,
}

/// Build a process-runtime preview for install/upgrade preparation.
/// Returns `Ok(None)` for WASM plugins, or `Err(plugin.platform_unsupported)` when
/// a process plugin lacks a binary for the current host platform.
pub(crate) fn build_process_preview(
    manifest: &PluginManifest,
) -> Result<Option<ProcessPreviewView>, PluginServiceError> {
    if manifest.runtime != PluginRuntime::Process {
        return Ok(None);
    }
    let (platform, _, binary_sha256) = host_binary_info(manifest)?;
    let proc_cfg = manifest.process.as_ref().ok_or_else(|| {
        PluginServiceError::invalid("plugin.invalid_package", "missing [process] section")
    })?;
    let public_routes = manifest
        .components
        .iter()
        .flat_map(|comp| comp.endpoints.iter())
        .filter(|ep| ep.auth == "public")
        .map(|ep| ProcessPublicRoutePreview {
            method: ep.method.clone(),
            path: ep.path.clone(),
            allow_external_redirect: ep.allow_external_redirect,
        })
        .collect();
    Ok(Some(ProcessPreviewView {
        platform: platform.to_string(),
        binary_sha256: binary_sha256.to_string(),
        writable_dir_slots: proc_cfg.writable_dir_slots.clone(),
        public_routes,
    }))
}
