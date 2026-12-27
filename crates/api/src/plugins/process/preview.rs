//! Read-only preview summary of process-runtime security attributes for install/upgrade review.

use plugin_package::{PluginManifest, PluginRuntime};
use serde::{Deserialize, Serialize};

use super::current_host_platform;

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
/// Returns `None` for WASM plugins or when the manifest lacks a host-matching binary.
pub(crate) fn build_process_preview(manifest: &PluginManifest) -> Option<ProcessPreviewView> {
    if manifest.runtime != PluginRuntime::Process {
        return None;
    }
    let platform = current_host_platform()?;
    let proc_cfg = manifest.process.as_ref()?;
    let bin = proc_cfg.binaries.get(platform)?;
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
    Some(ProcessPreviewView {
        platform: platform.to_string(),
        binary_sha256: bin.sha256.clone(),
        writable_dir_slots: proc_cfg.writable_dir_slots.clone(),
        public_routes,
    })
}
