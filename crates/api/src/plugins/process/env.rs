//! Strict environment variable allowlist for managed process plugins.

use std::ffi::OsString;

use super::ProcessPluginSpec;

const PASSTHROUGH_ENV_KEYS: &[&str] = &[
    "TZ",
    "LANG",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
];

/// Build the exact environment passed to a child process plugin (all other host vars cleared).
pub(crate) fn build_child_env(spec: &ProcessPluginSpec) -> Vec<(OsString, OsString)> {
    let mut vars: Vec<(OsString, OsString)> = vec![
        ("CM_PLUGIN_ID".into(), spec.plugin_id.clone().into()),
        ("CM_PLUGIN_VERSION".into(), spec.version.clone().into()),
        (
            "CM_PLUGIN_GENERATION".into(),
            spec.generation.max(0).to_string().into(),
        ),
        (
            "CM_PLUGIN_SOCK".into(),
            spec.socket_path.as_os_str().to_os_string(),
        ),
        (
            "CM_PLUGIN_DATA_DIR".into(),
            spec.plugin_data_dir.as_os_str().to_os_string(),
        ),
        (
            "CM_PLUGIN_CONFIG_JSON".into(),
            spec.config_json.clone().into(),
        ),
        (
            "CM_LIBRARY_ROOTS_JSON".into(),
            spec.libraries_json.clone().into(),
        ),
        (
            "CM_WRITABLE_DIRS_JSON".into(),
            spec.writable_dirs_json.clone().into(),
        ),
        ("CM_PLUGIN_LOG_LEVEL".into(), spec.log_level.clone().into()),
        ("TMPDIR".into(), "/tmp".into()),
        ("PATH".into(), "/usr/bin:/bin".into()),
        (
            "HOME".into(),
            spec.plugin_data_dir.as_os_str().to_os_string(),
        ),
    ];
    for key in PASSTHROUGH_ENV_KEYS {
        if let Some(val) = std::env::var_os(key) {
            vars.push(((*key).into(), val));
        }
    }
    vars
}
